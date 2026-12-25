// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::types::{
    AnthropicMessage, AnthropicTool, AnthropicToolChoice, CacheControl, MessageRequest,
    OutputConfig, OutputEffort, SystemBlock, ThinkingConfig,
    ThinkingDisplay as AnthropicThinkingDisplay, Ttl,
};
use crate::DEFAULT_MAX_TOKENS;
use crate::effort;
use crate::types::{CacheTtl, ChatRequest, Content, Effort, Message, ThinkingDisplay, ToolChoice};
use anyhow::{Context, Result, bail};

const MIN_THINKING_BUDGET_TOKENS: u32 = 1024;

/// Request → Anthropic wire messages, dropping any left empty by the unsigned-thinking strip.
/// A conversion failure aborts the request: silently dropping a message could
/// break tool_use/tool_result pairing and corrupt the transcript server-side.
fn anthropic_messages(request: &ChatRequest) -> Result<Vec<AnthropicMessage>> {
    let mut messages = request
        .messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            AnthropicMessage::try_from(m.as_ref())
                .with_context(|| format!("failed to convert message {i} for Anthropic request"))
        })
        .collect::<Result<Vec<_>>>()?;
    messages.retain(|m| !m.is_content_empty());
    // Judge consecutive system messages as one section, after stripping
    // empty assistant turns. Invalid placements use the reminder fallback.
    let mut start = 0;
    while start < messages.len() {
        if messages[start].role != "system" {
            start += 1;
            continue;
        }
        let mut end = start + 1;
        while end < messages.len() && messages[end].role == "system" {
            end += 1;
        }
        let follows_user = start > 0 && messages[start - 1].role == "user";
        let precedes_assistant = end == messages.len() || messages[end].role == "assistant";
        if !follows_user || !precedes_assistant {
            for message in &mut messages[start..end] {
                *message = AnthropicMessage::try_from(&Message::user(Content::reminder(
                    message.content.as_text(),
                )))?;
            }
        }
        start = end;
    }
    Ok(messages)
}

/// The request's tool choice as Anthropic spells it.
fn anthropic_tool_choice(request: &ChatRequest) -> Result<Option<AnthropicToolChoice>> {
    let Some(choice) = request.resolved_tool_choice()? else {
        return Ok(None);
    };
    let model = request.model.replace('.', "-");
    if matches!(choice, ToolChoice::Required | ToolChoice::Tool(_))
        && (model.contains("claude-sonnet-5-5") || is_claude_56(&model))
    {
        bail!("{} does not support forced tool_choice", request.model);
    }
    Ok(Some(match choice {
        ToolChoice::Required => AnthropicToolChoice::Any,
        ToolChoice::Tool(name) => AnthropicToolChoice::Tool { name: name.clone() },
        ToolChoice::Forbid => AnthropicToolChoice::None,
    }))
}

/// `declared` is the effort levels the model declares, if any.
pub(in crate::anthropic) fn to_message_request(
    request: &ChatRequest,
    thinking_display: Option<ThinkingDisplay>,
    declared: Option<&[Effort]>,
) -> Result<MessageRequest> {
    let max_tokens = request.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS);

    // Anthropic caches tools → system → messages. Keep the first two prefixes
    // reusable across conversations while automatic caching follows the history.
    // Every breakpoint shares one TTL: a longer one may not follow a shorter.
    let cache = request.cache_ttl.map(|ttl| CacheControl::Ephemeral {
        ttl: match ttl {
            CacheTtl::Short => None,
            CacheTtl::Long => Some(Ttl::Hour),
        },
    });
    let mut system = system_blocks(request);
    if let Some(last) = system.as_mut().and_then(|blocks| blocks.last_mut()) {
        last.cache_control = cache.clone();
    }
    let tools = request
        .tools
        .iter()
        .cloned()
        .enumerate()
        .map(|(i, definition)| AnthropicTool::Function {
            definition,
            cache_control: cache.clone().filter(|_| i + 1 == request.tools.len()),
            eager_input_streaming: false,
        })
        .collect();

    let display = thinking_display.map(|display| match display {
        ThinkingDisplay::Off => AnthropicThinkingDisplay::Omitted,
        ThinkingDisplay::Concise | ThinkingDisplay::Detailed => {
            AnthropicThinkingDisplay::Summarized
        }
    });
    let (thinking_config, output_config) = thinking_and_output_config(
        model_class(&request.model),
        request.effort,
        declared,
        max_tokens,
        display,
    )?;
    let tool_choice = anthropic_tool_choice(request)?;

    tracing::debug!(
        model = %request.model,
        effort = ?request.effort,
        thinking_config = ?thinking_config,
        output_effort = ?output_config.as_ref().map(|c| &c.effort),
        "Anthropic effort config"
    );

    Ok(MessageRequest {
        model: request.model.clone(),
        messages: anthropic_messages(request)?,
        system,
        tools: Some(tools),
        tool_choice,
        max_tokens,
        thinking: thinking_config,
        stop_sequences: request.stop_sequences.clone(),
        output_config,
        cache_control: cache,
        ..Default::default()
    })
}

