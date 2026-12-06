use std::sync::Arc;

use gpui::{App, SharedString};
use i18n::n;
use icons::IconName;
use wu_kernel::{KernelError, Plugin, PluginContext, PluginId, PluginManifest};

use crate::{
    AcpHarness, AgentCapabilities, AgentEvent, AgentProfileId, ClaudeHarness, CodexHarness,
    CommitMessageConfig, Harness, HarnessDescriptor, HarnessError, Model, OpencodeHarness,
    PermissionChoice, PermissionMode, ReasoningLevel, RunControls, RunRequest, SmallModelHint,
    SteeringMode, accounts, acp::AcpAgentConfig, antigravity,
};

pub struct UnavailableHarness(pub AgentProfileId);

#[async_trait::async_trait]
impl Harness for UnavailableHarness {
    fn id(&self) -> AgentProfileId {
        self.0.clone()
    }
    fn display_name(&self) -> &str {
        self.0.as_str()
    }
    fn supports_steering(&self) -> bool {
        false
    }
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::TurnBoundary
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[]
    }
    fn installed(&self) -> bool {
        false
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Err(HarnessError::Protocol(
            i18n::t!("Agent profile is unavailable: {profile}", profile = self.0).to_string(),
        ))
    }
    async fn run(
        &self,
        _request: RunRequest,
        _controls: RunControls,
    ) -> Result<futures::stream::BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError>
    {
        Err(HarnessError::Protocol(
            i18n::t!("Agent profile is unavailable: {profile}", profile = self.0).to_string(),
        ))
    }
}

struct BuiltinAgentPlugin {
    plugin_id: PluginId,
    descriptor: HarnessDescriptor,
}

impl Plugin for BuiltinAgentPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(self.plugin_id.clone(), self.descriptor.display_name.clone())
            .requires_shared(&agent_spi::AGENT_REGISTRY_SERVICE)
    }

    fn activate(&self, context: &mut PluginContext<'_>, cx: &mut App) -> anyhow::Result<()> {
        let registry = context.shared(&agent_spi::AGENT_REGISTRY_SERVICE)?;
        agent_spi::register_agent_profile_in(
            &registry,
            context.effects(),
            cx,
            self.descriptor.clone(),
        );
        Ok(())
    }
}

fn choices(
    modes: &[PermissionMode],
    auto: &'static str,
    full: &'static str,
) -> Vec<PermissionChoice> {
    modes
        .iter()
        .copied()
        .map(|mode| {
            let choice = PermissionChoice::standard(mode);
            match mode {
                PermissionMode::Auto => choice.with_description(auto),
                PermissionMode::FullAccess => choice.with_description(full),
                _ => choice,
            }
        })
        .collect()
}

fn builtins() -> Vec<BuiltinAgentPlugin> {
    use PermissionMode::*;
    let claude_choices = vec![
        PermissionChoice::standard(Ask),
        PermissionChoice::standard(AcceptEdits),
        PermissionChoice::standard(Auto)
            .with_description(n!("Approves routine actions, asks about risky ones")),
        PermissionChoice::standard(DontAsk),
        PermissionChoice::standard(FullAccess)
            .with_label_and_description(n!("Bypass"), n!("Skips every permission check")),
    ];
    let common_modes = [Ask, AcceptEdits, Auto, FullAccess];
    let claude = HarnessDescriptor::new(AgentProfileId::CLAUDE_CODE, "Claude Code", || {
        Arc::new(ClaudeHarness::new())
    })
    .with_priority(0)
    .with_icon(IconName::AgentClaude)
    .with_brand_rgb(0xD97757)
    .with_permission_choices(claude_choices)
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
        reports_unavailable_auto_permission: true,
        restarts_after_manual_compact: true,
        skills_from_slash_commands: true,
        is_hidden_slash_command: crate::claude::is_hidden_command,
    })
    .with_quota_provider(accounts::claude_quota_provider());
    let codex = HarnessDescriptor::new(AgentProfileId::CODEX, "Codex", || {
        Arc::new(CodexHarness::new())
    })
    .with_priority(1)
    .with_icon(IconName::AgentCodex)
    .with_permission_choices(choices(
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
    .with_quota_provider(accounts::codex_quota_provider());
    let opencode = HarnessDescriptor::new(AgentProfileId::OPENCODE, "OpenCode", || {
        Arc::new(OpencodeHarness::new())
    })
    .with_priority(2)
    .with_icon(IconName::AgentOpencode)
    .with_permission_choices(choices(
        &common_modes,
        n!("Follows your OpenCode permission settings"),
        n!("Never asks for permission"),
    ))
    .with_capabilities(AgentCapabilities {
        applies_permission_limits_mid_turn: false,
        ..AgentCapabilities::default()
    })
    .with_quota_provider(accounts::opencode_quota_provider());
    let antigravity = HarnessDescriptor::new(AgentProfileId::ANTIGRAVITY, "Antigravity", || {
        Arc::new(AcpHarness::new(&antigravity::ANTIGRAVITY))
    })
    .with_priority(3)
    .with_icon(IconName::AgentAntigravity)
    .with_permission_choices(choices(
        &common_modes,
        n!("Approves edits and safe commands, asks before risky ones"),
        n!("Never asks for permission"),
    ))
    .with_commit_message(CommitMessageConfig {
        small_model: SmallModelHint::CatalogSubstring(SharedString::new_static("flash")),
        permission: Ask,
        reasoning: Some(ReasoningLevel::Low),
    })
    .with_capabilities(AgentCapabilities::default())
    .with_quota_provider(accounts::antigravity_quota_provider());
    [
        (PluginId::new_static("wu.agent.claude"), claude),
        (PluginId::new_static("wu.agent.codex"), codex),
        (PluginId::new_static("wu.agent.opencode"), opencode),
        (PluginId::new_static("wu.agent.antigravity"), antigravity),
    ]
    .into_iter()
    .map(|(plugin_id, descriptor)| BuiltinAgentPlugin {
        plugin_id,
        descriptor,
    })
    .collect()
}

/// Config-driven [`Plugin`] registering an ACP-compatible agent profile in [`agent_spi::AgentRegistry`].
pub struct AcpAgentPlugin {
    plugin_id: PluginId,
    descriptor: HarnessDescriptor,
}

impl AcpAgentPlugin {
    pub fn new(plugin_id: PluginId, config: AcpAgentConfig) -> Self {
        let profile_id = config.id.clone();
        let display_name = SharedString::from(config.name.clone());
        let permission_choices = config
            .permission_choices
            .iter()
            .copied()
            .map(PermissionChoice::standard)
            .collect();
        let descriptor = HarnessDescriptor::new(profile_id, display_name, move || {
            Arc::new(AcpHarness::from_config(config.clone()))
        })
        .with_permission_choices(permission_choices);
        Self {
            plugin_id,
            descriptor,
        }
    }

    pub fn with_descriptor(
        mut self,
        customize: impl FnOnce(HarnessDescriptor) -> HarnessDescriptor,
    ) -> Self {
        self.descriptor = customize(self.descriptor);
        self
    }
}

impl Plugin for AcpAgentPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(self.plugin_id.clone(), self.descriptor.display_name.clone())
            .requires_shared(&agent_spi::AGENT_REGISTRY_SERVICE)
    }

    fn activate(&self, context: &mut PluginContext<'_>, cx: &mut App) -> anyhow::Result<()> {
        let registry = context.shared(&agent_spi::AGENT_REGISTRY_SERVICE)?;
        agent_spi::register_agent_profile_in(
            &registry,
            context.effects(),
            cx,
            self.descriptor.clone(),
        );
        Ok(())
    }
}

