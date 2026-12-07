use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::{ContextTokens, DockSide, MergeFrom, with_fallible_options};

/// Settings for agent chats.
#[with_fallible_options]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, MergeFrom, Default, PartialEq)]
pub struct AgentChatSettingsContent {
    /// Show agent chats in Wu. When off, the agent panel, its commands and all agent work are
    /// hidden, and running agents stop.
    ///
    /// Default: true
    pub enabled: Option<bool>,
    /// Which side of the window the agent panel docks to.
    ///
    /// Default: left
    pub dock: Option<DockSide>,
    /// Which side of the window a chat docks to when you move it out of its tab.
    ///
    /// Default: right
    pub chat_panel_dock: Option<DockSide>,
    /// Which key sends a message from the chat box.
    ///
    /// Default: "enter"
    pub send_with: Option<AgentChatSendKey>,
    /// Fold each turn's thinking, tool calls and narration into one line, leaving only the reply.
    ///
    /// Default: false
    pub compact_transcript: Option<bool>,
    /// The layout of the model and effort picker.
    ///
    /// Default: "full"
    pub model_picker: Option<AgentChatModelPickerLayout>,
    /// Show a microphone button in the chat box for on-device dictation.
    ///
    /// Default: true
    pub dictation: Option<bool>,
    /// Play a sound when an agent finishes.
    ///
    /// Default: true
    pub sound_when_done: Option<bool>,
    /// Play a sound when an agent needs your input.
    ///
    /// Default: true
    pub sound_when_needs_input: Option<bool>,
    /// Play a sound when an agent fails.
    ///
    /// Default: true
    pub sound_on_error: Option<bool>,
    /// Show a desktop notification when an agent finishes, needs input or fails.
    ///
    /// Default: false
    pub notifications: Option<bool>,
    /// Only notify when Wu is not the active app.
    ///
    /// Default: true
    pub notify_only_in_background: Option<bool>,
    /// Compact Claude Code and Codex chats once their context reaches `auto_compact_limit`.
    /// When off, each agent compacts on its own when the context is nearly full.
    ///
    /// Default: false
    pub auto_compact: Option<bool>,
    /// The context size, in tokens, at which to compact. Between 100K and 1M.
    ///
    /// Default: 200000
    pub auto_compact_limit: Option<ContextTokens>,
    /// The effort new chats start with. "last_used" keeps the effort of your last chat with that
    /// agent. A model that doesn't offer the effort uses its own default.
    ///
    /// Default: "last_used"
    pub default_effort: Option<AgentChatDefaultEffort>,
    /// The permission mode new chats start with, for each agent.
    pub default_permission: Option<AgentChatDefaultPermissionContent>,
    /// Which agents appear in the new chat menu and in Continue Saved Chat.
    pub agents: Option<AgentChatAgentsContent>,
    /// What a message sent while the agent is working does.
    ///
    /// Default: "queue"
    pub while_working: Option<AgentChatWhileWorking>,
    /// Ask before quitting or restarting Wu while an agent is working, since that stops it.
    ///
    /// Default: true
    pub confirm_quit_while_working: Option<bool>,
    /// Keep the computer from going to sleep while an agent is working.
    ///
    /// Default: true
    pub prevent_idle_sleep: Option<bool>,
    /// Let Claude Code chats use your Chrome browser through the Claude in Chrome extension.
    ///
    /// Default: true
    pub claude_in_chrome: Option<bool>,
    /// How the Git panel writes commit messages.
    pub commit_message: Option<AgentChatCommitMessageContent>,
}

#[with_fallible_options]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, MergeFrom, Default, PartialEq)]
pub struct AgentChatCommitMessageContent {
    /// The agent that writes commit messages. When unset, the first installed agent.
    pub agent: Option<AgentChatAgent>,
    /// The model the agent uses. When unset, a small, fast model.
    pub model: Option<String>,
    /// Extra instructions for commit messages, such as the language or style to use.
    pub instructions: Option<String>,
}

