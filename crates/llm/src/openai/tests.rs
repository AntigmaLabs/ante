// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::convert::convert_messages_to_input;

use super::types::{OpenAiToolChoice, ReasoningEffort};
use super::*;
use crate::streaming::collect;
use crate::test_support::{image_request, prompted, tool_request, tool_results};
use crate::types::{
    Attachment, Content, ContentPart, Effort, MalformedToolArgs, Message, ToolChoice,
    ToolDefinition, ToolUse, WebSearchResult,
};

#[test]
fn system_prompt_leads_input_and_system_messages_are_separate_developer_items() {
    let question = Message::user_text("<system-reminder>user text</system-reminder>".into());
    let with_prompt = |messages| prompted("gpt-5.6-sol", &["fixed prompt"], messages);
    let before = serde_json::to_value(
        to_openai_request(&with_prompt(vec![question.clone()]), None, None).unwrap(),
    )
    .unwrap();
    assert!(before.get("instructions").is_none());
    assert_eq!(before["input"][0]["role"], "developer");
    assert_eq!(before["input"][0]["content"][0]["text"], "fixed prompt");
    let ruled = with_prompt(vec![question, Message::system("runtime rule".into())]);
    for (endpoint, role) in [
        ("https://api.openai.com/v1", "developer"),
        ("https://chatgpt.com/backend-api/codex", "developer"),
        ("https://proxy.example/v1", "user"),
    ] {
        let request =
            crate::system_messages::prepare(&ruled, &crate::WireStyle::OpenAiResponse, endpoint)
                .unwrap();
        let after = serde_json::to_value(to_openai_request(&request, None, None).unwrap()).unwrap();
        assert_eq!(before["input"][0], after["input"][0]);
        assert_eq!(before["input"][1], after["input"][1]);
        assert_eq!(after["input"][1]["role"], "user");
        assert_eq!(after["input"][2]["role"], role);
        assert_eq!(after["input"][2]["content"][0]["type"], "input_text");
        let expected = if role == "developer" {
            "runtime rule".into()
        } else {
            Content::reminder("runtime rule".into()).as_text()
        };
        assert_eq!(after["input"][2]["content"][0]["text"], expected);
    }
}

#[test]
fn images_reach_user_content_and_function_call_outputs() {
    let wire = to_openai_request(&image_request(), None, None).unwrap();
    let json = serde_json::to_string(&wire.input).unwrap();
    assert!(json.contains("\"type\":\"input_image\""));
    assert!(json.contains("data:image/png;base64,aW1hZ2U="));
    assert!(json.contains("https://example.com/image.png"));
}

#[test]
fn test_reasoning_config_mapping() {
    let base = ModelSpec { id: "gpt-6.1-terra".to_string(), ..Default::default() };
    let ask = |model: &ModelSpec| ChatRequest::for_model(model).with_user_text("test");

    // Unset => no reasoning
    let req = to_openai_request(&ask(&base), None, None).unwrap();
    assert!(req.reasoning.is_none());

    // Undeclared models take `low` through `max`, so `min` floors to `low`.
    let cases = [
        (Effort::Min, ReasoningEffort::Low),
        (Effort::Low, ReasoningEffort::Low),
        (Effort::Medium, ReasoningEffort::Medium),
        (Effort::High, ReasoningEffort::High),
        (Effort::XHigh, ReasoningEffort::XHigh),
        (Effort::Max, ReasoningEffort::Max),
    ];
    for (requested, expected) in cases {
        let model = ModelSpec { effort: Some(requested), ..base.clone() };
        let req = to_openai_request(&ask(&model), None, None).unwrap();
        assert_eq!(req.reasoning.map(|r| r.effort), Some(expected), "reasoning for {requested}");
    }

    // A model that declares `min` turns reasoning off with `none`.
    let model = ModelSpec { effort: Some(Effort::Min), ..base };
    let req = to_openai_request(&ask(&model), None, Some(&Effort::ALL)).unwrap();
    assert_eq!(req.reasoning.map(|r| r.effort), Some(ReasoningEffort::None));
}

#[test]
fn thinking_display_sets_summary_without_changing_effort_or_continuation() {
    let request = ChatRequest {
        model: "gpt-6-astra".into(),
        effort: Some(Effort::High),
        ..Default::default()
    };
    for (display, expected) in [
        (None, None),
        (Some(ThinkingDisplay::Off), None),
        (Some(ThinkingDisplay::Concise), Some("concise")),
        (Some(ThinkingDisplay::Detailed), Some("detailed")),
    ] {
        let wire =
            serde_json::to_value(to_openai_request(&request, display, None).unwrap()).unwrap();
        assert_eq!(wire["reasoning"]["effort"], "high");
        assert_eq!(wire["reasoning"].get("summary"), expected.map(Value::from).as_ref());
        assert_eq!(wire["include"], serde_json::json!(["reasoning.encrypted_content"]));
    }
}

#[test]
fn reasoning_off_keeps_the_sampling_parameters() {
    let request = ChatRequest {
        model: "gpt-6-luna".into(),
        effort: Some(Effort::Min),
        temperature: Some(0.2),
        ..Default::default()
    };

    // A declared `min` turns reasoning off, which allows sampling parameters.
    let wire = to_openai_request(&request, None, Some(&Effort::ALL)).unwrap();
    assert_eq!(wire.reasoning.map(|r| r.effort), Some(ReasoningEffort::None));
    assert_eq!(wire.temperature, Some(0.2));
    assert!(wire.include.is_empty());

    // Undeclared, `min` floors to `low`, and the model reasons.
    let wire = to_openai_request(&request, None, None).unwrap();
    assert_eq!(wire.reasoning.map(|r| r.effort), Some(ReasoningEffort::Low));
    assert_eq!(wire.temperature, None);
    assert_eq!(wire.include, vec!["reasoning.encrypted_content".to_string()]);
}

#[test]
fn thinking_display_does_not_enable_reasoning() {
    let request = ChatRequest::new("gpt-6.1-terra");
    for display in [None, Some(ThinkingDisplay::Off), Some(ThinkingDisplay::Detailed)] {
        let wire = to_openai_request(&request, display, None).unwrap();
        assert!(wire.reasoning.is_none());
    }
}

