use std::{collections::BTreeMap, path::Path, sync::Arc};

use agent_spi::{
    AgentEvent, AgentLoop, AgentMiddleware, AgentProfileId, AgentTool, DoneStatus, HarnessError,
    LoopCapabilities, MiddlewareDecision, ModelCompletionRequest, ModelFinishReason, ModelMessage,
    ModelProvider, ModelStreamChunk, ModelToolCall, ModelToolDefinition, PendingToolCall,
    PermissionMode, RunControls, RunRequest, SandboxProvider, SandboxSelection, SessionEnvironment,
    SteeringMode, StepContext, ToolExecutionContext, ToolPermissionRequirement, TurnEnvelope,
    TurnSettings, UserInputQuestion,
};
use anyhow::{Result, anyhow, bail};
use gpui::{App, SharedString};
use util::redact::{redact_command, redact_secrets};
use wu_kernel::{KernelError, PluginId};

mod deepseek;
mod profile;
mod programmatic;
mod sandbox;
use async_trait::async_trait;
pub use deepseek::DeepSeekProvider;
use futures::{
    FutureExt as _, SinkExt as _, StreamExt as _,
    channel::mpsc,
    stream::{self, BoxStream},
};
pub use profile::NativeAgentPlugin;
pub use programmatic::{PROGRAMMATIC_TOOL_LOOP_ID, ProgrammaticToolLoop};
pub use sandbox::{
    DevContainerSandbox, LocalHostSandbox, ReadSandboxFile, RemoteSshSandbox, WorktreeJailedSandbox,
};

pub const NATIVE_REACT_LOOP_ID: &str = "native-react";

pub(crate) const NATIVE_AGENT_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.native");

/// Registers the DeepSeek agent when `WU_NATIVE_DEEPSEEK_API_KEY` is set.
pub fn init(cx: &mut App) -> Result<()> {
    let Ok(api_key) = std::env::var("WU_NATIVE_DEEPSEEK_API_KEY") else {
        return Ok(());
    };
    let kernel = wu_kernel::init(cx);
    if kernel.is_active(&NATIVE_AGENT_PLUGIN_ID) {
        return Ok(());
    }
    agent_spi::ensure_agent_registry(cx);
    let model =
        std::env::var("WU_NATIVE_DEEPSEEK_MODEL").unwrap_or_else(|_| "deepseek-flash".into());
    let provider = Arc::new(DeepSeekProvider::new(cx.http_client(), api_key, model)?);
    let tools = [Arc::new(ReadSandboxFile) as Arc<dyn AgentTool>];
    let programmatic = std::env::var("WU_NATIVE_DEEPSEEK_LOOP")
        .is_ok_and(|selected| selected == PROGRAMMATIC_TOOL_LOOP_ID);
    let profile_id = AgentProfileId::new_static("dsh-native");
    let display_name = SharedString::new_static("DeepSeek");
    let plugin = if programmatic {
        let native_loop = ProgrammaticToolLoop::new(provider.clone(), tools)?;
        NativeAgentPlugin::new(profile_id, display_name, provider, Arc::new(native_loop))
    } else {
        let native_loop = NativeReactLoop::new(provider.clone(), tools)?;
        NativeAgentPlugin::new(profile_id, display_name, provider, Arc::new(native_loop))
    };
    match kernel.register(plugin) {
        Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => return Err(error.into()),
    }
    kernel.activate_plugin(&NATIVE_AGENT_PLUGIN_ID, cx)?;
    Ok(())
}

const MAX_STEPS: usize = 16;
const MAX_TOOLS_PER_STEP: usize = 32;

/// A native loop that can start a fresh conversation sharing its model, tools, and sandbox.
pub trait NativeAgentLoop: AgentLoop + Sized {
    fn new_session(&self) -> Self;
}

pub struct NativeReactLoop(NativeLoopCore);

#[derive(Clone, Copy, PartialEq, Eq)]
enum LoopMode {
    React,
    Programmatic,
}

struct NativeLoopCore {
    provider: Arc<dyn ModelProvider>,
    tools: Arc<BTreeMap<String, RegisteredTool>>,
    sandbox_selection: Option<Arc<SandboxSelection>>,
    history: Arc<tokio::sync::Mutex<Vec<ModelMessage>>>,
}

#[derive(Clone)]
struct RegisteredTool {
    definition: ModelToolDefinition,
    implementation: Arc<dyn AgentTool>,
}

impl NativeReactLoop {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        tools: impl IntoIterator<Item = Arc<dyn AgentTool>>,
    ) -> Result<Self> {
        NativeLoopCore::new(provider, tools).map(Self)
    }

    pub fn new_session(&self) -> Self {
        Self(self.0.new_session())
    }

    pub fn with_sandbox(self, selection: Arc<SandboxSelection>) -> Self {
        Self(self.0.with_sandbox(selection))
    }
}

