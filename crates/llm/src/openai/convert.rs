// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::PHASE;
use super::types::{
    FunctionOutput, InputItem, MessageContentPart, OpenAiRequest, OpenAiTool, OpenAiToolChoice,
    ReasoningConfig, ReasoningEffort,
};
use crate::effort;
use crate::types::{
    Attachment, ChatRequest, Content, ContentPart, Effort, Message, Role, ThinkingDisplay,
    ToolChoice, replay_safe_tool_args,
};
use anyhow::Result;
use tracing::debug;

/// What the Responses API sends for each level.
const SPELLING: &[(Effort, ReasoningEffort)] = &[
    (Effort::Min, ReasoningEffort::None),
    (Effort::Low, ReasoningEffort::Low),
    (Effort::Medium, ReasoningEffort::Medium),
    (Effort::High, ReasoningEffort::High),
    (Effort::XHigh, ReasoningEffort::XHigh),
    (Effort::Max, ReasoningEffort::Max),
];

/// The levels a model takes when it declares none: GPT-6.1 reasons at `low`
/// through `max`. A model that can turn reasoning off (`none`) declares
/// `min`.
const DEFAULT_LEVELS: &[Effort] =
    &[Effort::Low, Effort::Medium, Effort::High, Effort::XHigh, Effort::Max];

/// The distinct effort levels a Responses API model exposes.
pub(crate) fn effort_levels(declared: Option<&[Effort]>) -> Vec<Effort> {
    effort::offered_levels(SPELLING, declared.unwrap_or(DEFAULT_LEVELS))
}

/// Convert a chat request to the Response API request format. `declared` is
/// the effort levels the model declares, if any.
pub(in crate::openai) fn to_openai_request(
    request: &ChatRequest,
    thinking_display: Option<ThinkingDisplay>,
    declared: Option<&[Effort]>,
) -> Result<OpenAiRequest> {
    // Map the effort level to reasoning parameters. The caller leaves effort
    // unset on models that don't reason.
    let levels = declared.unwrap_or(DEFAULT_LEVELS);
    let reasoning = request
        .effort
        .and_then(|requested| effort::resolve_among(SPELLING, levels, requested))
        .map(|effort| ReasoningConfig {
            effort,
            summary: match thinking_display {
                None | Some(ThinkingDisplay::Off) => None,
                Some(ThinkingDisplay::Concise) => Some("concise"),
                Some(ThinkingDisplay::Detailed) => Some("detailed"),
            },
        });

    tracing::debug!(
        model = %request.model,
        effort = ?request.effort,
        reasoning_effort = ?reasoning.as_ref().map(|r| &r.effort),
        "OpenAI effort config"
    );

    // The system prompt leads `input` as a developer message, where it is
    // part of the cached prefix. Top-level `instructions` is not: models from
    // GPT-6.2 on append it after `input` and bill it uncached on every request.
    let mut input = Vec::new();
    let system = request.system_text();
    if !system.is_empty() {
        input.push(text_message(system, false, role_to_str(&Role::System)));
    }
    input.extend(convert_messages_to_input(&request.messages)?);

    let tools = request
        .tools
        .iter()
        .map(|tool| OpenAiTool::Function {
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters: tool.input_schema.clone(),
        })
        .collect();
    let tool_choice = match request.resolved_tool_choice()? {
        None => OpenAiToolChoice::Auto,
        Some(ToolChoice::Required) => OpenAiToolChoice::Required,
        Some(ToolChoice::Tool(name)) => OpenAiToolChoice::Function { name: name.clone() },
        Some(ToolChoice::Forbid) => OpenAiToolChoice::None,
    };
    // The model reasons unless effort is unset or resolves to `none`.
    let reasons = reasoning.as_ref().is_some_and(|config| config.effort != ReasoningEffort::None);
    let include =
        if reasons { vec!["reasoning.encrypted_content".to_string()] } else { Vec::new() };

    // A reasoning model rejects sampling parameters with a 400 unless its
    // effort is `none`, so temperature is only forwarded when it does not reason.
    let temperature = if reasons { None } else { request.temperature };

    Ok(OpenAiRequest {
        model: request.model.clone(),
        input,
        tools,
        tool_choice,
        parallel_tool_calls: !request.tools.is_empty(),
        max_output_tokens: request.max_tokens,
        temperature,
        reasoning,
        include,
        stream: true,
        ..Default::default()
    })
}

