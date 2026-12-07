use std::sync::Mutex;

use agent_spi::{CancellationToken, Model, UserInputAnswer};
use futures::TryStreamExt as _;
use serde_json::{Value, json};

use super::*;

struct ScriptedModel {
    requests: Mutex<Vec<ModelCompletionRequest>>,
}

#[async_trait]
impl ModelProvider for ScriptedModel {
    fn provider_id(&self) -> &str {
        "scripted"
    }

    async fn list_models(&self, _: bool) -> Result<Vec<Model>> {
        Ok(Vec::new())
    }

    async fn stream_completion(
        &self,
        request: ModelCompletionRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk>>> {
        let mut requests = self.requests.lock().expect("scripted requests");
        let chunks = if requests.is_empty() {
            vec![
                ModelStreamChunk::ToolCall(ModelToolCall {
                    id: "edit-1".into(),
                    name: "edit".into(),
                    input: json!({"text": "updated"}),
                }),
                ModelStreamChunk::Finished(ModelFinishReason::ToolCalls),
            ]
        } else {
            vec![
                ModelStreamChunk::TextDelta("Finished".into()),
                ModelStreamChunk::Finished(ModelFinishReason::Stop),
            ]
        };
        requests.push(request);
        Ok(stream::iter(chunks.into_iter().map(Ok)).boxed())
    }
}

#[derive(Default)]
struct EditTool(Mutex<Vec<String>>);

#[async_trait]
impl AgentTool for EditTool {
    fn definition(&self) -> ModelToolDefinition {
        ModelToolDefinition {
            name: "edit".into(),
            description: "Edit a test buffer".into(),
            input_schema: json!({"type": "object"}),
        }
    }

    fn required_permission(&self) -> ToolPermissionRequirement {
        ToolPermissionRequirement::Edit
    }

    fn describe(&self, _: &Value) -> agent_spi::ToolCall {
        agent_spi::ToolCall::EditFile {
            path: "example.rs".into(),
            old_string: None,
            new_string: None,
        }
    }

    async fn execute(&self, input: Value, _: &ToolExecutionContext) -> Result<String> {
        let text = input
            .get("text")
            .and_then(Value::as_str)
            .context("missing edit text")?;
        self.0.lock().expect("test edits").push(text.to_owned());
        Ok("saved to test buffer".into())
    }
}

use anyhow::Context as _;

fn request(permission: PermissionMode) -> RunRequest {
    RunRequest {
        prompt: "Update the buffer".into(),
        model: None,
        reasoning: None,
        model_options: Default::default(),
        cwd: "/workspace".into(),
        permission,
        resume: None,
        fork: None,
        attachments: Vec::new(),
        skills: Vec::new(),
        auto_compact_tokens: None,
        chrome: false,
        drop_prompt: None,
        ephemeral: true,
    }
}

#[gpui::test]
async fn model_receives_tool_results_and_read_only_never_edits() {
    verify_permission_gate().await.expect("permission gate");
}

async fn verify_permission_gate() -> Result<()> {
    for permission in [PermissionMode::Ask, PermissionMode::ReadOnly] {
        let provider = Arc::new(ScriptedModel {
            requests: Mutex::new(Vec::new()),
        });
        let tool = Arc::new(EditTool::default());
        let agent = NativeReactLoop::new(provider.clone(), [tool.clone() as Arc<dyn AgentTool>])?;
        let (_steering, steering) = tokio::sync::mpsc::channel(1);
        let (_permissions, permissions) = tokio::sync::watch::channel(permission);
        let controls = RunControls {
            request_input: Box::new(|questions| {
                let (sender, receiver) = tokio::sync::oneshot::channel();
                let answers = questions
                    .into_iter()
                    .map(|question| UserInputAnswer {
                        question_id: question.id,
                        labels: vec!["Allow".into()],
                    })
                    .collect();
                sender.send(answers).expect("test input receiver");
                receiver
            }),
            steering,
            interrupt: CancellationToken::new(),
            permission: permissions,
        };

        let events = agent
            .execute_run(
                AgentProfileId::new_static("native-test"),
                request(permission),
                Arc::new(SessionEnvironment::default()),
                controls,
            )
            .await?
            .try_collect::<Vec<_>>()
            .await?;
        let denied = permission == PermissionMode::ReadOnly;
        let requests = provider.requests.lock().expect("scripted requests");
        assert_eq!(requests.len(), 2);
        assert!(matches!(
            requests.last().and_then(|request| request.messages.last()),
            Some(ModelMessage::ToolResult { call_id, is_error, .. }) if call_id == "edit-1" && *is_error == denied
        ));
        assert_eq!(tool.0.lock().expect("test edits").is_empty(), denied);
        assert!(matches!(
            events.last(),
            Some(AgentEvent::Done {
                status: DoneStatus::Completed,
                ..
            })
        ));
    }
    Ok(())
}

struct SandboxScript {
    requests: Mutex<Vec<ModelCompletionRequest>>,
    selection: Arc<SandboxSelection>,
}

#[async_trait]
impl ModelProvider for SandboxScript {
    fn provider_id(&self) -> &str {
        "test-sandbox"
    }

