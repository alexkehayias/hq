use anyhow::Result;

use hq::kagi::search::search_kagi;

/// Search the web and print results.
pub async fn run(api_key: String, query: String, limit: u32) -> Result<()> {
    let results = search_kagi(&query, &api_key, Some(limit), None).await?;

    for result in &results {
        println!("# {}", result.title);
        println!("{}", result.url);
        if !result.snippet.is_empty() {
            println!("{}", result.snippet);
        }
        println!();
    }
    Ok(())
}
