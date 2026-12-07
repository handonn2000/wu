use std::collections::BTreeMap;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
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
    /// Compact chats once their context reaches `auto_compact_limit`, for agents that can compact
    /// on request. When off, each agent compacts on its own when the context is nearly full.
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
    /// The permission mode new chats start with, for each agent. Each agent's
    /// `agents.<agent>.default_permission` takes precedence over this.
    pub default_permission: Option<BTreeMap<String, AgentPermissionDefault>>,
    /// Settings for each agent, such as `claude_code` or `codex`. `true` or `false` shows or hides
    /// the agent in the new chat menu and in Continue Saved Chat, and an object also holds the
    /// agent's own settings.
    pub agents: Option<BTreeMap<String, AgentChatAgentContent>>,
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
    /// How the Git panel writes commit messages.
    pub commit_message: Option<AgentChatCommitMessageContent>,
    /// Agent settings written before they moved into `agents`, read for agents that declare them.
    #[serde(flatten)]
    pub earlier_agent_options: AgentOptions,
}

#[with_fallible_options]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, MergeFrom, Default, PartialEq)]
pub struct AgentChatCommitMessageContent {
    /// The agent that writes commit messages, such as `claude_code`. When unset or "automatic",
    /// the first installed agent.
    pub agent: Option<AgentChatAgentKey>,
    /// The model the agent uses. When unset, a small, fast model.
    pub model: Option<String>,
    /// Extra instructions for commit messages, such as the language or style to use.
    pub instructions: Option<String>,
}

/// An agent's settings key, such as `claude_code`, or "automatic".
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, MergeFrom, PartialEq, Eq)]
#[serde(transparent)]
pub struct AgentChatAgentKey(pub String);

impl AgentChatAgentKey {
    pub const AUTOMATIC: &str = "automatic";

    /// The agent's settings key, or `None` for "automatic".
    pub fn agent(&self) -> Option<&str> {
        Some(self.0.as_str()).filter(|key| !key.is_empty() && *key != Self::AUTOMATIC)
    }
}

/// An agent's settings, written either as `true` or `false` to show or hide the agent, or as an
/// object. Writing it back keeps the form it was read in while only `show` is set.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct AgentChatAgentContent {
    pub settings: AgentChatAgentSettingsContent,
    written_as_bool: bool,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[serde(untagged)]
enum AgentChatAgentForm {
    Shown(bool),
    Settings(AgentChatAgentSettingsContent),
}

impl AgentChatAgentContent {
    pub fn shown(&self) -> Option<&bool> {
        self.settings.show.as_ref()
    }

    pub fn default_permission(&self) -> Option<&AgentPermissionDefault> {
        self.settings.default_permission.as_ref()
    }

    pub fn option(&self, key: &str) -> Option<&Value> {
        self.settings.options.0.get(key)
    }

    pub fn set_shown(&mut self, shown: Option<bool>) {
        self.settings.show = shown;
    }

    /// The agent's settings, to change something other than `show`, which then writes them as an
    /// object.
    pub fn settings_mut(&mut self) -> &mut AgentChatAgentSettingsContent {
        self.written_as_bool = false;
        &mut self.settings
    }

    pub fn is_empty(&self) -> bool {
        self.settings == AgentChatAgentSettingsContent::default()
    }
}

impl Serialize for AgentChatAgentContent {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let only_shown =
            self.settings.default_permission.is_none() && self.settings.options.0.is_empty();
        match self.settings.show {
            Some(shown) if self.written_as_bool && only_shown => serializer.serialize_bool(shown),
            _ => self.settings.serialize(serializer),
        }
    }
}

impl<'de> Deserialize<'de> for AgentChatAgentContent {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        Ok(match AgentChatAgentForm::deserialize(deserializer)? {
            AgentChatAgentForm::Shown(shown) => Self {
                settings: AgentChatAgentSettingsContent {
                    show: Some(shown),
                    ..Default::default()
                },
                written_as_bool: true,
            },
            AgentChatAgentForm::Settings(settings) => Self {
                settings,
                written_as_bool: false,
            },
        })
    }
}

impl JsonSchema for AgentChatAgentContent {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        "AgentChatAgentContent".into()
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        AgentChatAgentForm::json_schema(generator)
    }
}

impl settings::merge_from::MergeFrom for AgentChatAgentContent {
    fn merge_from(&mut self, other: &Self) {
        self.settings.merge_from(&other.settings);
        self.written_as_bool = other.written_as_bool
            && self.settings.default_permission.is_none()
            && self.settings.options.0.is_empty();
    }
}