impl NativeAgentLoop for NativeReactLoop {
    fn new_session(&self) -> Self {
        NativeReactLoop::new_session(self)
    }
}

#[async_trait]
impl AgentLoop for NativeReactLoop {
    fn loop_id(&self) -> &str {
        NATIVE_REACT_LOOP_ID
    }

    fn default_sandbox(&self, working_directory: &Path) -> Option<Arc<dyn SandboxProvider>> {
        Some(Arc::new(WorktreeJailedSandbox::new(
            working_directory.to_path_buf(),
        )))
    }

    fn capabilities(&self) -> LoopCapabilities {
        NativeLoopCore::capabilities()
    }

    async fn execute_run(
        &self,
        profile_id: AgentProfileId,
        request: RunRequest,
        environment: Arc<SessionEnvironment>,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        self.0
            .execute_run(LoopMode::React, profile_id, request, environment, controls)
            .await
    }
}

impl NativeLoopCore {
    fn new(
        provider: Arc<dyn ModelProvider>,
        tools: impl IntoIterator<Item = Arc<dyn AgentTool>>,
    ) -> Result<Self> {
        let mut registered = BTreeMap::new();
        for implementation in tools {
            let definition = implementation.definition();
            if registered
                .insert(
                    definition.name.clone(),
                    RegisteredTool {
                        definition,
                        implementation,
                    },
                )
                .is_some()
            {
                bail!("duplicate native agent tool");
            }
        }
        Ok(Self {
            provider,
            tools: Arc::new(registered),
            sandbox_selection: None,
            history: Arc::default(),
        })
    }

    fn new_session(&self) -> Self {
        Self {
            provider: self.provider.clone(),
            tools: self.tools.clone(),
            sandbox_selection: self.sandbox_selection.clone(),
            history: Arc::default(),
        }
    }

    fn with_sandbox(mut self, selection: Arc<SandboxSelection>) -> Self {
        self.sandbox_selection = Some(selection);
        self
    }

    fn capabilities() -> LoopCapabilities {
        LoopCapabilities {
            supports_steering: false,
            steering_mode: SteeringMode::TurnBoundary,
            stops_turn_in_place: false,
        }
    }

    async fn execute_run(
        &self,
        mode: LoopMode,
        profile_id: AgentProfileId,
        request: RunRequest,
        environment: Arc<SessionEnvironment>,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let mut tools = self.tools.clone();
        if !environment.tools.is_empty() {
            let registered = Arc::make_mut(&mut tools);
            for implementation in &environment.tools {
                let definition = implementation.definition();
                if registered.contains_key(&definition.name) {
                    return Err(HarnessError::Protocol("duplicate native agent tool".into()));
                }
                registered.insert(
                    definition.name.clone(),
                    RegisteredTool {
                        definition,
                        implementation: implementation.clone(),
                    },
                );
            }
        }
        let (output, events) = mpsc::channel(8);
        let mut runner = TurnRunner {
            mode,
            profile_id,
            provider: self.provider.clone(),
            tools,
            sandbox_selection: environment
                .sandbox_selection
                .clone()
                .or_else(|| self.sandbox_selection.clone()),
            history: self.history.clone(),
            environment,
            controls,
            output,
        };
        let driver = async move {
            let cancellation = runner.controls.interrupt.clone();
            let result = {
                let run = runner.run(request).fuse();
                let interrupted = cancellation.cancelled().fuse();
                futures::pin_mut!(run, interrupted);
                futures::select_biased! {
                    () = interrupted => None,
                    result = run => Some(result),
                }
            };
            let (status, error) = match result {
                None => (DoneStatus::Interrupted, None),
                Some(Ok(())) => (DoneStatus::Completed, None),
                Some(Err(error)) => (
                    DoneStatus::Errored,
                    Some(redact_secrets(&redact_command(&error.to_string()))),
                ),
            };
            if let Err(error) = runner
                .emit(AgentEvent::Done {
                    status,
                    result: None,
                    error,
                    session_id: None,
                })
                .await
            {
                runner.controls.interrupt.cancel();
                return Some(Err(HarnessError::Protocol(redact_secrets(
                    &redact_command(&error.to_string()),
                ))));
            }
            None
        };
        Ok(stream::select(
            events,
            stream::once(driver).filter_map(futures::future::ready),
        )
        .boxed())
    }
}

struct TurnRunner {
    mode: LoopMode,
    profile_id: AgentProfileId,
    provider: Arc<dyn ModelProvider>,
    tools: Arc<BTreeMap<String, RegisteredTool>>,
    sandbox_selection: Option<Arc<SandboxSelection>>,
    history: Arc<tokio::sync::Mutex<Vec<ModelMessage>>>,
    environment: Arc<SessionEnvironment>,
    controls: RunControls,
    output: mpsc::Sender<Result<AgentEvent, HarnessError>>,
}

