use super::*;
use crate::llm_client::CredentialProvider;
use axum::{
    http::{HeaderMap, StatusCode},
    routing::{get, post},
    Json, Router,
};
use serde_json::{json, Value};

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

fn mock_client(base: &str) -> OpenAiClient {
    let mut client = OpenAiClient::unbound("new-coder".into(), true, false);
    assert_eq!(client.url, "https://api.useunbound.ai/v1/chat/completions");
    client.credential = CredentialProvider::Static("fixture".into());
    client.url = normalize_openai_url(Some(base));
    client.http = reqwest::Client::builder().no_proxy().build().unwrap();
    client
}

#[tokio::test]
async fn discovers_only_chat_models_with_tools() {
    let base = serve(Router::new().route(
        "/v1/models",
        get(|headers: HeaderMap| async move {
            assert_eq!(headers["authorization"], "Bearer fixture");
            let model = json!({
                "id":"new-coder", "type":"text", "operations":["chat"],
                "input_modalities":["text","image"], "output_modalities":["text"],
                "capabilities":{"tools":true}, "context_length":250000
            });
            let mut data = vec![model.clone(), model.clone()];
            for (field, value) in [
                ("type", json!("video")),
                ("name", json!("SPICY Pro")),
                ("id", json!("x/Spicy-2")),
                ("id", json!("bad\nid")),
                ("operations", json!(["embedding"])),
                ("output_modalities", json!(["image"])),
                ("capabilities", json!({"tools":false})),
                ("simulated", json!(true)),
            ] {
                let mut row = model.clone();
                row["id"] = json!("excluded");
                row[field] = value;
                data.push(row);
            }
            let mut next = model;
            next["id"] = json!("a/next:latest");
            next["capabilities"] = json!({"function_calling":true});
            next["context_length"] = Value::Null;
            data.push(next);
            Json(json!({"data":data}))
        }),
    ))
    .await;
    let catalog = unbound::fetch(&base, "fixture").await.unwrap();
    assert_eq!(
        catalog,
        [
            ("a/next:latest".into(), None),
            ("new-coder".into(), Some(250000))
        ]
        .into()
    );
}

#[tokio::test]
async fn streams_fragmented_tools_and_usage_without_truncating_or_setting_a_maximum() {
    let base = serve(Router::new().route("/v1/chat/completions", post(
        |headers: HeaderMap, Json(body): Json<Value>| async move {
            assert_eq!(headers["authorization"], "Bearer fixture");
            assert!(headers.contains_key("idempotency-key"));
            assert_eq!(body["model"], "new-coder");
            assert_eq!(body["stream_options"]["include_usage"], true);
            assert_eq!(body["messages"][1]["content"], "long input ".repeat(25000));
            assert_eq!(body["tools"][0]["function"]["name"], "read_file");
            for key in ["max_tokens", "max_completion_tokens", "num_ctx"] {
                assert!(body.get(key).is_none());
            }
            concat!(
                "data: {\"choices\":[{\"delta\":{\"content\":\"Reading\"}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call1\",\"function\":{\"name\":\"read_file\",\"arguments\":\"{\\\"path\\\":\"}}]}}]}\n\n",
                "data: {\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"lib.rs\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
                "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":51000,\"completion_tokens\":23}}\n\n",
                "data: [DONE]\n\n"
            )
        }
    ))).await;
    let tools = [json!({"name":"read_file","description":"Read","input_schema":{"type":"object"}})];
    let client = mock_client(&base);
    let response = client
        .send(
            "system",
            &[Message::user_text("long input ".repeat(25000))],
            &tools,
            None,
            0,
        )
        .await
        .unwrap();
    assert_eq!(response.stop_reason, "tool_use");
    assert!(matches!(&response.content[0], ContentBlock::Text {text} if text == "Reading"));
    assert!(
        matches!(&response.content[1], ContentBlock::ToolUse {id,name,input}
        if id == "call1" && name == "read_file" && input["path"] == "lib.rs")
    );
    let usage = response.usage.unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (51000, 23));
    let history = [
        Message {
            role: "assistant".into(),
            content: response.content,
        },
        Message::tool_results(vec![ContentBlock::ToolResult {
            tool_use_id: "call1".into(),
            content: "ok".into(),
        }]),
    ];
    let messages = client.encode_messages("system", &history);
    assert_eq!(
        messages[1]["tool_calls"][0]["id"],
        messages[2]["tool_call_id"]
    );
    assert_eq!(messages[2]["role"], "tool");
}

#[tokio::test]
async fn errors_do_not_echo_secrets_or_accept_partial_tool_calls() {
    let base = serve(
        Router::new()
            .route(
                "/v1/models",
                get(|| async { (StatusCode::UNAUTHORIZED, "fixture") }),
            )
            .route(
                "/v1/chat/completions",
                post(|| async { (StatusCode::PAYMENT_REQUIRED, "fixture") }),
            ),
    )
    .await;
    let err = unbound::fetch(&base, "fixture")
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("401") && !err.contains("fixture"));
    let err = mock_client(&base)
        .send("", &[], &[], None, 0)
        .await
        .unwrap_err()
        .to_string();
    assert!(err.contains("402") && !err.contains("fixture"));
    for tail in [
        "",
        "data: {\"error\":{\"message\":\"fixture\"}}\n\ndata: [DONE]\n\n",
    ] {
        let base = serve(Router::new().route("/v1/chat/completions", post(move || async move {
            format!("data: {{\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"partial\"}}]}}}}]}}\n\n{tail}")
        }))).await;
        let err = mock_client(&base)
            .send("", &[], &[], None, 0)
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("Unbound AI") && !err.contains("fixture"));
    }
}

#[tokio::test]
async fn retries_reuse_the_same_request_id_and_non_streaming_counts_usage() {
    use axum::response::IntoResponse;
    let ids = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let requests = ids.clone();
    let base = serve(Router::new().route(
        "/v1/chat/completions",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let requests = requests.clone();
            async move {
                assert_eq!(body["stream"], false);
                assert!(body.get("stream_options").is_none());
                let mut requests = requests.lock().unwrap();
                requests.push(headers["idempotency-key"].clone());
                if requests.len() == 1 {
                    return (StatusCode::TOO_MANY_REQUESTS, [("retry-after", "0")]).into_response();
                }
                Json(json!({
                    "choices":[{"message":{"content":"done"},"finish_reason":"stop"}],
                    "usage":{"prompt_tokens":11,"completion_tokens":3}
                }))
                .into_response()
            }
        }),
    ))
    .await;
    let mut client = mock_client(&base);
    client.disable_stream = true;
    let usage = client
        .send("", &[Message::user_text("try")], &[], None, 0)
        .await
        .unwrap()
        .usage
        .unwrap();
    assert_eq!((usage.input_tokens, usage.output_tokens), (11, 3));
    let ids = ids.lock().unwrap();
    assert_eq!(ids.len(), 2);
    assert_eq!(ids[0], ids[1]);
}
