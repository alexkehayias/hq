use std::env;
use std::path::PathBuf;

use crate::backup::S3Config;

/// Returns the directory for caching fastembed model files.
///
/// Checks `HQ_FASTEMBED_CACHE_DIR` env var first. Falls back to
/// `.fastembed_cache` relative to the repo root (found by walking up
/// from the current working directory until `.git` is found), so all
/// worktrees share the same model download.
pub fn fastembed_cache_dir() -> PathBuf {
    if let Ok(dir) = env::var("HQ_FASTEMBED_CACHE_DIR") {
        return PathBuf::from(dir);
    }
    if let Ok(cwd) = env::current_dir() {
        let mut path = cwd.clone();
        loop {
            if path.join(".git").exists() {
                return path.join(".fastembed_cache");
            }
            if !path.pop() {
                break;
            }
        }
    }
    PathBuf::from(".fastembed_cache")
}

/// Default endpoint for the Google Workspace Gmail MCP server.
const GMAIL_MCP_URL: &str = "https://gmailmcp.googleapis.com/mcp/v1";

/// OAuth and endpoint configuration for the Google Workspace Gmail MCP server.
#[derive(Clone, Debug)]
pub struct GmailMcpConfig {
    /// OAuth client ID for the Gmail MCP app.
    pub client_id: String,
    /// OAuth client secret for the Gmail MCP app.
    pub client_secret: String,
    /// OAuth redirect URI registered for the Gmail MCP app.
    pub redirect_uri: String,
    /// Endpoint of the Gmail MCP server.
    pub url: String,
}

#[derive(Clone, Debug)]
pub struct AppConfig {
    pub notes_path: String,
    pub index_path: String,
    pub vec_db_path: String,
    pub storage_path: String,
    pub skills_path: String,
    pub deploy_key_path: String,
    pub vapid_key_path: String,
    pub note_search_api_url: String,
    pub gmail_api_client_id: String,
    pub gmail_api_client_secret: String,
    /// Gmail MCP configuration. Reuses the Gmail OAuth credentials by default
    /// so the MCP OAuth endpoints are always enabled.
    pub gmail_mcp: GmailMcpConfig,
    pub google_search_api_key: String,
    pub google_search_cx_id: String,
    pub openai_model: String,
    pub openai_decision_model: String,
    pub openai_api_hostname: String,
    pub openai_api_key: String,
    pub system_message: String,
    /// S3 configuration for periodic snapshot backups, if configured via
    /// `HQ_S3_BUCKET`, `HQ_S3_ACCESS_KEY_ID`, and `HQ_S3_SECRET_ACCESS_KEY`.
    pub backup_s3: Option<S3Config>,
}

/// Optional environment overrides for [`gmail_mcp_config`].
#[derive(Default)]
struct GmailMcpOverrides {
    client_id: Option<String>,
    client_secret: Option<String>,
    redirect_uri: Option<String>,
    url: Option<String>,
}

/// Resolve the Gmail MCP config from the base OAuth credentials and overrides.
fn gmail_mcp_config(
    client_id: String,
    client_secret: String,
    note_search_api_url: &str,
    overrides: GmailMcpOverrides,
) -> GmailMcpConfig {
    let client_id = overrides.client_id.unwrap_or(client_id);
    let client_secret = overrides.client_secret.unwrap_or(client_secret);
    let redirect_uri = overrides.redirect_uri.unwrap_or_else(|| {
        format!(
            "{}/oauth/gmail/callback",
            note_search_api_url.trim_end_matches('/')
        )
    });
    let url = overrides.url.unwrap_or_else(|| GMAIL_MCP_URL.to_string());

    GmailMcpConfig {
        client_id,
        client_secret,
        redirect_uri,
        url,
    }
}

/// Build the Gmail MCP config from the environment.
///
/// The Gmail OAuth credentials (`HQ_GMAIL_CLIENT_ID` / `HQ_GMAIL_CLIENT_SECRET`)
/// are reused by default so the MCP OAuth endpoints are enabled whenever the
/// server runs. `HQ_GMAIL_MCP_CLIENT_ID` / `HQ_GMAIL_MCP_CLIENT_SECRET`
/// optionally override the OAuth client, `HQ_GMAIL_MCP_REDIRECT_URI` overrides
/// the callback URL (which otherwise points at this server's
/// `/oauth/gmail/callback`), and `HQ_GMAIL_MCP_URL` overrides the MCP endpoint.
fn gmail_mcp_config_from_env(
    client_id: String,
    client_secret: String,
    note_search_api_url: &str,
) -> GmailMcpConfig {
    fn env_value(name: &str) -> Option<String> {
        env::var(name).ok().filter(|value| !value.is_empty())
    }

    gmail_mcp_config(
        client_id,
        client_secret,
        note_search_api_url,
        GmailMcpOverrides {
            client_id: env_value("HQ_GMAIL_MCP_CLIENT_ID"),
            client_secret: env_value("HQ_GMAIL_MCP_CLIENT_SECRET"),
            redirect_uri: env_value("HQ_GMAIL_MCP_REDIRECT_URI"),
            url: env_value("HQ_GMAIL_MCP_URL"),
        },
    )
}

