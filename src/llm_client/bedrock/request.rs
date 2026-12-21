//! Translate the application's Chat Completions request to one regional AWS API.
//! The routing prefix belongs to the app. Everything after it is the model ID.
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use serde_json::{json, Value};

#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) enum Api {
    Chat,
    Responses,
    Messages,
    Invoke,
    Converse,
}

pub(super) struct Endpoint<'a> {
    pub base: &'a str,
    pub region: &'a str,
    pub mantle: bool,
}

pub(super) struct Request {
    pub api: Api,
    pub route: String,
    pub model: String,
    pub url: String,
    pub body: Value,
    pub stream: bool,
}

const PATH: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

impl<'a> Endpoint<'a> {
    pub fn parse(base: &'a str) -> Option<Self> {
        let base = base.trim_end_matches('/');
        let (region, mantle) = if let Some(host) = base.strip_prefix("https://bedrock-runtime.") {
            (host.strip_suffix(".amazonaws.com/openai/v1")?, false)
        } else {
            let host = base.strip_prefix("https://bedrock-mantle.")?;
            (
                host.strip_suffix(".api.aws/v1")
                    .or_else(|| host.strip_suffix(".api.aws/openai/v1"))?,
                true,
            )
        };
        if region.is_empty()
            || !region
                .bytes()
                .all(|c| c == b'-' || c.is_ascii_digit() || c.is_ascii_lowercase())
        {
            return None;
        }
        Some(Self {
            base,
            region,
            mantle,
        })
    }

