use anyhow::{Context, Result};
use async_trait::async_trait;
use futures::StreamExt;

use super::{
    ApiResponse, BeforeOutput, ContentBlock, Message, Usage,
    build_curl_block, check_text_mode_tool_call, normalize_openai_url, redact_token,
    send_with_retry, unbound, LlmProvider,
};

/// Per-tool-call accumulator for the OpenAI SSE stream.
#[derive(Default)]
struct OaiToolAccum {
    id: String,
    name: String,
    arguments: String,
}

pub(super) struct OpenAiClient {
    http: reqwest::Client,
    pub(super) credential: super::CredentialProvider,
    model: String,
    url: String,
    suppress_stream: bool,
    disable_stream: bool,
    image_support: bool,
    /// Auth header name — "Authorization" (default) or "x-goog-api-key" (Gemini API keys).
    pub(super) auth_header: String,
    /// Arbitrary extra headers sent on every request (e.g. gateway routing headers).
    extra_headers: Vec<(String, String)>,
    /// True when the endpoint is Ollama (port 11434 or explicit "ollama" in URL).
    /// Enables num_ctx injection and message-alternation collapsing.
    is_ollama: bool,
    is_unbound: bool,
    /// num_ctx to inject for Ollama — defaults to 8192, overridden by context_window config.
    ollama_num_ctx: u32,
}

impl OpenAiClient {
    #[allow(clippy::too_many_arguments)]
    pub(super) fn new(
        credential: super::CredentialProvider,
        model: String,
        base_url: Option<String>,
        suppress_stream: bool,
        disable_stream: bool,
        auth_header: Option<String>,
        extra_headers: Vec<(String, String)>,
        ollama_num_ctx: Option<u32>,
    ) -> Self {
        let url = normalize_openai_url(base_url.as_deref());
        let image_support = if url.contains("deepseek.com") {
            false
        } else {
            let is_local = url.contains("localhost") || url.contains("127.0.0.1");
            if is_local { super::local_model_supports_vision(&model) } else { true }
        };
        let is_ollama = url.contains(":11434") || url.contains("ollama");
        let auth_header = auth_header.unwrap_or_else(|| "Authorization".to_string());
        Self {
            http: crate::http::client().clone(),
            credential,
            model,
            url,
            suppress_stream,
            disable_stream,
            image_support,
            auth_header,
            extra_headers,
            is_ollama,
            is_unbound: false,
            ollama_num_ctx: ollama_num_ctx.unwrap_or(8192),
        }
    }

    pub(super) fn unbound(model: String, suppress: bool, disable_stream: bool) -> Self {
        Self {
            is_unbound: true,
            ..Self::new(
                super::CredentialProvider::Static(unbound::key().unwrap_or_default()),
                model, Some(unbound::BASE_URL.into()), suppress, disable_stream, None, vec![], None,
            )
        }
    }

    /// Collapse consecutive messages with the same role into one.
    ///
    /// Gemma and Mistral-family chat templates require strictly alternating
    /// user/assistant turns. When tool results or user messages stack up back-to-back
    /// (e.g. after a mid-session provider switch), the model's Jinja template raises
    /// "conversation roles must alternate". Merging keeps the token ordering intact.
    fn collapse_consecutive_roles(msgs: &mut Vec<serde_json::Value>) {
        let mut i = 0;
        while i + 1 < msgs.len() {
            let role_cur  = msgs[i]["role"].as_str().unwrap_or("").to_string();
            let role_next = msgs[i + 1]["role"].as_str().unwrap_or("").to_string();
            if role_cur == role_next && (role_cur == "user" || role_cur == "assistant") {
                // Merge content arrays / strings.
                let next_content = msgs[i + 1]["content"].clone();
                let cur_content  = msgs[i]["content"].clone();
                let merged = match (cur_content, next_content) {
                    (serde_json::Value::Array(mut a), serde_json::Value::Array(b)) => {
                        a.extend(b);
                        serde_json::Value::Array(a)
                    }
                    (serde_json::Value::String(a), serde_json::Value::String(b)) => {
                        serde_json::Value::String(format!("{a}\n{b}"))
                    }
                    (serde_json::Value::Array(mut a), serde_json::Value::String(s)) => {
                        a.push(serde_json::json!({"type": "text", "text": s}));
                        serde_json::Value::Array(a)
                    }
                    (serde_json::Value::String(s), serde_json::Value::Array(mut b)) => {
                        b.insert(0, serde_json::json!({"type": "text", "text": s}));
                        serde_json::Value::Array(b)
                    }
                    (a, _) => a, // fallback: keep current
                };
                msgs[i]["content"] = merged;
                msgs.remove(i + 1);
                // Don't advance i — the merged message may now collide with the next one.
            } else {
                i += 1;
            }
        }
    }