#[test]
fn reasoning_summary_deltas_finalize_as_thinking() {
    let mut mapper = ResponseMapper::default();
    let mut builder = crate::streaming::ChatResponseBuilder::default();
    for delta in ["First ", "point"] {
        let event = serde_json::from_value(serde_json::json!({
            "type": "response.reasoning_summary_text.delta", "delta": delta,
        }))
        .unwrap();
        for event in mapper.map(event).unwrap() {
            assert!(
                matches!(&event, StreamEvent::ThinkingDelta { thinking, .. } if thinking == delta)
            );
            builder.apply_stream_event(event);
        }
    }
    let response = builder.build();
    assert!(matches!(&response.message.content, Content::Parts(parts)
        if matches!(&parts[..], [ContentPart::Thinking { text, signature: None }] if text == "First point")));
}

// A completed reasoning item signs its thinking part with the encrypted
// content, with or without a summary; one that carries none adds nothing.
#[test]
fn a_completed_reasoning_item_signs_its_thinking_part() {
    let mut mapper = ResponseMapper::default();
    let mut builder = crate::streaming::ChatResponseBuilder::default();
    let done = |item: serde_json::Value| serde_json::json!({"type": "response.output_item.done", "item": item});
    for event in [
        serde_json::json!({"type": "response.reasoning_summary_text.delta", "delta": "First point"}),
        done(serde_json::json!({"type": "reasoning", "id": "rs_1", "encrypted_content": "enc-1"})),
        done(serde_json::json!({"type": "reasoning", "id": "rs_2", "encrypted_content": "enc-2"})),
        done(serde_json::json!({"type": "reasoning", "id": "rs_3"})),
    ] {
        for event in mapper.map(serde_json::from_value(event).unwrap()).unwrap() {
            builder.apply_stream_event(event);
        }
    }
    assert_eq!(
        builder.build().message.content,
        Content::Parts(vec![
            ContentPart::Thinking { text: "First point".into(), signature: Some("enc-1".into()) },
            ContentPart::Thinking { text: String::new(), signature: Some("enc-2".into()) },
        ])
    );
}

// Signed thinking goes back as a reasoning item where the model produced it;
// thinking without encrypted content has nothing to hand back.
#[test]
fn signed_thinking_comes_back_as_a_reasoning_item_in_model_order() {
    let messages = vec![std::sync::Arc::new(Message::model_content(Content::Parts(vec![
        ContentPart::Thinking { text: "summary".into(), signature: Some("enc-1".into()) },
        ContentPart::Text("reading".into()),
        ContentPart::Thinking { text: "unsigned".into(), signature: None },
        ContentPart::ToolUse(ToolUse::new("call_1", "read", serde_json::json!({}))),
    ])))];
    let items = serde_json::to_value(convert_messages_to_input(&messages).unwrap()).unwrap();
    assert_eq!(
        items[0],
        serde_json::json!({"type": "reasoning", "summary": [], "encrypted_content": "enc-1"})
    );
    assert_eq!(items[1]["type"], "message");
    assert_eq!(items[2]["type"], "function_call");
    assert_eq!(items.as_array().unwrap().len(), 3);
}

// A model message keeps the phase the model labeled it with, and the label
// goes back on that message alone. A message that came without one sends none.
#[test]
fn a_message_phase_is_kept_and_sent_back() {
    let mut mapper = ResponseMapper::default();
    let mut builder = crate::streaming::ChatResponseBuilder::default();
    for event in [
        serde_json::json!({"type": "response.output_text.delta", "delta": "Reading the file."}),
        serde_json::json!({"type": "response.output_item.done", "item": {
            "type": "message", "role": "assistant", "phase": "commentary",
            "content": [{"type": "output_text", "text": "Reading the file."}],
        }}),
        serde_json::json!({"type": "response.output_item.done", "item": {
            "type": "function_call", "call_id": "call_1", "name": "read", "arguments": "{}",
        }}),
    ] {
        for event in mapper.map(serde_json::from_value(event).unwrap()).unwrap() {
            builder.apply_stream_event(event);
        }
    }
    let labeled = builder.build().message;
    assert_eq!(labeled.tags.get("phase").map(String::as_str), Some("commentary"));

    let messages = vec![
        std::sync::Arc::new(Message::user_text("read it".into())),
        std::sync::Arc::new(labeled),
        std::sync::Arc::new(Message::model("unlabeled".into())),
    ];
    let items = serde_json::to_value(convert_messages_to_input(&messages).unwrap()).unwrap();
    assert_eq!(
        items[1],
        serde_json::json!({
            "type": "message", "role": "assistant", "phase": "commentary",
            "content": [{"type": "output_text", "text": "Reading the file."}],
        })
    );
    assert_eq!(items[2]["type"], "function_call");
    for index in [0, 2, 3] {
        assert!(items[index].get("phase").is_none(), "item {index} carries no phase");
    }
}

#[test]
fn test_list_models_response_conversion() {
    let raw_response = r#"{
            "object": "list",
            "data": [
                {
                    "id": "gpt-5.2",
                    "object": "model",
                    "created": 1686935002,
                    "owned_by": "openai"
                }
            ]
        }"#;

    let response: ListModelsResponse = serde_json::from_str(raw_response).unwrap();
    let models: Vec<ModelSpec> = response.data.into_iter().map(ModelSpec::from).collect();

    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "gpt-5.2");
    assert_eq!(models[0].description.as_deref(), Some("Owned by openai, created 2023-06-16"));
}

#[test]
fn test_stream_completion_event_parses_completed_response() {
    let event = ResponseStreamEvent {
        kind: "response.completed".to_string(),
        response: Some(serde_json::json!({
            "status": "completed",
            "output": [
                {
                    "type": "message",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "streamed answer",
                            "annotations": []
                        }
                    ]
                }
            ],
            "usage": {
                "input_tokens": 3,
                "output_tokens": 2
            }
        })),
        ..Default::default()
    };

    let completion = response_completion_from_stream_event(event).unwrap().unwrap();

    assert_eq!(completion.status, "completed");
    let result = WebSearchResult::try_from(completion).unwrap();
    assert_eq!(result.content.as_text(), "streamed answer");
}