pub fn init(cx: &mut App) -> Result<(), KernelError> {
    agent_spi::ensure_agent_registry(cx);
    let kernel = wu_kernel::init(cx);
    for plugin in builtins() {
        let plugin_id = plugin.plugin_id.clone();
        match kernel.register(plugin) {
            Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
            Err(error) => return Err(error),
        }
        if !kernel.is_active(&plugin_id) {
            kernel.activate_plugin(&plugin_id, cx)?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builtins_preserve_profile_identity_and_permissions() {
        let profiles = builtins();
        let expected = [
            (
                AgentProfileId::CLAUDE_CODE,
                vec![
                    PermissionMode::Ask,
                    PermissionMode::AcceptEdits,
                    PermissionMode::Auto,
                    PermissionMode::DontAsk,
                    PermissionMode::FullAccess,
                ],
            ),
            (
                AgentProfileId::CODEX,
                vec![
                    PermissionMode::ReadOnly,
                    PermissionMode::Auto,
                    PermissionMode::ApproveForMe,
                    PermissionMode::FullAccess,
                ],
            ),
            (
                AgentProfileId::OPENCODE,
                vec![
                    PermissionMode::Ask,
                    PermissionMode::AcceptEdits,
                    PermissionMode::Auto,
                    PermissionMode::FullAccess,
                ],
            ),
            (
                AgentProfileId::ANTIGRAVITY,
                vec![
                    PermissionMode::Ask,
                    PermissionMode::AcceptEdits,
                    PermissionMode::Auto,
                    PermissionMode::FullAccess,
                ],
            ),
        ];
        assert_eq!(profiles.len(), expected.len());
        for (plugin, (id, modes)) in profiles.iter().zip(expected) {
            assert_eq!(plugin.descriptor.id, id);
            assert_eq!((plugin.descriptor.harness_factory)().id(), id);
            assert_eq!(
                plugin
                    .descriptor
                    .permission_choices
                    .iter()
                    .map(|choice| choice.mode)
                    .collect::<Vec<_>>(),
                modes
            );
        }
    }

    #[gpui::test]
    fn builtins_register_and_unload_independently(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| init(cx).expect("initialize agent profiles"));
        cx.update(|cx| {
            let registry = agent_spi::agent_registry(cx);
            assert_eq!(
                registry.profile_ids(),
                vec![
                    AgentProfileId::CLAUDE_CODE,
                    AgentProfileId::CODEX,
                    AgentProfileId::OPENCODE,
                    AgentProfileId::ANTIGRAVITY
                ]
            );
            wu_kernel::init(cx)
                .deactivate_plugin(&PluginId::new_static("wu.agent.codex"), cx)
                .expect("deactivate Codex");
            assert!(!registry.contains(&AgentProfileId::CODEX));
            assert!(registry.contains(&AgentProfileId::CLAUDE_CODE));
            init(cx).expect("reactivate agent profiles");
            assert!(registry.contains(&AgentProfileId::CODEX));
        });
    }
}