    fn encode_messages(&self, system: &str, messages: &[Message]) -> Vec<serde_json::Value> {
        let mut out = vec![serde_json::json!({ "role": "system", "content": system })];

        let last_user_idx = messages.iter().rposition(|m| m.role == "user");

        for (idx, msg) in messages.iter().enumerate() {
            match msg.role.as_str() {
                "user" => {
                    let tool_results: Vec<&ContentBlock> = msg
                        .content
                        .iter()
                        .filter(|b| matches!(b, ContentBlock::ToolResult { .. }))
                        .collect();

                    if tool_results.is_empty() {
                        let parts: Vec<serde_json::Value> = msg.content.iter().filter_map(|b| {
                            match b {
                                ContentBlock::Text { text } =>
                                    Some(serde_json::json!({ "type": "text", "text": text })),
                                ContentBlock::Image { media_type, data } => {
                                    if self.image_support {
                                        Some(serde_json::json!({ "type": "image_url", "image_url": { "url": format!("data:{};base64,{}", media_type, data) } }))
                                    } else {
                                        None
                                    }
                                }
                                _ => None,
                            }
                        }).collect();

                        if !self.image_support
                            && parts.len() < msg.content.len()
                            && Some(idx) == last_user_idx
                        {
                            let dropped = msg.content.iter()
                                .filter(|b| matches!(b, ContentBlock::Image { .. }))
                                .count();
                            let warn = format!(
                                "✗ Dropped {dropped} image block(s) — '{}' does not appear to \
                                 support vision. Switch to a vision-capable model (Claude, GPT-4o, \
                                 Gemini, LLaVA).", self.url);
                            crate::zap_warn!("{}", warn);
                            if crate::tui::channel::is_tui_mode() {
                                crate::tui::channel::tui_send(
                                    crate::tui::channel::TuiEvent::Warning(warn),
                                );
                            }
                        }

                        let content = if parts.len() == 1 {
                            if let serde_json::Value::String(_) = &parts[0] {
                                parts[0].clone()
                            } else if let Some(t) = parts[0].get("text").and_then(|v| v.as_str()) {
                                serde_json::Value::String(t.to_string())
                            } else {
                                serde_json::Value::Array(parts)
                            }
                        } else {
                            serde_json::Value::Array(parts)
                        };

                        out.push(serde_json::json!({ "role": "user", "content": content }));
                    } else {
                        for block in tool_results {
                            if let ContentBlock::ToolResult { tool_use_id, content } = block {
                                out.push(serde_json::json!({
                                    "role": "tool",
                                    "tool_call_id": tool_use_id,
                                    "content": content,
                                }));
                            }
                        }
                    }
                }
                "assistant" => {
                    let reasoning = msg.content.iter().find_map(|b| {
                        if let ContentBlock::Reasoning { content } = b { Some(content.clone()) } else { None }
                    });
                    let text = msg.content.iter().find_map(|b| {
                        if let ContentBlock::Text { text } = b { Some(text.clone()) } else { None }
                    });

                    let tool_calls: Vec<serde_json::Value> = msg
                        .content
                        .iter()
                        .filter_map(|b| {
                            if let ContentBlock::ToolUse { id, name, input } = b {
                                Some(serde_json::json!({
                                    "id": id,
                                    "type": "function",
                                    "function": {
                                        "name": name,
                                        "arguments": serde_json::to_string(input)
                                            .unwrap_or_default(),
                                    }
                                }))
                            } else {
                                None
                            }
                        })
                        .collect();

                    let mut m = serde_json::json!({ "role": "assistant" });
                    m["content"] = text.map(serde_json::Value::String)
                        .unwrap_or(serde_json::Value::Null);
                    if !tool_calls.is_empty() {
                        m["tool_calls"] = serde_json::json!(tool_calls);
                    }
                    if let Some(rc) = reasoning {
                        m["reasoning_content"] = serde_json::Value::String(rc);
                    }
                    out.push(m);
                }
                _ => {}
            }
        }
        out
    }

