// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use super::types::{
    AnthropicMessageDelta, AnthropicStreamMessage, OutputEffort, ThinkingConfig, WebSearchContent,
};
use super::*;
use crate::test_support::{image_request, prompted, tool_request, unauthenticated};
use crate::types::{
    CacheTtl, Content, Effort, MalformedToolArgs, Message, ToolDefinition, ToolResult, ToolUse,
};
use std::sync::Arc;

#[test]
fn images_reach_messages() {
    let request = image_request();
    let wire = to_message_request(&request, None, None).unwrap();
    let json = serde_json::to_string(&wire.messages).unwrap();
    assert_eq!(json.matches("\"type\":\"image\"").count(), 4);
    assert!(json.contains("aW1hZ2U="));
}

#[test]
fn stream_error_classifies_invalid_request_alias() {
    let error = anthropic_stream_error(
        "invalid_request".to_string(),
        "This model always reasons; use low, high, or max.".to_string(),
    );

    assert_eq!(error.kind, LlmErrorKind::InvalidRequest);
    assert_eq!(error.detail.provider_code.as_deref(), Some("invalid_request"));
}

#[test]
fn inference_scope_rejection_requires_oauth_recovery() {
    let message = "OAuth token lacks an accepted inference scope; expected user:inference or user:ccr_inference";
    let error = anthropic_stream_error("permission_error".to_string(), message.to_string());

    assert_eq!(error.kind, LlmErrorKind::OAuth);
    assert_eq!(error.detail.message, message);
}

#[test]
fn http_inference_scope_rejection_requires_oauth_recovery() {
    let error = classify_anthropic_http_response(ClientResponse {
        status: reqwest::StatusCode::FORBIDDEN,
        headers: reqwest::header::HeaderMap::new(),
        body: serde_json::json!({
            "error": {
                "type": "permission_error",
                "message": "OAuth token must have user:inference or user:ccr_inference scope"
            }
        })
        .to_string(),
    });

    assert_eq!(error.kind, LlmErrorKind::OAuth);
    assert_eq!(error.status(), Some(reqwest::StatusCode::FORBIDDEN));
}

#[test]
fn ordinary_permission_error_remains_api_auth_failure() {
    let error = anthropic_stream_error(
        "permission_error".to_string(),
        "API key lacks access to this model".to_string(),
    );

    assert_eq!(error.kind, LlmErrorKind::Auth);
}

/// Test deserialization of web search error response (when web search is unavailable)
/// This tests the edge case where Anthropic returns an error object instead of an array
/// in the `content` field of `WebSearchToolResult`.
#[test]
fn test_web_search_error_deserialization() {
    // This is the exact response that caused the deserialization error before the fix
    let raw_response = r#"{"model":"claude-opus-4-5-20251101","id":"msg_01PqnxRKK3qerQYqtWzUgLHW","type":"message","role":"assistant","content":[{"type":"server_tool_use","id":"srvtoolu_011pAyicV1i27dt29XLNwDEW","name":"web_search","input":{"query":"Scandinavian MTEB leaderboard top model August 2025"}},{"type":"web_search_tool_result","tool_use_id":"srvtoolu_011pAyicV1i27dt29XLNwDEW","content":{"type":"web_search_tool_result_error","error_code":"unavailable"}},{"type":"text","text":"I apologize, but I'm unable to search for this information right now as the web search tool is currently unavailable."}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":4579,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":252}}"#;

    // This should now deserialize successfully instead of failing with
    // "invalid type: map, expected a sequence"
    let result: Result<MessageResponse, _> = serde_json::from_str(raw_response);
    assert!(result.is_ok(), "MessageResponse deserialization failed: {:?}", result.err());

    let response = result.unwrap();
    assert_eq!(response.content.len(), 3);

    // Verify the web search error is properly deserialized
    match &response.content[1] {
        ContentBlock::WebSearchToolResult { content, .. } => match content {
            WebSearchContent::Error(error) => {
                assert_eq!(error.error_type, "web_search_tool_result_error");
                assert_eq!(error.error_code, "unavailable");
            }
            other => panic!("Expected WebSearchContent::Error, got {other:?}"),
        },
        other => panic!("Expected WebSearchToolResult, got {other:?}"),
    }

    // Verify WebSearchResult conversion fails with proper error message
    let web_result = WebSearchResult::try_from(response);
    assert!(web_result.is_err(), "Expected error to be propagated");

    let error_msg = web_result.unwrap_err().to_string();
    assert!(
        error_msg.contains("unavailable"),
        "Error message should contain error code: {error_msg}"
    );
}

/// A search response the server paused after one search, before any answer.
fn paused_search() -> Value {
    serde_json::json!({
        "content": [
            {
                "type": "server_tool_use",
                "id": "srvtoolu_1",
                "name": "web_search",
                "input": {"query": "ante"}
            },
            {
                "type": "web_search_tool_result",
                "tool_use_id": "srvtoolu_1",
                "content": [{
                    "type": "web_search_result",
                    "title": "Ante",
                    "url": "https://example.com/ante",
                    "encrypted_content": "enc",
                    "page_age": null
                }]
            }
        ],
        "stop_reason": "pause_turn"
    })
}

/// Answer the server's next `times` requests with `body`.
async fn mount_search_reply(server: &wiremock::MockServer, body: &Value, times: u64) {
    wiremock::Mock::given(wiremock::matchers::path("/messages"))
        .respond_with(wiremock::ResponseTemplate::new(200).set_body_json(body))
        .up_to_n_times(times)
        .mount(server)
        .await;
}

async fn search_on(server: &wiremock::MockServer) -> WebSearchResult {
    let model = ModelSpec { id: "claude-test".to_string(), ..Default::default() };
    search(&unauthenticated(server.uri()), "what is ante", &model).await.unwrap()
}

