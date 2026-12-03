// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Consumer side of streaming: assemble a [`ChatResponse`] from the shared
//! [`StreamEvent`] vocabulary, either incrementally (`ChatResponseBuilder`)
//! or by draining a whole stream ([`collect`]). `stream_driver` is the
//! producer side (raw wire events -> `StreamEvent`).

use std::collections::BTreeMap;

use anyhow::Result;
use futures_util::{Stream, StreamExt};

use crate::error::LlmError;
use crate::types::{
    ChatResponse, Content, ContentPart, Message, Role, StopReason, StreamEvent, Usage,
};

/// The response collected so far and how collection ended.
pub struct CollectedResponse {
    /// Everything collected before the stream ended.
    pub response: ChatResponse,
    /// The error that ended the stream early, if one did.
    pub error: Option<LlmError>,
    /// True exactly when a `MessageStop` event was observed.
    pub completed: bool,
}

impl CollectedResponse {
    /// The whole response or an error, discarding any partial. A stream that
    /// ends without its `MessageStop` is a truncated response, not a complete
    /// one, even from a client that skips the shared driver's premature-close
    /// error.
    pub fn into_result(self) -> Result<ChatResponse, LlmError> {
        match self.error {
            Some(error) => Err(error),
            None if !self.completed => {
                Err(LlmError::unexpected_eof("stream ended before completion"))
            }
            None => Ok(self.response),
        }
    }
}

/// Drain a stream of events, calling `on_event` for each, and return the
/// assembled response, any error, and whether it reached `MessageStop`. A
/// mid-stream error still yields the partial response built so far; the
/// caller keeps it or folds it away with [`CollectedResponse::into_result`].
pub async fn collect<S, F>(mut stream: S, mut on_event: F) -> CollectedResponse
where
    S: Stream<Item = Result<StreamEvent, LlmError>> + Unpin,
    F: FnMut(&StreamEvent),
{
    let mut builder = ChatResponseBuilder::default();
    let mut error = None;
    let mut completed = false;
    while let Some(event) = stream.next().await {
        match event {
            Ok(event) => {
                on_event(&event);
                // `drive_stream` already stops at MessageStop, but external
                // `ChatClient` impls cannot use the crate-private
                // driver: break here too, so a stream that stays open after
                // MessageStop cannot hang the caller.
                completed = matches!(event, StreamEvent::MessageStop { .. });
                builder.apply_stream_event(event);
                if completed {
                    break;
                }
            }
            Err(err) => {
                error = Some(err);
                break;
            }
        }
    }
    CollectedResponse { response: builder.build(), error, completed }
}

/// A model reply under assembly from stream events. Only the model's turn
/// streams, so the role is fixed.
#[derive(Default)]
pub(crate) struct ChatResponseBuilder {
    text_buf: String,
    thinking_buf: String,
    thinking_signature_buf: Option<String>,
    usage: Usage,
    stop_reason: Option<StopReason>,
    parts: Vec<ContentPart>,
    tags: BTreeMap<String, String>,
}

impl ChatResponseBuilder {
    fn push_text_delta(&mut self, delta: impl AsRef<str>) {
        self.flush_thinking_into_parts();
        self.text_buf.push_str(delta.as_ref());
    }

    fn push_thinking_delta(&mut self, thinking: impl AsRef<str>, signature: Option<String>) {
        self.flush_text_into_parts();
        self.thinking_buf.push_str(thinking.as_ref());
        if let Some(signature) = signature {
            self.thinking_signature_buf = Some(signature);
        }
    }

    pub(crate) fn push_content_part(&mut self, part: ContentPart) {
        self.flush();
        self.parts.push(part);
    }