#[test]
fn test_stream_completion_event_reports_failed_response() {
    let event = ResponseStreamEvent {
        kind: "response.failed".to_string(),
        response: Some(serde_json::json!({
            "error": {
                "code": "invalid_request_error",
                "message": "Stream must be set to true"
            }
        })),
        ..Default::default()
    };

    let err = response_completion_from_stream_event(event).unwrap_err();

    assert_eq!(err.kind, crate::error::LlmErrorKind::InvalidRequest);
    assert_eq!(err.detail.provider_code.as_deref(), Some("invalid_request_error"));
    assert!(err.detail.message.contains("Stream must be set to true"));
}

/// The hosted search tool must go out bare: xAI rejects unknown arguments on
/// `web_search` with a 400.
#[test]
fn web_search_tool_serializes_without_tuning_fields() {
    assert_eq!(
        serde_json::to_value([OpenAiTool::WebSearch]).unwrap(),
        serde_json::json!([{"type": "web_search"}])
    );
}

#[test]
fn tools_and_the_output_limit_reach_the_request() {
    let tools = vec![ToolDefinition {
        name: "get_weather".to_string(),
        description: Some("Get current weather".to_string()),
        input_schema: serde_json::json!({
            "type": "object",
            "properties": {
                "location": {"type": "string"}
            }
        }),
    }];

    let model = ModelSpec {
        id: "gpt-4o".to_string(),
        max_tokens: Some(1000),
        effort: Some(Effort::Min),
        ..Default::default()
    };

    let request = ChatRequest::for_model(&model)
        .with_system("You are a helpful assistant")
        .with_tools(tools)
        .with_user_text("What's the weather in Tokyo?");
    let request = to_openai_request(&request, None, None).unwrap();

    assert_eq!(request.model, "gpt-4o");
    assert_eq!(request.tools.len(), 1);
    assert_eq!(request.tool_choice, OpenAiToolChoice::Auto);
    assert!(request.parallel_tool_calls);
    match &request.tools[0] {
        OpenAiTool::Function { name, .. } => assert_eq!(name, "get_weather"),
        other => panic!("Expected OpenAiTool::Function, got: {other:?}"),
    }

    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json.get("max_output_tokens"), Some(&serde_json::json!(1000)));
    assert!(json.get("temperature").is_none());
    assert!(json.get("previous_response_id").is_none());
    assert_eq!(json.get("stream"), Some(&serde_json::Value::Bool(true)));
}

#[test]
fn test_sampling_params_forwarded_without_reasoning() {
    let model = ModelSpec {
        id: "gpt-4o".to_string(),
        max_tokens: Some(4096),
        temperature: Some(0.5),
        effort: None,
        ..Default::default()
    };

    let request = ChatRequest::for_model(&model).with_user_text("hi");
    let request = to_openai_request(&request, None, None).unwrap();
    let json = serde_json::to_value(&request).unwrap();
    assert_eq!(json.get("max_output_tokens"), Some(&serde_json::json!(4096)));
    assert_eq!(json.get("temperature"), Some(&serde_json::json!(0.5)));
}

#[test]
fn test_assistant_text_messages_are_serialized_as_output_text_parts() {
    let messages = vec![std::sync::Arc::new(Message::model("hi there".to_string()))];
    let items = convert_messages_to_input(&messages).unwrap();

    assert_eq!(items.len(), 1);
    match &items[0] {
        InputItem::Message { content: parts, role, .. } => {
            assert_eq!(role, "assistant");
            assert_eq!(parts.len(), 1);
            match &parts[0] {
                MessageContentPart::OutputText { text } => {
                    assert_eq!(text, "hi there")
                }
                other => panic!("Expected output_text part, got: {other:?}"),
            }
        }
        other => panic!("Expected message with output_text parts, got: {other:?}"),
    }
}

#[test]
fn test_user_attachments_preserve_content_part_order() {
    let message = Message::user(Content::Parts(vec![
        ContentPart::Text("Contents of `scan.pdf`:".to_string()),
        ContentPart::Text("[PDF page 1 of 1]".to_string()),
        ContentPart::Image(Attachment::Base64 {
            media_type: "image/png".to_string(),
            data: "page1".to_string(),
        }),
        ContentPart::Text("Attached source document:".to_string()),
        ContentPart::Document(Attachment::Url { url: "https://example.com/scan.pdf".to_string() }),
    ]));

    let result = convert_messages_to_input(&[std::sync::Arc::new(message)]).unwrap();
    let json = serde_json::to_value(result).unwrap();

    assert_eq!(
        json,
        serde_json::json!([{
            "type": "message",
            "role": "user",
            "content": [
                {
                    "type": "input_text",
                    "text": "Contents of `scan.pdf`:\n[PDF page 1 of 1]"
                },
                {
                    "type": "input_image",
                    "image_url": "data:image/png;base64,page1"
                },
                {
                    "type": "input_text",
                    "text": "Attached source document:"
                },
                {
                    "type": "input_file",
                    "file_url": "https://example.com/scan.pdf"
                }
            ]
        }])
    );
}

#[test]
fn text_only_parts_preserve_wire_bytes() {
    for (parts, expected) in [
        (vec![], "[]"),
        (vec!["", ""], "[]"),
        (
            vec!["", "hello", "", "world", ""],
            r#"[{"type":"message","content":[{"type":"input_text","text":"hello\n\nworld\n"}],"role":"user"}]"#,
        ),
    ] {
        let message = Message::user(Content::Parts(
            parts.into_iter().map(|text| ContentPart::Text(text.to_string())).collect(),
        ));
        let input = convert_messages_to_input(&[std::sync::Arc::new(message)]).unwrap();
        assert_eq!(serde_json::to_string(&input).unwrap(), expected);
    }

    // An explicit plain-text empty message is kept, unlike empty Parts.
    let input =
        convert_messages_to_input(&[std::sync::Arc::new(Message::user_text(String::new()))])
            .unwrap();
    assert_eq!(
        serde_json::to_string(&input).unwrap(),
        r#"[{"type":"message","content":[{"type":"input_text","text":""}],"role":"user"}]"#
    );
}

