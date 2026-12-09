// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

mod convert;
mod profile;
mod types;

pub use profile::{
    OpenAiCompatProfile, ReasoningEffort, SearchOptions, SearchParams, ThinkingConfig,
    ThinkingParams, effort_levels,
};

use self::convert::to_message_request as convert_message_request;
use self::types::{
    ChatCompletionChunk, ListModelsResponse, OpenAICompletion, OpenAIContent, OpenAIMessage,
    OpenAIRequest, OpenAIStreamOptions, stop_reason,
};
use crate::WireStyle;
use crate::client::{ChatClient, Client, ClientResponse, ProviderClient};
use crate::error::{LlmError, LlmErrorKind, ProviderError, http_status_to_kind, openai_error_kind};
use crate::extra_body::decorate;
use crate::stream_driver::StreamMapper;
use crate::system_messages;
use crate::types::{
    ChatRequest, ChatResponseStream, Effort, MISSING_TOOL_NAME, MalformedToolArgs, ModelSpec,
    StopReason, StreamEvent, ToolUse, Usage, WebSearchResult, decode_tool_args,
    supported_efforts_by_model,
};
use anyhow::Result;
use async_trait::async_trait;
use reqwest::StatusCode;
use serde_json::{Map, Value};
use std::collections::HashMap;
use tracing::warn;

/// Client for OpenAI Chat Completions and any server that speaks it.
#[derive(Clone)]
pub struct OpenAiCompatible {
    client: ProviderClient,
    provider_id: String,
    supported_efforts: HashMap<String, Vec<Effort>>,
    extra_body: Map<String, Value>,
    max_request_images: Option<u32>,
}

pub(super) async fn search(
    transport: &Client,
    query: &str,
    model: &ModelSpec,
    profile: OpenAiCompatProfile,
) -> Result<WebSearchResult, LlmError> {
    let client = ProviderClient::new(transport.clone(), classify_http_response);
    let search = profile.search_params();
    let request = OpenAIRequest {
        model: model.id.clone(),
        messages: vec![OpenAIMessage::new("user", Some(OpenAIContent::Text(query.to_string())))],
        max_tokens: model.max_tokens,
        temperature: model.temperature,
        enable_thinking: search.enable_thinking,
        enable_search: search.enable_search,
        search_options: search.search_options,
        extra_body: search.extra_body,
        ..Default::default()
    };

    let response: OpenAICompletion = client.post_json("/chat/completions", &request).await?;
    WebSearchResult::try_from(response).map_err(LlmError::response_decode)
}

#[async_trait]
impl ChatClient for OpenAiCompatible {
    /// Send a message and get a streaming response
    async fn stream_chat(&self, request: ChatRequest) -> Result<ChatResponseStream, LlmError> {
        let mut wire = self.to_message_request(&request).map_err(LlmError::request_conversion)?;
        wire.stream = Some(true);
        wire.stream_options = Some(OpenAIStreamOptions::include_usage());
        let body = decorate(&wire, &self.extra_body);

        self.client.post_stream("/chat/completions", &body, OpenAiCompatMapper::default()).await
    }

    async fn list_models(&self) -> Result<Vec<ModelSpec>, LlmError> {
        let resp: ListModelsResponse = self.client.get_json("/models", &()).await?;
        Ok(resp.data.into_iter().map(ModelSpec::from).collect())
    }
}

impl OpenAiCompatible {
    /// A client that sends through `client`, built on the server's base URL.
    pub fn new(client: Client) -> Self {
        Self {
            client: ProviderClient::new(client, classify_http_response),
            provider_id: "openai-compatible".to_string(),
            supported_efforts: HashMap::new(),
            extra_body: Map::new(),
            max_request_images: None,
        }
    }

    /// Name the provider. These names change how a request is shaped:
    /// `deepseek`, `zai`, `minimax`, `openrouter`, and `offline` for a
    /// llama.cpp server. Under any other name the model's name alone decides.
    pub fn with_provider(mut self, provider_id: impl Into<String>) -> Self {
        self.provider_id = provider_id.into();
        self
    }

    /// Add these fields to every chat request body. They are sent as given:
    /// pass only what [`WireStyle::conflicts`] clears.
    pub fn with_extra_body(mut self, extra_body: Map<String, Value>) -> Self {
        self.extra_body = extra_body;
        self
    }

    /// Send at most this many images per request: the newest stay and older
    /// ones become text markers. `None` sends them all.
    pub fn with_max_request_images(mut self, max_request_images: Option<u32>) -> Self {
        self.max_request_images = max_request_images;
        self
    }

    /// Round effort onto the levels each model in `models` declares.
    pub fn with_supported_efforts(mut self, models: &[ModelSpec]) -> Self {
        self.supported_efforts = supported_efforts_by_model(models);
        self
    }

    fn to_message_request(&self, request: &ChatRequest) -> Result<OpenAIRequest> {
        let supported_efforts = self.supported_efforts.get(&request.model).map(Vec::as_slice);
        let request = system_messages::prepare(
            request,
            &WireStyle::OpenAiCompatible,
            self.client.base_url(),
        )?
        .within_image_budget(self.max_request_images);
        convert_message_request(&request, &self.provider_id, supported_efforts)
    }
}

#[cfg(test)]
fn to_message_request(request: &ChatRequest, provider_id: &str) -> Result<OpenAIRequest> {
    convert_message_request(request, provider_id, None)
}

pub(super) fn classify_http_response(resp: ClientResponse) -> LlmError {
    let detail = serde_json::from_str::<Value>(&resp.body)
        .map(|value| error_detail(&value))
        .unwrap_or_default();
    let kind = error_kind(
        detail.code.as_deref(),
        detail.message.as_deref(),
        http_status_to_kind(resp.status),
    );
    LlmError::http(kind, resp.status, detail.code, detail.message.unwrap_or(resp.body))
}

#[derive(Default)]
struct ErrorDetail {
    code: Option<String>,
    message: Option<String>,
    status: Option<StatusCode>,
}

/// Extract `(code, status, message)` from an error payload — either an HTTP body
/// `{"error": {...}}` or an in-stream error event's inner error object (both are
/// handled by unwrapping `/error` when present). A generic or missing top-level
/// message is replaced by the real provider error nested under `metadata`.
fn error_detail(value: &Value) -> ErrorDetail {
    let error = value.get("error").unwrap_or(value);
    let code = ["code", "type", "status"].into_iter().find_map(|field| {
        error
            .get(field)
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .map(str::to_string)
    });
    let status = ["status", "code"]
        .into_iter()
        .find_map(|field| error.get(field).and_then(status_code_value));
    let top_message = error.get("message").and_then(Value::as_str).map(str::to_string);

    let message = match nested_provider_error_body(value) {
        Some(nested) if top_message.as_deref().is_none_or(is_generic_provider_message) => {
            Some(capped_provider_error(&nested))
        }
        _ => top_message,
    };

    ErrorDetail { code, message, status }
}

fn nested_provider_error_body(value: &Value) -> Option<String> {
    // Unwrap `/error` as `error_detail` does, so one set of relative pointers
    // covers HTTP bodies and in-stream error events.
    let error = value.pointer("/error").unwrap_or(value);
    ["/metadata/raw", "/metadata/provider_error", "/cause", "/detail", "/details"]
        .into_iter()
        .filter_map(|pointer| error.pointer(pointer))
        .find_map(provider_error_body)
}

fn status_code_value(value: &Value) -> Option<StatusCode> {
    let status = match value {
        Value::Number(number) => u16::try_from(number.as_u64()?).ok()?,
        Value::String(raw) => raw.parse::<u16>().ok()?,
        _ => return None,
    };
    StatusCode::from_u16(status).ok()
}

fn provider_error_body(value: &Value) -> Option<String> {
    match value {
        Value::String(raw) if !raw.trim().is_empty() => Some(raw.clone()),
        Value::Object(_) | Value::Array(_) => Some(value.to_string()),
        _ => None,
    }
}

fn capped_provider_error(message: &str) -> String {
    const MAX_PROVIDER_ERROR_BYTES: usize = 2048;

    if message.len() <= MAX_PROVIDER_ERROR_BYTES {
        return message.to_string();
    }

    let mut end = MAX_PROVIDER_ERROR_BYTES;
    while !message.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...[truncated]", &message[..end])
}

fn is_generic_provider_message(message: &str) -> bool {
    message.trim().eq_ignore_ascii_case("provider returned error")
}

/// Classify an OpenAI-compatible error from its code and message, falling
/// back to `fallback` (derived from the HTTP status when there is one). Shared
/// by the HTTP classifier and in-stream error events so the two paths cannot
/// drift.
fn error_kind(code: Option<&str>, message: Option<&str>, fallback: LlmErrorKind) -> LlmErrorKind {
    if message.is_some_and(is_auth_unavailable_message) {
        return LlmErrorKind::Auth;
    }
    if fallback == LlmErrorKind::RateLimited
        && message
            .is_some_and(|message| message.to_ascii_lowercase().contains("credit limit exceeded"))
    {
        return LlmErrorKind::Quota;
    }
    openai_error_kind(code, message, fallback, chat_completions_kind_from_code)
}

/// Codes seen only on the Chat Completions wire, layered over the shared
/// family table.
fn chat_completions_kind_from_code(code: &str) -> Option<LlmErrorKind> {
    match code {
        "exceed_context_size_error" => Some(LlmErrorKind::ContextOverflow),
        // Z.ai (Zhipu) uses 429 for exhausted balance (1113) and its rolling
        // usage window (1308). Neither recovers with a short retry.
        "1113" | "1308" => Some(LlmErrorKind::Quota),
        "auth_unavailable" => Some(LlmErrorKind::Auth),
        _ => None,
    }
}

fn stream_error(
    code: Option<String>,
    status: Option<StatusCode>,
    message: String,
    fallback: LlmErrorKind,
) -> LlmError {
    let fallback = status.map(http_status_to_kind).unwrap_or(fallback);
    let kind = error_kind(code.as_deref(), Some(&message), fallback);
    LlmError::new(
        kind,
        ProviderError { status, provider_code: code, message, ..Default::default() },
    )
}

/// llama.cpp's `prompt_progress` object as a [`StreamEvent::PrefillProgress`]:
/// `processed` counts from the start of the prompt, so it includes `cache`.
/// `None` when a count is missing or is not a token count.
fn prompt_progress(progress: &Value) -> Option<StreamEvent> {
    let count = |field: &str| u32::try_from(progress.get(field)?.as_u64()?).ok();
    Some(StreamEvent::PrefillProgress {
        total: count("total")?,
        cached: count("cache")?,
        processed: count("processed")?,
    })
}

fn is_auth_unavailable_message(message: &str) -> bool {
    message.to_ascii_lowercase().contains("auth_unavailable: no auth available")
}