#[tokio::test]
async fn search_resumes_a_paused_turn_with_its_content_and_tools() {
    let server = wiremock::MockServer::start().await;
    let paused = paused_search();
    mount_search_reply(&server, &paused, 1).await;
    let answer = serde_json::json!({
        "content": [{"type": "text", "text": "Ante is an agent runtime."}],
        "stop_reason": "end_turn"
    });
    mount_search_reply(&server, &answer, 1).await;

    let result = search_on(&server).await;

    assert_eq!(result.content.as_text(), "Ante is an agent runtime.");
    let sources: Vec<&str> = result.citations.iter().map(|c| c.uri.as_str()).collect();
    assert_eq!(sources, ["https://example.com/ante"], "the paused response's results count");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let first: Value = requests[0].body_json().unwrap();
    let resumed: Value = requests[1].body_json().unwrap();
    assert_eq!(resumed["tools"], first["tools"]);
    assert_eq!(
        resumed["messages"],
        serde_json::json!([
            first["messages"][0],
            {"role": "assistant", "content": paused["content"]}
        ])
    );
}

// A bare client works against the real API: the wire's version is added,
// and a caller's own version and extra headers win and are sent as set.
#[tokio::test]
async fn every_request_carries_the_api_version_and_the_clients_headers() {
    let server = wiremock::MockServer::start().await;
    let answer = serde_json::json!({"content": [], "stop_reason": "end_turn"});
    mount_search_reply(&server, &answer, 2).await;
    let model = ModelSpec { id: "claude-test".to_string(), ..Default::default() };

    search(&unauthenticated(server.uri()), "q", &model).await.unwrap();
    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("anthropic-version", "2099-01-01".parse().unwrap());
    headers.insert("anthropic-beta", "some-beta".parse().unwrap());
    search(&unauthenticated(server.uri()).with_headers(headers), "q", &model).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    let header = |i: usize, name: &str| {
        requests[i].headers.get(name).map(|v| v.to_str().unwrap().to_string())
    };
    assert_eq!(header(0, "anthropic-version").as_deref(), Some(API_VERSION));
    assert_eq!(header(1, "anthropic-version").as_deref(), Some("2099-01-01"));
    assert_eq!(header(1, "anthropic-beta").as_deref(), Some("some-beta"));
}

#[test]
fn web_search_filters_on_the_server_except_for_haiku_and_proxies() {
    assert_eq!(web_search_tool(BASE_URL, "claude-opus-5-5"), "web_search_20260209");
    assert_eq!(web_search_tool(BASE_URL, "claude-haiku-5-5"), "web_search_20250305");
    assert_eq!(
        web_search_tool("https://proxy.example/v1", "claude-opus-5-5"),
        "web_search_20250305"
    );
}

// Tool input streams from Anthropic itself; a proxy on this wire gets no field
// only Anthropic defines.
#[test]
fn tool_input_streams_only_from_the_anthropic_api() {
    let model = ModelSpec { id: "claude-test".to_string(), ..Default::default() };
    let request = tool_request(&model, &["read", "write"]);
    let eager = |base_url: &str| {
        let wire = Anthropic::new(unauthenticated(base_url)).wire_request(&request).unwrap();
        let wire = serde_json::to_value(wire).unwrap();
        wire["tools"]
            .as_array()
            .unwrap()
            .iter()
            .map(|tool| tool.get("eager_input_streaming").cloned())
            .collect::<Vec<_>>()
    };
    let on = Some(serde_json::json!(true));
    assert_eq!(eager(BASE_URL), [on.clone(), on]);
    assert_eq!(eager("https://proxy.example/v1"), [None, None]);
}

#[tokio::test]
async fn search_that_keeps_pausing_stops_at_the_resume_bound() {
    let server = wiremock::MockServer::start().await;
    mount_search_reply(&server, &paused_search(), u64::MAX).await;

    let result = search_on(&server).await;

    assert_eq!(result.citations.len(), 1, "what the search found is still returned");
    assert_eq!(server.received_requests().await.unwrap().len(), 1 + MAX_SEARCH_RESUMES);
}

#[test]
fn test_list_models_response_conversion() {
    let raw_response = r#"{
        "data": [
            {
                "created_at": "2025-02-19T00:00:00Z",
                "display_name": "Claude Sonnet 4",
                "id": "claude-sonnet-4-20250514",
                "max_input_tokens": 200000,
                "max_tokens": 64000,
                "capabilities": {
                    "image_input": {"supported": true},
                    "thinking": {"supported": true}
                },
                "type": "model"
            },
            {
                "created_at": "2026-06-29T00:00:00Z",
                "id": "claude-sonnet-5",
                "name": "Claude Sonnet 5",
                "max_input_tokens": 1000000,
                "max_tokens": 128000,
                "capabilities": {
                    "image_input": {"supported": true},
                    "thinking": {"supported": true}
                },
                "type": "model"
            },
            {
                "created_at": "2026-06-30T00:00:00Z",
                "id": "proxy-model-without-name",
                "type": "model"
            }
        ],
        "first_id": "claude-sonnet-4-20250514",
        "has_more": false,
        "last_id": "proxy-model-without-name"
    }"#;

    let response: ListModelsResponse = serde_json::from_str(raw_response).unwrap();
    let models: Vec<ModelSpec> = response.data.into_iter().map(ModelSpec::from).collect();

    assert_eq!(models.len(), 3);
    assert_eq!(models[0].id, "claude-sonnet-4-20250514");
    assert_eq!(models[0].display_name.as_deref(), Some("Claude Sonnet 4"));
    assert_eq!(models[0].context_limit, Some(200_000));
    assert_eq!(models[0].max_tokens, Some(64_000));
    assert_eq!(models[0].effort, Some(Effort::Medium));
    assert_eq!(models[0].support_vision, Some(true));
    assert_eq!(models[1].id, "claude-sonnet-5");
    assert_eq!(models[1].display_name.as_deref(), Some("Claude Sonnet 5"));
    assert_eq!(models[1].context_limit, Some(1_000_000));
    assert_eq!(models[1].max_tokens, Some(128_000));
    assert_eq!(models[2].id, "proxy-model-without-name");
    assert_eq!(models[2].display_name, None);
}