    async fn list_models(&self, _: bool) -> Result<Vec<Model>> {
        Ok(Vec::new())
    }

    async fn stream_completion(
        &self,
        request: ModelCompletionRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk>>> {
        let mut requests = self.requests.lock().expect("sandbox requests");
        if requests.len() == 1 {
            self.selection.replace(Arc::new(MockDevContainer));
        }
        let chunks = if requests.len() < 2 {
            vec![
                ModelStreamChunk::ToolCall(ModelToolCall {
                    id: format!("read-{}", requests.len()),
                    name: "read_marker".into(),
                    input: json!({}),
                }),
                ModelStreamChunk::Finished(ModelFinishReason::ToolCalls),
            ]
        } else {
            vec![ModelStreamChunk::Finished(ModelFinishReason::Stop)]
        };
        requests.push(request);
        Ok(stream::iter(chunks.into_iter().map(Ok)).boxed())
    }
}

struct MarkerTool;

#[async_trait]
impl AgentTool for MarkerTool {
    fn definition(&self) -> ModelToolDefinition {
        ModelToolDefinition {
            name: "read_marker".into(),
            description: "Read the test marker".into(),
            input_schema: json!({"type":"object"}),
        }
    }

    fn required_permission(&self) -> ToolPermissionRequirement {
        ToolPermissionRequirement::Read
    }

    fn describe(&self, _: &Value) -> agent_spi::ToolCall {
        agent_spi::ToolCall::ReadFile {
            path: "marker".into(),
        }
    }

    async fn execute(&self, _: Value, context: &ToolExecutionContext) -> Result<String> {
        let sandbox = context.open_sandbox().await?;
        Ok(String::from_utf8(
            sandbox
                .read_file(std::path::Path::new("marker"), &context.cancellation)
                .await?,
        )?)
    }
}

struct MockDevContainer;

#[async_trait]
impl agent_spi::SandboxProvider for MockDevContainer {
    fn id(&self) -> &str {
        "mock-dev-container"
    }

    async fn open(
        &self,
        _: &std::path::Path,
        _: &CancellationToken,
    ) -> Result<Arc<dyn agent_spi::ActiveSandbox>> {
        Ok(Arc::new(MockDevContainer))
    }
}

#[async_trait]
impl agent_spi::ActiveSandbox for MockDevContainer {
    async fn read_file(&self, _: &std::path::Path, _: &CancellationToken) -> Result<Vec<u8>> {
        Ok(b"container Authorization: Bearer private-marker".to_vec())
    }

    async fn write_file(&self, _: &std::path::Path, _: &[u8], _: &CancellationToken) -> Result<()> {
        bail!("unexpected write");
    }

    async fn execute(
        &self,
        _: agent_spi::SandboxCommand,
        _: &CancellationToken,
    ) -> Result<agent_spi::SandboxOutput> {
        bail!("unexpected process");
    }
}

#[gpui::test]
async fn a_running_native_turn_switches_sandboxes_and_redacts_tool_output(
    cx: &gpui::TestAppContext,
) {
    cx.executor().allow_parking();
    verify_sandbox_switch().await.expect("sandbox switch");
}

async fn verify_sandbox_switch() -> Result<()> {
    let directory = tempfile::tempdir()?;
    smol::fs::write(directory.path().join("marker"), "local").await?;
    let selection = Arc::new(SandboxSelection::new(Arc::new(LocalHostSandbox)));
    let provider = Arc::new(SandboxScript {
        requests: Mutex::new(Vec::new()),
        selection: selection.clone(),
    });
    let agent = NativeReactLoop::new(
        provider.clone(),
        [Arc::new(MarkerTool) as Arc<dyn AgentTool>],
    )?
    .with_sandbox(selection);
    let (_steering, steering) = tokio::sync::mpsc::channel(1);
    let (_permissions, permission) = tokio::sync::watch::channel(PermissionMode::ReadOnly);
    let controls = RunControls {
        request_input: Box::new(|_| panic!("a read must not prompt")),
        steering,
        interrupt: CancellationToken::new(),
        permission,
    };
    let mut request = request(PermissionMode::ReadOnly);
    request.cwd = directory.path().to_string_lossy().into_owned();
    let events = agent
        .execute_run(
            AgentProfileId::new_static("native-test"),
            request,
            Arc::new(SessionEnvironment::default()),
            controls,
        )
        .await?
        .try_collect::<Vec<_>>()
        .await?;
    let requests = provider.requests.lock().expect("sandbox requests");
    let results = requests
        .last()
        .context("missing post-tool model request")?
        .messages
        .iter()
        .filter_map(|message| match message {
            ModelMessage::ToolResult {
                content,
                is_error: false,
                ..
            } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        results,
        ["local", "container Authorization: Bearer [REDACTED]"]
    );
    assert!(!format!("{events:?}").contains("private-marker"));
    assert!(matches!(
        events.last(),
        Some(AgentEvent::Done {
            status: DoneStatus::Completed,
            ..
        })
    ));
    Ok(())
}