impl TurnRunner {
    async fn emit(&mut self, mut event: AgentEvent) -> Result<()> {
        for middleware in &self.environment.middlewares {
            middleware
                .on_post_event(&self.profile_id, &mut event)
                .await?;
        }
        NativeGuardrails
            .on_post_event(&self.profile_id, &mut event)
            .await?;
        self.output.send(Ok(event)).await?;
        Ok(())
    }

    async fn run(&mut self, request: RunRequest) -> Result<()> {
        let mut turn = TurnEnvelope {
            profile_id: self.profile_id.clone(),
            request,
        };
        for middleware in &self.environment.middlewares {
            check_decision(middleware.on_pre_turn(&mut turn).await?)?;
        }
        let request = turn.request;
        if !request.attachments.is_empty()
            || !request.skills.is_empty()
            || request.fork.is_some()
            || request.resume.is_some()
            || request.drop_prompt.is_some()
        {
            bail!("this native agent cannot use attachments, skills, or saved agent sessions");
        }
        let context = ToolExecutionContext {
            working_directory: request.cwd.into(),
            cancellation: self.controls.interrupt.clone(),
            sandbox_selection: self.sandbox_selection.clone(),
        };
        let history = self.history.clone();
        let mut history = history.lock().await;
        let mut messages = if request.ephemeral {
            Vec::new()
        } else {
            history.clone()
        };
        messages.push(ModelMessage::User(request.prompt));
        let mut model = request.model;
        for step_index in 0..MAX_STEPS {
            let mut step = StepContext {
                profile_id: self.profile_id.clone(),
                step_index,
                model: model.clone(),
                permission: *self.controls.permission.borrow(),
            };
            for middleware in &self.environment.middlewares {
                check_decision(middleware.on_pre_step(&mut step).await?)?;
            }
            model = step.model;
            let completion = ModelCompletionRequest {
                settings: TurnSettings {
                    model: model.clone(),
                    reasoning: request.reasoning,
                    model_options: request.model_options.clone(),
                },
                messages: messages.clone(),
                tools: match self.mode {
                    LoopMode::React => self
                        .tools
                        .values()
                        .map(|tool| tool.definition.clone())
                        .collect(),
                    LoopMode::Programmatic => {
                        vec![programmatic::program_tool_definition(&self.tools)]
                    }
                },
            };
            let mut stream = self
                .provider
                .stream_completion(completion, context.cancellation.clone())
                .await?;
            let mut text = String::new();
            let mut calls: Vec<ModelToolCall> = Vec::new();
            let finish = loop {
                match stream
                    .next()
                    .await
                    .transpose()?
                    .ok_or_else(|| anyhow!("model stream ended before completion"))?
                {
                    ModelStreamChunk::TextDelta(delta) => {
                        text.push_str(&delta);
                        self.emit(AgentEvent::TextDelta { text: delta }).await?;
                    }
                    ModelStreamChunk::ReasoningDelta(text) => {
                        self.emit(AgentEvent::ReasoningDelta { text }).await?
                    }
                    ModelStreamChunk::ToolCall(call) => {
                        if calls.len() == MAX_TOOLS_PER_STEP
                            || call.id.is_empty()
                            || calls.iter().any(|previous| previous.id == call.id)
                        {
                            bail!("model returned an invalid tool call batch");
                        }
                        calls.push(call);
                    }
                    ModelStreamChunk::Finished(reason) => break reason,
                }
            };
            drop(stream);
            match finish {
                ModelFinishReason::Stop if calls.is_empty() => {
                    if !request.ephemeral {
                        messages.push(ModelMessage::Assistant {
                            text,
                            tool_calls: Vec::new(),
                        });
                        *history = messages;
                    }
                    return Ok(());
                }
                ModelFinishReason::ToolCalls if !calls.is_empty() => {}
                _ => bail!("model did not complete a valid turn"),
            }
            messages.push(ModelMessage::Assistant {
                text,
                tool_calls: calls.clone(),
            });
            for call in calls {
                let (content, is_error) = match self.mode {
                    LoopMode::React => self.execute_tool(&context, &call).await?,
                    LoopMode::Programmatic => self.execute_program(&context, &call).await?,
                };
                messages.push(ModelMessage::ToolResult {
                    call_id: call.id,
                    content,
                    is_error,
                });
            }
        }
        bail!("native agent reached its step limit")
    }

