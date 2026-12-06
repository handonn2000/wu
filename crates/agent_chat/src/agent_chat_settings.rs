use agent_harness::{AgentProfileId, PermissionMode, ReasoningLevel};
use collections::{HashMap, HashSet};
use gpui::App;
use settings::{
    AgentChatAgent, AgentChatDefaultEffort, AgentChatWhileWorking, AntigravityPermissionDefault,
    ClaudeCodePermissionDefault, CodexPermissionDefault, ContextTokens, DockSide,
    OpencodePermissionDefault, RegisterSetting, Settings,
};
pub use settings::{AgentChatModelPickerLayout, AgentChatSendKey};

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
    pub steer_while_working: bool,
    pub confirm_quit_while_working: bool,
    pub prevent_idle_sleep: bool,
    pub claude_in_chrome: bool,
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

    pub(crate) fn from_setting_agent(agent: AgentChatAgent) -> Option<AgentProfileId> {
        match agent {
            AgentChatAgent::Automatic => None,
            AgentChatAgent::ClaudeCode => Some(AgentProfileId::CLAUDE_CODE),
            AgentChatAgent::Codex => Some(AgentProfileId::CODEX),
            AgentChatAgent::Opencode => Some(AgentProfileId::OPENCODE),
            AgentChatAgent::Antigravity => Some(AgentProfileId::ANTIGRAVITY),
        }
    }

    pub(crate) fn to_setting_agent(id: &AgentProfileId) -> Option<AgentChatAgent> {
        if *id == AgentProfileId::CLAUDE_CODE {
            Some(AgentChatAgent::ClaudeCode)
        } else if *id == AgentProfileId::CODEX {
            Some(AgentChatAgent::Codex)
        } else if *id == AgentProfileId::OPENCODE {
            Some(AgentChatAgent::Opencode)
        } else if *id == AgentProfileId::ANTIGRAVITY {
            Some(AgentChatAgent::Antigravity)
        } else {
            None
        }
    }
}

impl Settings for AgentChatSettings {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        let content = content.agent_chat.clone().unwrap_or_default();
        let permission = content.default_permission.clone().unwrap_or_default();
        let shown = content.agents.clone().unwrap_or_default();
        let mut hidden_agents = HashSet::default();
        for (id, flag) in [
            (AgentProfileId::CLAUDE_CODE, shown.claude_code),
            (AgentProfileId::CODEX, shown.codex),
            (AgentProfileId::OPENCODE, shown.opencode),
            (AgentProfileId::ANTIGRAVITY, shown.antigravity),
        ] {
            if flag == Some(false) {
                hidden_agents.insert(id);
            }
        }
        let default_permissions = HashMap::from_iter([
            (
                AgentProfileId::CLAUDE_CODE,
                claude_permission(permission.claude_code.unwrap_or_default()),
            ),
            (
                AgentProfileId::CODEX,
                codex_permission(permission.codex.unwrap_or_default()),
            ),
            (
                AgentProfileId::OPENCODE,
                opencode_permission(permission.opencode.unwrap_or_default()),
            ),
            (
                AgentProfileId::ANTIGRAVITY,
                antigravity_permission(permission.antigravity.unwrap_or_default()),
            ),
        ]);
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
            steer_while_working: content.while_working.unwrap_or_default()
                == AgentChatWhileWorking::Steer,
            confirm_quit_while_working: content.confirm_quit_while_working.unwrap_or(true),
            prevent_idle_sleep: content.prevent_idle_sleep.unwrap_or(true),
            claude_in_chrome: content.claude_in_chrome.unwrap_or(true),
            commit_message: {
                let commit_message = content.commit_message.unwrap_or_default();
                CommitMessageSettings {
                    agent: commit_message
                        .agent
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

fn claude_permission(mode: ClaudeCodePermissionDefault) -> PermissionMode {
    match mode {
        ClaudeCodePermissionDefault::Ask => PermissionMode::Ask,
        ClaudeCodePermissionDefault::AcceptEdits => PermissionMode::AcceptEdits,
        ClaudeCodePermissionDefault::Auto => PermissionMode::Auto,
        ClaudeCodePermissionDefault::DontAsk => PermissionMode::DontAsk,
        ClaudeCodePermissionDefault::Bypass => PermissionMode::FullAccess,
    }
}

fn codex_permission(mode: CodexPermissionDefault) -> PermissionMode {
    match mode {
        CodexPermissionDefault::ReadOnly => PermissionMode::ReadOnly,
        CodexPermissionDefault::Auto => PermissionMode::Auto,
        CodexPermissionDefault::ApproveForMe => PermissionMode::ApproveForMe,
        CodexPermissionDefault::FullAccess => PermissionMode::FullAccess,
    }
}

fn opencode_permission(mode: OpencodePermissionDefault) -> PermissionMode {
    match mode {
        OpencodePermissionDefault::Ask => PermissionMode::Ask,
        OpencodePermissionDefault::AcceptEdits => PermissionMode::AcceptEdits,
        OpencodePermissionDefault::Auto => PermissionMode::Auto,
        OpencodePermissionDefault::FullAccess => PermissionMode::FullAccess,
    }
}

fn antigravity_permission(mode: AntigravityPermissionDefault) -> PermissionMode {
    match mode {
        AntigravityPermissionDefault::Ask => PermissionMode::Ask,
        AntigravityPermissionDefault::AcceptEdits => PermissionMode::AcceptEdits,
        AntigravityPermissionDefault::Auto => PermissionMode::Auto,
        AntigravityPermissionDefault::FullAccess => PermissionMode::FullAccess,
    }
}
