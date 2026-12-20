<p align="center">
  <img src="docs-site/static/assets/ante-readme-banner-demo2-cinematic-technical-1280x470.png" alt="Ante — One harness to run them all">
</p>

<p align="center">
  <a href="https://github.com/AntigmaLabs/ante/releases"><img src="https://img.shields.io/github/v/release/AntigmaLabs/ante?include_prereleases&label=release&color=blueviolet" /></a>
  <a href="https://antigma.ai/eval"><img src="https://img.shields.io/badge/Terminal--Bench_4.1-live_results-2ea44f?logo=speedtest&logoColor=white" /></a>
  <a href="https://docs.antigma.ai"><img src="https://img.shields.io/badge/Docs-docs.antigma.ai-orange?logo=safari&logoColor=white" /></a>
  <a href="https://docs.antigma.ai/llms.txt"><img src="https://img.shields.io/badge/AI_Docs-llms.txt-0a7ea4" /></a>
  <a href="https://discord.gg/CbAsUR434B"><img src="https://img.shields.io/badge/Discord-Join%20Us-5865F2?logo=discord&logoColor=white" /></a>
</p>

# Ante

**A ghost in your shell.** One ~15 MB Rust binary from [Antigma Labs](https://antigma.ai) with zero runtime dependencies, built to get the most out of any model: in the cloud, fully offline, or driven by another agent.

Bring your own API keys (Anthropic, OpenAI, Gemini, DeepSeek, Grok, OpenRouter, or custom endpoints) or run locally with built-in inference. Works in your terminal, headless CI, Zed and JetBrains ([ACP](ante-acp)), Slack and Discord ([Gateway](examples/ante-gateway)), or as the core of [your own harness](examples/mini-tui).

| [Terminal-Bench 1.0 → 4.1](#continuously-evaluated-and-evolved-in-public) | [Native local inference](#native-local-inference) | [~7× less memory](#a-fraction-of-the-footprint) | [Built for agents too](#use-ante-from-another-agent-or-script) |
|---|---|---|---|
| Benchmarked as shipped, at the frontier for more than a year | Built-in engine and adaptive context down to 32K, no API key needed | ~9× less CPU and ~5× less disk I/O than Claude Code | JSONL headless & daemon, scoped tools, [ACP](ante-acp), [SDK](crates/ante-sdk), [`llms.txt`](https://docs.antigma.ai/llms.txt) |

```sh
curl -fsSL https://ante.run/install.sh | bash
ante                                                            # interactive TUI
ante --offline-model qwen3.8-27b -p "add error handling"        # zero API keys, runs locally
```

> **Already using Claude Code or Codex?** Give them the [`ante` skill](curated/skills/ante/SKILL.md) for cross-model second opinions or to [keep sensitive files local](#keep-sensitive-data-local).  
> **For AI agents:** [`llms.txt`](https://docs.antigma.ai/llms.txt) · [`llms-full.txt`](https://docs.antigma.ai/llms-full.txt) · [`SKILL.md`](curated/skills/ante/SKILL.md)  
> **Build on any layer:** [profiles & skills](curated) to shape the whole agent · [`ante-sdk`](crates/ante-sdk) to drive the runtime from your own interface · [`ante-llm`](crates/llm) to write your own loop on Ante's model layer, starting from the one-file [`mini-ante`](examples/mini-ante) · [how to pick →](https://docs.antigma.ai/usage/build-an-agent)

We care about **the harness, not a co-trained model or a secret prompt**. The harness and the model are a dynamic duo: they should evolve together without being bound together, and prompts belong to the user. In Ante, [one settings profile](#one-binary-many-agents) can define the whole agent, replacement system prompt included.

## Why Ante

### Continuously evaluated and evolved in public

**We keep up with the frontier so you don't have to.** We benchmark the build we ship: each result pins the exact release you can download and links the raw Harbor run for independent audit. For more than a year, Ante has run against every Terminal-Bench release under official timeouts and sandbox resource limits:

- **[Terminal-Bench 4.1](https://antigma.ai/eval)** (current): **65.6% with Gemini 4 Neon**, beating Google's native Antigravity CLI on the same model (61.2%). With DeepSeek V4.1 Flash 1017, **40.9%** against the verified Claude Code row's 38.5%. Ante is the **#1 same-model agent on both**.
- **Terminal-Bench 2.1**: **83.9%** with open-weight DeepSeek V4.1 Flash for **~$18 of inference** (~30× cheaper), edging past Fable 5 in its native Claude Code (83.8%, ~$553).
- **Terminal-Bench 2.0** (early 2026): **#1 verified agent**.
- **Terminal-Bench 1.0** (2025): **#1**.

We evaluate Ante as a harness across model families. [Track record →](https://docs.antigma.ai/benchmarks/eval#track-record)

#### Same model, different harness

[![Benchmark summary for five agent harness configurations running the same DeepSeek model](https://antigma.ai/assets/files/overview-heatmap-86c979b50b72aef4b29d368c5684cecf.png)](https://antigma.ai/blog/2026/08/04/harness-matter)

**[Live cross-model results →](https://antigma.ai/eval)** · [Same-model harness comparison →](https://antigma.ai/blog/2026/08/04/harness-matter) · [Methodology →](https://docs.antigma.ai/benchmarks/eval)

### Native local inference

Local models sit in the same catalog as hosted providers and run the same full prompt and tool stack: no API key, no account, no internet.

- **Self-contained.** Ante installs and runs a hardware-matched inference engine itself, finds models on disk, estimates memory before loading, and manages the server from the TUI.
- **Adaptive context.** The context window scales to the memory you have, along with the skills list and compaction, so the full agent loop runs in windows as small as 32K.
- **Verified.** A curated model list is tested against Ante's loop for loading, chat templates, and tool calling.

![Ante starting on a local model with no sign-in, then adding a command to a small Rust project and running its tests](docs-site/static/assets/cookbook/offline-agent.gif)

`--offline-model` takes a model ID from `ante offline list`, a local GGUF file, or any GGUF on Hugging Face as `<owner>/<repo>:<file>.gguf`. Ante downloads the engine and model automatically when missing:

```sh
ante offline use qwen4-35b-a3b             # save a default local model
ante --offline-model                       # launch interactive TUI offline
ante offline status                        # inspect the local engine
```

We think about the engine layer in public too: [**nanochat-rs**](https://github.com/AntigmaLabs/nanochat-rs) is a small pure-Rust GPT inference core on [candle](https://github.com/huggingface/candle), published as a study project for in-process, agent-native inference.

**[Local models →](https://docs.antigma.ai/local/overview)** · [Offline mode →](https://docs.antigma.ai/local/offline) · [nanochat-rs →](https://github.com/AntigmaLabs/nanochat-rs) · [Where this is going →](https://docs.antigma.ai/experimental/agent-native-inference)

### A fraction of the footprint

Ante is hand-written Rust (~15 MB compressed download, 34.1 MiB unpacked) with heavy primitives like customized `Grep` and `git` embedded in one binary and one process. Across the same 20 parallel tasks in Docker, Ante uses **~7× less peak memory**, **~9× less average CPU**, and **~5× less disk I/O** than Claude Code.

![Resource Usage Comparison](docs-site/docs/benchmarks/compare_animated.gif)

**[Raw numbers →](https://docs.antigma.ai/benchmarks/compare_table)** · [Benchmark details →](https://docs.antigma.ai/benchmarks/eval)

---

These three properties are one design decision. An agent you can **verify**, **run anywhere**, and **afford** is light enough to run by the *thousands*: the substrate for self-organizing intelligence.

## Works alongside Claude Code & Codex

### Orchestrate live sessions with `/term`

**Open an agent in a terminal. Let Ante drive it. Step in whenever you want.** `/term` gives you and Ante a shared view of another interactive session, so coordinating agents feels like working side by side in your terminal.

![Ante opening another agent in a terminal split, sending it a question, reading its answer, and detaching the viewer](docs-site/static/assets/cookbook/ante-term-demo.gif)

```text
/term ante
/term claude
/term codex
```

Each command opens a named terminal and launches the installed CLI when the session is new. Ask the main Ante to give another agent a task, read its progress, send follow-up prompts, or compare answers from several agents. You can watch and type in the same terminal at any time.

Use an agent's native fork command to **branch a saved conversation**, or ask Ante to hand the current task and findings to a fresh session. These terminals make useful **persistent, interactive subagents**: detach a viewer and the agent keeps running; restart Ante and reconnect to the same live session. Run `/term` to find your sessions, attach or detach, and stop them when you're done.

Requires `tmux` and whichever agent CLIs you want to run. [**Terminal orchestration walkthrough →**](https://docs.antigma.ai/usage/tui#terminal-sessions) · [Forking conversations →](https://docs.antigma.ai/usage/tui#fork-a-conversation)

### Use Ante from another agent or script

Ante is built to be called programmatically from CI pipelines, shell scripts, or other coding agents, with structured JSONL output, resumable sessions, and strict tool scoping:

```sh
# Structured JSONL run + session resume
ante --output-format json -p "audit src/auth for race conditions" > run.jsonl
SID=$(jq -r '.event.SessionStart?.session_id // empty' run.jsonl)
ante --resume "$SID" -p "write a minimal regression test"

# Read-only second opinion on a different model/provider
ante --provider gemini --tools Read,Glob,Grep -p "review this design for edge cases"
```

#### Keep sensitive data local

When a cloud-hosted agent (Claude Code, Codex, etc.) needs to process sensitive files without sending their contents to a remote API, delegate the file path to Ante on a local model:

```sh
# Uses your saved default from 'ante offline use' (or pass a model id after --offline-model)
ANTE_TELEMETRY=off ante --offline-model --no-session-save --tools Read,Write \
  -p "Read tickets.csv. Write tickets.redacted.csv replacing names, emails, and phones with [NAME], [EMAIL], [PHONE]. Reply with only the row count."
```

`--tools Read,Write` restricts capabilities to file access, `--no-session-save` leaves no transcript on disk, and `ANTE_TELEMETRY=off` disables log export.

**Install the [`ante` skill](curated/skills/ante/SKILL.md) for your existing agent:**

```sh
# Claude Code
mkdir -p ~/.claude/skills/ante && curl -fsSL https://raw.githubusercontent.com/AntigmaLabs/ante/main/curated/skills/ante/SKILL.md -o ~/.claude/skills/ante/SKILL.md

# Codex / Agent Skills-compatible tools
mkdir -p ~/.agents/skills/ante && curl -fsSL https://raw.githubusercontent.com/AntigmaLabs/ante/main/curated/skills/ante/SKILL.md -o ~/.agents/skills/ante/SKILL.md
```

For full turn control (approvals, steering, interrupts), drive `ante serve --stdio` over JSONL ([protocol reference →](https://docs.antigma.ai/reference/protocol-reference)).

## Quick Start

### Installation

Install the stable release with `curl -fsSL https://ante.run/install.sh | bash` (macOS and Linux; on Windows, use [WSL](https://learn.microsoft.com/windows/wsl/install)). The installer adds `~/.ante/bin` to your shell `PATH`; open a new terminal or run `~/.ante/bin/ante` right away.

```sh
# Nightly channel
curl -fsSL https://ante.run/install.sh | bash -s -- nightly

# Custom install directory already on PATH
curl -fsSL https://ante.run/install.sh | ANTE_INSTALL_DIR=/usr/local/bin bash
```

Start a session by running `ante` in your project directory. If prompted, open `/providers` to sign in or paste an API key, then ask something like: *"Where does this project start, and which test covers that path?"* [Interactive guide →](https://docs.antigma.ai/usage/tui)

### Modes

| Mode | Command | Use it for |
|---|---|---|
| [Interactive TUI](https://docs.antigma.ai/usage/tui) | `ante` | Day-to-day terminal work (`--fullscreen` for alternate screen) |
| [Headless](https://docs.antigma.ai/usage/headless) | `ante -p "..."` | One-shot tasks, scripts, CI, subagent delegation |
| [Server](https://docs.antigma.ai/usage/serve) | `ante serve` | Long-lived JSONL daemon over stdio, Unix socket (`--sock`), or WebSocket |
| [Editor ACP](ante-acp) | `ante acp` | Zed and JetBrains IDEs via Agent Client Protocol (requires `ante-acp`) |
| [Gateway](https://docs.antigma.ai/usage/gateway) | `ante gateway` | Running Ante as a Slack or Discord bot (requires `ante-gateway`) |

### Common commands

```sh
# Pipe a diff into a one-shot review
git diff | ante -p "review this for security issues"

# Update, switch channels, or pin a release
ante update
ante update --channel nightly
ante update --version v0.4.11
```

## One binary, many agents

Ante's behavior lives in a settings file, and `--profile <name>` swaps that file per run: system prompt, tool set, skills, memory, permissions. The same binary can be a full assistant in one terminal and a minimal specialist in the next.

Interactive sessions default to Auto mode, which allows edits and most shell commands. Ante asks for forced removals and forced Git pushes unless your permission rules decide otherwise. Start with `ante --permission-mode strict` to review changes before they run, or configure [permission rules](https://docs.antigma.ai/configuration/permission) for specific tools.

For project-specific workflows, Ante loads `.ante/settings.json` from the nearest ancestor directory, layering tool/skill filters, reasoning effort, and session settings over user defaults. Projects can also define MCP servers in `.mcp.json`, set permission rules and the permission mode, and replace the system prompt. Running Ante in a folder trusts these files; provider, model, and credential choices remain per user.

Curated profiles in [`curated/`](curated) show the range:
- [`pi`](curated/pi): Strips Ante down to four tools (`Read`, `Write`, `Edit`, `Bash`) and a [short replacement system prompt](curated/pi/pi.system-prompt.md).
- [`plan`](curated/plan): Read-only research and planning agent with file mutations disabled; resume the session without `--profile plan` to execute with full tools.
- [`rea`](curated/rea): Reverse-engineering agent backed by Ghidra/REA MCP.
- [`web-search-MCP`](curated/web-search-MCP): Ready-to-use search MCP configs (Exa, Parallel, Firecrawl, DuckDuckGo, Tavily, Perplexity, Brave).

```sh
cp curated/pi/pi.settings.json ~/.ante/
ante --profile pi
```

A profile replaces the settings file (omitted keys fall back to defaults; explicit CLI flags still win). Ante also ships a built-in `bare` profile with no skills, session saving, or auto-memory. Shared servers in `~/.ante/mcp.json` still load; disable them by name with `disabled_mcp_servers` in the profile.

**[Named profiles →](https://docs.antigma.ai/configuration/profiles)** · [Project settings →](https://docs.antigma.ai/configuration/preference#project-settings) · [Curated profiles & skills →](curated)

## See it in action

<table>
<tr>
<td width="50%">

**[Providers, Credentials & Models](https://docs.antigma.ai/usage/providers)**

![Choosing a provider and its credential in /providers, then signing in](docs-site/static/assets/cookbook/providers.gif)

</td>
<td width="50%">

**[Providing Context: Files & Folders](https://docs.antigma.ai/usage/providing-context)**

![Adding file context with @ mentions](docs-site/static/assets/cookbook/files.gif)

</td>
</tr>
<tr>
<td width="50%">

**[Interrupting & Steering](https://docs.antigma.ai/usage/steering)**

![Interrupting the agent with Escape](docs-site/static/assets/cookbook/interrupt.gif)

</td>
<td width="50%">

**[Sub-Agents](https://docs.antigma.ai/extend/subagents#watch-sub-agents-work)**

![Watching sub-agents run in parallel and opening one's transcript](docs-site/static/assets/cookbook/subagents.gif)

</td>
</tr>
</table>

<details>
<summary><b>More: Background Jobs</b></summary>

**[Background Jobs](https://docs.antigma.ai/usage/tui#background-jobs)**

![Checking a background build's output from the footer](docs-site/static/assets/cookbook/background-jobs.gif)

</details>

[Walk through a task in the terminal →](https://docs.antigma.ai/usage/tui)

## Architecture & What's in this repo

```
┌─────────────────────────────────────────────────────────────┐
│                         Clients                             │
│                                                             │
│   ┌───────────┐    ┌───────────┐    ┌────────────────────┐  │
│   │    TUI    │    │ Headless  │    │    ante serve      │  │
│   │  (ante)   │    │ (ante -p) │    │   stdio/sock/ws    │  │
│   └─────┬─────┘    └─────┬─────┘    └─────────┬──────────┘  │
└─────────┼────────────────┼─────────────────────┼────────────┘
          │                │                     │
          ▼                ▼                     ▼
┌─────────────────────────────────────────────────────────────┐
│                         Daemon                              │
│                                                             │
│   Session ──▶ Turn ──▶ Step                                │
│                                                             │
│   ┌──────────┐  ┌──────────────┐  ┌───────────────────┐     │
│   │  Tools   │  │  Permission  │  │  Skills / Agents  │     │
│   └──────────┘  └──────────────┘  └───────────────────┘     │
└────────────────────────┬────────────────────────────────────┘
                         │
                         ▼
┌─────────────────────────────────────────────────────────────┐
│                     LLM Providers                           │
│                                                             │
│   Anthropic · OpenAI · Gemini · Grok · Open Router · Local  │
└─────────────────────────────────────────────────────────────┘
```

- **Applications:**
  - [`ante-acp`](ante-acp) — [Agent Client Protocol](https://agentclientprotocol.com) server driving Ante from editors like Zed and JetBrains IDEs.
- **Protocol & SDKs:**
  - [`crates/protocol-shape`](crates/protocol-shape) — Wire message schema spoken by `ante serve`.
  - [`crates/ante-sdk`](crates/ante-sdk) — Async Rust SDK for controlling Ante over stdio or Unix domain sockets.
- **Core Primitives:**
  - [`crates/exec`](crates/exec) — Bounded async process execution.
  - [`crates/llm`](crates/llm) — Streaming LLM client for Anthropic, OpenAI, Gemini and Chat Completions servers ([`ante-llm`](https://crates.io/crates/ante-llm)).
- **Evaluation:**
  - [`ante-harbor/`](ante-harbor) — Harbor agent adapter behind our [Terminal-Bench results](https://antigma.ai/eval).
- **Profiles, Skills & Docs:**
  - [`curated/`](curated) — Reusable settings profiles (`pi`, `plan`, `rea`, web-search MCPs) and Agent Skills (`ante`, `harbor`, `simplify`).
  - [`docs-site/`](docs-site) — Source for [docs.antigma.ai](https://docs.antigma.ai).
- **Examples:**
  - [`examples/mini-tui`](examples/mini-tui) — One-file chat TUI on [`ante-sdk`](https://crates.io/crates/ante-sdk): a starting point for your own harness.
  - [`examples/ante-gateway`](examples/ante-gateway) — Slack and Discord gateway for Ante, on `ante-sdk`.
  - [`examples/mini-ante`](examples/mini-ante) — One-file coding agent loop on [`ante-llm`](https://crates.io/crates/ante-llm): own the loop, keep Ante's model layer.

### Installing the companion apps

Install ACP and the gateway from crates.io (or from this checkout with `cargo install --path ante-acp` / `cargo install --path examples/ante-gateway`):

```sh
cargo install ante-acp ante-gateway
```

Once on `PATH`, run them directly (`ante-acp`, `ante-gateway`) or dispatch via `ante`:

```sh
ante acp       # runs ante-acp
ante gateway   # runs ante-gateway
```

## The bigger picture

Ante is designed for **cellular-native** agents: like cells in an organism, tiny, expendable, massively replicated. That thesis is why the three headline claims exist. A cell-scale agent must be *verified* (reliability compounds at scale), *tiny* (every byte is multiplied by thousands), and *self-contained* (no runtime to install, no service to phone home to). Read more in our [philosophy](https://docs.antigma.ai/start/philosophy) and [agent organization patterns](https://docs.antigma.ai/experimental/agent-org).

## Documentation

- **Humans:** [docs.antigma.ai](https://docs.antigma.ai) · [Live benchmarks](https://antigma.ai/eval) · [Discord](https://discord.gg/CbAsUR434B)
- **AI agents:** [`llms.txt`](https://docs.antigma.ai/llms.txt) · [`llms-full.txt`](https://docs.antigma.ai/llms-full.txt) · [`curated/skills/ante/SKILL.md`](curated/skills/ante/SKILL.md)

## FAQ

### Why another terminal agent?

The name is the answer: **An**other **Te**rminal agent, and *ante*, the stake you put on the table to play. Ante is fast, lightweight, and the only terminal agent with native local inference built in. We believe a self-contained agent core that self-organizes is the foundation of the coming agent economy.

<details>
<summary><b>How is Ante different from other agents?</b></summary>

Ante has the features you expect from agents like Claude Code or Codex: sub-agents, skills, MCP, persistent memory. The difference is the build philosophy.

- Built from scratch in Rust: one ~15 MB compressed executable (34.1 MiB unpacked, the figure our [harness comparison](https://antigma.ai/blog/2026/08/04/harness-matter) tables report) with customized `Grep` and `git` running in-process. Most similar tools ship on Node.js or CPython with an order-of-magnitude larger footprint.
- Native local inference: Ante runs the engine itself and adapts its context window to the model, so a local model is all it needs with zero external dependencies.
- No vendor lock-in: no account required; reuse your existing API credentials. An opt-in, integrated server-side experience lives at [antix.antigma.ai](https://antix.antigma.ai).
- Every claim is backed by public, reproducible Harbor benchmarks of the exact builds we ship: [antigma.ai/eval](https://antigma.ai/eval).

</details>

<details>
<summary><b>Why care about memory and I/O if model inference is usually the bottleneck?</b></summary>

For a single interactive session, runtime overhead matters less than inference latency. When you scale to hundreds or thousands of self-organizing agents running in parallel, or pack parallel tasks into CI containers, every megabyte and CPU cycle multiplies.

</details>

<details>
<summary><b>Can I run Ante completely offline?</b></summary>

Yes. Ante has a built-in local inference engine that handles installation, model discovery, and memory sizing automatically. No API keys or internet connection required.

</details>

<a id="supported-providers"></a>

<details>
<summary><b>Can I use my own custom models or providers?</b></summary>

Run `/add-provider` in the TUI to connect your endpoint, then select it in `/providers`. For custom headers and advanced options, see the [custom catalog examples](https://docs.antigma.ai/reference/catalog-reference#custom-catalog).

</details>

<details>
<summary><b>What is <code>ante serve</code> mode for?</b></summary>

Server mode runs Ante as a long-lived daemon communicating over a structured JSONL protocol (`stdio`, Unix socket, or WebSocket), ideal for editor plugins, web UIs, agent orchestration, and custom harnesses built on [`ante-sdk`](crates/ante-sdk).

</details>

## Trust, License & Open-Sourcing

- **Open-source crates & tools:** Source code in this repository (`ante-sdk`, `protocol-shape`, `exec`, `llm`, `ante-acp`, `ante-harbor`, examples, curated profiles/skills) is licensed under [Apache License 2.0](LICENSE).
- **Prebuilt binary & roadmap:** The `ante` binary is free for personal and commercial use under the [Binary Preview Terms](BINARY-TERMS.md). We are refactoring and open-sourcing the agent core piece by piece; progress is tracked in [#21](https://github.com/AntigmaLabs/ante/issues/21).
- **Don't trust, verify:** Curious what the prebuilt binary does? Follow our reproducible [**Ante decompiles Ante**](curated/README.md#ante-decompiles-ante) walkthrough using Ghidra and REA, complete with SHA-256-verifiable decompiled output attached to releases.

For now, the most useful contribution is a [GitHub issue](https://github.com/AntigmaLabs/ante/issues/new/choose) or a curated profile/skill PR; see [CONTRIBUTING.md](CONTRIBUTING.md).