#[test]
fn test_model_attachments_are_skipped() {
    let message = Message::model_content(Content::Parts(vec![
        ContentPart::Text("before".to_string()),
        ContentPart::Image(Attachment::Base64 {
            media_type: "image/png".to_string(),
            data: "image".to_string(),
        }),
        ContentPart::Document(Attachment::Url { url: "https://example.com/file.pdf".to_string() }),
        ContentPart::Text("after".to_string()),
    ]));

    let result = convert_messages_to_input(&[std::sync::Arc::new(message)]).unwrap();
    let json = serde_json::to_value(result).unwrap();

    assert_eq!(
        json,
        serde_json::json!([{
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "before\nafter"}]
        }])
    );
}

#[test]
fn test_malformed_tool_use_serializes_safe_arguments_placeholder() {
    let raw = "{\"content\":\"unterminated";
    let messages = vec![std::sync::Arc::new(Message::model_content(Content::Parts(vec![
        ContentPart::ToolUse(ToolUse {
            id: "call_bad".to_string(),
            name: "replace_file".to_string(),
            args: serde_json::json!({"stale": "must not be replayed"}),
            malformed_args: Some(MalformedToolArgs {
                raw: raw.to_string(),
                error: "EOF while parsing a string".to_string(),
            }),
            signature: None,
        }),
    ])))];

    let items = convert_messages_to_input(&messages).unwrap();
    let [InputItem::FunctionCall { call_id, name, arguments }] = items.as_slice() else {
        panic!("expected one function call input item");
    };
    assert_eq!(call_id, "call_bad");
    assert_eq!(name, "replace_file");
    assert_eq!(arguments, "{}");
    assert_ne!(arguments, raw);
}

/// Helper to create a streaming event with the flat struct
fn stream_event(kind: &str) -> ResponseStreamEvent {
    ResponseStreamEvent { kind: kind.to_string(), ..Default::default() }
}

fn text_delta_event(text: &str) -> ResponseStreamEvent {
    ResponseStreamEvent {
        kind: "response.output_text.delta".to_string(),
        delta: Some(text.to_string()),
        ..Default::default()
    }
}

fn text_done_event() -> ResponseStreamEvent {
    ResponseStreamEvent { kind: "response.output_text.done".to_string(), ..Default::default() }
}

fn completed_event(input_tokens: u32, output_tokens: u32) -> ResponseStreamEvent {
    ResponseStreamEvent {
        kind: "response.completed".to_string(),
        response: Some(serde_json::json!({
            "status": "completed",
            "output": [],
            "usage": {
                "input_tokens": input_tokens,
                "output_tokens": output_tokens,
                "total_tokens": input_tokens + output_tokens
            }
        })),
        ..Default::default()
    }
}

#[tokio::test]
async fn test_context_overflow_message_without_specific_code() {
    let message = "This endpoint's maximum context length is 1050000 tokens. However, you requested about 1060479 tokens (925915 of text input, 6564 of tool input, 128000 in the output). Please reduce the length of either one, or use the context-compression plugin to compress your prompt automatically.";
    for code in [None, Some("invalid_request_error"), Some("bad_request")] {
        let payload = serde_json::json!({ "error": { "code": code, "message": message } });
        let http_error = classify_http_response(ClientResponse {
            status: reqwest::StatusCode::BAD_REQUEST,
            headers: Default::default(),
            body: payload.to_string(),
        });
        assert_eq!(http_error.kind, LlmErrorKind::ContextOverflow, "{code:?}");
        assert_eq!(http_error.status(), Some(reqwest::StatusCode::BAD_REQUEST));
        assert_eq!(http_error.detail.provider_code.as_deref(), code);
        assert_eq!(http_error.detail.message, message);
        assert_eq!(http_error.retry_delay(1), None, "overflow needs compaction, not backoff");

        let event = ResponseStreamEvent {
            kind: "response.failed".to_string(),
            response: Some(payload),
            ..Default::default()
        };
        // Complete-response calls collect the same stream as turn calls;
        // the collector must preserve the classified error for recovery.
        let raw = futures_util::stream::iter([Ok(event)]);
        let stream_error = collect(drive_stream(raw, ResponseMapper::default()), |_| {})
            .await
            .into_result()
            .unwrap_err();
        assert_eq!(stream_error.kind, LlmErrorKind::ContextOverflow, "{code:?}");
        assert_eq!(stream_error.detail.message, message);
        assert_eq!(
            stream_error.detail.provider_code.as_deref(),
            Some(code.unwrap_or("unknown_error"))
        );
    }
}

#[tokio::test]
async fn test_input_exceeds_context_window_without_code() {
    let message = "Your input exceeds the context window of this model. Please adjust your input and try again.";
    let payload = serde_json::json!({ "error": { "message": message } });
    let event = ResponseStreamEvent {
        kind: "response.failed".to_string(),
        response: Some(payload.clone()),
        ..Default::default()
    };
    let raw = futures_util::stream::iter([Ok(event)]);
    let stream_error = collect(drive_stream(raw, ResponseMapper::default()), |_| {})
        .await
        .into_result()
        .unwrap_err();
    assert_eq!(stream_error.kind, LlmErrorKind::ContextOverflow);
    assert_eq!(stream_error.detail.message, message);
    assert_eq!(stream_error.detail.provider_code.as_deref(), Some("unknown_error"));

    let http_error = classify_http_response(ClientResponse {
        status: reqwest::StatusCode::BAD_REQUEST,
        headers: Default::default(),
        body: payload.to_string(),
    });
    assert_eq!(http_error.kind, LlmErrorKind::ContextOverflow);
    assert_eq!(http_error.detail.message, message);
    assert_eq!(http_error.detail.provider_code, None);
}

