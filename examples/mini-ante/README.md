# mini-ante

A coding agent in one file, [`src/main.rs`](src/main.rs), built on
[`ante-llm`](../../crates/llm), the model layer Ante itself runs on. It is
about 200 lines: a model, three tools (`list_files`, `read_file`,
`run_command` with a y/N prompt), and the loop between them.

`ante-llm` handles the model call: wire format, streaming, retries, and
errors. `mini-ante` owns the rest: the tools, the conversation, and when to
stop. Swap any of it for your own.

Run it from the directory you want it to work in:

```sh
ANTHROPIC_API_KEY=... cargo run --manifest-path examples/mini-ante/Cargo.toml -- "what does this project do?"
```

It picks the provider from the environment:

| Set | Provider | Model |
|---|---|---|
| `LLM_BASE_URL` (and `LLM_API_KEY` if the server needs one) | Any Chat Completions server, such as a local llama.cpp | `MODEL` |
| `ANTHROPIC_API_KEY` | Anthropic Messages | `MODEL`, or `claude-sonnet-5-5` |
| `OPENAI_API_KEY` | OpenAI Responses | `MODEL`, or `gpt-6-luna` |
| `GEMINI_API_KEY` | Gemini | `MODEL` |

The walkthrough is at
[docs.antigma.ai/usage/build-an-agent](https://docs.antigma.ai/usage/build-an-agent).
