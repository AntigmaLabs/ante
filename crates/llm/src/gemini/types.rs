// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use crate::types::{Effort, ModelSpec};
use serde::{Deserialize, Serialize};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct ListModelsResponse {
    #[serde(default)]
    pub(in crate::gemini) models: Vec<GeminiModel>,
}

/// <https://ai.google.dev/api/models#Model>
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct GeminiModel {
    #[serde(default)]
    name: String,
    #[serde(default)]
    base_model_id: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    input_token_limit: Option<u32>,
    #[serde(default)]
    output_token_limit: Option<u32>,
    #[serde(default)]
    thinking: Option<bool>,
}

impl From<GeminiModel> for ModelSpec {
    fn from(model: GeminiModel) -> Self {
        // Gemini generation calls expect the base model ID (e.g. "gemini-2.0-flash").
        // The ListModels resource name can be "models/gemini-1.5-flash-001".
        let id = model
            .base_model_id
            .clone()
            .unwrap_or_else(|| model.name.trim_start_matches("models/").to_string());

        ModelSpec {
            id,
            description: model.description,
            max_tokens: model.output_token_limit,
            context_limit: model.input_token_limit,
            effort: Some(if model.thinking.unwrap_or(false) {
                Effort::Medium
            } else {
                Effort::Min
            }),
            support_vision: Some(true),
            ..Default::default()
        }
    }
}

/// Gemini request structure
#[derive(Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct GeminiRequest {
    pub(in crate::gemini) contents: Vec<GeminiContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) system_instruction: Option<GeminiContent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) generation_config: Option<GenerationConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) tools: Option<Vec<GeminiTool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) tool_config: Option<GeminiToolConfig>,
}

/// Mirrors the Gemini `ToolConfig` message — currently only carries
/// `functionCallingConfig`. See <https://ai.google.dev/api/caching#ToolConfig>.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct GeminiToolConfig {
    pub(in crate::gemini) function_calling_config: FunctionCallingConfig,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct FunctionCallingConfig {
    pub(in crate::gemini) mode: FunctionCallingMode,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) allowed_function_names: Option<Vec<String>>,
}

/// Gemini `FunctionCallingConfig.Mode`. See
/// <https://ai.google.dev/api/caching#FunctionCallingConfig>.
#[derive(Debug, Serialize, Clone, Copy, PartialEq, Eq)]
pub(in crate::gemini) enum FunctionCallingMode {
    /// Model is constrained to always emit a function call.
    #[serde(rename = "ANY")]
    Any,
    /// Model is prohibited from emitting any function call.
    #[serde(rename = "NONE")]
    None,
    /// Model picks freely between text and function calls.
    #[serde(rename = "AUTO")]
    Auto,
}
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub(in crate::gemini) struct GeminiContent {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) role: Option<String>,
    #[serde(default)]
    pub(in crate::gemini) parts: Vec<GeminiPart>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct GeminiPart {
    #[serde(default, skip_serializing_if = "is_false")]
    pub(in crate::gemini) thought: bool,

    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) thought_signature: Option<String>,

    #[serde(flatten, skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) data: Option<GeminiPartData>,
}

#[allow(clippy::trivially_copy_pass_by_ref)]
fn is_false(value: &bool) -> bool {
    !*value
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(untagged)]
pub(in crate::gemini) enum GeminiPartData {
    Text {
        text: String,
    },
    InlineData {
        #[serde(rename = "inlineData")]
        inline_data: Blob,
    },
    FunctionCall {
        #[serde(rename = "functionCall")]
        function_call: FunctionCall,
    },
    FunctionResponse {
        #[serde(rename = "functionResponse")]
        function_response: FunctionResponse,
    },
    FileData {
        #[serde(rename = "fileData")]
        file_data: FileData,
    },
}

impl GeminiPart {
    /// A plain (non-thought, unsigned) part carrying `data`.
    fn with_data(data: GeminiPartData) -> Self {
        Self { thought: false, thought_signature: None, data: Some(data) }
    }

    pub(in crate::gemini) fn text(text: impl Into<String>) -> Self {
        Self::with_data(GeminiPartData::Text { text: text.into() })
    }

    pub(in crate::gemini) fn thought(
        text: impl Into<String>,
        thought_signature: Option<String>,
    ) -> Self {
        Self { thought: true, thought_signature, ..Self::text(text) }
    }

    pub(in crate::gemini) fn inline_data(inline_data: Blob) -> Self {
        Self::with_data(GeminiPartData::InlineData { inline_data })
    }

    pub(in crate::gemini) fn file_data(file_data: FileData) -> Self {
        Self::with_data(GeminiPartData::FileData { file_data })
    }

    pub(in crate::gemini) fn function_call(
        function_call: FunctionCall,
        thought_signature: Option<String>,
    ) -> Self {
        Self {
            thought_signature,
            ..Self::with_data(GeminiPartData::FunctionCall { function_call })
        }
    }

    pub(in crate::gemini) fn function_response(function_response: FunctionResponse) -> Self {
        Self::with_data(GeminiPartData::FunctionResponse { function_response })
    }