#[test]
fn test_context_overflow_message_classification() {
    for (code, message, expected) in [
        (None, "Your request exceeds the context window.", LlmErrorKind::ContextOverflow),
        (
            Some("invalid_request_error"),
            "Your request exceeds the context window.",
            LlmErrorKind::ContextOverflow,
        ),
        (None, "max_output_tokens exceeds the context window.", LlmErrorKind::InvalidRequest),
        (None, "Unsupported parameter: max_output_tokens", LlmErrorKind::InvalidRequest),
        (Some("invalid_request_error"), "Invalid tool schema", LlmErrorKind::InvalidRequest),
        (
            Some("insufficient_quota"),
            "Maximum context unavailable on this plan",
            LlmErrorKind::Quota,
        ),
        (
            Some("authentication_error"),
            "Maximum context requires authentication",
            LlmErrorKind::Auth,
        ),
        (
            Some("server_error"),
            "Failed to load maximum context settings",
            LlmErrorKind::ServerError,
        ),
    ] {
        let http_error = classify_http_response(ClientResponse {
            status: reqwest::StatusCode::BAD_REQUEST,
            headers: Default::default(),
            body: serde_json::json!({ "error": { "code": code, "message": message } }).to_string(),
        });
        let stream_error =
            stream_error(code.map(str::to_string), message, LlmErrorKind::InvalidRequest);
        for err in [http_error, stream_error] {
            assert_eq!(err.kind, expected, "{code:?}: {message}");
            assert_eq!(err.detail.provider_code.as_deref(), code);
            assert_eq!(err.detail.message, message);
        }
    }
}

#[test]
fn test_credit_balance_exhausted_is_terminal_quota() {
    let code = "credit_balance_exhausted";
    let message = "You have no credits remaining. Add credits to continue using the API.";
    let event = ResponseStreamEvent {
        kind: "response.failed".to_string(),
        response: Some(serde_json::json!({
            "status": "failed",
            "error": { "code": code, "message": message }
        })),
        ..Default::default()
    };

    let err = ResponseMapper::default().map(event).unwrap_err();

    assert_eq!(err.kind, LlmErrorKind::Quota);
    assert_eq!(err.detail.provider_code.as_deref(), Some(code));
    assert_eq!(err.detail.message, message);
    assert_eq!(err.retry_delay(1), None, "exhausted credits must not be retried");
}

#[test]
fn test_opencode_usage_limit_errors_are_terminal_quota() {
    // OpenCode zen serves its usage-window errors on the Responses endpoint
    // too, with the class name in `error.type` (no `code` field) — the full
    // `response.failed` shape, so the `type` fallback is exercised.
    for code in ["FreeUsageLimitError", "GoUsageLimitError"] {
        let mut mapper = ResponseMapper::default();
        let event = ResponseStreamEvent {
            kind: "response.failed".to_string(),
            response: Some(serde_json::json!({
                "error": { "type": code, "message": "Weekly usage limit reached. Resets in 1 day." }
            })),
            item: None,
            delta: None,
        };

        let err = mapper.map(event).unwrap_err();

        assert_eq!(err.kind, LlmErrorKind::Quota);
        assert_eq!(err.detail.provider_code.as_deref(), Some(code));
        assert_eq!(err.retry_delay(1), None, "{code} resets hours to days away");
    }
}

#[test]
fn test_stream_aggregator_response_completed() {
    let mut mapper = ResponseMapper::default();

    let evs = mapper.map(completed_event(10, 5)).unwrap();
    assert_eq!(evs.len(), 1);
    match &evs[0] {
        StreamEvent::MessageStop { usage, stop_reason } => {
            assert_eq!(usage.input_tokens, 10);
            assert_eq!(usage.output_tokens, 5);
            assert_eq!(*stop_reason, Some(crate::types::StopReason::EndTurn));
        }
        other => panic!("Expected MessageStop, got {other:?}"),
    }
    assert!(mapper.completed);
}

#[test]
fn test_usage_maps_cache_read_and_write() {
    let usage = usage_from_response(Some(&serde_json::json!({
        "usage": {
            "input_tokens": 12000,
            "input_tokens_details": { "cached_tokens": 4000, "cache_write_tokens": 7000 },
            "output_tokens": 5
        }
    })));
    assert_eq!(usage.input_tokens, 12000);
    assert_eq!(usage.cache_read_tokens, Some(4000));
    assert_eq!(usage.cache_write_tokens, Some(7000));

    // A provider that reports no write count leaves it absent, not zero.
    let usage = usage_from_response(Some(&serde_json::json!({
        "usage": { "input_tokens": 9, "input_tokens_details": { "cached_tokens": 7 } }
    })));
    assert_eq!(usage.cache_read_tokens, Some(7));
    assert_eq!(usage.cache_write_tokens, None);
}

#[test]
fn test_stream_aggregator_emits_malformed_function_call_in_model_order() {
    let mut mapper = ResponseMapper::default();
    let raw = "{\"content\":\"unterminated";

    let item_done = ResponseStreamEvent {
        kind: "response.output_item.done".to_string(),
        item: Some(serde_json::json!({
            "type": "function_call",
            "name": "replace_file",
            "call_id": "call_abc",
            "arguments": raw
        })),
        ..Default::default()
    };

    let mut events = mapper.map(item_done).unwrap();
    events.extend(mapper.map(text_delta_event("after call")).unwrap());
    events.extend(mapper.map(completed_event(10, 5)).unwrap());

    assert_eq!(events.len(), 3);
    let StreamEvent::ToolUse(tool_use) = &events[0] else {
        panic!("expected malformed ToolUse, got {:?}", events[0]);
    };
    assert_eq!(tool_use.id, "call_abc");
    assert_eq!(tool_use.name, "replace_file");
    assert_eq!(tool_use.args, serde_json::json!({}));
    let malformed = tool_use.malformed_args.as_ref().expect("malformed args metadata");
    assert_eq!(malformed.raw, raw);
    assert!(!malformed.error.is_empty());
    assert!(matches!(&events[1], StreamEvent::TextDelta(text) if text == "after call"));
    assert!(matches!(&events[2], StreamEvent::MessageStop { .. }));
}

