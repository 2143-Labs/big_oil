//! `big_oil exchange post-books`: post an existing little_oil `books.jsonl`
//! file to a running big_oil's `/books` endpoint, in batches of 20.
//!
//! Rerunning is safe: a book whose id is already stored comes back
//! `duplicate`.

use anyhow::{Context, Result, bail};
use std::path::Path;
use std::time::Duration;

const BATCH: usize = 20;

/// Post every non-empty line of `file` to `url` for one `league`. Prints each
/// rejected book with its reason, then the totals.
pub fn post(file: &Path, url: &str, league: &str) -> Result<()> {
    let text =
        std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
    let mut books = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        let value: serde_json::Value = serde_json::from_str(line)
            .with_context(|| format!("{} line {}: not valid JSON", file.display(), i + 1))?;
        books.push(value);
    }
    let agent = crate::client::agent(Duration::from_secs(30));
    let (mut stored, mut duplicate, mut rejected) = (0u64, 0u64, 0u64);
    for batch in books.chunks(BATCH) {
        let body = serde_json::to_string(&serde_json::json!({
            "league": league,
            "books": batch,
        }))?;
        let mut response = agent
            .post(url)
            .header("Content-Type", "application/json")
            .header("Accept", "application/json")
            .send(&body)
            .with_context(|| format!("POST {url}"))?;
        let status = response.status().as_u16();
        let text = response.body_mut().read_to_string().unwrap_or_default();
        if status != 200 {
            bail!("POST {url} returned HTTP {status}: {}", text.trim());
        }
        let parsed: serde_json::Value = serde_json::from_str(&text)
            .with_context(|| format!("POST {url} returned an unparseable body"))?;
        let results = parsed
            .get("results")
            .and_then(serde_json::Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("POST {url} returned no results array"))?;
        for r in results {
            match r.get("status").and_then(serde_json::Value::as_str) {
                Some("stored") => stored += 1,
                Some("duplicate") => duplicate += 1,
                _ => {
                    rejected += 1;
                    let id = r
                        .get("id")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("?");
                    let reason = r
                        .get("reason")
                        .and_then(serde_json::Value::as_str)
                        .unwrap_or("unknown");
                    println!("rejected {id}: {reason}");
                }
            }
        }
    }
    println!("stored {stored}, duplicate {duplicate}, rejected {rejected}");
    Ok(())
}
