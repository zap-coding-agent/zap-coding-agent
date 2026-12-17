//! Bedrock adapts zap's tool-capable chat protocol to the selected AWS API.
//! AWS secrets stay out of the normal credential and curl logging paths.
mod reply;
mod request;
mod sign;
mod transport;

use anyhow::{ensure, Result};
use reqwest::Client;
use std::time::Duration;
use tokio::sync::OnceCell;

#[derive(Debug)]
pub struct Bedrock {
    mantle: bool,
    client: OnceCell<Client>,
}

impl Bedrock {
    pub(super) fn new(slug: &str) -> Self {
        Self {
            mantle: slug == "bedrock_mantle",
            client: OnceCell::new(),
        }
    }

    pub(super) async fn post(&self, body: &[u8]) -> Result<reqwest::Response> {
        let region = std::env::var("AWS_REGION")
            .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|_| "us-east-1".into());
        let base = if self.mantle {
            let path = std::env::var("ZAP_BEDROCK_MANTLE_PATH").unwrap_or_else(|_| "/v1".into());
            ensure!(
                matches!(path.as_str(), "/v1" | "/openai/v1"),
                "Expected /v1 or /openai/v1 for Mantle"
            );
            format!("https://bedrock-mantle.{region}.api.aws{path}")
        } else {
            format!("https://bedrock-runtime.{region}.amazonaws.com/openai/v1")
        };
        let key = std::env::var("AWS_BEARER_TOKEN_BEDROCK").ok();
        let client = self
            .client
            .get_or_try_init(|| async {
                Client::builder()
                    .timeout(Duration::from_secs(3600))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
            })
            .await?;
        transport::post(client, &base, key.as_deref(), serde_json::from_slice(body)?).await
    }
}

#[cfg(test)]
mod tests;