#[test]
fn test_stream_aggregator_preserves_mixed_function_call_order() {
    let mut mapper = ResponseMapper::default();
    let calls = [
        ("call_1", "first", r#"{"n":1}"#),
        ("call_2", "broken", "{broken"),
        ("call_3", "third", r#"{"n":3}"#),
    ];
    let mut events = Vec::new();

    for (call_id, name, arguments) in calls {
        events.extend(
            mapper
                .map(ResponseStreamEvent {
                    kind: "response.output_item.done".to_string(),
                    item: Some(serde_json::json!({
                        "type": "function_call",
                        "name": name,
                        "call_id": call_id,
                        "arguments": arguments
                    })),
                    ..Default::default()
                })
                .unwrap(),
        );
    }
    events.extend(mapper.map(completed_event(10, 5)).unwrap());

    let tool_uses: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            StreamEvent::ToolUse(tool_use) => {
                Some((tool_use.name.as_str(), tool_use.malformed_args.is_some()))
            }
            _ => None,
        })
        .collect();
    assert_eq!(tool_uses, [("first", false), ("broken", true), ("third", false)]);
    assert!(matches!(events.last(), Some(StreamEvent::MessageStop { .. })));
}

#[test]
fn test_stream_aggregator_incomplete_max_tokens_stops_after_invalid_function_call() {
    let mut mapper = ResponseMapper::default();

    let item_done = ResponseStreamEvent {
        kind: "response.output_item.done".to_string(),
        item: Some(serde_json::json!({
            "type": "function_call",
            "name": "replace_file",
            "call_id": "call_abc",
            "arguments": "{\"content\":\"unterminated"
        })),
        ..Default::default()
    };
    let incomplete = ResponseStreamEvent {
        kind: "response.incomplete".to_string(),
        response: Some(serde_json::json!({
            "status": "incomplete",
            "incomplete_details": { "reason": "max_output_tokens" },
            "usage": { "input_tokens": 10, "output_tokens": 5 }
        })),
        ..Default::default()
    };

    let item_events = mapper.map(item_done).unwrap();
    assert!(
        matches!(item_events.as_slice(), [StreamEvent::ToolUse(tool_use)] if tool_use.malformed_args.is_some())
    );
    let evs = mapper.map(incomplete).unwrap();

    assert_eq!(evs.len(), 1);
    match &evs[0] {
        StreamEvent::MessageStop { stop_reason, .. } => {
            assert_eq!(*stop_reason, Some(StopReason::MaxTokens));
        }
        other => panic!("expected MessageStop, got {other:?}"),
    }
}

#[test]
fn test_stream_aggregator_ignores_metadata_events() {
    let mut mapper = ResponseMapper::default();

    let events = vec![
        stream_event("response.created"),
        stream_event("response.in_progress"),
        stream_event("response.output_item.added"),
        stream_event("response.content_part.added"),
    ];

    for event in events {
        assert!(
            mapper.map(event).unwrap().is_empty(),
            "Metadata events should produce no StreamEvents"
        );
    }
}

#[test]
fn test_stream_aggregator_full_flow() {
    let mut mapper = ResponseMapper::default();
    let mut emitted_events = Vec::new();

    let events = vec![
        stream_event("response.created"),
        text_delta_event("Hello"),
        text_delta_event(" "),
        text_delta_event("world"),
        text_done_event(),
        completed_event(5, 2),
    ];

    for event in events {
        emitted_events.extend(mapper.map(event).unwrap());
    }

    // Should emit: 3 TextDeltas + 1 ContentStop + 1 MessageStop = 5 events
    assert_eq!(emitted_events.len(), 5);

    assert!(matches!(emitted_events[0], StreamEvent::TextDelta(_)));
    assert!(matches!(emitted_events[1], StreamEvent::TextDelta(_)));
    assert!(matches!(emitted_events[2], StreamEvent::TextDelta(_)));
    assert!(matches!(emitted_events[3], StreamEvent::ContentStop));
    assert!(matches!(emitted_events[4], StreamEvent::MessageStop { .. }));

    if let StreamEvent::TextDelta(ref text) = emitted_events[0] {
        assert_eq!(text, "Hello");
    }
    if let StreamEvent::TextDelta(ref text) = emitted_events[1] {
        assert_eq!(text, " ");
    }
    if let StreamEvent::TextDelta(ref text) = emitted_events[2] {
        assert_eq!(text, "world");
    }

    assert!(mapper.completed);
}

#[test]
fn test_stream_aggregator_response_failed_classifies_by_code() {
    // No HTTP status on the stream path, so the provider code is the only signal.
    for (code, message, expected) in [
        ("context_length_exceeded", "The input is too long", LlmErrorKind::ContextOverflow),
        (
            "server_is_overloaded",
            "Our servers are currently overloaded. Please try again later.",
            LlmErrorKind::Overloaded,
        ),
        ("server_error", "Something else went wrong", LlmErrorKind::ServerError),
    ] {
        let mut mapper = ResponseMapper::default();
        let event = ResponseStreamEvent {
            kind: "response.failed".to_string(),
            response: Some(serde_json::json!({
                "status": "failed",
                "error": { "code": code, "message": message }
            })),
            ..Default::default()
        };

        let err = mapper.map(event).expect_err("expected typed error");
        assert_eq!(err.kind, expected, "{code}");
        assert_eq!(err.detail.provider_code.as_deref(), Some(code));
        assert_eq!(err.detail.message, message);
        assert!(mapper.completed);
    }
}

#[test]
fn test_stream_aggregator_response_incomplete_length_is_max_tokens() {
    let mut mapper = ResponseMapper::default();

    let event = ResponseStreamEvent {
        kind: "response.incomplete".to_string(),
        response: Some(serde_json::json!({
            "status": "incomplete",
            "incomplete_details": { "reason": "length" },
            "usage": { "input_tokens": 10, "output_tokens": 5 }
        })),
        ..Default::default()
    };

    let evs = mapper.map(event).unwrap();
    assert_eq!(evs.len(), 1);
    match &evs[0] {
        StreamEvent::MessageStop { stop_reason, usage } => {
            assert_eq!(*stop_reason, Some(StopReason::MaxTokens));
            assert_eq!(usage.output_tokens, 5);
        }
        other => panic!("expected MessageStop, got {other:?}"),
    }
    assert!(mapper.completed);
}

