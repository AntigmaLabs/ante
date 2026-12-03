//! A coding agent in one file: a model, three tools, and the loop between them.
//!
//! `ante-llm` handles the model call: the wire format, streaming, retries, and
//! errors. This file handles the rest: the tools, the conversation, and when
//! to stop.
//!
//!     ANTHROPIC_API_KEY=... cargo run -- "what does this project do?"

use std::{env, io::Write, sync::Arc};

use ante_llm::{
    anthropic::{self, Anthropic},
    auth::{AuthedClient, Placement},
    client::{ChatClient, Client},
    gemini::{self, Gemini},
    openai::{self, OpenAi},
    openai_compatible::OpenAiCompatible,
    streaming,
    types::{
        ChatRequest, Content, ContentPart, Message, StreamEvent, ToolDefinition, ToolResult,
        ToolUse, normalize_tool_schema,
    },
};
use serde_json::json;

const MAX_STEPS: usize = 30;

const SYSTEM: &str = "You are a coding agent working in the user's current directory. \
    Use the tools to look before you answer. Keep answers short.";

#[tokio::main]
async fn main() {
    if let Err(error) = run().await {
        // `LlmError` names the failure the same way for every provider:
        // "authentication error", "rate limited", "context window exceeded", ...
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

async fn run() -> Result<(), Box<dyn std::error::Error>> {
    let task = env::args().skip(1).collect::<Vec<_>>().join(" ");
    if task.is_empty() {
        return Err("usage: mini-ante <task>".into());
    }
    let (client, model) = client_from_env()?;

    // The request carries the whole conversation. Each step appends to it.
    let mut request =
        ChatRequest::new(model).with_system(SYSTEM).with_tools(tools()).with_user_text(task);

    for _ in 0..MAX_STEPS {
        // 1. Call the model, printing text as it streams in.
        let stream = client.stream_chat(request.clone()).await?;
        let response = streaming::collect(stream, |event| {
            if let StreamEvent::TextDelta(text) = event {
                print!("{text}");
                let _ = std::io::stdout().flush();
            }
        })
        .await
        .into_result()?;

        // 2. Keep the model's message as it came back. It can carry
        //    reasoning the provider needs replayed on the next call.
        let calls: Vec<ToolUse> = response.message.content.tool_uses().cloned().collect();
        request = request.with_message(response.message);

        // 3. No tool calls means the model is done.
        if calls.is_empty() {
            println!();
            return Ok(());
        }

        // 4. Run every call and answer them all in one user message.
        let mut results = Vec::new();
        for call in &calls {
            results.push(ContentPart::ToolResult(run_tool(call).await));
        }
        request = request.with_message(Message::user(Content::Parts(results)));
    }
    Err(format!("stopped after {MAX_STEPS} steps").into())
}

/// The tools the model may call. `normalize_tool_schema` rewrites each schema
/// into the subset every provider accepts.
fn tools() -> Vec<ToolDefinition> {
    let tool = |name: &str, description: &str, schema: serde_json::Value| ToolDefinition {
        name: name.into(),
        description: Some(description.into()),
        input_schema: normalize_tool_schema(&schema),
    };
    let path = json!({
        "type": "object",
        "properties": { "path": { "type": "string" } },
        "required": ["path"],
    });
    vec![
        tool("list_files", "List the entries of a directory.", path.clone()),
        tool("read_file", "Read a UTF-8 text file.", path),
        tool(
            "run_command",
            "Run a shell command after the user approves it. Returns stdout and stderr.",
            json!({
                "type": "object",
                "properties": { "command": { "type": "string" } },
                "required": ["command"],
            }),
        ),
    ]
}

/// Run one tool call. Every failure goes back to the model as an error result,
/// so it can correct itself instead of ending the turn.
async fn run_tool(call: &ToolUse) -> ToolResult {
    let arg = |key: &str| call.args.get(key).and_then(|v| v.as_str()).unwrap_or_default();
    eprintln!("\n> {} {}", call.name, call.args);

    let outcome: Result<String, String> = if let Some(bad) = &call.malformed_args {
        // The model sent arguments that are not JSON. Tell it what went wrong.
        Err(format!("arguments were not valid JSON: {}", bad.error))
    } else {
        match call.name.as_str() {
            "list_files" => list_files(arg("path")),
            "read_file" => std::fs::read_to_string(arg("path")).map_err(|e| e.to_string()),
            "run_command" => run_command(arg("command")).await,
            other => Err(format!("unknown tool {other}")),
        }
    };

    let (text, is_error) = match outcome {
        Ok(text) => (text, false),
        Err(text) => (text, true),
    };
    ToolResult { tool_use_id: call.id.clone(), content: Content::text(text), is_error }
}

fn list_files(path: &str) -> Result<String, String> {
    let mut names = Vec::new();
    for entry in std::fs::read_dir(path).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let slash = if entry.path().is_dir() { "/" } else { "" };
        names.push(format!("{}{slash}", entry.file_name().to_string_lossy()));
    }
    names.sort();
    Ok(names.join("\n"))
}

async fn run_command(command: &str) -> Result<String, String> {
    eprint!("run `{command}`? [y/N] ");
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer).map_err(|e| e.to_string())?;
    if answer.trim() != "y" {
        return Err("the user declined to run this command".into());
    }
    let output = tokio::process::Command::new("sh")
        .args(["-c", command])
        .output()
        .await
        .map_err(|e| e.to_string())?;
    Ok(format!(
        "exit status: {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    ))
}

/// Pick a provider from the environment. Every client implements the same
/// `ChatClient` trait, so the loop above never knows which one it drives.
fn client_from_env() -> Result<(Arc<dyn ChatClient>, String), Box<dyn std::error::Error>> {
    let http = reqwest::Client::new();
    let model = |default: Option<&str>| match (env::var("MODEL").ok(), default) {
        (Some(model), _) => Ok(model),
        (None, Some(default)) => Ok(default.to_string()),
        (None, None) => Err("set MODEL to the model id to use"),
    };

    if let Ok(base_url) = env::var("LLM_BASE_URL") {
        // Any Chat Completions server, such as a local llama.cpp.
        let auth = match env::var("LLM_API_KEY") {
            Ok(key) => AuthedClient::static_key(http, Placement::Bearer, key),
            Err(_) => AuthedClient::unauthenticated(http),
        };
        let client = OpenAiCompatible::new(Client::new(base_url, auth));
        return Ok((Arc::new(client), model(None)?));
    }
    if let Ok(key) = env::var("ANTHROPIC_API_KEY") {
        let auth = AuthedClient::static_key(http, Placement::Header("x-api-key".into()), key);
        let client = Anthropic::new(Client::new(anthropic::BASE_URL, auth));
        return Ok((Arc::new(client), model(Some("claude-sonnet-5-5"))?));
    }
    if let Ok(key) = env::var("OPENAI_API_KEY") {
        let auth = AuthedClient::static_key(http, Placement::Bearer, key);
        let client = OpenAi::new(Client::new(openai::BASE_URL, auth));
        return Ok((Arc::new(client), model(Some("gpt-6-luna"))?));
    }
    if let Ok(key) = env::var("GEMINI_API_KEY") {
        let auth = AuthedClient::static_key(http, Placement::Header("x-goog-api-key".into()), key);
        let client = Gemini::new(Client::new(gemini::BASE_URL, auth));
        return Ok((Arc::new(client), model(None)?));
    }
    Err("set ANTHROPIC_API_KEY, OPENAI_API_KEY, GEMINI_API_KEY, or LLM_BASE_URL".into())
}
