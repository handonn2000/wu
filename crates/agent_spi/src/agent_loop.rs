use std::{collections::BTreeMap, path::Path, sync::Arc};

use anyhow::Result;
use async_trait::async_trait;
use futures::{StreamExt as _, stream::BoxStream};
use gpui::{App, SharedString};
use i18n::n;
use parking_lot::RwLock;
use wu_kernel::{
    EffectScope, KernelError, Plugin, PluginContext, PluginId, PluginManifest, SharedServiceKey,
};

use crate::{
    AgentEvent, AgentProfileId, Harness, HarnessError, PermissionMode, RunControls, RunRequest,
    SteeringMode, ToolCall,
};

#[derive(Clone, Debug)]
pub struct TurnEnvelope {
    pub profile_id: AgentProfileId,
    pub request: RunRequest,
}

#[derive(Clone, Debug)]
pub struct StepContext {
    pub profile_id: AgentProfileId,
    pub step_index: usize,
    pub model: Option<String>,
    pub permission: PermissionMode,
}

#[derive(Clone, Debug)]
pub struct PendingToolCall {
    pub profile_id: AgentProfileId,
    pub tool_id: String,
    pub call: ToolCall,
    pub permission: PermissionMode,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MiddlewareDecision {
    Continue,
    Abort { reason: String },
}

/// Pluggable turn/step/tool/event interceptor seam (Cordis `agent/pre-step` equivalent).
#[async_trait]
pub trait AgentMiddleware: Send + Sync + 'static {
    fn id(&self) -> &str {
        std::any::type_name::<Self>()
    }

    fn priority(&self) -> i32 {
        0
    }

    async fn on_pre_turn(
        &self,
        _turn: &mut TurnEnvelope,
    ) -> std::result::Result<MiddlewareDecision, HarnessError> {
        Ok(MiddlewareDecision::Continue)
    }

    async fn on_pre_step(
        &self,
        _step: &mut StepContext,
    ) -> std::result::Result<MiddlewareDecision, HarnessError> {
        Ok(MiddlewareDecision::Continue)
    }

    async fn on_pre_tool_call(
        &self,
        _call: &mut PendingToolCall,
    ) -> std::result::Result<MiddlewareDecision, HarnessError> {
        Ok(MiddlewareDecision::Continue)
    }

    async fn on_post_event(
        &self,
        _profile_id: &AgentProfileId,
        _event: &mut AgentEvent,
    ) -> std::result::Result<(), HarnessError> {
        Ok(())
    }
}

#[derive(Default)]
struct MiddlewareRegistryState {
    next_sequence: usize,
    by_order: BTreeMap<(i32, usize), Arc<dyn AgentMiddleware>>,
}

/// Thread-safe registry of active [`AgentMiddleware`] interceptors ordered by `(priority, sequence)`.
#[derive(Default)]
pub struct AgentMiddlewareRegistry {
    state: RwLock<MiddlewareRegistryState>,
}

impl AgentMiddlewareRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, middleware: Arc<dyn AgentMiddleware>) -> (i32, usize) {
        let mut state = self.state.write();
        let sequence = state.next_sequence;
        state.next_sequence += 1;
        let key = (middleware.priority(), sequence);
        state.by_order.insert(key, middleware);
        key
    }

    pub fn remove_by_key(&self, key: (i32, usize)) -> bool {
        self.state.write().by_order.remove(&key).is_some()
    }

    pub fn middlewares(&self) -> Vec<Arc<dyn AgentMiddleware>> {
        self.state.read().by_order.values().cloned().collect()
    }

    pub fn is_empty(&self) -> bool {
        self.state.read().by_order.is_empty()
    }
}

/// Shared service key for [`AgentMiddlewareRegistry`].
pub const AGENT_MIDDLEWARE_SERVICE: SharedServiceKey<AgentMiddlewareRegistry> =
    SharedServiceKey::new("wu.agent.middleware");

const AGENT_MIDDLEWARE_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.middleware");

