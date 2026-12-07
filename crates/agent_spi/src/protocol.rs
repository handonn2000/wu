use std::{
    fmt,
    path::{Path, PathBuf},
    sync::Arc,
};

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use futures::stream::BoxStream;
use gpui::SharedString;
use http_client::HttpClient;
use i18n::t;
use icons::IconName;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_util::sync::CancellationToken;

use crate::{AgentLoop, AgentLoopFactory, AgentProfileId};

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
    /// The settings the agent declares for itself, such as whether it may use the browser.
    #[serde(default, skip_serializing_if = "serde_json::Map::is_empty")]
    pub agent_options: serde_json::Map<String, Value>,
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
    /// An `n!` key shown once when the agent reports that it can't run in Auto mode, for an
    /// agent that reports it.
    pub unavailable_auto_permission_notice: Option<&'static str>,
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
            unavailable_auto_permission_notice: None,
            restarts_after_manual_compact: false,
            skills_from_slash_commands: false,
            is_hidden_slash_command: no_hidden_slash_commands,
        }
    }
}

pub type HarnessFactory = Arc<dyn Fn() -> Arc<dyn Harness> + Send + Sync>;

/// Registration record contributed by an agent plugin to [`AgentRegistry`](crate::AgentRegistry).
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
    pub loop_factory: Option<AgentLoopFactory>,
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
            loop_factory: None,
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

    pub fn with_loop_factory(
        mut self,
        loop_factory: impl Fn(Arc<dyn Harness>) -> Arc<dyn AgentLoop> + Send + Sync + 'static,
    ) -> Self {
        self.loop_factory = Some(Arc::new(loop_factory));
        self
    }
}
