//! OAuth 2.0 token exchange & refresh for Gmail API

use anyhow::{Error, Result};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use tokio_rusqlite::{Connection, rusqlite};

/// Response from Google's token endpoint
#[derive(Debug, Deserialize, Serialize, Clone)]
pub struct TokenResponse {
    pub access_token: String,
    pub expires_in: u64,
    pub refresh_token: Option<String>,
    pub scope: String,
    pub token_type: String,
}

const TOKEN_URL: &str = "https://oauth2.googleapis.com/token";
const AUTH_URL: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const USERINFO_URL: &str = "https://openidconnect.googleapis.com/v1/userinfo";

/// Scopes required by the Google Workspace Gmail MCP server, plus the email
/// scope used to derive the authenticated account.
pub const GMAIL_MCP_SCOPES: &str = "openid email \
    https://www.googleapis.com/auth/gmail.readonly \
    https://www.googleapis.com/auth/gmail.compose \
    https://www.googleapis.com/auth/gmail.modify";

/// Build the Google OAuth 2.0 authorization URL.
pub fn authorization_url(client_id: &str, redirect_uri: &str, scope: &str) -> String {
    let mut url = reqwest::Url::parse(AUTH_URL).expect("valid Google OAuth URL");
    url.query_pairs_mut()
        .append_pair("client_id", client_id)
        .append_pair("redirect_uri", redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("scope", scope)
        .append_pair("access_type", "offline")
        .append_pair("prompt", "consent");
    url.to_string()
}

/// An expected authorization problem: the account is not connected or its
/// credentials are no longer valid.
///
/// These are not server faults, so callers should surface them as warnings
/// and client errors (401), not as 500s.
#[derive(Debug, thiserror::Error)]
pub enum AuthorizationError {
    /// No stored refresh token exists for the requested account.
    #[error("No Google authorization found for this account")]
    Missing,

    /// Google rejected the stored refresh token (`invalid_grant`).
    ///
    /// Google returns `invalid_grant` when a refresh token has expired, been
    /// revoked, or the account's password changed.
    #[error("Google authorization expired; reconnect the account ({0})")]
    Expired(String),
}

/// Whether a token endpoint error body reports an invalid/expired grant.
fn is_invalid_grant(body: &str) -> bool {
    #[derive(Deserialize)]
    struct ErrorBody {
        error: String,
    }

    serde_json::from_str::<ErrorBody>(body)
        .map(|e| e.error == "invalid_grant")
        .unwrap_or_else(|_| body.contains("invalid_grant"))
}

/// Exchange authorization code for access and refresh tokens (see curl above)
pub async fn exchange_code_for_token(
    client_id: &str,
    client_secret: &str,
    code: &str,
    redirect_uri: &str,
) -> Result<TokenResponse, anyhow::Error> {
    let client = Client::new();

    let params = [
        ("code", code),
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("redirect_uri", redirect_uri),
        ("grant_type", "authorization_code"),
    ];
    let res = client
        .post(TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&params)
        .send()
        .await?;
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("Token exchange failed: {} ({})", status, text);
    }
    let token: TokenResponse = serde_json::from_str(&text)?;
    Ok(token)
}

/// Refresh access token using refresh token (see curl above)
pub async fn refresh_access_token(
    client_id: &str,
    client_secret: &str,
    refresh_token: &str,
) -> Result<TokenResponse, anyhow::Error> {
    let client = Client::new();

    let params = [
        ("client_id", client_id),
        ("client_secret", client_secret),
        ("refresh_token", refresh_token),
        ("grant_type", "refresh_token"),
    ];
    let res = client
        .post(TOKEN_URL)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&params)
        .send()
        .await?;
    let status = res.status();
    let text = res.text().await.unwrap_or_default();
    if !status.is_success() {
        if is_invalid_grant(&text) {
            return Err(AuthorizationError::Expired(text).into());
        }
        return Err(anyhow::anyhow!(
            "Token refresh failed: {} ({})",
            status,
            text
        ));
    }

    let mut token: TokenResponse = serde_json::from_str(&text)?;
    // The refresh endpoint does not always return refresh_token, so preserve the old one.
    token.refresh_token = Some(refresh_token.to_string());
    Ok(token)
}

/// Look up the stored refresh token for an account.
///
/// Returns [`AuthorizationError::Missing`] when the account has never been
/// connected (or its authorization was removed).
pub async fn find_refresh_token(db: &Connection, email: &str) -> Result<String, Error> {
    let email = email.to_string();
    let token = db
        .call(move |conn| {
            conn.prepare("SELECT refresh_token FROM auth WHERE id = ?1")
                .and_then(|mut stmt| stmt.query_row([&email], |row| row.get(0)))
        })
        .await;

    match token {
        Ok(token) => Ok(token),
        Err(tokio_rusqlite::Error::Error(rusqlite::Error::QueryReturnedNoRows)) => {
            Err(AuthorizationError::Missing.into())
        }
        Err(e) => Err(e.into()),
    }
}

