//! # agent_spi
//!
//! Ring 1 service-provider interfaces, open [`AgentProfileId`] identity, protocol value types,
//! and [`EffectScope`]-bound [`AgentRegistry`] for Wu's composable agent runtime.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

use std::{
    collections::BTreeMap,
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::Result;
use async_trait::async_trait;
use chrono::{DateTime, Utc};
use collections::HashMap;
use futures::stream::BoxStream;
use gpui::{App, AppContext as _, Entity, Global, SharedString};
use http_client::HttpClient;
use i18n::{n, t};
use icons::IconName;
use parking_lot::RwLock;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
pub use tokio_util::sync::CancellationToken;
use wu_kernel::{
    EffectScope, KernelError, Plugin, PluginContext, PluginId, PluginManifest, SharedServiceKey,
};

/// Open, extensible identifier for an agent profile (for example, `"claude-code"`, `"codex"`,
/// `"opencode"`, `"antigravity"`, or `"test.custom-acp"`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentProfileId(pub SharedString);

impl AgentProfileId {
    pub const CLAUDE_CODE: Self = Self::new_static("claude-code");
    pub const CODEX: Self = Self::new_static("codex");
    pub const OPENCODE: Self = Self::new_static("opencode");
    pub const ANTIGRAVITY: Self = Self::new_static("antigravity");

    pub const fn new_static(id: &'static str) -> Self {
        Self(SharedString::new_static(id))
    }

    pub fn new(raw: impl AsRef<str>) -> Self {
        match raw.as_ref() {
            "claude" | "claude_code" | "claude-code" => Self::CLAUDE_CODE,
            "codex" => Self::CODEX,
            "opencode" | "open_code" | "open-code" => Self::OPENCODE,
            "antigravity" => Self::ANTIGRAVITY,
            other => Self(SharedString::from(Arc::<str>::from(other))),
        }
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Returns the legacy Wu v1.6 `.meta.json` / `defaults.json` slug so on-disk session files
    /// remain backward- and `git revert`-compatible.
    pub fn legacy_meta_slug(&self) -> &str {
        if *self == Self::CLAUDE_CODE {
            "claude"
        } else {
            self.as_str()
        }
    }
}

impl fmt::Display for AgentProfileId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl From<&'static str> for AgentProfileId {
    fn from(raw: &'static str) -> Self {
        Self::new(raw)
    }
}

impl From<String> for AgentProfileId {
    fn from(raw: String) -> Self {
        Self::new(raw)
    }
}

impl From<Arc<str>> for AgentProfileId {
    fn from(raw: Arc<str>) -> Self {
        Self::new(raw.as_ref())
    }
}

impl Serialize for AgentProfileId {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AgentProfileId {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::new(raw))
    }
}

impl JsonSchema for AgentProfileId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("AgentProfileId")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(generator)
    }
}

pub mod legacy_meta_serde {
    use super::AgentProfileId;
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub fn serialize<S>(id: &AgentProfileId, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(id.legacy_meta_slug())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<AgentProfileId, D::Error>
    where
        D: Deserializer<'de>,
    {
        AgentProfileId::deserialize(deserializer)
    }
}

pub mod legacy_meta_map_serde {
    use super::AgentProfileId;
    use collections::HashMap;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeMap as _};