    pub(crate) fn apply_stream_event(&mut self, event: StreamEvent) {
        match event {
            // Empty deltas are structural provider noise, not content-part
            // boundaries. Signature-only thinking still carries metadata.
            StreamEvent::TextDelta(delta) if !delta.is_empty() => {
                self.push_text_delta(delta);
            }
            StreamEvent::ThinkingDelta { thinking, signature }
                if !thinking.is_empty() || signature.is_some() =>
            {
                self.push_thinking_delta(thinking, signature);
            }
            StreamEvent::TextDelta(_)
            | StreamEvent::ThinkingDelta { .. }
            | StreamEvent::PrefillProgress { .. } => {}
            StreamEvent::ContentPart(part) => {
                self.push_content_part(part);
            }
            StreamEvent::ContentStop => {
                self.flush();
            }
            StreamEvent::ToolUse(tool) => {
                self.push_content_part(ContentPart::ToolUse(tool));
            }
            StreamEvent::Tag { name, value } => {
                self.tags.insert(name, value);
            }
            StreamEvent::MessageStop { usage, stop_reason } => {
                self.usage += usage;
                self.stop_reason = stop_reason;
            }
        }
    }

    pub(crate) fn build(mut self) -> ChatResponse {
        self.flush();
        let content = content_from_parts(self.parts);

        ChatResponse {
            message: Message { role: Role::Model, content, tags: self.tags },
            stop_reason: self.stop_reason,
            usage: self.usage,
        }
    }

    fn flush(&mut self) {
        self.flush_text_into_parts();
        self.flush_thinking_into_parts();
    }

    fn flush_text_into_parts(&mut self) {
        if !self.text_buf.is_empty() {
            self.parts.push(ContentPart::Text(std::mem::take(&mut self.text_buf)));
        }
    }

    fn flush_thinking_into_parts(&mut self) {
        if !self.thinking_buf.is_empty() || self.thinking_signature_buf.is_some() {
            self.parts.push(ContentPart::Thinking {
                text: std::mem::take(&mut self.thinking_buf),
                signature: self.thinking_signature_buf.take(),
            });
        }
    }
}