#[test]
fn test_thinking_request_shape() {
    struct Case {
        name: &'static str,
        model_id: &'static str,
        requested: Option<Effort>,
        max_tokens: u32,
        expect_adaptive: bool,
        expect_disabled: bool,
        effort: Option<OutputEffort>,
    }

    for case in [
        Case {
            name: "Sonnet 4.6 enabled thinking",
            model_id: "claude-sonnet-4-6",
            requested: Some(Effort::Medium),
            max_tokens: 16_000,
            expect_adaptive: true,
            expect_disabled: false,
            effort: Some(OutputEffort::Medium),
        },
        Case {
            name: "Sonnet 5 deep thinking",
            model_id: "claude-sonnet-5",
            requested: Some(Effort::High),
            max_tokens: 128_000,
            expect_adaptive: true,
            expect_disabled: false,
            effort: Some(OutputEffort::High),
        },
        Case {
            name: "Opus 5 adaptive thinking",
            model_id: "claude-opus-5",
            requested: Some(Effort::Medium),
            max_tokens: 128_000,
            expect_adaptive: true,
            expect_disabled: false,
            effort: Some(OutputEffort::Medium),
        },
        Case {
            name: "Haiku 5.5 adaptive thinking",
            model_id: "claude-haiku-5-5",
            requested: Some(Effort::Medium),
            max_tokens: 128_000,
            expect_adaptive: true,
            expect_disabled: false,
            effort: Some(OutputEffort::Medium),
        },
        Case {
            name: "Haiku 5.5 disabled thinking",
            model_id: "claude-haiku-5-5",
            requested: Some(Effort::Min),
            max_tokens: 128_000,
            expect_adaptive: false,
            expect_disabled: true,
            effort: None,
        },
        Case {
            name: "claude-opus-5-5 min effort keeps thinking enabled",
            model_id: "claude-opus-5-5",
            requested: Some(Effort::Min),
            max_tokens: 128_000,
            expect_adaptive: true,
            expect_disabled: false,
            effort: Some(OutputEffort::Low),
        },
        Case {
            name: "anthropic/claude-opus-5.5 min effort keeps thinking enabled",
            model_id: "anthropic/claude-opus-5.5",
            requested: Some(Effort::Min),
            max_tokens: 128_000,
            expect_adaptive: true,
            expect_disabled: false,
            effort: Some(OutputEffort::Low),
        },
        Case {
            name: "Fable 5.1 deep thinking",
            model_id: "claude-fable-5-1",
            requested: Some(Effort::High),
            max_tokens: 128_000,
            expect_adaptive: true,
            expect_disabled: false,
            effort: Some(OutputEffort::High),
        },
        Case {
            name: "OpenRouter Sonnet 4.6 dotted slug",
            model_id: "anthropic/claude-sonnet-4.6",
            requested: Some(Effort::Medium),
            max_tokens: 16_000,
            expect_adaptive: true,
            expect_disabled: false,
            effort: Some(OutputEffort::Medium),
        },
        Case {
            name: "Sonnet 4.6 no thinking",
            model_id: "claude-sonnet-4-6",
            requested: None,
            max_tokens: 16_000,
            expect_adaptive: false,
            expect_disabled: false,
            effort: None,
        },
        Case {
            name: "Sonnet 4.6 disabled thinking",
            model_id: "claude-sonnet-4-6",
            requested: Some(Effort::Min),
            max_tokens: 16_000,
            expect_adaptive: false,
            expect_disabled: true,
            effort: None,
        },
        Case {
            // Fable/Mythos thinking is always on: `min` floors to the lowest
            // effort instead of disabling.
            name: "Fable 5.1 min effort floors to low",
            model_id: "claude-fable-5-1",
            requested: Some(Effort::Min),
            max_tokens: 128_000,
            expect_adaptive: true,
            expect_disabled: false,
            effort: Some(OutputEffort::Low),
        },
        Case {
            // New low level maps to the API's low effort on adaptive models.
            name: "Sonnet 5 low effort",
            model_id: "claude-sonnet-5",
            requested: Some(Effort::Low),
            max_tokens: 128_000,
            expect_adaptive: true,
            expect_disabled: false,
            effort: Some(OutputEffort::Low),
        },
        Case {
            name: "Sonnet 5 xhigh effort",
            model_id: "claude-sonnet-5",
            requested: Some(Effort::XHigh),
            max_tokens: 128_000,
            expect_adaptive: true,
            expect_disabled: false,
            effort: Some(OutputEffort::XHigh),
        },
    ] {
        let request = message_request(case.model_id, case.requested, case.max_tokens);

        if case.expect_adaptive {
            assert!(
                matches!(request.thinking, Some(ThinkingConfig::Adaptive { display: None })),
                "{} should use adaptive thinking without a display parameter, got {:?}",
                case.name,
                request.thinking
            );
        } else if case.expect_disabled {
            assert!(
                matches!(request.thinking, Some(ThinkingConfig::Disabled)),
                "{} should use disabled thinking, got {:?}",
                case.name,
                request.thinking
            );
        } else {
            assert!(request.thinking.is_none(), "{} should omit thinking", case.name);
        }

        assert_eq!(
            request.output_config.as_ref().map(|config| config.effort),
            case.effort,
            "{} output effort mismatch",
            case.name
        );

        let json = serde_json::to_value(&request).expect("request should serialize");
        assert!(
            json.get("context_management").is_none(),
            "{} should omit context_management",
            case.name
        );
    }
}

// The API rejects any sampling parameter, the default value included.
#[test]
fn a_temperature_never_reaches_the_wire() {
    let request = ChatRequest { temperature: Some(1.0), ..ChatRequest::new("claude-haiku-5-5") };
    let wire = serde_json::to_value(to_message_request(&request, None, None).unwrap()).unwrap();
    assert!(wire.get("temperature").is_none());
}