/// Maps OpenAI-compatible streaming chunks into the shared `StreamEvent` vocabulary.
#[derive(Default)]
struct OpenAiCompatMapper {
    active_tool_calls: HashMap<u32, ActiveToolCall>,
    pending_stop_reason: Option<StopReason>,
    /// The latest usage reported, held for the stop: some servers report it
    /// on every chunk, so its arrival alone does not end the message.
    pending_usage: Option<Usage>,
}

impl OpenAiCompatMapper {
    /// Drain accumulated tool calls into `events` as `ToolUse`, in index order.
    fn flush_active_tool_calls(&mut self, events: &mut Vec<StreamEvent>) {
        let completed = self.pending_stop_reason.is_some();
        let mut calls: Vec<_> = self.active_tool_calls.drain().collect();
        calls.sort_by_key(|(idx, _)| *idx);
        for (idx, tool_call) in calls {
            self.push_tool_use_event(events, idx, tool_call, completed);
        }
    }

    /// Emit one accumulated tool call as a `ToolUse` event. A malformed call
    /// has undecodable `arguments` (including an output-limit cutoff) or a
    /// name that never arrived (emitted under [`MISSING_TOOL_NAME`]). From a
    /// completed stream it is kept as a non-executable call for the caller to
    /// fail back to the model; from an incomplete stream it is dropped,
    /// because the driver fails the stream and the caller retries. A missing
    /// id is synthesized from the index so the call/result pairing
    /// round-trips.
    fn push_tool_use_event(
        &self,
        events: &mut Vec<StreamEvent>,
        idx: u32,
        tool_call: ActiveToolCall,
        completed: bool,
    ) {
        let ActiveToolCall { id, name, arguments } = tool_call;
        let raw_len = arguments.len();

        let (name, args, malformed_args) = if name.is_empty() {
            let malformed = MalformedToolArgs {
                raw: arguments,
                error: "stream never delivered a function name".to_string(),
            };
            (MISSING_TOOL_NAME.to_string(), Value::Object(Map::new()), Some(malformed))
        } else {
            let (args, malformed_args) = decode_tool_args(&arguments);
            (name, args, malformed_args)
        };

        if let Some(malformed) = &malformed_args
            && !completed
        {
            warn!(
                tool_name = %name,
                error = %malformed.error,
                raw_len,
                "dropping malformed tool call from incomplete stream"
            );
            return;
        }
        let id = if id.is_empty() { format!("call_{idx}") } else { id };
        events.push(StreamEvent::ToolUse(ToolUse {
            id,
            name,
            args,
            malformed_args,
            signature: None,
        }));
    }

    fn push_message_stop(&mut self, events: &mut Vec<StreamEvent>) {
        self.flush_active_tool_calls(events);
        events.push(StreamEvent::MessageStop {
            usage: self.pending_usage.take().unwrap_or_default(),
            stop_reason: self.pending_stop_reason.take(),
        });
    }
}

impl StreamMapper for OpenAiCompatMapper {
    type Raw = ChatCompletionChunk;

    fn map(&mut self, chunk: ChatCompletionChunk) -> Result<Vec<StreamEvent>, LlmError> {
        // An in-stream `error` payload (e.g. LM Studio's `event: error`) fails
        // the stream as a classified provider error, not a decode failure.
        if let Some(err) = chunk.error {
            let detail = error_detail(&err);
            let message =
                detail.message.unwrap_or_else(|| "provider sent an error event".to_string());
            return Err(stream_error(
                detail.code,
                detail.status,
                message,
                LlmErrorKind::ServerError,
            ));
        }

        let mut events = Vec::new();

        events.extend(chunk.prompt_progress.as_ref().and_then(prompt_progress));

        if let Some(choice) = chunk.choices.into_iter().next() {
            if let Some(mut delta) = choice.delta {
                // Handle DeepSeek reasoning content as ThinkingDelta
                if let Some(thinking) = delta.take_reasoning_text() {
                    events.push(StreamEvent::ThinkingDelta { thinking, signature: None });
                }

                if let Some(content) = delta.content {
                    events.push(StreamEvent::TextDelta(content))
                }

                for tool_call in delta.tool_calls.into_iter().flatten() {
                    let idx = tool_call.index;
                    let new_id = tool_call.id.filter(|id| !id.is_empty());

                    // Some providers reuse an index for sequentially
                    // emitted calls, distinguishing them by a fresh id:
                    // flush the completed call before accumulating.
                    if let Some(new_id) = &new_id {
                        let conflicting = self
                            .active_tool_calls
                            .get(&idx)
                            .is_some_and(|t| !t.id.is_empty() && t.id != *new_id);
                        if conflicting && let Some(done) = self.active_tool_calls.remove(&idx) {
                            self.push_tool_use_event(&mut events, idx, done, true);
                        }
                    }

                    // id, name, and argument fragments may arrive in
                    // separate chunks (providers differ): accumulate per
                    // index instead of requiring id+name in one delta.
                    let active =
                        self.active_tool_calls.entry(idx).or_insert_with(|| ActiveToolCall {
                            id: String::new(),
                            name: String::new(),
                            arguments: String::new(),
                        });
                    if let Some(id) = new_id {
                        active.id = id;
                    }
                    if let Some(function) = tool_call.function {
                        if let Some(name) = function.name
                            && !name.is_empty()
                        {
                            active.name = name;
                        }
                        if let Some(args) = &function.arguments {
                            active.arguments.push_str(args);
                        }
                    }
                }
            }

            if let Some(finish_reason) = &choice.finish_reason {
                self.pending_stop_reason = Some(stop_reason(finish_reason.as_str()));
                self.flush_active_tool_calls(&mut events);
            }
        }

        // The finish reason ends the message, not usage: a usage chunk closes
        // it only once the finish reason has arrived.
        if let Some(usage) = chunk.usage {
            self.pending_usage = Some(usage.into());
            if self.pending_stop_reason.is_some() {
                self.push_message_stop(&mut events);
            }
        }

        Ok(events)
    }

    fn on_end(&mut self) -> Result<Vec<StreamEvent>, LlmError> {
        let mut events = Vec::new();
        // The provider said it finished but no usage chunk followed (many
        // OpenAI-compatible servers ignore stream_options): complete the
        // stream with whatever usage arrived, zero if none.
        if self.pending_stop_reason.is_some() {
            self.push_message_stop(&mut events);
            return Ok(events);
        }
        // EOF with no finish_reason: the stream was cut off. Salvage only
        // tool calls that survived intact (name + parseable arguments), so a
        // provider that ends tool-call streams without a finish_reason still
        // works. If nothing survives, emit no stop: the driver then fails the
        // stream as a premature close and the caller retries.
        self.flush_active_tool_calls(&mut events);
        if !events.is_empty() {
            self.push_message_stop(&mut events);
        }
        Ok(events)
    }
}

struct ActiveToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[cfg(test)]
mod tests {
    use super::convert::to_open_ai_message;
    use super::types::OpenAIContentItem;
    use super::*;
    use crate::streaming::ChatResponseBuilder;
    use crate::test_support::{
        image_request, prompted, tool_request, tool_results, unauthenticated,
    };
    use crate::types::{
        Attachment, Content, ContentPart, Message, ModelSpec, ToolChoice, ToolResult, ToolUse,
    };

    const TEST_PROVIDER: &str = "openai-compatible";

    #[test]
    fn system_messages_are_gated_by_the_actual_endpoint() {
        for (endpoint, model, role) in [
            ("https://api.openai.com/v1", "gpt-6.2-sol", "developer"),
            ("http://localhost:8080/v1", "gpt-6.2-sol", "user"),
            ("https://proxy.example/v1", "qwen3.8", "user"),
        ] {
            let client = OpenAiCompatible::new(unauthenticated(endpoint));
            let request = prompted(
                model,
                &["fixed prompt"],
                vec![Message::user_text("question".into()), Message::system("runtime rule".into())],
            );
            let json = serde_json::to_value(client.to_message_request(&request).unwrap()).unwrap();
            assert_eq!(json["messages"][0]["content"], "fixed prompt");
            assert_eq!(json["messages"][1]["role"], "user");
            assert_eq!(json["messages"][2]["role"], role);
            let expected = if role == "developer" {
                "runtime rule".into()
            } else {
                Content::reminder("runtime rule".into()).as_text()
            };
            assert_eq!(json["messages"][2]["content"], expected);
        }
    }

    #[test]
    fn images_reach_user_content_and_tool_results() {
        let wire = to_message_request(&image_request(), TEST_PROVIDER).unwrap();
        let json = serde_json::to_string(&wire.messages).unwrap();
        assert_eq!(json.matches("\"type\":\"image_url\"").count(), 4);
        assert!(json.contains("data:image/png;base64,aW1hZ2U="));
    }

    #[test]
    fn tool_choice_maps_onto_chat_completions() {
        let spec = ModelSpec { id: "deepseek-v4-pro".into(), ..Default::default() };
        let base = tool_request(&spec, &["grep"]);
        let wire = |tool_choice: Option<ToolChoice>| {
            let request = ChatRequest { tool_choice, ..base.clone() };
            serde_json::to_value(to_message_request(&request, TEST_PROVIDER).unwrap()).unwrap()
        };

        assert!(wire(None).get("tool_choice").is_none(), "no choice leaves the server default");
        assert_eq!(wire(Some(ToolChoice::Required))["tool_choice"], serde_json::json!("required"));
        assert_eq!(
            wire(Some(ToolChoice::Tool("grep".into())))["tool_choice"],
            serde_json::json!({"type": "function", "function": {"name": "grep"}})
        );
        assert_eq!(wire(Some(ToolChoice::Forbid))["tool_choice"], serde_json::json!("none"));
    }

    fn profile(deepseek: bool) -> OpenAiCompatProfile {
        let id = if deepseek { "deepseek-v4-pro" } else { "gpt-5" };
        OpenAiCompatProfile::from_model(TEST_PROVIDER, id)
    }

    fn client_response(status: u16, body: impl Into<String>) -> ClientResponse {
        ClientResponse {
            status: StatusCode::from_u16(status).unwrap(),
            headers: reqwest::header::HeaderMap::new(),
            body: body.into(),
        }
    }

    fn compat_client(models: &[ModelSpec]) -> OpenAiCompatible {
        let transport = unauthenticated("https://example.test/v1");
        OpenAiCompatible::new(transport).with_provider(TEST_PROVIDER).with_supported_efforts(models)
    }

    #[test]
    fn test_openai_compatible_error_uses_openrouter_raw_detail() {
        let raw = r#"{"error":{"message":"This model's maximum context length is 131072 tokens. However, you requested 132096 tokens.","type":"invalid_request_error","code":"context_length_exceeded"}}"#;
        let body = serde_json::json!({
            "error": {
                "message": "Provider returned error",
                "code": 400,
                "metadata": {
                    "raw": raw,
                    "provider_name": "Moonshot AI"
                }
            }
        })
        .to_string();

        let err = classify_http_response(client_response(400, body));

        assert_eq!(err.kind, LlmErrorKind::ContextOverflow);
        assert_eq!(err.detail.provider_code, None);
        assert!(err.detail.message.contains("maximum context length"));
        assert!(err.detail.message.contains("context_length_exceeded"));
        assert!(!err.detail.message.contains("Provider returned error"));
    }

