//! Incremental text previews. Calls stay private until the entire response
//! has been reconstructed and validated by the same decoder as a regular reply.
use super::{
    reply::{self, Answer},
    request::{Api, Request},
};
use crate::llm_client::ApiResponse;
use anyhow::{bail, ensure, Context, Result};
use aws_smithy_eventstream::frame::{DecodedFrame, MessageFrameDecoder};
use base64::{engine::general_purpose::STANDARD, Engine};
use bytes::BytesMut;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub(super) const EVENT_LIMIT: usize = 4 * 1024 * 1024;

#[derive(Default)]
struct Part {
    item: Value,
    arguments: String,
    closed: bool,
}

fn append(field: &mut Value, piece: &Value) -> Result<()> {
    let s = piece.as_str().context("Expected a string delta")?;
    if field.is_null() {
        *field = json!("");
    }
    let Value::String(buf) = field else {
        bail!("Invalid Bedrock delta target")
    };
    buf.push_str(s);
    Ok(())
}

impl Part {
    fn start(&mut self, item: Value) -> Result<()> {
        ensure!(
            self.item.is_null() && !self.closed,
            "Repeated Bedrock block index"
        );
        self.item = item;
        Ok(())
    }

    fn native_delta(&mut self, d: &Value, preview: &mut String) -> Result<()> {
        ensure!(!self.closed, "Delta after block stop");
        if let Some(piece) = d.get("text") {
            append(&mut self.item["text"], piece)?;
            preview.push_str(piece.as_str().unwrap());
        } else if let Some(piece) = d
            .get("partial_json")
            .or_else(|| d.pointer("/toolUse/input"))
        {
            ensure!(
                self.item["type"] == "tool_use" || self.item.get("toolUse").is_some(),
                "Arguments without tool"
            );
            self.arguments
                .push_str(piece.as_str().context("Invalid tool fragment")?);
        } else if let Some(t) = d.get("thinking") {
            append(&mut self.item["thinking"], t)?;
        } else if let Some(s) = d.get("signature") {
            append(&mut self.item["signature"], s)?;
        } else if let Some(r) = d.get("reasoningContent") {
            let block = &mut self.item["reasoningContent"];
            if let Some(bytes) = r.get("redactedContent") {
                let mut data = STANDARD.decode(block["redactedContent"].as_str().unwrap_or(""))?;
                data.extend(
                    STANDARD.decode(bytes.as_str().context("Invalid redacted reasoning")?)?,
                );
                block["redactedContent"] = json!(STANDARD.encode(data));
            } else {
                for key in ["text", "signature"] {
                    if let Some(s) = r.get(key) {
                        append(&mut block["reasoningText"][key], s)?;
                    }
                }
            }
        } else {
            bail!("Unknown Bedrock content delta")
        }
        Ok(())
    }

    fn close_native(&mut self) -> Result<()> {
        ensure!(!self.closed, "Repeated Bedrock block stop");
        self.closed = true;
        if self.item["type"] == "tool_use" || self.item.get("toolUse").is_some() {
            let tool = if self.item["type"] == "tool_use" {
                &mut self.item
            } else {
                &mut self.item["toolUse"]
            };
            if !self.arguments.is_empty() {
                let parsed: Value =
                    serde_json::from_str(&self.arguments).context("Invalid tool input")?;
                ensure!(
                    tool["input"].is_null()
                        || tool["input"] == json!({})
                        || tool["input"] == parsed,
                    "Conflicting tool inputs"
                );
                tool["input"] = parsed;
            } else if tool.get("input").is_none() {
                // Converse can omit deltas for a parameterless call.
                tool["input"] = json!({});
            }
        }
        Ok(())
    }

    // Responses may provide arguments at start, in deltas, in a done
    // event, or in the terminal snapshot. Never concatenate snapshots.
    fn reconcile(&mut self, mut item: Value) -> Result<()> {
        ensure!(item.is_object(), "Missing Responses item");
        if let Some(previous) = self.item.get("type") {
            ensure!(item["type"] == *previous, "Responses item changed type");
        }
        if item["type"] == "reasoning" {
            for field in ["id", "encrypted_content"] {
                if !self.item[field].is_null() {
                    ensure!(
                        item[field].is_null() || item[field] == self.item[field],
                        "Conflicting Responses reasoning state"
                    );
                    item[field] = self.item[field].clone();
                }
            }
        }
        if self.item["type"] == "function_call" || item["type"] == "function_call" {
            for key in ["type", "call_id", "name", "id"] {
                if !self.item[key].is_null() {
                    if item[key].is_null() {
                        item[key] = self.item[key].clone();
                    }
                    ensure!(
                        self.item[key] == item[key],
                        "Conflicting Responses call identity"
                    );
                }
            }
            let mut input = None;
            for source in [
                &self.item["arguments"],
                &Value::String(self.arguments.clone()),
                &item["arguments"],
            ] {
                if source.is_null() || source == "" {
                    continue;
                }
                let parsed = reply::arguments(source)?;
                ensure!(
                    input.as_ref().is_none_or(|prior| prior == &parsed),
                    "Conflicting Responses arguments"
                );
                input = Some(parsed);
            }
            if let Some(input) = input {
                item["arguments"] = json!(input.to_string());
            }
            self.arguments.clear();
        }
        self.item = item;
        Ok(())
    }
}

