//! Direct Bedrock transport. Keep native replies intact until their terminal
//! status and complete tool batch have been checked.
mod reply;
mod request;
mod sign;
mod stream;
mod transport;

use super::{ApiResponse, BeforeOutput, LlmProvider, Message, OpenAiClient};
use crate::config::{Config, OutputFormat};
use anyhow::{ensure, Result};
use serde_json::{json, Value};

pub(super) struct Bedrock {
    mantle: bool,
    model: String,
    stream: bool,
    suppress: bool,
    client: Result<reqwest::Client>,
}

impl Bedrock {
    pub(super) fn new(config: &Config) -> Self {
        Self {
            mantle: config.provider_slug == "bedrock_mantle",
            model: config.model.clone(),
            stream: !config.disable_stream,
            suppress: config.output_format == OutputFormat::Json,
            client: crate::http::builder(config)
                .and_then(|b| Ok(b.redirect(reqwest::redirect::Policy::none()).build()?)),
        }
    }

    fn base(&self) -> Result<String> {
        let region = std::env::var("AWS_REGION")
            .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|_| "us-east-1".into());
        Ok(if self.mantle {
            let path = std::env::var("ZAP_BEDROCK_MANTLE_PATH").unwrap_or_else(|_| "/v1".into());
            ensure!(
                matches!(path.as_str(), "/v1" | "/openai/v1"),
                "Expected /v1 or /openai/v1 for Mantle"
            );
            format!("https://bedrock-mantle.{region}.api.aws{path}")
        } else {
            format!("https://bedrock-runtime.{region}.amazonaws.com/openai/v1")
        })
    }
}

#[async_trait::async_trait]
impl LlmProvider for Bedrock {
    async fn send(
        &self,
        system: &str,
        messages: &[Message],
        tools: &[Value],
        mut before_output: Option<BeforeOutput>,
        _thinking_budget: u32,
    ) -> Result<ApiResponse> {
        let base = self.base()?;
        let endpoint = request::Endpoint::parse(&base)
            .ok_or_else(|| anyhow::anyhow!("Expected a regional Bedrock address"))?;
        let (api, _) = endpoint.select(&self.model);
        let mut chat = json!({"model":self.model,"stream":self.stream,
            "messages":request::history(system,messages,api)});
        if !tools.is_empty() {
            chat["tools"] = json!(OpenAiClient::encode_tools(tools));
        }
        let wire = endpoint.prepare(chat).map_err(anyhow::Error::msg)?;
        let client = self
            .client
            .as_ref()
            .map_err(|e| anyhow::anyhow!("Bedrock client: {e}"))?;
        let key = std::env::var("AWS_BEARER_TOKEN_BEDROCK").ok();
        let response = transport::post(client, &endpoint, &wire, key.as_deref()).await?;
        let mut highlighter = crate::stream_highlighter::StreamHighlighter::new();
        highlighter.suppress_print = crate::tui::channel::is_tui_mode();
        let result = transport::read(response, &wire, tools, |text| {
            if text.is_empty() {
                return;
            }
            if self.stream {
                crate::remote_channel::send_chunk(text);
            }
            if !self.suppress {
                if let Some(cb) = before_output.take() {
                    cb();
                }
                highlighter.push(text);
            }
        })
        .await?;
        if !self.suppress {
            highlighter.flush();
        }
        if let Some(cb) = before_output {
            cb();
        }
        Ok(result)
    }
}

#[cfg(test)]
mod tests;
