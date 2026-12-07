use std::{
    collections::BTreeMap,
    fmt::Write as _,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};

use agent_spi::{
    AgentEvent, AgentLoop, AgentProfileId, HarnessError, LoopCapabilities, ModelProvider,
    ModelToolCall, ModelToolDefinition, PendingToolCall, RunControls, RunRequest, SandboxProvider,
    SandboxSelection, SessionEnvironment, ToolCall, ToolExecutionContext,
};
use anyhow::Result;
use async_trait::async_trait;
use futures::{
    FutureExt as _, SinkExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
    stream::BoxStream,
};
use rhai::{Dynamic, Engine, EvalAltResult};
use serde::Deserialize;
use serde_json::{Value, json};
use util::redact::{redact_command, redact_secrets};

use crate::{
    AgentTool, LoopMode, NativeAgentLoop, NativeLoopCore, RegisteredTool, TurnRunner,
    WorktreeJailedSandbox, check_decision,
};

pub const PROGRAMMATIC_TOOL_LOOP_ID: &str = "native-programmatic";

const RUN_PROGRAM_TOOL: &str = "run_program";
const MAX_SCRIPT_BYTES: usize = 32 * 1024;
const MAX_PROGRAM_TOOL_CALLS: usize = 64;
const MAX_PROGRAM_OUTPUT_BYTES: usize = 64 * 1024;
const MAX_PRINTED_LINES: usize = 200;
const MAX_SCRIPT_OPERATIONS: u64 = 5_000_000;
const MAX_SCRIPT_STRING_BYTES: usize = 1024 * 1024;
const MAX_SCRIPT_COLLECTION_ITEMS: usize = 10_000;
const PROGRAM_STOPPED: &str = "the agent stopped the program";

/// Runs model-written Rhai scripts that call tools in-process, so intermediate tool
/// output is filtered by the script instead of being sent back to the model.
pub struct ProgrammaticToolLoop(NativeLoopCore);

impl ProgrammaticToolLoop {
    pub fn new(
        provider: Arc<dyn ModelProvider>,
        tools: impl IntoIterator<Item = Arc<dyn AgentTool>>,
    ) -> Result<Self> {
        NativeLoopCore::new(provider, tools).map(Self)
    }

    pub fn with_sandbox(self, selection: Arc<SandboxSelection>) -> Self {
        Self(self.0.with_sandbox(selection))
    }
}

impl NativeAgentLoop for ProgrammaticToolLoop {
    fn new_session(&self) -> Self {
        Self(self.0.new_session())
    }
}

#[async_trait]
impl AgentLoop for ProgrammaticToolLoop {
    fn loop_id(&self) -> &str {
        PROGRAMMATIC_TOOL_LOOP_ID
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
            .execute_run(
                LoopMode::Programmatic,
                profile_id,
                request,
                environment,
                controls,
            )
            .await
    }
}

pub(crate) fn program_tool_definition(
    tools: &BTreeMap<String, RegisteredTool>,
) -> ModelToolDefinition {
    let mut description = String::from(
        "Run a Rhai script that calls tools and returns only what you need. \
         Call a tool with `call_tool(\"name\", #{ key: value })`; it returns the tool's text \
         output and throws on failure, which `try { } catch (error) { }` can handle. \
         Use `parse_json(text)` and `to_json(value)` to work with JSON. `print(value)` adds \
         a line to the output. The script's final expression is returned. Scripts cannot \
         access files, processes, or the network except through tools.\n\nAvailable tools:",
    );
    for tool in tools.values() {
        let definition = &tool.definition;
        if let Err(error) = write!(
            description,
            "\n- {}: {} Input schema: {}",
            definition.name, definition.description, definition.input_schema
        ) {
            log::error!("failed to describe a programmatic tool: {error}");
        }
    }
    ModelToolDefinition {
        name: RUN_PROGRAM_TOOL.into(),
        description,
        input_schema: json!({
            "type": "object",
            "properties": {"script": {"type": "string", "description": "Rhai source code"}},
            "required": ["script"],
            "additionalProperties": false,
        }),
    }
}

