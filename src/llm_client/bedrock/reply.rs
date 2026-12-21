//! One completion path for whole replies and fully reconstructed streams.
use super::request::{Api, Request};
use crate::llm_client::{ApiResponse, ContentBlock, Usage};
use anyhow::{anyhow, bail, ensure, Context, Result};
use serde_json::Value;
use std::collections::HashSet;

fn usage(v: &Value) -> Option<Usage> {
    v.as_object()?;
    let count = |paths: &[&str]| {
        paths
            .iter()
            .find_map(|p| v.pointer(p)?.as_u64())
            .unwrap_or(0) as u32
    };
    Some(Usage {
        input_tokens: count(&["/input_tokens", "/inputTokens", "/prompt_tokens"]),
        output_tokens: count(&["/output_tokens", "/outputTokens", "/completion_tokens"]),
        cache_read_tokens: count(&[
            "/cache_read_input_tokens",
            "/cacheReadInputTokens",
            "/input_tokens_details/cached_tokens",
            "/prompt_tokens_details/cached_tokens",
        ]),
        cache_write_tokens: count(&[
            "/cache_creation_input_tokens",
            "/cacheWriteInputTokens",
            "/input_tokens_details/cache_write_tokens",
            "/prompt_tokens_details/cache_write_tokens",
        ]),
    })
}

pub(super) fn error(v: &Value) -> String {
    v.pointer("/error/message")
        .or_else(|| v.pointer("/response/error/message"))
        .or_else(|| v.get("message"))
        .and_then(Value::as_str)
        .unwrap_or("Bedrock did not complete the request.")
        .chars()
        .take(400)
        .collect()
}

/// Only strip *leading* private wrappers. Once visible text begins, tags
/// belong to the answer. Hold a possible opening tag across network reads.
pub(super) struct Answer {
    prefix: Option<String>,
    stripped: bool,
}

impl Answer {
    pub fn new(req: &Request) -> Self {
        Self {
            prefix: (req.api == Api::Chat
                && req.model.starts_with("openai.gpt-oss-")
                && req.model.contains(':'))
            .then(String::new),
            stripped: false,
        }
    }

    pub fn push(&mut self, piece: &str) -> String {
        let Some(buf) = self.prefix.as_mut() else {
            return piece.to_owned();
        };
        buf.push_str(piece);
        loop {
            let start = buf.trim_start();
            if "<reasoning>".starts_with(start) {
                return String::new();
            }
            if !start.starts_with("<reasoning>") {
                let visible = if self.stripped { start } else { buf.as_str() }.to_owned();
                self.prefix = None;
                return visible;
            }
            let Some(end) = buf.find("</reasoning>") else {
                return String::new();
            };
            buf.drain(..end + "</reasoning>".len());
            self.stripped = true;
        }
    }

    fn finish(self) -> Result<String> {
        let rest = self.prefix.unwrap_or_default();
        ensure!(
            !rest.trim_start().starts_with("<reasoning>"),
            "Incomplete Bedrock reasoning block"
        );
        Ok(if self.stripped {
            rest.trim_start().to_owned()
        } else {
            rest
        })
    }
}

fn tool(id: &Value, name: &Value, input: &Value) -> Result<ContentBlock> {
    let id = id
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("Missing Bedrock tool ID")?;
    let name = name
        .as_str()
        .filter(|s| !s.trim().is_empty())
        .context("Missing Bedrock tool name")?;
    ensure!(input.is_object(), "Expected object arguments for {name}");
    Ok(ContentBlock::ToolUse {
        id: id.into(),
        name: name.into(),
        input: input.clone(),
    })
}

pub(super) fn arguments(v: &Value) -> Result<Value> {
    serde_json::from_str(v.as_str().context("Missing Bedrock tool arguments")?)
        .context("Invalid JSON in Bedrock tool arguments")
}

fn validate(content: &[ContentBlock], tools: &[Value], stop: &str, api: Api) -> Result<()> {
    let mut seen = HashSet::new();
    for b in content {
        let ContentBlock::ToolUse { id, name, input } = b else {
            continue;
        };
        ensure!(seen.insert(id), "Repeated Bedrock tool ID");
        let schema = &tools
            .iter()
            .find(|t| t["name"] == *name)
            .context("Bedrock requested an undeclared tool")?["input_schema"];
        let validator =
            jsonschema::validator_for(schema).map_err(|_| anyhow!("Invalid schema for {name}"))?;
        ensure!(
            validator.is_valid(input),
            "Bedrock arguments do not match the schema for {name}"
        );
    }
    let valid = match api {
        Api::Responses => stop == "completed",
        Api::Chat => {
            if seen.is_empty() {
                stop == "stop"
            } else {
                stop == "tool_calls"
            }
        }
        _ => {
            if seen.is_empty() {
                matches!(stop, "end_turn" | "stop_sequence")
            } else {
                stop == "tool_use"
            }
        }
    };
    ensure!(
        valid,
        "Bedrock stopped with {stop} and {} tool calls. No tools were run.",
        seen.len()
    );
    Ok(())
}

