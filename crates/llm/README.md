# ante-llm

[![crates.io](https://img.shields.io/crates/v/ante-llm.svg)](https://crates.io/crates/ante-llm)
[![docs.rs](https://img.shields.io/docsrs/ante-llm)](https://docs.rs/ante-llm)
[![License](https://img.shields.io/crates/l/ante-llm.svg)](https://github.com/AntigmaLabs/ante/blob/main/LICENSE)

The model layer of [Ante](https://github.com/AntigmaLabs/ante), the coding
agent by [Antigma Labs](https://antigma.ai): one request type and one stream of
events over four provider wire formats.

This is the code Ante runs for every model call, in the released binary and in
its public [Terminal-Bench runs](https://antigma.ai/eval). It is not a second
implementation kept for the crate.

| Wire format | Client |
|---|---|
| Anthropic Messages | `anthropic::Anthropic` |
| OpenAI Responses, over HTTP streaming or a WebSocket | `openai::OpenAi` |
| OpenAI Chat Completions and compatible servers | `openai_compatible::OpenAiCompatible` |
| Gemini | `gemini::Gemini` |

The Chat Completions client carries per-provider profiles for DeepSeek, GLM,
Kimi, MiniMax, Qwen, OpenRouter and llama.cpp, so each gets its own reasoning
parameters.

## Example

```rust,no_run
use ante_llm::client::ChatClient;
use ante_llm::error::LlmError;
use ante_llm::openai::OpenAi;
use ante_llm::types::{ChatRequest, StreamEvent};
use futures_util::StreamExt;

#[tokio::main]
async fn main() -> Result<(), LlmError> {
    let key = std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY");
    let client = OpenAi::from_key(key);

    let request = ChatRequest::new("gpt-6-luna")
        .with_system("Answer in one line.")
        .with_user_text("Say hello in five words.");

    let mut stream = client.stream_chat(request).await?;
    while let Some(event) = stream.next().await {
        match event? {
            StreamEvent::TextDelta(text) => print!("{text}"),
            StreamEvent::MessageStop { usage, .. } => {
                println!("\n{} output tokens", usage.output_tokens)
            }
            _ => {}
        }
    }
    Ok(())
}
```

`client.chat(request)` returns the same call as one complete response.
`anthropic::Anthropic::from_key` and `gemini::Gemini::from_key` work the same
way.

For any other endpoint, credential or HTTP client, pass a `Client` to `new`.
This one talks to a local Chat Completions server, which needs no key:

```rust
use ante_llm::auth::AuthedClient;
use ante_llm::client::Client;
use ante_llm::openai_compatible::OpenAiCompatible;

let http = AuthedClient::unauthenticated(reqwest::Client::new());
let client = OpenAiCompatible::new(Client::new("http://localhost:8080/v1", http));
```

`AuthedClient::static_key` sends a fixed key. A credential that changes, such
as an OAuth token, is a `TokenSource` passed to `AuthedClient::new`.

For a complete program, [`mini-ante`](https://github.com/AntigmaLabs/ante/tree/main/examples/mini-ante)
is a coding agent in one file: a model, three tools and the loop between them.

## What it handles

- **Streaming.** Every call streams, and a complete response is that stream
  collected. One idle timeout covers opening the stream and silence between
  reads, so a provider that accepts a request and never answers still fails.
- **Compressed uploads.** A request of 16 KiB or more is sent gzip-compressed
  to Anthropic Messages and zstd-compressed to OpenAI Responses. Every other
  endpoint gets plain JSON. Each answered request writes one debug record,
  `llm request answered`, with both sizes, the status and the time taken.
- **Errors by remedy.** `LlmErrorKind` says what a failure calls for (rate
  limited, overloaded, context overflow, bad credential, out of quota, blocked
  by policy) in the same terms for every provider. The provider's own status,
  code and message stay on the error.
- **Retries.** Two quick retries absorb connection blips. A longer wait the
  provider asks for is handed back on the error, for the caller to wait out or
  cancel.
- **Credentials.** A `TokenSource` supplies the token and gets one chance to
  recover when the server rejects it, such as an OAuth refresh. The request is
  then sent once more.
- **Tool calls.** `normalize_tool_schema` rewrites a JSON Schema into the
  subset every provider accepts. Arguments that are not valid JSON arrive on
  the call as `malformed_args`, so the caller can tell the model instead of
  losing the turn.
- **Tool choice.** Require a call, name the tool, or forbid calls, with a
  fallback for providers that reject the parameter.
- **Reasoning.** One `effort` setting is mapped onto each provider's own
  levels. Reasoning a provider needs back on the next call (signatures,
  encrypted content) is replayed.
- **Instructions mid-conversation.** A system message inside the conversation
  is sent as one where the endpoint supports it and as a user reminder
  elsewhere, and it waits for outstanding tool results.
- **Prompt caching.** `cache_ttl` on each request, where the wire lets the
  caller choose.
- **Attachments.** Images in messages and in tool results on every wire. PDFs
  too, except on Chat Completions.

## What it leaves to the caller

The prompt, the conversation store, the context budget and compaction, retry
across a whole turn, and the choice of model and provider. Ante is one answer
to all of those:

```sh
curl -fsSL https://ante.run/install.sh | bash
```

## License

Apache-2.0.

Part of [Ante](https://github.com/AntigmaLabs/ante), a self-contained agent runtime by [Antigma Labs](https://antigma.ai).
