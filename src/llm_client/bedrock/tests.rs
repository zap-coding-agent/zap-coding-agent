use super::{reply, request::Endpoint};
use serde_json::{json, Value};

const RUNTIME: &str = "https://bedrock-runtime.us-east-1.amazonaws.com/openai/v1";
const MANTLE: &str = "https://bedrock-mantle.us-east-1.api.aws/v1";

#[test]
fn mantle_hosted_gpt_uses_its_model_path() {
    let ep = Endpoint::parse(MANTLE).unwrap();
    for (model, path) in [
        ("chat/openai.gpt-5.4", "/openai/v1/chat/completions"),
        ("responses/openai.gpt-6.2-astra", "/openai/v1/responses"),
        ("chat/openai.gpt-oss-20b", "/v1/chat/completions"),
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
    let translated = reply::completion(&wire, output.to_string().as_bytes()).unwrap();
    let v: Value = serde_json::from_slice(&translated).unwrap();
    assert_eq!(v["choices"][0]["message"]["tool_calls"][0]["id"], "c1");
    assert_eq!(v["usage"]["total_tokens"], 7);
    let mut stream = reply::Stream::new(&wire);
    let mut result = Vec::new();
    for byte in "data: {\"type\":\"response.output_text.delta\",\"delta\":\"你好\"}\n\n".bytes() {
        result.extend(stream.feed(&[byte]).unwrap());
    }
    assert!(String::from_utf8(result).unwrap().contains("你好"));
    assert!(stream.end().is_err());
}

#[test]
fn runtime_reasoning_tags_cross_stream_boundaries() {
    let wire = Endpoint::parse(RUNTIME)
        .unwrap()
        .prepare(json!({"model":"chat/openai.gpt-oss-20b-1:0","stream":true}))
        .unwrap();
    let mut stream = reply::Stream::new(&wire);
    let mut result = Vec::new();
    for piece in ["<rea", "soning>fixture</reas", "oning>answer"] {
        let e = json!({"choices":[{"delta":{"content":piece}}]});
        result.extend(stream.feed(format!("data: {e}\n\n").as_bytes()).unwrap());
    }
    stream.feed(b"data: [DONE]\n\n").unwrap();
    result.extend(stream.end().unwrap());
    let body = String::from_utf8(result).unwrap();
    assert!(body.contains("answer") && !body.contains("fixture"));
}
use crate::config::{Config, OutputFormat};
use crate::llm_client::{create_client, ContentBlock, Message};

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
#[ignore = "performs one billable Bedrock request using the selected provider and model"]
async fn live_bedrock() -> anyhow::Result<()> {
    let mut config = Config::load()?;
    anyhow::ensure!(
        crate::config::bedrock_models(&config.provider_slug).is_some(),
        "Select a Bedrock provider"
    );
    config.output_format = OutputFormat::Json;
    let tool = std::env::var("BEDROCK_TEST_MODE").as_deref() == Ok("tool");
    let tools = if tool {
        vec![
            json!({"name":"locate","description":"Locate a city","input_schema":{"type":"object","properties":{"city":{"type":"string"}},"required":["city"]}}),
        ]
    } else {
        vec![]
    };
    let image = std::env::var("BEDROCK_TEST_MODE").as_deref() == Ok("image");
    let prompt = if image {
        "Name the main color in this picture in one word."
    } else if tool {
        "Use the locate tool now with city Paris."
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
    let result = create_client(&config)
        .send("Answer briefly.", &[message], &tools, None, 0)
        .await?;
    if image {
        anyhow::ensure!(
            result.content.iter().any(
                |c| matches!(c, ContentBlock::Text { text } if text.to_lowercase().contains("blue"))
            ),
            "Missing image description"
        );
    } else if tool {
        anyhow::ensure!(result.content.iter().any(|c| matches!(c, ContentBlock::ToolUse { name, input, .. } if name=="locate" && input["city"]=="Paris")), "Missing tool");
    } else {
        anyhow::ensure!(result.content.iter().any(|c| matches!(c, ContentBlock::Text { text } if text.to_uppercase().contains("OK") && !text.contains("<reasoning>"))), "Missing answer");
    }
    Ok(())
}