impl Default for AppConfig {
    fn default() -> Self {
        let host = "127.0.0.1";
        let port = "2222";
        let storage_path = env::var("HQ_STORAGE_PATH").unwrap_or("./".to_string());
        let index_path = format!("{}/index", storage_path);
        let notes_path = format!("{}/notes", storage_path);
        let skills_path = format!("{}/skills", storage_path);
        let vec_db_path = format!("{}/db", storage_path);
        let deploy_key_path =
            env::var("HQ_NOTES_DEPLOY_KEY_PATH").expect("Missing env var HQ_NOTES_REPO_URL");
        let vapid_key_path =
            env::var("HQ_VAPID_KEY_PATH").expect("Missing env var HQ_VAPID_KEY_PATH");
        let note_search_api_url =
            env::var("HQ_NOTE_SEARCH_API_URL").unwrap_or(format!("http://{}:{}", host, port));
        let gmail_api_client_id =
            std::env::var("HQ_GMAIL_CLIENT_ID").expect("Missing HQ_GMAIL_CLIENT_ID");
        let gmail_api_client_secret =
            std::env::var("HQ_GMAIL_CLIENT_SECRET").expect("Missing HQ_GMAIL_CLIENT_SECRET");
        let gmail_mcp = gmail_mcp_config_from_env(
            gmail_api_client_id.clone(),
            gmail_api_client_secret.clone(),
            &note_search_api_url,
        );
        let openai_api_hostname =
            env::var("HQ_LOCAL_LLM_HOST").unwrap_or_else(|_| "https://api.openai.com".to_string());
        let openai_api_key =
            env::var("OPENAI_API_KEY").unwrap_or_else(|_| "thiswontworkforopenai".to_string());
        let openai_model =
            env::var("HQ_LOCAL_LLM_MODEL").unwrap_or_else(|_| "gpt-4.1-mini".to_string());
        let openai_decision_model =
            env::var("HQ_LOCAL_DECISION_MODEL").unwrap_or_else(|_| openai_model.clone());
        let system_message = env::var("HQ_SYSTEM_MESSAGE")
            .unwrap_or_else(|_| "You are a helpful assistant.".to_string());
        let google_search_api_key = std::env::var("HQ_GOOGLE_SEARCH_API_KEY")
            .expect("Missing env var HQ_GOOGLE_SEARCH_API_KEY");
        let google_search_cx_id = std::env::var("HQ_GOOGLE_SEARCH_CX_ID")
            .expect("Missing env var HQ_GOOGLE_SEARCH_CX_ID");
        let backup_s3 = backup_s3_from_env();

        Self {
            notes_path: notes_path.clone(),
            index_path,
            vec_db_path: vec_db_path.clone(),
            storage_path: storage_path.clone(),
            skills_path,
            deploy_key_path,
            vapid_key_path,
            note_search_api_url: note_search_api_url.clone(),
            gmail_api_client_id,
            gmail_api_client_secret,
            gmail_mcp,
            google_search_api_key,
            google_search_cx_id,
            openai_api_hostname,
            openai_api_key,
            openai_model,
            openai_decision_model,
            system_message,
            backup_s3,
        }
    }
}

/// Read S3 backup configuration from the environment.
///
/// Returns `None` when the required variables are absent, so the server can
/// run without backups configured. A partially configured environment is
/// treated as unconfigured and logged.
fn backup_s3_from_env() -> Option<S3Config> {
    let bucket = env::var("HQ_S3_BUCKET").ok();
    let access_key_id = env::var("HQ_S3_ACCESS_KEY_ID").ok();
    let secret_access_key = env::var("HQ_S3_SECRET_ACCESS_KEY").ok();

    let any_set = bucket.is_some() || access_key_id.is_some() || secret_access_key.is_some();
    let (Some(bucket), Some(access_key_id), Some(secret_access_key)) =
        (bucket, access_key_id, secret_access_key)
    else {
        if any_set {
            tracing::warn!(
                "S3 backup is partially configured; set HQ_S3_BUCKET, \
                 HQ_S3_ACCESS_KEY_ID, and HQ_S3_SECRET_ACCESS_KEY to enable it"
            );
        }
        return None;
    };

    let region = env::var("HQ_S3_REGION").unwrap_or_else(|_| "us-east-1".to_string());
    let session_token = env::var("HQ_S3_SESSION_TOKEN")
        .ok()
        .filter(|value| !value.trim().is_empty());

    Some(S3Config {
        bucket,
        region,
        access_key_id,
        secret_access_key,
        session_token,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gmail_mcp_reuses_gmail_oauth_credentials_by_default() {
        let config = gmail_mcp_config(
            "client-id".to_string(),
            "client-secret".to_string(),
            "https://hq.example.com/",
            GmailMcpOverrides::default(),
        );

        assert_eq!(config.client_id, "client-id");
        assert_eq!(config.client_secret, "client-secret");
        assert_eq!(
            config.redirect_uri,
            "https://hq.example.com/oauth/gmail/callback"
        );
        assert_eq!(config.url, "https://gmailmcp.googleapis.com/mcp/v1");
    }

    #[test]
    fn gmail_mcp_overrides_take_precedence() {
        let config = gmail_mcp_config(
            "client-id".to_string(),
            "client-secret".to_string(),
            "https://hq.example.com",
            GmailMcpOverrides {
                client_id: Some("mcp-client".to_string()),
                client_secret: Some("mcp-secret".to_string()),
                redirect_uri: Some("https://other.example.com/callback".to_string()),
                url: Some("https://mcp.example.com/v1".to_string()),
            },
        );

        assert_eq!(config.client_id, "mcp-client");
        assert_eq!(config.client_secret, "mcp-secret");
        assert_eq!(config.redirect_uri, "https://other.example.com/callback");
        assert_eq!(config.url, "https://mcp.example.com/v1");
    }
}