    async fn post(&self, body_bytes: &[u8]) -> Result<reqwest::Response> {
        // Fetch the credential (static key or gcloud ADC token).
        let api_key = self.credential.get().map_err(|e| anyhow::anyhow!("{e}"))?;

        // Never put the environment key in the diagnostic curl command. Use a
        // single idempotency key for all HTTP retries of this logical request.
        let mut idempotency_key = None;
        if self.is_unbound {
            anyhow::ensure!(!api_key.is_empty(), "{}", unbound::MISSING_KEY);
            anyhow::ensure!(unbound::valid_id(&self.model), "Select an Unbound AI model with /provider.");
            let mut bytes = [0; 16];
            getrandom::getrandom(&mut bytes).map_err(|e| anyhow::anyhow!("Cannot generate request ID: {e}"))?;
            idempotency_key = Some(format!("{:032x}", u128::from_be_bytes(bytes)));
        } else if let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(body_bytes) {
            let n = v["tools"].as_array().map(|t| t.len()).unwrap_or(0);

            let auth_val = if api_key.is_empty() {
                String::new()
            } else if self.auth_header == "Authorization" {
                format!("Bearer {}", api_key)
            } else {
                // Custom header like x-goog-api-key — value is the key directly.
                api_key.clone()
            };
            let curl = if auth_val.is_empty() {
                build_curl_block("openai", &self.url, &self.auth_header, "", &v)
            } else {
                build_curl_block("openai", &self.url, &self.auth_header, &auth_val, &v)
            };

            if n > 0 {
                v["tools"] = serde_json::json!(format!("<{n} tools — omitted>"));
            }
            if let Ok(pretty) = serde_json::to_string_pretty(&v) {
                let auth_line = if auth_val.is_empty() {
                    "(no auth)".to_string()
                } else {
                    format!("{}: {}", self.auth_header, redact_token(&auth_val))
                };
                let extra_lines: String = self.extra_headers.iter()
                    .map(|(k, v)| format!("\n{k}: {v}"))
                    .collect();
                crate::log::write_llm(
                    "REQUEST [openai]",
                    &format!("POST {}\n{}{}\n\n{}{}", self.url, auth_line, extra_lines, pretty, curl),
                );
            }
        }

        let auth_header = &self.auth_header;
        let extra_headers = &self.extra_headers;
        send_with_retry(&self.http, |http| {
            let mut req = http
                .post(&self.url)
                .header("content-type", "application/json")
                .body(body_bytes.to_vec());
            // Streaming responses are read incrementally — the client's global total
            // timeout would kill long generations (and local-model prompt processing,
            // which can take minutes before the first byte). Idle detection in the
            // stream loop below handles stuck servers instead.
            if !self.disable_stream {
                req = req.timeout(std::time::Duration::from_secs(3600));
            }
            // GcloudAdc always sends Authorization header (even empty) — Gemini accepts
            // "Bearer " (empty token) but rejects missing auth entirely (returns 400).
            let send_header = !api_key.is_empty() || self.credential.always_send_auth_header();
            if send_header {
                let value = if auth_header == "Authorization" {
                    format!("Bearer {}", api_key)
                } else {
                    api_key.clone()
                };
                req = req.header(auth_header.as_str(), &value);
            }
            if let Some(key) = &idempotency_key {
                req = req.header("Idempotency-Key", key);
            }
            for (name, value) in extra_headers {
                req = req.header(name.as_str(), value.as_str());
            }
            req
        })
        .await
        .context("failed to reach OpenAI-compatible API")
    }

    pub(super) fn encode_tools(tools: &[serde_json::Value]) -> Vec<serde_json::Value> {
        tools
            .iter()
            .map(|t| serde_json::json!({
                "type": "function",
                "function": {
                    "name": t["name"],
                    "description": t["description"],
                    "parameters": t["input_schema"],
                }
            }))
            .collect()
    }
}