#[with_fallible_options]
#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    Default,
    PartialEq,
    Eq,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentChatAgent {
    #[default]
    Automatic,
    #[strum(serialize = "Claude Code")]
    ClaudeCode,
    Codex,
    #[strum(serialize = "OpenCode")]
    Opencode,
    Antigravity,
}

#[with_fallible_options]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, MergeFrom, Default, PartialEq)]
pub struct AgentChatDefaultPermissionContent {
    /// Default: "auto"
    pub claude_code: Option<ClaudeCodePermissionDefault>,
    /// Default: "auto"
    pub codex: Option<CodexPermissionDefault>,
    /// Default: "auto"
    pub opencode: Option<OpencodePermissionDefault>,
    /// Default: "auto"
    pub antigravity: Option<AntigravityPermissionDefault>,
}

#[with_fallible_options]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, MergeFrom, Default, PartialEq)]
pub struct AgentChatAgentsContent {
    /// Default: true
    pub claude_code: Option<bool>,
    /// Default: true
    pub codex: Option<bool>,
    /// Default: true
    pub opencode: Option<bool>,
    /// Default: true
    pub antigravity: Option<bool>,
}

#[with_fallible_options]
#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    Default,
    PartialEq,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentChatDefaultEffort {
    #[default]
    #[strum(serialize = "Last Used")]
    LastUsed,
    Minimal,
    Low,
    Medium,
    High,
    #[serde(rename = "xhigh")]
    #[strum(serialize = "X-High")]
    XHigh,
    Max,
}

#[with_fallible_options]
#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    Default,
    PartialEq,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum ClaudeCodePermissionDefault {
    Ask,
    #[strum(serialize = "Accept Edits")]
    AcceptEdits,
    #[default]
    Auto,
    #[strum(serialize = "Don't Ask")]
    DontAsk,
    Bypass,
}

#[with_fallible_options]
#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    Default,
    PartialEq,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum CodexPermissionDefault {
    #[strum(serialize = "Read Only")]
    ReadOnly,
    #[default]
    Auto,
    #[strum(serialize = "Approve for Me")]
    ApproveForMe,
    #[strum(serialize = "Full Access")]
    FullAccess,
}

#[with_fallible_options]
#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    Default,
    PartialEq,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum OpencodePermissionDefault {
    Ask,
    #[strum(serialize = "Accept Edits")]
    AcceptEdits,
    #[default]
    Auto,
    #[strum(serialize = "Full Access")]
    FullAccess,
}

#[with_fallible_options]
#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    Default,
    PartialEq,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum AntigravityPermissionDefault {
    Ask,
    #[strum(serialize = "Accept Edits")]
    AcceptEdits,
    #[default]
    Auto,
    #[strum(serialize = "Full Access")]
    FullAccess,
}

#[with_fallible_options]
#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    Default,
    PartialEq,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentChatWhileWorking {
    /// The message waits in the queue and is sent when the agent finishes.
    #[default]
    Queue,
    /// The message is sent right away, so the agent sees it mid-task.
    Steer,
}

#[with_fallible_options]
#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    Default,
    PartialEq,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentChatSendKey {
    /// Enter sends; Shift-Enter adds a line.
    #[default]
    Enter,
    /// Cmd-Enter (Ctrl-Enter on Linux and Windows) sends; Enter adds a line.
    ModifierEnter,
}

#[with_fallible_options]
#[derive(
    Clone,
    Copy,
    Debug,
    Serialize,
    Deserialize,
    JsonSchema,
    MergeFrom,
    Default,
    PartialEq,
    strum::VariantArray,
    strum::VariantNames,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentChatModelPickerLayout {
    /// A model list with an effort row and options below it.
    #[default]
    Full,
    /// An effort slider above a short model list.
    Compact,
}

settings::settings_namespace!(
    AgentChatSettingsContent,
    "agent_chat",
    "Settings for agent chats."
);
