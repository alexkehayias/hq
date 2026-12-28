//! Router for the web API

use std::sync::{Arc, RwLock};

use axum::{Router, extract::State, response::Json};
use axum_extra::extract::Query;

use super::public;
use crate::routes::web::public::{WebSearchResponse, WebSearchResult};
use crate::state::AppState;
use hq::core::AppConfig;
use hq::kagi::search::search_kagi;

type SharedState = Arc<RwLock<AppState>>;

async fn web_search(
    State(state): State<SharedState>,
    Query(params): Query<public::WebSearchParams>,
) -> Result<Json<WebSearchResponse>, crate::public::ApiError> {
    let api_key = {
        let shared_state = state.read().expect("Unable to read share state");
        let AppConfig { kagi_api_key, .. } = &shared_state.config;
        kagi_api_key.clone()
    };

    let items = search_kagi(&params.query, &api_key, Some(params.limit as u32), None).await?;

    let results: Vec<WebSearchResult> = items
        .into_iter()
        .map(|item| WebSearchResult {
            title: item.title,
            link: item.url,
            snippet: item.snippet,
        })
        .collect();

    let resp = WebSearchResponse {
        query: params.query.clone(),
        results,
    };
    Ok(Json(resp))
}

/// Create the web router
pub fn router() -> Router<SharedState> {
    Router::new().route("/search", axum::routing::get(web_search))
}
