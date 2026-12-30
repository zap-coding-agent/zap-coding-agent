//! Unbound AI uses Chat Completions and publishes capabilities alongside each model ID.
use anyhow::{ensure, Context, Result};
use serde_json::Value;
use std::collections::BTreeMap;
use std::time::Duration;

pub(crate) const SLUG: &str = "unbound";
pub(crate) const BASE_URL: &str = "https://api.useunbound.ai/v1";
pub(crate) const KEY_ENV: &str = "UNBOUND_API_KEY";
pub(crate) const MISSING_KEY: &str =
    "Set UNBOUND_API_KEY before starting zap, then choose Unbound AI in /provider.";

// Keep the key out of Config, which is cloned across providers and saved to disk.
pub(crate) fn key() -> Option<String> {
    std::env::var(KEY_ENV)
        .ok()
        .map(|key| key.trim().to_owned())
        .filter(|key| !key.is_empty())
}

/// Model ID → advertised context window, in tokens.
pub(crate) type Catalog = BTreeMap<String, Option<usize>>;

pub(crate) async fn models() -> Result<Catalog> {
    fetch(BASE_URL, &key().context(MISSING_KEY)?).await
}

pub(super) async fn fetch(base: &str, key: &str) -> Result<Catalog> {
    let response = crate::http::client()
        .get(format!("{base}/models"))
        .timeout(Duration::from_secs(10))
        .bearer_auth(key)
        .send()
        .await
        .context("Could not reach the Unbound AI model catalog")?;
    let status = response.status();
    ensure!(status.is_success(), "{}", http_error(status));
    let body = response
        .json::<Value>()
        .await
        .context("Invalid Unbound AI model catalog")?;
    let rows = body["data"]
        .as_array()
        .context("Missing Unbound AI model list")?;
    let mut catalog = Catalog::new();
    for row in rows {
        let Some(id) = row["id"].as_str() else {
            continue;
        };
        let caps = &row["capabilities"];
        let includes = |field: &str, value: &str| {
            row[field]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item == value))
        };
        if !valid_id(id)
            || ["name", "owned_by"]
                .iter()
                .any(|field| row[field].as_str().is_some_and(is_spicy))
            || row["type"] != "text"
            || !includes("operations", "chat")
            || !includes("input_modalities", "text")
            || !includes("output_modalities", "text")
            || (caps["tools"] != true && caps["function_calling"] != true)
            || caps["streaming"] == false
            || row["simulated"] == true
        {
            continue;
        }
        let context = row["context_length"]
            .as_u64()
            .and_then(|n| usize::try_from(n).ok())
            .filter(|n| *n > 0);
        catalog.insert(id.to_owned(), context);
    }
    ensure!(
        !catalog.is_empty(),
        "Unbound AI returned no compatible chat models with tool support."
    );
    Ok(catalog)
}

fn is_spicy(text: &str) -> bool {
    text.to_ascii_lowercase().contains("spicy")
}

pub(super) fn valid_id(id: &str) -> bool {
    !id.is_empty()
        && !is_spicy(id)
        && id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"-._:/".contains(&c))
}

pub(super) fn http_error(status: reqwest::StatusCode) -> String {
    let hint = match status.as_u16() {
        401 | 403 => "Check UNBOUND_API_KEY and its permissions.",
        402 => "Check your balance and spending limits.",
        409 => "Duplicate request. Check usage before retrying.",
        429 => "Rate limited. Try again later.",
        _ => "Check the model and request settings.",
    };
    format!("Unbound AI returned HTTP {status}. {hint}")
}
