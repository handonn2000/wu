pub use agent_chat_settings_content::*;
use agent_harness::{AgentProfileId, PermissionMode, ReasoningLevel};
use collections::{HashMap, HashSet};
use gpui::App;
use settings::{ContextTokens, DockSide, RegisterSetting, Settings};

#[derive(Clone, Debug, RegisterSetting)]
pub struct AgentChatSettings {
    pub enabled: bool,
    pub dock: DockSide,
    pub chat_panel_dock: DockSide,
    pub send_with: AgentChatSendKey,
    pub compact_transcript: bool,
    pub model_picker: AgentChatModelPickerLayout,
    pub dictation: bool,
    pub sound_when_done: bool,
    pub sound_when_needs_input: bool,
    pub sound_on_error: bool,
    pub notifications: bool,
    pub notify_only_in_background: bool,
    pub auto_compact_tokens: Option<u64>,
    pub default_effort: Option<ReasoningLevel>,
    default_permissions: HashMap<AgentProfileId, PermissionMode>,
    hidden_agents: HashSet<AgentProfileId>,
    agent_options: HashMap<AgentProfileId, serde_json::Map<String, serde_json::Value>>,
    pub steer_while_working: bool,
    pub confirm_quit_while_working: bool,
    pub prevent_idle_sleep: bool,
    pub commit_message: CommitMessageSettings,
}

#[derive(Clone, Debug, Default)]
pub struct CommitMessageSettings {
    pub agent: Option<AgentProfileId>,
    pub model: Option<String>,
    pub instructions: Option<String>,
}

impl AgentChatSettings {
    pub fn default_permission(&self, kind: &AgentProfileId) -> PermissionMode {
        self.default_permissions
            .get(kind)
            .copied()
            .unwrap_or(PermissionMode::Auto)
    }

    pub fn visible_agents(&self, cx: &App) -> Vec<AgentProfileId> {
        let all = agent_spi::agent_registry(cx).profile_ids();
        let visible: Vec<AgentProfileId> = all
            .iter()
            .filter(|id| !self.hidden_agents.contains(*id))
            .cloned()
            .collect();
        if visible.is_empty() { all } else { visible }
    }

    /// The settings an agent declares for itself, with their defaults filled in.
    pub fn agent_options(
        &self,
        kind: &AgentProfileId,
    ) -> serde_json::Map<String, serde_json::Value> {
        self.agent_options.get(kind).cloned().unwrap_or_default()
    }

    pub(crate) fn from_setting_agent(agent: &AgentChatAgentKey) -> Option<AgentProfileId> {
        let key = agent.agent()?;
        let declaration = agent_settings_declaration(key)?;
        Some(AgentProfileId::new(declaration.profile_id))
    }

    pub(crate) fn to_setting_agent(id: &AgentProfileId) -> Option<AgentChatAgentKey> {
        agent_settings_declarations()
            .into_iter()
            .find(|declaration| declaration.profile_id == id.as_str())
            .map(|declaration| AgentChatAgentKey(declaration.key.to_string()))
    }
}

impl Settings for AgentChatSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let content = content
            .namespace::<AgentChatSettingsContent>()
            .cloned()
            .unwrap_or_default();
        let mut hidden_agents = HashSet::default();
        let mut default_permissions = HashMap::default();
        let mut agent_options = HashMap::default();
        for declaration in agent_settings_declarations() {
            let id = AgentProfileId::new(declaration.profile_id);
            let agent = content
                .agents
                .as_ref()
                .and_then(|agents| agents.get(declaration.key));
            if agent.and_then(AgentChatAgentContent::shown) == Some(&false) {
                hidden_agents.insert(id.clone());
            }
            let permission = content
                .agent_default_permission(declaration.key)
                .copied()
                .unwrap_or_default();
            default_permissions.insert(id.clone(), permission_mode(permission));
            let options = declaration
                .options
                .iter()
                .map(|option| {
                    let value = content
                        .agent_option(declaration, option.key)
                        .filter(|value| value.is_boolean())
                        .cloned()
                        .unwrap_or(serde_json::Value::Bool(option.default));
                    (option.key.to_string(), value)
                })
                .collect();
            agent_options.insert(id, options);
        }
        Self {
            enabled: content.enabled.unwrap_or(true),
            dock: content.dock.unwrap_or(DockSide::Left),
            chat_panel_dock: content.chat_panel_dock.unwrap_or(DockSide::Right),
            send_with: content.send_with.unwrap_or_default(),
            compact_transcript: content.compact_transcript.unwrap_or(false),
            model_picker: content.model_picker.unwrap_or_default(),
            dictation: content.dictation.unwrap_or(true),
            sound_when_done: content.sound_when_done.unwrap_or(true),
            sound_when_needs_input: content.sound_when_needs_input.unwrap_or(true),
            sound_on_error: content.sound_on_error.unwrap_or(true),
            notifications: content.notifications.unwrap_or(false),
            notify_only_in_background: content.notify_only_in_background.unwrap_or(true),
            auto_compact_tokens: content.auto_compact.unwrap_or(false).then(|| {
                content
                    .auto_compact_limit
                    .unwrap_or(ContextTokens(200_000))
                    .clamped()
            }),
            default_effort: effort(content.default_effort.unwrap_or_default()),
            default_permissions,
            hidden_agents,
            agent_options,
            steer_while_working: content.while_working.unwrap_or_default()
                == AgentChatWhileWorking::Steer,
            confirm_quit_while_working: content.confirm_quit_while_working.unwrap_or(true),
            prevent_idle_sleep: content.prevent_idle_sleep.unwrap_or(true),
            commit_message: {
                let commit_message = content.commit_message.unwrap_or_default();
                CommitMessageSettings {
                    agent: commit_message
                        .agent
                        .as_ref()
                        .and_then(AgentChatSettings::from_setting_agent),
                    model: commit_message
                        .model
                        .filter(|model| !model.trim().is_empty()),
                    instructions: commit_message
                        .instructions
                        .filter(|instructions| !instructions.trim().is_empty()),
                }
            },
        }
    }
}

fn effort(effort: AgentChatDefaultEffort) -> Option<ReasoningLevel> {
    match effort {
        AgentChatDefaultEffort::LastUsed => None,
        AgentChatDefaultEffort::Minimal => Some(ReasoningLevel::Minimal),
        AgentChatDefaultEffort::Low => Some(ReasoningLevel::Low),
        AgentChatDefaultEffort::Medium => Some(ReasoningLevel::Medium),
        AgentChatDefaultEffort::High => Some(ReasoningLevel::High),
        AgentChatDefaultEffort::XHigh => Some(ReasoningLevel::XHigh),
        AgentChatDefaultEffort::Max => Some(ReasoningLevel::Max),
    }
}

fn permission_mode(permission: AgentPermissionDefault) -> PermissionMode {
    match permission {
        AgentPermissionDefault::Ask => PermissionMode::Ask,
        AgentPermissionDefault::ReadOnly => PermissionMode::ReadOnly,
        AgentPermissionDefault::AcceptEdits => PermissionMode::AcceptEdits,
        AgentPermissionDefault::Auto => PermissionMode::Auto,
        AgentPermissionDefault::ApproveForMe => PermissionMode::ApproveForMe,
        AgentPermissionDefault::DontAsk => PermissionMode::DontAsk,
        AgentPermissionDefault::FullAccess | AgentPermissionDefault::Bypass => {
            PermissionMode::FullAccess
        }
    }
}