    async fn execute_tool(
        &mut self,
        context: &ToolExecutionContext,
        call: &ModelToolCall,
    ) -> Result<(String, bool)> {
        let Some(tool) = self
            .tools
            .get(&call.name)
            .map(|tool| tool.implementation.clone())
        else {
            return Ok(("Unknown tool".into(), true));
        };
        let mut pending = PendingToolCall {
            profile_id: self.profile_id.clone(),
            tool_id: call.id.clone(),
            call: tool.describe(&call.input),
            permission: *self.controls.permission.borrow(),
        };
        for middleware in &self.environment.middlewares {
            check_decision(middleware.on_pre_tool_call(&mut pending).await?)?;
        }
        let requirement = tool.required_permission();
        let guardrail_allows = !denies_without_asking(pending.permission, requirement)
            && matches!(
                NativeGuardrails.on_pre_tool_call(&mut pending).await?,
                MiddlewareDecision::Continue
            );
        self.emit(AgentEvent::ToolCall {
            id: call.id.clone(),
            call: pending.call,
        })
        .await?;
        let result = if guardrail_allows && self.approve(call, requirement).await {
            tool.execute(call.input.clone(), context).await
        } else {
            Err(anyhow!("Tool permission denied"))
        };
        let (content, is_error) = match result {
            Ok(output) => (output, false),
            Err(error) => (error.to_string(), true),
        };
        let content = redact_secrets(&redact_command(&content));
        self.emit(AgentEvent::ToolResult {
            id: call.id.clone(),
            is_error,
            output: Some(content.clone()),
            diff: None,
        })
        .await?;
        Ok((content, is_error))
    }

    async fn approve(&self, call: &ModelToolCall, requirement: ToolPermissionRequirement) -> bool {
        let permission = *self.controls.permission.borrow();
        match (permission, requirement) {
            (_, ToolPermissionRequirement::Read)
            | (PermissionMode::FullAccess, _)
            | (PermissionMode::AcceptEdits, ToolPermissionRequirement::Edit) => true,
            (PermissionMode::ReadOnly | PermissionMode::DontAsk, _) => false,
            _ => {
                let answers = (self.controls.request_input)(vec![UserInputQuestion {
                    id: call.id.clone(),
                    header: "Tool permission".into(),
                    question: format!("Allow {}?", call.name),
                    options: vec!["Allow".into(), "Deny".into()],
                    multi_select: false,
                    prefill: None,
                    multiline: false,
                    accepts_typed_answer: false,
                }])
                .await;
                let approved = answers.is_ok_and(|answers| {
                    answers.iter().any(|answer| {
                        answer.question_id == call.id && answer.labels.as_slice() == ["Allow"]
                    })
                });
                approved
                    && !matches!(
                        *self.controls.permission.borrow(),
                        PermissionMode::ReadOnly | PermissionMode::DontAsk
                    )
            }
        }
    }
}

/// `DontAsk` never prompts and the native agent has no allowlist, so like `ReadOnly` it
/// denies every tool that needs more than read access. The tool's declared requirement is
/// checked because many tools, such as git staging, describe themselves as `ToolCall::Unknown`.
fn denies_without_asking(
    permission: PermissionMode,
    requirement: ToolPermissionRequirement,
) -> bool {
    matches!(
        permission,
        PermissionMode::ReadOnly | PermissionMode::DontAsk
    ) && requirement != ToolPermissionRequirement::Read
}

struct NativeGuardrails;

#[async_trait]
impl AgentMiddleware for NativeGuardrails {
    async fn on_pre_tool_call(
        &self,
        pending: &mut PendingToolCall,
    ) -> Result<MiddlewareDecision, HarnessError> {
        use agent_spi::ToolCall;
        if matches!(
            pending.permission,
            PermissionMode::ReadOnly | PermissionMode::DontAsk
        ) && matches!(
            &pending.call,
            ToolCall::WriteFile { .. }
                | ToolCall::EditFile { .. }
                | ToolCall::ApplyPatch { .. }
                | ToolCall::Exec { .. }
        ) {
            return Ok(MiddlewareDecision::Abort {
                reason: "Tool permission denied".into(),
            });
        }
        Ok(MiddlewareDecision::Continue)
    }

    async fn on_post_event(
        &self,
        _: &AgentProfileId,
        event: &mut AgentEvent,
    ) -> Result<(), HarnessError> {
        let detail = match event {
            AgentEvent::Error { message } => Some(message),
            AgentEvent::ToolResult { output, .. } => output.as_mut(),
            AgentEvent::Done { error, .. } => error.as_mut(),
            _ => None,
        };
        if let Some(detail) = detail {
            *detail = redact_secrets(&redact_command(detail));
        }
        Ok(())
    }
}

fn check_decision(decision: MiddlewareDecision) -> Result<()> {
    match decision {
        MiddlewareDecision::Continue => Ok(()),
        MiddlewareDecision::Abort { reason } => bail!("{reason}"),
    }
}

#[cfg(test)]
mod tests;
