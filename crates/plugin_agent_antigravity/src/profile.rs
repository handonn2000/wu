use std::sync::Arc;

use agent_chat_settings_content::{AgentPermissionDefault, AgentSettingsDeclaration};
use agent_harness::accounts::UnmanagedAccountQuotaProvider;
use agent_harness::profiles::{AgentProfilePlugin, permission_choices};
use agent_harness::{
    AcpHarness, AgentCapabilities, CommitMessageConfig, HarnessDescriptor, PermissionMode,
    ReasoningLevel, SmallModelHint,
};
use gpui::{App, SharedString};
use i18n::n;
use icons::IconName;
use wu_kernel::{KernelError, PluginId};

use crate::{ANTIGRAVITY, ANTIGRAVITY_PROFILE_ID};

gpui::actions!(
    agent_chat,
    [
        /// Starts a new Antigravity chat.
        #[action(deprecated = "Use agent_chat::NewAgentChat instead")]
        NewAntigravityChat,
    ]
);

agent_chat_settings_content::declare_agent_settings!(AgentSettingsDeclaration {
    profile_id: "antigravity",
    key: "antigravity",
    display_name: n!("Antigravity"),
    order: 3,
    show_description: n!(
        "Show Antigravity in the new chat menu and in Continue Saved Chat. At least one agent stays shown."
    ),
    permission_title: n!("Antigravity Permission"),
    permission_description: n!(
        "The permission mode new Antigravity chats start with. You can still change it in each chat."
    ),
    permission_defaults: &[
        AgentPermissionDefault::Ask,
        AgentPermissionDefault::AcceptEdits,
        AgentPermissionDefault::Auto,
        AgentPermissionDefault::FullAccess,
    ],
    options: &[],
    earlier_top_level_options: &[],
});

pub const ANTIGRAVITY_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.antigravity");

const NO_ACCOUNTS: &str =
    n!("Antigravity manages its own Google sign-in (`agy`); Wu can't switch it");
const NO_USAGE: &str = n!("Antigravity doesn't report plan usage");

pub(crate) fn descriptor() -> HarnessDescriptor {
    use PermissionMode::*;
    HarnessDescriptor::new(ANTIGRAVITY_PROFILE_ID, "Antigravity", || {
        Arc::new(AcpHarness::new(&ANTIGRAVITY))
    })
    .with_priority(3)
    .with_icon(IconName::AgentAntigravity)
    .with_permission_choices(permission_choices(
        &[Ask, AcceptEdits, Auto, FullAccess],
        n!("Approves edits and safe commands, asks before risky ones"),
        n!("Never asks for permission"),
    ))
    .with_commit_message(CommitMessageConfig {
        small_model: SmallModelHint::CatalogSubstring(SharedString::new_static("flash")),
        permission: Ask,
        reasoning: Some(ReasoningLevel::Low),
    })
    .with_capabilities(AgentCapabilities::default())
    .with_quota_provider(Arc::new(UnmanagedAccountQuotaProvider::new(
        ANTIGRAVITY_PROFILE_ID,
        NO_ACCOUNTS,
        NO_USAGE,
    )))
}

/// Adds Antigravity to the agents Wu can chat with.
pub fn init(cx: &mut App) -> Result<(), KernelError> {
    AgentProfilePlugin::new(ANTIGRAVITY_PLUGIN_ID, descriptor())
        .with_new_chat_action::<NewAntigravityChat>()
        .start(cx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn antigravity_keeps_its_identity_and_permissions() {
        let descriptor = descriptor();
        assert_eq!(descriptor.id.as_str(), "antigravity");
        assert_eq!((descriptor.harness_factory)().id(), ANTIGRAVITY_PROFILE_ID);
        assert_eq!(
            descriptor
                .permission_choices
                .iter()
                .map(|choice| choice.mode)
                .collect::<Vec<_>>(),
            [
                PermissionMode::Ask,
                PermissionMode::AcceptEdits,
                PermissionMode::Auto,
                PermissionMode::FullAccess,
            ]
        );
    }
}