/// Convert internal messages to Response API input format.
pub(in crate::openai) fn convert_messages_to_input(
    messages: &[std::sync::Arc<Message>],
) -> Result<Vec<InputItem>> {
    let mut input_items = Vec::new();

    for message in messages {
        let message = message.as_ref();
        let role = role_to_str(&message.role);
        let first = input_items.len();

        let is_model = message.is_model();
        match &message.content {
            Content::Text(text) => {
                input_items.push(text_message(text.clone(), is_model, role));
            }
            Content::Parts(parts) => {
                let mut content_buf = Vec::new();

                for part in parts {
                    match part {
                        ContentPart::Text(text) => {
                            push_text_part(&mut content_buf, text, is_model);
                        }
                        attachment @ (ContentPart::Image(_) | ContentPart::Document(_))
                            if message.is_user() =>
                        {
                            if let Some(attachment) = attachment_to_message_part(attachment) {
                                content_buf.push(attachment);
                            }
                        }
                        ContentPart::ToolUse(tool_use) => {
                            // Flush accumulated content as a message before the function call
                            flush_content_buf(&mut input_items, &mut content_buf, role);
                            input_items.push(InputItem::FunctionCall {
                                call_id: tool_use.id.clone(),
                                name: tool_use.name.clone(),
                                arguments: serde_json::to_string(
                                    replay_safe_tool_args(tool_use).as_ref(),
                                )?,
                            });
                        }
                        ContentPart::ToolResult(tool_result) => {
                            // Flush accumulated content as a message before function output
                            flush_content_buf(&mut input_items, &mut content_buf, role);

                            // Keep attachments bound to their originating call_id.
                            input_items.push(InputItem::FunctionCallOutput {
                                call_id: tool_result.tool_use_id.clone(),
                                output: tool_result_output(&tool_result.content),
                            });
                        }
                        ContentPart::Thinking { signature: Some(encrypted_content), .. } => {
                            // `store: false` keeps no reasoning on the server,
                            // so hand it back for the model to continue from.
                            flush_content_buf(&mut input_items, &mut content_buf, role);
                            input_items.push(InputItem::Reasoning {
                                summary: Vec::new(),
                                encrypted_content: encrypted_content.clone(),
                            });
                        }
                        ContentPart::Thinking { signature: None, .. } => {
                            debug!("Skipping thinking block without encrypted content");
                        }
                        ContentPart::Image(_) => {
                            debug!(role, "Skipping image in non-user message");
                        }
                        ContentPart::Document(_) => {
                            debug!(role, "Skipping document in non-user message");
                        }
                        other => {
                            debug!("Skipping unsupported top-level content part: {other:?}");
                        }
                    }
                }

                // Flush any remaining content
                flush_content_buf(&mut input_items, &mut content_buf, role);
            }
        }

        // The model's label goes back on the message it came with. Without
        // it the API drops the reasoning that followed that message.
        if let Some(label) = message.tags.get(PHASE) {
            for item in &mut input_items[first..] {
                if let InputItem::Message { phase, .. } = item {
                    *phase = Some(label.clone());
                }
            }
        }
    }

    Ok(input_items)
}

fn tool_result_output(content: &Content) -> FunctionOutput {
    match content {
        Content::Text(text) => FunctionOutput::Text(text.clone()),
        Content::Parts(parts)
            if parts
                .iter()
                .any(|part| matches!(part, ContentPart::Image(_) | ContentPart::Document(_))) =>
        {
            let mut output = Vec::new();
            for part in parts {
                if let ContentPart::Text(text) = part {
                    push_text_part(&mut output, text, false);
                } else if let Some(attachment) = attachment_to_message_part(part) {
                    output.push(attachment);
                }
            }
            FunctionOutput::Parts(output)
        }
        Content::Parts(parts) => {
            let mut text = String::new();
            for part in parts {
                if let ContentPart::Text(part) = part {
                    append_text(&mut text, part);
                }
            }
            FunctionOutput::Text(text)
        }
    }
}

fn attachment_to_message_part(part: &ContentPart) -> Option<MessageContentPart> {
    match part {
        ContentPart::Image(attachment) => {
            Some(MessageContentPart::Image { image_url: attachment.to_uri() })
        }
        ContentPart::Document(attachment) => Some(match attachment {
            Attachment::Base64 { media_type, .. } => {
                let ext = media_type.rsplit('/').next().unwrap_or("bin");
                MessageContentPart::File {
                    filename: Some(format!("document.{ext}")),
                    file_data: Some(attachment.to_uri()),
                    file_url: None,
                }
            }
            Attachment::Url { url } => MessageContentPart::File {
                filename: None,
                file_data: None,
                file_url: Some(url.clone()),
            },
        }),
        _ => None,
    }
}

fn text_content_part(text: String, is_model: bool) -> MessageContentPart {
    if is_model {
        MessageContentPart::OutputText { text }
    } else {
        MessageContentPart::Text { text }
    }
}

fn push_text_part(content: &mut Vec<MessageContentPart>, text: &str, is_model: bool) {
    let previous = match content.last_mut() {
        Some(MessageContentPart::OutputText { text }) if is_model => Some(text),
        Some(MessageContentPart::Text { text }) if !is_model => Some(text),
        _ => None,
    };

    if let Some(previous) = previous {
        append_text(previous, text);
    } else if !text.is_empty() {
        content.push(text_content_part(text.to_string(), is_model));
    }
}

fn append_text(content: &mut String, text: &str) {
    if !content.is_empty() {
        content.push('\n');
    }
    content.push_str(text);
}

fn flush_content_buf(
    input_items: &mut Vec<InputItem>,
    content: &mut Vec<MessageContentPart>,
    role: &str,
) {
    if !content.is_empty() {
        input_items.push(InputItem::message(role, std::mem::take(content)));
    }
}

fn text_message(text: String, is_model: bool, role: &str) -> InputItem {
    InputItem::message(role, vec![text_content_part(text, is_model)])
}

fn role_to_str(role: &Role) -> &str {
    match role {
        Role::User => "user",
        Role::Model => "assistant",
        Role::System => "developer",
        Role::Custom(role) => role,
    }
}