    #[test]
    fn test_openai_compatible_error_keeps_specific_top_level_message() {
        let raw = r#"{"error":{"message":"This nested error should not replace a specific top-level message","code":"context_length_exceeded"}}"#;
        let body = serde_json::json!({
            "error": {
                "message": "Unknown parameter: reasoning_effort",
                "type": "invalid_request_error",
                "metadata": {
                    "raw": raw
                }
            }
        })
        .to_string();

        let err = classify_http_response(client_response(400, body));

        assert_eq!(err.kind, LlmErrorKind::InvalidRequest);
        assert_eq!(err.detail.provider_code.as_deref(), Some("invalid_request_error"));
        assert_eq!(err.detail.message, "Unknown parameter: reasoning_effort");
    }

    #[test]
    fn test_openrouter_untyped_forbidden_preserves_provider_message() {
        let message = "Request blocked: PII detected (invalid_json_after_redaction)";
        let body = serde_json::json!({
            "error": {
                "message": message,
                "code": 403
            }
        })
        .to_string();

        let err = classify_http_response(client_response(403, body));

        assert_eq!(err.kind, LlmErrorKind::Forbidden);
        assert_eq!(err.detail.provider_code, None);
        assert_eq!(err.detail.message, message);
    }

    #[test]
    fn test_exhausted_credit_and_usage_codes_are_terminal_quota() {
        for (code, message) in [
            (
                "credit_balance_exhausted",
                "You have no credits remaining. Add credits to continue using the API.",
            ),
            ("usage_limit_reached", "The usage limit has been reached."),
        ] {
            let payload = serde_json::json!({
                "error": { "code": code, "message": message }
            });
            let http_error = classify_http_response(client_response(429, payload.to_string()));
            let chunk: ChatCompletionChunk = serde_json::from_value(payload).unwrap();
            let stream_error = OpenAiCompatMapper::default().map(chunk).unwrap_err();

            for err in [http_error, stream_error] {
                assert_eq!(err.kind, LlmErrorKind::Quota);
                assert_eq!(err.detail.provider_code.as_deref(), Some(code));
                assert_eq!(err.detail.message, message);
                assert_eq!(err.retry_delay(1), None, "{code} must not be retried");
            }
        }
    }

    #[test]
    fn test_credit_limit_exceeded_is_terminal_quota() {
        for message in [
            "5-hour credit limit exceeded",
            "7-day credit limit exceeded",
            "Monthly CREDIT LIMIT EXCEEDED. Please top up your account.",
        ] {
            for code in [
                serde_json::json!(429),
                serde_json::json!("429"),
                serde_json::json!("rate_limit_exceeded"),
            ] {
                let payload = serde_json::json!({
                    "error": { "code": code, "status": 429, "message": message }
                });
                let http_error = classify_http_response(client_response(429, payload.to_string()));
                let chunk: ChatCompletionChunk = serde_json::from_value(payload).unwrap();
                let stream_error = OpenAiCompatMapper::default().map(chunk).unwrap_err();
                for err in [http_error, stream_error] {
                    assert_eq!(err.kind, LlmErrorKind::Quota);
                    assert_eq!(err.status().map(|status| status.as_u16()), Some(429));
                    assert_eq!(err.detail.message, message);
                    assert_eq!(err.retry_delay(1), None, "credit exhaustion must not be retried");
                }
            }
        }
    }

    #[test]
    fn test_credit_limit_matching_preserves_other_errors() {
        for (status, message, expected) in [
            (429, "Rate limit exceeded. Please try again later.", LlmErrorKind::RateLimited),
            (500, "credit limit exceeded", LlmErrorKind::ServerError),
        ] {
            let payload = serde_json::json!({
                "error": { "code": status, "message": message }
            });
            let http_error = classify_http_response(client_response(status, payload.to_string()));
            let chunk: ChatCompletionChunk = serde_json::from_value(payload).unwrap();
            let stream_error = OpenAiCompatMapper::default().map(chunk).unwrap_err();
            for err in [http_error, stream_error] {
                assert_eq!(err.kind, expected);
                assert!(err.retry_delay(1).is_some(), "transient errors must stay retryable");
            }
        }
    }

    #[test]
    fn test_zai_insufficient_balance_is_terminal_quota() {
        for message in [
            "Insufficient balance or no resource package. Please recharge.",
            "余额不足或无可用资源包,请充值。",
        ] {
            let payload = serde_json::json!({
                "error": { "code": "1113", "message": message }
            });
            let http_error = classify_http_response(client_response(429, payload.to_string()));
            let chunk: ChatCompletionChunk = serde_json::from_value(payload).unwrap();
            let stream_error = OpenAiCompatMapper::default().map(chunk).unwrap_err();
            for err in [http_error, stream_error] {
                assert_eq!(err.kind, LlmErrorKind::Quota);
                assert_eq!(err.detail.provider_code.as_deref(), Some("1113"));
                assert_eq!(err.detail.message, message);
                assert_eq!(
                    err.retry_delay(1),
                    None,
                    "exhausted balance cannot recover by retrying"
                );
            }
        }
    }

    #[test]
    fn test_zai_five_hour_usage_limit_is_terminal_quota() {
        let body = serde_json::json!({
            "error": {
                "code": "1308",
                "message": "Usage limit reached for 5 hour. Your limit will reset at 2026-08-02 02:27:09"
            }
        })
        .to_string();

        let err = classify_http_response(client_response(429, body));

        assert_eq!(err.kind, LlmErrorKind::Quota);
        assert_eq!(err.detail.provider_code.as_deref(), Some("1308"));
        assert_eq!(err.retry_delay(1), None, "multi-hour limits must not be retried");
    }

    #[test]
    fn test_opencode_usage_limit_errors_are_terminal_quota() {
        // Exact zen wire shapes: the free tier's daily cap and a Go plan
        // window, both 429 with the error class name in `error.type`.
        let free = serde_json::json!({
            "type": "error",
            "error": {
                "type": "FreeUsageLimitError",
                "message": "Rate limit exceeded. Please try again later."
            },
            "metadata": {}
        })
        .to_string();
        let go = serde_json::json!({
            "type": "error",
            "error": {
                "type": "GoUsageLimitError",
                "message": "Weekly usage limit reached. Resets in 1 day."
            },
            "metadata": { "workspace": "wrk_x", "limitName": "weekly" }
        })
        .to_string();

        for (body, code) in [(free, "FreeUsageLimitError"), (go, "GoUsageLimitError")] {
            let err = classify_http_response(client_response(429, body));
            assert_eq!(err.kind, LlmErrorKind::Quota);
            assert_eq!(err.detail.provider_code.as_deref(), Some(code));
            assert_eq!(err.retry_delay(1), None, "{code} resets hours to days away");
        }
    }

    #[test]
    fn test_opencode_transient_rate_limit_stays_retryable() {
        let body = serde_json::json!({
            "type": "error",
            "error": {
                "type": "RateLimitError",
                "message": "Rate limit exceeded. Please try again later."
            },
            "metadata": {}
        })
        .to_string();

        let err = classify_http_response(client_response(429, body));

        assert_eq!(err.kind, LlmErrorKind::RateLimited);
        assert!(err.retry_delay(1).is_some(), "zen's TPS throttle is self-clearing");
    }

    #[test]
    fn test_openai_compatible_structured_permission_denied_remains_auth() {
        let body = serde_json::json!({
            "error": {
                "message": "API key lacks access to this model",
                "type": "permission_denied"
            }
        })
        .to_string();

        let err = classify_http_response(client_response(403, body));

        assert_eq!(err.kind, LlmErrorKind::Auth);
        assert_eq!(err.detail.provider_code.as_deref(), Some("permission_denied"));
    }

    #[test]
    fn test_proxy_auth_unavailable_503_is_terminal_auth() {
        let message = "auth_unavailable: no auth available (providers=xai, model=xai/grok-4.5)";
        let body = serde_json::json!({
            "error": {
                "message": message
            }
        })
        .to_string();

        let err = classify_http_response(client_response(503, body));

        assert_eq!(err.kind, LlmErrorKind::Auth);
        assert_eq!(err.detail.message, message);
        assert_eq!(err.retry_delay(1), None, "missing proxy auth must not be retried");
    }

    #[test]
    fn test_streamed_proxy_auth_unavailable_is_terminal_auth() {
        let message = "auth_unavailable: no auth available (providers=xai, model=xai/grok-4.5)";

        let err = stream_error(
            None,
            Some(StatusCode::SERVICE_UNAVAILABLE),
            message.to_string(),
            LlmErrorKind::ServerError,
        );

        assert_eq!(err.kind, LlmErrorKind::Auth);
        assert_eq!(err.detail.message, message);
        assert_eq!(err.retry_delay(1), None, "missing proxy auth must not be retried");
    }

    #[test]
    fn test_openai_compatible_error_classifies_plain_nested_context_message() {
        for message in ["prompt is too long for this model", "request exceeds the context window"] {
            let body = serde_json::json!({
                "error": {
                    "message": "Provider returned error",
                    "metadata": { "raw": message }
                }
            });

            let err = classify_http_response(client_response(400, body.to_string()));

            assert_eq!(err.kind, LlmErrorKind::ContextOverflow, "{message}");
            assert_eq!(err.detail.provider_code, None);
            assert_eq!(err.detail.message, message);
        }
    }

    #[test]
    fn test_poolside_input_length_overflow_is_recognized_through_gateway_wrappers() {
        let message =
            "Input length 262637 exceeds the maximum allowed input length of 262112 tokens.";
        let upstream = serde_json::json!({
            "error": { "code": 400, "message": message, "type": "Bad Request" }
        });
        let openrouter = serde_json::json!({
            "error": {
                "message": "Provider returned error",
                "code": 400,
                "metadata": { "raw": upstream.to_string(), "provider_name": "Poolside" }
            }
        });
        let proxy_message = format!("[400]: {openrouter}");

        for message in [proxy_message, message.to_string(), upstream.to_string()] {
            let body = serde_json::json!({
                "error": { "code": "bad_request", "message": message }
            });
            let err = classify_http_response(client_response(400, body.to_string()));

            assert_eq!(err.kind, LlmErrorKind::ContextOverflow, "{message}");
            assert_eq!(err.status(), Some(StatusCode::BAD_REQUEST));
            assert_eq!(err.detail.provider_code.as_deref(), Some("bad_request"));
            assert_eq!(err.detail.message, message);
            assert_eq!(err.retry_delay(1), None, "overflow needs compaction, not a blind retry");
        }

        let err = classify_http_response(client_response(400, openrouter.to_string()));
        assert_eq!(err.kind, LlmErrorKind::ContextOverflow);
        assert_eq!(err.detail.message, upstream.to_string());
    }