#[test]
fn test_stream_aggregator_response_incomplete_other_reason() {
    let mut mapper = ResponseMapper::default();

    let event = ResponseStreamEvent {
        kind: "response.incomplete".to_string(),
        response: Some(serde_json::json!({
            "status": "incomplete",
            "incomplete_details": { "reason": "content_filter" }
        })),
        ..Default::default()
    };

    let err = mapper.map(event).expect_err("expected typed error");
    assert_eq!(err.kind, crate::error::LlmErrorKind::ContentPolicy);
    assert!(err.detail.message.contains("content_filter"));
}

#[test]
fn test_stream_aggregator_response_failed_no_error_details() {
    let mut mapper = ResponseMapper::default();

    let event = ResponseStreamEvent {
        kind: "response.failed".to_string(),
        response: Some(serde_json::json!({"status": "failed"})),
        ..Default::default()
    };

    let err = mapper.map(event).expect_err("expected typed error");
    assert_eq!(err.kind, crate::error::LlmErrorKind::Unknown);
    assert_eq!(err.detail.provider_code.as_deref(), Some("unknown_error"));
    assert_eq!(err.detail.message, "Response failed with unknown error");
}

#[test]
fn test_stream_aggregator_reasoning_delta() {
    let mut mapper = ResponseMapper::default();

    let event = ResponseStreamEvent {
        kind: "response.reasoning_text.delta".to_string(),
        delta: Some("Let me think...".to_string()),
        ..Default::default()
    };

    let evs = mapper.map(event).unwrap();
    assert_eq!(evs.len(), 1);
    match &evs[0] {
        StreamEvent::ThinkingDelta { thinking, .. } => {
            assert_eq!(thinking, "Let me think...");
        }
        other => panic!("Expected ThinkingDelta, got {other:?}"),
    }
}

#[tokio::test(start_paused = true)]
async fn lifecycle_and_tool_argument_events_keep_stream_alive() {
    use crate::client::with_idle_timeout;
    use std::time::Duration;

    let events = [
        ResponseStreamEvent { kind: "response.created".into(), ..Default::default() },
        ResponseStreamEvent { kind: "response.in_progress".into(), ..Default::default() },
        ResponseStreamEvent {
            kind: "response.function_call_arguments.delta".into(),
            delta: Some("{\"content\":".into()),
            ..Default::default()
        },
        ResponseStreamEvent {
            kind: "response.function_call_arguments.delta".into(),
            delta: Some("\"hello\"}".into()),
            ..Default::default()
        },
        ResponseStreamEvent {
            kind: "response.output_item.done".into(),
            item: Some(serde_json::json!({
                "type": "function_call",
                "call_id": "write-1",
                "name": "Write",
                "arguments": "{\"content\":\"hello\"}"
            })),
            ..Default::default()
        },
        completed_event(1, 1),
    ];
    let raw = futures_util::stream::iter(events).then(|event| async move {
        tokio::time::sleep(Duration::from_secs(10)).await;
        Ok(event)
    });
    let raw = with_idle_timeout(Box::pin(raw), Duration::from_secs(17));
    let start = tokio::time::Instant::now();
    let response = collect(drive_stream(Box::pin(raw), ResponseMapper::default()), |_| {})
        .await
        .into_result()
        .unwrap();

    assert_eq!(start.elapsed(), Duration::from_secs(60));
    assert!(matches!(&response.message.content.as_parts()[..], [ContentPart::ToolUse(tool)]
        if tool.name == "Write" && tool.args == serde_json::json!({"content": "hello"})));
    assert_eq!(response.stop_reason, Some(crate::types::StopReason::EndTurn));
}

#[tokio::test]
async fn test_stream_aggregator_stream_early_close() {
    use futures_util::StreamExt as _;
    // Stream ends without response.completed: the driver (which owns
    // premature-close detection) fails the stream on the missing MessageStop.
    let event = ResponseStreamEvent {
        kind: "response.output_text.delta".to_string(),
        delta: Some("partial".to_string()),
        ..Default::default()
    };
    let raw = futures_util::stream::iter(vec![Ok::<_, LlmError>(event)]);
    let out: Vec<_> = drive_stream(raw, ResponseMapper::default()).collect().await;

    assert!(matches!(out[0].as_ref().unwrap(), StreamEvent::TextDelta(t) if t == "partial"));
    let err = out.last().unwrap().as_ref().unwrap_err();
    assert_eq!(err.kind, crate::error::LlmErrorKind::UnexpectedEof);
}

#[test]
fn test_convert_tool_result_with_document() {
    use crate::types::ToolResult;

    let message = tool_results(vec![ToolResult::ok(
        "call_789".into(),
        Content::Parts(vec![ContentPart::Document(Attachment::Base64 {
            media_type: "application/pdf".to_string(),
            data: "JVBERi0=".to_string(),
        })]),
    )]);

    let messages = vec![std::sync::Arc::new(message)];
    let items = convert_messages_to_input(&messages).unwrap();

    assert_eq!(
        serde_json::to_value(items).unwrap(),
        serde_json::json!([{
            "type": "function_call_output",
            "call_id": "call_789",
            "output": [{
                "type": "input_file",
                "filename": "document.pdf",
                "file_data": "data:application/pdf;base64,JVBERi0="
            }]
        }])
    );
}

#[test]
fn test_tool_result_attachments_preserve_call_id_and_part_order() {
    use crate::types::ToolResult;

    let message = tool_results(vec![
        ToolResult::ok(
            "call_123".into(),
            Content::Parts(vec![
                ContentPart::Text("Read file".to_string()),
                ContentPart::Image(Attachment::Base64 {
                    media_type: "image/png".to_string(),
                    data: "abc123".to_string(),
                }),
                ContentPart::Text("Source document:".to_string()),
                ContentPart::Document(Attachment::Url {
                    url: "https://example.com/scan.pdf".to_string(),
                }),
            ]),
        ),
        ToolResult::ok(
            "call_456".into(),
            Content::text("[image omitted entirely to fit the content budget]".into()),
        ),
        ToolResult::ok(
            "call_789".into(),
            Content::Parts(vec![ContentPart::Image(Attachment::Url {
                url: "https://example.com/other.png".into(),
            })]),
        ),
    ]);

    let messages = vec![std::sync::Arc::new(message)];
    let result = convert_messages_to_input(&messages).unwrap();

    assert_eq!(
        serde_json::to_value(result).unwrap(),
        serde_json::json!([
            {
                "type": "function_call_output",
                "call_id": "call_123",
                "output": [
                    {"type": "input_text", "text": "Read file"},
                    {"type": "input_image", "image_url": "data:image/png;base64,abc123"},
                    {"type": "input_text", "text": "Source document:"},
                    {"type": "input_file", "file_url": "https://example.com/scan.pdf"}
                ]
            },
            {
                "type": "function_call_output",
                "call_id": "call_456",
                "output": "[image omitted entirely to fit the content budget]"
            },
            {
                "type": "function_call_output",
                "call_id": "call_789",
                "output": [{"type": "input_image", "image_url": "https://example.com/other.png"}]
            }
        ])
    );
}