/// A model the class table does not list, such as Gemini behind a gateway, takes
/// adaptive thinking with an effort level, never a token budget.
#[test]
fn unlisted_models_send_an_effort_level() {
    for (requested, expected) in [
        (Effort::Low, Some(OutputEffort::Low)),
        (Effort::XHigh, Some(OutputEffort::XHigh)),
        (Effort::Min, None),
    ] {
        let request = message_request("gemini-4-neon", Some(requested), 32_768);
        assert_eq!(request.output_config.map(|config| config.effort), expected, "{requested}");
        if expected.is_some() {
            assert!(matches!(request.thinking, Some(ThinkingConfig::Adaptive { .. })));
        } else {
            assert!(matches!(request.thinking, Some(ThinkingConfig::Disabled)));
        }
    }
}

fn message_request(model_id: &str, requested: Option<Effort>, max_tokens: u32) -> MessageRequest {
    let model = ModelSpec {
        id: model_id.to_string(),
        effort: requested,
        max_tokens: Some(max_tokens),
        ..Default::default()
    };
    to_message_request(&ChatRequest::for_model(&model), None, None).unwrap()
}

#[test]
fn thinking_display_uses_closest_anthropic_mode_and_preserves_effort() {
    for model_id in ["claude-fable-5-1", "claude-sonnet-4-6", "claude-haiku-4-5"] {
        let request = ChatRequest {
            model: model_id.into(),
            effort: Some(Effort::High),
            ..Default::default()
        };
        let automatic =
            serde_json::to_value(to_message_request(&request, None, None).unwrap()).unwrap();
        assert!(automatic["thinking"].get("display").is_none());
        for (display, expected) in [
            (ThinkingDisplay::Off, "omitted"),
            (ThinkingDisplay::Concise, "summarized"),
            (ThinkingDisplay::Detailed, "summarized"),
        ] {
            let mut wire =
                serde_json::to_value(to_message_request(&request, Some(display), None).unwrap())
                    .unwrap();
            assert_eq!(wire["thinking"]["display"], expected);
            wire["thinking"].as_object_mut().unwrap().remove("display");
            assert_eq!(wire, automatic, "display must not change reasoning for {model_id}");
        }
    }

    let request = ChatRequest {
        model: "claude-sonnet-4-6".into(),
        effort: Some(Effort::Min),
        ..Default::default()
    };
    for display in [ThinkingDisplay::Off, ThinkingDisplay::Concise, ThinkingDisplay::Detailed] {
        let wire = serde_json::to_value(to_message_request(&request, Some(display), None).unwrap())
            .unwrap();
        assert_eq!(wire["thinking"], serde_json::json!({"type": "disabled"}));
    }
}

#[test]
fn cache_breakpoints_mark_the_tool_and_system_prefixes_alongside_automatic_caching() {
    use serde_json::json;

    let request = ChatRequest {
        tools: Arc::new(vec![ToolDefinition::stub("grep"), ToolDefinition::stub("read")]),
        cache_ttl: Some(CacheTtl::Long),
        ..prompted(
            "claude-opus-5",
            &["identity", "instructions", ""],
            vec![
                Message::user(Content::Parts(vec![ContentPart::Text("question".into())])),
                Message::system("runtime update".into()),
            ],
        )
    };
    let wire = serde_json::to_value(to_message_request(&request, None, None).unwrap()).unwrap();

    let ephemeral = json!({"type": "ephemeral", "ttl": "1h"});
    assert_eq!(wire["cache_control"], ephemeral);
    let schema = json!({"type": "object"});
    assert_eq!(
        wire["tools"],
        json!([
            {"name": "grep", "description": null, "input_schema": schema},
            {"name": "read", "description": null, "input_schema": schema, "cache_control": ephemeral}
        ])
    );
    assert_eq!(
        wire["system"],
        json!([
            {"type": "text", "text": "identity"},
            {"type": "text", "text": "instructions", "cache_control": ephemeral}
        ])
    );
    assert_eq!(
        wire["messages"],
        json!([
            {"role": "user", "content": [{"type": "text", "text": "question"}]},
            {"role": "system", "content": "runtime update"}
        ])
    );
}

#[test]
fn automatic_caching_works_without_tools_or_system_text() {
    let request = ChatRequest {
        system: Arc::new(vec!["".into()]),
        cache_ttl: Some(CacheTtl::Short),
        ..ChatRequest::default().with_user_text("question")
    };
    let wire = serde_json::to_value(to_message_request(&request, None, None).unwrap()).unwrap();
    assert_eq!(wire["cache_control"], serde_json::json!({"type": "ephemeral"}));
    assert_eq!(wire["tools"], serde_json::json!([]));
    assert!(wire.get("system").is_none());
}

#[test]
fn a_one_off_request_sends_no_cache_breakpoints() {
    let request = ChatRequest::default()
        .with_system("instructions")
        .with_tools(vec![ToolDefinition::stub("read")])
        .with_user_text("question");
    let wire = serde_json::to_string(&to_message_request(&request, None, None).unwrap()).unwrap();
    assert!(!wire.contains("\"cache_control\""));
}

/// Test deserialization of unknown web search content format
/// This ensures the code fails with proper error for unexpected formats
#[test]
fn test_web_search_unknown_format_deserialization() {
    // Hypothetical future format that we don't know about yet
    let raw_response = r#"{"model":"claude-opus-4-5-20251101","id":"msg_test","type":"message","role":"assistant","content":[{"type":"web_search_tool_result","tool_use_id":"srvtoolu_test","content":{"type":"some_new_format","data":{"foo":"bar"},"extra_field":123}},{"type":"text","text":"Here is the response."}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":100,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":50}}"#;

    // Should deserialize successfully with Unknown variant
    let result: Result<MessageResponse, _> = serde_json::from_str(raw_response);
    assert!(result.is_ok(), "MessageResponse deserialization failed: {:?}", result.err());

    let response = result.unwrap();
    assert_eq!(response.content.len(), 2);

    // Verify unknown format is captured
    match &response.content[0] {
        ContentBlock::WebSearchToolResult { content, .. } => match content {
            WebSearchContent::Unknown(value) => {
                assert_eq!(value.get("type").and_then(|v| v.as_str()), Some("some_new_format"));
            }
            other => panic!("Expected WebSearchContent::Unknown, got {other:?}"),
        },
        other => panic!("Expected WebSearchToolResult, got {other:?}"),
    }

    // Verify WebSearchResult conversion fails with proper error message
    let web_result = WebSearchResult::try_from(response);
    assert!(web_result.is_err(), "Expected error to be propagated for unknown format");

    let error_msg = web_result.unwrap_err().to_string();
    assert!(
        error_msg.contains("unexpected format"),
        "Error message should mention unexpected format: {error_msg}"
    );
}

