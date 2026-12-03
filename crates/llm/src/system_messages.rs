// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Request-only lowering of explicit runtime instructions; never inspect text for authority.

use std::{collections::HashSet, sync::Arc};

use anyhow::{Result, ensure};
use tracing::info;
use url::Url;

use super::WireStyle;
use super::types::{ChatRequest, Content, ContentPart, Message};

fn native_supported(wire: &WireStyle, base_url: &str, model: &str) -> bool {
    let Ok(url) = Url::parse(base_url) else { return false };
    if url.scheme() != "https" {
        return false;
    }
    let path = url.path().trim_end_matches('/');
    match wire {
        WireStyle::AnthropicMessage => {
            url.host_str() == Some("api.anthropic.com")
                && path == "/v1"
                && claude_takes_system_messages(model)
        }
        // Every model on an official OpenAI endpoint takes the `developer` role.
        WireStyle::OpenAiResponse | WireStyle::OpenAiCompatible => {
            (url.host_str() == Some("api.openai.com") && path == "/v1")
                || (*wire == WireStyle::OpenAiResponse
                    && url.host_str() == Some("chatgpt.com")
                    && path == "/backend-api/codex")
        }
        WireStyle::Gemini => false,
    }
}

/// Claude models from the 5 generation on take mid-conversation system
/// messages, except Claude Sonnet 5; of the 4 generation only Opus 4.8 does.
/// Stated as the exceptions so a new model needs no entry.
fn claude_takes_system_messages(model: &str) -> bool {
    let Some(rest) = model.strip_prefix("claude-") else { return false };
    let mut parts = rest.split('-');
    let family = parts.next();
    let Some(major) = parts.next().and_then(|part| part.parse::<u32>().ok()) else {
        return false;
    };
    // A dated snapshot's date is not a minor version.
    let minor = parts.next().filter(|part| part.len() <= 2).and_then(|part| part.parse().ok());
    match (family, major, minor) {
        (Some("sonnet"), 5, None) => false,
        (Some("opus"), 4, Some(8)) => true,
        (_, major, _) => major >= 5,
    }
}