    pub fn serialize<V, S>(
        map: &HashMap<AgentProfileId, V>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        V: Serialize,
        S: Serializer,
    {
        let mut out = serializer.serialize_map(Some(map.len()))?;
        for (key, value) in map {
            out.serialize_entry(key.legacy_meta_slug(), value)?;
        }
        out.end()
    }

    pub fn deserialize<'de, V, D>(deserializer: D) -> Result<HashMap<AgentProfileId, V>, D::Error>
    where
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let raw = std::collections::BTreeMap::<String, V>::deserialize(deserializer)?;
        Ok(raw
            .into_iter()
            .map(|(key, value)| (AgentProfileId::new(key), value))
            .collect())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReasoningLevel {
    Minimal,
    Low,
    Medium,
    High,
    XHigh,
    Max,
    Ultra,
    /// xhigh plus a harness-specific setting.
    Ultracode,
    /// Driven by a prompt prefix.
    Ultrathink,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SandboxLevel {
    ReadOnly,
    WorkspaceWrite,
    DangerFullAccess,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    Ask,
    AcceptEdits,
    #[default]
    Auto,
    DontAsk,
    ReadOnly,
    ApproveForMe,
    FullAccess,
}

impl PermissionMode {
    /// Falls back to `Auto` for modes not included in `choices`.
    pub fn for_choices(self, choices: &[PermissionMode]) -> Self {
        if choices.contains(&self) {
            self
        } else {
            Self::Auto
        }
    }

    pub fn skips_prompts(self) -> bool {
        self == Self::FullAccess
    }
}

/// Declarative permission choice offered by an agent profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PermissionChoice {
    pub mode: PermissionMode,
    pub label: Option<&'static str>,
    pub description: Option<&'static str>,
}

impl PermissionChoice {
    pub const fn standard(mode: PermissionMode) -> Self {
        Self {
            mode,
            label: None,
            description: None,
        }
    }

    pub const fn with_description(mut self, description: &'static str) -> Self {
        self.description = Some(description);
        self
    }

    pub const fn with_label_and_description(
        mut self,
        label: &'static str,
        description: &'static str,
    ) -> Self {
        self.label = Some(label);
        self.description = Some(description);
        self
    }

    pub fn resolved_label(&self) -> SharedString {
        match self.label {
            Some(label) => i18n::translate(label),
            None => default_permission_label(self.mode),
        }
    }

    pub fn resolved_description(&self) -> SharedString {
        match self.description {
            Some(description) => i18n::translate(description),
            None => default_permission_description(self.mode),
        }
    }
}

pub fn default_permission_label(mode: PermissionMode) -> SharedString {
    match mode {
        PermissionMode::Ask => t!("Ask"),
        PermissionMode::AcceptEdits => t!("Accept edits"),
        PermissionMode::Auto => t!("Auto"),
        PermissionMode::DontAsk => t!("Don't ask"),
        PermissionMode::ReadOnly => t!("Read only"),
        PermissionMode::ApproveForMe => t!("Approve for me"),
        PermissionMode::FullAccess => t!("Full access"),
    }
}

pub fn default_permission_description(mode: PermissionMode) -> SharedString {
    match mode {
        PermissionMode::Ask => t!("Asks before commands and file edits"),
        PermissionMode::AcceptEdits => t!("Edits files freely, asks before commands"),
        PermissionMode::Auto => t!("Approves edits and safe commands, asks before risky ones"),
        PermissionMode::DontAsk => t!("Never asks, denies anything not already allowed"),
        PermissionMode::ReadOnly => t!("Reads files, asks before changing anything"),
        PermissionMode::ApproveForMe => t!("An automatic reviewer answers approval requests"),
        PermissionMode::FullAccess => t!("Never asks for permission"),
    }
}

pub fn standard_permission_choices() -> Vec<PermissionChoice> {
    vec![
        PermissionChoice::standard(PermissionMode::Ask),
        PermissionChoice::standard(PermissionMode::AcceptEdits),
        PermissionChoice::standard(PermissionMode::Auto),
        PermissionChoice::standard(PermissionMode::FullAccess),
    ]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum SteeringMode {
    StepBoundary,
    TurnBoundary,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Model {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub reasoning_levels: Vec<ReasoningLevel>,
    #[serde(default)]
    pub options: Vec<ModelOption>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    pub choices: Vec<ModelOptionChoice>,
    pub default_choice: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelOptionChoice {
    pub id: String,
    pub label: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunRequest {
    pub prompt: String,
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
    /// Option id to choice id.
    #[serde(default)]
    pub model_options: serde_json::Map<String, Value>,
    pub cwd: String,
    #[serde(default)]
    pub permission: PermissionMode,
    /// Harness-native session id.
    pub resume: Option<String>,
    /// Harness-native session id to copy into a new session; ignored when `resume` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork: Option<String>,
    /// Absolute image file paths.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SkillRef>,
    /// Context size in tokens at which the agent compacts; `None` keeps the agent's own default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auto_compact_tokens: Option<u64>,
    /// Lets Claude Code use the browser through the Claude in Chrome extension.
    #[serde(default)]
    pub chrome: bool,
    /// A `PromptRecorded` id: the agent forgets that prompt and everything after it before this run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub drop_prompt: Option<String>,
    /// The agent doesn't keep this run as a saved chat.
    #[serde(default)]
    pub ephemeral: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExternalSession {
    pub id: String,
    pub title: String,
    /// Unix seconds.
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: Option<String>,
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillRef {
    pub name: String,
    pub path: String,
}

/// Reappears in every segment of a run, so tool-id de-duplication must exempt it.
pub const LIVE_PLAN_TOOL_ID: &str = "acp-plan";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum ToolCall {
    Exec {
        command: String,
    },
    ReadFile {
        path: String,
    },
    WriteFile {
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        content: Option<String>,
    },
    EditFile {
        path: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        old_string: Option<String>,
        #[serde(skip_serializing_if = "Option::is_none")]
        new_string: Option<String>,
    },
    ApplyPatch {
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Search {
        pattern: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
    Glob {
        pattern: String,
    },
    WebFetch {
        url: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        prompt: Option<String>,
    },
    WebSearch {
        query: String,
    },
    Todo {
        #[serde(default)]
        items: Vec<TodoItem>,
    },
    Mcp {
        server: String,
        tool: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
    },
    Unknown {
        name: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        input: Option<Value>,
    },
}

impl ToolCall {
    pub fn is_subagent_spawn(&self) -> bool {
        let name = match self {
            ToolCall::Unknown { name, .. } => name,
            ToolCall::Mcp { tool, .. } => tool,
            _ => return false,
        };
        name == "Agent" || name.starts_with("Agent: ")
    }

    pub fn subagent_model(&self) -> Option<&str> {
        if !self.is_subagent_spawn() {
            return None;
        }
        let input = match self {
            ToolCall::Unknown { input, .. } | ToolCall::Mcp { input, .. } => input.as_ref()?,
            _ => return None,
        };
        SUBAGENT_MODEL_KEYS
            .iter()
            .find_map(|key| input.get(key).and_then(Value::as_str))
            .map(str::trim)
            .filter(|model| !model.is_empty())
    }
}

/// In precedence order.
pub const SUBAGENT_MODEL_KEYS: [&str; 4] = ["model", "modelId", "model_id", "subagent_model"];

pub const SUBAGENT_INPUT_KEEP: [&str; 5] = [
    "model",
    "modelId",
    "model_id",
    "subagent_model",
    "subagent_type",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum TodoStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
}

impl TodoStatus {
    pub fn parse(raw: &str) -> Self {
        match raw {
            "completed" | "complete" | "done" => Self::Completed,
            "in_progress" | "inProgress" | "in-progress" | "active" => Self::InProgress,
            _ => Self::Pending,
        }
    }
}

/// `done` stays authoritative for completion; build with [`TodoItem::new`] to keep both consistent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TodoItem {
    pub text: String,
    pub done: bool,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "lenient_todo_status"
    )]
    pub status: Option<TodoStatus>,
}

impl TodoItem {
    pub fn new(text: impl Into<String>, status: TodoStatus) -> Self {
        Self {
            text: text.into(),
            done: status == TodoStatus::Completed,
            status: (status == TodoStatus::InProgress).then_some(status),
        }
    }

    pub fn status(&self) -> TodoStatus {
        if self.done {
            TodoStatus::Completed
        } else {
            self.status.unwrap_or_default()
        }
    }
}

// An unknown status must not fail the whole tool call.
fn lenient_todo_status<'de, D>(deserializer: D) -> std::result::Result<Option<TodoStatus>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Option::<Value>::deserialize(deserializer)?;
    Ok(value.and_then(|raw| serde_json::from_value(raw).ok()))
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlashCommand {
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_hint: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub is_skill: bool,
}

/// `old_text: None` means a new file.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolDiff {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub old_text: Option<String>,
    pub new_text: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputQuestion {
    pub id: String,
    pub header: String,
    pub question: String,
    pub options: Vec<String>,
    #[serde(default)]
    pub multi_select: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefill: Option<String>,
    #[serde(default)]
    pub multiline: bool,
    #[serde(default)]
    pub accepts_typed_answer: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserInputAnswer {
    pub question_id: String,
    pub labels: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum DoneStatus {
    Completed,
    Interrupted,
    Errored,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum BackgroundTaskKind {
    Shell,
    Agent,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackgroundTaskInfo {
    pub task_id: String,
    pub kind: BackgroundTaskKind,
    pub description: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum AgentEvent {
    #[serde(rename_all = "camelCase")]
    SessionStarted {
        harness: AgentProfileId,
        model: String,
        #[serde(default)]
        tools: Vec<String>,
        cwd: String,
        session_id: String,
        assistant_message_id: String,
    },
    TextDelta {
        text: String,
    },
    /// The mode the CLI actually started in, which can differ from the one asked for.
    PermissionModeReported {
        mode: String,
    },
    #[serde(rename_all = "camelCase")]
    GeneratedImage {
        id: String,
        path: String,
        name: String,
        mime_type: String,
    },
    ReasoningDelta {
        text: String,
    },
    #[serde(rename_all = "camelCase")]
    AssistantMessageCompleted {
        assistant_message_id: String,
    },
    ToolCall {
        id: String,
        call: ToolCall,
    },
    #[serde(rename_all = "camelCase")]
    ToolResult {
        id: String,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<ToolDiff>,
    },
    /// Missing fields keep the previous measurement; zero tokens is valid.
    #[serde(rename_all = "camelCase")]
    ContextUsage {
        tokens: Option<u64>,
        window: Option<u64>,
    },
    Compacting {
        active: bool,
    },
    #[serde(rename_all = "camelCase")]
    TaskStarted {
        task_id: String,
        tool_use_id: Option<String>,
        kind: BackgroundTaskKind,
        description: String,
    },
    #[serde(rename_all = "camelCase")]
    TaskFinished {
        task_id: String,
        status: DoneStatus,
    },
    /// The complete set of live background tasks; replaces any earlier set.
    BackgroundTasksChanged {
        tasks: Vec<BackgroundTaskInfo>,
    },
    Compacted {
        tokens: Option<u64>,
        manual: bool,
    },
    #[serde(rename_all = "camelCase")]
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    #[serde(rename_all = "camelCase")]
    AvailableCommands {
        commands: Vec<SlashCommand>,
    },
    Error {
        message: String,
    },
    #[serde(rename_all = "camelCase")]
    InputRequested {
        request_id: String,
        questions: Vec<UserInputQuestion>,
    },
    #[serde(rename_all = "camelCase")]
    InputResolved {
        request_id: String,
    },
    #[serde(rename_all = "camelCase")]
    Steered {
        assistant_message_id: Option<String>,
        next_assistant_message_id: Option<String>,
    },
    Done {
        status: DoneStatus,
        result: Option<String>,
        error: Option<String>,
        session_id: Option<String>,
    },
    #[serde(rename_all = "camelCase")]
    UserMessage {
        text: String,
    },
    /// The agent saved a prompt the chat sent, under this id of its own.
    PromptRecorded {
        id: String,
    },
    TitleChanged {
        title: String,
    },
    #[serde(rename_all = "camelCase")]
    Subagent {
        parent_tool_use_id: String,
        event: Box<AgentEvent>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CatalogFailureCode {
    Timeout,
    Failed,
    MissingExecutable,
    AuthRequired,
}

impl CatalogFailureCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Timeout => "timeout",
            Self::Failed => "failed",
            Self::MissingExecutable => "missing_executable",
            Self::AuthRequired => "auth_required",
        }
    }

    pub fn allows_stale(self) -> bool {
        matches!(self, Self::Timeout | Self::Failed)
    }
}

impl fmt::Display for CatalogFailureCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Clone, Debug, thiserror::Error)]
#[error("model discovery {code}: {message}")]
pub struct CatalogFailure {
    pub code: CatalogFailureCode,
    pub message: String,
}

impl CatalogFailure {
    pub fn classify(error: &HarnessError) -> CatalogFailureCode {
        match error {
            HarnessError::Discovery(error) => return error.code,
            HarnessError::NotInstalled(_) | HarnessError::AgentMissing { .. } => {
                return CatalogFailureCode::MissingExecutable;
            }
            HarnessError::Io(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return CatalogFailureCode::MissingExecutable;
            }
            HarnessError::Io(error) if error.kind() == std::io::ErrorKind::TimedOut => {
                return CatalogFailureCode::Timeout;
            }
            _ => {}
        }
        let text = match error {
            HarnessError::Protocol(detail) => detail.to_ascii_lowercase(),
            _ => error.to_string().to_ascii_lowercase(),
        };
        if text.contains("enoent")
            || text.contains("harness binary not found")
            || text.contains("isn't installed")
            || text.contains("no such file or directory")
        {
            return CatalogFailureCode::MissingExecutable;
        }
        let auth_status = text
            .split(|character: char| !character.is_ascii_alphanumeric())
            .any(|part| matches!(part, "401" | "403"));
        if auth_status
            || [
                "not logged in",
                "authentication",
                "unauthenticated",
                "not authenticated",
                "unauthorized",
                "auth_required",
                "api key",
            ]
            .iter()
            .any(|pattern| text.contains(pattern))
        {
            return CatalogFailureCode::AuthRequired;
        }
        if [
            "timeout",
            "timed out",
            "deadline has elapsed",
            "did not complete within",
        ]
        .iter()
        .any(|pattern| text.contains(pattern))
        {
            return CatalogFailureCode::Timeout;
        }
        CatalogFailureCode::Failed
    }
}

impl From<HarnessError> for CatalogFailure {
    fn from(error: HarnessError) -> Self {
        if let HarnessError::Discovery(failure) = error {
            return failure;
        }
        Self {
            code: Self::classify(&error),
            message: error.to_string(),
        }
    }
}

fn translated_detail(detail: &str) -> SharedString {
    i18n::lookup(detail).unwrap_or_else(|| detail.to_owned().into())
}

#[derive(Debug, thiserror::Error)]
pub enum HarnessError {
    #[error("{}", t!("harness binary not found: {detail}", detail = .0))]
    NotInstalled(String),
    #[error("{}", .message)]
    AgentMissing {
        profile_id: AgentProfileId,
        message: SharedString,
    },
    #[error("{}", t!("harness protocol error: {detail}", detail = translated_detail(.0)))]
    Protocol(String),
    #[error(transparent)]
    Discovery(#[from] CatalogFailure),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
}

impl HarnessError {
    pub fn agent_missing(
        profile_id: AgentProfileId,
        message_key: &'static str,
        searched: &str,
    ) -> Self {
        log::info!("{profile_id} executable not found: {searched}");
        Self::AgentMissing {
            profile_id,
            message: i18n::translate(message_key),
        }
    }

    pub fn custom_agent_missing(
        profile_id: AgentProfileId,
        message: impl Into<SharedString>,
        searched: &str,
    ) -> Self {
        log::info!("{profile_id} executable not found: {searched}");
        Self::AgentMissing {
            profile_id,
            message: message.into(),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct TurnSettings {
    pub model: Option<String>,
    pub reasoning: Option<ReasoningLevel>,
    pub model_options: serde_json::Map<String, Value>,
}

pub struct SteerMessage {
    pub prompt: String,
    pub message_id: Option<String>,
    /// Absolute image file paths.
    pub attachments: Vec<String>,
    pub skills: Vec<SkillRef>,
    /// Set when the settings changed since the run started; they apply from the next turn on.
    pub settings: Option<TurnSettings>,
}

pub enum Steer {
    Message(SteerMessage),
    /// Stops the running turn only. The sender fires just before its `Done` if the run goes on.
    StopTurn(oneshot::Sender<()>),
}

pub struct RunControls {
    pub request_input: Box<
        dyn Fn(Vec<UserInputQuestion>) -> oneshot::Receiver<Vec<UserInputAnswer>> + Send + Sync,
    >,
    pub steering: mpsc::Receiver<Steer>,
    pub interrupt: CancellationToken,
    /// Permission mode changes made while the run is going.
    pub permission: watch::Receiver<PermissionMode>,
}

#[derive(Clone, Debug)]
pub struct ModelCatalog {
    pub models: Vec<Model>,
    pub source: &'static str,
}

#[derive(Clone, Debug)]
pub struct ModelContext {
    pub hash: String,
    pub binary_path: PathBuf,
    pub binary_version: Option<String>,
}

#[async_trait]
pub trait Harness: Send + Sync {
    fn id(&self) -> AgentProfileId;
    fn display_name(&self) -> &str;
    fn supports_steering(&self) -> bool;
    fn steering_mode(&self) -> SteeringMode;
    fn reasoning_levels(&self) -> &[ReasoningLevel];
    fn permission_choices(&self) -> &[PermissionMode] {
        &[
            PermissionMode::Ask,
            PermissionMode::AcceptEdits,
            PermissionMode::Auto,
            PermissionMode::FullAccess,
        ]
    }
    /// Whether `Steer::StopTurn` ends a turn without ending the run.
    fn stops_turn_in_place(&self) -> bool {
        false
    }
    /// Whether a running agent can switch from `before` to `after` without a restart.
    fn applies_settings_live(&self, _before: &TurnSettings, _after: &TurnSettings) -> bool {
        false
    }
    /// The app is quitting, so helper processes that outlive a closed stdin must be killed now.
    fn app_quitting(&self) {}
    fn installed(&self) -> bool {
        true
    }
    fn executable_path(&self) -> Option<PathBuf> {
        None
    }
    fn update_args(&self) -> &'static [&'static str] {
        &[]
    }
    async fn models(&self) -> std::result::Result<Vec<Model>, HarnessError>;
    fn model_context(&self) -> std::result::Result<Option<ModelContext>, HarnessError> {
        Ok(None)
    }
    fn fallback_models(&self) -> Vec<Model> {
        Vec::new()
    }
    async fn model_catalog(&self, _force: bool) -> std::result::Result<ModelCatalog, HarnessError> {
        self.models().await.map(|models| ModelCatalog {
            models,
            source: "live",
        })
    }

    async fn commands(&self, _cwd: &Path) -> std::result::Result<Vec<SlashCommand>, HarnessError> {
        Ok(Vec::new())
    }

    async fn skills(&self, _cwd: &Path) -> std::result::Result<Vec<Skill>, HarnessError> {
        Ok(Vec::new())
    }

    /// Chats saved for `cwd` by the agent's own app, newest first.
    async fn external_sessions(
        &self,
        _cwd: &Path,
    ) -> std::result::Result<Vec<ExternalSession>, HarnessError> {
        Ok(Vec::new())
    }

    /// A saved chat replayed as events, with the user's prompts as `UserMessage`.
    async fn external_history(
        &self,
        _cwd: &Path,
        _session_id: &str,
    ) -> std::result::Result<Vec<AgentEvent>, HarnessError> {
        Ok(Vec::new())
    }

    async fn run(
        &self,
        request: RunRequest,
        controls: RunControls,
    ) -> std::result::Result<
        BoxStream<'static, std::result::Result<AgentEvent, HarnessError>>,
        HarnessError,
    >;
}

#[derive(Clone, Debug, PartialEq)]
pub struct UsageWindow {
    pub label: String,
    pub used_fraction: f32,
    pub resets_at: Option<DateTime<Utc>>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PlanUsage {
    pub windows: Vec<UsageWindow>,
    pub plan_label: Option<String>,
}

impl PlanUsage {
    /// The most-used window.
    pub fn used_fraction(&self) -> Option<f32> {
        self.windows
            .iter()
            .map(|window| window.used_fraction.clamp(0.0, 1.0))
            .reduce(f32::max)
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AccountSummary {
    pub id: String,
    pub harness: AgentProfileId,
    pub label: String,
    pub plan: Option<String>,
    pub active: bool,
}

/// Pluggable account switching and plan-quota provider seam replacing hardcoded `match` arms.
#[async_trait]
pub trait AccountQuotaProvider: Send + Sync + 'static {
    fn profile_id(&self) -> &AgentProfileId;

    fn supports_plan_usage(&self) -> bool {
        true
    }

    async fn list_accounts(
        &self,
        data_dir: &Path,
    ) -> std::result::Result<Vec<AccountSummary>, String>;

    async fn activate_account(
        &self,
        account_id: &str,
        data_dir: &Path,
    ) -> std::result::Result<(), String>;

    async fn remove_account(
        &self,
        account_id: &str,
        data_dir: &Path,
    ) -> std::result::Result<(), String>;

    async fn fetch_plan_usage(
        &self,
        account_id: Option<&str>,
        data_dir: &Path,
        http: Arc<dyn HttpClient>,
    ) -> std::result::Result<PlanUsage, String>;
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SmallModelHint {
    #[default]
    DefaultModel,
    FixedModelId(SharedString),
    CatalogSubstring(SharedString),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitMessageConfig {
    pub small_model: SmallModelHint,
    pub permission: PermissionMode,
    pub reasoning: Option<ReasoningLevel>,
}

impl Default for CommitMessageConfig {
    fn default() -> Self {
        Self {
            small_model: SmallModelHint::DefaultModel,
            permission: PermissionMode::Ask,
            reasoning: None,
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub struct AgentCapabilities {
    pub caps_auto_compact_to_context_window: bool,
    pub steers_slash_commands: bool,
    pub restarts_on_model_change_when_auto_compact: bool,
    pub applies_permission_limits_mid_turn: bool,
    pub reports_unavailable_auto_permission: bool,
    pub restarts_after_manual_compact: bool,
    pub skills_from_slash_commands: bool,
    pub is_hidden_slash_command: fn(&str) -> bool,
}

fn no_hidden_slash_commands(_name: &str) -> bool {
    false
}

impl Default for AgentCapabilities {
    fn default() -> Self {
        Self {
            caps_auto_compact_to_context_window: false,
            steers_slash_commands: true,
            restarts_on_model_change_when_auto_compact: false,
            applies_permission_limits_mid_turn: true,
            reports_unavailable_auto_permission: false,
            restarts_after_manual_compact: false,
            skills_from_slash_commands: false,
            is_hidden_slash_command: no_hidden_slash_commands,
        }
    }
}

pub type HarnessFactory = Arc<dyn Fn() -> Arc<dyn Harness> + Send + Sync>;

/// Registration record contributed by an agent plugin to [`AgentRegistry`].
#[derive(Clone)]
pub struct HarnessDescriptor {
    pub id: AgentProfileId,
    pub display_name: SharedString,
    pub priority: i32,
    pub icon: IconName,
    pub brand_rgb: Option<u32>,
    pub permission_choices: Vec<PermissionChoice>,
    pub commit_message: CommitMessageConfig,
    pub capabilities: AgentCapabilities,
    pub quota_provider: Option<Arc<dyn AccountQuotaProvider>>,
    pub harness_factory: HarnessFactory,
}

impl HarnessDescriptor {
    pub fn new(
        id: impl Into<AgentProfileId>,
        display_name: impl Into<SharedString>,
        harness_factory: impl Fn() -> Arc<dyn Harness> + Send + Sync + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            display_name: display_name.into(),
            priority: 100,
            icon: IconName::AgentBot,
            brand_rgb: None,
            permission_choices: standard_permission_choices(),
            commit_message: CommitMessageConfig::default(),
            capabilities: AgentCapabilities::default(),
            quota_provider: None,
            harness_factory: Arc::new(harness_factory),
        }
    }

    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_icon(mut self, icon: IconName) -> Self {
        self.icon = icon;
        self
    }

    pub fn with_brand_rgb(mut self, brand_rgb: u32) -> Self {
        self.brand_rgb = Some(brand_rgb);
        self
    }

    pub fn with_permission_choices(mut self, choices: Vec<PermissionChoice>) -> Self {
        self.permission_choices = choices;
        self
    }

    pub fn with_commit_message(mut self, commit_message: CommitMessageConfig) -> Self {
        self.commit_message = commit_message;
        self
    }

    pub fn with_capabilities(mut self, capabilities: AgentCapabilities) -> Self {
        self.capabilities = capabilities;
        self
    }

    pub fn with_quota_provider(mut self, provider: Arc<dyn AccountQuotaProvider>) -> Self {
        self.quota_provider = Some(provider);
        self
    }
}

#[derive(Default)]
struct RegistryState {
    next_sequence: usize,
    by_order: BTreeMap<(i32, usize), HarnessDescriptor>,
    key_by_id: HashMap<AgentProfileId, (i32, usize)>,
}

/// Thread-safe open registry of active agent profiles.
#[derive(Default)]
pub struct AgentRegistry {
    state: RwLock<RegistryState>,
}

impl AgentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, descriptor: HarnessDescriptor) {
        self.insert_with_key(descriptor);
    }

    fn insert_with_key(&self, descriptor: HarnessDescriptor) -> (i32, usize) {
        let mut state = self.state.write();
        if let Some(previous_key) = state.key_by_id.remove(&descriptor.id) {
            state.by_order.remove(&previous_key);
        }
        let sequence = state.next_sequence;
        state.next_sequence += 1;
        let key = (descriptor.priority, sequence);
        state.key_by_id.insert(descriptor.id.clone(), key);
        state.by_order.insert(key, descriptor);
        key
    }

    fn remove_if_current(&self, id: &AgentProfileId, key: (i32, usize)) -> bool {
        let mut state = self.state.write();
        if state.key_by_id.get(id) != Some(&key) {
            return false;
        }
        state.key_by_id.remove(id);
        state.by_order.remove(&key);
        true
    }

    pub fn remove(&self, id: &AgentProfileId) -> bool {
        let mut state = self.state.write();
        if let Some(key) = state.key_by_id.remove(id) {
            state.by_order.remove(&key);
            true
        } else {
            false
        }
    }

    pub fn contains(&self, id: &AgentProfileId) -> bool {
        self.state.read().key_by_id.contains_key(id)
    }

    pub fn get(&self, id: &AgentProfileId) -> Option<HarnessDescriptor> {
        let state = self.state.read();
        let key = state.key_by_id.get(id)?;
        state.by_order.get(key).cloned()
    }

    pub fn descriptors(&self) -> Vec<HarnessDescriptor> {
        self.state.read().by_order.values().cloned().collect()
    }

    pub fn profile_ids(&self) -> Vec<AgentProfileId> {
        self.state
            .read()
            .by_order
            .values()
            .map(|descriptor| descriptor.id.clone())
            .collect()
    }

    pub fn display_name(&self, id: &AgentProfileId) -> SharedString {
        self.get(id)
            .map(|descriptor| descriptor.display_name)
            .unwrap_or_else(|| SharedString::from(id.as_str().to_owned()))
    }

    pub fn icon(&self, id: &AgentProfileId) -> IconName {
        self.get(id)
            .map(|descriptor| descriptor.icon)
            .unwrap_or(IconName::AgentBot)
    }

    pub fn brand_rgb(&self, id: &AgentProfileId) -> Option<u32> {
        self.get(id).and_then(|descriptor| descriptor.brand_rgb)
    }

    pub fn permission_choices(&self, id: &AgentProfileId) -> Vec<PermissionChoice> {
        self.get(id)
            .map(|descriptor| descriptor.permission_choices)
            .unwrap_or_else(standard_permission_choices)
    }

    pub fn permission_modes(&self, id: &AgentProfileId) -> Vec<PermissionMode> {
        self.permission_choices(id)
            .into_iter()
            .map(|choice| choice.mode)
            .collect()
    }

    pub fn permission_label(&self, id: &AgentProfileId, mode: PermissionMode) -> SharedString {
        self.permission_choices(id)
            .into_iter()
            .find(|choice| choice.mode == mode)
            .map_or_else(
                || default_permission_label(mode),
                |choice| choice.resolved_label(),
            )
    }

    pub fn permission_description(
        &self,
        id: &AgentProfileId,
        mode: PermissionMode,
    ) -> SharedString {
        self.permission_choices(id)
            .into_iter()
            .find(|choice| choice.mode == mode)
            .map_or_else(
                || default_permission_description(mode),
                |choice| choice.resolved_description(),
            )
    }

    pub fn capabilities(&self, id: &AgentProfileId) -> AgentCapabilities {
        self.get(id)
            .map(|descriptor| descriptor.capabilities)
            .unwrap_or_default()
    }

    pub fn commit_message_config(&self, id: &AgentProfileId) -> CommitMessageConfig {
        self.get(id)
            .map(|descriptor| descriptor.commit_message)
            .unwrap_or_default()
    }

    pub fn quota_provider(&self, id: &AgentProfileId) -> Option<Arc<dyn AccountQuotaProvider>> {
        self.get(id)
            .and_then(|descriptor| descriptor.quota_provider)
    }

    pub fn has_plan_usage(&self, id: &AgentProfileId) -> bool {
        self.quota_provider(id)
            .is_some_and(|provider| provider.supports_plan_usage())
    }

    pub fn instantiate_harness(&self, id: &AgentProfileId) -> Option<Arc<dyn Harness>> {
        self.get(id)
            .map(|descriptor| (descriptor.harness_factory)())
    }
}

/// Shared service key for the open [`AgentRegistry`].
pub const AGENT_REGISTRY_SERVICE: SharedServiceKey<AgentRegistry> =
    SharedServiceKey::new("wu.agent.registry");

const AGENT_REGISTRY_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.registry");

struct AgentRegistryCorePlugin {
    registry: Arc<AgentRegistry>,
}

impl Plugin for AgentRegistryCorePlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            AGENT_REGISTRY_PLUGIN_ID,
            SharedString::new_static(n!("Agent Chat")),
        )
        .provides_shared(&AGENT_REGISTRY_SERVICE)
        .with_reloadable(false)
    }

    fn activate(&self, plugin_context: &mut PluginContext<'_>, _cx: &mut App) -> Result<()> {
        plugin_context.provide_shared(&AGENT_REGISTRY_SERVICE, self.registry.clone())?;
        Ok(())
    }
}

pub struct AgentRegistryChanges;

struct GlobalAgentRegistryChanges(Entity<AgentRegistryChanges>);

impl Global for GlobalAgentRegistryChanges {}

pub fn ensure_agent_registry_changes(cx: &mut App) -> Entity<AgentRegistryChanges> {
    if let Some(existing) = cx.try_global::<GlobalAgentRegistryChanges>() {
        return existing.0.clone();
    }
    let changes = cx.new(|_| AgentRegistryChanges);
    cx.set_global(GlobalAgentRegistryChanges(changes.clone()));
    changes
}

pub fn agent_registry_changes(cx: &App) -> Option<Entity<AgentRegistryChanges>> {
    cx.try_global::<GlobalAgentRegistryChanges>()
        .map(|global| global.0.clone())
}

pub fn notify_agent_registry_changed(cx: &mut App) {
    if let Some(changes) = agent_registry_changes(cx) {
        changes.update(cx, |_, cx| cx.notify());
    }
}

/// Ensures the foundational [`AGENT_REGISTRY_SERVICE`] plugin is registered and active.
pub fn ensure_agent_registry(cx: &mut App) -> Arc<AgentRegistry> {
    let kernel = wu_kernel::init(cx);
    if let Some(existing) = kernel.try_shared(&AGENT_REGISTRY_SERVICE) {
        ensure_agent_registry_changes(cx);
        return existing;
    }
    let registry = Arc::new(AgentRegistry::new());
    match kernel.register(AgentRegistryCorePlugin {
        registry: registry.clone(),
    }) {
        Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => log::error!("failed to register agent registry plugin: {error}"),
    }
    if let Err(error) = kernel.activate_plugin(&AGENT_REGISTRY_PLUGIN_ID, cx) {
        log::error!("failed to activate agent registry plugin: {error}");
    }
    ensure_agent_registry_changes(cx);
    kernel
        .try_shared(&AGENT_REGISTRY_SERVICE)
        .unwrap_or(registry)
}

/// Returns the active [`AgentRegistry`] if initialized, or an empty fallback snapshot.
pub fn agent_registry(cx: &App) -> Arc<AgentRegistry> {
    wu_kernel::PluginRegistry::try_global(cx)
        .and_then(|kernel| kernel.try_shared(&AGENT_REGISTRY_SERVICE))
        .unwrap_or_else(|| Arc::new(AgentRegistry::new()))
}

/// Registers an agent profile descriptor into `registry` for the lifetime of `effects`,
/// automatically removing it and notifying UI observers on LIFO disposal.
pub fn register_agent_profile_in(
    registry: &Arc<AgentRegistry>,
    effects: &mut EffectScope,
    cx: &mut App,
    descriptor: HarnessDescriptor,
) {
    ensure_agent_registry_changes(cx);
    let profile_id = descriptor.id.clone();
    let key = registry.insert_with_key(descriptor);
    // EffectScope unwinds in LIFO order, so register the notification disposer before the removal
    // disposer so the entry is removed before observers read the updated registry.
    effects.effect(|cx| notify_agent_registry_changed(cx));
    let registry_for_cleanup = registry.clone();
    effects.effect(move |_cx| {
        registry_for_cleanup.remove_if_current(&profile_id, key);
    });
    notify_agent_registry_changed(cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use serde_json::json;
    use wu_kernel::verify_plugin_reversibility;

    struct DummyHarness {
        id: AgentProfileId,
        name: &'static str,
    }

    #[async_trait]
    impl Harness for DummyHarness {
        fn id(&self) -> AgentProfileId {
            self.id.clone()
        }

        fn display_name(&self) -> &str {
            self.name
        }

        fn supports_steering(&self) -> bool {
            true
        }

        fn steering_mode(&self) -> SteeringMode {
            SteeringMode::StepBoundary
        }

        fn reasoning_levels(&self) -> &[ReasoningLevel] {
            &[ReasoningLevel::Low, ReasoningLevel::Medium]
        }

        async fn models(&self) -> std::result::Result<Vec<Model>, HarnessError> {
            Ok(vec![Model {
                id: "dummy-1".into(),
                label: "Dummy 1".into(),
                description: None,
                reasoning_levels: vec![ReasoningLevel::Low],
                options: Vec::new(),
            }])
        }

        async fn run(
            &self,
            _request: RunRequest,
            _controls: RunControls,
        ) -> std::result::Result<
            BoxStream<'static, std::result::Result<AgentEvent, HarnessError>>,
            HarnessError,
        > {
            Ok(Box::pin(futures::stream::empty()))
        }
    }

    struct DummyAgentPlugin;

    impl Plugin for DummyAgentPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest::new(
                PluginId::new_static("test.agent.custom"),
                SharedString::new_static("Custom Test Agent"),
            )
            .requires_shared(&AGENT_REGISTRY_SERVICE)
        }

        fn activate(&self, plugin_context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
            let registry = plugin_context.shared(&AGENT_REGISTRY_SERVICE)?;
            register_agent_profile_in(
                &registry,
                plugin_context.effects(),
                cx,
                HarnessDescriptor::new("test.custom-acp", "Custom ACP", || {
                    Arc::new(DummyHarness {
                        id: AgentProfileId::new_static("test.custom-acp"),
                        name: "Custom ACP",
                    })
                }),
            );
            Ok(())
        }
    }

    #[test]
    fn profile_id_aliases_normalize_and_preserve_custom_ids() {
        for spelling in ["claude", "claude_code", "claude-code"] {
            let parsed: AgentProfileId = serde_json::from_value(json!(spelling)).unwrap();
            assert_eq!(parsed, AgentProfileId::CLAUDE_CODE);
            assert_eq!(parsed.legacy_meta_slug(), "claude");
        }
        for spelling in ["opencode", "open_code", "open-code"] {
            let parsed: AgentProfileId = serde_json::from_value(json!(spelling)).unwrap();
            assert_eq!(parsed, AgentProfileId::OPENCODE);
        }
        let custom: AgentProfileId = serde_json::from_value(json!("test.custom-acp")).unwrap();
        assert_eq!(custom.as_str(), "test.custom-acp");
        assert_eq!(custom.legacy_meta_slug(), "test.custom-acp");
    }

    #[gpui::test]
    fn disposing_replaced_profile_keeps_new_registration(cx: &mut TestAppContext) {
        let registry = Arc::new(AgentRegistry::new());
        let mut first = EffectScope::default();
        let mut second = EffectScope::default();
        let descriptor = |name| {
            HarnessDescriptor::new("test.custom-acp", name, || {
                Arc::new(DummyHarness {
                    id: AgentProfileId::new_static("test.custom-acp"),
                    name: "Custom ACP",
                })
            })
        };
        cx.update(|cx| {
            register_agent_profile_in(&registry, &mut first, cx, descriptor("First"));
            register_agent_profile_in(&registry, &mut second, cx, descriptor("Second"));
            first.dispose(cx);
            assert_eq!(
                registry.display_name(&AgentProfileId::new_static("test.custom-acp")),
                "Second"
            );
            second.dispose(cx);
        });
        assert!(!registry.contains(&AgentProfileId::new_static("test.custom-acp")));
    }

    #[gpui::test]
    fn agent_profile_registration_unwinds_cleanly_on_deactivate(cx: &mut TestAppContext) {
        let kernel = cx.update(wu_kernel::init);
        cx.update(|cx| {
            ensure_agent_registry(cx);
        });
        kernel.register(DummyAgentPlugin).unwrap();

        let custom_id = AgentProfileId::new_static("test.custom-acp");
        assert!(!cx.update(|cx| agent_registry(cx).contains(&custom_id)));

        cx.update(|cx| {
            verify_plugin_reversibility(
                &kernel,
                &PluginId::new_static("test.agent.custom"),
                |_, cx| {
                    let registry = agent_registry(cx);
                    anyhow::ensure!(registry.contains(&custom_id));
                    anyhow::ensure!(registry.display_name(&custom_id).as_ref() == "Custom ACP");
                    Ok(())
                },
                cx,
            )
            .unwrap();
        });

        assert!(!cx.update(|cx| agent_registry(cx).contains(&custom_id)));
    }
}