#[test]
fn redacted_thinking_deserializes_and_round_trips() {
    let raw_response = r#"{"model":"claude-sonnet-4-20250514","id":"msg_test","type":"message","role":"assistant","content":[{"type":"redacted_thinking","data":"opaque-redacted-data"},{"type":"text","text":"Done."}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":5}}"#;

    let response: MessageResponse = serde_json::from_str(raw_response).unwrap();
    assert_eq!(response.content.len(), 2);
    assert!(
        matches!(
            &response.content[0],
            ContentBlock::RedactedThinking { data } if data == "opaque-redacted-data"
        ),
        "expected redacted thinking block, got {:?}",
        response.content[0]
    );

    let content = crate::types::Content::Parts(vec![crate::types::ContentPart::RedactedThinking {
        data: "opaque-redacted-data".into(),
    }]);
    let AnthropicContent::Blocks(blocks) = AnthropicContent::try_from(&content).unwrap() else {
        panic!("expected block content");
    };
    let value = serde_json::to_value(&blocks[0]).unwrap();
    assert_eq!(
        value,
        serde_json::json!({"type":"redacted_thinking","data":"opaque-redacted-data"})
    );
}

#[test]
fn streaming_redacted_thinking_start_emits_content_part() {
    let raw_event = r#"{"type":"content_block_start","index":0,"content_block":{"type":"redacted_thinking","data":"opaque-stream-data"}}"#;
    let event: AnthropicStreamEvent = serde_json::from_str(raw_event).unwrap();

    match &event {
        AnthropicStreamEvent::ContentBlockStart { content_block, .. } => {
            assert!(matches!(
                content_block,
                ContentBlock::RedactedThinking { data } if data == "opaque-stream-data"
            ));
        }
        other => panic!("expected ContentBlockStart, got {other:?}"),
    }

    let mut mapper = AnthropicMapper::default();
    let events = mapper.map(event).unwrap();
    assert_eq!(events.len(), 1);
    assert!(
        matches!(
            &events[0],
            StreamEvent::ContentPart(crate::types::ContentPart::RedactedThinking { data })
                if data == "opaque-stream-data"
        ),
        "expected redacted thinking content part, got {:?}",
        events[0]
    );
}

#[test]
fn unknown_content_block_preserves_raw_payload() {
    let raw_response = r#"{"model":"claude-sonnet-4-20250514","id":"msg_test","type":"message","role":"assistant","content":[{"type":"future_block","payload":{"x":1},"extra":"kept"}],"stop_reason":"end_turn","stop_sequence":null,"usage":{"input_tokens":10,"cache_creation_input_tokens":0,"cache_read_input_tokens":0,"output_tokens":5}}"#;

    let response: MessageResponse = serde_json::from_str(raw_response).unwrap();
    let ContentBlock::Unknown(payload) = &response.content[0] else {
        panic!("expected unknown block, got {:?}", response.content[0]);
    };

    assert_eq!(payload.get("type").and_then(serde_json::Value::as_str), Some("future_block"));
    assert_eq!(payload.pointer("/payload/x").and_then(serde_json::Value::as_u64), Some(1));
    assert_eq!(payload.get("extra").and_then(serde_json::Value::as_str), Some("kept"));

    let value = serde_json::to_value(&response.content[0]).unwrap();
    assert_eq!(value, *payload);
}