    pub fn service(&self) -> &'static str {
        if self.mantle {
            "bedrock-mantle"
        } else {
            "bedrock"
        }
    }

    pub fn select<'m>(&self, name: &'m str) -> (Api, &'m str) {
        match name.split_once('/') {
            Some(("invoke", id)) => (Api::Invoke, id),
            Some(("converse", id)) => (Api::Converse, id),
            Some(("messages", id)) => (Api::Messages, id),
            Some(("responses", id)) => (Api::Responses, id),
            Some(("chat", id)) => (Api::Chat, id),
            _ if self.mantle || name.starts_with("openai.") => (Api::Chat, name),
            _ => (Api::Converse, name),
        }
    }

    pub fn prepare(&self, mut chat: Value) -> Result<Request, String> {
        let (api, model) = self.select(chat["model"].as_str().unwrap_or(""));
        if model.trim().is_empty() || model == "." || model == ".." {
            return Err("Enter the Bedrock model or inference profile ID.".into());
        }
        let model = model.to_string();
        let stream = chat["stream"].as_bool().unwrap_or(false);
        let root = if self.mantle {
            format!("https://bedrock-mantle.{}.api.aws", self.region)
        } else {
            format!("https://bedrock-runtime.{}.amazonaws.com", self.region)
        };
        let route = format!("{root}/{api:?}/{model}");
        for message in list(&chat["messages"]) {
            if model.starts_with("openai.gpt-oss-")
                && list(&message["content"])
                    .iter()
                    .any(|p| p.get("image_url").is_some())
            {
                return Err(
                    "GPT-OSS is text only. Select an image-capable model or remove the image."
                        .into(),
                );
            }
            if let Some(saved) = message.get("bedrock_route") {
                if saved != &route {
                    return Err("This turn contains reasoning from another Bedrock model or API. Switch back or start a new session.".into());
                }
            }
        }
        // Resolve both families before signing, including after a model switch.
        let openai_url = |operation: &str| {
            let hosted = model.strip_prefix("openai.gpt-").is_some_and(|family| {
                matches!(
                    family.split(['.', '-']).next(),
                    Some("5" | "6" | "daybreak")
                )
            });
            if self.mantle && model.starts_with("openai.gpt-oss-") {
                format!("{root}/v1/{operation}")
            } else if self.mantle && hosted {
                format!("{root}/openai/v1/{operation}")
            } else {
                format!("{}/{operation}", self.base)
            }
        };
        let budget = chat["max_completion_tokens"]
            .as_u64()
            .or_else(|| chat["max_tokens"].as_u64());
        let (url, body) = match api {
            Api::Chat => {
                if let Some(messages) = chat["messages"].as_array_mut() {
                    for m in messages {
                        if let Some(obj) = m.as_object_mut() {
                            obj.remove("bedrock_route");
                        }
                    }
                }
                chat["model"] = json!(model);
                if let Some(obj) = chat.as_object_mut() {
                    obj.remove("max_tokens");
                }
                if let Some(n) = budget {
                    chat["max_completion_tokens"] = json!(n);
                }
                if stream {
                    chat["stream_options"] = json!({"include_usage":true});
                }
                (openai_url("chat/completions"), chat)
            }
            Api::Responses => {
                let mut body = responses(&chat)?;
                body["model"] = json!(model);
                body["stream"] = json!(stream);
                // History is supplied by the application, not retained server-side.
                body["store"] = json!(false);
                if let Some(n) = budget {
                    if n < 16 {
                        return Err("Responses requires at least 16 output tokens.".into());
                    }
                    body["max_output_tokens"] = json!(n);
                }
                (openai_url("responses"), body)
            }
            Api::Messages => {
                let mut body = messages(&chat, false)?;
                body["model"] = json!(model);
                body["stream"] = json!(stream);
                body["max_tokens"] = json!(budget.unwrap_or(4096));
                (format!("{root}/anthropic/v1/messages"), body)
            }
            Api::Invoke | Api::Converse => {
                if self.mantle {
                    return Err("InvokeModel and Converse require Bedrock Runtime.".into());
                }
                let native = api == Api::Invoke;
                let id = model.rsplit('/').next().unwrap_or_default();
                let family = ["us.", "eu.", "apac.", "global.", "au.", "jp."]
                    .iter()
                    .find_map(|prefix| id.strip_prefix(prefix))
                    .unwrap_or(id);
                let nova = family.starts_with("amazon.nova-");
                if native && !nova && !family.starts_with("anthropic.claude-") {
                    return Err(
                        "Use invoke/ with Claude or Nova, or choose converse/ for another family."
                            .into(),
                    );
                }
                let mut body = messages(&chat, !native || nova)?;
                if native && !nova {
                    body["anthropic_version"] = json!("bedrock-2023-05-31");
                    body["max_tokens"] = json!(budget.unwrap_or(4096));
                } else {
                    if native {
                        body["schemaVersion"] = json!("messages-v1");
                    }
                    if let Some(n) = budget {
                        body["inferenceConfig"]["maxTokens"] = json!(n);
                    }
                    if let Some(temp) = chat.get("temperature") {
                        body["inferenceConfig"]["temperature"] = temp.clone();
                    }
                }
                let action = match (native, stream) {
                    (true, false) => "invoke",
                    (true, true) => "invoke-with-response-stream",
                    (false, false) => "converse",
                    (false, true) => "converse-stream",
                };
                let id = utf8_percent_encode(&model, PATH);
                (format!("{root}/model/{id}/{action}"), body)
            }
        };
        Ok(Request {
            api,
            route,
            model,
            url,
            body,
            stream,
        })
    }
}

fn list(value: &Value) -> &[Value] {
    value.as_array().map_or(&[], Vec::as_slice)
}