fn content_from_parts(mut parts: Vec<ContentPart>) -> Content {
    if parts.len() == 1 {
        match parts.remove(0) {
            ContentPart::Text(text) => Content::Text(text),
            other => Content::Parts(vec![other]),
        }
    } else {
        Content::Parts(parts)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{Attachment, ToolUse};
    use serde_json::json;

    #[tokio::test]
    async fn into_result_requires_a_terminal_stop() {
        let truncated = futures_util::stream::iter([Ok(StreamEvent::TextDelta("half".into()))]);
        let err = collect(Box::pin(truncated), |_| {}).await.into_result().unwrap_err();
        assert_eq!(err.kind, crate::error::LlmErrorKind::UnexpectedEof);

        let complete = futures_util::stream::iter([
            Ok(StreamEvent::TextDelta("whole".into())),
            Ok(StreamEvent::MessageStop { usage: Usage::default(), stop_reason: None }),
        ]);
        let response = collect(Box::pin(complete), |_| {}).await.into_result().expect("complete");
        assert_eq!(response.message.content.as_text(), "whole");
    }

    #[tokio::test]
    async fn partial_collection_reports_completion_and_preserves_content_and_errors() {
        for (tail, completed, error_message) in [
            (None, false, None),
            (
                Some(Ok(StreamEvent::MessageStop { usage: Usage::default(), stop_reason: None })),
                true,
                None,
            ),
            (Some(Err(LlmError::unexpected_eof("cut off"))), false, Some("cut off")),
        ] {
            let stream = futures_util::stream::iter([Ok(StreamEvent::TextDelta("answer".into()))])
                .chain(futures_util::stream::iter(tail));
            let collected = collect(stream, |_| {}).await;

            assert_eq!(collected.completed, completed);
            assert_eq!(collected.response.message.content.as_text(), "answer");
            assert_eq!(
                collected.error.as_ref().map(|error| error.detail.message.as_str()),
                error_message,
            );
        }
    }

    #[test]
    fn builder_emits_tool_call_and_orders_parts() {
        let mut builder = ChatResponseBuilder::default();

        builder.apply_stream_event(StreamEvent::TextDelta("Hello ".into()));
        builder.apply_stream_event(StreamEvent::TextDelta("world".into()));
        builder.apply_stream_event(StreamEvent::ThinkingDelta {
            thinking: "Thinking about this".into(),
            signature: None,
        });
        builder.apply_stream_event(StreamEvent::ThinkingDelta {
            thinking: String::new(),
            signature: Some("signature".into()),
        });

        let tool = ToolUse::new("tool_1", "search", json!({"q": "rust"}));
        builder.apply_stream_event(StreamEvent::ToolUse(tool));

        builder.apply_stream_event(StreamEvent::TextDelta(" after tool".into()));
        builder.apply_stream_event(StreamEvent::MessageStop {
            usage: Default::default(),
            stop_reason: None,
        });

        let ChatResponse { message: Message { role, content, .. }, .. } = builder.build();

        assert!(matches!(role, Role::Model));
        let parts = content.as_parts();
        assert_eq!(parts.len(), 4);

        match (&parts[0], &parts[1], &parts[2], &parts[3]) {
            (
                ContentPart::Text(a),
                ContentPart::Thinking { text, signature },
                ContentPart::ToolUse(t),
                ContentPart::Text(b),
            ) => {
                assert_eq!(a, "Hello world");
                assert_eq!(text, "Thinking about this");
                assert_eq!(signature, &Some("signature".to_string()));
                assert_eq!(t.name, "search");
                assert_eq!(t.args, json!({"q": "rust"}));
                assert_eq!(b, " after tool");
            }
            _ => panic!("unexpected parts sequence: {parts:?}"),
        }

        let _ = format!("{content}");
    }

    #[test]
    fn content_part_event_preserves_non_text_parts() {
        let mut builder = ChatResponseBuilder::default();
        builder.apply_stream_event(StreamEvent::TextDelta("before".into()));
        builder.apply_stream_event(StreamEvent::ContentPart(ContentPart::Document(
            Attachment::Base64 { media_type: "text/plain".to_string(), data: "Zm9v".to_string() },
        )));

        let response = builder.build();
        let parts = response.message.content.as_parts();

        assert_eq!(parts.len(), 2);
        assert!(matches!(&parts[0], ContentPart::Text(text) if text == "before"));
        assert!(matches!(&parts[1], ContentPart::Document(_)));
    }

    #[tokio::test]
    async fn collect_stops_at_message_stop_without_waiting_for_eof() {
        // An external client's stream may stay open after the terminal
        // event; the collector must stop on its own.
        let events = vec![
            Ok(StreamEvent::TextDelta("hi".to_string())),
            Ok(StreamEvent::MessageStop {
                usage: Usage { output_tokens: 7, ..Default::default() },
                stop_reason: Some(StopReason::EndTurn),
            }),
        ];
        let stream = futures_util::stream::iter(events)
            .chain(futures_util::stream::pending::<Result<StreamEvent, LlmError>>());

        let CollectedResponse { response, error, completed } =
            tokio::time::timeout(std::time::Duration::from_secs(1), collect(stream, |_| {}))
                .await
                .expect("collector waited for EOF instead of stopping at MessageStop");

        assert!(error.is_none());
        assert!(completed);
        assert_eq!(response.stop_reason, Some(StopReason::EndTurn));
        assert_eq!(response.usage.output_tokens, 7);
        let parts = response.message.content.as_parts();
        assert!(matches!(&parts[0], ContentPart::Text(text) if text == "hi"));
    }

    #[test]
    fn builder_ignores_empty_deltas_without_splitting_parts() {
        // OpenRouter emits empty text alongside reasoning; Qwen emits empty
        // reasoning alongside answer text. Neither placeholder may split the
        // meaningful stream into separate final content parts.
        let mut builder = ChatResponseBuilder::default();
        builder.apply_stream_event(StreamEvent::ThinkingDelta {
            thinking: "real".into(),
            signature: None,
        });
        builder.apply_stream_event(StreamEvent::TextDelta(String::new()));
        builder.apply_stream_event(StreamEvent::ThinkingDelta {
            thinking: " thought".into(),
            signature: None,
        });
        builder.apply_stream_event(StreamEvent::TextDelta("Hello".into()));
        builder.apply_stream_event(StreamEvent::ThinkingDelta {
            thinking: String::new(),
            signature: None,
        });
        builder.apply_stream_event(StreamEvent::TextDelta(" world".into()));

        let response = builder.build();
        let parts = response.message.content.as_parts();

        assert_eq!(parts.len(), 2);
        assert!(matches!(&parts[0], ContentPart::Thinking { text, .. } if text == "real thought"));
        assert!(matches!(&parts[1], ContentPart::Text(text) if text == "Hello world"));
    }
}