    #[test]
    fn test_unrelated_length_errors_remain_invalid_requests() {
        for message in [
            "Input length must be a positive integer.",
            "Output length 32768 exceeds the maximum allowed output length of 8192 tokens.",
            "Tool name exceeds the maximum allowed length of 64 characters.",
        ] {
            let body = serde_json::json!({
                "error": { "code": "bad_request", "message": message }
            });
            let err = classify_http_response(client_response(400, body.to_string()));

            assert_eq!(err.kind, LlmErrorKind::InvalidRequest, "{message}");
        }
    }

    #[test]
    fn test_llama_cpp_context_overflow_is_recognized_by_code_or_message() {
        let body = serde_json::json!({
            "error": {
                "message": "request rejected",
                "type": "exceed_context_size_error"
            }
        })
        .to_string();

        let err = classify_http_response(client_response(400, body));

        assert_eq!(err.kind, LlmErrorKind::ContextOverflow);
        assert_eq!(err.detail.provider_code.as_deref(), Some("exceed_context_size_error"));

        let message = "request (57829 tokens) exceeds the available context size (32000 tokens), try increasing it";
        let body = serde_json::json!({
            "error": {
                "message": message,
                "type": "invalid_request_error"
            }
        })
        .to_string();

        let err = classify_http_response(client_response(400, body));

        assert_eq!(err.kind, LlmErrorKind::ContextOverflow);
        assert_eq!(err.detail.provider_code.as_deref(), Some("invalid_request_error"));
        assert_eq!(err.detail.message, message);
    }

    #[test]
    fn test_openai_compatible_error_uses_fastapi_detail() {
        let body = serde_json::json!({
            "detail": "Model does not support the requested parameter"
        })
        .to_string();

        let err = classify_http_response(client_response(400, body));

        assert_eq!(err.kind, LlmErrorKind::InvalidRequest);
        assert_eq!(err.detail.provider_code, None);
        assert_eq!(err.detail.message, "Model does not support the requested parameter");
    }

    #[test]
    fn test_list_models_response_conversion() {
        let raw_response = r#"{
            "object": "list",
            "data": [
                {
                    "id": "qwen3.5-coder",
                    "object": "model",
                    "created": 1686935002,
                    "owned_by": "provider"
                },
                "string-model-id"
            ]
        }"#;

