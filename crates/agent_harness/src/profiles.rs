use std::sync::Arc;

use gpui::{App, SharedString};
use wu_kernel::{KernelError, Plugin, PluginContext, PluginId, PluginManifest};

use crate::{
    AcpHarness, AgentEvent, AgentProfileId, Harness, HarnessDescriptor, HarnessError, Model,
    PermissionChoice, PermissionMode, ReasoningLevel, RunControls, RunRequest, SteeringMode,
    acp::AcpAgentConfig,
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

/// Registers one agent profile while it is active, so that deactivating it removes the agent.
pub struct AgentProfilePlugin {
    plugin_id: PluginId,
    descriptor: HarnessDescriptor,
    route_new_chat_action: Option<fn(AgentProfileId, &mut App)>,
}

impl AgentProfilePlugin {
    pub fn new(plugin_id: PluginId, descriptor: HarnessDescriptor) -> Self {
        Self {
            plugin_id,
            descriptor,
            route_new_chat_action: None,
        }
    }

    /// Keeps the agent's own new chat action working for keybindings that still name it.
    pub fn with_new_chat_action<A: gpui::Action>(mut self) -> Self {
        self.route_new_chat_action = Some(agent_spi::route_new_chat_action::<A>);
        self
    }

    pub fn descriptor(&self) -> &HarnessDescriptor {
        &self.descriptor
    }

    /// Registers the plugin with the kernel, unless it already is, and activates it.
    pub fn start(self, cx: &mut App) -> Result<(), KernelError> {
        agent_spi::ensure_agent_registry(cx);
        let kernel = wu_kernel::init(cx);
        let plugin_id = self.plugin_id.clone();
        let profile_id = self.descriptor.id.clone();
        let route_new_chat_action = self.route_new_chat_action;
        match kernel.register(self) {
            Ok(()) => {
                if let Some(route_new_chat_action) = route_new_chat_action {
                    route_new_chat_action(profile_id, cx);
                }
            }
            Err(KernelError::DuplicatePlugin { .. }) => {}
            Err(error) => return Err(error),
        }
        if !kernel.is_active(&plugin_id) {
            kernel.activate_plugin(&plugin_id, cx)?;
        }
        Ok(())
    }
}

impl Plugin for AgentProfilePlugin {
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

/// The given permission modes, with the descriptions an agent gives `Auto` and `FullAccess`.
pub fn permission_choices(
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