struct AgentMiddlewareCorePlugin {
    registry: Arc<AgentMiddlewareRegistry>,
}

impl Plugin for AgentMiddlewareCorePlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            AGENT_MIDDLEWARE_PLUGIN_ID,
            SharedString::new_static(n!("Agent Chat")),
        )
        .provides_shared(&AGENT_MIDDLEWARE_SERVICE)
        .with_reloadable(false)
    }

    fn activate(&self, plugin_context: &mut PluginContext<'_>, _cx: &mut App) -> Result<()> {
        plugin_context.provide_shared(&AGENT_MIDDLEWARE_SERVICE, self.registry.clone())?;
        Ok(())
    }
}

pub fn ensure_agent_middleware_registry(cx: &mut App) -> Arc<AgentMiddlewareRegistry> {
    let kernel = wu_kernel::init(cx);
    if let Some(existing) = kernel.try_shared(&AGENT_MIDDLEWARE_SERVICE) {
        return existing;
    }
    let registry = Arc::new(AgentMiddlewareRegistry::new());
    match kernel.register(AgentMiddlewareCorePlugin {
        registry: registry.clone(),
    }) {
        Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => log::error!("failed to register agent middleware plugin: {error}"),
    }
    if let Err(error) = kernel.activate_plugin(&AGENT_MIDDLEWARE_PLUGIN_ID, cx) {
        log::error!("failed to activate agent middleware plugin: {error}");
    }
    kernel
        .try_shared(&AGENT_MIDDLEWARE_SERVICE)
        .unwrap_or(registry)
}

pub fn agent_middleware_registry(cx: &App) -> Arc<AgentMiddlewareRegistry> {
    wu_kernel::PluginRegistry::try_global(cx)
        .and_then(|kernel| kernel.try_shared(&AGENT_MIDDLEWARE_SERVICE))
        .unwrap_or_else(|| Arc::new(AgentMiddlewareRegistry::new()))
}

pub fn register_agent_middleware_in(
    registry: &Arc<AgentMiddlewareRegistry>,
    effects: &mut EffectScope,
    middleware: Arc<dyn AgentMiddleware>,
) {
    let key = registry.insert(middleware);
    let registry_for_cleanup = registry.clone();
    effects.effect(move |_cx| {
        registry_for_cleanup.remove_by_key(key);
    });
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LoopCapabilities {
    pub supports_steering: bool,
    pub steering_mode: SteeringMode,
    pub stops_turn_in_place: bool,
}

#[derive(Clone, Default)]
pub struct SessionEnvironment {
    pub middlewares: Vec<Arc<dyn AgentMiddleware>>,
    pub tools: Vec<Arc<dyn crate::AgentTool>>,
    pub sandbox_selection: Option<Arc<crate::SandboxSelection>>,
}

impl SessionEnvironment {
    pub fn new(middlewares: Vec<Arc<dyn AgentMiddleware>>) -> Self {
        Self {
            middlewares,
            tools: Vec::new(),
            sandbox_selection: None,
        }
    }

    pub fn from_app(cx: &App) -> Self {
        Self {
            middlewares: agent_middleware_registry(cx).middlewares(),
            tools: Vec::new(),
            sandbox_selection: None,
        }
    }
}

/// Pluggable agent execution loop seam decoupling session state from CLI vs. in-process engines.
#[async_trait]
pub trait AgentLoop: Send + Sync + 'static {
    fn loop_id(&self) -> &str;

    fn capabilities(&self) -> LoopCapabilities;

    /// The sandbox a loop that runs workspace tools itself uses until the session picks another.
    /// Loops that leave tools to an external agent return `None`, and get no workspace tools.
    fn default_sandbox(
        &self,
        _working_directory: &Path,
    ) -> Option<Arc<dyn crate::SandboxProvider>> {
        None
    }

    async fn execute_run(
        &self,
        profile_id: AgentProfileId,
        request: RunRequest,
        environment: Arc<SessionEnvironment>,
        controls: RunControls,
    ) -> std::result::Result<
        BoxStream<'static, std::result::Result<AgentEvent, HarnessError>>,
        HarnessError,
    >;
}