#[test]
fn test_tool_result_text_only_preserves_string_output() {
    use crate::types::ToolResult;

    for (content, expected) in [
        (Content::text("plain text".into()), "plain text"),
        (Content::text(String::new()), ""),
        (Content::Parts(vec![]), ""),
        (
            Content::Parts(
                ["", "hello", "", "world", ""]
                    .into_iter()
                    .map(|text| ContentPart::Text(text.into()))
                    .collect(),
            ),
            "hello\n\nworld\n",
        ),
    ] {
        let message = tool_results(vec![ToolResult::ok("call_123".into(), content)]);
        let items = convert_messages_to_input(&[std::sync::Arc::new(message)]).unwrap();
        assert_eq!(
            serde_json::to_value(items).unwrap(),
            serde_json::json!([{
                "type": "function_call_output",
                "call_id": "call_123",
                "output": expected
            }])
        );
    }
}

#[test]
fn test_parses_web_search_response_with_empty_annotation_objects() {
    let json = r#"
        {
            "status": "completed",
            "output": [
                {
                    "type": "web_search_call",
                    "id": "ws_abc123",
                    "status": "completed",
                    "action": {
                        "type": "search",
                        "query": "site:en.wikipedia.org climate change"
                    }
                },
                {
                    "type": "message",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Here's what I found.",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "title": "Climate Change - Wikipedia",
                                    "url": "https://en.wikipedia.org/wiki/Climate_change",
                                    "text": "Climate Change - Wikipedia",
                                    "start_index": 0,
                                    "end_index": 20
                                },
                                {},
                                {
                                    "type": "url_citation",
                                    "title": null,
                                    "url": "https://en.wikipedia.org/wiki/Foo",
                                    "text": null,
                                    "start_index": 21,
                                    "end_index": 25
                                }
                            ]
                        }
                    ]
                }
            ]
        }
        "#;
    let completion: OpenAiResponseCompletion = serde_json::from_str(json).unwrap();
    let result = WebSearchResult::try_from(completion).unwrap();
    assert_eq!(result.citations.len(), 2);
    assert_eq!(result.citations[0].title, "Climate Change - Wikipedia");
    assert_eq!(result.citations[0].uri, "https://en.wikipedia.org/wiki/Climate_change");
    // Second citation has no title/text; we fall back to URL as title.
    assert_eq!(result.citations[1].title, "https://en.wikipedia.org/wiki/Foo");
    assert_eq!(result.citations[1].uri, "https://en.wikipedia.org/wiki/Foo");
}

#[test]
fn test_unknown_annotation_type() {
    // Contains an annotation of unknown type; parser should not break,
    // and it should not produce a citation for the unknown annotation.
    let json = r#"
        {
            "status": "completed",
            "output": [
                {
                    "type": "message",
                    "content": [
                        {
                            "type": "output_text",
                            "text": "Found information.",
                            "annotations": [
                                {
                                    "type": "url_citation",
                                    "title": "Known Citation",
                                    "url": "https://en.wikipedia.org/wiki/Known",
                                    "text": "Known",
                                    "start_index": 0,
                                    "end_index": 5
                                },
                                {
                                    "type": "something_else",
                                    "foo": "bar"
                                }
                            ]
                        }
                    ]
                }
            ]
        }
        "#;
    let completion: OpenAiResponseCompletion = serde_json::from_str(json).unwrap();
    let result = WebSearchResult::try_from(completion).unwrap();
    // Only one proper citation should be produced (from the url_citation)
    assert_eq!(result.citations.len(), 1);
    assert_eq!(result.citations[0].title, "Known Citation");
    assert_eq!(result.citations[0].uri, "https://en.wikipedia.org/wiki/Known");
}

#[test]
fn tool_choice_maps_onto_the_responses_api() {
    let model = ModelSpec { id: "gpt-4o".to_string(), ..Default::default() };
    let base = tool_request(&model, &["get_weather"]);
    let wire = |tool_choice: Option<ToolChoice>| {
        let request = ChatRequest { tool_choice, ..base.clone() };
        serde_json::to_value(to_openai_request(&request, None, None).unwrap()).unwrap()["tool_choice"]
            .clone()
    };

    assert_eq!(wire(None), serde_json::json!("auto"));
    assert_eq!(wire(Some(ToolChoice::Required)), serde_json::json!("required"));
    assert_eq!(
        wire(Some(ToolChoice::Tool("get_weather".into()))),
        serde_json::json!({"type": "function", "name": "get_weather"})
    );
    assert_eq!(wire(Some(ToolChoice::Forbid)), serde_json::json!("none"));
}

#[test]
fn tool_choice_needs_tools_to_choose_from() {
    let model = ModelSpec { id: "gpt-4o".to_string(), ..Default::default() };
    let base = ChatRequest::for_model(&model).with_user_text("hi");

    let forced = ChatRequest { tool_choice: Some(ToolChoice::Required), ..base.clone() };
    assert!(to_openai_request(&forced, None, None).is_err());

    // Forbidding calls with no tools is a no-op rather than an error.
    let forbid = ChatRequest { tool_choice: Some(ToolChoice::Forbid), ..base };
    assert_eq!(to_openai_request(&forbid, None, None).unwrap().tool_choice, OpenAiToolChoice::Auto);
}
