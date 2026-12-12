# ante-acp

[Agent Client Protocol](https://agentclientprotocol.com) agent for
[Ante](https://github.com/AntigmaLabs/ante). ACP clients such as Zed and the
JetBrains IDEs launch it over stdio; it drives an installed `ante` binary.

Status: work in progress. It answers `initialize`, runs sessions
(`session/new`, `session/set_mode`, `session/cancel`), each on its own
`ante serve --stdio` child, and runs prompts: text, `@`-mentioned files,
embedded selections, and images reach Ante, and the reply streams back as
message and thought chunks. A prompt sent while a turn is running steers that
turn. Tool calls show up as they run, with their kind, the file they touch,
a diff for Edit and Write, progress lines, and their result. When Ante
needs approval for a call, the client gets a permission request with Allow,
Always allow in this session, and Reject; cancelling the turn denies it. Ante's
permission modes (strict, auto, yolo) appear as the session's modes,
starting from the user's settings.

Not yet:

- Reopening a session. A client that tries to restore an earlier thread (Zed
  does this for a project's last thread on relaunch) is told that loading
  sessions is not supported; open a new thread instead.
- Questions from the model. Ante's AskUser tool is left out of the session,
  so the model decides on its own instead of asking you to choose.
- MCP servers and additional directories passed by the client are ignored.

## Install & Run

Zed and the JetBrains IDEs can install Ante from the
[ACP registry](https://agentclientprotocol.com/registry). Every
[release](https://github.com/AntigmaLabs/ante/releases) also carries
`ante-acp-<version>-<platform>.tar.gz` archives with `ante-acp` and the
matching `ante` side by side; unpack one anywhere and point your client at
`ante-acp`.

Or install `ante-acp` from crates.io next to an installed `ante`:

```bash
cargo install ante-acp
```

To build this checkout instead, run `cargo install --path ante-acp` from the repository root.

Once installed, it can be invoked via `ante` or directly:

```bash
ante acp   # dispatches to ante-acp with ANTE pointing at that ante binary
# or
ante-acp
```

Launched directly, `ante-acp` uses `--executable <PATH>`, else the `ante` in
its own directory, else `ante` on `PATH`.

## Signing in

When the client supports terminal login, `initialize` offers one method,
`ante-login`. The client reruns the agent with `--login`, which runs
`ante auth login` in a terminal and exits with its status. You can run
`ante-acp --login` yourself too. A turn whose sign-in has expired fails with
`auth_required`.

Zed, in `settings.json`:

```json
{ "agent_servers": { "ante": { "type": "custom", "command": "ante", "args": ["acp"] } } }
```

## Requirements

`ante` 0.2.1 or newer, checked with `ante --version` when the client sends
`initialize`. Set `ANTE_ACP_SKIP_VERSION_CHECK=1` to skip the check
(development builds of `ante` report `0.1.0`).

Logs go to stderr at `info`; set `RUST_LOG` to change the level.
