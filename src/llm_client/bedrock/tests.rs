use super::{
    reply,
    request::{self, Endpoint, Request},
    stream::Stream,
};
use crate::config::{Config, OutputFormat};
use crate::llm_client::{create_client, ApiResponse, ContentBlock, Message};
use serde_json::{json, Value};

const RUNTIME: &str = "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1";
const MANTLE: &str = "https://bedrock-mantle.us-east-1.api.aws/v1";

#[test]
fn mantle_hosted_gpt_uses_its_model_path() {
    for base in [MANTLE, "https://bedrock-mantle.us-east-1.api.aws/openai/v1"] {
        let ep = Endpoint::parse(base).unwrap();
        for (model, path) in [
            ("chat/openai.gpt-5.4", "/openai/v1/chat/completions"),
            ("responses/openai.gpt-6.2-astra", "/openai/v1/responses"),
            ("chat/openai.gpt-oss-20b", "/v1/chat/completions"),
            ("responses/openai.gpt-oss-20b", "/v1/responses"),
            ("responses/openai.gpt-5.4", "/openai/v1/responses"),
        ] {
            for stream in [false, true] {
                let req = ep
                    .prepare(json!({"model": model, "stream": stream}))
                    .unwrap();
                assert_eq!(
                    req.url,
                    format!("https://bedrock-mantle.us-east-1.api.aws{path}")
                );
            }
        }
    }
}

#[test]
fn restrict_destinations_and_preserve_profile_arns() {
    for bad in [
        "https://bedrock-runtime.us-east-1.example.com/openai/v1",
        "https://bedrock-mantle.us-east-1.api.aws.evil.test/v1",
        "https://bedrock-runtime.foo@evil.aws.amazon.com/openai/v1",
        "http://bedrock-mantle.us-east-1.api.aws/v1",
    ] {
        assert!(Endpoint::parse(bad).is_none());
    }
    let body = json!({"model":"converse/arn:aws:bedrock:us-east-1:123456789012:inference-profile/example:0"});
    let wire = Endpoint::parse(RUNTIME)
        .unwrap()
        .prepare(body.clone())
        .unwrap();
    assert!(wire
        .url
        .ends_with("inference-profile%2Fexample%3A0/converse"));
    assert!(Endpoint::parse(MANTLE).unwrap().prepare(body).is_err());
}

#[test]
fn all_endpoints_preserve_tools_pictures_and_history() {
    for (host, api, path) in [
        (RUNTIME, "invoke", "/invoke-with-response-stream"),
        (RUNTIME, "converse", "/converse-stream"),
        (RUNTIME, "messages", "/anthropic/v1/messages"),
        (RUNTIME, "chat", "/openai/v1/chat/completions"),
        (RUNTIME, "responses", "/openai/v1/responses"),
        (MANTLE, "messages", "/anthropic/v1/messages"),
        (MANTLE, "chat", "/v1/chat/completions"),
        (MANTLE, "responses", "/v1/responses"),
    ] {
        let input = json!({
            "model":format!("{api}/us.anthropic.claude-haiku-4-5-20251001-v1:0"),"stream":true,
            "tools":[{"type":"function","function":{"name":"locate","description":"find","parameters":{"type":"object"}}}],
            "messages":[
                {"role":"system","content":"task"},
                {"role":"user","content":[{"type":"text","text":"question"},{"type":"image_url","image_url":{"url":"data:image/png;base64,YWJj"}}]},
                {"role":"assistant","tool_calls":[{"id":"call-1","function":{"name":"locate","arguments":"{\"city\":\"Paris\"}"}}]},
                {"role":"tool","tool_call_id":"call-1","content":"result"}
            ]
        });
        let req = Endpoint::parse(host).unwrap().prepare(input).unwrap();
        assert!(req.url.ends_with(path));
        let body = req.body.to_string();
        for part in [
            "task", "question", "YWJj", "locate", "call-1", "Paris", "result",
        ] {
            assert!(body.contains(part), "{api} missing {part}");
        }
        if api == "responses" {
            assert_eq!(req.body["store"], false);
        }
    }
}