pub(super) struct Stream<'a> {
    req: &'a Request,
    frames: MessageFrameDecoder,
    pending: BytesMut,
    data: String,
    answer: Answer,
    parts: BTreeMap<u64, Part>,
    chat: Value,
    usage: Value,
    stop: Option<String>,
    ended: bool,
    metadata: bool,
}

impl<'a> Stream<'a> {
    pub fn new(req: &'a Request) -> Self {
        Self {
            req,
            frames: MessageFrameDecoder::new(),
            pending: BytesMut::new(),
            data: String::new(),
            answer: Answer::new(req),
            parts: BTreeMap::new(),
            chat: json!({}),
            usage: Value::Null,
            stop: None,
            ended: false,
            metadata: false,
        }
    }

    pub fn feed(&mut self, bytes: &[u8]) -> Result<String> {
        let mut preview = String::new();
        if matches!(self.req.api, Api::Converse | Api::Invoke) {
            self.pending.extend_from_slice(bytes);
            while let DecodedFrame::Complete(frame) = self.frames.decode_frame(&mut self.pending)? {
                let header = |name: &str| {
                    frame
                        .headers()
                        .iter()
                        .find(|h| h.name().as_str() == name)
                        .and_then(|h| h.value().as_string().ok())
                        .map(|s| s.as_str())
                        .unwrap_or_default()
                };
                let raw: Value = serde_json::from_slice(frame.payload())?;
                ensure!(
                    header(":message-type") == "event",
                    "Bedrock stream error: {}",
                    reply::error(&raw)
                );
                if self.req.api == Api::Invoke {
                    let bytes = STANDARD
                        .decode(raw["bytes"].as_str().context("Missing Invoke payload")?)?;
                    let payload: Value = serde_json::from_slice(&bytes)?;
                    if let Some((kind, inner)) = payload.as_object().and_then(|o| {
                        o.iter().find(|(k, _)| {
                            k.starts_with("contentBlock")
                                || matches!(k.as_str(), "messageStart" | "messageStop" | "metadata")
                        })
                    }) {
                        self.event(kind, inner, &mut preview)?;
                    } else {
                        self.event("", &payload, &mut preview)?;
                    }
                } else {
                    self.event(header(":event-type"), &raw, &mut preview)?;
                }
            }
        } else {
            for piece in bytes.split_inclusive(|&c| c == b'\n') {
                ensure!(
                    self.pending.len() + self.data.len() + piece.len() <= EVENT_LIMIT,
                    "Bedrock SSE event too large"
                );
                self.pending.extend_from_slice(piece);
                if !piece.ends_with(b"\n") {
                    continue;
                }
                let line = self.pending.split();
                let line = std::str::from_utf8(&line)?.trim_end_matches(['\n', '\r']);
                if line.is_empty() {
                    let data = std::mem::take(&mut self.data);
                    let data = data.trim();
                    if data == "[DONE]" {
                        ensure!(
                            self.req.api == Api::Chat || self.ended,
                            "Missing Bedrock terminal event"
                        );
                        self.ended = true;
                    } else if !data.is_empty() {
                        self.event("", &serde_json::from_str(data)?, &mut preview)?;
                    }
                } else if let Some(s) = line.strip_prefix("data:") {
                    self.data.push_str(s.strip_prefix(' ').unwrap_or(s));
                    self.data.push('\n');
                }
            }
        }
        Ok(preview)
    }

    fn chat_event(&mut self, e: &Value, preview: &mut String) -> Result<()> {
        let Some(c) = e.pointer("/choices/0") else {
            ensure!(e["usage"].is_object(), "Missing Chat choice");
            // Mantle can close after the requested usage-only trailer without
            // [DONE]. The trailer alone can never supply a model finish.
            if self.req.url.starts_with("https://bedrock-mantle.")
                && self.stop.is_some()
                && e["choices"].as_array().is_some_and(Vec::is_empty)
                && e["usage"]["completion_tokens"].is_u64()
            {
                self.ended = true;
            }
            return Ok(());
        };
        ensure!(self.stop.is_none(), "Chat data after finish");
        let d = &c["delta"];
        if let Some(text) = d["content"].as_str() {
            append(&mut self.chat["content"], &d["content"])?;
            preview.push_str(&self.answer.push(text));
        }
        if let Some(s) = d.get("reasoning_content").filter(|v| !v.is_null()) {
            append(&mut self.chat["reasoning_content"], s)?;
        }
        if !d["tool_calls"].is_null() {
            for c in d["tool_calls"]
                .as_array()
                .context("Invalid Chat call batch")?
            {
                let part = self
                    .parts
                    .entry(c["index"].as_u64().context("Missing Chat tool index")?)
                    .or_default();
                if !c["id"].is_null() {
                    part.start(json!({"id":c["id"],"function":{}}))?;
                }
                ensure!(!part.item.is_null(), "Chat delta without call ID");
                for key in ["name", "arguments"] {
                    if let Some(piece) = c["function"].get(key).filter(|v| !v.is_null()) {
                        append(&mut part.item["function"][key], piece)?;
                    }
                }
            }
        }
        self.stop = c["finish_reason"].as_str().map(String::from);
        Ok(())
    }

