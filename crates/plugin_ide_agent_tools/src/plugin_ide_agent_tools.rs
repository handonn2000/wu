use std::{
    path::{Component, Path},
    sync::Arc,
};

use agent_spi::{
    AgentTool, CancellationToken, ModelToolDefinition, ToolCall, ToolExecutionContext,
    ToolPermissionRequirement,
};
use anyhow::{Context as _, Result, anyhow, ensure};
use async_trait::async_trait;
use futures::{
    SinkExt as _, StreamExt as _,
    channel::{mpsc, oneshot},
};
use git::repository::DiffType;
use gpui::{App, Entity, SharedString, Task};
use language::{Anchor, Buffer, OffsetRangeExt as _, PointUtf16};
use project::{Project, lsp_store::SymbolLocation};
use serde::Deserialize;
use serde_json::{Value, json};
use workspace_spi::{PROJECT_AGENT_TOOLS, ProjectAgentToolSession, ProjectAgentTools};
use wu_kernel::{KernelError, Plugin, PluginContext, PluginId, PluginManifest};

pub const IDE_AGENT_TOOLS_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.ide_tools");

/// Registers the tools that let in-process agents use open buffers, language servers, and git.
pub fn init(cx: &mut App) -> Result<()> {
    let kernel = wu_kernel::init(cx);
    if kernel.is_active(&IDE_AGENT_TOOLS_PLUGIN_ID) {
        return Ok(());
    }
    match kernel.register(IdeAgentToolsPlugin) {
        Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => return Err(error.into()),
    }
    kernel.activate_plugin(&IDE_AGENT_TOOLS_PLUGIN_ID, cx)?;
    Ok(())
}

struct IdeAgentTools;

impl ProjectAgentTools for IdeAgentTools {
    fn bind(&self, project: &Entity<Project>, cx: &App) -> Box<dyn ProjectAgentToolSession> {
        Box::new(IdeToolSession::new(project, cx))
    }
}

pub struct IdeAgentToolsPlugin;

impl Plugin for IdeAgentToolsPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            IDE_AGENT_TOOLS_PLUGIN_ID,
            SharedString::new_static("IDE Tools"),
        )
        .provides_shared(&PROJECT_AGENT_TOOLS)
    }

    fn activate(&self, context: &mut PluginContext<'_>, _: &mut App) -> Result<()> {
        context.provide_shared(
            &PROJECT_AGENT_TOOLS,
            Arc::new(IdeAgentTools) as Arc<dyn ProjectAgentTools>,
        )?;
        Ok(())
    }
}

pub struct IdeToolSession {
    tools: Vec<Arc<dyn AgentTool>>,
    _worker: Task<()>,
}

impl IdeToolSession {
    pub fn new(project: &Entity<Project>, cx: &App) -> Self {
        let project = project.downgrade();
        let (sender, mut receiver) = mpsc::channel::<ToolRequest>(8);
        let worker = cx.spawn(async move |cx| {
            while let Some(request) = receiver.next().await {
                let result = if request.cancellation.is_cancelled()
                    || request.response.is_canceled()
                {
                    Err(anyhow!("IDE tool was cancelled"))
                } else {
                    match project.update(cx, |project, cx| {
                        request
                            .operation
                            .start(project, &request.root, request.cancellation, cx)
                    }) {
                        Ok(task) => task.await,
                        Err(error) => Err(error),
                    }
                };
                if let Err(_result) = request.response.send(result) {
                    // The agent may have stopped while the language server was processing a request.
                }
            }
        });
        let tools = [
            ToolKind::Read,
            ToolKind::Edit,
            ToolKind::Diagnostics,
            ToolKind::Symbols,
            ToolKind::Definition,
            ToolKind::GitDiff,
            ToolKind::StageHunks,
        ]
        .into_iter()
        .map(|kind| {
            Arc::new(IdeTool {
                kind,
                sender: sender.clone(),
            }) as Arc<dyn AgentTool>
        })
        .collect();
        Self {
            tools,
            _worker: worker,
        }
    }

    pub fn tools(&self) -> &[Arc<dyn AgentTool>] {
        &self.tools
    }
}