pub(super) fn completion(req: &Request, v: Value, tools: &[Value]) -> Result<ApiResponse> {
    if !v["error"].is_null() {
        bail!("{}", error(&v));
    }
    let mut content = Vec::new();
    let reasoning = |block: &Value| ContentBlock::BedrockReasoning {
        route: req.route.clone(),
        block: block.clone(),
    };
    let stop = match req.api {
        Api::Chat => {
            let choice = &v["choices"][0];
            let stop = choice["finish_reason"]
                .as_str()
                .context("Missing Bedrock Chat finish reason")?;
            ensure!(
                matches!(stop, "stop" | "tool_calls"),
                "Bedrock Chat stopped with {stop}"
            );
            let m = &choice["message"];
            let mut answer = Answer::new(req);
            let visible =
                answer.push(m["content"].as_str().unwrap_or_default()) + &answer.finish()?;
            if !visible.is_empty() {
                content.push(ContentBlock::Text { text: visible });
            }
            if let Some(rc) = m["reasoning_content"].as_str().filter(|s| !s.is_empty()) {
                content.push(reasoning(&Value::from(rc)));
            }
            if !m["tool_calls"].is_null() {
                for c in m["tool_calls"]
                    .as_array()
                    .context("Invalid Chat tool batch")?
                {
                    let f = &c["function"];
                    content.push(tool(&c["id"], &f["name"], &arguments(&f["arguments"])?)?);
                }
            }
            stop
        }
        Api::Responses => {
            ensure!(
                v["status"] == "completed",
                "Bedrock Responses did not complete: {} ({})",
                v["status"],
                v["incomplete_details"]["reason"]
            );
            let mut refused = false;
            for part in v["output"].as_array().context("Missing Responses output")? {
                ensure!(
                    part["status"].is_null() || part["status"] == "completed",
                    "Incomplete Responses item"
                );
                match part["type"].as_str() {
                    Some("reasoning") => content.push(reasoning(part)),
                    Some("function_call") => content.push(tool(
                        &part["call_id"],
                        &part["name"],
                        &arguments(&part["arguments"])?,
                    )?),
                    Some("message") => {
                        for b in part["content"]
                            .as_array()
                            .context("Missing Responses message")?
                        {
                            refused |= b.get("refusal").is_some();
                            let text = b["text"]
                                .as_str()
                                .or_else(|| b["refusal"].as_str())
                                .context("Unknown Responses content")?;
                            content.push(ContentBlock::Text { text: text.into() });
                        }
                    }
                    _ => bail!("Unexpected Responses item"),
                }
            }
            ensure!(
                !refused
                    || !content
                        .iter()
                        .any(|b| matches!(b, ContentBlock::ToolUse { .. })),
                "Bedrock refused a tool turn"
            );
            "completed"
        }
        _ => {
            let (parts, stop) = if let Some(parts) = v.pointer("/output/message/content") {
                (parts, &v["stopReason"])
            } else {
                (&v["content"], &v["stop_reason"])
            };
            let stop = stop.as_str().context("Missing Bedrock stop reason")?;
            for part in parts.as_array().context("Missing Bedrock output")? {
                let block = if part.get("reasoningContent").is_some()
                    || matches!(
                        part["type"].as_str(),
                        Some("thinking" | "redacted_thinking")
                    ) {
                    reasoning(part)
                } else if let Some(call) = part.get("toolUse") {
                    tool(&call["toolUseId"], &call["name"], &call["input"])?
                } else if part["type"] == "tool_use" {
                    tool(&part["id"], &part["name"], &part["input"])?
                } else if let Some(text) = part["text"].as_str() {
                    ContentBlock::Text { text: text.into() }
                } else {
                    bail!("Unknown Bedrock output block")
                };
                content.push(block);
            }
            stop
        }
    };
    validate(&content, tools, stop, req.api)?;
    let has_tools = content
        .iter()
        .any(|b| matches!(b, ContentBlock::ToolUse { .. }));
    ensure!(
        has_tools
            || content
                .iter()
                .any(|b| matches!(b,ContentBlock::Text{text} if !text.is_empty())),
        "Bedrock returned no visible answer or tools"
    );
    Ok(ApiResponse {
        content,
        stop_reason: if has_tools { "tool_use" } else { "end_turn" }.into(),
        usage: usage(&v["usage"]),
    })
}
