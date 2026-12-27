use anyhow::{Error, Result};
use reqwest;
use serde::{Deserialize, Serialize};
use serde_json::json;

#[derive(Deserialize)]
struct KagiSearchResponse {
    data: Option<KagiSearchData>,
}

#[derive(Deserialize)]
struct KagiSearchData {
    // When there are no results, Kagi may omit the `search` key.
    search: Option<Vec<KagiSearchItem>>,
}

#[derive(Deserialize)]
struct KagiSearchItem {
    title: String,
    url: String,
    #[serde(default)]
    snippet: String,
}

#[derive(Serialize, Debug, PartialEq)]
pub struct SearchItem {
    pub title: String,
    pub url: String,
    pub snippet: String,
}

pub async fn search_kagi(
    query: &str,
    api_key: &str,
    limit: Option<u32>,
    base_url: Option<&str>,
) -> Result<Vec<SearchItem>, Error> {
    let base_url = base_url.unwrap_or("https://kagi.com/api/v1/search");
    let mut body = json!({ "query": query });
    if let Some(limit) = limit {
        body["limit"] = json!(limit);
    }

    let resp = reqwest::Client::new()
        .post(base_url)
        .header("Authorization", format!("Bearer {}", api_key))
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await?
        .error_for_status()?;

    let body: KagiSearchResponse = resp.json().await?;
    let items = body
        .data
        .and_then(|data| data.search)
        .unwrap_or_default()
        .into_iter()
        .map(|item| SearchItem {
            title: item.title,
            url: item.url,
            snippet: item.snippet,
        })
        .collect();

    Ok(items)
}

#[cfg(test)]
mod tests {
    use super::*;
    use anyhow::Result;
    use std::fs;

    #[tokio::test]
    async fn test_search_kagi() -> Result<()> {
        let mut server = mockito::Server::new_async().await;
        let base_url = format!("{}/{}", server.url(), "api/v1/search");

        let mock_resp = fs::read_to_string("./tests/data/kagi_search_results.json").unwrap();
        let mock = server
            .mock("POST", "/api/v1/search")
            .match_header("authorization", "Bearer test_key")
            .match_body(mockito::Matcher::Json(json!({
                "query": "test query",
                "limit": 10
            })))
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(mock_resp)
            .create_async()
            .await;

        let result = search_kagi("test query", "test_key", Some(10), Some(&base_url)).await?;

        mock.assert_async().await;

        assert_eq!(result.len(), 2);
        assert_eq!(result[0].title, "Steve Jobs - Wikipedia");
        assert_eq!(result[0].url, "https://en.wikipedia.org/wiki/Steve_Jobs");
        assert_eq!(
            result[0].snippet,
            "Steven Paul Jobs (February 24, 1955 – October 5, 2011) was an American businessman."
        );
        assert_eq!(result[1].title, "Remembering Steve Jobs - Apple");
        assert_eq!(result[1].url, "https://www.apple.com/stevejobs/");
        assert_eq!(result[1].snippet, "");

        Ok(())
    }
}