impl ProjectAgentToolSession for IdeToolSession {
    fn tools(&self) -> &[Arc<dyn AgentTool>] {
        &self.tools
    }
}

struct ToolRequest {
    operation: Operation,
    root: std::path::PathBuf,
    cancellation: CancellationToken,
    response: oneshot::Sender<Result<String>>,
}

#[derive(Clone, Copy)]
enum ToolKind {
    Read,
    Edit,
    Diagnostics,
    Symbols,
    Definition,
    GitDiff,
    StageHunks,
}

struct IdeTool {
    kind: ToolKind,
    sender: mpsc::Sender<ToolRequest>,
}

#[derive(Deserialize)]
struct BufferPath {
    path: String,
}

#[derive(Deserialize)]
struct BufferEdit {
    path: String,
    old_text: String,
    new_text: String,
}

#[derive(Deserialize)]
struct DefinitionPosition {
    path: String,
    line: u32,
    column: u32,
}

#[derive(Deserialize)]
struct SymbolQuery {
    query: String,
}

enum Operation {
    Read(BufferPath),
    Edit(BufferEdit),
    Diagnostics(BufferPath),
    Symbols(SymbolQuery),
    Definition(DefinitionPosition),
    GitDiff,
    StageHunks(StageHunks),
}

#[derive(Deserialize)]
struct StageHunks {
    path: String,
    start: usize,
    end: usize,
}

impl ToolKind {
    fn name(self) -> &'static str {
        match self {
            Self::Read => "read_editor_buffer",
            Self::Edit => "edit_editor_buffer",
            Self::Diagnostics => "read_editor_diagnostics",
            Self::Symbols => "find_workspace_symbols",
            Self::Definition => "go_to_definition",
            Self::GitDiff => "read_git_diff",
            Self::StageHunks => "stage_git_hunks",
        }
    }
}

#[async_trait]
impl AgentTool for IdeTool {
    fn definition(&self) -> ModelToolDefinition {
        let path = json!({"type": "string", "description": "Path relative to the active worktree"});
        let (description, properties, required) = match self.kind {
            ToolKind::Read => (
                "Read the current text of an open editor buffer, including unsaved edits.",
                json!({"path":path}),
                vec!["path"],
            ),
            ToolKind::Edit => (
                "Replace one unique nonempty string in an open editor buffer as a single undoable edit.",
                json!({"path":path,"old_text":{"type":"string"},"new_text":{"type":"string"}}),
                vec!["path", "old_text", "new_text"],
            ),
            ToolKind::Diagnostics => (
                "Read live language server diagnostics for an open editor buffer.",
                json!({"path":path}),
                vec!["path"],
            ),
            ToolKind::Symbols => (
                "Find workspace symbols through the language server.",
                json!({"query":{"type":"string"}}),
                vec!["query"],
            ),
            ToolKind::Definition => (
                "Find definitions at a zero-based UTF-16 position in an open buffer.",
                json!({"path":path,"line":{"type":"integer","minimum":0},"column":{"type":"integer","minimum":0}}),
                vec!["path", "line", "column"],
            ),
            ToolKind::GitDiff => (
                "Read the active repository's diff against HEAD.",
                json!({}),
                vec![],
            ),
            ToolKind::StageHunks => (
                "Stage unstaged hunks intersecting a byte range in an open, saved editor buffer.",
                json!({"path":path,"start":{"type":"integer","minimum":0},"end":{"type":"integer","minimum":0}}),
                vec!["path", "start", "end"],
            ),
        };
        ModelToolDefinition {
            name: self.kind.name().into(),
            description: description.into(),
            input_schema: json!({"type":"object","properties":properties,"required":required,"additionalProperties":false}),
        }
    }

    fn required_permission(&self) -> ToolPermissionRequirement {
        match self.kind {
            ToolKind::Edit => ToolPermissionRequirement::Edit,
            ToolKind::StageHunks => ToolPermissionRequirement::Execute,
            _ => ToolPermissionRequirement::Read,
        }
    }

