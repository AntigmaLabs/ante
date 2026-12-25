// Copyright 2026 Antigma Labs, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::path::PathBuf;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Deserializer, Serialize};

use crate::id::Id;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventMsg {
    pub timestamp: DateTime<Utc>,
    pub id: Id,
    pub event: Evt,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent: Option<Id>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpMsg {
    pub op: Op,
    pub id: Id,
}

/// `op` stamped with a fresh op id.
pub fn op_msg(op: Op) -> OpMsg {
    OpMsg { op, id: Id::op() }
}

/// `event` stamped with a fresh event id and the current time, correlated
/// to the op it answers (`parent`), if any.
pub fn event_msg(event: Evt, parent: Option<Id>) -> EventMsg {
    EventMsg { timestamp: Utc::now(), id: Id::evt(), event, parent }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub enum Op {
    /// Start a session from the request, replacing any running one; a start
    /// that fails leaves the running session as it was. The new
    /// conversation is empty unless the request asks for a rollover. There
    /// is no restart op: for `/clear`, a client re-sends the request it
    /// kept (optionally `patched`).
    StartSession(SessionRequest),
    UpdateSession(SessionUpdate),
    Interrupt,
    /// Stop one running subagent of the current turn. `id` is the one its
    /// `TaskStart` gave.
    StopAgent {
        id: Id,
    },
    UserInput(String),
    ShellInput(String),
    Steer(String),
    ApprovalResponse {
        turn_id: Id,
        responses: Vec<ToolDecision>,
    },
    /// Resolve the active turn's pending question pause
    /// ([`TurnPauseReason::Question`]). `turn_id` must be the paused turn and
    /// `tool_use_id` must echo the pause's; stale or mismatched responses are
    /// dropped.
    QuestionResponse {
        turn_id: Id,
        tool_use_id: String,
        reply: QuestionReply,
    },
    SlashCommand {
        name: String,
        args: String,
    },
    /// Continue a saved conversation from its persisted snapshot, system
    /// instructions included. Everything the snapshot does not pin resolves
    /// from the host's current defaults, as for a fresh session.
    /// `unattended` and `terminal` have the meaning they have on
    /// `SessionRequest`; absent means false.
    ResumeSession {
        session_id: Id,
        #[serde(default)]
        unattended: bool,
        #[serde(default)]
        terminal: bool,
        /// Tool selection for this resume, with the same precedence as
        /// `SessionRequest::tools`; absent uses current settings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tools: Option<Vec<String>>,
        /// Tools added to the base set for this resume.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        include_tools: Option<Vec<String>>,
        /// Tools removed for this resume; wins over base and included tools.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        exclude_tools: Option<Vec<String>>,
        /// A credential to pin for this resume, with the meaning of
        /// `SessionRequest::credential`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        credential: Option<String>,
        /// The permission mode for this resume, with the meaning of
        /// `SessionRequest::permission_mode`; absent uses current settings.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        permission_mode: Option<PermissionMode>,
        /// The step cap for this resume, with the meaning of
        /// `SessionRequest::max_steps_per_turn`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        max_steps_per_turn: Option<usize>,
    },
    /// Manually trigger conversation compaction on the active session.
    /// `instructions` optionally steer the replacement summary — what to
    /// emphasize or preserve. Ignored when the reduction needs no summary.
    Compact {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        instructions: Option<String>,
    },
    /// Request a per-category breakdown of the active session's context-window
    /// occupancy. Answered with [`Evt::ContextReport`].
    ContextReport,
    /// Rewind the active session's conversation — model context and visible
    /// history — to just before input `to`; that input and everything after
    /// it are gone. `to` is a turn id as [`Evt::TurnStart`] reports it: for
    /// a user's input, the id of the op that submitted it. Answered with
    /// [`Evt::SessionRewound`]. Refused with an [`Evt::Error`], changing
    /// nothing, while a turn runs or is queued, a goal is set, or
    /// background jobs run, or when `to` cannot be restored: a turn from
    /// before the session was resumed, or one whose earlier conversation a
    /// compaction or provider switch has since rewritten. Starts no work
    /// and undoes nothing outside the conversation.
    RewindSession {
        to: Id,
    },
    /// Fork the active session's conversation into a new saved session: the
    /// conversation at input `at`, as [`Op::RewindSession`] to it would leave
    /// it, or the current conversation when `at` is absent. The active
    /// session must be idle and is left unchanged; the new session is not
    /// started. Answered with [`Evt::SessionForked`], or with an
    /// [`Evt::Error`] that creates nothing.
    ForkSession {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<Id>,
    },
    /// Set, clear, or report a goal-driven execution loop on the active
    /// session. A set goal keeps the session working — re-running turns and
    /// judging the condition after each one — until it is met, judged
    /// unreachable, or cleared.
    Goal(GoalCommand),
    /// Request a "thinking phrase" prediction for the in-progress draft,
    /// outside the conversation. Answered with [`Evt::Ambient`]; `req_id`
    /// lets the client discard a result a newer request superseded.
    AmbientPhrase {
        draft: String,
        req_id: u64,
    },
    /// Request a next-prompt suggestion for input ghost text, outside the
    /// conversation. The client supplies the last exchange and a monotonic
    /// `req_id` to drop stale results. Answered with [`Evt::Ambient`].
    AmbientSuggestion {
        recent_user: String,
        recent_agent: String,
        req_id: u64,
    },
    Shutdown,
}

/// A `/goal` sub-command carried by [`Op::Goal`].
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub enum GoalCommand {
    /// Set (or replace) the active goal condition.
    Set(String),
    /// Clear the active goal, stopping the loop.
    Clear,
    /// Report the current goal status.
    Status,
}

/// Which ambient feature produced an [`Evt::Ambient`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum AmbientKind {
    /// Predicted phrase for the in-progress draft, shown in the status spinner.
    ThinkingPhrase,
    /// Suggested next prompt from the conversation so far, shown as input ghost text.
    PromptSuggestion,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum Evt {
    SessionStart(Box<SessionInfo>),
    SessionUpdated(Box<SessionInfo>),
    ExtensionRefreshed(Box<ExtensionRefreshed>),
    /// The session ended; `usage` is its final accounting.
    SessionEnd {
        session_id: Id,
        reason: SessionEndReason,
        usage: Usage,
    },
    UserInput(String),
    /// A command the user ran in the session's shell. `output` holds exactly
    /// what it wrote to stdout and stderr, in the order written. Anything
    /// else about the run follows on the same parent: a note, such as a
    /// command that is still running, as `Info`, and a command that never
    /// started as `Error`.
    ShellOutput {
        command: String,
        #[serde(default)]
        output: String,
        exit_code: Option<i32>,
    },
    AgentMessage(String),
    Thinking(String),
    MessageDelta(String),
    ThinkingDelta(String),
    Info(Notice),
    Error(Notice),
    ToolStart(ToolUse),
    ToolUpdate(ToolUpdate),
    ToolEnd(ToolEnd),
    /// A Bash job that outlived its call, or a subagent, started.
    /// `id` names it until its `TaskEnd`. `tool_use_id` is the call that
    /// started it.
    TaskStart {
        id: Id,
        tool_use_id: String,
    },
    /// It ended. `status` is how its call ends, or would have ended had it
    /// waited.
    TaskEnd {
        id: Id,
        status: ToolEndStatus,
    },
    CompactStart,
    /// Compaction finished. A present `summary` is the text that replaced
    /// the compacted history and carries forward as the session's context.
    /// `None` means no history replacement was committed. A session started
    /// by a rollover opens with one whose `summary` is the handoff it starts
    /// from.
    CompactEnd {
        #[serde(default)]
        summary: Option<String>,
    },
    TurnStart {
        turn_id: Id,
    },
    TurnPause {
        turn_id: Id,
        reason: TurnPauseReason,
    },
    /// The turn resumed after a `TurnPause` (e.g. the approval was answered
    /// or a steer arrived). Closes the pause bracket so clients never have to
    /// infer resumption from the next tool event.
    TurnResume {
        turn_id: Id,
    },
    TurnEnd {
        turn_id: Id,
        status: TurnEndStatus,
        /// Steps the turn took before it ended: one per model call.
        #[serde(default)]
        steps: usize,
    },
    /// A turn step with no output yet, such as the model reading a long
    /// prompt: `message` names it, `percent` (0–100) is how far along it is
    /// when known. Each one replaces the last; 100, the turn's next message,
    /// thinking or tool event, or `TurnEnd` ends the step. Never replayed on
    /// resume.
    Progress {
        message: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        percent: Option<u8>,
    },
    UsageUpdate {
        usage: Usage,
        /// Context-window occupancy for the root session. `None` carries no
        /// context update, including for subagent usage or an unverified model
        /// limit. Clients retain the last snapshot until the session or model changes.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        context: Option<ContextWindow>,
    },
    /// Answer to [`Op::ContextReport`]: a per-category breakdown of the
    /// session's context-window occupancy at the time of the request.
    ContextReport(ContextBreakdown),
    /// Answer to [`Op::RewindSession`]: the session's conversation, and the
    /// history a resume of it replays, now stand as they did just before
    /// input `to`. Never part of a resume replay.
    SessionRewound {
        to: Id,
    },
    /// Answer to [`Op::ForkSession`]: session `session_id` was forked from
    /// session `forked_from`: from its conversation at input `at`, or from
    /// its current conversation when absent. It is saved, not started;
    /// resuming it switches to it.
    SessionForked {
        forked_from: Id,
        session_id: Id,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        at: Option<Id>,
    },
    /// An ephemeral hint outside the conversation (see [`AmbientKind`]),
    /// never persisted. `req_id` echoes the request's so clients can drop
    /// superseded results.
    Ambient {
        kind: AmbientKind,
        req_id: u64,
        text: String,
    },
    Goodbye,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TurnPauseReason {
    Approval {
        tools: Vec<ToolUse>,
        message: String,
    },
    /// The model asked the user structured questions via the tool call
    /// identified by `tool_use_id`. Unlike `Approval`, this pause may coexist
    /// with sibling tools still running: `ToolStart`/`ToolEnd` events can
    /// arrive while it is pending. Each question's first option is the
    /// model's recommendation; clients resolve the pause with
    /// [`Op::QuestionResponse`], and no option is ever chosen on the user's
    /// behalf. Clients must clear question UI on both `TurnResume` and
    /// `TurnEnd`: a cancelled turn may end without a resume.
    Question {
        tool_use_id: String,
        questions: Vec<QuestionSpec>,
    },
}

/// One question in a [`TurnPauseReason::Question`] pause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionSpec {
    /// Short label for this question, suitable for a chip or tab.
    pub header: String,
    /// The full question text.
    pub question: String,
    /// Whether the user may select more than one option.
    #[serde(default)]
    pub multi_select: bool,
    /// The offered choices. A free-text "Other" affordance is the client's
    /// to add; it is never part of this list.
    pub options: Vec<QuestionOption>,
}

/// One selectable option of a [`QuestionSpec`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionOption {
    pub label: String,
    /// What choosing this option means.
    pub description: String,
    /// Optional preview content (e.g. a code snippet or mockup) clients may
    /// render alongside the option.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview: Option<String>,
}

/// One question's answer in [`Op::QuestionResponse`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QuestionAnswer {
    /// Selected option labels. Multi-select answers carry one entry per
    /// selected option; empty when the user only typed free text.
    pub selected: Vec<String>,
    /// Free text the user typed: a note attached to the selection, or —
    /// when `selected` is empty — the answer itself.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// What the user did with a [`TurnPauseReason::Question`] pause.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum QuestionReply {
    /// One entry per question, in question order. An entry with nothing
    /// selected and no note leaves that question unanswered.
    Answered(Vec<QuestionAnswer>),
    /// The prompt was closed without answers.
    Dismissed,
    /// The user wants to talk before choosing. `message` carries their words
    /// when the client collected any; absent, the model is expected to ask
    /// what they want to clarify.
    Discuss {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionEndReason {
    /// The session was replaced by a new or resumed session.
    Replaced,
    /// The connection is closing: the client sent `Shutdown` or went away.
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum TurnEndStatus {
    Completed,
    Interrupted {
        #[serde(skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
    },
    /// The turn failed. `kind` is the LLM error kind, absent for a non-LLM
    /// error. Notably `"oauth"` means the provider's sign-in is missing,
    /// expired, or revoked, and only re-authenticating can recover; clients
    /// may offer their sign-in flow for the session's provider. For a
    /// classified LLM failure `headline` reads as that kind, e.g. "rate
    /// limited", and `details` carry the cause, e.g. ["HTTP 400 Bad
    /// Request", "<server-provided message>"].
    Error(Notice),
}

/// Something reported outside the conversation: one line, with any child
/// lines under it. A bare string is also read, as a notice with that
/// `headline` alone.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(from = "NoticeForm")]
pub struct Notice {
    /// Stable machine-readable name of what is reported, for a client to act
    /// on. Absent when the notice is only for reading.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    /// One-line summary.
    pub headline: String,
    /// Lines shown as children of the headline. May be empty.
    pub details: Vec<String>,
}

/// The two forms a [`Notice`] is read from.
#[derive(Deserialize)]
#[serde(untagged)]
enum NoticeForm {
    Headline(String),
    Whole {
        kind: Option<String>,
        headline: String,
        #[serde(default)]
        details: Vec<String>,
    },
}

impl From<NoticeForm> for Notice {
    fn from(form: NoticeForm) -> Self {
        match form {
            NoticeForm::Headline(headline) => headline.into(),
            NoticeForm::Whole { kind, headline, details } => Self { kind, headline, details },
        }
    }
}

impl From<String> for Notice {
    fn from(headline: String) -> Self {
        Self { headline, ..Self::default() }
    }
}

impl From<&str> for Notice {
    fn from(headline: &str) -> Self {
        headline.to_string().into()
    }
}

/// The notice as plain text: the headline, then one indented line per detail.
impl std::fmt::Display for Notice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.headline)?;
        self.details.iter().try_for_each(|detail| write!(f, "\n  - {detail}"))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolUpdate {
    pub tool_use_id: String,
    pub seq: u64,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ToolEndStatus {
    Completed,
    Cancelled,
    Denied,
    Failed,
}

impl ToolEndStatus {
    /// Whether this terminal status represents an error result. Mirrors the
    /// LLM-facing `ToolResult::is_error`: anything but a clean completion
    /// (failure, denial, cancellation) is an error.
    pub fn is_error(self) -> bool {
        !matches!(self, ToolEndStatus::Completed)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolEnd {
    pub tool_use_id: String,
    /// Tool name, including when execution never started. Empty in older events.
    #[serde(default)]
    pub tool_name: String,
    pub status: ToolEndStatus,
    pub result_json: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewDecision {
    Accept,
    Deny,
    AcceptForSession,
    /// Approve and persist an allow rule to settings.json so the same call is
    /// auto-approved across future sessions ("always allow").
    AcceptAlways,
}

/// A decision for one requested tool call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolDecision {
    pub tool_use_id: String,
    pub decision: ReviewDecision,
    /// Optional user feedback returned to the agent with a denial.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SkillMetadata {
    pub name: String,
    pub description: Option<String>,
    pub scope: Scope,
    pub argument_hint: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentMetadata {
    pub name: String,
    pub description: String,
    pub scope: Scope,
}

/// The resolved provider and the credential in use.
/// The endpoint includes environment overrides. Model lists are published by
/// `ante catalog`; unknown fields are ignored.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ProviderSpec {
    #[serde(alias = "name")]
    pub id: String,
    pub display_name: String,
    pub base_url: String,
    /// The credential requests are sent with as of this announcement, as a
    /// qualified reference such as `oauth:antix/work`, never a token: the
    /// session's explicit choice when it has one, else the one configured
    /// precedence resolves to. Absent when the provider needs none or none
    /// is available.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

/// The `credential` value that asks for configured precedence: no explicit
/// choice, and no remembered one.
pub const CREDENTIAL_AUTO: &str = "auto";

/// The model a session runs on.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelInfo {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    /// The effort in use; absent when none is sent to the provider.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

/// A model requested for a session.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelUpdate {
    pub id: String,
    /// Absent uses the user's saved effort for the model, else the catalog's
    /// default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
}

/// A session's announced state: its identity and mutable settings
/// (`SessionStart`, `SessionUpdated`) plus the capabilities it was equipped
/// with, which are fixed for the session's lifetime.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionInfo {
    pub model: ModelInfo,
    pub provider: ProviderSpec,
    pub session_id: Id,
    pub cwd: PathBuf,
    pub permission_mode: PermissionMode,
    /// The skills the user can invoke in this session. Empty when absent.
    #[serde(default)]
    pub skills: Vec<SkillMetadata>,
    /// The subagents this session can delegate to. Empty when absent.
    #[serde(default)]
    pub subagents: Vec<SubagentMetadata>,
    /// The session's title, when one is set: a short display name, chosen by
    /// the user (or the client), or written automatically for an attended
    /// session they left unnamed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Set when the session was forked from another (see
    /// [`Op::ForkSession`]): the session it was forked from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub forked_from: Option<Id>,
    /// Set when the session was started by a rollover (see
    /// [`SessionRequest::rollover`]): the session it continues.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rolled_from: Option<Id>,
}

/// Partial update to a live session's mutable state. Each field is optional so
/// a caller patches only what changed; absent fields are left untouched.
/// Catalog-dependent fields are resolved before the update takes effect.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SessionUpdate {
    /// Provider change, taking effect on the next turn: the conversation
    /// continues on the named catalog provider, keeping the session id,
    /// messages, title and permission state. `model` then names a model on that
    /// provider; absent, the provider's default. Naming the current provider is
    /// not a switch. Refused whole, answered with `Error` instead of
    /// `SessionUpdated`, for an unknown provider id or for another provider
    /// while a turn is in flight; never re-routed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Pin a qualified credential reference on the resulting provider for this
    /// session. Refused if it is outside that provider's pool, unavailable, or
    /// a turn is running. [`CREDENTIAL_AUTO`] drops the choice instead. Absent
    /// keeps the current provider's choice; another provider starts from the
    /// choice the user's settings remember for it while that is usable, else
    /// from configured precedence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    /// Model change, taking effect on the next turn. Resolved on the
    /// session's provider — the one `provider` names when both are set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<ModelUpdate>,
    /// Permission mode change, taking effect on the next turn without
    /// aborting an in-flight one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    /// Rename the session. The text is trimmed; an empty (or whitespace-only)
    /// text clears the title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
}

/// The session's MCP servers and their tools, sent for `session_id` as the
/// servers come online. `skills` and `subagents` repeat the lists the
/// session's `SessionStart` announced.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtensionRefreshed {
    pub session_id: Id,
    pub skills: Vec<SkillMetadata>,
    pub subagents: Vec<SubagentMetadata>,
    #[serde(default)]
    pub mcp_servers: Vec<McpServerInfo>,
}

/// One configured MCP server. A local server is described by `command` and
/// `args`; a remote one by `url`, with `command` empty. `tools` is empty for a
/// server that failed to connect or exposed nothing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: String,
    pub command: String,
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    pub tools: Vec<McpToolInfo>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolInfo {
    pub name: String,
    pub qualified_name: String,
    pub description: String,
    pub parameters: Vec<McpToolParam>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct McpToolParam {
    pub name: String,
    pub param_type: String,
    pub required: bool,
    pub description: String,
}

/// Detail level of built-in tool descriptions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PromptLevel {
    Full,
    #[serde(alias = "min")]
    Short,
}

/// The requested session configuration — the payload of [`Op::StartSession`].
/// A set field is pinned and wins over every default. An unset field means
/// the host's current default (the user's settings, else built-in), never
/// "leave unchanged".
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct SessionRequest {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    /// Pin a qualified credential reference on the session's provider from
    /// its first request, under the rules of `SessionUpdate::credential`: the
    /// start is refused if it is outside that provider's pool or unavailable,
    /// and [`CREDENTIAL_AUTO`] asks for configured precedence. Absent uses the
    /// choice the user's settings remember for the provider while that is
    /// usable, else configured precedence.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub permission_mode: Option<PermissionMode>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append_system_prompt: Option<String>,
    /// Exactly these tools, replacing the default tool set as the base.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
    /// Tools added on top of the base set (`tools`, or the default set).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_tools: Option<Vec<String>>,
    /// Tools removed from the session; wins over `tools` and `include_tools`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_tools: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enable_auto_memory: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompt_level: Option<PromptLevel>,
    /// When true, the session loads no skills: none are discovered,
    /// advertised, or invocable.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub no_skills: Option<bool>,
    /// Skills added to the default set; names match exactly. Does not enable
    /// skill loading when disabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub include_skills: Option<Vec<String>>,
    /// Skills removed from the session; names match exactly. Wins over
    /// `include_skills`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exclude_skills: Option<Vec<String>>,
    /// Whether the session writes a transcript and a resumable snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub save_session: Option<bool>,
    /// Whether no one can answer an approval prompt for this session. When
    /// true, a tool call that would pause the turn for approval is denied
    /// instead of pausing. Absent means false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unattended: Option<bool>,
    /// Whether the client shows replies as Markdown in a terminal. The model
    /// is told so. Not saved: a resume says it again. Absent means false, and
    /// the model is told nothing about the display.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal: Option<bool>,
    /// The most steps one turn may take, as [`Evt::TurnEnd`] counts them. A
    /// turn that needs more ends with [`TurnEndStatus::Error`]. Absent means
    /// the built-in cap.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_steps_per_turn: Option<usize>,
    /// A title for the session (see `SessionUpdate::title` for the rules).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Continue the running session in this one. The running session writes
    /// a handoff of its conversation and ends; this session starts from the
    /// handoff alone and names that session as its
    /// [`SessionInfo::rolled_from`]. Refused with an [`Evt::Error`] that
    /// leaves the running session as it was when there is none, it is not
    /// idle, it has background jobs running, or the handoff cannot be
    /// written.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rollover: Option<Rollover>,
}

/// Asks [`Op::StartSession`] for a rollover. `instructions` optionally steer
/// the handoff, as they steer the summary of [`Op::Compact`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rollover {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub instructions: Option<String>,
}

impl SessionRequest {
    /// Fold `patch` onto `self`, field by field: a set field in the patch
    /// wins, an unset one keeps `self`'s value. The exception is `rollover`,
    /// which only the patch can ask for: a kept request never rolls over
    /// again.
    pub fn patched(self, patch: SessionRequest) -> SessionRequest {
        // No `..` rest: a new field fails to compile here until its fold
        // rule is decided.
        let SessionRequest {
            model,
            provider,
            credential,
            permission_mode,
            system_prompt,
            append_system_prompt,
            tools,
            include_tools,
            exclude_tools,
            cwd,
            effort,
            enable_auto_memory,
            prompt_level,
            no_skills,
            include_skills,
            exclude_skills,
            save_session,
            unattended,
            terminal,
            max_steps_per_turn,
            title,
            rollover,
        } = patch;
        SessionRequest {
            model: model.or(self.model),
            provider: provider.or(self.provider),
            credential: credential.or(self.credential),
            permission_mode: permission_mode.or(self.permission_mode),
            system_prompt: system_prompt.or(self.system_prompt),
            append_system_prompt: append_system_prompt.or(self.append_system_prompt),
            tools: tools.or(self.tools),
            include_tools: include_tools.or(self.include_tools),
            exclude_tools: exclude_tools.or(self.exclude_tools),
            cwd: cwd.or(self.cwd),
            effort: effort.or(self.effort),
            enable_auto_memory: enable_auto_memory.or(self.enable_auto_memory),
            prompt_level: prompt_level.or(self.prompt_level),
            no_skills: no_skills.or(self.no_skills),
            include_skills: include_skills.or(self.include_skills),
            exclude_skills: exclude_skills.or(self.exclude_skills),
            save_session: save_session.or(self.save_session),
            unattended: unattended.or(self.unattended),
            terminal: terminal.or(self.terminal),
            max_steps_per_turn: max_steps_per_turn.or(self.max_steps_per_turn),
            title: title.or(self.title),
            rollover,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MalformedToolArgs {
    /// Exact argument text emitted by the model for the undecodable call.
    pub raw: String,
    /// Decode diagnostic. This must not contain the raw argument text.
    pub error: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolUse {
    pub id: String,
    pub name: String,
    pub args: serde_json::Value,
    /// Present when the model's raw call could not be decoded into an
    /// executable call. Such a call never runs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub malformed_args: Option<MalformedToolArgs>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub signature: Option<String>,
}

impl ToolUse {
    /// A well-formed call: decoded `args`, no malformed metadata, no signature.
    pub fn new(id: impl Into<String>, name: impl Into<String>, args: serde_json::Value) -> Self {
        Self { id: id.into(), name: name.into(), args, malformed_args: None, signature: None }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ModelSpec {
    #[serde(alias = "name")]
    pub id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub display_name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_limit: Option<u32>,
    /// Occupancy in tokens at which auto-compact starts. The default, and
    /// the ceiling, is a fixed share of `context_limit`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub compact_at: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub effort: Option<Effort>,
    /// The effort levels this model supports when configured in the user catalog.
    /// When absent, the provider's built-in model profile supplies the ladder;
    /// an empty list means that the model takes no effort setting.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub supported_efforts: Option<Vec<Effort>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub support_vision: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub weight_class: Option<WeightClass>,
}

/// Requested output/reasoning effort for model turns, on an ordinal scale.
///
/// `min` is the lowest effort the model supports — thinking is disabled where
/// the model allows that; models with always-on reasoning clamp to their
/// lowest level. Providers that expose fewer levels round a requested effort
/// down to the nearest supported one. Ordered `Min < Low < ... < Max`.
#[derive(Debug, Clone, Serialize, Deserialize, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "lowercase")]
pub enum Effort {
    Min,
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl Effort {
    /// All levels in ascending order.
    pub const ALL: [Effort; 6] =
        [Effort::Min, Effort::Low, Effort::Medium, Effort::High, Effort::XHigh, Effort::Max];

    /// The wire token for this level (`"min"`, `"low"`, ..., `"max"`).
    pub fn as_str(self) -> &'static str {
        match self {
            Effort::Min => "min",
            Effort::Low => "low",
            Effort::Medium => "medium",
            Effort::High => "high",
            Effort::XHigh => "xhigh",
            Effort::Max => "max",
        }
    }
}

impl std::fmt::Display for Effort {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

impl std::str::FromStr for Effort {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Effort::ALL.into_iter().find(|e| e.as_str() == s).ok_or_else(|| {
            format!("unknown effort `{s}` (expected min, low, medium, high, xhigh, max)")
        })
    }
}

/// Size/cost class of a model, set once per model in the catalog: roughly
/// how large, slow and costly it is to run, independent of the per-request
/// [`Effort`] and of `context_limit`. Ordered
/// `Feather < Light < Cruiser < Heavy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum WeightClass {
    /// Smallest, fastest, cheapest (Haiku- / GPT-Luna- / Gemini-Flash-Lite-class).
    Feather,
    /// Everyday workhorse (Sonnet- / GPT-Terra- / Gemini-Hydrogen-class).
    Light,
    /// Large (Opus- / GPT-Sol- / Gemini-Neon-class).
    Cruiser,
    /// Largest and costliest, the flagship (Fable- / GPT-Astra- /
    /// Gemini-Carbon-class).
    Heavy,
}

impl<'de> Deserialize<'de> for WeightClass {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        match value.to_ascii_lowercase().as_str() {
            "feather" => Ok(Self::Feather),
            "light" => Ok(Self::Light),
            "cruiser" => Ok(Self::Cruiser),
            "heavy" => Ok(Self::Heavy),
            _ => Err(serde::de::Error::custom(format!(
                "unknown weight class `{value}`, expected one of `feather`, `light`, `cruiser`, `heavy`"
            ))),
        }
    }
}

/// Token usage for one model response.
///
/// For every provider, `input_tokens` is the full, cache-inclusive prompt
/// size: `cache_read_tokens` and `cache_write_tokens` are subsets of it
/// (the latter absent for providers that do not report cache writes). So
/// [`Usage::total`] (`input + output`) is the context-window occupancy.
///
/// The cache buckets bill at their own rates, so subtract them before
/// applying the input rate:
/// `cost = (input - cache_read - cache_write)·p_in
///        + cache_read·p_cache_read + cache_write·p_cache_write
///        + output·p_out`.
#[derive(Debug, Clone, Deserialize, Serialize, Default, Copy)]
#[serde(default)]
pub struct Usage {
    /// Full prompt tokens, cache-inclusive (a superset of the two cache fields).
    pub input_tokens: u32,
    /// Generated output (completion) tokens.
    pub output_tokens: u32,
    /// Subset of `input_tokens` served from the prompt cache (cheaper rate).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u32>,
    /// Subset of `input_tokens` written into the prompt cache (surcharge rate).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u32>,
}

/// Context-window occupancy snapshot for the root session. Raw measurements
/// only: percentages are for clients to derive.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub struct ContextWindow {
    /// Tokens currently occupying the window (cache-inclusive input + output of
    /// the most recent response).
    pub used_tokens: u32,
    /// Raw model context limit (e.g. 200_000).
    pub limit_tokens: u32,
}

/// Per-category breakdown of context-window occupancy.
///
/// `used_tokens` is anchored on the provider-reported occupancy once the
/// session has seen a model response; before that it is estimated. The
/// per-category fields are estimates that normally sum to `used_tokens`, but
/// estimation error can make them disagree slightly — clients should clamp
/// rather than assume an exact identity.
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct ContextBreakdown {
    /// System prompt, excluding the skills and memory sections counted below.
    pub system_prompt_tokens: u32,
    /// Built-in tool schemas.
    pub system_tools_tokens: u32,
    /// MCP tool schemas.
    pub mcp_tools_tokens: u32,
    /// Memory content: project/user instruction files and the auto-memory prompt.
    pub memory_tokens: u32,
    /// The available-skills listing.
    pub skills_tokens: u32,
    /// Conversation messages: everything not attributed to a category above.
    pub messages_tokens: u32,
    /// Total context-window occupancy.
    pub used_tokens: u32,
    /// Model context limit. `None` when unverified, so clients never render a
    /// confidently-wrong percentage.
    pub limit_tokens: Option<u32>,
    /// Tokens reserved at the top of the window; auto-compaction triggers once
    /// occupancy grows into this reserve.
    pub compact_buffer_tokens: u32,
}

impl Usage {
    pub fn new(input_tokens: u32, output_tokens: u32) -> Self {
        Self { input_tokens, output_tokens, cache_read_tokens: None, cache_write_tokens: None }
    }

    /// Context-window occupancy: the full (cache-inclusive) prompt plus output.
    pub fn total(&self) -> u32 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

impl std::ops::Add<Usage> for Usage {
    type Output = Usage;

    fn add(self, other: Usage) -> Usage {
        Usage {
            input_tokens: self.input_tokens.saturating_add(other.input_tokens),
            output_tokens: self.output_tokens.saturating_add(other.output_tokens),
            cache_read_tokens: add_optional_u32(self.cache_read_tokens, other.cache_read_tokens),
            cache_write_tokens: add_optional_u32(self.cache_write_tokens, other.cache_write_tokens),
        }
    }
}

fn add_optional_u32(a: Option<u32>, b: Option<u32>) -> Option<u32> {
    match (a, b) {
        (None, None) => None,
        _ => Some(a.unwrap_or(0).saturating_add(b.unwrap_or(0))),
    }
}

impl std::ops::AddAssign<Usage> for Usage {
    fn add_assign(&mut self, other: Usage) {
        *self = *self + other;
    }
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, Default, Eq, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    /// Honor user rules; an unmatched call asks unless it is provably safe.
    Strict,
    /// Honor user rules; an unmatched call runs unless it is provably
    /// dangerous (a deliberately narrow classification).
    #[default]
    Auto,
    /// Bypass all permission checks, including user deny rules.
    Yolo,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[serde(rename_all = "kebab-case")]
pub enum Scope {
    Project,
    User,
    System,
}

#[cfg(test)]
mod tests {
    use super::{
        ContextBreakdown, Effort, Evt, Id, ModelInfo, ModelSpec, Notice, Op, PermissionMode,
        PromptLevel, ProviderSpec, QuestionAnswer, QuestionOption, QuestionReply, QuestionSpec,
        ReviewDecision, Rollover, SessionInfo, SessionRequest, ToolDecision, ToolEnd,
        ToolEndStatus, ToolUse, TurnEndStatus, TurnPauseReason, Usage, WeightClass,
    };
    use std::path::PathBuf;

    fn model_spec(name: &str) -> ModelSpec {
        ModelSpec { id: name.to_string(), ..Default::default() }
    }

    #[test]
    fn tool_use_without_malformed_args_remains_backward_compatible() {
        let tool_use: ToolUse = serde_json::from_value(serde_json::json!({
            "id": "call-1",
            "name": "Read",
            "args": { "file_path": "README.md" }
        }))
        .unwrap();

        assert!(tool_use.malformed_args.is_none());
        let encoded = serde_json::to_value(tool_use).unwrap();
        assert!(encoded.get("malformed_args").is_none());
    }

    #[test]
    fn tool_end_without_name_remains_backward_compatible() {
        let legacy = serde_json::json!({
            "tool_use_id": "call-1",
            "status": "Denied",
            "result_json": "Tool call denied by policy and was not executed."
        });
        let mut end: ToolEnd = serde_json::from_value(legacy.clone()).unwrap();
        assert!(end.tool_name.is_empty());
        assert_eq!(end.status, ToolEndStatus::Denied);

        end.tool_name = "Bash".to_string();
        let mut expected = legacy;
        expected["tool_name"] = serde_json::json!("Bash");
        assert_eq!(serde_json::to_value(end).unwrap(), expected);
    }

    #[test]
    fn task_events_name_the_task_by_its_own_id() {
        let id = Id::new("proc");
        for (event, json) in [
            (
                Evt::TaskStart { id, tool_use_id: "bash-1".to_string() },
                serde_json::json!({ "TaskStart": { "id": id, "tool_use_id": "bash-1" } }),
            ),
            (
                Evt::TaskEnd { id, status: ToolEndStatus::Failed },
                serde_json::json!({ "TaskEnd": { "id": id, "status": "Failed" } }),
            ),
        ] {
            assert_eq!(serde_json::to_value(event).unwrap(), json);
            let event: Evt = serde_json::from_value(json.clone()).unwrap();
            assert_eq!(serde_json::to_value(event).unwrap(), json);
        }
    }

    #[test]
    fn a_notice_is_read_from_a_bare_string_or_in_full() {
        // A bare string reads as the headline; an absent `kind` is not written.
        let bare: Evt = serde_json::from_str(r#"{"Info":"settings reloaded"}"#).unwrap();
        assert!(matches!(&bare, Evt::Info(notice) if *notice == "settings reloaded".into()));
        assert_eq!(
            serde_json::to_string(&bare).unwrap(),
            r#"{"Info":{"headline":"settings reloaded","details":[]}}"#
        );

        let whole = r#"{"Error":{"kind":"mcp_failed","headline":"MCP: 0 of 1 servers connected","details":["probe: not found"]}}"#;
        let notice = Notice {
            kind: Some("mcp_failed".to_string()),
            headline: "MCP: 0 of 1 servers connected".to_string(),
            details: vec!["probe: not found".to_string()],
        };
        let event: Evt = serde_json::from_str(whole).unwrap();
        assert!(matches!(&event, Evt::Error(read) if *read == notice));
        assert_eq!(serde_json::to_string(&event).unwrap(), whole);
        // A failed turn carries the same object.
        let status: TurnEndStatus = serde_json::from_str(whole).unwrap();
        assert!(matches!(&status, TurnEndStatus::Error(read) if *read == notice));
        assert_eq!(serde_json::to_string(&status).unwrap(), whole);
        assert_eq!(notice.to_string(), "MCP: 0 of 1 servers connected\n  - probe: not found");

        let short: Notice = serde_json::from_str(r#"{"headline":"only this"}"#).unwrap();
        assert_eq!(short, "only this".into());
    }

    #[test]
    fn turn_end_steps_default_for_older_events() {
        let event =
            Evt::TurnEnd { turn_id: Id::new("turn"), status: TurnEndStatus::Completed, steps: 3 };
        let mut json = serde_json::to_value(&event).unwrap();
        json["TurnEnd"].as_object_mut().unwrap().remove("steps");
        let old: Evt = serde_json::from_value(json).unwrap();

        assert!(matches!(old, Evt::TurnEnd { steps: 0, .. }));

        let json = serde_json::to_value(event).unwrap();
        assert_eq!(json["TurnEnd"]["steps"], 3);
    }

    #[test]
    fn effort_serializes_as_lowercase_tokens() {
        let mut spec = model_spec("m");
        spec.effort = Some(Effort::XHigh);
        let json = serde_json::to_value(&spec).unwrap();
        assert_eq!(json["effort"], "xhigh");

        // None is skipped, not emitted as null.
        let json_none = serde_json::to_value(model_spec("m")).unwrap();
        assert!(json_none.get("effort").is_none());

        // Every level round-trips through its wire token.
        for level in Effort::ALL {
            let parsed: ModelSpec =
                serde_json::from_value(serde_json::json!({"id": "m", "effort": level.as_str()}))
                    .unwrap();
            assert_eq!(parsed.effort, Some(level), "round-trip {level}");
        }
    }

    #[test]
    fn skill_filters_are_optional_on_the_wire_and_preserve_empty_overrides() {
        let absent: SessionRequest = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!(absent.include_skills, None);
        assert_eq!(absent.exclude_skills, None);
        let encoded = serde_json::to_value(absent).unwrap();
        assert!(encoded.get("include_skills").is_none());
        assert!(encoded.get("exclude_skills").is_none());

        let json = serde_json::json!({"include_skills": ["Review"], "exclude_skills": []});
        let parsed: SessionRequest = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(parsed.include_skills, Some(vec!["Review".to_string()]));
        assert_eq!(parsed.exclude_skills, Some(Vec::new()));
        assert_eq!(serde_json::to_value(parsed).unwrap(), json);
    }

    fn pinned_request() -> SessionRequest {
        SessionRequest {
            model: Some("base-model".to_string()),
            provider: Some("anthropic".to_string()),
            credential: Some("oauth:anthropic/work".to_string()),
            permission_mode: Some(PermissionMode::Strict),
            system_prompt: Some("base prompt".to_string()),
            cwd: Some(PathBuf::from("/base")),
            effort: Some(Effort::Medium),
            enable_auto_memory: Some(true),
            prompt_level: Some(PromptLevel::Short),
            no_skills: Some(true),
            include_skills: Some(vec!["review".to_string()]),
            exclude_skills: Some(vec!["noisy".to_string()]),
            save_session: Some(true),
            unattended: Some(true),
            terminal: Some(true),
            max_steps_per_turn: Some(50),
            title: Some("pinned title".to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn patched_overwrites_only_the_patch_set_fields() {
        let patched = pinned_request().patched(SessionRequest {
            model: Some("new-model".to_string()),
            permission_mode: Some(PermissionMode::Yolo),
            enable_auto_memory: Some(false),
            prompt_level: Some(PromptLevel::Full),
            include_skills: Some(Vec::new()),
            ..Default::default()
        });
        // Overwritten by the patch:
        assert_eq!(patched.model.as_deref(), Some("new-model"));
        assert_eq!(patched.permission_mode, Some(PermissionMode::Yolo));
        assert_eq!(patched.enable_auto_memory, Some(false));
        assert_eq!(patched.prompt_level, Some(PromptLevel::Full));
        assert_eq!(patched.include_skills, Some(Vec::new()));
        // Untouched (patch unset == keep):
        assert_eq!(patched.provider.as_deref(), Some("anthropic"));
        assert_eq!(patched.credential.as_deref(), Some("oauth:anthropic/work"));
        assert_eq!(patched.system_prompt.as_deref(), Some("base prompt"));
        assert_eq!(patched.effort, Some(Effort::Medium));
        assert_eq!(patched.save_session, Some(true));
        assert_eq!(patched.unattended, Some(true));
        assert_eq!(patched.terminal, Some(true));
        assert_eq!(patched.max_steps_per_turn, Some(50));
        assert_eq!(patched.title.as_deref(), Some("pinned title"));
        assert_eq!(patched.exclude_skills, Some(vec!["noisy".to_string()]));
    }

    #[test]
    fn rewind_names_its_input_as_to() {
        let to = Id::op();
        let json = serde_json::to_value(Op::RewindSession { to }).unwrap();
        assert_eq!(json, serde_json::json!({ "RewindSession": { "to": to } }));
        let op: Op = serde_json::from_value(json).unwrap();
        assert!(matches!(op, Op::RewindSession { to: decoded } if decoded == to));

        let json = serde_json::to_value(Evt::SessionRewound { to }).unwrap();
        assert_eq!(json, serde_json::json!({ "SessionRewound": { "to": to } }));
    }

    #[test]
    fn fork_at_is_optional_on_the_wire() {
        let whole: Op = serde_json::from_value(serde_json::json!({ "ForkSession": {} })).unwrap();
        assert!(matches!(whole, Op::ForkSession { at: None }));

        let at = Id::op();
        let json = serde_json::to_value(Op::ForkSession { at: Some(at) }).unwrap();
        assert_eq!(json, serde_json::json!({ "ForkSession": { "at": at } }));
        let op: Op = serde_json::from_value(json).unwrap();
        assert!(matches!(op, Op::ForkSession { at: Some(decoded) } if decoded == at));

        let (forked_from, session_id) = (Id::ses(), Id::ses());
        let forked = Evt::SessionForked { forked_from, session_id, at: None };
        assert_eq!(
            serde_json::to_value(forked).unwrap(),
            serde_json::json!({
                "SessionForked": { "forked_from": forked_from, "session_id": session_id }
            })
        );
    }

    #[test]
    fn forked_from_is_optional_on_the_wire() {
        let source = Id::ses();
        let info = SessionInfo { forked_from: Some(source), ..Default::default() };
        let mut json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["forked_from"], serde_json::json!(source));
        let decoded: SessionInfo = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(decoded.forked_from, Some(source));

        // A payload written before the field existed reads as not forked.
        json.as_object_mut().unwrap().remove("forked_from");
        let plain: SessionInfo = serde_json::from_value(json).unwrap();
        assert_eq!(plain.forked_from, None);
        assert!(serde_json::to_value(&plain).unwrap().get("forked_from").is_none());
    }

    // A rollover rides optional fields: a request that asks for none and a
    // session that was not rolled over serialize as they did before.
    #[test]
    fn a_rollover_is_optional_on_the_wire() {
        let plain = serde_json::to_value(SessionRequest::default()).unwrap();
        assert!(plain.get("rollover").is_none());
        let decoded: SessionRequest = serde_json::from_value(plain).unwrap();
        assert_eq!(decoded.rollover, None);

        let rollover = Rollover { instructions: Some("keep the open bugs".to_string()) };
        let asked = SessionRequest { rollover: Some(rollover.clone()), ..Default::default() };
        let json = serde_json::to_value(&asked).unwrap();
        assert_eq!(json["rollover"], serde_json::json!({ "instructions": "keep the open bugs" }));
        let decoded: SessionRequest = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.rollover, Some(rollover));
        let bare: SessionRequest =
            serde_json::from_value(serde_json::json!({ "rollover": {} })).unwrap();
        assert_eq!(bare.rollover, Some(Rollover::default()));

        let source = Id::ses();
        let info = SessionInfo { rolled_from: Some(source), ..Default::default() };
        let mut json = serde_json::to_value(&info).unwrap();
        assert_eq!(json["rolled_from"], serde_json::json!(source));
        json.as_object_mut().unwrap().remove("rolled_from");
        let plain: SessionInfo = serde_json::from_value(json).unwrap();
        assert_eq!(plain.rolled_from, None);
        assert!(serde_json::to_value(&plain).unwrap().get("rolled_from").is_none());
    }

    // Only the patch asks for a rollover: the request a client keeps and
    // sends again starts an empty conversation.
    #[test]
    fn a_kept_request_never_rolls_over_again() {
        let kept = SessionRequest { rollover: Some(Rollover::default()), ..pinned_request() };
        assert_eq!(kept.clone().patched(SessionRequest::default()).rollover, None);
        let again = SessionRequest { rollover: Some(Rollover::default()), ..Default::default() };
        assert_eq!(kept.patched(again).rollover, Some(Rollover::default()));
    }

    #[test]
    fn unattended_and_terminal_are_optional_on_the_wire() {
        // A request without the fields, and a resume op written before they
        // existed, both read as attended and not in a terminal.
        let request: SessionRequest = serde_json::from_value(serde_json::json!({})).unwrap();
        assert_eq!((request.unattended, request.terminal), (None, None));

        let op = Op::ResumeSession {
            session_id: Id::new("ses"),
            unattended: true,
            terminal: true,
            tools: None,
            include_tools: None,
            exclude_tools: None,
            credential: None,
            permission_mode: None,
            max_steps_per_turn: None,
        };
        let mut json = serde_json::to_value(&op).unwrap();
        let fields = json["ResumeSession"].as_object_mut().unwrap();
        fields.remove("unattended");
        fields.remove("terminal");
        let decoded: Op = serde_json::from_value(json).unwrap();
        assert!(matches!(
            decoded,
            Op::ResumeSession {
                unattended: false,
                terminal: false,
                tools: None,
                include_tools: None,
                exclude_tools: None,
                credential: None,
                permission_mode: None,
                ..
            }
        ));
    }

    #[test]
    fn resume_tool_filters_roundtrip_including_an_empty_base() {
        for tools in [None, Some(vec![]), Some(vec!["Read".to_string()])] {
            let op = Op::ResumeSession {
                session_id: Id::ses(),
                unattended: true,
                terminal: false,
                tools: tools.clone(),
                include_tools: Some(vec!["Bash".to_string()]),
                exclude_tools: Some(vec!["Agent".to_string()]),
                credential: Some("oauth:anthropic/work".to_string()),
                permission_mode: Some(PermissionMode::Strict),
                max_steps_per_turn: Some(50),
            };
            let json = serde_json::to_value(&op).unwrap();
            assert_eq!(json["ResumeSession"].get("tools").is_none(), tools.is_none());
            assert_eq!(json["ResumeSession"]["credential"], "oauth:anthropic/work");
            assert_eq!(json["ResumeSession"]["permission_mode"], "strict");
            assert_eq!(json["ResumeSession"]["max_steps_per_turn"], 50);
            let decoded: Op = serde_json::from_value(json).unwrap();
            let Op::ResumeSession {
                tools: decoded_tools,
                include_tools,
                exclude_tools,
                permission_mode,
                ..
            } = decoded
            else {
                panic!("expected ResumeSession");
            };
            assert_eq!(permission_mode, Some(PermissionMode::Strict));
            assert_eq!(decoded_tools, tools);
            assert_eq!(include_tools, Some(vec!["Bash".to_string()]));
            assert_eq!(exclude_tools, Some(vec!["Agent".to_string()]));
        }
    }

    #[test]
    fn session_initialized_title_is_optional_on_the_wire() {
        let mut payload = SessionInfo {
            provider: provider_spec("p"),
            session_id: Id::new("ses"),
            cwd: PathBuf::from("/tmp"),
            ..Default::default()
        };

        let json = serde_json::to_value(&payload).unwrap();
        assert!(json.get("title").is_none(), "an unset title is omitted: {json}");
        let decoded: SessionInfo = serde_json::from_value(json).unwrap();
        assert_eq!(decoded.title, None);

        payload.title = Some("fix".to_string());
        let json = serde_json::to_value(&payload).unwrap();
        assert_eq!(json["title"], "fix");
    }

    #[test]
    fn weight_class_serializes_lowercase_and_is_omitted_when_none() {
        let mut spec = model_spec("m");
        spec.weight_class = Some(WeightClass::Heavy);
        let json = serde_json::to_value(&spec).unwrap();
        assert_eq!(json["weight_class"], "heavy");

        // None is skipped, not emitted as null.
        let json_none = serde_json::to_value(model_spec("m")).unwrap();
        assert!(json_none.get("weight_class").is_none());

        // Round-trips from the lowercase wire form.
        let parsed: ModelSpec =
            serde_json::from_value(serde_json::json!({"id": "m", "weight_class": "feather"}))
                .unwrap();
        assert_eq!(parsed.weight_class, Some(WeightClass::Feather));
    }

    #[test]
    fn weight_class_deserializes_case_insensitively() {
        for (value, expected) in [
            ("Feather", WeightClass::Feather),
            ("LIGHT", WeightClass::Light),
            ("Cruiser", WeightClass::Cruiser),
            ("hEaVy", WeightClass::Heavy),
        ] {
            let parsed: ModelSpec =
                serde_json::from_value(serde_json::json!({"id": "m", "weight_class": value}))
                    .unwrap();
            assert_eq!(parsed.weight_class, Some(expected));
        }
    }

    fn provider_spec(name: &str) -> ProviderSpec {
        ProviderSpec {
            id: name.to_string(),
            display_name: name.to_string(),
            base_url: format!("https://api.{name}.test/v1"),
            ..Default::default()
        }
    }

    #[test]
    fn session_model_reads_a_full_catalog_entry() {
        // Logs saved before the model was trimmed announce the whole entry.
        let model: ModelInfo = serde_json::from_value(serde_json::json!({
            "id": "m",
            "display_name": "M",
            "context_limit": 1000,
            "effort": "high",
            "weight_class": "cruiser",
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(model).unwrap(),
            serde_json::json!({"id": "m", "display_name": "M", "effort": "high"})
        );
    }

    #[test]
    fn provider_credential_is_optional_on_the_wire() {
        let mut info = SessionInfo { provider: provider_spec("antix"), ..Default::default() };
        info.provider.credential = Some("oauth:antix/work".into());

        let mut json = serde_json::to_value(&info).unwrap();
        assert!(json.get("credentials").is_none());
        assert!(json["provider"].get("credentials").is_none());
        assert_eq!(json["provider"]["credential"], "oauth:antix/work");
        let decoded: SessionInfo = serde_json::from_value(json.clone()).unwrap();
        assert_eq!(decoded.provider.credential, info.provider.credential);

        json["provider"].as_object_mut().unwrap().remove("credential");
        let decoded: SessionInfo = serde_json::from_value(json).unwrap();
        assert!(decoded.provider.credential.is_none());
        assert!(serde_json::to_value(decoded).unwrap()["provider"].get("credential").is_none());
    }

    #[test]
    fn progress_omits_an_unknown_percent_on_the_wire() {
        let known = Evt::Progress { message: "Reading prompt".into(), percent: Some(42) };
        let json = serde_json::to_string(&known).unwrap();
        assert_eq!(json, r#"{"Progress":{"message":"Reading prompt","percent":42}}"#);

        let unknown = Evt::Progress { message: "Reading prompt".into(), percent: None };
        let json = serde_json::to_string(&unknown).unwrap();
        assert_eq!(json, r#"{"Progress":{"message":"Reading prompt"}}"#);
        assert!(matches!(
            serde_json::from_str::<Evt>(&json).unwrap(),
            Evt::Progress { percent: None, .. }
        ));
    }

    #[test]
    fn compact_events_serde_roundtrip() {
        let compact_start =
            serde_json::to_string(&Evt::CompactStart).expect("serialize CompactStart");
        let compact_end =
            serde_json::to_string(&Evt::CompactEnd { summary: Some("the summary".to_string()) })
                .expect("serialize CompactEnd");

        assert_eq!(compact_start, "\"CompactStart\"");
        assert_eq!(compact_end, r#"{"CompactEnd":{"summary":"the summary"}}"#);

        assert!(matches!(
            serde_json::from_str::<Evt>(&compact_start).expect("deserialize CompactStart"),
            Evt::CompactStart
        ));
        assert!(matches!(
            serde_json::from_str::<Evt>(&compact_end).expect("deserialize CompactEnd"),
            Evt::CompactEnd { summary: Some(s) } if s == "the summary"
        ));
        assert!(matches!(
            serde_json::from_str::<Evt>(r#"{"CompactEnd":{}}"#)
                .expect("deserialize CompactEnd without summary"),
            Evt::CompactEnd { summary: None }
        ));
    }

    #[test]
    fn compact_op_serde_roundtrip() {
        let plain = serde_json::to_string(&Op::Compact { instructions: None })
            .expect("serialize bare Compact");
        assert_eq!(plain, r#"{"Compact":{}}"#);
        assert!(matches!(
            serde_json::from_str::<Op>(&plain).expect("deserialize bare Compact"),
            Op::Compact { instructions: None }
        ));

        let steered =
            serde_json::to_string(&Op::Compact { instructions: Some("keep dates".to_string()) })
                .expect("serialize steered Compact");
        assert_eq!(steered, r#"{"Compact":{"instructions":"keep dates"}}"#);
        assert!(matches!(
            serde_json::from_str::<Op>(&steered).expect("deserialize steered Compact"),
            Op::Compact { instructions: Some(text) } if text == "keep dates"
        ));
    }

    #[test]
    fn approval_response_uses_named_tool_decisions() {
        let turn_id = Id::new("turn");
        let op = Op::ApprovalResponse {
            turn_id,
            responses: vec![ToolDecision {
                tool_use_id: "call-1".to_string(),
                decision: ReviewDecision::Deny,
                message: Some("use the read-only endpoint".to_string()),
            }],
        };

        let json = serde_json::to_value(&op).expect("serialize ApprovalResponse");
        assert_eq!(
            json["ApprovalResponse"]["responses"],
            serde_json::json!([{
                "tool_use_id": "call-1",
                "decision": "Deny",
                "message": "use the read-only endpoint"
            }])
        );

        let decoded = serde_json::from_value::<Op>(json).expect("deserialize ApprovalResponse");
        assert!(matches!(
            decoded,
            Op::ApprovalResponse { turn_id: id, responses }
                if id == turn_id
                    && responses == vec![ToolDecision {
                        tool_use_id: "call-1".to_string(),
                        decision: ReviewDecision::Deny,
                        message: Some("use the read-only endpoint".to_string()),
                    }]
        ));
    }

    #[test]
    fn context_report_serde_roundtrip() {
        let breakdown = ContextBreakdown {
            system_prompt_tokens: 1200,
            system_tools_tokens: 3400,
            mcp_tools_tokens: 0,
            memory_tokens: 800,
            skills_tokens: 150,
            messages_tokens: 42_000,
            used_tokens: 47_550,
            limit_tokens: Some(200_000),
            compact_buffer_tokens: 20_000,
        };
        let json = serde_json::to_value(Evt::ContextReport(breakdown)).expect("serialize");
        assert_eq!(
            json,
            serde_json::json!({
                "ContextReport": {
                    "system_prompt_tokens": 1200,
                    "system_tools_tokens": 3400,
                    "mcp_tools_tokens": 0,
                    "memory_tokens": 800,
                    "skills_tokens": 150,
                    "messages_tokens": 42000,
                    "used_tokens": 47550,
                    "limit_tokens": 200000,
                    "compact_buffer_tokens": 20000
                }
            })
        );
        let decoded = serde_json::from_value::<Evt>(json).expect("deserialize");
        assert!(matches!(decoded, Evt::ContextReport(b) if b == breakdown));

        // Fields absent on the wire (older daemons) fall back to defaults.
        let sparse: ContextBreakdown =
            serde_json::from_value(serde_json::json!({"used_tokens": 10})).unwrap();
        assert_eq!(sparse.used_tokens, 10);
        assert_eq!(sparse.limit_tokens, None);

        let op = serde_json::to_value(Op::ContextReport).expect("serialize op");
        assert_eq!(op, serde_json::json!("ContextReport"));
        assert!(matches!(serde_json::from_value::<Op>(op).unwrap(), Op::ContextReport));
    }

    #[test]
    fn question_pause_serde_roundtrip() {
        let turn_id = Id::new("op");
        let pause = Evt::TurnPause {
            turn_id,
            reason: TurnPauseReason::Question {
                tool_use_id: "toolu_1".to_string(),
                questions: vec![QuestionSpec {
                    header: "Auth method".to_string(),
                    question: "Which auth method should we use?".to_string(),
                    multi_select: false,
                    options: vec![
                        QuestionOption {
                            label: "JWT (Recommended)".to_string(),
                            description: "Stateless tokens".to_string(),
                            preview: None,
                        },
                        QuestionOption {
                            label: "Sessions".to_string(),
                            description: "Server-side sessions".to_string(),
                            preview: Some("fn login() {}".to_string()),
                        },
                    ],
                }],
            },
        };

        let json = serde_json::to_value(&pause).expect("serialize question pause");
        // `multi_select` defaults and `preview: None` is skipped, not null.
        let spec = &json["TurnPause"]["reason"]["Question"]["questions"][0];
        assert!(spec["options"][0].get("preview").is_none());
        assert_eq!(spec["options"][1]["preview"], "fn login() {}");

        let decoded: Evt = serde_json::from_value(json).expect("deserialize question pause");
        let Evt::TurnPause { reason: TurnPauseReason::Question { tool_use_id, questions }, .. } =
            decoded
        else {
            panic!("expected Question pause");
        };
        assert_eq!(tool_use_id, "toolu_1");
        assert_eq!(questions.len(), 1);
        assert!(!questions[0].multi_select);

        // A spec without `multi_select` on the wire still decodes.
        let sparse: QuestionSpec = serde_json::from_value(serde_json::json!({
            "header": "Scope",
            "question": "How broad?",
            "options": [],
        }))
        .unwrap();
        assert!(!sparse.multi_select);
    }

    #[test]
    fn question_response_serde_roundtrip() {
        let turn_id = Id::new("op");
        let op = Op::QuestionResponse {
            turn_id,
            tool_use_id: "toolu_1".to_string(),
            reply: QuestionReply::Answered(vec![QuestionAnswer {
                selected: vec!["JWT".to_string(), "Sessions".to_string()],
                note: None,
            }]),
        };
        let json = serde_json::to_string(&op).expect("serialize QuestionResponse");
        let decoded: Op = serde_json::from_str(&json).expect("deserialize QuestionResponse");
        assert!(matches!(
            decoded,
            Op::QuestionResponse { tool_use_id, reply: QuestionReply::Answered(answers), .. }
                if tool_use_id == "toolu_1" && answers[0].selected.len() == 2
        ));

        // A skip is the bare variant; a discussion request without words is
        // an empty object, so `message` is never null on the wire.
        for (reply, expected) in [
            (QuestionReply::Dismissed, serde_json::json!("Dismissed")),
            (QuestionReply::Discuss { message: None }, serde_json::json!({ "Discuss": {} })),
            (
                QuestionReply::Discuss { message: Some("later".to_string()) },
                serde_json::json!({ "Discuss": { "message": "later" } }),
            ),
        ] {
            let json = serde_json::to_value(&reply).expect("serialize reply");
            assert_eq!(json, expected);
            let decoded: QuestionReply = serde_json::from_value(json).expect("deserialize reply");
            assert_eq!(decoded, reply);
        }
    }

    #[test]
    fn usage_adds_cache_fields_without_overflowing() {
        let mut usage = Usage {
            input_tokens: 10,
            output_tokens: 20,
            cache_read_tokens: Some(3),
            cache_write_tokens: None,
        };
        usage += Usage {
            input_tokens: 5,
            output_tokens: 6,
            cache_read_tokens: Some(4),
            cache_write_tokens: Some(8),
        };

        assert_eq!(usage.input_tokens, 15);
        assert_eq!(usage.output_tokens, 26);
        assert_eq!(usage.total(), 41);
        assert_eq!(usage.cache_read_tokens, Some(7));
        assert_eq!(usage.cache_write_tokens, Some(8));
    }
}