    pub(super) fn event(&mut self, kind: &str, e: &Value, preview: &mut String) -> Result<()> {
        let kind = e["type"].as_str().unwrap_or(kind);
        if !e["error"].is_null() || matches!(kind, "error" | "response.failed") {
            bail!("{}", reply::error(e));
        }
        ensure!(
            !self.ended || kind == "metadata",
            "Unexpected data after Bedrock stop"
        );
        for u in [&e["usage"], &e["message"]["usage"], &e["response"]["usage"]] {
            if let Some(src) = u.as_object() {
                if self.usage.is_null() {
                    self.usage = json!({});
                }
                self.usage.as_object_mut().unwrap().extend(src.clone());
            }
        }
        if self.req.api == Api::Chat {
            return self.chat_event(e, preview);
        }
        let index = || {
            ["index", "contentBlockIndex", "output_index"]
                .iter()
                .find_map(|k| e[*k].as_u64())
                .context("Missing Bedrock block index")
        };
        match kind {
            "content_block_start" | "contentBlockStart" => {
                let item = if kind == "content_block_start" {
                    &e["content_block"]
                } else {
                    &e["start"]
                };
                self.parts
                    .entry(index()?)
                    .or_default()
                    .start(item.clone())?;
            }
            "content_block_delta" | "contentBlockDelta" => self
                .parts
                .entry(index()?)
                .or_default()
                .native_delta(&e["delta"], preview)?,
            "content_block_stop" | "contentBlockStop" => self
                .parts
                .get_mut(&index()?)
                .context("Stop without content")?
                .close_native()?,
            "message_delta" => self.stop = e["delta"]["stop_reason"].as_str().map(String::from),
            "message_stop" => self.ended = true,
            "messageStop" => {
                self.stop = e["stopReason"].as_str().map(String::from);
                self.ended = true;
            }
            "metadata" => self.metadata = self.ended && e["usage"].is_object(),
            "response.output_text.delta" | "response.refusal.delta" => {
                preview.push_str(e["delta"].as_str().context("Invalid text delta")?)
            }
            "response.output_item.added" => self
                .parts
                .entry(index()?)
                .or_default()
                .start(e["item"].clone())?,
            "response.function_call_arguments.delta" | "response.function_call_arguments.done" => {
                let part = self
                    .parts
                    .get_mut(&index()?)
                    .context("Arguments before Responses call")?;
                ensure!(
                    !part.closed && part.item["type"] == "function_call",
                    "Invalid Responses argument index"
                );
                if kind.ends_with(".delta") {
                    part.arguments
                        .push_str(e["delta"].as_str().context("Invalid argument delta")?);
                } else {
                    part.reconcile(json!({"type":"function_call","arguments":e["arguments"]}))?;
                }
            }
            "response.output_item.done" => {
                let part = self.parts.entry(index()?).or_default();
                ensure!(!part.closed, "Repeated Responses output item");
                part.reconcile(e["item"].clone())?;
                part.closed = true;
            }
            "response.completed" => {
                let response = &e["response"];
                ensure!(
                    response["status"] == "completed",
                    "Unexpected Responses status"
                );
                if let Some(output) = response["output"].as_array() {
                    for (i, item) in output.iter().enumerate() {
                        let part = self.parts.entry(i as u64).or_default();
                        part.reconcile(item.clone())?;
                        part.closed = true;
                    }
                    ensure!(
                        output.len() == self.parts.len(),
                        "Incomplete Responses output"
                    );
                }
                self.stop = Some("completed".into());
                self.ended = true;
            }
            "response.incomplete" => bail!(
                "Incomplete Bedrock response: {}",
                e["response"]["incomplete_details"]["reason"]
            ),
            _ => {}
        }
        Ok(())
    }

    pub fn end(self, tools: &[Value]) -> Result<ApiResponse> {
        ensure!(
            self.ended && self.pending.is_empty() && self.data.is_empty(),
            "Bedrock stream ended before the final event"
        );
        let stop = self.stop.context("Missing Bedrock model finish reason")?;
        if self.req.api == Api::Converse {
            ensure!(self.metadata, "Missing Converse usage metadata");
        }
        if self.req.api != Api::Chat {
            ensure!(
                self.parts.values().all(|part| part.closed),
                "Unfinished Bedrock content block"
            );
        }
        let parts: Vec<_> = self.parts.into_values().map(|p| p.item).collect();
        let mut v = match self.req.api {
            Api::Chat => {
                let mut message = self.chat;
                if !parts.is_empty() {
                    message["tool_calls"] = json!(parts);
                }
                json!({"choices":[{"message":message,"finish_reason":stop}]})
            }
            Api::Responses => json!({"output":parts,"status":stop}),
            _ => json!({"content":parts,"stop_reason":stop}),
        };
        v["usage"] = self.usage;
        reply::completion(self.req, v, tools)
    }
}