#[test]
fn known_content_block_with_malformed_body_is_a_decode_error() {
    // A known `type` must not degrade into an unknown block: a `text` block
    // without its text, or a `tool_use` without its id, is a malformed
    // response, not a block to pass through.
    for raw in [r#"{"type":"text"}"#, r#"{"type":"tool_use","name":"Read","input":{}}"#] {
        assert!(serde_json::from_str::<ContentBlock>(raw).is_err(), "{raw}");
    }
    let untyped: ContentBlock = serde_json::from_str(r#"{"payload":{"x":1}}"#).unwrap();
    assert!(matches!(untyped, ContentBlock::Unknown(_)));
}

#[test]
fn streaming_usage_delta_fields_overwrite_start_usage_only_when_present() {
    let mut mapper = AnthropicMapper::default();

    let start_events = mapper
        .map(AnthropicStreamEvent::MessageStart {
            message: AnthropicStreamMessage {
                usage: AnthropicUsageDelta {
                    input_tokens: Some(100),
                    output_tokens: Some(1),
                    cache_creation_input_tokens: Some(20),
                    cache_read_input_tokens: Some(30),
                },
            },
        })
        .unwrap();
    assert!(start_events.is_empty());

    let delta_events = mapper
        .map(AnthropicStreamEvent::MessageDelta {
            delta: AnthropicMessageDelta { stop_reason: Some("end_turn".to_string()) },
            usage: AnthropicUsageDelta { output_tokens: Some(15), ..Default::default() },
        })
        .unwrap();
    assert!(delta_events.is_empty());

    let events = mapper.map(AnthropicStreamEvent::MessageStop).unwrap();

    assert_eq!(events.len(), 1);
    match &events[0] {
        StreamEvent::MessageStop { usage, stop_reason } => {
            assert_eq!(usage.input_tokens, 150);
            assert_eq!(usage.output_tokens, 15);
            assert_eq!(usage.cache_write_tokens, Some(20));
            assert_eq!(usage.cache_read_tokens, Some(30));
            assert!(matches!(stop_reason, Some(StopReason::EndTurn)));
        }
        other => panic!("expected MessageStop, got {other:?}"),
    }

    let mut mapper = AnthropicMapper::default();

    mapper
        .map(AnthropicStreamEvent::MessageStart {
            message: AnthropicStreamMessage {
                usage: AnthropicUsageDelta {
                    input_tokens: Some(100),
                    output_tokens: Some(1),
                    cache_creation_input_tokens: Some(20),
                    cache_read_input_tokens: Some(30),
                },
            },
        })
        .unwrap();

    mapper
        .map(AnthropicStreamEvent::MessageDelta {
            delta: AnthropicMessageDelta { stop_reason: Some("end_turn".to_string()) },
            usage: AnthropicUsageDelta {
                input_tokens: Some(200),
                output_tokens: Some(40),
                cache_creation_input_tokens: Some(0),
                cache_read_input_tokens: Some(10),
            },
        })
        .unwrap();

    let events = mapper.map(AnthropicStreamEvent::MessageStop).unwrap();

    match &events[0] {
        StreamEvent::MessageStop { usage, .. } => {
            assert_eq!(usage.input_tokens, 210);
            assert_eq!(usage.output_tokens, 40);
            assert_eq!(usage.cache_write_tokens, Some(0));
            assert_eq!(usage.cache_read_tokens, Some(10));
        }
        other => panic!("expected MessageStop, got {other:?}"),
    }
}

#[test]
fn streaming_multiple_message_deltas_emit_one_message_stop() {
    let mut mapper = AnthropicMapper::default();

    mapper
        .map(AnthropicStreamEvent::MessageStart {
            message: AnthropicStreamMessage {
                usage: AnthropicUsageDelta {
                    input_tokens: Some(10),
                    output_tokens: Some(1),
                    ..Default::default()
                },
            },
        })
        .unwrap();

    for output_tokens in [5, 9] {
        let events = mapper
            .map(AnthropicStreamEvent::MessageDelta {
                delta: AnthropicMessageDelta {
                    stop_reason: if output_tokens == 9 {
                        Some("end_turn".to_string())
                    } else {
                        None
                    },
                },
                usage: AnthropicUsageDelta {
                    output_tokens: Some(output_tokens),
                    ..Default::default()
                },
            })
            .unwrap();
        assert!(events.is_empty());
    }

    let events = mapper.map(AnthropicStreamEvent::MessageStop).unwrap();

    assert_eq!(events.len(), 1);
    match &events[0] {
        StreamEvent::MessageStop { usage, stop_reason } => {
            assert_eq!(usage.input_tokens, 10);
            assert_eq!(usage.output_tokens, 9);
            assert!(matches!(stop_reason, Some(StopReason::EndTurn)));
        }
        other => panic!("expected MessageStop, got {other:?}"),
    }
}

#[test]
fn streaming_events_deserialize_when_usage_is_missing() {
    let raw_start = r#"{"type":"message_start","message":{"id":"msg_test","type":"message","role":"assistant","content":[],"model":"claude-opus-4-8","stop_reason":null,"stop_sequence":null}}"#;
    let start: AnthropicStreamEvent = serde_json::from_str(raw_start).unwrap();
    match start {
        AnthropicStreamEvent::MessageStart { message } => {
            assert!(message.usage.input_tokens.is_none());
            assert!(message.usage.output_tokens.is_none());
        }
        other => panic!("expected MessageStart, got {other:?}"),
    }

    let raw_delta =
        r#"{"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null}}"#;
    let delta: AnthropicStreamEvent = serde_json::from_str(raw_delta).unwrap();
    match delta {
        AnthropicStreamEvent::MessageDelta { usage, .. } => {
            assert!(usage.input_tokens.is_none());
            assert!(usage.output_tokens.is_none());
        }
        other => panic!("expected MessageDelta, got {other:?}"),
    }
}

#[test]
fn unknown_stream_event_preserves_raw_payload() {
    let raw_event =
        r#"{"type":"future_event","content":{"kind":"new_payload","count":2},"extra":["a","b"]}"#;
    let event: AnthropicStreamEvent = serde_json::from_str(raw_event).unwrap();

    let AnthropicStreamEvent::Unknown { event_type, payload } = event else {
        panic!("expected Unknown event");
    };

    assert_eq!(event_type.as_deref(), Some("future_event"));
    assert_eq!(
        payload.pointer("/content/kind").and_then(serde_json::Value::as_str),
        Some("new_payload")
    );
    assert_eq!(payload.pointer("/content/count").and_then(serde_json::Value::as_u64), Some(2));
    assert_eq!(payload.pointer("/extra/1").and_then(serde_json::Value::as_str), Some("b"));

    let mut mapper = AnthropicMapper::default();
    let events = mapper.map(AnthropicStreamEvent::Unknown { event_type, payload }).unwrap();
    assert!(events.is_empty());
}

#[test]
fn stream_error_event_classifies_by_code() {
    use crate::error::LlmErrorKind;

    // Anthropic surfaces provider faults as an in-band `error` event with no HTTP
    // status, so the `error.type` code is the only classification signal.
    let cases = [
        (
            r#"{"type":"error","error":{"type":"api_error","message":"internal"}}"#,
            LlmErrorKind::ServerError,
        ),
        (
            r#"{"type":"error","error":{"type":"overloaded_error","message":"busy"}}"#,
            LlmErrorKind::Overloaded,
        ),
    ];
    for (raw, expected) in cases {
        let event: AnthropicStreamEvent = serde_json::from_str(raw).unwrap();
        let mut mapper = AnthropicMapper::default();
        let err = mapper.map(event).expect_err("error event should surface a typed error");
        assert_eq!(err.kind, expected, "code in {raw} should classify as {expected:?}");
    }
}

/// A no-arg tool call streams no `input_json_delta` between
/// ContentBlockStart and ContentBlockStop, so the accumulated input is empty.
/// That is `{}`, not an "EOF while parsing a value at line 1 column 0" error
/// that fails the reply (playwright's no-arg tools hit this).
#[test]
fn no_arg_tool_use_aggregates_to_empty_object() {
    let mut mapper = AnthropicMapper::default();

    let start = AnthropicStreamEvent::ContentBlockStart {
        index: 0,
        content_block: ContentBlock::ToolUse {
            id: "toolu_test_no_args".to_string(),
            name: "browser_snapshot".to_string(),
            input: serde_json::Value::Null,
            cache_control: None,
        },
    };
    assert!(mapper.map(start).unwrap().is_empty());

    let stop = AnthropicStreamEvent::ContentBlockStop { index: 0 };
    let evs = mapper.map(stop).expect("no-arg tool should aggregate cleanly");

    assert_eq!(evs.len(), 1);
    match &evs[0] {
        StreamEvent::ToolUse(tool_use) => {
            assert_eq!(tool_use.name, "browser_snapshot");
            assert_eq!(tool_use.id, "toolu_test_no_args");
            assert_eq!(tool_use.args, serde_json::json!({}));
            assert_eq!(tool_use.malformed_args, None);
        }
        other => panic!("expected StreamEvent::ToolUse, got {other:?}"),
    }
}

#[test]
fn tool_use_with_args_still_parses_streamed_json() {
    let mut mapper = AnthropicMapper::default();

    mapper
        .map(AnthropicStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::ToolUse {
                id: "toolu_test_args".to_string(),
                name: "browser_navigate".to_string(),
                input: serde_json::Value::Null,
                cache_control: None,
            },
        })
        .unwrap();

    for chunk in [r#"{"url":"#, r#""https://example.com"}"#] {
        mapper
            .map(AnthropicStreamEvent::ContentBlockDelta {
                index: 0,
                delta: AnthropicDelta::InputJsonDelta { partial_json: chunk.to_string() },
            })
            .unwrap();
    }

    let evs = mapper
        .map(AnthropicStreamEvent::ContentBlockStop { index: 0 })
        .expect("complete json should parse");

    assert_eq!(evs.len(), 1);
    match &evs[0] {
        StreamEvent::ToolUse(tool_use) => {
            assert_eq!(tool_use.args, serde_json::json!({"url": "https://example.com"}));
            assert_eq!(tool_use.malformed_args, None);
        }
        other => panic!("expected StreamEvent::ToolUse, got {other:?}"),
    }
}