#[derive(Deserialize)]
struct ProgramInput {
    script: String,
}

struct ProgramToolRequest {
    name: String,
    input: Value,
    reply: oneshot::Sender<Result<String, String>>,
}

struct StopOnDrop(Arc<AtomicBool>);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

impl TurnRunner {
    pub(crate) async fn execute_program(
        &mut self,
        context: &ToolExecutionContext,
        call: &ModelToolCall,
    ) -> Result<(String, bool)> {
        if call.name != RUN_PROGRAM_TOOL {
            return Ok(("Unknown tool".into(), true));
        }
        let mut pending = PendingToolCall {
            profile_id: self.profile_id.clone(),
            tool_id: call.id.clone(),
            call: ToolCall::Unknown {
                name: RUN_PROGRAM_TOOL.into(),
                input: Some(call.input.clone()),
            },
            permission: *self.controls.permission.borrow(),
        };
        for middleware in &self.environment.middlewares {
            check_decision(middleware.on_pre_tool_call(&mut pending).await?)?;
        }
        self.emit(AgentEvent::ToolCall {
            id: call.id.clone(),
            call: pending.call,
        })
        .await?;
        let outcome = match serde_json::from_value::<ProgramInput>(call.input.clone()) {
            Ok(input) if input.script.len() <= MAX_SCRIPT_BYTES => {
                self.run_program(context, &call.id, input.script).await?
            }
            Ok(_) => Err(format!(
                "the script exceeds the {MAX_SCRIPT_BYTES}-byte limit"
            )),
            Err(error) => Err(format!("invalid {RUN_PROGRAM_TOOL} input: {error}")),
        };
        let (content, is_error) = match outcome {
            Ok(output) => (output, false),
            Err(error) => (error, true),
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

    /// The outer `Result` fails the turn; the inner one is the script's own outcome,
    /// which goes back to the model so it can correct the program.
    async fn run_program(
        &mut self,
        context: &ToolExecutionContext,
        program_id: &str,
        script: String,
    ) -> Result<Result<String, String>> {
        let stop = Arc::new(AtomicBool::new(false));
        // Stops the script thread if this turn is interrupted or fails mid-program.
        let _stop_on_drop = StopOnDrop(stop.clone());
        let (requests, mut pending_requests) = mpsc::channel::<ProgramToolRequest>(0);
        let (finished, outcome) = oneshot::channel();
        std::thread::Builder::new()
            .name("native-agent-program".into())
            .spawn(move || {
                let result = run_script(&script, requests, stop);
                if let Err(_result) = finished.send(result) {
                    // The turn ended before the script did.
                }
            })?;
        let mut outcome = outcome.fuse();
        let mut tool_calls = 0;
        loop {
            futures::select_biased! {
                request = pending_requests.next() => {
                    let Some(request) = request else {
                        continue;
                    };
                    tool_calls += 1;
                    let reply = if tool_calls > MAX_PROGRAM_TOOL_CALLS {
                        Err(format!(
                            "a program may call at most {MAX_PROGRAM_TOOL_CALLS} tools"
                        ))
                    } else {
                        let call = ModelToolCall {
                            id: format!("{program_id}/{tool_calls}"),
                            name: request.name,
                            input: request.input,
                        };
                        let (content, is_error) = self.execute_tool(context, &call).await?;
                        if is_error { Err(content) } else { Ok(content) }
                    };
                    if let Err(_reply) = request.reply.send(reply) {
                        // The script was stopped while the tool ran.
                    }
                }
                result = outcome => {
                    return Ok(result.unwrap_or_else(|_| {
                        Err("the program stopped unexpectedly".into())
                    }));
                }
            }
        }
    }
}

fn run_script(
    script: &str,
    requests: mpsc::Sender<ProgramToolRequest>,
    stop: Arc<AtomicBool>,
) -> Result<String, String> {
    let printed = Arc::new(Mutex::new(Vec::new()));
    let mut engine = Engine::new();
    engine
        .set_max_operations(MAX_SCRIPT_OPERATIONS)
        .set_max_call_levels(32)
        .set_max_expr_depths(64, 32)
        .set_max_string_size(MAX_SCRIPT_STRING_BYTES)
        .set_max_array_size(MAX_SCRIPT_COLLECTION_ITEMS)
        .set_max_map_size(MAX_SCRIPT_COLLECTION_ITEMS);
    engine.disable_symbol("eval");
    engine.on_progress(move |_| stop.load(Ordering::Relaxed).then_some(Dynamic::UNIT));
    engine.on_print({
        let printed = printed.clone();
        move |text| record_line(&printed, text)
    });
    engine.on_debug({
        let printed = printed.clone();
        move |text, _, _| record_line(&printed, text)
    });
    engine.register_fn("call_tool", {
        let requests = requests.clone();
        move |name: &str, input: Dynamic| call_tool(&requests, name, input)
    });
    engine.register_fn("call_tool", move |name: &str| {
        call_tool(&requests, name, Dynamic::from_map(rhai::Map::new()))
    });
    engine.register_fn(
        "parse_json",
        |text: &str| -> Result<Dynamic, Box<EvalAltResult>> {
            let value: Value = serde_json::from_str(text).map_err(|error| error.to_string())?;
            rhai::serde::to_dynamic(value)
        },
    );
    engine.register_fn(
        "to_json",
        |value: Dynamic| -> Result<String, Box<EvalAltResult>> {
            let value: Value = rhai::serde::from_dynamic(&value)?;
            Ok(serde_json::to_string(&value).map_err(|error| error.to_string())?)
        },
    );
    let result = engine
        .eval::<Dynamic>(script)
        .map_err(|error| match *error {
            EvalAltResult::ErrorTerminated(..) => PROGRAM_STOPPED.to_string(),
            error => format!("the program failed: {error}"),
        })?;
    let result = if result.is_unit() {
        String::new()
    } else if result.is_string() {
        result.into_string().map_err(|error| error.to_string())?
    } else {
        let value: Value = rhai::serde::from_dynamic(&result).map_err(|error| error.to_string())?;
        serde_json::to_string(&value).map_err(|error| error.to_string())?
    };
    let mut output = printed
        .lock()
        .map_err(|_| "the program's printed output is unavailable".to_string())?
        .join("\n");
    if !result.is_empty() {
        if !output.is_empty() {
            output.push('\n');
        }
        output.push_str(&result);
    }
    Ok(truncate_output(output))
}

fn record_line(printed: &Mutex<Vec<String>>, text: &str) {
    match printed.lock() {
        Ok(mut printed) if printed.len() < MAX_PRINTED_LINES => printed.push(text.to_string()),
        Ok(_) => {}
        Err(error) => log::error!("failed to record program output: {error}"),
    }
}

fn call_tool(
    requests: &mpsc::Sender<ProgramToolRequest>,
    name: &str,
    input: Dynamic,
) -> Result<String, Box<EvalAltResult>> {
    let input: Value = rhai::serde::from_dynamic(&input)?;
    let (reply, response) = oneshot::channel();
    futures::executor::block_on(requests.clone().send(ProgramToolRequest {
        name: name.to_string(),
        input,
        reply,
    }))
    .map_err(|_| PROGRAM_STOPPED)?;
    match futures::executor::block_on(response) {
        Ok(Ok(output)) => Ok(output),
        Ok(Err(error)) => Err(error.into()),
        Err(_) => Err(PROGRAM_STOPPED.into()),
    }
}

fn truncate_output(mut output: String) -> String {
    if output.len() <= MAX_PROGRAM_OUTPUT_BYTES {
        return output;
    }
    let mut end = MAX_PROGRAM_OUTPUT_BYTES;
    while !output.is_char_boundary(end) {
        end -= 1;
    }
    output.truncate(end);
    output.push_str("\n[output truncated]");
    output
}
