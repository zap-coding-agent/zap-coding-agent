# Amazon Bedrock

Choose **Amazon Bedrock Runtime** or **Amazon Bedrock Mantle** in `/provider`. The CLI and TUI list an example for every API. You can also set `AGENT_PROVIDER` and `AGENT_MODEL` before launching zap.

## Credentials

Set `AWS_REGION` or `AWS_DEFAULT_REGION`. The default is `us-east-1`.

- For a Bedrock API key, export `AWS_BEARER_TOKEN_BEDROCK` from a secret manager. It takes precedence for both services.
- For IAM, unset the token. The AWS SDK credential chain supports `AWS_PROFILE`, environment credentials including `AWS_SESSION_TOKEN`, and roles. Each request and retry is signed using SigV4. Grant model access and the corresponding invocation permissions in the selected region.

```sh
AWS_REGION=us-east-1 AGENT_PROVIDER=bedrock \
  AGENT_MODEL=invoke/us.anthropic.claude-haiku-4-5-20251001-v1:0 zap
```

To save a model choice in `~/.agent.toml`, leave credentials in the environment or profile.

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

Runtime (`bedrock`) uses Converse by default for bare IDs and Chat Completions for bare OpenAI IDs. Mantle (`bedrock_mantle`) uses Chat Completions by default. Use `ZAP_BEDROCK_MANTLE_PATH=/openai/v1` for any other model that requires this prefix. The Messages API has a separate path.

Invoke accepts Claude or Nova chat payloads. For other model families, select an API listed on the model card. Choose a model with tool support for coding tasks, and one that accepts images for screenshots. Bedrock builds regional AWS endpoints directly. Generic `base_url`, `api_key`, `extra_headers` and direct-provider keys are ignored.

Zap processes server-sent events and binary AWS event streams as they arrive. Set `AGENT_DISABLE_STREAM=1` for a regular response. Runtime GPT-OSS can prefix the answer with a reasoning block. Zap filters that block before display and conversation replay. Responses uses `store=false` with zap's own history.

## Verification

Run offline checks with `cargo test --lib llm_client::bedrock`. To make one billable request, configure a provider, model and authentication as above, then run `cargo test --lib live_bedrock -- --ignored`. Set `BEDROCK_TEST_MODE=tool` to check a tool call or `BEDROCK_TEST_MODE=image` to send a small synthetic picture instead.