#[with_fallible_options]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, MergeFrom, Default, PartialEq)]
pub struct AgentChatAgentSettingsContent {
    /// Show the agent in the new chat menu and in Continue Saved Chat.
    ///
    /// Default: true
    pub show: Option<bool>,
    /// The permission mode new chats with the agent start with. Each agent offers some of these.
    ///
    /// Default: "auto"
    pub default_permission: Option<AgentPermissionDefault>,
    /// The agent's own settings.
    #[serde(flatten)]
    pub options: AgentOptions,
}

/// Settings an agent declares for itself, by key.
#[derive(Clone, Debug, Default, Serialize, Deserialize, JsonSchema, PartialEq)]
#[serde(transparent)]
pub struct AgentOptions(pub BTreeMap<String, Value>);

impl settings::merge_from::MergeFrom for AgentOptions {
    fn merge_from(&mut self, other: &Self) {
        for (key, value) in &other.0 {
            self.0.insert(key.clone(), value.clone());
        }
    }
}

/// The permission mode a new chat starts with. Each agent offers some of these.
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
    strum::IntoStaticStr,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentPermissionDefault {
    Ask,
    #[strum(serialize = "Read Only")]
    ReadOnly,
    #[strum(serialize = "Accept Edits")]
    AcceptEdits,
    #[default]
    Auto,
    #[strum(serialize = "Approve for Me")]
    ApproveForMe,
    #[strum(serialize = "Don't Ask")]
    DontAsk,
    #[strum(serialize = "Full Access")]
    FullAccess,
    Bypass,
}

/// A setting an agent declares for itself, shown on the agent chat settings page.
pub struct AgentOptionDeclaration {
    pub key: &'static str,
    /// An `n!` key.
    pub title: &'static str,
    /// An `n!` key.
    pub description: &'static str,
    pub default: bool,
}

/// The settings of one agent, declared at link time by the plugin that provides the agent with
/// [`declare_agent_settings!`], so that settings files parsed before any plugin starts, and the
/// settings page, know them.
pub struct AgentSettingsDeclaration {
    pub profile_id: &'static str,
    /// The agent's key under `agent_chat.agents`.
    pub key: &'static str,
    pub display_name: &'static str,
    /// Where the agent appears among the others on the settings page.
    pub order: i32,
    /// `n!` keys for the setting that shows the agent.
    pub show_description: &'static str,
    /// `n!` keys for the agent's default permission setting.
    pub permission_title: &'static str,
    pub permission_description: &'static str,
    pub permission_defaults: &'static [AgentPermissionDefault],
    pub options: &'static [AgentOptionDeclaration],
    /// Options also read from the top level of `agent_chat`, where they were written before
    /// agents had their own settings.
    pub earlier_top_level_options: &'static [&'static str],
}

inventory::collect!(AgentSettingsDeclaration);

#[doc(hidden)]
pub use inventory as __private_inventory;

/// Declares an [`AgentSettingsDeclaration`].
#[macro_export]
macro_rules! declare_agent_settings {
    ($declaration:expr) => {
        $crate::__private_inventory::submit! { $declaration }
    };
}

/// Every linked agent's settings, in settings page order.
pub fn agent_settings_declarations() -> Vec<&'static AgentSettingsDeclaration> {
    let mut declarations = inventory::iter::<AgentSettingsDeclaration>().collect::<Vec<_>>();
    declarations.sort_by_key(|declaration| (declaration.order, declaration.key));
    declarations
}

pub fn agent_settings_declaration(key: &str) -> Option<&'static AgentSettingsDeclaration> {
    inventory::iter::<AgentSettingsDeclaration>().find(|declaration| declaration.key == key)
}

impl AgentChatSettingsContent {
    /// An agent's option from its settings, or from where it was written before agents had their
    /// own settings.
    pub fn agent_option(
        &self,
        declaration: &AgentSettingsDeclaration,
        key: &str,
    ) -> Option<&Value> {
        self.agents
            .as_ref()
            .and_then(|agents| agents.get(declaration.key))
            .and_then(|agent| agent.option(key))
            .or_else(|| {
                declaration
                    .earlier_top_level_options
                    .contains(&key)
                    .then(|| self.earlier_agent_options.0.get(key))
                    .flatten()
            })
    }