#[async_trait]
impl LlmProvider for OpenAiClient {
    async fn send(
        &self,
        system: &str,
        messages: &[Message],
        tools: &[serde_json::Value],
        before_output: Option<BeforeOutput>,
        _thinking_budget: u32,
    ) -> Result<ApiResponse> {
        let mut before_output = before_output;
        let mut highlighter = crate::stream_highlighter::StreamHighlighter::new();
        highlighter.suppress_print = crate::tui::channel::is_tui_mode();
        let mut oai_messages = self.encode_messages(system, messages);

        // Gemma / Mistral-family chat templates require strictly alternating
        // user/assistant turns. Collapse any consecutive same-role messages that
        // can arise from mid-session provider switches or multi-message tool rounds.
        if self.is_ollama {
            Self::collapse_consecutive_roles(&mut oai_messages);
        }

        let oai_tools = Self::encode_tools(tools);

        let mut body = if self.disable_stream {
            serde_json::json!({
                "model": self.model,
                "messages": oai_messages,
                "stream": false,
            })
        } else {
            serde_json::json!({
                "model": self.model,
                "messages": oai_messages,
                "stream": true,
                "stream_options": { "include_usage": true },
            })
        };
        if !oai_tools.is_empty() {
            body["tools"] = serde_json::json!(oai_tools);
        }
        // Ollama defaults to a very small context window (often 2048 tokens) which
        // is less than zap's system prompt alone. Set num_ctx to 8192 so the model
        // actually has room for a useful conversation.
        if self.is_ollama {
            body["num_ctx"] = serde_json::json!(self.ollama_num_ctx);
        }
        let body_bytes = serde_json::to_vec(&body).context("failed to serialize request")?;

        let tools_were_sent = !oai_tools.is_empty();

        let resp = self.post(&body_bytes).await?;

        if !resp.status().is_success() {
            let status = resp.status();
            if self.is_unbound {
                anyhow::bail!("{}", unbound::http_error(status));
            }
            let text = resp.text().await.unwrap_or_default();
            crate::log::write_llm("ERROR [openai]", &format!("HTTP {} — {}", status, text));
            check_text_mode_tool_call(&text, tools_were_sent);
            anyhow::bail!("OpenAI API returned {} (url: {}): {}", status, self.url, text);
        }

        let (content, stop_reason, usage) = if self.disable_stream {
            let text = resp.text().await.context("failed to read OpenAI response")?;
            let json: serde_json::Value = serde_json::from_str(&text)
                .context("failed to parse OpenAI JSON response")?;

            if self.is_unbound && (!json["error"].is_null() || !json["choices"][0]["message"].is_object()) {
                anyhow::bail!("Invalid Unbound AI chat response.");
            }
            let choice = &json["choices"][0];
            let message = &choice["message"];
            let finish_reason = choice["finish_reason"].as_str().unwrap_or("stop").to_string();

            let mut content: Vec<ContentBlock> = Vec::new();
            // "reasoning_content" = DeepSeek/OpenRouter; "reasoning" = Ollama thinking models
            let reasoning_text = message["reasoning_content"].as_str()
                .or_else(|| message["reasoning"].as_str());
            if let Some(rc) = reasoning_text {
                if !rc.is_empty() {
                    content.push(ContentBlock::Reasoning { content: rc.to_string() });
                }
            }
            if let Some(t) = message["content"].as_str() {
                if !t.is_empty() {
                    if !self.suppress_stream {
                        if let Some(cb) = before_output.take() { cb(); }
                        highlighter.push(t);
                        highlighter.flush();
                    }
                    content.push(ContentBlock::Text { text: t.to_string() });
                }
            }
            if let Some(tool_calls) = message["tool_calls"].as_array() {
                for tc in tool_calls {
                    let id    = tc["id"].as_str().unwrap_or("").to_string();
                    let name  = tc["function"]["name"].as_str().unwrap_or("").to_string();
                    let args  = tc["function"]["arguments"].as_str().unwrap_or("{}");
                    let input: serde_json::Value =
                        serde_json::from_str(args).unwrap_or(serde_json::json!({}));
                    content.push(ContentBlock::ToolUse { id, name, input });
                }
            }

            // Recover Mistral-family native `[TOOL_CALLS]name[ARGS]{json}` markers
            // leaked into content. Fast no-op for frontier models (Claude/GPT/Gemini).
            let mut recovered_mistral = 0usize;
            if let Some(t) = message["content"].as_str() {
                for (name, input) in crate::llm_client::parse_mistral_tool_calls(t) {
                    content.push(ContentBlock::ToolUse {
                        id: format!("mistral_recovered_{}", recovered_mistral),
                        name, input,
                    });
                    recovered_mistral += 1;
                }
            }

            if message["tool_calls"].is_null() && recovered_mistral == 0 && finish_reason == "stop" {
                if let Some(t) = message["content"].as_str() {
                    check_text_mode_tool_call(t, tools_were_sent);
                }
            }

            let usage_acc = if let Some(u) = json["usage"].as_object() {
                Usage {
                    input_tokens:  u.get("prompt_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                    output_tokens: u.get("completion_tokens").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
                    ..Usage::default()
                }
            } else {
                Usage::default()
            };

            if let Some(cb) = before_output.take() { cb(); }

            // If we recovered Mistral markers, the agent loop must continue —
            // override finish_reason which the model itself set to "stop".
            let stop_reason = if recovered_mistral > 0 || finish_reason == "tool_calls" {
                "tool_use".to_string()
            } else {
                "end_turn".to_string()
            };
            let usage = if usage_acc.input_tokens > 0 || usage_acc.output_tokens > 0 {
                Some(usage_acc)
            } else {
                None
            };
            (content, stop_reason, usage)
        } else {
            let mut stream = resp.bytes_stream();
            let mut buf = String::new();
            let mut text_acc = String::new();
            let mut reasoning_acc = String::new();
            let mut tool_accums: std::collections::HashMap<usize, OaiToolAccum> = Default::default();
            let mut finish_reason = "stop".to_string();
            let mut usage_acc = Usage::default();

            // Idle-based stream watchdog. Local models (LM Studio, Ollama) send no
            // bytes while prompt processing — that silence is normal and can last
            // minutes on a big prompt, so it must not be treated as a dropped stream.
            // A stuck server is detected by idle time, and the user sees progress
            // notices while waiting for the first token instead of a silent spinner.
            let idle_limit_secs = std::env::var("AGENT_STREAM_IDLE_SECS")
                .ok()
                .and_then(|v| v.parse::<u64>().ok())
                .unwrap_or(600);
            let approx_prompt_ktokens = body_bytes.len() / 4 / 1000;
            let wait_start = std::time::Instant::now();
            let mut last_data = std::time::Instant::now();
            let mut first_data_seen = false;
            let mut next_notice_secs: u64 = 20;

            'outer: loop {
                let chunk = match tokio::time::timeout(
                    std::time::Duration::from_secs(10),
                    stream.next(),
                ).await {
                    Ok(Some(c)) => c,
                    Ok(None) if self.is_unbound => anyhow::bail!("Unbound AI stream ended before [DONE]. Check usage before retrying."),
                    Ok(None) => break 'outer,
                    Err(_elapsed) => {
                        let idle = last_data.elapsed().as_secs();
                        if idle >= idle_limit_secs {
                            anyhow::bail!(
                                "model produced no data for {idle}s (idle limit {idle_limit_secs}s) — \
                                 the server looks stuck. Raise with AGENT_STREAM_IDLE_SECS if your \
                                 local model legitimately needs longer."
                            );
                        }
                        if !first_data_seen {
                            let waited = wait_start.elapsed().as_secs();
                            if waited >= next_notice_secs {
                                next_notice_secs = waited + 30;
                                let msg = format!(
                                    "⏳ waiting for first token — model is processing the prompt \
                                     (~{}k tokens, {}s elapsed)…",
                                    approx_prompt_ktokens, waited
                                );
                                if crate::tui::channel::is_tui_mode() {
                                    crate::tui::channel::tui_send(
                                        crate::tui::channel::TuiEvent::Notice(msg),
                                    );
                                } else if !self.suppress_stream {
                                    eprintln!("{msg}");
                                }
                            }
                        }
                        continue;
                    }
                };
                let bytes: bytes::Bytes = if self.is_unbound {
                    // Do not replay a partially consumed completion in the session retry loop.
                    chunk.context("Unbound AI stream interrupted. Check usage before retrying.")?
                } else {
                    chunk.context("SSE stream error")?
                };
                first_data_seen = true;
                last_data = std::time::Instant::now();
                buf.push_str(&String::from_utf8_lossy(&bytes));

                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim_end_matches('\r').to_string();
                    buf = buf[pos + 1..].to_string();

                    if let Some(data) = line.strip_prefix("data: ") {
                        if data == "[DONE]" { break 'outer; }
                        let event = serde_json::from_str::<serde_json::Value>(data);
                        if self.is_unbound && !event.as_ref().is_ok_and(|e| e["error"].is_null()) {
                            anyhow::bail!("Unbound AI reported a streaming error. Check usage before retrying.");
                        }
                        if let Ok(event) = event {
                            let choice = &event["choices"][0];
                            let delta = &choice["delta"];

                            // "reasoning_content" = DeepSeek/OpenRouter; "reasoning" = Ollama thinking models
                            let rc_text = delta["reasoning_content"].as_str()
                                .or_else(|| delta["reasoning"].as_str());
                            if let Some(rc) = rc_text {
                                if !rc.is_empty() { reasoning_acc.push_str(rc); }
                            }

                            if let Some(text) = delta["content"].as_str() {
                                if !text.is_empty() {
                                    crate::remote_channel::send_chunk(text);
                                    if !self.suppress_stream {
                                        if let Some(cb) = before_output.take() { cb(); }
                                        highlighter.push(text);
                                        let _ = std::io::Write::flush(&mut std::io::stdout());
                                    }
                                    text_acc.push_str(text);
                                }
                            }

                            if let Some(tc_arr) = delta["tool_calls"].as_array() {
                                for tc in tc_arr {
                                    let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                                    let acc = tool_accums.entry(idx).or_default();
                                    if let Some(id) = tc["id"].as_str() { acc.id = id.to_string(); }
                                    if let Some(name) = tc["function"]["name"].as_str() { acc.name = name.to_string(); }
                                    if let Some(args) = tc["function"]["arguments"].as_str() { acc.arguments.push_str(args); }
                                }
                            }

                            if let Some(fr) = choice["finish_reason"].as_str() {
                                if !fr.is_empty() { finish_reason = fr.to_string(); }
                            }

                            if let Some(u) = event["usage"].as_object() {
                                if let Some(v) = u.get("prompt_tokens").and_then(|v| v.as_u64()) {
                                    usage_acc.input_tokens = v as u32;
                                }
                                if let Some(v) = u.get("completion_tokens").and_then(|v| v.as_u64()) {
                                    usage_acc.output_tokens = v as u32;
                                }
                            }
                        }
                    }
                }
            }

            // Ollama (and some other local servers) sometimes return a plain JSON body
            // instead of SSE even when stream:true is requested.  Detect this by checking
            // if the accumulator is still empty but buf holds a non-SSE JSON object.
            if text_acc.is_empty() && reasoning_acc.is_empty() && tool_accums.is_empty() {
                let trimmed = buf.trim();
                if trimmed.starts_with('{') {
                    if let Ok(json) = serde_json::from_str::<serde_json::Value>(trimmed) {
                        let message = &json["choices"][0]["message"];
                        if let Some(text) = message["content"].as_str() {
                            if !text.is_empty() {
                                if !self.suppress_stream {
                                    if let Some(cb) = before_output.take() { cb(); }
                                    highlighter.push(text);
                                }
                                text_acc = text.to_string();
                            }
                        }
                        let rc_text = message["reasoning"].as_str()
                            .or_else(|| message["reasoning_content"].as_str());
                        if let Some(rc) = rc_text {
                            if !rc.is_empty() { reasoning_acc = rc.to_string(); }
                        }
                        if let Some(tc_arr) = message["tool_calls"].as_array() {
                            for tc in tc_arr {
                                let idx = tc["index"].as_u64().unwrap_or(0) as usize;
                                let acc = tool_accums.entry(idx).or_default();
                                if let Some(id) = tc["id"].as_str() { acc.id = id.to_string(); }
                                if let Some(name) = tc["function"]["name"].as_str() { acc.name = name.to_string(); }
                                if let Some(args) = tc["function"]["arguments"].as_str() { acc.arguments.push_str(args); }
                            }
                        }
                        if let Some(fr) = json["choices"][0]["finish_reason"].as_str() {
                            if !fr.is_empty() { finish_reason = fr.to_string(); }
                        }
                        if let Some(u) = json["usage"].as_object() {
                            if let Some(v) = u.get("prompt_tokens").and_then(|v| v.as_u64()) { usage_acc.input_tokens = v as u32; }
                            if let Some(v) = u.get("completion_tokens").and_then(|v| v.as_u64()) { usage_acc.output_tokens = v as u32; }
                        }
                    }
                }
            }

            if !text_acc.is_empty() && !self.suppress_stream {
                highlighter.flush();
            }
            if let Some(cb) = before_output.take() { cb(); }

            // Recover Mistral-family native `[TOOL_CALLS]name[ARGS]{json}` markers
            // leaked into streamed content. Fast no-op for frontier models.
            let recovered_mistral_stream: Vec<(String, serde_json::Value)> =
                crate::llm_client::parse_mistral_tool_calls(&text_acc);
            let recovered_count = recovered_mistral_stream.len();

            if tool_accums.is_empty() && recovered_count == 0 && finish_reason == "stop" {
                check_text_mode_tool_call(&text_acc, tools_were_sent);
            }

            let mut content: Vec<ContentBlock> = Vec::new();
            if !reasoning_acc.is_empty() {
                content.push(ContentBlock::Reasoning { content: reasoning_acc });
            }
            if !text_acc.is_empty() {
                content.push(ContentBlock::Text { text: text_acc });
            }
            let mut pairs: Vec<(usize, OaiToolAccum)> = tool_accums.into_iter().collect();
            pairs.sort_by_key(|(idx, _)| *idx);
            for (_, acc) in pairs {
                let input: serde_json::Value =
                    serde_json::from_str(&acc.arguments).unwrap_or(serde_json::json!({}));
                content.push(ContentBlock::ToolUse { id: acc.id, name: acc.name, input });
            }
            for (i, (name, input)) in recovered_mistral_stream.into_iter().enumerate() {
                content.push(ContentBlock::ToolUse {
                    id: format!("mistral_recovered_{}", i),
                    name, input,
                });
            }

            let stop_reason = if recovered_count > 0 || finish_reason == "tool_calls" {
                "tool_use".to_string()
            } else {
                "end_turn".to_string()
            };
            let usage = if usage_acc.input_tokens > 0 || usage_acc.output_tokens > 0 {
                Some(usage_acc)
            } else {
                None
            };
            (content, stop_reason, usage)
        };

        if self.is_unbound {
            anyhow::ensure!(!content.is_empty(), "Unbound AI returned an empty completion.");
        } else {
            let resp_val = serde_json::json!({
                "stop_reason": stop_reason,
                "usage": {
                    "input_tokens":  usage.as_ref().map(|u| u.input_tokens).unwrap_or(0),
                    "output_tokens": usage.as_ref().map(|u| u.output_tokens).unwrap_or(0),
                },
                "content": content.iter().map(|b| match b {
                    ContentBlock::Text { text } =>
                        serde_json::json!({ "type": "text", "text": text }),
                    ContentBlock::ToolUse { id, name, input } =>
                        serde_json::json!({ "type": "tool_use", "id": id, "name": name, "input": input }),
                    ContentBlock::ToolResult { tool_use_id, content } =>
                        serde_json::json!({ "type": "tool_result", "tool_use_id": tool_use_id, "content": content }),
                    ContentBlock::Image { .. } =>
                        serde_json::json!({ "type": "image", "data": "<redacted>" }),
                    ContentBlock::Thinking { thinking, .. } =>
                        serde_json::json!({ "type": "thinking", "thinking": format!("<{} chars>", thinking.len()) }),
                    ContentBlock::BedrockReasoning { .. } => serde_json::json!({"type":"redacted"}),
                    ContentBlock::Reasoning { content } =>
                        serde_json::json!({ "type": "reasoning", "reasoning": format!("<{} chars>", content.len()) }),
                }).collect::<Vec<_>>(),
            });
            if let Ok(pretty) = serde_json::to_string_pretty(&resp_val) {
                crate::log::write_llm("RESPONSE [openai]", &pretty);
            }
        }

        Ok(ApiResponse { content, stop_reason, usage })
    }
}

#[cfg(test)]
#[path = "unbound_tests.rs"]
mod unbound_tests;
