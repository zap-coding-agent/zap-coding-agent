pub mod anthropic;
pub mod auth;
#[cfg(feature = "bedrock")]
mod bedrock;
pub mod claude_code;
pub mod codex;
pub mod credentials;
#[cfg(test)]
pub mod mock;
pub mod openai;
pub mod tool_parsing;
pub(crate) mod unbound;
pub mod url_utils;

use anyhow::Result;
use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::config::{Config, OutputFormat, Provider};
use credentials::CredentialProvider;

use anthropic::AnthropicClient;
use claude_code::ClaudeCodeClient;
use openai::OpenAiClient;

const MAX_RETRIES: u32 = 5;

/// Returns false for providers known to reject image content blocks.
pub fn provider_supports_vision(config: &Config) -> bool {
    if config.bedrock_gpt_oss() { return false; }
    match config.provider {
        Provider::Anthropic => true,
        Provider::OpenAi => {
            // Codex hardcodes its own endpoint (CODEX_RESPONSES_URL) and never reads
            // config.base_url — that field silently holds the LM Studio default
            // (http://localhost:1234/...) whenever no explicit URL is configured,
            // which would otherwise trip the is_local heuristic below and block
            // vision on a cloud-hosted, subscription-based provider.
            if config.provider_slug == "codex" {
                return true;
            }
            let url = config.base_url.as_deref().unwrap_or("");
            if url.contains("deepseek.com") {
                return false;
            }
            // For local models (LM Studio, Ollama) vision depends on the loaded model.
            let is_local = url.contains("localhost") || url.contains("127.0.0.1")
                || url.contains("192.168.") || url.contains("10.0.");
            if is_local {
                return local_model_supports_vision(&config.model);
            }
            true
        }
    }
}

/// Heuristic: does the model name suggest vision capability?
/// Used for local OpenAI-compatible providers where vision depends on the loaded model.
pub fn local_model_supports_vision(model: &str) -> bool {
    let m = model.to_lowercase();
    // Vision-positive patterns (checked first — e.g. "llama-3.2-vision-instruct")
    let vision_pos = ["llava", "moondream", "bakllava", "vision", "-vl", "_vl",
                      "multimodal", "gpt-4o", "gpt-4v", "gemini", "pixtral"];
    if vision_pos.iter().any(|p| m.contains(p)) {
        return true;
    }
    // Known text-only / coding models
    let vision_neg = ["coder", "devstral", "codestral", "deepseek-r1",
                      "qwen2.5-coder", "qwen-coder"];
    if vision_neg.iter().any(|p| m.contains(p)) {
        return false;
    }
    // Unknown local model — default false (safer than silently uploading to a model that ignores it)
    false
}

fn redact_token(token: &str) -> String {
    if token.is_empty() { return "(none)".to_string(); }
    if token.len() <= 8  { return "***".to_string(); }
    format!("{}…{} ({} chars)", &token[..4], &token[token.len()-4..], token.len())
}

fn build_curl_block(
    slug: &str,
    url: &str,
    auth_header: &str,
    auth_value: &str,
    body_value: &serde_json::Value,
) -> String {
    let mut curl_body = body_value.clone();
    if let Some(obj) = curl_body.as_object_mut() {
        obj.insert("stream".to_string(), serde_json::Value::Bool(false));
        obj.remove("stream_options");
    }
    let compact = serde_json::to_string(&curl_body).unwrap_or_default();
    let body_path = crate::log::save_request_body(slug, &compact);

    match body_path {
        Some(p) => {
            let path_str = p.to_string_lossy().replace('\\', "/");
            format!(
                "\n# curl (body: {path} — contains real key, treat as sensitive):\n\
                 curl -s '{url}' \\\n\
                 \x20 -H 'Content-Type: application/json' \\\n\
                 \x20 -H '{auth_header}: {auth_value}' \\\n\
                 \x20 -d @'{path}'",
                path = path_str, url = url,
                auth_header = auth_header, auth_value = auth_value,
            )
        }
        None => format!(
            "\n# curl (could not save body file):\n\
             curl -s '{url}' -H '{auth_header}: {auth_value}' -H 'Content-Type: application/json' \\\n\
             \x20 -d '<see body above, change stream to false>'",
            url = url, auth_header = auth_header, auth_value = auth_value,
        ),
    }
}

