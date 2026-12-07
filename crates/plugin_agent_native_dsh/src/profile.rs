use std::sync::Arc;

use agent_spi::{
    AGENT_REGISTRY_SERVICE, AgentEvent, AgentLoop, AgentProfileId, Harness, HarnessDescriptor,
    HarnessError, Model, ModelCatalog, ModelProvider, PermissionChoice, PermissionMode,
    ReasoningLevel, RunControls, RunRequest, SessionEnvironment, SteeringMode,
    register_agent_profile_in,
};
use anyhow::Result;
use async_trait::async_trait;
use futures::stream::BoxStream;
use gpui::{App, SharedString};
use i18n::n;
use wu_kernel::{Plugin, PluginContext, PluginId, PluginManifest};

use crate::NativeAgentLoop;

type SessionLoopFactory = Arc<dyn Fn() -> Arc<dyn AgentLoop> + Send + Sync>;

pub struct NativeAgentPlugin {
    descriptor: HarnessDescriptor,
}

impl NativeAgentPlugin {
    pub fn new<Loop: NativeAgentLoop>(
        profile_id: AgentProfileId,
        display_name: SharedString,
        provider: Arc<dyn ModelProvider>,
        agent_loop: Arc<Loop>,
    ) -> Self {
        let new_session: SessionLoopFactory =
            Arc::new(move || Arc::new(agent_loop.new_session()) as Arc<dyn AgentLoop>);
        let harness = Arc::new(NativeHarness {
            profile_id: profile_id.clone(),
            display_name: display_name.clone(),
            provider,
            new_session: new_session.clone(),
        });
        let descriptor = HarnessDescriptor::new(profile_id, display_name, move || harness.clone())
            .with_permission_choices(
                [
                    PermissionMode::Ask,
                    PermissionMode::ReadOnly,
                    PermissionMode::AcceptEdits,
                    PermissionMode::FullAccess,
                ]
                .into_iter()
                .map(|mode| match mode {
                    // The native agent refuses changes outright in read-only mode instead of asking.
                    PermissionMode::ReadOnly => PermissionChoice::standard(mode)
                        .with_description(n!("Reads files, never changes anything")),
                    _ => PermissionChoice::standard(mode),
                })
                .collect(),
            )
            .with_loop_factory(move |_| new_session());
        Self { descriptor }
    }
}

impl Plugin for NativeAgentPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            PluginId::new_static("wu.agent.native"),
            self.descriptor.display_name.clone(),
        )
        .requires_shared(&AGENT_REGISTRY_SERVICE)
    }

    fn activate(&self, context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
        let registry = context.shared(&AGENT_REGISTRY_SERVICE)?;
        register_agent_profile_in(&registry, context.effects(), cx, self.descriptor.clone());
        Ok(())
    }
}

struct NativeHarness {
    profile_id: AgentProfileId,
    display_name: SharedString,
    provider: Arc<dyn ModelProvider>,
    new_session: SessionLoopFactory,
}

#[async_trait]
impl Harness for NativeHarness {
    fn id(&self) -> AgentProfileId {
        self.profile_id.clone()
    }

    fn display_name(&self) -> &str {
        self.display_name.as_str()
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

    fn permission_choices(&self) -> &[PermissionMode] {
        &[
            PermissionMode::Ask,
            PermissionMode::ReadOnly,
            PermissionMode::AcceptEdits,
            PermissionMode::FullAccess,
        ]
    }

    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        Ok(self.model_catalog(false).await?.models)
    }

    async fn model_catalog(&self, force: bool) -> Result<ModelCatalog, HarnessError> {
        let models = self.provider.list_models(force).await.map_err(|error| {
            HarnessError::Protocol(util::redact::redact_secrets(&util::redact::redact_command(
                &error.to_string(),
            )))
        })?;
        Ok(ModelCatalog {
            models,
            source: "live",
        })
    }

    async fn run(
        &self,
        request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        (self.new_session)()
            .execute_run(
                self.profile_id.clone(),
                request,
                Arc::new(SessionEnvironment::default()),
                controls,
            )
            .await
    }
}