#[test]
fn malformed_partial_json_is_preserved_as_non_executable_tool_use() {
    let mut mapper = AnthropicMapper::default();
    let raw = "{not json";

    mapper
        .map(AnthropicStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::ToolUse {
                id: "toolu_test_bad".to_string(),
                name: "broken".to_string(),
                input: serde_json::Value::Null,
                cache_control: None,
            },
        })
        .unwrap();

    mapper
        .map(AnthropicStreamEvent::ContentBlockDelta {
            index: 0,
            delta: AnthropicDelta::InputJsonDelta { partial_json: raw.to_string() },
        })
        .unwrap();

    let events = mapper
        .map(AnthropicStreamEvent::ContentBlockStop { index: 0 })
        .expect("malformed arguments should be returned to the model as a tool error");

    assert_eq!(events.len(), 1);
    let StreamEvent::ToolUse(tool_use) = &events[0] else {
        panic!("expected StreamEvent::ToolUse, got {:?}", events[0]);
    };
    assert_eq!(tool_use.id, "toolu_test_bad");
    assert_eq!(tool_use.name, "broken");
    assert_eq!(tool_use.args, serde_json::json!({}));
    let malformed = tool_use.malformed_args.as_ref().expect("parse failure should be preserved");
    assert_eq!(malformed.raw, raw);
    assert!(!malformed.error.is_empty());
    assert!(!malformed.error.contains(raw), "diagnostic must not echo raw arguments");
}