/// Keep assistant blocks ordered for native APIs. Chat requires a single
/// assistant object with a tool_calls array instead.
pub(super) fn history(
    system: &str,
    messages: &[crate::llm_client::Message],
    api: Api,
) -> Vec<Value> {
    use crate::llm_client::ContentBlock::*;
    let mut out = vec![json!({"role":"system","content":system})];
    for m in messages {
        let mut parts = Vec::new();
        let mut assistant = json!({"role":"assistant","content":null});
        let mut calls = Vec::new();
        for block in &m.content {
            match block {
                ToolResult {
                    tool_use_id,
                    content,
                } => {
                    if !parts.is_empty() {
                        out.push(json!({"role":"user","content":parts}));
                        parts.clear();
                    }
                    out.push(json!({"role":"tool","tool_call_id":tool_use_id,"content":content}));
                }
                Image { media_type, data } => {
                    let url = format!("data:{media_type};base64,{data}");
                    parts.push(json!({"type":"image_url","image_url":{"url":url}}));
                }
                Text { text } if m.role == "user" => parts.push(json!({"type":"text","text":text})),
                Text { text } if api == Api::Chat => {
                    if let Value::String(s) = &mut assistant["content"] {
                        s.push_str(text);
                    } else {
                        assistant["content"] = json!(text);
                    }
                }
                Text { text } => out.push(json!({"role":"assistant","content":text})),
                ToolUse { id, name, input } => {
                    let call = json!({"id":id,"type":"function",
                        "function":{"name":name,"arguments":input.to_string()}});
                    if api == Api::Chat {
                        calls.push(call);
                    } else {
                        out.push(json!({"role":"assistant","tool_calls":[call]}));
                    }
                }
                BedrockReasoning { route, block } if api == Api::Chat => {
                    assistant["bedrock_route"] = json!(route);
                    assistant["reasoning_content"] = block.clone();
                }
                BedrockReasoning { route, block } => {
                    out.push(
                        json!({"role":"assistant","bedrock_route":route,"bedrock_block":block}),
                    );
                }
                // Other providers' private state is not portable.
                Thinking { .. } | Reasoning { .. } => {}
            }
        }
        if !parts.is_empty() {
            out.push(json!({"role":"user","content":parts}));
        }
        if m.role == "assistant" && api == Api::Chat {
            if !calls.is_empty() {
                assistant["tool_calls"] = json!(calls);
            }
            out.push(assistant);
        }
    }
    out
}