#[test]
fn responses_tool_output_round_trip_and_truncated_stream() {
    let wire = Endpoint::parse(RUNTIME)
        .unwrap()
        .prepare(json!({"model":"responses/us.openai.gpt-5.4"}))
        .unwrap();
    let output = json!({"status":"completed","output":[
        {"type":"function_call","name":"locate","call_id":"c1","arguments":"{\"city\":\"Paris\"}"}
    ],"usage":{"input_tokens":4,"output_tokens":3}});
    let result = reply::completion(&wire, output, &tools()).unwrap();
    assert!(matches!(&result.content[0],ContentBlock::ToolUse{id,..} if id=="c1"));
    let u = result.usage.unwrap();
    assert_eq!(u.input_tokens + u.output_tokens, 7);
    let mut stream = Stream::new(&wire);
    let mut result = String::new();
    for byte in "data: {\"type\":\"response.output_text.delta\",\"delta\":\"你好\"}\n\n".bytes() {
        result.push_str(&stream.feed(&[byte]).unwrap());
    }
    assert_eq!(result, "你好");
    assert!(stream.end(&[]).is_err());
}

fn tools() -> Vec<Value> {
    vec![
        json!({"name":"locate","description":"Locate a city","input_schema":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}),
    ]
}

#[test]
fn runtime_reasoning_tags_cross_stream_boundaries() {
    let wire = Endpoint::parse(RUNTIME)
        .unwrap()
        .prepare(json!({"model":"chat/openai.gpt-oss-20b-1:0","stream":true}))
        .unwrap();
    let mut stream = Stream::new(&wire);
    let mut result = String::new();
    for piece in [
        "<rea",
        "soning>fixture</reas",
        "oning>",
        "<reasoning>second</reasoning>",
        "\nanswer",
        " <reasoning>literal",
    ] {
        let e = json!({"choices":[{"delta":{"content":piece}}]});
        result.push_str(&stream.feed(format!("data: {e}\n\n").as_bytes()).unwrap());
    }
    stream
        .feed(b"data: {\"choices\":[{\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n")
        .unwrap();
    assert_eq!(result, "answer <reasoning>literal");
    assert!(
        matches!(&stream.end(&[]).unwrap().content[0],ContentBlock::Text{text} if text==&result)
    );
}

fn wire(model: &str) -> Request {
    Endpoint::parse(RUNTIME)
        .unwrap()
        .prepare(json!({"model":model,"stream":true}))
        .unwrap()
}

fn feed(s: &mut Stream<'_>, event: Value) -> anyhow::Result<String> {
    s.feed(format!("data: {event}\n\n").as_bytes())
}

fn chat_call(id: &str, index: u64, args: &str) -> Value {
    json!({"id":id,"index":index,"type":"function","function":{"name":"locate","arguments":args}})
}

const CHAT: &str = "chat/openai.gpt-oss-20b-1:0";
const CONVERSE: &str = "converse/us.amazon.nova-lite-v1:0";
const RESPONSES: &str = "responses/us.openai.gpt-5.4";
const MESSAGES: &str = "messages/us.anthropic.claude-haiku-4-5-20251001-v1:0";
const PARIS: &str = r#"{"city":"Paris"}"#;