/// Look up the stored Gmail MCP refresh token.
///
/// There is a single Gmail MCP authorization at a time; the account email is
/// stored alongside it for diagnostics.
pub async fn find_gmail_mcp_refresh_token(db: &Connection) -> Result<String, Error> {
    let token = db
        .call(|conn| {
            conn.prepare("SELECT refresh_token FROM gmail_mcp_auth LIMIT 1")
                .and_then(|mut stmt| stmt.query_row([], |row| row.get(0)))
        })
        .await;

    match token {
        Ok(token) => Ok(token),
        Err(tokio_rusqlite::Error::Error(rusqlite::Error::QueryReturnedNoRows)) => {
            Err(AuthorizationError::Missing.into())
        }
        Err(e) => Err(e.into()),
    }
}

/// Store the Gmail MCP refresh token and the account email it belongs to.
pub async fn store_gmail_mcp_refresh_token(
    db: &Connection,
    account: &str,
    refresh_token: &str,
) -> Result<(), Error> {
    let account = account.to_string();
    let refresh_token = refresh_token.to_string();
    db.call(move |conn| {
        let tx = conn.unchecked_transaction()?;
        tx.execute("DELETE FROM gmail_mcp_auth", [])?;
        tx.execute(
            "INSERT INTO gmail_mcp_auth (account, refresh_token) VALUES (?1, ?2)",
            (&account, &refresh_token),
        )?;
        tx.commit()?;
        Ok::<_, rusqlite::Error>(())
    })
    .await?;
    Ok(())
}

/// Fetch the authenticated Google account's email address.
pub async fn fetch_user_email(access_token: &str) -> Result<String, Error> {
    let response = Client::new()
        .get(USERINFO_URL)
        .bearer_auth(access_token)
        .send()
        .await?;
    let status = response.status();
    let text = response.text().await.unwrap_or_default();
    if !status.is_success() {
        anyhow::bail!("Userinfo request failed: {status} ({text})");
    }

    #[derive(Deserialize)]
    struct UserInfo {
        email: Option<String>,
    }

    let user: UserInfo = serde_json::from_str(&text)?;
    let email = user
        .email
        .filter(|email| !email.trim().is_empty())
        .ok_or_else(|| anyhow::anyhow!("Userinfo response did not include an email address"))?;
    Ok(email)
}

pub async fn find_all_gmail_auth_emails(db: &Connection) -> Result<Vec<String>, Error> {
    let auths = db.call(|conn| {
        let result: Vec<String> = conn
            .prepare("SELECT id FROM auth WHERE service = 'gmail'")?
            .query_map([], |row| row.get(0))?
            .filter_map(Result::ok)
            .collect();
        Ok::<_, rusqlite::Error>(result)
    });
    Ok(auths.await?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_invalid_grant() {
        assert!(is_invalid_grant(
            r#"{"error": "invalid_grant", "error_description": "Token has been expired or revoked."}"#
        ));
        // Fall back to substring matching when the body is not JSON.
        assert!(is_invalid_grant("invalid_grant: Token has been expired"));
    }

    #[test]
    fn ignores_other_oauth_errors() {
        assert!(!is_invalid_grant(r#"{"error": "invalid_client"}"#));
        assert!(!is_invalid_grant("Token refresh failed: 500"));
    }

    #[test]
    fn builds_authorization_url() {
        let url = authorization_url(
            "client-123",
            "https://example.com/oauth/gmail/callback",
            GMAIL_MCP_SCOPES,
        );
        let parsed = reqwest::Url::parse(&url).unwrap();
        let query: std::collections::HashMap<_, _> = parsed.query_pairs().collect();
        assert_eq!(
            query.get("client_id").map(|v| v.as_ref()),
            Some("client-123")
        );
        assert_eq!(
            query.get("redirect_uri").map(|v| v.as_ref()),
            Some("https://example.com/oauth/gmail/callback")
        );
        assert_eq!(query.get("response_type").map(|v| v.as_ref()), Some("code"));
        assert_eq!(
            query.get("access_type").map(|v| v.as_ref()),
            Some("offline")
        );
        assert_eq!(query.get("prompt").map(|v| v.as_ref()), Some("consent"));
        assert!(query["scope"].contains("email"));
        assert!(query["scope"].contains("gmail.modify"));
    }

    #[tokio::test]
    async fn stores_and_finds_gmail_mcp_refresh_token() {
        let dir = tempfile::tempdir().unwrap();
        let db = crate::core::db::async_db(dir.path().to_str().unwrap())
            .await
            .unwrap();
        db.call(|conn| {
            crate::core::db::initialize_db(conn).expect("Failed to migrate db");
            Ok::<_, rusqlite::Error>(())
        })
        .await
        .unwrap();

        assert!(find_gmail_mcp_refresh_token(&db).await.is_err());

        store_gmail_mcp_refresh_token(&db, "user@example.com", "token-1")
            .await
            .unwrap();
        assert_eq!(find_gmail_mcp_refresh_token(&db).await.unwrap(), "token-1");

        store_gmail_mcp_refresh_token(&db, "other@example.com", "token-2")
            .await
            .unwrap();
        assert_eq!(find_gmail_mcp_refresh_token(&db).await.unwrap(), "token-2");
    }
}
