# Amazon Bedrock

GitHub release builds enable native Bedrock support. When building from source, opt in with the `bedrock` Cargo feature.

```sh
cargo build --locked --release --features bedrock
./target/release/zap
```

The default Cargo build excludes the AWS SDK and hides both native providers. Selecting either through saved settings or `AGENT_PROVIDER` reports the required build flag before sending a request. Existing HTTP gateways with their own `base_url` work with either build.

Choose **Amazon Bedrock Runtime** or **Amazon Bedrock Mantle** in `/provider`. The CLI and TUI list an example for every API. You can also set `AGENT_PROVIDER` and `AGENT_MODEL` before launching zap.

## Credentials

Set `AWS_REGION` or `AWS_DEFAULT_REGION`. The default is `us-east-1`.

- For a Bedrock API key, export `AWS_BEARER_TOKEN_BEDROCK` from a secret manager. It takes precedence for both services.
- For IAM, unset the token. The AWS SDK credential chain supports `AWS_PROFILE`, environment credentials including `AWS_SESSION_TOKEN`, and roles. Each request and retry is signed using SigV4. Grant model access and the corresponding invocation permissions in the selected region.

```sh
AWS_REGION=us-east-1 AGENT_PROVIDER=bedrock \
  AGENT_MODEL=invoke/us.anthropic.claude-haiku-4-5-20251001-v1:0 zap
```

To save a native model choice in `~/.agent.toml`, leave credentials in the environment or profile and omit `base_url`.

```toml
provider = "bedrock_mantle"

[providers.bedrock_mantle]
model = "chat/openai.gpt-oss-20b"
```

## Choose an API

Use the API prefix before the exact model or inference profile ID. Everything after the first slash belongs to the model, including any slashes in an ARN.

| Service | API | Model field |
| --- | --- | --- |
| Runtime | InvokeModel or InvokeModelWithResponseStream | `invoke/us.anthropic.claude-haiku-4-5-20251001-v1:0` |
| Runtime | Converse or ConverseStream | `converse/us.amazon.nova-lite-v1:0` |
| Runtime | Chat Completions | `chat/openai.gpt-oss-20b-1:0` |
| Runtime | Responses | `responses/us.openai.gpt-5.4` |
| Runtime | Messages | `messages/us.anthropic.claude-haiku-4-5-20251001-v1:0` |
| Mantle | Chat Completions | `chat/openai.gpt-oss-20b` |
| Mantle | Responses | `responses/openai.gpt-oss-20b` |
| Mantle | Messages | `messages/anthropic.claude-haiku-4-5` |

For image input on Chat Completions or Responses, try `us.openai.gpt-5.4` on Runtime or `openai.gpt-5.4` on Mantle. Keep the API prefix in the model field. Mantle automatically uses `/openai/v1` for hosted GPT-5 and GPT-6 models. GPT-OSS uses `/v1` on Mantle and accepts text only.

Runtime (`bedrock`) uses Converse by default for bare IDs and Chat Completions for bare OpenAI IDs. Mantle (`bedrock_mantle`) uses Chat Completions by default. Use `ZAP_BEDROCK_MANTLE_PATH=/openai/v1` for other models that require this prefix. The [GPT-OSS 20B](https://docs.aws.amazon.com/bedrock/latest/userguide/model-card-openai-gpt-oss-20b.html) and hosted GPT routes are selected by model even when this override is set. Messages has a separate path.

Invoke requires a recognizable Claude or Nova model ID, including within an ARN. For an opaque profile use Converse if the underlying model supports it. Zap budgets 128K tokens for GPT-OSS unless you override the context window. Select an image-capable model before attaching screenshots. Zap rejects GPT-OSS image input locally, including images still in conversation history.

## Gateways and network settings

An explicit `base_url` in `[providers.bedrock]` or `[providers.bedrock_mantle]` selects your existing gateway with its configured credentials and headers. To use native AWS alongside that gateway, rename the gateway section and update any references to its name. Native AWS always builds its regional endpoint directly and ignores generic URL, key and header defaults.

Bedrock inference honors Zap's proxy, proxy exclusions, CA bundle and request timeout. TLS verification stays enabled and redirects are disabled. A bad proxy URL or unreadable CA bundle stops the request. AWS profile credential discovery continues to use the AWS SDK.

## Tool turns and history

Zap displays streamed text as it arrives. Set `AGENT_DISABLE_STREAM=1` for a regular response. Zap checks the terminal event, tool IDs and arguments against the declared schemas before passing any calls to the permission system. An incomplete, filtered or malformed tool turn stops the whole batch. Converse sends `(no output)` for an empty tool result.

Zap filters leading Runtime GPT-OSS reasoning wrappers before display. Native signed thinking and Responses reasoning items are retained in local conversation history for replay on the same service, region, model and API. If Zap reports incompatible reasoning state, switch back or start a fresh session. Responses uses `store=false`. Cache read and write counts are recorded when AWS supplies them.

## Verification

Run `cargo test --locked --lib bedrock` to check the default build and `cargo test --locked --features bedrock --lib bedrock` to exercise the native provider. For a live test, configure a provider, model and authentication as above, then run `cargo test --locked --features bedrock --lib live_bedrock -- --ignored`.

The default text test and `BEDROCK_TEST_MODE=image` each make one billable request. Use `BEDROCK_TEST_MODE=tool` to check a synthetic tool call and its continuation, or `BEDROCK_TEST_MODE=empty` to exercise empty tool output on Converse. Both tool modes make two billable requests and execute no local tools.
