use std::sync::Arc;

use agent_chat_settings_content::{AgentPermissionDefault, AgentSettingsDeclaration};
use agent_harness::accounts::UnmanagedAccountQuotaProvider;
use agent_harness::profiles::{AgentProfilePlugin, permission_choices};
use agent_harness::{AgentCapabilities, HarnessDescriptor, PermissionMode};
use gpui::App;
use i18n::n;
use icons::IconName;
use wu_kernel::{KernelError, PluginId};

use crate::{OPENCODE_PROFILE_ID, OpencodeHarness};

gpui::actions!(
    agent_chat,
    [
        /// Starts a new OpenCode chat.
        #[action(deprecated = "Use agent_chat::NewAgentChat instead")]
        NewOpencodeChat,
    ]
);

agent_chat_settings_content::declare_agent_settings!(AgentSettingsDeclaration {
    profile_id: "opencode",
    key: "opencode",
    display_name: n!("OpenCode"),
    order: 2,
    show_description: n!(
        "Show OpenCode in the new chat menu and in Continue Saved Chat. At least one agent stays shown."
    ),
    permission_title: n!("OpenCode Permission"),
    permission_description: n!(
        "The permission mode new OpenCode chats start with. You can still change it in each chat."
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

pub const OPENCODE_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.opencode");

const NO_ACCOUNTS: &str =
    n!("OpenCode manages its own provider logins (`opencode auth login`); Wu can't switch them");
const NO_USAGE: &str = n!("OpenCode doesn't report plan usage");

pub(crate) fn descriptor() -> HarnessDescriptor {
    use PermissionMode::*;
    HarnessDescriptor::new(OPENCODE_PROFILE_ID, "OpenCode", || {
        Arc::new(OpencodeHarness::new())
    })
    .with_priority(2)
    .with_icon(IconName::AgentOpencode)
    .with_permission_choices(permission_choices(
        &[Ask, AcceptEdits, Auto, FullAccess],
        n!("Follows your OpenCode permission settings"),
        n!("Never asks for permission"),
    ))
    .with_capabilities(AgentCapabilities {
        applies_permission_limits_mid_turn: false,
        ..AgentCapabilities::default()
    })
    .with_quota_provider(Arc::new(UnmanagedAccountQuotaProvider::new(
        OPENCODE_PROFILE_ID,
        NO_ACCOUNTS,
        NO_USAGE,
    )))
}

/// Adds OpenCode to the agents Wu can chat with.
pub fn init(cx: &mut App) -> Result<(), KernelError> {
    AgentProfilePlugin::new(OPENCODE_PLUGIN_ID, descriptor())
        .with_new_chat_action::<NewOpencodeChat>()
        .start(cx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_keeps_its_identity_and_permissions() {
        let descriptor = descriptor();
        assert_eq!(descriptor.id.as_str(), "opencode");
        assert_eq!((descriptor.harness_factory)().id(), OPENCODE_PROFILE_ID);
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

    #[test]
    fn saved_chats_and_settings_keep_naming_opencode() {
        for spelling in ["opencode", "open_code", "open-code"] {
            let parsed: agent_harness::AgentProfileId =
                serde_json::from_value(serde_json::json!(spelling)).unwrap();
            assert_eq!(parsed, OPENCODE_PROFILE_ID);
            assert_eq!(parsed.legacy_meta_slug(), "opencode");
        }
    }
}