    /// An agent's default permission from its settings, or from `default_permission`.
    pub fn agent_default_permission(&self, key: &str) -> Option<&AgentPermissionDefault> {
        self.agents
            .as_ref()
            .and_then(|agents| agents.get(key))
            .and_then(AgentChatAgentContent::default_permission)
            .or_else(|| self.default_permission.as_ref()?.get(key))
    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use settings::merge_from::MergeFrom as _;

    fn parse(json: &str) -> AgentChatSettingsContent {
        serde_json::from_str(json).unwrap()
    }

    declare_agent_settings!(AgentSettingsDeclaration {
        profile_id: "test.agent",
        key: "test_agent",
        display_name: "Test Agent",
        order: 0,
        show_description: "",
        permission_title: "",
        permission_description: "",
        permission_defaults: &[AgentPermissionDefault::Ask, AgentPermissionDefault::Auto],
        options: &[AgentOptionDeclaration {
            key: "uses_browser",
            title: "",
            description: "",
            default: true,
        }],
        earlier_top_level_options: &["uses_browser"],
    });

    #[test]
    fn earlier_agent_settings_keep_their_meaning() {
        let content = parse(
            r#"{
                "agents": { "test_agent": false },
                "default_permission": { "test_agent": "ask" },
                "uses_browser": false
            }"#,
        );
        let declaration = agent_settings_declaration("test_agent").unwrap();
        let agent = &content.agents.as_ref().unwrap()["test_agent"];
        assert_eq!(agent.shown(), Some(&false));
        assert_eq!(
            content.agent_default_permission("test_agent"),
            Some(&AgentPermissionDefault::Ask)
        );
        assert_eq!(
            content.agent_option(declaration, "uses_browser"),
            Some(&Value::Bool(false))
        );
        assert_eq!(
            serde_json::to_value(&content.agents).unwrap(),
            serde_json::json!({ "test_agent": false }),
            "a shown flag is written back as it was read"
        );
    }

    #[test]
    fn agent_settings_take_precedence_over_earlier_ones() {
        let content = parse(
            r#"{
                "agents": {
                    "test_agent": { "show": true, "default_permission": "auto", "uses_browser": true }
                },
                "default_permission": { "test_agent": "ask" },
                "uses_browser": false
            }"#,
        );
        let declaration = agent_settings_declaration("test_agent").unwrap();
        assert_eq!(
            content.agent_default_permission("test_agent"),
            Some(&AgentPermissionDefault::Auto)
        );
        assert_eq!(
            content.agent_option(declaration, "uses_browser"),
            Some(&Value::Bool(true))
        );
    }

    #[test]
    fn later_settings_files_merge_into_an_agents_settings() {
        let mut merged = parse(
            r#"{ "agents": { "test_agent": { "default_permission": "ask", "uses_browser": false } } }"#,
        );
        merged.merge_from(&parse(r#"{ "agents": { "test_agent": false } }"#));
        let agent = &merged.agents.as_ref().unwrap()["test_agent"];
        assert_eq!(agent.shown(), Some(&false));
        assert_eq!(
            agent.default_permission(),
            Some(&AgentPermissionDefault::Ask)
        );
        assert_eq!(agent.option("uses_browser"), Some(&Value::Bool(false)));
        assert_eq!(
            serde_json::to_value(agent).unwrap(),
            serde_json::json!({
                "show": false,
                "default_permission": "ask",
                "uses_browser": false
            })
        );
    }

    #[test]
    fn changing_more_than_whether_an_agent_is_shown_writes_an_object() {
        let mut content = parse(r#"{ "agents": { "test_agent": true } }"#);
        let agent = content
            .agents
            .as_mut()
            .unwrap()
            .get_mut("test_agent")
            .unwrap();
        agent.settings_mut().default_permission = Some(AgentPermissionDefault::Ask);
        assert_eq!(
            serde_json::to_value(&*agent).unwrap(),
            serde_json::json!({ "show": true, "default_permission": "ask" })
        );
    }

    #[test]
    fn commit_message_agent_keeps_its_values() {
        let content = parse(r#"{ "commit_message": { "agent": "automatic" } }"#);
        let agent = content.commit_message.unwrap().agent.unwrap();
        assert_eq!(agent.agent(), None);
        let content = parse(r#"{ "commit_message": { "agent": "claude_code" } }"#);
        let agent = content.commit_message.unwrap().agent.unwrap();
        assert_eq!(agent.agent(), Some("claude_code"));
    }
}