    pub(in crate::gemini) fn text_value(&self) -> Option<&str> {
        match self.data.as_ref()? {
            GeminiPartData::Text { text } => Some(text),
            _ => None,
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct Blob {
    pub(in crate::gemini) mime_type: String,
    pub(in crate::gemini) data: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct FileData {
    pub(in crate::gemini) mime_type: String,
    pub(in crate::gemini) file_uri: String,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct FunctionCall {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) id: Option<String>,
    pub(in crate::gemini) name: String,
    pub(in crate::gemini) args: serde_json::Value,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub(in crate::gemini) struct FunctionResponse {
    /// The id of the call this answers.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) id: Option<String>,
    pub(in crate::gemini) name: String,
    pub(in crate::gemini) response: serde_json::Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) parts: Option<Vec<FunctionResponsePart>>,
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct FunctionResponsePart {
    pub(in crate::gemini) inline_data: Blob,
}

/// Carries no sampling parameters: Gemini 3.6 and later ignore `temperature`,
/// `topP` and `topK`.
#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct GenerationConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) max_output_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) stop_sequences: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) thinking_config: Option<ThinkingConfig>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct ThinkingConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) include_thoughts: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(in crate::gemini) thinking_level: Option<ThinkingLevel>,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub(in crate::gemini) enum ThinkingLevel {
    #[serde(rename = "MINIMAL")]
    Minimal,
    #[serde(rename = "LOW")]
    Low,
    #[serde(rename = "MEDIUM")]
    Medium,
    #[serde(rename = "HIGH")]
    High,
    #[serde(rename = "XHIGH")]
    XHigh,
}

#[derive(Debug, Serialize, Clone)]
#[serde(untagged)]
pub(in crate::gemini) enum GeminiTool {
    #[serde(rename_all = "camelCase")]
    FunctionDeclarations { function_declarations: Vec<FunctionDeclaration> },
    GoogleSearch {
        #[serde(rename = "google_search")]
        google_search: GoogleSearch,
    },
}
impl GeminiTool {
    pub(in crate::gemini) fn function_declarations(
        function_declarations: Vec<FunctionDeclaration>,
    ) -> Self {
        Self::FunctionDeclarations { function_declarations }
    }
    pub(in crate::gemini) fn google_search() -> Self {
        Self::GoogleSearch { google_search: GoogleSearch::default() }
    }
}

#[derive(Debug, Serialize, Clone, Default)]
pub(in crate::gemini) struct GoogleSearch {}

#[derive(Debug, Serialize, Clone)]
pub(in crate::gemini) struct FunctionDeclaration {
    pub(in crate::gemini) name: String,
    pub(in crate::gemini) description: String,
    pub(in crate::gemini) parameters: serde_json::Value,
}

/// A complete generateContent response: what web search reads. Chat
/// responses arrive as a stream and are never decoded in this shape.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct GeminiResponse {
    #[serde(default)]
    pub(in crate::gemini) candidates: Vec<Candidate>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct Candidate {
    /// Omitted when the candidate was blocked before producing any part.
    #[serde(default)]
    pub(in crate::gemini) content: GeminiContent,
    #[serde(default)]
    pub(in crate::gemini) finish_reason: Option<String>,
    #[serde(default)]
    pub(in crate::gemini) grounding_metadata: Option<GroundingMetadata>,
}

/// <https://ai.google.dev/api/generate-content#groundingmetadata>
#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct GroundingMetadata {
    #[serde(default)]
    pub(in crate::gemini) grounding_chunks: Vec<GroundingChunk>,
    #[serde(default)]
    pub(in crate::gemini) grounding_supports: Vec<GroundingSupport>,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct GroundingChunk {
    #[serde(default)]
    pub(in crate::gemini) web: Option<GroundingWeb>,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct GroundingWeb {
    pub(in crate::gemini) uri: String,
    #[serde(default)]
    pub(in crate::gemini) title: String,
}

#[derive(Debug, Deserialize, Default, Clone)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct GroundingSupport {
    #[serde(default)]
    pub(in crate::gemini) grounding_chunk_indices: Vec<usize>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct UsageMetadata {
    #[serde(default)]
    pub(in crate::gemini) prompt_token_count: u32,
    #[serde(default)]
    pub(in crate::gemini) candidates_token_count: u32,
    /// Tokens served from Gemini context cache (explicit or implicit).
    /// Present only when caching is active; omitted otherwise (maps to `None`).
    #[serde(default)]
    pub(in crate::gemini) cached_content_token_count: Option<u32>,
    /// Thinking tokens on reasoning models, reported separately —
    /// `candidatesTokenCount` does not include them.
    #[serde(default)]
    pub(in crate::gemini) thoughts_token_count: Option<u32>,
}

/// Streaming response chunk
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct GeminiStreamChunk {
    #[serde(default)]
    pub(in crate::gemini) candidates: Vec<Candidate>,
    /// Usage metadata present on the final chunk.
    #[serde(default)]
    pub(in crate::gemini) usage_metadata: Option<UsageMetadata>,
    #[serde(default)]
    pub(in crate::gemini) prompt_feedback: Option<PromptFeedback>,
}

/// <https://ai.google.dev/api/generate-content#PromptFeedback>
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(in crate::gemini) struct PromptFeedback {
    /// Set when the prompt itself was blocked; no candidates follow.
    #[serde(default)]
    pub(in crate::gemini) block_reason: Option<String>,
}