pub type AgentLoopFactory = Arc<dyn Fn(Arc<dyn Harness>) -> Arc<dyn AgentLoop> + Send + Sync>;

/// Execution loop adapter wrapping external CLI/ACP [`Harness`] implementations verbatim while
/// running registered [`AgentMiddleware`] hooks on turn start, tool calls, and emitted events.
pub struct ExternalCliAgentLoop {
    harness: Arc<dyn Harness>,
}

impl ExternalCliAgentLoop {
    pub fn new(harness: Arc<dyn Harness>) -> Self {
        Self { harness }
    }

    pub fn harness(&self) -> &Arc<dyn Harness> {
        &self.harness
    }
}

#[async_trait]
impl AgentLoop for ExternalCliAgentLoop {
    fn loop_id(&self) -> &str {
        "external-cli"
    }

    fn capabilities(&self) -> LoopCapabilities {
        LoopCapabilities {
            supports_steering: self.harness.supports_steering(),
            steering_mode: self.harness.steering_mode(),
            stops_turn_in_place: self.harness.stops_turn_in_place(),
        }
    }

    async fn execute_run(
        &self,
        profile_id: AgentProfileId,
        request: RunRequest,
        environment: Arc<SessionEnvironment>,
        controls: RunControls,
    ) -> std::result::Result<
        BoxStream<'static, std::result::Result<AgentEvent, HarnessError>>,
        HarnessError,
    > {
        let mut envelope = TurnEnvelope {
            profile_id: profile_id.clone(),
            request,
        };
        for middleware in &environment.middlewares {
            if let MiddlewareDecision::Abort { reason } =
                middleware.on_pre_turn(&mut envelope).await?
            {
                return Err(HarnessError::Protocol(reason));
            }
        }
        let permission_rx = controls.permission.clone();
        let stream = self.harness.run(envelope.request, controls).await?;
        if environment.middlewares.is_empty() {
            return Ok(stream);
        }

        let intercepted = futures::stream::unfold(
            (stream, environment, profile_id, permission_rx, false),
            |(mut stream, environment, profile_id, permission_rx, terminated)| async move {
                if terminated {
                    return None;
                }
                let item = stream.next().await?;
                match item {
                    Ok(mut event) => {
                        if let AgentEvent::ToolCall {
                            ref id,
                            ref mut call,
                        } = event
                        {
                            let mut pending = PendingToolCall {
                                profile_id: profile_id.clone(),
                                tool_id: id.clone(),
                                call: call.clone(),
                                permission: *permission_rx.borrow(),
                            };
                            for middleware in &environment.middlewares {
                                match middleware.on_pre_tool_call(&mut pending).await {
                                    Ok(MiddlewareDecision::Continue) => {}
                                    Ok(MiddlewareDecision::Abort { reason }) => {
                                        return Some((
                                            Err(HarnessError::Protocol(reason)),
                                            (stream, environment, profile_id, permission_rx, true),
                                        ));
                                    }
                                    Err(error) => {
                                        return Some((
                                            Err(error),
                                            (stream, environment, profile_id, permission_rx, true),
                                        ));
                                    }
                                }
                            }
                            *call = pending.call;
                        }
                        for middleware in &environment.middlewares {
                            if let Err(error) =
                                middleware.on_post_event(&profile_id, &mut event).await
                            {
                                return Some((
                                    Err(error),
                                    (stream, environment, profile_id, permission_rx, true),
                                ));
                            }
                        }
                        Some((
                            Ok(event),
                            (stream, environment, profile_id, permission_rx, false),
                        ))
                    }
                    Err(error) => Some((
                        Err(error),
                        (stream, environment, profile_id, permission_rx, false),
                    )),
                }
            },
        );
        Ok(Box::pin(intercepted))
    }
}
