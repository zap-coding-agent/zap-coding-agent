use anyhow::{anyhow, bail, Result};
use futures::StreamExt;
use reqwest::{Client, Response};
use serde_json::Value;

use super::{reply, request::Endpoint};

/// Rebuild the headers for every send, including any retry. AWS signs the
/// serialized payload, so do not let an HTTP client re-encode it afterwards.
pub(super) async fn post(
    http: &Client,
    base: &str,
    key: Option<&str>,
    chat: Value,
) -> Result<Response> {
    let endpoint =
        Endpoint::parse(base).ok_or_else(|| anyhow!("Expected a regional Bedrock address"))?;
    let wire = endpoint.prepare(chat).map_err(anyhow::Error::msg)?;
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
    if !wire.stream {
        let json =
            reply::completion(&wire, &response.bytes().await?).map_err(anyhow::Error::msg)?;
        return Ok(http::Response::builder()
            .header("content-type", "application/json")
            .body(json)?
            .into());
    }
    let initial = (response.bytes_stream(), Some(reply::Stream::new(&wire)));
    let events = futures::stream::try_unfold(initial, |(mut source, state)| async move {
        let Some(mut decoder) = state else {
            return Ok::<_, anyhow::Error>(None);
        };
        while let Some(chunk) = source.next().await {
            let events = decoder.feed(&chunk?).map_err(anyhow::Error::msg)?;
            if !events.is_empty() {
                return Ok(Some((events, (source, Some(decoder)))));
            }
        }
        let end = decoder.end().map_err(anyhow::Error::msg)?;
        Ok(Some((end, (source, None))))
    });
    Ok(http::Response::builder()
        .header("content-type", "text/event-stream")
        .body(reqwest::Body::wrap_stream(events))?
        .into())
}
