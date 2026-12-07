use std::sync::Arc;

use agent_chat_settings_content::{AgentPermissionDefault, AgentSettingsDeclaration};
use agent_harness::profiles::{AgentProfilePlugin, permission_choices};
use agent_harness::{
    AgentCapabilities, CommitMessageConfig, HarnessDescriptor, PermissionMode, ReasoningLevel,
    SmallModelHint,
};
use gpui::{App, SharedString};
use i18n::n;
use icons::IconName;
use wu_kernel::{KernelError, PluginId};

use crate::{CODEX_PROFILE_ID, CodexHarness, codex_quota_provider};

gpui::actions!(
    agent_chat,
    [
        /// Starts a new Codex chat.
        #[action(deprecated = "Use agent_chat::NewAgentChat instead")]
        NewCodexChat,
    ]
);

agent_chat_settings_content::declare_agent_settings!(AgentSettingsDeclaration {
    profile_id: "codex",
    key: "codex",
    display_name: n!("Codex"),
    order: 1,
    show_description: n!(
        "Show Codex in the new chat menu and in Continue Saved Chat. At least one agent stays shown."
    ),
    permission_title: n!("Codex Permission"),
    permission_description: n!(
        "The permission mode new Codex chats start with. You can still change it in each chat."
    ),
    permission_defaults: &[
        AgentPermissionDefault::ReadOnly,
        AgentPermissionDefault::Auto,
        AgentPermissionDefault::ApproveForMe,
        AgentPermissionDefault::FullAccess,
    ],
    options: &[],
    earlier_top_level_options: &[],
});

pub const CODEX_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.codex");

pub(crate) fn descriptor() -> HarnessDescriptor {
    use PermissionMode::*;
    HarnessDescriptor::new(CODEX_PROFILE_ID, "Codex", || Arc::new(CodexHarness::new()))
        .with_priority(1)
        .with_icon(IconName::AgentCodex)
        .with_permission_choices(permission_choices(
            &[ReadOnly, Auto, ApproveForMe, FullAccess],
            n!("Works freely in the project, asks to go beyond"),
            n!("No sandbox and no approval requests"),
        ))
        .with_commit_message(CommitMessageConfig {
            small_model: SmallModelHint::CatalogSubstring(SharedString::new_static("mini")),
            permission: ReadOnly,
            reasoning: Some(ReasoningLevel::Low),
        })
        .with_capabilities(AgentCapabilities {
            caps_auto_compact_to_context_window: true,
            steers_slash_commands: true,
            restarts_on_model_change_when_auto_compact: true,
            applies_permission_limits_mid_turn: false,
            ..AgentCapabilities::default()
        })
        .with_quota_provider(codex_quota_provider())
}

/// Adds Codex to the agents Wu can chat with.
pub fn init(cx: &mut App) -> Result<(), KernelError> {
    AgentProfilePlugin::new(CODEX_PLUGIN_ID, descriptor())
        .with_new_chat_action::<NewCodexChat>()
        .start(cx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_keeps_its_identity_and_permissions() {
        let descriptor = descriptor();
        assert_eq!(descriptor.id.as_str(), "codex");
        assert_eq!((descriptor.harness_factory)().id(), CODEX_PROFILE_ID);
        assert_eq!(
            descriptor
                .permission_choices
                .iter()
                .map(|choice| choice.mode)
                .collect::<Vec<_>>(),
            [
                PermissionMode::ReadOnly,
                PermissionMode::Auto,
                PermissionMode::ApproveForMe,
                PermissionMode::FullAccess,
            ]
        );
    }
}