fn chat_batch(calls: Value, stream: bool) -> anyhow::Result<ApiResponse> {
    let w = wire(CHAT);
    if stream {
        let mut s = Stream::new(&w);
        feed(
            &mut s,
            json!({"choices":[{"delta":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
        )?;
        s.feed(b"data: [DONE]\n\n")?;
        s.end(&tools())
    } else {
        reply::completion(
            &w,
            json!({"choices":[{"message":{"tool_calls":calls},"finish_reason":"tool_calls"}]}),
            &tools(),
        )
    }
}

#[test]
fn reject_whole_batch_for_bad_arguments_or_duplicate_ids() {
    let first = chat_call("one", 0, PARIS);
    for streaming in [false, true] {
        for bad in ["{", "[]", "null", "{}", r#"{"city":1}"#] {
            assert!(chat_batch(json!([first, chat_call("two", 1, bad)]), streaming).is_err());
        }
        assert!(chat_batch(json!([first, chat_call("one", 1, PARIS)]), streaming).is_err());
        let ok = chat_batch(json!([first, chat_call("two", 1, PARIS)]), streaming).unwrap();
        assert_eq!(ok.content.len(), 2);
    }
}

#[test]
fn converse_abnormal_stops_never_release_a_call() {
    let w = wire(CONVERSE);
    let tool = json!({"toolUse":{"toolUseId":"one","name":"locate","input":{"city":"Paris"}}});
    for stop in [
        "malformed_tool_use",
        "malformed_model_output",
        "max_tokens",
        "guardrail_intervened",
        "content_filtered",
        "model_context_window_exceeded",
        "refusal",
        "unexpected",
        "end_turn",
        "tool_use",
    ] {
        let full = json!({"output":{"message":{"content":[tool]}},"stopReason":stop});
        assert_eq!(
            reply::completion(&w, full, &tools()).is_ok(),
            stop == "tool_use"
        );
        let mut s = Stream::new(&w);
        for (kind, event) in [
            (
                "contentBlockStart",
                json!({"contentBlockIndex":0,"start":tool}),
            ),
            ("contentBlockStop", json!({"contentBlockIndex":0})),
            ("messageStop", json!({"stopReason":stop})),
            ("metadata", json!({"usage":{"inputTokens":10}})),
        ] {
            s.event(kind, &event, &mut String::new()).unwrap();
        }
        assert_eq!(s.end(&tools()).is_ok(), stop == "tool_use");
    }
}

#[test]
fn indexed_tool_blocks_keep_order_and_reject_reuse() {
    let w = wire(CONVERSE);
    let mut s = Stream::new(&w);
    let preview = &mut String::new();
    for i in [0, 1] {
        s.event("contentBlockStart",&json!({"contentBlockIndex":i,"start":{"toolUse":{"name":"locate","toolUseId":format!("id{i}")}}}),preview).unwrap();
    }
    for i in [1, 0] {
        s.event(
            "contentBlockDelta",
            &json!({"contentBlockIndex":i,"delta":{"toolUse":{"input":PARIS}}}),
            preview,
        )
        .unwrap();
        s.event("contentBlockStop", &json!({"contentBlockIndex":i}), preview)
            .unwrap();
    }
    assert!(s
        .event(
            "contentBlockStart",
            &json!({"contentBlockIndex":1,"start":{}}),
            preview
        )
        .is_err());
    s.event("messageStop", &json!({"stopReason":"tool_use"}), preview)
        .unwrap();
    s.event("metadata",&json!({"usage":{"inputTokens":5,"outputTokens":3,"cacheReadInputTokens":11,"cacheWriteInputTokens":13}}),preview).unwrap();
    let result = s.end(&tools()).unwrap();
    assert!(preview.is_empty());
    assert!(matches!(&result.content[0], ContentBlock::ToolUse{id,..} if id=="id0"));
    let u = result.usage.unwrap();
    assert_eq!(
        (
            u.input_tokens,
            u.output_tokens,
            u.cache_read_tokens,
            u.cache_write_tokens
        ),
        (5, 3, 11, 13)
    );
}

#[test]
fn chat_needs_model_finish_and_transport_end() {
    for base in [RUNTIME, MANTLE] {
        let w = Endpoint::parse(base)
            .unwrap()
            .prepare(json!({"model":"chat/openai.gpt-oss-20b"}))
            .unwrap();
        for (finish, end, trailer) in [
            (false, true, false),
            (true, false, false),
            (true, true, false),
            (false, false, true),
            (true, false, true),
        ] {
            let mut s = Stream::new(&w);
            feed(
                &mut s,
                json!({"choices":[{"delta":{"tool_calls":[chat_call("one",0,PARIS)]}}]}),
            )
            .unwrap();
            if finish {
                feed(
                    &mut s,
                    json!({"choices":[{"delta":{},"finish_reason":"tool_calls"}]}),
                )
                .unwrap();
            }
            if trailer {
                feed(
                    &mut s,
                    json!({"choices":[],"usage":{"completion_tokens":2}}),
                )
                .unwrap();
            }
            if end {
                s.feed(b"data: [DONE]\n\n").unwrap();
            }
            assert_eq!(
                s.end(&tools()).is_ok(),
                finish && (end || (base == MANTLE && trailer))
            );
        }
    }
}

#[test]
fn valid_multiline_sse_and_bounded_partial_events() {
    let w = wire(CHAT);
    let mut s = Stream::new(&w);
    let mut text = String::new();
    for b in ": comment\r\ndata: {\"choices\":\r\ndata: [{\"delta\":{\"content\":\"你好\"},\"finish_reason\":\"stop\"}]}\r\n\r\ndata: [DONE]\r\n\r\n".bytes(){
        text.push_str(&s.feed(&[b]).unwrap());
    }
    assert_eq!(text, "你好");
    assert!(s.end(&[]).is_ok());
    let mut s = Stream::new(&w);
    s.feed(b"data: ").unwrap();
    assert!(s.feed(&vec![b'x'; super::stream::EVENT_LIMIT]).is_err());
}

#[test]
fn reasoning_is_private_on_truncation_and_in_multiple_wrappers() {
    let w = wire(CHAT);
    for (text, stop) in [
        ("<reasoning>hidden", "length"),
        ("<reasoning>hidden", "stop"),
        (
            "<reasoning>one</reasoning>\n<reasoning>two</reasoning>OK",
            "stop",
        ),
    ] {
        let mut s = Stream::new(&w);
        let visible = feed(
            &mut s,
            json!({"choices":[{"delta":{"content":text},"finish_reason":stop}]}),
        )
        .unwrap();
        assert!(!visible.contains("reasoning") && !visible.contains("hidden"));
        s.feed(b"data: [DONE]\n\n").unwrap();
        let whole = reply::completion(
            &w,
            json!({"choices":[{"message":{"content":text},"finish_reason":stop}]}),
            &[],
        );
        for result in [s.end(&[]), whole] {
            if text.ends_with("OK") {
                assert!(
                    matches!(&result.unwrap().content[0],ContentBlock::Text{text} if text=="OK")
                );
            } else {
                assert!(result.is_err());
            }
        }
    }
}

#[test]
fn responses_reconcile_final_arguments_and_replay_opaque_state() {
    let w = wire(RESPONSES);
    let reason = json!({"type":"reasoning","id":"r1","summary":[],"encrypted_content":"opaque"});
    let call = json!({"type":"function_call","name":"locate","call_id":"c1","arguments":PARIS});
    let completed = json!({"status":"completed","output":[reason,call],"usage":{"input_tokens":19,"input_tokens_details":{"cached_tokens":14}}});
    let mut s = Stream::new(&w);
    feed(&mut s,json!({"type":"response.output_item.added","output_index":1,"item":{"type":"function_call","name":"locate","call_id":"c1","arguments":""}})).unwrap();
    feed(
        &mut s,
        json!({"type":"response.output_item.done","output_index":1,"item":call}),
    )
    .unwrap();
    feed(
        &mut s,
        json!({"type":"response.completed","response":completed}),
    )
    .unwrap();
    for result in [
        s.end(&tools()).unwrap(),
        reply::completion(&w, completed, &tools()).unwrap(),
    ] {
        let u = result.usage.unwrap();
        assert_eq!((u.input_tokens, u.cache_read_tokens), (19, 14));
        assert!(
            matches!(&result.content[1],ContentBlock::ToolUse{input,..} if input["city"]=="Paris")
        );
        let next = continuation(&w, result.content, RESPONSES).unwrap();
        assert_eq!(next.body["input"][1], reason);
        assert_eq!(next.body["input"][2]["arguments"], PARIS);
        assert_eq!(next.body["input"][3]["call_id"], "c1");
    }
}

fn continuation(w: &Request, content: Vec<ContentBlock>, model: &str) -> Result<Request, String> {
    let messages = [
        Message {
            role: "assistant".into(),
            content,
        },
        Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: "c1".into(),
            content: String::new(),
        }]),
    ];
    let saved = serde_json::to_vec(&messages).unwrap();
    let restored: Vec<Message> = serde_json::from_slice(&saved).unwrap();
    Endpoint::parse(RUNTIME)
        .unwrap()
        .prepare(json!({"model":model,"messages":request::history("test",&restored,w.api)}))
}

#[test]
fn responses_reject_conflicting_final_arguments() {
    let w = wire(RESPONSES);
    let mut s = Stream::new(&w);
    feed(&mut s,json!({"type":"response.output_item.added","output_index":0,"item":{"type":"function_call","name":"locate","call_id":"c1","arguments":""}})).unwrap();
    feed(
        &mut s,
        json!({"type":"response.function_call_arguments.delta","output_index":0,"delta":PARIS}),
    )
    .unwrap();
    assert!(feed(
        &mut s,
        json!({"type":"response.function_call_arguments.done","output_index":0,"arguments":"{}"})
    )
    .is_err());
}

#[test]
fn messages_replay_thinking_and_redacted_blocks_in_order() {
    let w = wire(MESSAGES);
    let thinking = json!({"type":"thinking","thinking":"hidden","signature":"signed"});
    let redacted = json!({"type":"redacted_thinking","data":"opaque"});
    let call = json!({"type":"tool_use","name":"locate","id":"c1","input":{"city":"Paris"}});
    let parts = json!([thinking, redacted, call]);
    let full = reply::completion(
        &w,
        json!({"content":parts,"stop_reason":"tool_use"}),
        &tools(),
    )
    .unwrap();
    let mut s = Stream::new(&w);
    for event in [
        json!({"type":"message_start","message":{"usage":{"cache_read_input_tokens":8,"cache_creation_input_tokens":9}}}),
        json!({"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}),
        json!({"type":"content_block_delta","index":0,"delta":{"thinking":"hidden"}}),
        json!({"type":"content_block_delta","index":0,"delta":{"signature":"signed"}}),
        json!({"type":"content_block_stop","index":0}),
        json!({"type":"content_block_start","index":1,"content_block":redacted}),
        json!({"type":"content_block_stop","index":1}),
        json!({"type":"content_block_start","index":2,"content_block":call}),
        json!({"type":"content_block_stop","index":2}),
        json!({"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":6}}),
        json!({"type":"message_stop"}),
    ] {
        assert!(feed(&mut s, event).unwrap().is_empty());
    }
    let streamed = s.end(&tools()).unwrap();
    let u = streamed.usage.as_ref().unwrap();
    assert_eq!(
        (u.cache_read_tokens, u.cache_write_tokens, u.output_tokens),
        (8, 9, 6)
    );
    for result in [full, streamed] {
        assert!(continuation(&w, result.content.clone(), CONVERSE).is_err());
        let next = continuation(&w, result.content, MESSAGES).unwrap();
        assert_eq!(next.body["messages"][0]["content"], parts);
    }
}

#[test]
fn converse_preserves_signature_and_normalizes_empty_result() {
    let w = wire(CONVERSE);
    let mut s = Stream::new(&w);
    for (kind, event) in [
        (
            "contentBlockDelta",
            json!({"contentBlockIndex":0,"delta":{"reasoningContent":{"text":"hidden"}}}),
        ),
        (
            "contentBlockDelta",
            json!({"contentBlockIndex":0,"delta":{"reasoningContent":{"signature":"sig"}}}),
        ),
        ("contentBlockStop", json!({"contentBlockIndex":0})),
        (
            "contentBlockStart",
            json!({"contentBlockIndex":1,"start":{"toolUse":{"name":"locate","toolUseId":"c1"}}}),
        ),
        (
            "contentBlockDelta",
            json!({"contentBlockIndex":1,"delta":{"toolUse":{"input":PARIS}}}),
        ),
        ("contentBlockStop", json!({"contentBlockIndex":1})),
        ("messageStop", json!({"stopReason":"tool_use"})),
        ("metadata", json!({"usage":{"inputTokens":8}})),
    ] {
        let mut preview = String::new();
        s.event(kind, &event, &mut preview).unwrap();
        assert!(preview.is_empty());
    }
    let result = s.end(&tools()).unwrap();
    let next = continuation(&w, result.content, CONVERSE).unwrap();
    let turns = &next.body["messages"];
    assert_eq!(
        turns[0]["content"][0]["reasoningContent"]["reasoningText"],
        json!({"text":"hidden","signature":"sig"})
    );
    assert_eq!(turns[0]["content"][1]["toolUse"]["toolUseId"], "c1");
    assert_eq!(
        turns[1]["content"][0]["toolResult"],
        json!({"toolUseId":"c1","content":[{"text":"(no output)"}]})
    );
}

#[test]
fn reject_opaque_or_incompatible_invoke_and_never_raise_caps() {
    let ep = Endpoint::parse(RUNTIME).unwrap();
    for id in ["us.openai.gpt-oss-20b-1:0", "opaque"] {
        let model = format!("invoke/arn:aws:bedrock:us-east-1:123456789012:inference-profile/{id}");
        assert!(ep.prepare(json!({"model":model})).is_err());
    }
    for base in [RUNTIME, MANTLE] {
        let ep = Endpoint::parse(base).unwrap();
        for key in ["max_tokens", "max_completion_tokens"] {
            assert!(ep.prepare(json!({"model":RESPONSES,key:8})).is_err());
            assert_eq!(
                ep.prepare(json!({"model":RESPONSES,key:16})).unwrap().body["max_output_tokens"],
                16
            );
        }
    }
}

#[test]
fn gpt_oss_context_and_images_are_model_specific() {
    for (base, slug, model) in [
        (RUNTIME, "bedrock", CHAT),
        (MANTLE, "bedrock_mantle", "responses/openai.gpt-oss-20b"),
    ] {
        let mut cfg = Config::load_with_provider(Some(slug)).unwrap();
        cfg.model = model.into();
        cfg.all_providers.clear();
        assert!(!crate::llm_client::provider_supports_vision(&cfg));
        assert_eq!(crate::session::configured_context_limit(&cfg), 131072);
        cfg.all_providers
            .entry(slug.into())
            .or_default()
            .context_window = Some(4096);
        assert_eq!(crate::session::configured_context_limit(&cfg), 4096);
        let picture = json!({"role":"user","content":[{"type":"image_url","image_url":{"url":"data:image/png;base64,YWJj"}}]});
        assert!(Endpoint::parse(base)
            .unwrap()
            .prepare(json!({"model":model,"messages":[picture]}))
            .is_err());
        cfg.model = RESPONSES.into();
        assert!(crate::llm_client::provider_supports_vision(&cfg));
    }
}

#[tokio::test]
async fn bedrock_uses_configured_proxy_and_rejects_invalid_ca() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cfg = Config::load_with_provider(Some("bedrock")).unwrap();
    cfg.proxy = Some(format!("http://{}", listener.local_addr().unwrap()));
    cfg.no_proxy = None;
    cfg.ca_bundle = None;
    cfg.timeout_secs = 3;
    let provider = super::Bedrock::new(&cfg);
    let proxy = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut buf = [0; 1024];
        let n = socket.read(&mut buf).await.unwrap();
        assert!(buf[..n].starts_with(b"GET http://127.0.0.1:1/"));
        socket.write_all(b"HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/redirect\r\nContent-Length: 0\r\n\r\n").await.unwrap();
    });
    let r = provider
        .client
        .unwrap()
        .get("http://127.0.0.1:1/")
        .send()
        .await
        .unwrap();
    assert_eq!(r.status(), 302);
    proxy.await.unwrap();
    cfg.ca_bundle = Some("missing-test-ca.pem".into());
    assert!(super::Bedrock::new(&cfg).client.is_err());
}

