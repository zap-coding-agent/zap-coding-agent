use anyhow::{bail, Result};
use futures::StreamExt;
use reqwest::{Client, Response};
use serde_json::Value;
use std::time::Duration;

use super::{
    reply,
    request::{Endpoint, Request},
    stream::Stream,
};
use crate::llm_client::{ApiResponse, ContentBlock};

pub(super) async fn post(
    http: &Client,
    endpoint: &Endpoint<'_>,
    wire: &Request,
    key: Option<&str>,
) -> Result<Response> {
    let body = wire.body.to_string();
    let response = super::super::retry_request(|| async {
        let headers = endpoint
            .headers(wire.api, &wire.url, Some(&body), key)
            .await
            .map_err(anyhow::Error::msg)?;
        let mut request = http.post(&wire.url);
        for (name, value) in headers {
            request = request.header(name, value);
        }
        Ok(request.body(body.clone()).send().await?)
    })
    .await?;
    if !response.status().is_success() {
        let status = response.status();
        bail!(
            "Bedrock returned {status}: {}",
            response.text().await?.chars().take(500).collect::<String>()
        );
    }
    Ok(response)
}

pub(super) async fn read(
    response: Response,
    wire: &Request,
    tools: &[Value],
    mut output: impl FnMut(&str),
) -> Result<ApiResponse> {
    let mut displayed = String::new();
    let result = if wire.stream {
        let idle = Duration::from_secs(
            std::env::var("AGENT_STREAM_IDLE_SECS")
                .ok()
                .and_then(|s| s.parse().ok())
                .unwrap_or(600),
        );
        let mut source = response.bytes_stream();
        let mut decoder = Stream::new(wire);
        while let Some(chunk) = tokio::time::timeout(idle, source.next())
            .await
            .map_err(|_| anyhow::anyhow!("Bedrock stream idle for {}s", idle.as_secs()))?
        {
            let text = decoder.feed(&chunk?)?;
            if !text.is_empty() {
                output(&text);
                displayed.push_str(&text);
            }
        }
        decoder.end(tools)?
    } else {
        reply::completion(
            wire,
            serde_json::from_slice(&response.bytes().await?)?,
            tools,
        )?
    };
    // A final Responses item can include text that had no delta.
    let text: String = result
        .content
        .iter()
        .filter_map(|b| match b {
            ContentBlock::Text { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let rest = text
        .strip_prefix(&displayed)
        .ok_or_else(|| anyhow::anyhow!("Bedrock stream disagrees with final text"))?;
    if !rest.is_empty() {
        output(rest);
    }
    Ok(result)
}