fn text_of(value: &Value) -> String {
    if let Some(text) = value.as_str() {
        text.to_owned()
    } else {
        list(value)
            .iter()
            .filter_map(|v| v["text"].as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }
}

fn blocks(content: &Value, converse: bool) -> Result<Vec<Value>, String> {
    let text_block = |s: &str| {
        if converse {
            json!({"text":s})
        } else {
            json!({"type":"text","text":s})
        }
    };
    if let Some(text) = content.as_str() {
        return Ok((!text.is_empty())
            .then(|| text_block(text))
            .into_iter()
            .collect());
    }
    list(content)
        .iter()
        .map(|part| {
            if let Some(text) = part["text"].as_str() {
                return Ok(text_block(text));
            }
            let (mime, data) = part["image_url"]["url"]
                .as_str()
                .and_then(|url| url.strip_prefix("data:"))
                .and_then(|v| v.split_once(";base64,"))
                .ok_or("Bedrock requires an inline base64 image for this API.")?;
            let format = mime
                .strip_prefix("image/")
                .ok_or("Expected an image MIME type.")?;
            Ok(if converse {
                json!({"image":{"format":format,"source":{"bytes":data}}})
            } else {
                json!({"type":"image","source":{"type":"base64","media_type":mime,"data":data}})
            })
        })
        .collect()
}

fn messages(chat: &Value, converse: bool) -> Result<Value, String> {
    let mut system = Vec::new();
    let mut turns: Vec<Value> = Vec::new();
    for message in list(&chat["messages"]) {
        let role = message["role"].as_str().unwrap_or("");
        if matches!(role, "system" | "developer") {
            let text = text_of(&message["content"]);
            if !text.is_empty() {
                system.push(text);
            }
            continue;
        }
        let mut content = if let Some(block) = message.get("bedrock_block") {
            vec![block.clone()]
        } else if role == "tool" {
            let id = &message["tool_call_id"];
            let mut parts = blocks(&message["content"], converse)?;
            if converse
                && parts
                    .iter()
                    .all(|p| p["text"].as_str().is_some_and(|t| t.trim().is_empty()))
            {
                parts = vec![json!({"text":"(no output)"})];
            }
            vec![if converse {
                json!({"toolResult":{"toolUseId":id, "content":parts}})
            } else {
                json!({"type":"tool_result", "tool_use_id":id, "content":parts})
            }]
        } else if converse
            && role == "assistant"
            && message["content"]
                .as_str()
                .is_some_and(|t| t.trim().is_empty())
        {
            Vec::new()
        } else {
            blocks(&message["content"], converse)?
        };
        for call in list(&message["tool_calls"]) {
            let id = &call["id"];
            let name = &call["function"]["name"];
            let args = &call["function"]["arguments"];
            let input: Value = if let Some(s) = args.as_str() {
                serde_json::from_str(s).map_err(|_| "Invalid JSON in tool arguments.")?
            } else {
                args.clone()
            };
            content.push(if converse {
                json!({"toolUse":{"toolUseId":id,"name":name,"input":input}})
            } else {
                json!({"type":"tool_use","id":id,"name":name,"input":input})
            });
        }
        let role = if role == "assistant" {
            "assistant"
        } else {
            "user"
        };
        if let Some(parts) = turns
            .last_mut()
            .filter(|last| last["role"] == role)
            .and_then(|last| last["content"].as_array_mut())
        {
            parts.extend(content);
        } else if !content.is_empty() {
            turns.push(json!({"role":role,"content":content}));
        }
    }
    let mut out = json!({"messages":turns});
    if !system.is_empty() {
        let text = system.join("\n\n");
        out["system"] = if converse {
            json!([{"text":text}])
        } else {
            json!(text)
        };
    }
    let tools: Vec<Value> = list(&chat["tools"])
        .iter()
        .map(|tool| {
            let f = &tool["function"];
            let description = f["description"].as_str().unwrap_or("");
            if converse {
                json!({"toolSpec":{"name":f["name"],"description":description,"inputSchema":{"json":f["parameters"]}}})
            } else {
                json!({"name":f["name"],"description":description,"input_schema":f["parameters"]})
            }
        })
        .collect();
    if !tools.is_empty() {
        if converse {
            out["toolConfig"] = json!({"tools":tools});
        } else {
            out["tools"] = json!(tools);
        }
        let choice = &chat["tool_choice"];
        if let Some(name) = choice["function"]["name"].as_str() {
            if converse {
                out["toolConfig"]["toolChoice"] = json!({"tool":{"name":name}});
            } else {
                out["tool_choice"] = json!({"type":"tool","name":name});
            }
        } else if choice == "required" {
            if converse {
                out["toolConfig"]["toolChoice"] = json!({"any":{}});
            } else {
                out["tool_choice"] = json!({"type":"any"});
            }
        }
    }
    Ok(out)
}

fn responses(chat: &Value) -> Result<Value, String> {
    let mut input = Vec::new();
    for m in list(&chat["messages"]) {
        let role = &m["role"];
        if let Some(item) = m.get("bedrock_block") {
            input.push(item.clone());
            continue;
        }
        if role == "tool" {
            input.push(json!({"type":"function_call_output","call_id":m["tool_call_id"],"output":text_of(&m["content"])}));
            continue;
        }
        let content = &m["content"];
        if !content.is_null() && content != "" {
            let parts = if content.is_array() {
                Value::Array(
                    list(content)
                        .iter()
                        .map(|part| {
                            if let Some(url) = part.pointer("/image_url/url") {
                                Ok(json!({"type":"input_image","image_url":url}))
                            } else if let Some(text) = part["text"].as_str() {
                                Ok(json!({"type":"input_text","text":text}))
                            } else {
                                Err("Unsupported Responses content block.")
                            }
                        })
                        .collect::<Result<_, _>>()?,
                )
            } else {
                content.clone()
            };
            input.push(json!({"role":role,"content":parts}));
        }
        for call in list(&m["tool_calls"]) {
            input.push(json!({"type":"function_call","call_id":call["id"],"name":call["function"]["name"],"arguments":call["function"]["arguments"]}));
        }
    }
    let mut out = json!({"input":input});
    if !list(&chat["tools"]).is_empty() {
        out["tools"] = Value::Array(
            list(&chat["tools"])
                .iter()
                .map(|tool| {
                    let mut def = tool["function"].clone();
                    def["type"] = json!("function");
                    def["strict"] = json!(false);
                    def
                })
                .collect(),
        );
        if let Some(choice) = chat.get("tool_choice") {
            out["tool_choice"] = if let Some(name) = choice.pointer("/function/name") {
                json!({"type":"function","name":name})
            } else {
                choice.clone()
            };
        }
    }
    Ok(out)
}