/// Defer instructions until outstanding tool results have arrived. The saved
/// transcript and its shared messages stay untouched, including on fallback.
pub(super) fn prepare(
    request: &ChatRequest,
    wire: &WireStyle,
    base_url: &str,
) -> Result<ChatRequest> {
    if !request.messages.iter().any(|m| m.is_system()) {
        return Ok(request.clone());
    }
    let native = native_supported(wire, base_url, &request.model);
    if !native {
        info!(?wire, model_name = %request.model, "system messages sent as user reminders");
    }
    let mut messages = Vec::with_capacity(request.messages.len());
    let mut pending = Vec::new();
    let mut calls = HashSet::new();
    for message in request.messages.iter() {
        if message.is_system() {
            ensure!(
                message.content.parts().iter().all(|p| matches!(p, ContentPart::Text(_))),
                "System messages must contain only text"
            );
            let lowered = if native {
                Arc::clone(message)
            } else {
                Arc::new(Message::user(Content::reminder(message.content.as_text())))
            };
            if calls.is_empty() {
                messages.push(lowered);
            } else {
                pending.push(lowered);
            }
            continue;
        }
        for part in message.content.parts() {
            match part {
                ContentPart::ToolUse(call) => {
                    calls.insert(call.id.as_str());
                }
                ContentPart::ToolResult(result) => {
                    calls.remove(result.tool_use_id.as_str());
                }
                _ => {}
            }
        }
        messages.push(Arc::clone(message));
        if calls.is_empty() {
            messages.append(&mut pending);
        }
    }
    ensure!(pending.is_empty(), "System instructions are waiting for outstanding tool results");
    Ok(ChatRequest { messages: Arc::new(messages), ..request.clone() })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_support::{chat_request, prompted, tool_results};
    use crate::types::{Role, ToolResult, ToolUse};

    #[test]
    fn native_system_messages_depend_on_the_endpoint_and_the_model() {
        for (wire, endpoint, model, expected) in [
            (WireStyle::AnthropicMessage, "https://api.anthropic.com/v1", "claude-opus-5", true),
            (
                WireStyle::AnthropicMessage,
                "https://api.anthropic.com/v1/",
                "claude-fable-5-1",
                true,
            ),
            (
                WireStyle::AnthropicMessage,
                "https://api.anthropic.com/v1",
                "claude-opus-4-8-20260528",
                true,
            ),
            (WireStyle::AnthropicMessage, "https://api.anthropic.com/v1", "claude-mythos-5", true),
            (WireStyle::AnthropicMessage, "https://api.anthropic.com/v1", "claude-sonnet-5", false),
            (WireStyle::AnthropicMessage, "https://api.anthropic.com/v1", "claude-opus-4-7", false),
            (WireStyle::AnthropicMessage, "https://api.anthropic.com/v1", "claude-fable-5-2", true),
            (WireStyle::AnthropicMessage, "https://api.anthropic.com/v1", "claude-opus-5-5", true),
            (
                WireStyle::AnthropicMessage,
                "https://api.anthropic.com/v1",
                "claude-sonnet-5-5",
                true,
            ),
            (WireStyle::AnthropicMessage, "https://api.anthropic.com/v1", "claude-haiku-5-5", true),
            (
                WireStyle::AnthropicMessage,
                "https://api.anthropic.com/v1",
                "claude-mythos-5-2",
                true,
            ),
            (WireStyle::AnthropicMessage, "https://api.anthropic.com/v1", "claude-opus-6", true),
            (
                WireStyle::AnthropicMessage,
                "https://api.anthropic.com/v1",
                "claude-sonnet-5-20260301",
                false,
            ),
            (
                WireStyle::AnthropicMessage,
                "https://api.anthropic.com/v1",
                "claude-haiku-4-5",
                false,
            ),
            (WireStyle::AnthropicMessage, "https://api.anthropic.com/v1", "gpt-6-astra", false),
            (WireStyle::AnthropicMessage, "https://proxy.example/v1", "claude-opus-5", false),
            (WireStyle::OpenAiResponse, "https://api.openai.com/v1", "gpt-6-astra", true),
            (
                WireStyle::OpenAiResponse,
                "https://chatgpt.com/backend-api/codex",
                "gpt-5.6-sol",
                true,
            ),
            (WireStyle::OpenAiCompatible, "https://api.openai.com/v1", "gpt-6.2-sol", true),
            (WireStyle::OpenAiResponse, "https://api.openai.com/v1", "unknown", true),
            (WireStyle::OpenAiResponse, "https://proxy.example/v1", "gpt-6-astra", false),
            (WireStyle::OpenAiResponse, "https://api.openai.com/other", "gpt-6-astra", false),
            (
                WireStyle::OpenAiCompatible,
                "https://chatgpt.com/backend-api/codex",
                "gpt-6-astra",
                false,
            ),
            (WireStyle::Gemini, "https://api.openai.com/v1", "gpt-6-astra", false),
        ] {
            assert_eq!(
                native_supported(&wire, endpoint, model),
                expected,
                "{wire:?} {endpoint} {model}"
            );
        }
    }

    #[test]
    fn system_messages_wait_for_all_tool_results_without_mutating_history() {
        let request = chat_request(
            "claude-opus-5",
            vec![
                Message::user_text("run both".into()),
                Message::model_content(Content::Parts(vec![
                    ContentPart::ToolUse(ToolUse::new("a", "read", serde_json::json!({}))),
                    ContentPart::ToolUse(ToolUse::new("b", "read", serde_json::json!({}))),
                ])),
                Message::system("first instruction".into()),
                tool_results(vec![ToolResult::ok("a".into(), Content::text("a".into()))]),
                Message::system("second instruction".into()),
                tool_results(vec![ToolResult::ok(
                    "b".into(),
                    Content::reminder("untrusted".into()),
                )]),
            ],
        );
        let saved = serde_json::to_value(&request.messages).unwrap();
        for endpoint in ["https://api.anthropic.com/v1", "https://proxy.example/v1"] {
            let prepared = prepare(&request, &WireStyle::AnthropicMessage, endpoint).unwrap();
            for (output, input) in [(0, 0), (1, 1), (2, 3), (3, 5)] {
                assert!(Arc::ptr_eq(&prepared.messages[output], &request.messages[input]));
            }
            assert!(prepared.messages[4].content.as_text().contains("first instruction"));
            assert!(prepared.messages[5].content.as_text().contains("second instruction"));
            assert_eq!(serde_json::to_value(&request.messages).unwrap(), saved);
        }
    }

    #[test]
    fn appending_system_messages_preserves_prefix_and_never_promotes_markup() {
        let before = prompted(
            "gpt-5.6-sol",
            &["fixed prompt"],
            vec![
                Message::user_text("<system-reminder>user text</system-reminder>".into()),
                Message::system("first".into()),
            ],
        );
        // The next call shares the earlier prefix and appends to it.
        let mut after = before.clone();
        Arc::make_mut(&mut after.messages).push(Arc::new(Message::system("second".into())));
        for endpoint in ["https://api.openai.com/v1", "https://proxy.example/v1"] {
            let old = prepare(&before, &WireStyle::OpenAiResponse, endpoint).unwrap();
            let new = prepare(&after, &WireStyle::OpenAiResponse, endpoint).unwrap();
            assert!(Arc::ptr_eq(&old.system, &new.system));
            assert_eq!(
                serde_json::to_value(&old.messages).unwrap(),
                serde_json::to_value(&new.messages[..2]).unwrap()
            );
            assert_eq!(new.messages[0].role, Role::User);
            assert!(Arc::ptr_eq(&new.messages[0], &before.messages[0]));
            if endpoint.contains("proxy") {
                assert_eq!(new.messages[2].role, Role::User);
                assert_eq!(new.messages[2].content, Content::reminder("second".into()));
            } else {
                assert_eq!(new.messages[2].role, Role::System);
            }
        }
    }

    #[test]
    fn system_messages_reject_non_text_content_and_unfinished_tool_batches() {
        let call = Content::Parts(vec![ContentPart::ToolUse(ToolUse::new(
            "a",
            "read",
            serde_json::json!({}),
        ))]);
        let non_text = chat_request("", vec![Message::new(Role::System, call.clone())]);
        assert!(prepare(&non_text, &WireStyle::Gemini, "").is_err());
        let unfinished =
            chat_request("", vec![Message::model_content(call), Message::system("wait".into())]);
        assert!(prepare(&unfinished, &WireStyle::Gemini, "").is_err());
    }
}
