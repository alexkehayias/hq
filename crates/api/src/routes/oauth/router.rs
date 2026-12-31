//! OAuth routes for connecting the Gmail MCP server.

use std::sync::{Arc, RwLock};

use axum::Router;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::get;
use axum_extra::extract::Query;
use serde::Deserialize;

use crate::state::AppState;
use hq::google::oauth::{
    GMAIL_MCP_SCOPES, authorization_url, exchange_code_for_token, fetch_user_email,
    store_gmail_mcp_refresh_token,
};

type SharedState = Arc<RwLock<AppState>>;

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    error: Option<String>,
    error_description: Option<String>,
}

/// Redirect the browser to Google's OAuth consent screen for the Gmail MCP app.
async fn gmail_oauth_start(State(state): State<SharedState>) -> Response {
    let mcp = {
        let shared = state.read().expect("Unable to read share state");
        shared.config.gmail_mcp.clone()
    };
    let Some(mcp) = mcp else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Gmail MCP is not configured",
        )
            .into_response();
    };

    let url = authorization_url(&mcp.client_id, &mcp.redirect_uri, GMAIL_MCP_SCOPES);
    Redirect::temporary(&url).into_response()
}

/// Exchange the authorization code for a refresh token and store it.
async fn gmail_oauth_callback(
    State(state): State<SharedState>,
    Query(params): Query<CallbackQuery>,
) -> Response {
    let (db, mcp) = {
        let shared = state.read().expect("Unable to read share state");
        (shared.db.clone(), shared.config.gmail_mcp.clone())
    };
    let Some(mcp) = mcp else {
        return (
            StatusCode::SERVICE_UNAVAILABLE,
            "Gmail MCP is not configured",
        )
            .into_response();
    };

    if let Some(error) = params.error {
        let detail = params.error_description.unwrap_or_default();
        let message = if detail.is_empty() {
            error
        } else {
            format!("{error}: {detail}")
        };
        return (
            StatusCode::BAD_REQUEST,
            format!("Gmail OAuth failed: {message}"),
        )
            .into_response();
    }

    let Some(code) = params.code.filter(|code| !code.trim().is_empty()) else {
        return (StatusCode::BAD_REQUEST, "Missing authorization code").into_response();
    };

    let token =
        match exchange_code_for_token(&mcp.client_id, &mcp.client_secret, &code, &mcp.redirect_uri)
            .await
        {
            Ok(token) => token,
            Err(error) => {
                tracing::error!("Gmail MCP OAuth token exchange failed: {error:#}");
                return (
                    StatusCode::BAD_GATEWAY,
                    format!("Gmail OAuth token exchange failed: {error:#}"),
                )
                    .into_response();
            }
        };

    let Some(refresh_token) = token.refresh_token else {
        tracing::error!("Gmail MCP OAuth response did not include a refresh token");
        return (
            StatusCode::BAD_GATEWAY,
            "Gmail OAuth response did not include a refresh token",
        )
            .into_response();
    };

    let email = match fetch_user_email(&token.access_token).await {
        Ok(email) => email,
        Err(error) => {
            tracing::error!("Failed to fetch Gmail MCP account email: {error:#}");
            return (
                StatusCode::BAD_GATEWAY,
                format!("Failed to fetch Gmail account email: {error:#}"),
            )
                .into_response();
        }
    };

    if let Err(error) = store_gmail_mcp_refresh_token(&db, &email, &refresh_token).await {
        tracing::error!("Failed to store Gmail MCP refresh token: {error:#}");
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to store Gmail MCP authorization",
        )
            .into_response();
    }

    tracing::info!("Stored Gmail MCP refresh token for {email}");
    Html(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>Gmail connected</title></head>\
         <body><p>Gmail MCP connected. You can close this window.</p></body></html>",
    )
    .into_response()
}

/// Create the OAuth router.
pub fn router() -> Router<SharedState> {
    Router::new()
        .route("/gmail", get(gmail_oauth_start))
        .route("/gmail/callback", get(gmail_oauth_callback))
}