/// How a model takes its effort knob over Anthropic Messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ModelClass {
    /// Adaptive thinking that cannot be turned off (Opus 5.5, Sonnet and Opus 5.6, Fable 5).
    AlwaysOnAdaptive,
    /// Sonnet 5.5 uses between-tools thinking at the lowest setting.
    AdaptiveBetweenTools,
    /// Adaptive thinking with the full effort ladder; every other model.
    Adaptive,
    /// GLM on this wire takes only extended thinking with a token budget.
    Budget,
}

fn is_claude_56(normalized: &str) -> bool {
    normalized.contains("claude-opus-5-6") || normalized.contains("claude-sonnet-5-6")
}

fn model_class(model_id: &str) -> ModelClass {
    let m = model_id.replace('.', "-");
    if is_claude_56(&m) || m.contains("claude-opus-5-5") || m.contains("claude-fable-5") {
        return ModelClass::AlwaysOnAdaptive;
    }
    if m.contains("claude-sonnet-5-5") {
        return ModelClass::AdaptiveBetweenTools;
    }
    if m.starts_with("glm-") {
        return ModelClass::Budget;
    }
    ModelClass::Adaptive
}

/// What the wire sends for each level; `None` turns thinking off.
const SPELLING: &[(Effort, Option<OutputEffort>)] = &[
    (Effort::Min, None),
    (Effort::Low, Some(OutputEffort::Low)),
    (Effort::Medium, Some(OutputEffort::Medium)),
    (Effort::High, Some(OutputEffort::High)),
    (Effort::XHigh, Some(OutputEffort::XHigh)),
    (Effort::Max, Some(OutputEffort::Max)),
];

impl ModelClass {
    /// The levels a model of this class takes: those it declares, else a guess.
    /// Always-on models cannot turn thinking off, so their guess has no `min`.
    fn levels(self, declared: Option<&[Effort]>) -> &[Effort] {
        declared.unwrap_or_else(|| match self {
            ModelClass::AlwaysOnAdaptive => &Effort::ALL[1..],
            ModelClass::AdaptiveBetweenTools | ModelClass::Adaptive | ModelClass::Budget => {
                &Effort::ALL
            }
        })
    }
}

/// The distinct effort levels an Anthropic model exposes.
pub(crate) fn effort_levels(model_id: &str, declared: Option<&[Effort]>) -> Vec<Effort> {
    effort::offered_levels(SPELLING, model_class(model_id).levels(declared))
}

/// The share of `max_tokens` a budget model spends thinking at each effort.
fn thinking_share(effort: OutputEffort) -> (u32, u32) {
    match effort {
        OutputEffort::Low => (1, 8),
        OutputEffort::Medium => (1, 5),
        OutputEffort::High => (2, 5),
        OutputEffort::XHigh => (3, 5),
        OutputEffort::Max => (4, 5),
    }
}

fn thinking_and_output_config(
    class: ModelClass,
    requested: Option<Effort>,
    declared: Option<&[Effort]>,
    max_tokens: u32,
    display: Option<AnthropicThinkingDisplay>,
) -> Result<(Option<ThinkingConfig>, Option<OutputConfig>)> {
    let Some(requested) = requested else {
        return Ok((None, None));
    };
    // An outer `None` means the model takes no level this wire spells, so no
    // effort is sent, as when none is set; `Some(None)` means thinking off.
    let resolved = effort::resolve_among(SPELLING, class.levels(declared), requested);
    let config = match (class, resolved) {
        (_, None) => (None, None),
        (ModelClass::AdaptiveBetweenTools, Some(None)) => {
            (Some(ThinkingConfig::BetweenTools), None)
        }
        (_, Some(None)) => (Some(ThinkingConfig::Disabled), None),
        (ModelClass::Budget, Some(Some(effort))) => {
            if max_tokens <= MIN_THINKING_BUDGET_TOKENS {
                bail!(
                    "Anthropic extended thinking requires max_tokens greater than \
                     {MIN_THINKING_BUDGET_TOKENS}, got {max_tokens}"
                );
            }
            let (numerator, denominator) = thinking_share(effort);
            let proportional_budget =
                u64::from(max_tokens) * u64::from(numerator) / u64::from(denominator);
            let budget_tokens =
                (proportional_budget as u32).clamp(MIN_THINKING_BUDGET_TOKENS, max_tokens - 1);
            (Some(ThinkingConfig::Enabled { budget_tokens, display }), None)
        }
        (_, Some(Some(effort))) => {
            (Some(ThinkingConfig::Adaptive { display }), Some(OutputConfig { effort }))
        }
    };
    Ok(config)
}