#[test]
fn foreign_tool_ids_are_mapped_to_the_anthropic_charset_on_call_and_result() {
    let call = ContentPart::ToolUse(ToolUse {
        id: "functions.Read:0".to_string(),
        name: "Read".to_string(),
        args: serde_json::json!({}),
        malformed_args: None,
        signature: None,
    });
    let result = ContentPart::ToolResult(ToolResult {
        tool_use_id: "functions.Read:0".to_string(),
        content: Content::Text("ok".to_string()),
        is_error: false,
    });

    let ContentBlock::ToolUse { id, .. } = ContentBlock::try_from(&call).expect("call converts")
    else {
        panic!("expected Anthropic tool_use block");
    };
    let ContentBlock::ToolResult { tool_use_id, .. } =
        ContentBlock::try_from(&result).expect("result converts")
    else {
        panic!("expected Anthropic tool_result block");
    };
    assert!(id.starts_with("functions_Read_0_"), "{id}");
    assert!(id.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-'), "{id}");
    assert_eq!(tool_use_id, id);
}

#[test]
fn distinct_foreign_tool_ids_stay_distinct_on_the_anthropic_wire() {
    let wire_id = |id: &str| {
        let part = ContentPart::ToolUse(ToolUse {
            id: id.to_string(),
            name: "Read".to_string(),
            args: serde_json::json!({}),
            malformed_args: None,
            signature: None,
        });
        match ContentBlock::try_from(&part).expect("call converts") {
            ContentBlock::ToolUse { id, .. } => id,
            other => panic!("expected Anthropic tool_use block, got {other:?}"),
        }
    };
    assert_eq!(wire_id("call_0"), "call_0", "a valid id passes through");
    assert_ne!(wire_id("call:0"), wire_id("call_0"));
    assert_ne!(wire_id("call:0"), wire_id("call.0"));
    assert_eq!(wire_id("call:0"), wire_id("call:0"), "stable across requests");
}

#[test]
fn outbound_malformed_tool_use_uses_safe_empty_object_input() {
    let part = ContentPart::ToolUse(ToolUse {
        id: "toolu_test_bad".to_string(),
        name: "broken".to_string(),
        args: serde_json::json!({"must_not_be_replayed": true}),
        malformed_args: Some(MalformedToolArgs {
            raw: "{secret malformed payload".to_string(),
            error: "expected `}` at line 1 column 26".to_string(),
        }),
        signature: None,
    });

    let block = ContentBlock::try_from(&part).expect("tool use should convert");
    let ContentBlock::ToolUse { id, name, input, .. } = block else {
        panic!("expected Anthropic tool_use block");
    };
    assert_eq!(id, "toolu_test_bad");
    assert_eq!(name, "broken");
    assert_eq!(input, serde_json::json!({}));
}

#[test]
fn malformed_tool_use_keeps_later_max_tokens_stop_reason() {
    let mut mapper = AnthropicMapper::default();

    mapper
        .map(AnthropicStreamEvent::ContentBlockStart {
            index: 0,
            content_block: ContentBlock::ToolUse {
                id: "toolu_truncated".to_string(),
                name: "broken".to_string(),
                input: serde_json::Value::Null,
                cache_control: None,
            },
        })
        .unwrap();
    mapper
        .map(AnthropicStreamEvent::ContentBlockDelta {
            index: 0,
            delta: AnthropicDelta::InputJsonDelta { partial_json: "{unfinished".to_string() },
        })
        .unwrap();

    let tool_events = mapper
        .map(AnthropicStreamEvent::ContentBlockStop { index: 0 })
        .expect("malformed call should remain available for central max-token handling");
    assert!(matches!(
        tool_events.as_slice(),
        [StreamEvent::ToolUse(tool_use)] if tool_use.malformed_args.is_some()
    ));

    assert!(
        mapper
            .map(AnthropicStreamEvent::MessageDelta {
                delta: AnthropicMessageDelta { stop_reason: Some("max_tokens".to_string()) },
                usage: AnthropicUsageDelta::default(),
            })
            .unwrap()
            .is_empty()
    );
    let stop_events = mapper.map(AnthropicStreamEvent::MessageStop).unwrap();
    assert!(matches!(
        stop_events.as_slice(),
        [StreamEvent::MessageStop { stop_reason: Some(StopReason::MaxTokens), .. }]
    ));
}

/// The send path merges `extra_body` with serde's `flatten`, so a real request
/// type must still serialize as one flat object with its skipped `None` fields
/// absent and no key duplicated.
#[test]
fn extra_body_merges_into_a_flat_request_body() {
    let request = MessageRequest {
        model: "claude-opus-4-5".to_string(),
        max_tokens: 1024,
        messages: vec![AnthropicMessage {
            role: "user".to_string(),
            content: AnthropicContent::Text("hi".to_string()),
        }],
        stream: Some(true),
        ..Default::default()
    };
    let extra_body: serde_json::Map<String, serde_json::Value> = [(
        "context_management".to_string(),
        serde_json::json!({"edits": [{"type": "clear_thinking_20251015"}]}),
    )]
    .into_iter()
    .collect();

    let body = decorate(&request, &extra_body);
    let serialized = serde_json::to_string(&body).expect("serialize body");
    let parsed: serde_json::Value = serde_json::from_str(&serialized).expect("flat object");

    assert_eq!(parsed["model"], "claude-opus-4-5");
    assert_eq!(parsed["max_tokens"], 1024);
    assert_eq!(parsed["stream"], true);
    assert_eq!(parsed["context_management"]["edits"][0]["type"], "clear_thinking_20251015");
    assert!(parsed.get("system").is_none(), "skipped None fields stay absent");
    assert_eq!(serialized.matches("\"model\"").count(), 1, "no duplicated keys: {serialized}");

    // Without extra_body the wire bytes are exactly the typed request's.
    let empty = serde_json::Map::new();
    let plain = decorate(&request, &empty);
    assert_eq!(
        serde_json::to_string(&plain).expect("serialize plain"),
        serde_json::to_string(&request).expect("serialize request")
    );
}

#[test]
fn tool_choice_maps_onto_the_messages_api() {
    use crate::types::ToolChoice;

    let model = ModelSpec { id: "claude-haiku-4-5".to_string(), ..Default::default() };
    let wire = |tool_choice: Option<ToolChoice>| {
        let request = ChatRequest { tool_choice, ..tool_request(&model, &["grep"]) };
        serde_json::to_value(to_message_request(&request, None, None).unwrap()).unwrap()
    };

    assert!(wire(None).get("tool_choice").is_none(), "no choice leaves the API default");
    assert_eq!(wire(Some(ToolChoice::Required))["tool_choice"], serde_json::json!({"type": "any"}));
    assert_eq!(
        wire(Some(ToolChoice::Tool("grep".into())))["tool_choice"],
        serde_json::json!({"type": "tool", "name": "grep"})
    );
    assert_eq!(wire(Some(ToolChoice::Forbid))["tool_choice"], serde_json::json!({"type": "none"}));
}

#[test]
fn sonnet_55_rejects_forced_tool_choice_before_sending() {
    use crate::types::ToolChoice;

    for model_id in ["claude-sonnet-5-5", "anthropic/claude-sonnet-5.5"] {
        let model = ModelSpec { id: model_id.into(), ..Default::default() };
        for choice in [ToolChoice::Required, ToolChoice::Tool("grep".into())] {
            let request =
                ChatRequest { tool_choice: Some(choice), ..tool_request(&model, &["grep"]) };
            let expected = "Claude Sonnet 5.5 does not support forced tool_choice";
            assert_eq!(to_message_request(&request, None, None).unwrap_err().to_string(), expected);
        }
        let request = ChatRequest {
            tool_choice: Some(ToolChoice::Forbid),
            ..tool_request(&model, &["grep"])
        };
        assert_eq!(
            serde_json::to_value(to_message_request(&request, None, None).unwrap()).unwrap()["tool_choice"],
            serde_json::json!({"type": "none"})
        );
    }
}

#[test]
fn forced_tool_choice_with_thinking_reaches_the_provider() {
    use crate::types::ToolChoice;

    let thinking = ModelSpec {
        id: "claude-haiku-5-5".to_string(),
        effort: Some(Effort::Low),
        max_tokens: Some(16000),
        ..Default::default()
    };

    let forced = ChatRequest {
        tool_choice: Some(ToolChoice::Required),
        ..tool_request(&thinking, &["grep"])
    };
    let wire = serde_json::to_value(to_message_request(&forced, None, None).unwrap()).unwrap();

    assert_eq!(wire["thinking"]["type"], "adaptive");
    assert_eq!(wire["tool_choice"], serde_json::json!({"type": "any"}));
}