#[test]
fn bedrock_config_never_uses_gateway_defaults() {
    for slug in ["bedrock", "bedrock_mantle"] {
        let cfg = Config::load_with_provider(Some(slug)).unwrap();
        assert!(!cfg.no_provider_configured());
        assert!(cfg.api_key.is_empty());
        assert!(cfg.base_url.is_none());
        assert_eq!(cfg.provider_slug, slug);
    }
}

#[tokio::test]
#[ignore = "performs billable Bedrock inference, including a second request in tool mode"]
async fn live_bedrock() -> anyhow::Result<()> {
    let mut config = Config::load()?;
    anyhow::ensure!(config.native_bedrock(), "Select a Bedrock provider");
    config.output_format = OutputFormat::Json;
    let mode = std::env::var("BEDROCK_TEST_MODE").unwrap_or_default();
    let tool = matches!(mode.as_str(), "tool" | "empty");
    let tools = if tool { tools() } else { vec![] };
    let image = mode == "image";
    let prompt = if image {
        "Name the main color in this picture in one word."
    } else if mode == "empty" {
        "Use the locate tool once with city Paris. If it returns no output, reply with just EMPTY."
    } else if tool {
        "Use the locate tool once with city Paris. Then reply with only the returned code."
    } else {
        "Reply only OK."
    };
    let mut message = Message::user_text(prompt);
    if image {
        // Synthetic 48 x 48 solid blue PNG.
        message.content.push(ContentBlock::Image {
            media_type:"image/png".into(),data:"iVBORw0KGgoAAAANSUhEUgAAADAAAAAwCAIAAADYYG7QAAAAQUlEQVR4nO3OQQ0AMBAEofNvupWx8yBBAHf3YvYDISEhoZj9QEhISChmPxASEhKK2Q+EhISEYvYDISEhoZj9oB368AX3eWaj93YAAAAASUVORK5CYII=".into()
        });
    }
    let client = create_client(&config);
    let result = client
        .send(
            "Answer briefly.",
            std::slice::from_ref(&message),
            &tools,
            None,
            0,
        )
        .await?;
    if image {
        anyhow::ensure!(
            result.content.iter().any(
                |c| matches!(c, ContentBlock::Text { text } if text.to_lowercase().contains("blue"))
            ),
            "Missing image description"
        );
    } else if tool {
        let mut calls = result.content.iter().filter_map(|b| match b {
            ContentBlock::ToolUse { id, name, input }
                if name == "locate" && input["city"] == "Paris" =>
            {
                Some(id.clone())
            }
            _ => None,
        });
        let id = calls
            .next()
            .ok_or_else(|| anyhow::anyhow!("Missing tool"))?;
        anyhow::ensure!(calls.next().is_none(), "Extra tool");
        let assistant = Message {
            role: "assistant".into(),
            content: result.content,
        };
        let output = Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: id,
            content: if mode == "empty" {
                String::new()
            } else {
                "Code: ZAP42".into()
            },
        }]);
        let next = client
            .send(
                "Answer briefly.",
                &[message, assistant, output],
                &tools,
                None,
                0,
            )
            .await?;
        let expected = if mode == "empty" { "EMPTY" } else { "ZAP42" };
        anyhow::ensure!(
            next.stop_reason == "end_turn"
                && next
                    .content
                    .iter()
                    .any(|b| matches!(b,ContentBlock::Text{text} if text.contains(expected))),
            "Missing tool continuation"
        );
    } else {
        anyhow::ensure!(result.content.iter().any(|c| matches!(c, ContentBlock::Text { text } if text.to_uppercase().contains("OK") && !text.contains("<reasoning>"))), "Missing answer");
    }
    Ok(())
}