pub(in crate::anthropic) fn system_blocks(request: &ChatRequest) -> Option<Vec<SystemBlock>> {
    // Preserve separate sections, including the leading identity required by OAuth.
    let blocks: Vec<SystemBlock> = request
        .system_prompts()
        .map(|s| SystemBlock {
            block_type: "text".to_string(),
            text: s.to_string(),
            cache_control: None,
        })
        .collect();
    (!blocks.is_empty()).then_some(blocks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::anthropic::types::{AnthropicContent, ContentBlock};
    use crate::test_support::{chat_request, prompted, tool_results};
    use crate::types::{Content, ContentPart, ModelSpec};

    fn thinking(signature: Option<&str>) -> ContentPart {
        ContentPart::Thinking { text: "reasoning".into(), signature: signature.map(Into::into) }
    }

    #[test]
    fn native_system_messages_serialize_separately_and_keep_the_prefix() {
        let with_prompt = |messages| prompted("claude-opus-5", &["fixed prompt"], messages);
        let question = Message::user_text("question".into());
        let before = serde_json::to_value(
            to_message_request(&with_prompt(vec![question.clone()]), None, None).unwrap(),
        )
        .unwrap();
        let request = crate::system_messages::prepare(
            &with_prompt(vec![
                question,
                Message::system("runtime rule".into()),
                Message::system("newer rule".into()),
            ]),
            &crate::WireStyle::AnthropicMessage,
            "https://api.anthropic.com/v1",
        )
        .unwrap();
        let after =
            serde_json::to_value(to_message_request(&request, None, None).unwrap()).unwrap();
        assert_eq!(before["system"], after["system"]);
        assert_eq!(before["messages"][0], after["messages"][0]);
        assert_eq!(
            after["messages"][1],
            serde_json::json!({"role": "system", "content": "runtime rule"})
        );
        assert_eq!(after["messages"][2]["role"], "system");
    }

    #[test]
    fn system_messages_use_reminders_at_invalid_anthropic_positions() {
        for messages in [
            vec![Message::system("rule".into())],
            vec![
                Message::user_text("question".into()),
                Message::model("answer".into()),
                Message::system("rule".into()),
            ],
            vec![
                Message::user_text("question".into()),
                Message::system("rule".into()),
                Message::user_text("more".into()),
            ],
            vec![
                Message::user_text("question".into()),
                Message::system("rule".into()),
                Message::model_content(Content::Parts(vec![thinking(None)])),
                Message::user_text("more".into()),
            ],
        ] {
            let request = to_message_request(&chat_request("", messages), None, None).unwrap();
            assert!(request.messages.iter().all(|m| m.role != "system"));
            assert!(serde_json::to_string(&request).unwrap().contains("<system-reminder>"));
        }
    }

    #[test]
    fn system_messages_follow_the_complete_tool_batch_even_on_fallback() {
        use crate::types::{ToolResult, ToolUse};
        let messages = vec![
            Message::user_text("read".into()),
            Message::model_content(Content::Parts(vec![ContentPart::ToolUse(ToolUse::new(
                "a",
                "read",
                serde_json::json!({}),
            ))])),
            Message::system("runtime rule".into()),
            tool_results(vec![ToolResult::ok(
                "a".into(),
                Content::reminder("untrusted tool text".into()),
            )]),
        ];
        for (model, role) in [("claude-opus-5", "system"), ("claude-sonnet-5", "user")] {
            let request = crate::system_messages::prepare(
                &chat_request(model, messages.clone()),
                &crate::WireStyle::AnthropicMessage,
                "https://api.anthropic.com/v1",
            )
            .unwrap();
            let json =
                serde_json::to_value(to_message_request(&request, None, None).unwrap()).unwrap();
            assert_eq!(json["messages"][1]["content"][0]["type"], "tool_use");
            assert_eq!(json["messages"][2]["role"], "user");
            assert_eq!(json["messages"][2]["content"][0]["type"], "tool_result");
            assert_eq!(json["messages"][3]["role"], role);
            if role == "user" {
                assert_eq!(
                    json["messages"][3]["content"],
                    Content::reminder("runtime rule".into()).as_text()
                );
            }
        }
    }

    #[test]
    fn unsigned_thinking_block_is_dropped() {
        let content = Content::Parts(vec![thinking(None), ContentPart::Text("answer".into())]);
        let AnthropicContent::Blocks(blocks) = AnthropicContent::try_from(&content).unwrap() else {
            panic!("expected blocks");
        };
        assert_eq!(blocks.len(), 1);
        assert!(matches!(blocks[0], ContentBlock::Text { .. }));
    }

    #[test]
    fn signed_thinking_block_is_kept() {
        let content =
            Content::Parts(vec![thinking(Some("sig")), ContentPart::Text("answer".into())]);
        let AnthropicContent::Blocks(blocks) = AnthropicContent::try_from(&content).unwrap() else {
            panic!("expected blocks");
        };
        assert_eq!(blocks.len(), 2);
        assert!(matches!(blocks[0], ContentBlock::Thinking { signature: Some(_), .. }));
    }

    #[test]
    fn thinking_only_unsigned_message_is_dropped_from_request() {
        // Unsigned-thinking-only turn strips to empty content → dropped entirely.
        let request = chat_request(
            "claude-haiku-4-5",
            vec![
                Message::user_text("q1".into()),
                Message::model_content(Content::Parts(vec![thinking(None)])),
                Message::user_text("q2".into()),
            ],
        );
        let request = to_message_request(&request, None, None).unwrap();
        assert_eq!(request.messages.len(), 2);
        assert!(request.messages.iter().all(|m| m.role == "user"));
    }

    #[test]
    fn claude_uses_supported_thinking_settings() {
        for model_id in [
            "claude-sonnet-5-5",
            "anthropic/claude-sonnet-5.5",
            "claude-opus-5-5",
            "anthropic/claude-opus-5.5",
            "claude-sonnet-5-6",
            "anthropic/claude-sonnet-5.6",
            "claude-opus-5-6",
            "anthropic/claude-opus-5.6",
        ] {
            for effort in
                [Effort::Min, Effort::Low, Effort::Medium, Effort::High, Effort::XHigh, Effort::Max]
            {
                let request = ChatRequest {
                    model: model_id.into(),
                    effort: Some(effort),
                    ..Default::default()
                };
                let wire = serde_json::to_value(
                    to_message_request(&request, Some(ThinkingDisplay::Detailed), None).unwrap(),
                )
                .unwrap();
                if model_id.replace('.', "-").contains("sonnet-5-5") && effort == Effort::Min {
                    // between_tools rejects display and budget_tokens.
                    assert_eq!(wire["thinking"], serde_json::json!({"type": "between_tools"}));
                    assert!(wire.get("output_config").is_none());
                } else {
                    assert_eq!(wire["thinking"]["type"], "adaptive", "{model_id} {effort}");
                    assert_eq!(wire["thinking"]["display"], "summarized");
                    let expected = if effort == Effort::Min { Effort::Low } else { effort };
                    assert_eq!(wire["output_config"]["effort"], expected.to_string());
                }
            }
        }
        let request = ChatRequest {
            model: "claude-sonnet-5".into(),
            effort: Some(Effort::Min),
            ..Default::default()
        };
        assert!(matches!(
            to_message_request(&request, None, None).unwrap().thinking,
            Some(ThinkingConfig::Disabled)
        ));
    }

    #[test]
    fn haiku_55_uses_adaptive_thinking_without_a_token_budget() {
        for model_id in ["claude-haiku-5-5", "anthropic/claude-haiku-5.5"] {
            for effort in
                [Effort::Min, Effort::Low, Effort::Medium, Effort::High, Effort::XHigh, Effort::Max]
            {
                let request = ChatRequest {
                    model: model_id.into(),
                    effort: Some(effort),
                    ..Default::default()
                };
                let wire = serde_json::to_value(
                    to_message_request(&request, Some(ThinkingDisplay::Detailed), None).unwrap(),
                )
                .unwrap();
                assert!(wire["thinking"].get("budget_tokens").is_none());
                if effort == Effort::Min {
                    assert_eq!(wire["thinking"], serde_json::json!({"type": "disabled"}));
                    assert!(wire.get("output_config").is_none());
                } else {
                    assert_eq!(wire["thinking"]["type"], "adaptive");
                    assert_eq!(wire["thinking"]["display"], "summarized");
                    assert_eq!(wire["output_config"]["effort"], effort.to_string());
                }
            }
        }
    }

    #[test]
    fn glm_budget_rounds_onto_the_declared_levels() {
        // A model that declares no `min` keeps thinking on: a request below
        // the declared floor takes the floor.
        let model = ModelSpec {
            id: "glm-5.3-flashx-legal".to_string(),
            effort: Some(Effort::Min),
            max_tokens: Some(16_384),
            ..Default::default()
        };
        let declared = [Effort::Low, Effort::High, Effort::Max];
        let request =
            to_message_request(&ChatRequest::for_model(&model), None, Some(&declared)).unwrap();
        assert!(matches!(
            request.thinking,
            Some(ThinkingConfig::Enabled { budget_tokens: 2048, .. })
        ));

        // A declaration that offers no level sends no thinking config.
        let request = to_message_request(&ChatRequest::for_model(&model), None, Some(&[])).unwrap();
        assert!(request.thinking.is_none());
    }
}