    fn describe(&self, input: &Value) -> ToolCall {
        let path = input
            .get("path")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        match self.kind {
            ToolKind::Read => ToolCall::ReadFile { path },
            ToolKind::Edit => ToolCall::EditFile {
                path,
                old_string: None,
                new_string: None,
            },
            _ => ToolCall::Unknown {
                name: self.kind.name().into(),
                input: None,
            },
        }
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<String> {
        let operation = match self.kind {
            ToolKind::Read => Operation::Read(serde_json::from_value(input)?),
            ToolKind::Edit => Operation::Edit(serde_json::from_value(input)?),
            ToolKind::Diagnostics => Operation::Diagnostics(serde_json::from_value(input)?),
            ToolKind::Symbols => Operation::Symbols(serde_json::from_value(input)?),
            ToolKind::Definition => Operation::Definition(serde_json::from_value(input)?),
            ToolKind::GitDiff => Operation::GitDiff,
            ToolKind::StageHunks => Operation::StageHunks(serde_json::from_value(input)?),
        };
        ensure!(
            !context.cancellation.is_cancelled(),
            "IDE tool was cancelled"
        );
        let (response, reply) = oneshot::channel();
        self.sender
            .clone()
            .send(ToolRequest {
                operation,
                root: context.working_directory.clone(),
                cancellation: context.cancellation.clone(),
                response,
            })
            .await
            .context("IDE tools are no longer connected")?;
        reply.await.context("IDE tools are no longer connected")?
    }
}

impl Operation {
    fn start(
        self,
        project: &mut Project,
        root: &Path,
        cancellation: CancellationToken,
        cx: &mut gpui::Context<Project>,
    ) -> Task<Result<String>> {
        match self {
            Self::Symbols(query) => {
                let symbols = project.symbols(&query.query, cx);
                cx.spawn(async move |_, _| {
                    let symbols = symbols.await?.into_iter().take(100).map(|symbol| {
                        let path = match symbol.path {
                            SymbolLocation::InProject(path) => path.path.to_string(),
                            SymbolLocation::OutsideProject { abs_path, .. } => abs_path.display().to_string(),
                        };
                        json!({"name":symbol.name,"path":path,"range":utf16_range(symbol.range.start.0, symbol.range.end.0)})
                    }).collect::<Vec<_>>();
                    Ok(serde_json::to_string(&symbols)?)
                })
            }
            Self::Definition(position) => {
                let buffer = match open_buffer(project, root, &position.path, cx) {
                    Ok(buffer) => buffer,
                    Err(error) => return Task::ready(Err(error)),
                };
                let definitions = project.definitions(
                    &buffer,
                    PointUtf16::new(position.line, position.column),
                    cx,
                );
                cx.spawn(async move |_, cx| {
                    let definitions = definitions.await?.unwrap_or_default();
                    cx.update(|cx| {
                        let definitions = definitions.into_iter().take(100).map(|link| {
                            let buffer = link.target.buffer.read(cx);
                            let range = link.target.range.to_point_utf16(buffer);
                            json!({"path":buffer.file().map(|file| file.path().to_string()),"range":utf16_range(range.start, range.end)})
                        }).collect::<Vec<_>>();
                        Ok(serde_json::to_string(&definitions)?)
                    })
                })
            }
            Self::GitDiff => {
                let Some(repository) = project.git_store().read(cx).active_repository() else {
                    return Task::ready(Err(anyhow!("no active Git repository")));
                };
                let root_matches = repository
                    .read(cx)
                    .work_directory_abs_path
                    .starts_with(root);
                if !root_matches {
                    return Task::ready(Err(anyhow!(
                        "the active repository is outside the worktree"
                    )));
                }
                let diff = repository.update(cx, |repository, cx| {
                    repository.diff(DiffType::HeadToWorktree, cx)
                });
                cx.spawn(async move |_, _| {
                    let diff = diff.await??;
                    ensure!(
                        diff.len() <= 128 * 1024,
                        "Git diff exceeds the tool response limit"
                    );
                    Ok(diff)
                })
            }
            Self::StageHunks(request) => {
                let buffer = match open_buffer(project, root, &request.path, cx) {
                    Ok(buffer) => buffer,
                    Err(error) => return Task::ready(Err(error)),
                };
                let git_store = project.git_store().clone();
                let diff =
                    git_store.update(cx, |store, cx| store.open_unstaged_diff(buffer.clone(), cx));
                cx.spawn(async move |_, cx| {
                    let diff = diff.await?;
                    git_store.update(cx, |store, cx| {
                        ensure!(!cancellation.is_cancelled(), "IDE tool was cancelled");
                        let current = buffer.read(cx);
                        ensure!(!current.is_dirty(), "save the buffer before staging hunks");
                        let snapshot = current.snapshot();
                        ensure!(
                            request.start < request.end
                                && request.end <= snapshot.len()
                                && snapshot.clip_offset(request.start, language::Bias::Left)
                                    == request.start
                                && snapshot.clip_offset(request.end, language::Bias::Left)
                                    == request.end,
                            "invalid byte range for staging hunks"
                        );
                        let range: std::ops::Range<Anchor> = snapshot.anchor_before(request.start)
                            ..snapshot.anchor_after(request.end);
                        store.stage_hunks(buffer, diff, vec![range], cx)?;
                        Ok("Requested staging of matching Git hunks".into())
                    })
                })
            }
            operation => Task::ready(operation.apply_to_buffer(project, root, cx)),
        }
    }