fn check_tool_support_error(status: u16, body: &str) {
    if status != 400 && status != 422 { return; }
    let lower = body.to_lowercase();
    if lower.contains("tool") || lower.contains("function") || lower.contains("function_call") {
        crate::zap_warn!(
            "Gateway returned HTTP {status} with a tool/function-related error. \
             The endpoint at your base_url may not support the OpenAI tools API. \
             Consider using a model or gateway that supports function calling, \
             or contact your IT team. Error snippet: {}",
            body.chars().take(300).collect::<String>()
        );
    }
}

fn check_text_mode_tool_call(text: &str, tools_were_sent: bool) {
    if !tools_were_sent || text.is_empty() { return; }
    let has_name_field = text.contains(r#""name":"#) || text.contains(r#""name": "#);
    let has_args_field = text.contains(r#""arguments":"#) || text.contains(r#""arguments": "#)
                      || text.contains(r#""parameters":"#) || text.contains(r#""input":"#);
    if has_name_field && has_args_field {
        crate::zap_warn!(
            "Model appears to be outputting tool calls as plain text instead of using \
             the native function-calling API. Your gateway may be silently stripping \
             the 'tools' field from requests. Check your base_url and gateway settings."
        );
    }
}

pub use tool_parsing::parse_mistral_tool_calls;
pub use url_utils::{fetch_openai_compatible_models, fetch_openai_compatible_models_with_auth, normalize_anthropic_url, normalize_openai_url};

// ── Shared types ──────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ContentBlock {
    Text { text: String },
    ToolUse { id: String, name: String, input: serde_json::Value },
    ToolResult { tool_use_id: String, content: String },
    Image { media_type: String, data: String },
    Thinking { thinking: String, signature: String },
    Reasoning { content: String },
    /// Opaque, ordered continuation state, scoped to a single Bedrock route.
    BedrockReasoning { route: String, block: serde_json::Value },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: Vec<ContentBlock>,
}

impl Message {
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            role: "user".to_string(),
            content: vec![ContentBlock::Text { text: text.into() }],
        }
    }

    pub fn tool_results(results: Vec<ContentBlock>) -> Self {
        Self { role: "user".to_string(), content: results }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cache_read_tokens: u32,
    pub cache_write_tokens: u32,
}

#[derive(Debug)]
pub struct ApiResponse {
    pub content: Vec<ContentBlock>,
    pub stop_reason: String,
    pub usage: Option<Usage>,
}

// ── Provider trait ────────────────────────────────────────────────────────────

pub type BeforeOutput = Box<dyn FnOnce() + Send>;

#[async_trait]
pub trait LlmProvider: Send + Sync {
    async fn send(
        &self,
        system: &str,
        messages: &[Message],
        tools: &[serde_json::Value],
        before_output: Option<BeforeOutput>,
        thinking_budget: u32,
    ) -> Result<ApiResponse>;
}

// ── Factory ───────────────────────────────────────────────────────────────────

// Library callers can construct Config directly, bypassing Config::load.
#[cfg(not(feature = "bedrock"))]
struct BedrockDisabled;

#[cfg(not(feature = "bedrock"))]
#[async_trait]
impl LlmProvider for BedrockDisabled {
    async fn send(
        &self, _: &str, _: &[Message], _: &[serde_json::Value], _: Option<BeforeOutput>, _: u32,
    ) -> Result<ApiResponse> {
        anyhow::bail!(crate::config::BEDROCK_DISABLED)
    }
}

pub fn create_client(config: &Config) -> Box<dyn LlmProvider> {
    let suppress = config.output_format == OutputFormat::Json;

    // Claude Code: route through the local `claude` CLI subprocess.
    if config.provider_slug == "claude_code" {
        return Box::new(ClaudeCodeClient::new(config.model.clone(), suppress, config.permission_mode.clone()));
    }

    // Codex: uses OpenAI Responses API with ChatGPT OAuth credentials.
    if config.provider_slug == "codex" {
        return Box::new(codex::CodexClient::new(config.model.clone(), suppress));
    }

    if config.native_bedrock() {
        #[cfg(feature = "bedrock")]
        return Box::new(bedrock::Bedrock::new(config));
        #[cfg(not(feature = "bedrock"))]
        return Box::new(BedrockDisabled);
    }

    // Resolve the environment credential only for the fixed Unbound endpoint.
    if config.provider_slug == unbound::SLUG {
        return Box::new(OpenAiClient::unbound(config.model.clone(), suppress, config.disable_stream));
    }

    // Look up the active provider entry for credential_method and auth_header.
    let entry = config.all_providers.get(&config.provider_slug);

    let credential = {
        let method = entry.and_then(|e| e.credential_method.as_deref());
        match method {
            Some("gcloud_adc") => CredentialProvider::GcloudAdc {
                cached: std::sync::Mutex::new(None),
            },
            _ => CredentialProvider::Static(config.api_key.clone()),
        }
    };

    let extra_headers: Vec<(String, String)> = entry
        .map(|e| e.extra_headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect())
        .unwrap_or_default();

    match config.provider {
        Provider::Anthropic => Box::new(AnthropicClient::new(
            credential,
            config.model.clone(),
            config.base_url.clone(),
            suppress,
            config.disable_stream,
            extra_headers,
        )),
        Provider::OpenAi => {
            let auth_header = if matches!(credential, CredentialProvider::GcloudAdc { .. }) {
                None
            } else {
                entry.and_then(|e| e.auth_header.clone())
            };
            Box::new(OpenAiClient::new(
                credential,
                config.model.clone(),
                config.base_url.clone(),
                suppress,
                config.disable_stream,
                auth_header,
                extra_headers,
                entry.and_then(|e| e.context_window).map(|w| w as u32),
            ))
        }
    }
}

// ── Retry helper ──────────────────────────────────────────────────────────────

pub(super) async fn send_with_retry(
    http: &reqwest::Client,
    build: impl Fn(&reqwest::Client) -> reqwest::RequestBuilder,
) -> Result<reqwest::Response> {
    retry_request(|| async { Ok(build(http).send().await?) }).await
}

async fn retry_request<F: std::future::Future<Output = Result<reqwest::Response>>>(
    send: impl Fn() -> F,
) -> Result<reqwest::Response> {
    let mut last_resp = None;
    for attempt in 0..MAX_RETRIES {
        let resp = send().await?;
        let status = resp.status().as_u16();
        let retryable = status == 429 || status == 503 || status == 502;
        if !retryable {
            return Ok(resp);
        }
        let delay_ms: u64 = resp
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .map(|s| s * 1_000)
            .unwrap_or(5_000 << attempt);
        let remaining = MAX_RETRIES - attempt - 1;
        if remaining > 0 {
            let reason = if status == 429 { "rate limited" } else { "service unavailable" };
            let msg = format!("  ⚠ {reason} (HTTP {status}) — retrying in {}s… ({remaining} attempt(s) left)",
                delay_ms / 1_000);
            if crate::tui::channel::is_tui_mode() {
                crate::tui::channel::tui_send(crate::tui::channel::TuiEvent::LlmChunk(format!("\n{msg}")));
            } else {
                println!("{msg}");
            }
            tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;
        } else {
            last_resp = Some(resp);
        }
    }
    Ok(last_resp.expect("retry exhausted with no response"))
}


#[cfg(test)]
mod credential_tests {
    use super::*;
    use crate::config::{Config, ProviderEntry, OutputFormat, Provider as ConfigProvider};

    fn minimal_config() -> Config {
        Config {
            provider: ConfigProvider::OpenAi,
            provider_slug: "gemini".to_string(),
            model: "gemini-2.0-flash".to_string(),
            api_key: "".to_string(),
            base_url: None,
            output_format: OutputFormat::Text,
            disable_stream: false,
            ..Default::default()
        }
    }

    fn gemini_entry(credential_method: Option<&str>, auth_header: Option<&str>) -> ProviderEntry {
        ProviderEntry {
            kind: Some("openai".to_string()),
            model: Some("gemini-2.0-flash".to_string()),
            api_key: None,
            base_url: Some("https://generativelanguage.googleapis.com/v1beta/openai/chat/completions".to_string()),
            credential_method: credential_method.map(|s| s.to_string()),
            auth_header: auth_header.map(|s| s.to_string()),
            context_window: None,
            extra_headers: Default::default(),
            models: Default::default(),
            tier: None,
        }
    }

    #[test]
    fn gcloud_adc_forces_authorization_header() {
        // When credential_method is "gcloud_adc", the auth_header must be
        // "Authorization" (default) — NOT "x-goog-api-key" — because gcloud
        // ADC returns OAuth2 Bearer tokens, not API keys.
        let mut config = minimal_config();
        config.all_providers.insert(
            "gemini".to_string(),
            gemini_entry(Some("gcloud_adc"), Some("x-goog-api-key")),
        );

        let client = create_client(&config);
        // Downcast to OpenAiClient to inspect the auth_header.
        let openai: &OpenAiClient = unsafe { &*(&*client as *const dyn LlmProvider as *const OpenAiClient) };

        assert_eq!(
            openai.auth_header, "Authorization",
            "gcloud_adc must use Authorization (Bearer), not x-goog-api-key"
        );
        assert!(
            matches!(openai.credential, CredentialProvider::GcloudAdc { .. }),
            "credential_method=gcloud_adc must produce GcloudAdc provider"
        );
    }

    #[test]
    fn static_api_key_uses_entry_auth_header() {
        // When credential_method is absent (static API key), the entry's
        // auth_header (e.g. "x-goog-api-key" for Gemini API keys) must be used.
        let mut config = minimal_config();
        config.api_key = "test-api-key".to_string();
        config.all_providers.insert(
            "gemini".to_string(),
            gemini_entry(None, Some("x-goog-api-key")),
        );

        let client = create_client(&config);
        let openai: &OpenAiClient = unsafe { &*(&*client as *const dyn LlmProvider as *const OpenAiClient) };

        assert_eq!(
            openai.auth_header, "x-goog-api-key",
            "static API key with Gemini must use x-goog-api-key header"
        );
        assert!(
            matches!(openai.credential, CredentialProvider::Static(_)),
            "no credential_method must produce Static provider"
        );
    }

    #[test]
    fn no_auth_header_defaults_to_authorization() {
        // When neither credential_method nor auth_header is set,
        // the client should default to "Authorization".
        let mut config = minimal_config();
        config.api_key = "test-key".to_string();
        config.all_providers.insert(
            "gemini".to_string(),
            gemini_entry(None, None),
        );

        let client = create_client(&config);
        let openai: &OpenAiClient = unsafe { &*(&*client as *const dyn LlmProvider as *const OpenAiClient) };

        assert_eq!(openai.auth_header, "Authorization");
    }

    #[test]
    fn codex_supports_vision_despite_localhost_default_base_url() {
        // Regression: config.base_url defaults to the LM Studio local URL
        // whenever nothing else sets it, and codex.rs never reads config.base_url
        // (it hardcodes its own endpoint) — so a "codex" config commonly carries
        // that stale local default. Without the provider_slug == "codex" special
        // case, the is_local heuristic misread this as a local model and blocked
        // vision, even though gpt-5.5 via ChatGPT is a real cloud vision model.
        let config = Config {
            provider: ConfigProvider::OpenAi,
            provider_slug: "codex".to_string(),
            model: "gpt-5.5".to_string(),
            base_url: Some("http://localhost:1234/v1/chat/completions".to_string()),
            ..minimal_config()
        };
        assert!(provider_supports_vision(&config));
    }

    #[test]
    fn deepseek_still_blocked_from_vision() {
        let config = Config {
            provider: ConfigProvider::OpenAi,
            provider_slug: "deepseek".to_string(),
            base_url: Some("https://api.deepseek.com".to_string()),
            ..minimal_config()
        };
        assert!(!provider_supports_vision(&config));
    }
}

#[cfg(test)]
mod extra_headers_http_tests;

