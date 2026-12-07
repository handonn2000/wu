use std::sync::Arc;

use agent_harness::profiles::AgentProfilePlugin;
use agent_harness::{
    AgentCapabilities, CommitMessageConfig, HarnessDescriptor, PermissionChoice, PermissionMode,
    ReasoningLevel, SmallModelHint,
};
use gpui::{App, SharedString};
use i18n::n;
use icons::IconName;
use wu_kernel::{KernelError, PluginId};

use agent_chat_settings_content::{
    AgentOptionDeclaration, AgentPermissionDefault, AgentSettingsDeclaration,
};

use crate::{
    CLAUDE_CODE_PROFILE_ID, CLAUDE_IN_CHROME_OPTION, ClaudeHarness, claude_quota_provider,
    is_hidden_command,
};

gpui::actions!(
    agent_chat,
    [
        /// Starts a new Claude Code chat.
        #[action(deprecated = "Use agent_chat::NewAgentChat instead")]
        NewClaudeChat,
    ]
);

agent_chat_settings_content::declare_agent_settings!(AgentSettingsDeclaration {
    profile_id: "claude-code",
    key: "claude_code",
    display_name: n!("Claude Code"),
    order: 0,
    show_description: n!(
        "Show Claude Code in the new chat menu and in Continue Saved Chat. At least one agent stays shown."
    ),
    permission_title: n!("Claude Code Permission"),
    permission_description: n!(
        "The permission mode new Claude Code chats start with. You can still change it in each chat."
    ),
    permission_defaults: &[
        AgentPermissionDefault::Ask,
        AgentPermissionDefault::AcceptEdits,
        AgentPermissionDefault::Auto,
        AgentPermissionDefault::DontAsk,
        AgentPermissionDefault::Bypass,
    ],
    options: &[AgentOptionDeclaration {
        key: CLAUDE_IN_CHROME_OPTION,
        title: n!("Claude in Chrome"),
        description: n!(
            "Let Claude Code chats use your Chrome browser through the Claude in Chrome extension. Applies from the next message."
        ),
        default: true,
    }],
    earlier_top_level_options: &[CLAUDE_IN_CHROME_OPTION],
});

pub const CLAUDE_CODE_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.claude");

pub(crate) fn descriptor() -> HarnessDescriptor {
    use PermissionMode::*;
    HarnessDescriptor::new(CLAUDE_CODE_PROFILE_ID, "Claude Code", || {
        Arc::new(ClaudeHarness::new())
    })
    .with_priority(0)
    .with_icon(IconName::AgentClaude)
    .with_brand_rgb(0xD97757)
    .with_permission_choices(vec![
        PermissionChoice::standard(Ask),
        PermissionChoice::standard(AcceptEdits),
        PermissionChoice::standard(Auto)
            .with_description(n!("Approves routine actions, asks about risky ones")),
        PermissionChoice::standard(DontAsk),
        PermissionChoice::standard(FullAccess)
            .with_label_and_description(n!("Bypass"), n!("Skips every permission check")),
    ])
    .with_commit_message(CommitMessageConfig {
        small_model: SmallModelHint::FixedModelId(SharedString::new_static("haiku")),
        permission: Ask,
        reasoning: Some(ReasoningLevel::Low),
    })
    .with_capabilities(AgentCapabilities {
        caps_auto_compact_to_context_window: false,
        steers_slash_commands: false,
        restarts_on_model_change_when_auto_compact: false,
        applies_permission_limits_mid_turn: true,
        unavailable_auto_permission_notice: Some(n!(
            "Auto mode isn't available here, so Claude will ask before acting. It's off with fast mode, and on some plans and models."
        )),
        restarts_after_manual_compact: true,
        skills_from_slash_commands: true,
        is_hidden_slash_command: is_hidden_command,
    })
    .with_quota_provider(claude_quota_provider())
}

/// Adds Claude Code to the agents Wu can chat with.
pub fn init(cx: &mut App) -> Result<(), KernelError> {
    AgentProfilePlugin::new(CLAUDE_CODE_PLUGIN_ID, descriptor())
        .with_new_chat_action::<NewClaudeChat>()
        .start(cx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_code_keeps_its_identity_and_permissions() {
        let descriptor = descriptor();
        assert_eq!(descriptor.id, CLAUDE_CODE_PROFILE_ID);
        assert_eq!(descriptor.id.as_str(), "claude-code");
        assert_eq!((descriptor.harness_factory)().id(), CLAUDE_CODE_PROFILE_ID);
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
                PermissionMode::DontAsk,
                PermissionMode::FullAccess,
            ]
        );
    }

    #[test]
    fn saved_chats_and_settings_keep_naming_claude_code() {
        for spelling in ["claude", "claude_code", "claude-code"] {
            let parsed: agent_harness::AgentProfileId =
                serde_json::from_value(serde_json::json!(spelling)).unwrap();
            assert_eq!(parsed, CLAUDE_CODE_PROFILE_ID);
            assert_eq!(parsed.legacy_meta_slug(), "claude");
        }
    }
}