    fn apply_to_buffer(self, project: &Project, root: &Path, cx: &mut App) -> Result<String> {
        match self {
            Self::Read(request) => {
                let buffer = open_buffer(project, root, &request.path, cx)?;
                let buffer = buffer.read(cx);
                ensure!(
                    buffer.len() <= 128 * 1024,
                    "editor buffer exceeds the tool response limit"
                );
                Ok(buffer.text())
            }
            Self::Edit(request) => {
                let buffer = open_buffer(project, root, &request.path, cx)?;
                buffer.update(cx, |buffer, cx| {
                    ensure!(buffer.capability().editable(), "editor buffer is read-only");
                    ensure!(
                        !request.old_text.is_empty(),
                        "the replaced text must be nonempty"
                    );
                    let source = buffer.text();
                    let mut ranges = source.match_indices(&request.old_text);
                    let (start, matched) = ranges
                        .next()
                        .context("the replaced text is no longer present")?;
                    ensure!(ranges.next().is_none(), "the replaced text is ambiguous");
                    buffer.finalize_last_transaction();
                    buffer.start_transaction();
                    buffer.edit([(start..start + matched.len(), request.new_text)], None, cx);
                    buffer.end_transaction(cx);
                    buffer.finalize_last_transaction();
                    Ok("Updated editor buffer".into())
                })
            }
            Self::Diagnostics(request) => {
                let buffer = open_buffer(project, root, &request.path, cx)?;
                let buffer = buffer.read(cx);
                let snapshot = buffer.snapshot();
                let diagnostics = snapshot.diagnostics_in_range::<_, PointUtf16>(0..buffer.len(), false)
                    .take(100)
                    .map(|entry| json!({
                        "message":entry.diagnostic.message,
                        "severity":format!("{:?}",entry.diagnostic.severity),
                        "start":{"line":entry.range.start.row,"column":entry.range.start.column},
                        "end":{"line":entry.range.end.row,"column":entry.range.end.column},
                    }))
                    .collect::<Vec<_>>();
                Ok(serde_json::to_string(&diagnostics)?)
            }
            _ => Err(anyhow!("tool operation does not act on an open buffer")),
        }
    }
}

fn utf16_range(start: PointUtf16, end: PointUtf16) -> Value {
    json!({
        "start":{"line":start.row,"column":start.column},
        "end":{"line":end.row,"column":end.column},
    })
}

fn open_buffer(project: &Project, root: &Path, relative: &str, cx: &App) -> Result<Entity<Buffer>> {
    let relative = Path::new(relative);
    ensure!(
        !relative.as_os_str().is_empty()
            && relative
                .components()
                .all(|component| matches!(component, Component::Normal(_))),
        "expected a worktree-relative file path"
    );
    let project_path = project
        .find_project_path(root.join(relative), cx)
        .context("file is outside the project")?;
    let store = project.buffer_store().read(cx);
    store
        .buffer_id_for_project_path(&project_path)
        .and_then(|id| store.get(*id))
        .context("open the file in an editor before using this tool")
}

#[cfg(test)]
mod tests;