        let response: ListModelsResponse = serde_json::from_str(raw_response).unwrap();
        let models: Vec<ModelSpec> = response.data.into_iter().map(ModelSpec::from).collect();

        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "qwen3.5-coder");
        assert_eq!(models[0].description.as_deref(), Some("Owned by provider, created 2023-06-16"));
        assert_eq!(models[1].id, "string-model-id");
        assert_eq!(models[1].description, None);
    }

    #[test]
    fn test_web_search_result_extracts_openrouter_annotations() {
        let completion: OpenAICompletion = serde_json::from_value(serde_json::json!({
            "choices": [{
                "message": {
                    "role": "assistant",
                    "content": "Rust 1.90 is available.",
                    "annotations": [
                        {
                            "type": "url_citation",
                            "url_citation": {
                                "url": "https://blog.rust-lang.org/example",
                                "title": "Rust Blog"
                            }
                        },
                        {
                            "type": "url_citation",
                            "url_citation": {
                                "url": "https://example.com/no-title"
                            }
                        },
                        {
                            "type": "unknown",
                            "payload": {"url": "https://ignored.example"}
                        }
                    ]
                },
                "finish_reason": "stop"
            }]
        }))
        .unwrap();

        let result = WebSearchResult::try_from(completion).unwrap();

        assert_eq!(result.content.as_text(), "Rust 1.90 is available.");
        assert_eq!(result.citations.len(), 2);
        assert_eq!(result.citations[0].title, "Rust Blog");
        assert_eq!(result.citations[0].uri, "https://blog.rust-lang.org/example");
        assert_eq!(result.citations[1].title, "https://example.com/no-title");
        assert_eq!(result.citations[1].uri, "https://example.com/no-title");
    }

    #[test]
    fn test_to_open_ai_message_malformed_tool_use_serializes_safe_args() {
        let raw = "{oops";
        let tool_use = ToolUse {
            id: "call_bad".to_string(),
            name: "read".to_string(),
            args: serde_json::json!({"stale": "must not be replayed"}),
            malformed_args: Some(MalformedToolArgs {
                raw: raw.to_string(),
                error: "key must be a string at line 1 column 2".to_string(),
            }),
            signature: None,
        };
        let message = Message::model_content(Content::Parts(vec![ContentPart::ToolUse(tool_use)]));

        let result = to_open_ai_message(&message, profile(false)).unwrap();
        let arguments = &result[0].tool_calls.as_ref().unwrap()[0].function.arguments;

        assert_eq!(serde_json::from_str::<Value>(arguments).unwrap(), serde_json::json!({}));
        assert_ne!(arguments, raw, "raw malformed arguments must not be replayed");
    }

    #[test]
    fn test_to_open_ai_message_with_multiple_tool_results() {
        let message = tool_results(vec![
            ToolResult::ok("call_123".into(), Content::Text("First file content".into())),
            ToolResult::ok("call_456".into(), Content::Text("Second file content".into())),
            ToolResult {
                tool_use_id: "call_789".into(),
                content: Content::Text("Third file content".into()),
                is_error: true,
            },
        ]);
        let result = to_open_ai_message(&message, profile(false)).unwrap();

        // Should have 3 tool messages, one for each tool result
        assert_eq!(result.len(), 3);

        // Check first tool result
        let openai_msg1 = &result[0];
        assert_eq!(openai_msg1.role, "tool");
        assert!(
            matches!(openai_msg1.content.as_ref().unwrap(), OpenAIContent::Text(text) if text == "First file content")
        );
        assert_eq!(openai_msg1.tool_call_id.as_ref().unwrap(), "call_123");

        // Check second tool result
        let openai_msg2 = &result[1];
        assert_eq!(openai_msg2.role, "tool");
        assert!(
            matches!(openai_msg2.content.as_ref().unwrap(), OpenAIContent::Text(text) if text == "Second file content")
        );
        assert_eq!(openai_msg2.tool_call_id.as_ref().unwrap(), "call_456");

        // Check third tool result
        let openai_msg3 = &result[2];
        assert_eq!(openai_msg3.role, "tool");
        assert!(
            matches!(openai_msg3.content.as_ref().unwrap(), OpenAIContent::Text(text) if text == "Third file content")
        );
        assert_eq!(openai_msg3.tool_call_id.as_ref().unwrap(), "call_789");
    }

    #[test]
    fn test_to_open_ai_message_assistant_with_thinking_and_tool_calls() {
        // Simulate DeepSeek's reasoning model response with thinking and tool calls
        let tool_use =
            ToolUse::new("call_123", "read_file", serde_json::json!({"path": "/tmp/test.txt"}));

        let content = Content::Parts(vec![
            ContentPart::Thinking {
                text: "Let me think about how to read this file...".to_string(),
                signature: None,
            },
            ContentPart::Text("I'll read the file for you.".to_string()),
            ContentPart::ToolUse(tool_use),
        ]);

        let message = Message::model_content(content);
        let result = to_open_ai_message(&message, profile(true)).unwrap();

        assert_eq!(result.len(), 1);
        let openai_msg = &result[0];
        assert_eq!(openai_msg.role, "assistant");

        // reasoning_content should be set for assistant messages with thinking
        assert!(openai_msg.reasoning_content.is_some());
        assert_eq!(
            openai_msg.reasoning_content.as_ref().unwrap(),
            "Let me think about how to read this file..."
        );

        // Content should contain the text (thinking is extracted to reasoning_content)
        assert!(openai_msg.content.is_some());
        if let Some(OpenAIContent::List(items)) = &openai_msg.content {
            assert_eq!(items.len(), 1);
            if let OpenAIContentItem::Text { text } = &items[0] {
                assert_eq!(text, "I'll read the file for you.");
            } else {
                panic!("Expected text content");
            }
        } else {
            panic!("Content should be a list");
        }

        // Tool calls should be present
        assert!(openai_msg.tool_calls.is_some());
        let tool_calls = openai_msg.tool_calls.as_ref().unwrap();
        assert_eq!(tool_calls.len(), 1);
        assert_eq!(tool_calls[0].id, "call_123");
        assert_eq!(tool_calls[0].function.name, "read_file");
    }

    #[test]
    fn qwen_on_openrouter_replays_reasoning_under_openrouter_name() {
        // Qwen on OpenRouter stops reasoning once its history shows none, so
        // earlier reasoning goes back under OpenRouter's `reasoning` field.
        let qwen = OpenAiCompatProfile::from_model("openrouter", "qwen/qwen4-35b-a3b");
        let with_thinking = |tool: bool| {
            let mut parts = vec![
                ContentPart::Thinking { text: "check the header".to_string(), signature: None },
                ContentPart::Text("Reading it.".to_string()),
            ];
            if tool {
                parts.push(ContentPart::ToolUse(ToolUse::new(
                    "call_1",
                    "read_file",
                    serde_json::json!({"path": "/tmp/a"}),
                )));
            }
            Message::model_content(Content::Parts(parts))
        };

        for tool in [true, false] {
            let wire = to_open_ai_message(&with_thinking(tool), qwen).unwrap();
            assert_eq!(wire[0].reasoning.as_deref(), Some("check the header"));
            assert_eq!(wire[0].reasoning_content, None, "DeepSeek's field stays off");
            let json = serde_json::to_value(&wire[0]).unwrap();
            assert_eq!(json["reasoning"], "check the header");
            assert_eq!(json["content"][0]["text"], "Reading it.", "thinking stays out of content");
        }

        // No thinking means no field: an empty string is not sent.
        let plain = Message::model_content(Content::Parts(vec![ContentPart::Text("ok".into())]));
        let json = serde_json::to_value(&to_open_ai_message(&plain, qwen).unwrap()[0]).unwrap();
        assert!(json.get("reasoning").is_none());

        // Other providers and families keep their wire unchanged.
        for other in [
            OpenAiCompatProfile::from_model("dashscope", "qwen4-35b-a3b"),
            OpenAiCompatProfile::from_model("openrouter", "z-ai/glm-5.2"),
            profile(false),
        ] {
            let wire = to_open_ai_message(&with_thinking(true), other).unwrap();
            assert_eq!(wire[0].reasoning, None);
        }
        let deepseek = to_open_ai_message(&with_thinking(true), profile(true)).unwrap();
        assert_eq!(deepseek[0].reasoning, None);
        assert_eq!(deepseek[0].reasoning_content.as_deref(), Some("check the header"));
    }

    #[test]
    fn test_to_open_ai_message_deepseek_text_assistant_emits_reasoning_content() {
        // A caller may record an interrupted reply as a plain-text assistant
        // message. DeepSeek thinking mode requires `reasoning_content`
        // on every assistant message in a span that contains a tool_call, so
        // this plain-text path must still emit the field.
        let message = Message::model("...[interrupted]".to_string());
        let result = to_open_ai_message(&message, profile(true)).unwrap();

        assert_eq!(result.len(), 1);
        let openai_msg = &result[0];
        assert_eq!(openai_msg.role, "assistant");
        assert_eq!(openai_msg.reasoning_content.as_deref(), Some(""));

        // Non-DeepSeek providers should not get the empty-string fallback.
        let result_other = to_open_ai_message(&message, profile(false)).unwrap();
        assert_eq!(result_other[0].reasoning_content, None);

        // User-role text messages must never carry reasoning_content.
        let user_msg = Message::user_text("hi".to_string());
        let result_user = to_open_ai_message(&user_msg, profile(true)).unwrap();
        assert_eq!(result_user[0].reasoning_content, None);
    }

    #[test]
    fn test_tool_results_with_images_no_interleaving() {
        // All tool responses must precede the detached images. An omitted image
        // must not leave the model guessing which call each remaining image belongs to.
        let make_tool_result_with_image = |id: &str, with_text: bool| {
            let mut parts = Vec::new();
            if with_text {
                parts.push(ContentPart::Text(format!("Content for {id}")));
            }
            parts.push(ContentPart::Image(Attachment::Base64 {
                media_type: "image/png".to_string(),
                data: format!("image-for-{id}"),
            }));
            ToolResult::ok(id.to_string(), Content::Parts(parts))
        };

        let message = tool_results(vec![
            make_tool_result_with_image("Read:1", true),
            ToolResult::ok(
                "Read:2".into(),
                Content::text("[image omitted entirely to fit the content budget]".into()),
            ),
            make_tool_result_with_image("Read:3", false),
        ]);
        let result = to_open_ai_message(&message, profile(false)).unwrap();

        assert_eq!(result.len(), 5);

        // First 3 must ALL be tool messages (no interleaving)
        for (i, msg) in result.iter().take(3).enumerate() {
            assert_eq!(msg.role, "tool", "Message {i} should be tool role");
            assert!(msg.tool_call_id.is_some());
        }
        assert_eq!(result[0].tool_call_id.as_ref().unwrap(), "Read:1");
        assert_eq!(result[1].tool_call_id.as_ref().unwrap(), "Read:2");
        assert_eq!(result[2].tool_call_id.as_ref().unwrap(), "Read:3");

        assert_eq!(
            serde_json::to_value(&result[0].content).unwrap(),
            "Content for Read:1\n[Attachments from tool call Read:1 are included below.]"
        );
        assert_eq!(
            serde_json::to_value(&result[2].content).unwrap(),
            "[Attachments from tool call Read:3 are included below.]"
        );
        assert_eq!(
            serde_json::to_value(&result[1].content).unwrap(),
            "[image omitted entirely to fit the content budget]"
        );

        for (msg, id) in result.iter().skip(3).zip(["Read:1", "Read:3"]) {
            assert_eq!(
                serde_json::to_value(msg).unwrap(),
                serde_json::json!({
                    "role": "user",
                    "content": [
                        {"type": "text", "text": format!("Attachments from tool call {id}:")},
                        {"type": "image_url", "image_url": {
                            "url": format!("data:image/png;base64,image-for-{id}")
                        }}
                    ]
                })
            );
        }
    }

    #[test]
    fn test_deepseek_assistant_without_thinking_gets_empty_reasoning_content() {
        // DeepSeek V4 returns HTTP 400 "reasoning_content in the thinking mode must
        // be passed back" for *any* assistant turn between two user messages when
        // tool calls happened earlier in the span — including plain-text summary
        // turns. For DeepSeek, emit at least "" on every assistant message; other
        // providers should not receive the DeepSeek-specific field.

        // Case A: assistant with tool_calls only (the original repro).
        let tool_use = ToolUse::new("call_789", "bash", serde_json::json!({"command": "pwd"}));
        let msg_with_tool =
            Message::model_content(Content::Parts(vec![ContentPart::ToolUse(tool_use)]));

        let deepseek = to_open_ai_message(&msg_with_tool, profile(true)).unwrap();
        assert_eq!(deepseek[0].reasoning_content.as_deref(), Some(""));
        let non_deepseek = to_open_ai_message(&msg_with_tool, profile(false)).unwrap();
        assert!(non_deepseek[0].reasoning_content.is_none());

        // Case B: assistant with text only, no tool_calls, no thinking. DeepSeek
        // still requires reasoning_content when this message sits between turns
        // that used tools.
        let msg_text_only =
            Message::model_content(Content::Parts(vec![ContentPart::Text("final summary".into())]));

        let deepseek = to_open_ai_message(&msg_text_only, profile(true)).unwrap();
        assert_eq!(deepseek[0].reasoning_content.as_deref(), Some(""));
        let non_deepseek = to_open_ai_message(&msg_text_only, profile(false)).unwrap();
        assert!(non_deepseek[0].reasoning_content.is_none());

        // Case C: user messages should never carry reasoning_content, even on
        // deepseek — the field is assistant-scoped.
        let user_msg = Message::user_text("hi".into());
        let deepseek_user = to_open_ai_message(&user_msg, profile(true)).unwrap();
        assert!(deepseek_user[0].reasoning_content.is_none());
    }

    #[test]
    fn test_system_prompts_merged_for_strict_and_unknown_models() {
        for name in
            ["qwen3.5-plus", "MiniMax-M2.5", "gbuzhf/KAT-Coder-V2.5-Dev-APEX-MTP-GGUF:I-Mini"]
        {
            let request = prompted(name, &["You are an AI assistant.", "Be helpful."], vec![]);
            let req = to_message_request(&request, TEST_PROVIDER).unwrap();
            let system_msgs: Vec<_> = req.messages.iter().filter(|m| m.role == "system").collect();
            assert_eq!(system_msgs.len(), 1, "expected merged system for {name}");
            assert!(matches!(
                &system_msgs[0].content,
                Some(OpenAIContent::Text(t)) if t == "You are an AI assistant.\n\nBe helpful."
            ));
        }
    }

    #[test]
    fn test_temperature_forwarded_to_openai_compatible_body() {
        let spec =
            ModelSpec { id: "custom-model".into(), temperature: Some(0.5), ..Default::default() };
        let request = ChatRequest::for_model(&spec).with_user_text("hi");

        let body =
            serde_json::to_value(to_message_request(&request, TEST_PROVIDER).unwrap()).unwrap();

        assert_eq!(body["temperature"], serde_json::json!(0.5));
    }

    #[test]
    fn test_no_system_role_prepends_to_first_user_message() {
        let request = prompted(
            "devstral-small",
            &["You are an AI assistant."],
            vec![Message::user_text("hi".into())],
        );
        let req = to_message_request(&request, TEST_PROVIDER).unwrap();

        assert!(req.messages.iter().all(|m| m.role != "system"));
        assert!(matches!(
            &req.messages[0].content,
            Some(OpenAIContent::Text(t)) if t == "You are an AI assistant.\n\nhi"
        ));
    }

    #[test]
    fn test_no_system_role_without_user_message_injects_one() {
        // A conversation that opens with the model has no user message to
        // carry the system text; it must be injected, not dropped.
        let request = prompted(
            "devstral-small",
            &["You are an AI assistant."],
            vec![Message::model("checking".into())],
        );
        let req = to_message_request(&request, TEST_PROVIDER).unwrap();

        assert!(req.messages.iter().all(|m| m.role != "system"));
        assert_eq!(req.messages[0].role, "user");
        assert!(matches!(
            &req.messages[0].content,
            Some(OpenAIContent::Text(t)) if t == "You are an AI assistant."
        ));
    }

    #[test]
    fn test_system_prompts_kept_separate_for_known_supported_models() {
        let request =
            prompted("deepseek-v4-pro", &["You are an AI assistant.", "Be helpful."], vec![]);
        let req = to_message_request(&request, TEST_PROVIDER).unwrap();

        let system_texts: Vec<_> = req
            .messages
            .iter()
            .filter(|message| message.role == "system")
            .map(|message| match &message.content {
                Some(OpenAIContent::Text(text)) => text.as_str(),
                other => panic!("expected text system message, got {other:?}"),
            })
            .collect();
        assert_eq!(system_texts, ["You are an AI assistant.", "Be helpful."]);
    }

    #[test]
    fn test_supported_efforts_replace_the_family_ladder_on_the_wire() {
        use crate::types::Effort;

        // kimi-k3's family ladder is max-only; supported efforts send the
        // same-named value for the selected level instead.
        let client = compat_client(&[ModelSpec {
            id: "kimi-k3".into(),
            supported_efforts: Some(vec![Effort::High, Effort::Low, Effort::High, Effort::Medium]),
            ..Default::default()
        }]);
        let spec =
            ModelSpec { id: "kimi-k3".into(), effort: Some(Effort::Low), ..Default::default() };
        let body = serde_json::to_value(
            client.to_message_request(&ChatRequest::for_model(&spec)).unwrap(),
        )
        .unwrap();
        assert_eq!(body["reasoning_effort"], "low");

        // A per-call override below the custom floor (a quick side call uses `min`)
        // still resolves against the normalized provider declaration instead
        // of sending an unsupported value.
        let spec = ModelSpec { effort: Some(Effort::Min), ..spec };
        let body = serde_json::to_value(
            client.to_message_request(&ChatRequest::for_model(&spec)).unwrap(),
        )
        .unwrap();
        assert_eq!(body["reasoning_effort"], "low");

        // Undeclared, the family ladder still floors everything to "max".
        let spec =
            ModelSpec { id: "kimi-k3".into(), effort: Some(Effort::Low), ..Default::default() };
        let client = compat_client(&[]);
        let body = serde_json::to_value(
            client.to_message_request(&ChatRequest::for_model(&spec)).unwrap(),
        )
        .unwrap();
        assert_eq!(body["reasoning_effort"], "max");

        // An empty declaration turns the knob off entirely.
        let spec = ModelSpec { id: "kimi-k3".into(), effort: None, ..Default::default() };
        let client = compat_client(&[ModelSpec {
            id: "kimi-k3".into(),
            supported_efforts: Some(Vec::new()),
            ..Default::default()
        }]);
        let body = serde_json::to_value(
            client.to_message_request(&ChatRequest::for_model(&spec)).unwrap(),
        )
        .unwrap();
        assert!(body.get("reasoning_effort").is_none());
    }

    #[test]
    fn test_deepseek_sends_thinking_toggle_and_reasoning_effort() {
        use crate::types::Effort;

        // Enabled → thinking:{type:"enabled"} + reasoning_effort:"high"
        let spec = ModelSpec {
            id: "deepseek-v4-pro".into(),
            effort: Some(Effort::Medium),
            ..Default::default()
        };
        let body = serde_json::to_value(
            to_message_request(&ChatRequest::for_model(&spec), TEST_PROVIDER).unwrap(),
        )
        .unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "high");

        // Max on generic/direct-compatible DeepSeek keeps the direct API spelling.
        let spec = ModelSpec {
            effort: Some(Effort::Max),
            ..ModelSpec { id: "deepseek-v4-pro".into(), ..Default::default() }
        };
        let body = serde_json::to_value(
            to_message_request(&ChatRequest::for_model(&spec), TEST_PROVIDER).unwrap(),
        )
        .unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "max");

        // The OpenRouter preview rejects "max" and expects its highest effort spelling.
        let spec = ModelSpec {
            id: "deepseek/deepseek-v4-pro".into(),
            effort: Some(Effort::Max),
            ..Default::default()
        };
        let body = serde_json::to_value(
            to_message_request(&ChatRequest::for_model(&spec), "openrouter").unwrap(),
        )
        .unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "xhigh");

        // The 0813 GA release advertises "max" directly.
        let spec = ModelSpec {
            id: "deepseek/deepseek-v4-pro-0813".into(),
            effort: Some(Effort::Max),
            ..Default::default()
        };
        let body = serde_json::to_value(
            to_message_request(&ChatRequest::for_model(&spec), "openrouter").unwrap(),
        )
        .unwrap();
        assert_eq!(body["thinking"]["type"], "enabled");
        assert_eq!(body["reasoning_effort"], "max");

        // Disabled → thinking:{type:"disabled"} + no reasoning_effort. `low`
        // is not a DeepSeek level, so it rounds down to disabled as well.
        for effort in [Effort::Min, Effort::Low] {
            let spec = ModelSpec {
                id: "deepseek-v4-pro".into(),
                effort: Some(effort),
                ..Default::default()
            };
            let body = serde_json::to_value(
                to_message_request(&ChatRequest::for_model(&spec), TEST_PROVIDER).unwrap(),
            )
            .unwrap();
            assert_eq!(body["thinking"]["type"], "disabled", "{effort}");
            assert!(body.get("reasoning_effort").is_none(), "{effort}");
        }
    }

    #[test]
    fn test_openrouter_glm_uses_reasoning_effort_not_native_thinking() {
        use crate::types::Effort;

        let spec = ModelSpec {
            id: "z-ai/glm-5.2".into(),
            effort: Some(Effort::Medium),
            ..Default::default()
        };
        let body = serde_json::to_value(
            to_message_request(&ChatRequest::for_model(&spec), "openrouter").unwrap(),
        )
        .unwrap();

        assert!(body.get("thinking").is_none());
        // medium maps to its same-named wire value (previously collapsed into high).
        assert_eq!(body["reasoning_effort"], "medium");

        let spec = ModelSpec {
            id: "z-ai/glm-5.2".into(),
            effort: Some(Effort::Max),
            ..Default::default()
        };
        let body = serde_json::to_value(
            to_message_request(&ChatRequest::for_model(&spec), "openrouter").unwrap(),
        )
        .unwrap();

        assert!(body.get("thinking").is_none());
        assert_eq!(body["reasoning_effort"], "xhigh");

        let spec = ModelSpec {
            id: "z-ai/glm-5.2".into(),
            effort: Some(Effort::Min),
            ..Default::default()
        };
        let body = serde_json::to_value(
            to_message_request(&ChatRequest::for_model(&spec), "openrouter").unwrap(),
        )
        .unwrap();

        assert!(body.get("thinking").is_none());
        assert_eq!(body["reasoning_effort"], "none");
    }

    #[test]
    fn openrouter_inkling_reasoning_effort_on_the_wire() {
        use crate::types::Effort;

        let inkling = "thinkingmachines/inkling-2-mini";
        for (provider, model, requested, declared, expected) in [
            ("openrouter", inkling, Some(Effort::Min), None, Some("none")),
            ("openrouter", inkling, Some(Effort::XHigh), None, Some("high")),
            ("openrouter", inkling, Some(Effort::Max), None, Some("max")),
            ("openrouter", inkling, None, None, None),
            ("openrouter", inkling, Some(Effort::Min), Some(&[Effort::Low][..]), Some("low")),
            ("openrouter", inkling, Some(Effort::Min), Some(&[Effort::Min][..]), Some("minimal")),
            ("openrouter", "other/model", Some(Effort::Min), None, Some("low")),
            (TEST_PROVIDER, inkling, Some(Effort::Min), None, Some("low")),
        ] {
            let spec = ModelSpec { id: model.into(), effort: requested, ..Default::default() };
            let request =
                convert_message_request(&ChatRequest::for_model(&spec), provider, declared)
                    .unwrap();
            let body = serde_json::to_value(request).unwrap();
            assert_eq!(
                body.get("reasoning_effort"),
                expected.map(Value::from).as_ref(),
                "{provider} {model} {requested:?} {declared:?}",
            );
        }
    }

    #[test]
    fn test_muse_spark_uses_mandatory_reasoning_effort() {
        use crate::types::Effort;

        for (effort, expected) in [(Effort::Min, "minimal"), (Effort::Max, "xhigh")] {
            let spec = ModelSpec {
                id: "meta/muse-spark-1.3".into(),
                effort: Some(effort),
                ..Default::default()
            };
            let body = serde_json::to_value(
                to_message_request(&ChatRequest::for_model(&spec), "openrouter").unwrap(),
            )
            .unwrap();

            assert!(body.get("thinking").is_none());
            assert_eq!(body["reasoning_effort"], expected);
        }
    }

    #[test]
    fn test_stream_usage_chunk_with_empty_choices_emits_message_stop() {
        let mut mapper = OpenAiCompatMapper::default();

        let finish_chunk: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "choices": [{
                "delta": {},
                "finish_reason": "stop"
            }],
            "usage": null
        }))
        .unwrap();
        let events = mapper.map(finish_chunk).unwrap();
        assert!(events.is_empty(), "finish_reason should wait for the separate usage chunk");

        let usage_chunk: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "choices": [],
            "usage": {
                "prompt_tokens": 9,
                "completion_tokens": 30,
                "total_tokens": 39,
                "prompt_tokens_details": {
                    "cached_tokens": 7,
                    "cache_write_tokens": 3
                }
            }
        }))
        .unwrap();
        let events = mapper.map(usage_chunk).unwrap();

        assert_eq!(events.len(), 1);
        match &events[0] {
            StreamEvent::MessageStop { usage, stop_reason } => {
                assert_eq!(usage.input_tokens, 9);
                assert_eq!(usage.output_tokens, 30);
                assert_eq!(usage.cache_read_tokens, Some(7));
                assert_eq!(usage.cache_write_tokens, Some(3));
                assert_eq!(stop_reason, &Some(StopReason::EndTurn));
            }
            other => panic!("expected MessageStop, got {other:?}"),
        }
    }

    #[test]
    fn test_stream_usage_on_finish_chunk_emits_message_stop() {
        let mut mapper = OpenAiCompatMapper::default();
        let chunk: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "choices": [{
                "delta": { "content": "done" },
                "finish_reason": "stop"
            }],
            "usage": {
                "prompt_tokens": 17,
                "completion_tokens": 9,
                "total_tokens": 26,
                "prompt_cache_hit_tokens": 5
            }
        }))
        .unwrap();

        let events = mapper.map(chunk).unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], StreamEvent::TextDelta(text) if text == "done"));
        match &events[1] {
            StreamEvent::MessageStop { usage, stop_reason } => {
                assert_eq!(usage.input_tokens, 17);
                assert_eq!(usage.output_tokens, 9);
                assert_eq!(usage.cache_read_tokens, Some(5));
                assert_eq!(stop_reason, &Some(StopReason::EndTurn));
            }
            other => panic!("expected MessageStop, got {other:?}"),
        }
    }

    #[test]
    fn test_stream_usage_before_finish_reason_does_not_end_the_message() {
        // Some servers report usage on every chunk. The message ends at the
        // finish reason and carries the latest usage.
        let mut mapper = OpenAiCompatMapper::default();
        let chunk = |content: &str, finish_reason: Option<&str>, output: u32| {
            serde_json::from_value::<ChatCompletionChunk>(serde_json::json!({
                "choices": [{ "delta": { "content": content }, "finish_reason": finish_reason }],
                "usage": { "prompt_tokens": 9, "completion_tokens": output }
            }))
            .unwrap()
        };

        let events = mapper.map(chunk("hel", None, 1)).unwrap();
        assert!(matches!(events.as_slice(), [StreamEvent::TextDelta(text)] if text == "hel"));

        let events = mapper.map(chunk("lo", Some("stop"), 2)).unwrap();
        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], StreamEvent::TextDelta(text) if text == "lo"));
        match &events[1] {
            StreamEvent::MessageStop { usage, stop_reason } => {
                assert_eq!(usage.output_tokens, 2);
                assert_eq!(stop_reason, &Some(StopReason::EndTurn));
            }
            other => panic!("expected MessageStop, got {other:?}"),
        }
    }

    #[test]
    fn test_stream_finish_reason_after_usage_completes_at_stream_end() {
        // Usage arrived before the finish reason and no usage chunk follows:
        // the end of the stream completes the message with the usage held.
        let mut mapper = OpenAiCompatMapper::default();
        let text: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "choices": [{ "delta": { "content": "hello" }, "finish_reason": null }],
            "usage": { "prompt_tokens": 9, "completion_tokens": 2 }
        }))
        .unwrap();
        let finish: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "choices": [{ "delta": {}, "finish_reason": "stop" }]
        }))
        .unwrap();

        mapper.map(text).unwrap();
        assert!(mapper.map(finish).unwrap().is_empty());

        match mapper.on_end().unwrap().as_slice() {
            [StreamEvent::MessageStop { usage, stop_reason }] => {
                assert_eq!(usage.output_tokens, 2);
                assert_eq!(stop_reason, &Some(StopReason::EndTurn));
            }
            other => panic!("expected MessageStop, got {other:?}"),
        }
    }

    #[test]
    fn test_stream_error_event_maps_to_provider_error() {
        // LM Studio aborts a stream with `event: error` and a payload that has
        // no `choices`; this must classify as a provider error, not surface as
        // a misleading decode failure ("missing field `choices`").
        let mut mapper = OpenAiCompatMapper::default();
        let chunk: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "error": { "message": "Model unloaded." },
            "message": "Model unloaded."
        }))
        .unwrap();

        let err = mapper.map(chunk).unwrap_err();
        assert_eq!(err.kind, LlmErrorKind::ServerError);
        assert_eq!(err.detail.message, "Model unloaded.");
    }

    #[test]
    fn test_stream_error_event_numeric_status_or_code_maps_to_http_error() {
        let mut mapper = OpenAiCompatMapper::default();
        let chunk: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "error": {
                "message": "Provider returned error",
                "status": 502,
                "metadata": {
                    "raw": "{\"error\":{\"message\":\"upstream bad gateway\"}}"
                }
            }
        }))
        .unwrap();

        let err = mapper.map(chunk).unwrap_err();
        assert_eq!(err.kind, LlmErrorKind::ServerError);
        assert_eq!(err.status(), Some(StatusCode::BAD_GATEWAY));
        assert_eq!(err.detail.provider_code, None);
        assert!(err.detail.message.contains("upstream bad gateway"));

        let mut mapper = OpenAiCompatMapper::default();
        let chunk: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "error": { "message": "bad gateway", "code": 502 }
        }))
        .unwrap();

        let err = mapper.map(chunk).unwrap_err();
        assert_eq!(err.kind, LlmErrorKind::ServerError);
        assert_eq!(err.status(), Some(StatusCode::BAD_GATEWAY));
        assert_eq!(err.detail.provider_code, None);
        assert_eq!(err.detail.message, "bad gateway");
    }

    #[test]
    fn test_stream_without_usage_falls_back_on_end() {
        let mut mapper = OpenAiCompatMapper::default();
        let chunk: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "choices": [{
                "delta": {},
                "finish_reason": "length"
            }]
        }))
        .unwrap();

        assert!(mapper.map(chunk).unwrap().is_empty());
        let events = mapper.on_end().unwrap();

        assert_eq!(events.len(), 1);
        match &events[0] {
            StreamEvent::MessageStop { usage, stop_reason } => {
                assert_eq!(usage.input_tokens, 0);
                assert_eq!(usage.output_tokens, 0);
                assert_eq!(stop_reason, &Some(StopReason::MaxTokens));
            }
            other => panic!("expected fallback MessageStop, got {other:?}"),
        }
    }

    /// One reply in the shape llama.cpp b12606 streamed it with
    /// `return_progress`: the role-only first chunk is repeated once per
    /// batch read, each carrying `prompt_progress`, and adds nothing to the
    /// reply that follows.
    #[test]
    fn test_stream_prompt_progress_precedes_the_reply() {
        let role = serde_json::json!({ "role": "assistant", "content": null });
        let read = |processed: u32| {
            serde_json::json!({
                "choices": [{ "finish_reason": null, "index": 0, "delta": role }],
                "prompt_progress": {
                    "total": 14344, "cache": 9907, "processed": processed, "time_ms": 242
                }
            })
        };
        let chunks = [
            read(9907),
            read(11955),
            read(14344),
            serde_json::json!({ "choices": [{ "finish_reason": null, "index": 0, "delta": role }] }),
            serde_json::json!({
                "choices": [{ "finish_reason": null, "index": 0, "delta": { "content": " and" } }]
            }),
            serde_json::json!({ "choices": [{ "finish_reason": "length", "index": 0, "delta": {} }] }),
            serde_json::json!({
                "choices": [],
                "usage": { "completion_tokens": 4, "prompt_tokens": 14344, "total_tokens": 14348 }
            }),
        ];
        let mut mapper = OpenAiCompatMapper::default();
        let events: Vec<StreamEvent> = chunks
            .into_iter()
            .flat_map(|chunk| mapper.map(serde_json::from_value(chunk).unwrap()).unwrap())
            .collect();

        assert!(
            matches!(
                events.as_slice(),
                [
                    StreamEvent::PrefillProgress { total: 14344, cached: 9907, processed: 9907 },
                    StreamEvent::PrefillProgress { total: 14344, cached: 9907, processed: 11955 },
                    StreamEvent::PrefillProgress { total: 14344, cached: 9907, processed: 14344 },
                    StreamEvent::TextDelta(text),
                    StreamEvent::MessageStop { usage, stop_reason },
                ] if text == " and"
                    && usage.input_tokens == 14344
                    && *stop_reason == Some(StopReason::MaxTokens)
            ),
            "{events:?}"
        );
    }

    #[test]
    fn test_stream_prompt_progress_of_another_shape_is_dropped_not_fatal() {
        for progress in [
            serde_json::json!(null),
            serde_json::json!(7),
            serde_json::json!("halfway"),
            serde_json::json!({ "total": 100, "cache": 0 }),
            serde_json::json!({ "total": "many", "cache": 0, "processed": 10 }),
            serde_json::json!({ "total": 100, "cache": -1, "processed": 10 }),
            serde_json::json!({ "total": 100, "cache": 0, "processed": 4294967296u64 }),
        ] {
            let chunk: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
                "choices": [{ "delta": { "content": "hello" }, "finish_reason": null }],
                "prompt_progress": progress
            }))
            .unwrap();
            let events = OpenAiCompatMapper::default().map(chunk).unwrap();
            assert!(
                matches!(events.as_slice(), [StreamEvent::TextDelta(text)] if text == "hello"),
                "{progress}: {events:?}"
            );
        }
    }

    fn tool_call_chunk(calls: serde_json::Value) -> ChatCompletionChunk {
        serde_json::from_value(serde_json::json!({
            "choices": [{ "delta": { "tool_calls": calls }, "finish_reason": null }]
        }))
        .unwrap()
    }

    fn finish_chunk(reason: &str) -> ChatCompletionChunk {
        serde_json::from_value(serde_json::json!({
            "choices": [{ "delta": {}, "finish_reason": reason }]
        }))
        .unwrap()
    }

    #[test]
    fn test_stream_premature_eof_flushes_buffered_tool_calls() {
        // EOF before any finish_reason: the buffered call must still surface.
        let mut mapper = OpenAiCompatMapper::default();
        let calls = serde_json::json!([
            {"index": 0, "id": "call_a", "function": {"name": "get_weather", "arguments": "{\"city\":\"Paris\"}"}}
        ]);
        assert!(mapper.map(tool_call_chunk(calls)).unwrap().is_empty());

        let events = mapper.on_end().unwrap();
        assert_eq!(events.len(), 2);
        assert!(
            matches!(&events[0], StreamEvent::ToolUse(t) if t.id == "call_a" && t.args["city"] == "Paris")
        );
        assert!(matches!(&events[1], StreamEvent::MessageStop { stop_reason: None, .. }));
    }

    #[test]
    fn test_stream_premature_eof_drops_truncated_tool_call_without_stop() {
        // EOF mid-tool-call with cut-off arguments and no finish_reason:
        // nothing intact survives, so no MessageStop is synthesized and the
        // driver fails the stream as a premature close.
        let mut mapper = OpenAiCompatMapper::default();
        let calls = serde_json::json!([
            {"index": 0, "id": "call_a", "function": {"name": "write_file", "arguments": "{\"content\":\"unterminated"}}
        ]);
        assert!(mapper.map(tool_call_chunk(calls)).unwrap().is_empty());

        assert!(mapper.on_end().unwrap().is_empty());
    }

    #[test]
    fn test_stream_nameless_tool_call_from_completed_stream_is_preserved() {
        // The stream finished cleanly but never delivered a function name:
        // the call surfaces under the sentinel name with malformed metadata,
        // so the caller can fail it back to the model instead of silently losing it.
        let mut mapper = OpenAiCompatMapper::default();
        let calls = serde_json::json!([
            {"index": 0, "id": "call_a", "function": {"arguments": "{\"city\":\"Paris\"}"}}
        ]);
        assert!(mapper.map(tool_call_chunk(calls)).unwrap().is_empty());

        let events = mapper.map(finish_chunk("tool_calls")).unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            StreamEvent::ToolUse(t) => {
                assert_eq!(t.id, "call_a");
                assert_eq!(t.name, MISSING_TOOL_NAME);
                assert_eq!(t.args, serde_json::json!({}));
                let malformed = t.malformed_args.as_ref().expect("malformed metadata");
                assert_eq!(malformed.raw, "{\"city\":\"Paris\"}");
                assert!(malformed.error.contains("function name"));
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn test_stream_eof_without_any_signal_stays_silent() {
        // No finish_reason and nothing buffered: unchanged behavior, no
        // synthetic MessageStop.
        let mut mapper = OpenAiCompatMapper::default();
        let chunk: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "choices": [{ "delta": { "content": "partial" }, "finish_reason": null }]
        }))
        .unwrap();
        assert_eq!(mapper.map(chunk).unwrap().len(), 1);
        assert!(mapper.on_end().unwrap().is_empty());
    }

    #[test]
    fn test_stream_tool_call_id_and_name_split_across_chunks() {
        let mut mapper = OpenAiCompatMapper::default();

        let chunks = [
            serde_json::json!([{"index": 0, "id": "call_x"}]),
            serde_json::json!([{"index": 0, "function": {"name": "get_weather"}}]),
            serde_json::json!([{"index": 0, "function": {"arguments": "{\"city\":"}}]),
            serde_json::json!([{"index": 0, "function": {"arguments": "\"Paris\"}"}}]),
        ];
        for calls in chunks {
            assert!(mapper.map(tool_call_chunk(calls)).unwrap().is_empty());
        }

        let events = mapper.map(finish_chunk("tool_calls")).unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            StreamEvent::ToolUse(tool_use) => {
                assert_eq!(tool_use.id, "call_x");
                assert_eq!(tool_use.name, "get_weather");
                assert_eq!(tool_use.args["city"], "Paris");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn test_stream_tool_call_without_id_gets_synthesized_id() {
        let mut mapper = OpenAiCompatMapper::default();
        let calls = serde_json::json!([
            {"index": 2, "function": {"name": "list_files", "arguments": "{}"}}
        ]);
        assert!(mapper.map(tool_call_chunk(calls)).unwrap().is_empty());

        let events = mapper.map(finish_chunk("tool_calls")).unwrap();
        assert_eq!(events.len(), 1);
        match &events[0] {
            StreamEvent::ToolUse(tool_use) => {
                assert_eq!(tool_use.id, "call_2");
                assert_eq!(tool_use.name, "list_files");
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
    }

    #[test]
    fn test_stream_index_reuse_with_new_id_flushes_previous_call() {
        let mut mapper = OpenAiCompatMapper::default();
        let first = serde_json::json!([
            {"index": 0, "id": "call_a", "function": {"name": "first", "arguments": "{}"}}
        ]);
        assert!(mapper.map(tool_call_chunk(first)).unwrap().is_empty());

        let second = serde_json::json!([
            {"index": 0, "id": "call_b", "function": {"name": "second", "arguments": "{}"}}
        ]);
        let events = mapper.map(tool_call_chunk(second)).unwrap();
        assert_eq!(events.len(), 1, "completed call at reused index must flush");
        assert!(
            matches!(&events[0], StreamEvent::ToolUse(t) if t.id == "call_a" && t.name == "first")
        );

        let events = mapper.map(finish_chunk("tool_calls")).unwrap();
        assert_eq!(events.len(), 1);
        assert!(
            matches!(&events[0], StreamEvent::ToolUse(t) if t.id == "call_b" && t.name == "second")
        );
    }

    #[test]
    fn test_stream_preserves_malformed_tool_args_and_siblings() {
        let mut mapper = OpenAiCompatMapper::default();
        let chunk: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "choices": [{
                "delta": { "tool_calls": [
                    {"index": 0, "id": "call_a", "function": {"name": "good", "arguments": "{\"x\":1}"}},
                    {"index": 1, "id": "call_b", "function": {"name": "bad", "arguments": "{\"x\": tru"}}
                ]},
                "finish_reason": null
            }]
        }))
        .unwrap();
        assert!(mapper.map(chunk).unwrap().is_empty());

        let finish: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "choices": [{"delta": {}, "finish_reason": "tool_calls"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2}
        }))
        .unwrap();
        let events = mapper.map(finish).unwrap();

        assert_eq!(events.len(), 3, "both ToolUse events + MessageStop");
        match &events[0] {
            StreamEvent::ToolUse(tool_use) => {
                assert_eq!(tool_use.name, "good");
                assert_eq!(tool_use.args["x"], 1);
                assert!(tool_use.malformed_args.is_none());
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
        match &events[1] {
            StreamEvent::ToolUse(tool_use) => {
                assert_eq!(tool_use.name, "bad");
                assert_eq!(tool_use.args, serde_json::json!({}));
                let malformed = tool_use.malformed_args.as_ref().unwrap();
                assert_eq!(malformed.raw, "{\"x\": tru");
                assert!(!malformed.error.is_empty());
                assert!(!malformed.error.contains(&malformed.raw));
            }
            other => panic!("expected malformed ToolUse, got {other:?}"),
        }
        assert!(matches!(&events[2], StreamEvent::MessageStop { .. }));
    }

    #[test]
    fn test_stream_output_limit_preserves_malformed_tool_args() {
        // A length-stopped stream is completed, so its truncated call flows
        // through with malformed_args set for the caller to handle; nothing
        // is dropped at this layer.
        let mut mapper = OpenAiCompatMapper::default();
        let calls = serde_json::json!([
            {"index": 0, "id": "call_a", "function": {"name": "write_file", "arguments": "{\"content\":\"unterminated"}}
        ]);
        assert!(mapper.map(tool_call_chunk(calls)).unwrap().is_empty());

        let finish: ChatCompletionChunk = serde_json::from_value(serde_json::json!({
            "choices": [{"delta": {}, "finish_reason": "length"}],
            "usage": {"prompt_tokens": 1, "completion_tokens": 2}
        }))
        .unwrap();
        let events = mapper.map(finish).unwrap();

        assert_eq!(events.len(), 2);
        match &events[0] {
            StreamEvent::ToolUse(tool_use) => {
                assert_eq!(tool_use.id, "call_a");
                assert!(tool_use.malformed_args.is_some());
            }
            other => panic!("expected ToolUse, got {other:?}"),
        }
        match &events[1] {
            StreamEvent::MessageStop { usage, stop_reason } => {
                assert_eq!(usage.input_tokens, 1);
                assert_eq!(usage.output_tokens, 2);
                assert_eq!(stop_reason, &Some(StopReason::MaxTokens));
            }
            other => panic!("expected MessageStop, got {other:?}"),
        }
    }

    /// Map one chunk and return the thinking text of every `ThinkingDelta`.
    fn thinking_deltas(delta: serde_json::Value) -> Vec<String> {
        let chunk: ChatCompletionChunk =
            serde_json::from_value(serde_json::json!({ "choices": [{ "delta": delta }] })).unwrap();
        OpenAiCompatMapper::default()
            .map(chunk)
            .unwrap()
            .into_iter()
            .filter_map(|event| match event {
                StreamEvent::ThinkingDelta { thinking, .. } => Some(thinking),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn test_stream_delta_reasoning_single_key() {
        // DeepSeek's canonical spelling.
        assert_eq!(
            thinking_deltas(serde_json::json!({ "content": "hi", "reasoning_content": "aloud" })),
            ["aloud"]
        );
        // OpenRouter (and other proxies) rename it to `reasoning`. Dropping it
        // would make the next request omit `reasoning_content`, tripping
        // DeepSeek's "reasoning_content in the thinking mode must be passed
        // back" 400.
        assert_eq!(
            thinking_deltas(serde_json::json!({ "content": "hi", "reasoning": "aloud" })),
            ["aloud"]
        );
        assert!(thinking_deltas(serde_json::json!({ "content": "hi" })).is_empty());
    }

    #[test]
    fn test_stream_delta_reasoning_both_keys() {
        // Gateways such as Bifrost normalise every upstream into a superset
        // shape and send both spellings (plus `reasoning_details`) on every
        // delta; this is Bifrost's representative chunk for
        // DeepSeek-V4.1-Flash. A serde alias would reject the second key as a
        // duplicate field and fail the stream; the text must come through
        // exactly once.
        let bifrost = serde_json::json!({
            "content": "",
            "reasoning": "We",
            "reasoning_details": [{ "index": 0, "type": "reasoning.text", "text": "We" }],
            "reasoning_content": "We"
        });
        assert_eq!(thinking_deltas(bifrost), ["We"]);

        // Precedence: the canonical key wins when both carry text.
        assert_eq!(
            thinking_deltas(
                serde_json::json!({ "reasoning_content": "canon", "reasoning": "alias" })
            ),
            ["canon"]
        );
        // A null canonical key defers to the alias, in either key order.
        assert_eq!(
            thinking_deltas(serde_json::json!({ "reasoning_content": null, "reasoning": "alias" })),
            ["alias"]
        );
        assert_eq!(
            thinking_deltas(serde_json::json!({ "reasoning": "alias", "reasoning_content": null })),
            ["alias"]
        );
        // Both null: no reasoning at all.
        assert!(
            thinking_deltas(serde_json::json!({ "reasoning": null, "reasoning_content": null }))
                .is_empty()
        );
    }

    #[test]
    fn test_empty_content_alongside_reasoning_does_not_split_response() {
        // OpenRouter sends `content: ""` alongside every reasoning chunk.
        // The provider mapper may preserve that structural noise; the shared
        // response builder must keep the meaningful reasoning in one part.
        let mut mapper = OpenAiCompatMapper::default();
        let mut builder = ChatResponseBuilder::default();
        let chunks = [
            serde_json::json!({
                "choices": [{ "delta": { "content": "", "reasoning": "First" } }]
            }),
            serde_json::json!({
                "choices": [{ "delta": { "content": "", "reasoning": ", the" } }]
            }),
            serde_json::json!({
                "choices": [{ "delta": { "content": "", "reasoning": " user asked" } }]
            }),
        ];

        for raw in chunks {
            let chunk: ChatCompletionChunk = serde_json::from_value(raw).unwrap();
            for event in mapper.map(chunk).unwrap() {
                builder.apply_stream_event(event);
            }
        }

        let response = builder.build();
        let parts = response.message.content.as_parts();

        assert_eq!(parts.len(), 1);
        assert!(matches!(
            &parts[0],
            ContentPart::Thinking { text, .. } if text == "First, the user asked"
        ));
    }

    #[test]
    fn test_deepseek_assistant_thinking_only_parts_emits_content() {
        // When DeepSeek hits `finish_reason: "length"` mid-thinking (or a
        // stream cuts off after only `reasoning_content` chunks), the response
        // is `Content::Parts(vec![Thinking])`. The converter moves the
        // Thinking into `reasoning_content`, which would leave neither
        // `content` nor `tool_calls`; DeepSeek V4 rejects that with HTTP 400
        // "content or tool_calls must be set".
        let message = Message::model_content(Content::Parts(vec![ContentPart::Thinking {
            text: "...mid-thought before max_tokens cut in".into(),
            signature: None,
        }]));

        let result = to_open_ai_message(&message, profile(true)).unwrap();
        assert_eq!(result.len(), 1);
        let msg = &result[0];
        assert_eq!(msg.role, "assistant");

        // reasoning_content must carry the thinking text.
        assert_eq!(
            msg.reasoning_content.as_deref(),
            Some("...mid-thought before max_tokens cut in")
        );

        // content MUST be present (even if empty) so the OpenAI request body
        // contains either `content` or `tool_calls`. Without this, DeepSeek
        // rejects the request.
        assert!(msg.content.is_some(), "content must be set when there are no tool_calls");
        match msg.content.as_ref().unwrap() {
            OpenAIContent::Text(t) => assert_eq!(t, ""),
            OpenAIContent::List(items) => {
                assert!(items.is_empty() || matches!(&items[0], OpenAIContentItem::Text { .. }))
            }
        }

        assert!(msg.tool_calls.is_none());
    }

    #[test]
    fn test_assistant_thinking_only_parts_valid_for_non_deepseek() {
        // Non-DeepSeek providers don't get reasoning_content, but an assistant
        // message with only Thinking blocks still has to produce a valid OpenAI
        // request — the OpenAI spec requires `content` OR `tool_calls` on every
        // assistant message.
        let message = Message::model_content(Content::Parts(vec![ContentPart::Thinking {
            text: "thought".into(),
            signature: None,
        }]));

        let result = to_open_ai_message(&message, profile(false)).unwrap();
        assert_eq!(result.len(), 1);
        let msg = &result[0];
        assert_eq!(msg.role, "assistant");

        assert!(msg.reasoning_content.is_none());

        assert!(msg.content.is_some(), "content must be set when there are no tool_calls");
        assert!(msg.tool_calls.is_none());
    }

    #[test]
    fn test_cerebras_replay_omits_reasoning_content() {
        let message = Message::model_content(Content::Parts(vec![
            ContentPart::Thinking { text: "private thought".into(), signature: None },
            ContentPart::Text("visible answer".into()),
            ContentPart::ToolUse(ToolUse::new(
                "call_123",
                "read_file",
                serde_json::json!({"path": "/tmp/test.txt"}),
            )),
        ]));
        let cerebras = OpenAiCompatProfile::from_model("cerebras", "gpt-oss-120b");

        let result = to_open_ai_message(&message, cerebras).unwrap();
        let wire = serde_json::to_value(&result[0]).unwrap();

        assert!(wire.get("reasoning_content").is_none());
        assert_eq!(wire["content"][0]["text"], "visible answer");
        assert_eq!(wire["tool_calls"][0]["function"]["name"], "read_file");
    }

    #[test]
    fn test_deepseek_assistant_empty_parts_is_valid_request() {
        // Edge case: an empty `Content::Parts(vec![])` for an assistant role.
        // Without our fix, DeepSeek emits `reasoning_content: ""` but no
        // `content` or `tool_calls`, which is rejected. With the fix, we also
        // attach an empty content string so the message is well-formed.
        let message = Message::model_content(Content::Parts(vec![]));

        let result = to_open_ai_message(&message, profile(true)).unwrap();
        assert_eq!(result.len(), 1);
        let msg = &result[0];
        assert_eq!(msg.role, "assistant");
        assert_eq!(msg.reasoning_content.as_deref(), Some(""));
        assert!(msg.content.is_some(), "content must be set when there are no tool_calls");
        assert!(msg.tool_calls.is_none());

        // User-role empty parts should NOT get an empty-content fallback —
        // the existing semantics for empty user messages must be preserved.
        let user_msg = Message::user(Content::Parts(vec![]));
        let result_user = to_open_ai_message(&user_msg, profile(true)).unwrap();
        assert!(result_user[0].content.is_none());
        assert!(result_user[0].reasoning_content.is_none());
    }
}
