use std::{path::Path, sync::Mutex, time::Duration};

use agent_spi::{
    AgentEvent, AgentLoop as _, AgentProfileId, DoneStatus, Model, ModelCompletionRequest,
    ModelFinishReason, ModelMessage, ModelProvider, ModelStreamChunk, ModelToolCall,
    PermissionMode, RunControls, RunRequest, SessionEnvironment, UserInputAnswer,
};
use futures::{
    TryStreamExt as _,
    io::AsyncReadExt as _,
    stream::{self, BoxStream},
};
use gpui::TestAppContext;
use http_client::{HttpClient as _, HttpRequestExt as _, RedirectPolicy, Request};
use language::DiagnosticSourceKind;
use lsp::{DiagnosticSeverity, LanguageServerId};
use plugin_agent_native_dsh::{NativeAgentPlugin, NativeReactLoop};
use project::{FakeFs, Fs as _};
use wu_kernel::verify_plugin_reversibility;

use super::*;

struct IdeScript(Mutex<Vec<ModelCompletionRequest>>);
const TEST_DIAGNOSTIC: &str = "live diagnostic Wu smoke 7342";

#[gpui::test]
fn native_agent_plugins_release_their_registrations(cx: &mut TestAppContext) {
    let provider = Arc::new(IdeScript(Mutex::new(Vec::new())));
    let agent = Arc::new(NativeReactLoop::new(provider.clone(), []).expect("native loop"));
    let profile = AgentProfileId::new_static("test.native-plugin");
    let native = NativeAgentPlugin::new(
        profile.clone(),
        SharedString::new_static("Native test agent"),
        provider,
        agent,
    );
    let native_id = native.manifest().id;
    let kernel = cx.update(wu_kernel::init);
    let registry = cx.update(agent_spi::ensure_agent_registry);
    kernel.register(native).expect("register native agent");
    kernel
        .register(IdeAgentToolsPlugin)
        .expect("register IDE tools");
    cx.update(|cx| {
        verify_plugin_reversibility(
            &kernel,
            &native_id,
            |_, _| {
                assert!(registry.contains(&profile));
                Ok(())
            },
            cx,
        )
        .expect("native agent must be reversible");
        assert!(!registry.contains(&profile));
        verify_plugin_reversibility(
            &kernel,
            &IDE_AGENT_TOOLS_PLUGIN_ID,
            |kernel, _| {
                kernel.shared(&PROJECT_AGENT_TOOLS)?;
                Ok(())
            },
            cx,
        )
        .expect("IDE tools must be reversible");
    });
}

#[async_trait]
impl ModelProvider for IdeScript {
    fn provider_id(&self) -> &str {
        "test-ide-provider"
    }

    async fn list_models(&self, _: bool) -> Result<Vec<Model>> {
        Ok(Vec::new())
    }

    async fn stream_completion(
        &self,
        request: ModelCompletionRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk>>> {
        let mut requests = self.0.lock().expect("IDE tool requests");
        let operation = match requests.len() {
            0 => Some(("read_editor_diagnostics", json!({"path":"main.txt"}))),
            1 => Some((
                "edit_editor_buffer",
                json!({"path":"main.txt","old_text":"unsaved","new_text":"updated"}),
            )),
            _ => None,
        };
        let events = if let Some((name, input)) = operation {
            vec![
                ModelStreamChunk::ToolCall(ModelToolCall {
                    id: format!("call-{}", requests.len()),
                    name: name.into(),
                    input,
                }),
                ModelStreamChunk::Finished(ModelFinishReason::ToolCalls),
            ]
        } else {
            vec![ModelStreamChunk::Finished(ModelFinishReason::Stop)]
        };
        requests.push(request);
        Ok(stream::iter(events.into_iter().map(Ok)).boxed())
    }
}

#[gpui::test]
async fn native_turn_reads_live_diagnostics_and_edits_dirty_buffer_with_one_undo(
    cx: &mut TestAppContext,
) {
    let provider = Arc::new(IdeScript(Mutex::new(Vec::new())));
    verify_editor_turn(cx, provider.clone()).await;
    assert!(provider.0.lock().expect("IDE tool requests").iter().any(|request| request.messages.iter().any(|message|
        matches!(message, ModelMessage::ToolResult { content, is_error: false, .. } if content.contains(TEST_DIAGNOSTIC)))));
}

#[gpui::test]
#[ignore = "calls the OpenAI API with OPENAI_API_KEY"]
async fn openai_native_editor_smoke_test(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let provider = Arc::new(OpenAiSmokeProvider {
        client: reqwest_client::ReqwestClient::new(),
        api_key: std::env::var("OPENAI_API_KEY").expect("OPENAI_API_KEY must be set"),
        model: std::env::var("WU_OPENAI_SMOKE_MODEL").unwrap_or_else(|_| "gpt-4.1-mini".into()),
    });
    let events = verify_editor_turn(cx, provider).await;
    let answer: String = events
        .iter()
        .filter_map(|event| match event {
            AgentEvent::TextDelta { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(answer.contains(TEST_DIAGNOSTIC), "{answer}");
}

async fn verify_editor_turn(
    cx: &mut TestAppContext,
    provider: Arc<dyn ModelProvider>,
) -> Vec<AgentEvent> {
    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    let filesystem = FakeFs::new(cx.executor());
    filesystem
        .insert_tree(Path::new("/workspace"), json!({"main.txt":"saved\n"}))
        .await;
    let project = Project::test(filesystem.clone(), [Path::new("/workspace")], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/workspace/main.txt", cx)
        })
        .await
        .expect("open editor buffer");
    buffer.update(cx, |buffer, cx| {
        buffer.edit([(0..5, "unsaved")], None, cx);
    });
    let lsp_store = project.read_with(cx, |project, _| project.lsp_store());
    lsp_store.update(cx, |lsp_store, cx| {
        lsp_store
            .update_diagnostics(
                LanguageServerId(0),
                lsp::PublishDiagnosticsParams {
                    uri: lsp::Uri::from_file_path("/workspace/main.txt").expect("file URI"),
                    version: None,
                    diagnostics: vec![lsp::Diagnostic {
                        range: lsp::Range::new(lsp::Position::new(0, 0), lsp::Position::new(0, 7)),
                        message: TEST_DIAGNOSTIC.into(),
                        severity: Some(DiagnosticSeverity::WARNING),
                        ..Default::default()
                    }],
                },
                None,
                DiagnosticSourceKind::Pushed,
                &[],
                cx,
            )
            .expect("publish diagnostics");
    });
    let ide = cx.update(|cx| IdeToolSession::new(&project, cx));
    let tools = ide.tools().iter().filter(|tool| {
        matches!(
            tool.definition().name.as_str(),
            "read_editor_diagnostics" | "edit_editor_buffer"
        )
    });
    let agent = NativeReactLoop::new(provider, tools.cloned()).expect("unique tools");
    let (_steering, steering) = tokio::sync::mpsc::channel(1);
    let (_permissions, permission) = tokio::sync::watch::channel(PermissionMode::AcceptEdits);
    let events = agent
        .execute_run(
            AgentProfileId::new_static("native-ide-test"),
            RunRequest {
                prompt: "Read the diagnostics for main.txt. Then replace the exact text \"unsaved\" with \"updated\" in main.txt. After both calls succeed, quote the diagnostic message exactly.".into(),
                model: None,
                reasoning: None,
                model_options: Default::default(),
                cwd: "/workspace".into(),
                permission: PermissionMode::AcceptEdits,
                resume: None,
                fork: None,
                attachments: Vec::new(),
                skills: Vec::new(),
                auto_compact_tokens: None,
                agent_options: Default::default(),
                drop_prompt: None,
                ephemeral: true,
            },
            Arc::new(SessionEnvironment::default()),
            RunControls {
                request_input: Box::new(|_| panic!("accepted edits should not require a prompt")),
                steering,
                interrupt: CancellationToken::new(),
                permission,
            },
        )
        .await
        .expect("native run")
        .try_collect::<Vec<_>>()
        .await
        .expect("native events");
    assert!(
        matches!(
            events.last(),
            Some(AgentEvent::Done {
                status: DoneStatus::Completed,
                ..
            })
        ),
        "{events:?}"
    );
    buffer.read_with(cx, |buffer, _| {
        assert_eq!(buffer.text(), "updated\n");
        assert!(buffer.is_dirty());
    });
    let (editor, cx) = cx.add_window_view(|window, cx| {
        editor::Editor::for_buffer(buffer.clone(), Some(project.clone()), window, cx)
    });
    editor.update_in(cx, |editor, window, cx| {
        editor.undo(&editor::actions::Undo, window, cx)
    });
    assert_eq!(buffer.read_with(cx, |buffer, _| buffer.text()), "unsaved\n");
    assert_eq!(
        filesystem
            .load(Path::new("/workspace/main.txt"))
            .await
            .expect("disk contents"),
        "saved\n"
    );
    events
}

struct OpenAiSmokeProvider {
    client: reqwest_client::ReqwestClient,
    api_key: String,
    model: String,
}

#[async_trait]
impl ModelProvider for OpenAiSmokeProvider {
    fn provider_id(&self) -> &str {
        "openai-smoke"
    }

    async fn list_models(&self, _: bool) -> Result<Vec<Model>> {
        Ok(Vec::new())
    }

    async fn stream_completion(
        &self,
        request: ModelCompletionRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk>>> {
        let messages: Vec<_> = request
            .messages
            .into_iter()
            .map(|message| match message {
                ModelMessage::System(content) => json!({"role":"system","content":content}),
                ModelMessage::User(content) => json!({"role":"user","content":content}),
                ModelMessage::ToolResult {
                    call_id, content, ..
                } => {
                    json!({"role":"tool","tool_call_id":call_id,"content":content})
                }
                ModelMessage::Assistant { text, tool_calls } => json!({
                    "role":"assistant","content":text,
                    "tool_calls":tool_calls.into_iter().map(|call| json!({
                        "id":call.id,"type":"function",
                        "function":{"name":call.name,"arguments":call.input.to_string()},
                    })).collect::<Vec<_>>(),
                }),
            })
            .collect();
        let tools: Vec<_> = request.tools.into_iter().map(|tool| json!({
            "type":"function",
            "function":{"name":tool.name,"description":tool.description,"parameters":tool.input_schema},
        })).collect();
        let body = serde_json::to_vec(&json!({
            "model":self.model,
            "messages":messages,
            "tools":tools,
            "parallel_tool_calls":false,
            "max_completion_tokens":128,
        }))?;
        let mut authorization =
            http_client::http::HeaderValue::from_str(&format!("Bearer {}", self.api_key))
                .context("invalid OpenAI credential header")?;
        authorization.set_sensitive(true);
        let response = self
            .client
            .send(
                Request::post("https://api.openai.com/v1/chat/completions")
                    .header("Authorization", authorization)
                    .header("Content-Type", "application/json")
                    .follow_redirects(RedirectPolicy::NoFollow)
                    .timeout(Duration::from_secs(30))
                    .body(body.into())?,
            )
            .await?;
        ensure!(
            response.status().is_success(),
            "OpenAI smoke test returned HTTP {}",
            response.status()
        );
        let mut body = Vec::new();
        response
            .into_body()
            .take(128 * 1024)
            .read_to_end(&mut body)
            .await?;
        let completion: Value = serde_json::from_slice(&body)?;
        let choice = completion["choices"]
            .get(0)
            .context("missing OpenAI completion")?;
        let message = &choice["message"];
        let mut events = Vec::new();
        if let Some(text) = message["content"].as_str() {
            events.push(ModelStreamChunk::TextDelta(text.into()));
        }
        if let Some(calls) = message["tool_calls"].as_array() {
            for call in calls {
                let function = &call["function"];
                events.push(ModelStreamChunk::ToolCall(ModelToolCall {
                    id: call["id"].as_str().context("missing tool call ID")?.into(),
                    name: function["name"]
                        .as_str()
                        .context("missing tool name")?
                        .into(),
                    input: serde_json::from_str(
                        function["arguments"]
                            .as_str()
                            .context("missing tool arguments")?,
                    )?,
                }));
            }
        }
        let finish = match choice["finish_reason"].as_str() {
            Some("stop") => ModelFinishReason::Stop,
            Some("tool_calls") => ModelFinishReason::ToolCalls,
            other => anyhow::bail!("unexpected OpenAI finish reason {other:?}"),
        };
        events.push(ModelStreamChunk::Finished(finish));
        Ok(stream::iter(events.into_iter().map(Ok)).boxed())
    }
}

async fn run_ide_tool(
    session: &IdeToolSession,
    name: &str,
    input: Value,
    working_directory: &str,
) -> Result<String> {
    let tool = session
        .tools()
        .iter()
        .find(|tool| tool.definition().name == name)
        .with_context(|| format!("missing IDE tool {name}"))?;
    tool.execute(
        input,
        &agent_spi::ToolExecutionContext {
            working_directory: working_directory.into(),
            cancellation: CancellationToken::new(),
            sandbox_selection: None,
        },
    )
    .await
}

fn init_ide_test(cx: &mut TestAppContext) {
    cx.update(|cx| {
        workspace::AppState::test(cx);
    });
}

#[gpui::test]
async fn symbol_and_definition_tools_query_the_live_language_server(cx: &mut TestAppContext) {
    init_ide_test(cx);
    let filesystem = FakeFs::new(cx.executor());
    filesystem
        .insert_tree(
            Path::new("/workspace"),
            json!({
                "a.rs": "fn alpha() {}\n",
                "b.rs": "fn beta() { alpha() }\n",
            }),
        )
        .await;
    let project = Project::test(filesystem, [Path::new("/workspace")], cx).await;
    let language_registry = project.read_with(cx, |project, _| project.languages().clone());
    language_registry.add(language::rust_lang());
    let mut fake_servers = language_registry.register_fake_lsp(
        "Rust",
        language::FakeLspAdapter {
            capabilities: lsp::ServerCapabilities {
                workspace_symbol_provider: Some(lsp::OneOf::Left(true)),
                definition_provider: Some(lsp::OneOf::Left(true)),
                ..Default::default()
            },
            ..Default::default()
        },
    );
    let (_buffer, _language_server_handle) = project
        .update(cx, |project, cx| {
            project.open_local_buffer_with_lsp("/workspace/b.rs", cx)
        })
        .await
        .expect("open buffer with language server");
    let fake_server = fake_servers.next().await.expect("fake language server");
    cx.executor().run_until_parked();

    let a_uri = lsp::Uri::from_file_path("/workspace/a.rs").expect("file URI");
    fake_server.set_request_handler::<lsp::WorkspaceSymbolRequest, _, _>({
        let a_uri = a_uri.clone();
        move |params, _| {
            let a_uri = a_uri.clone();
            async move {
                assert_eq!(params.query, "alpha");
                #[allow(deprecated)]
                let symbol = lsp::SymbolInformation {
                    name: "alpha".into(),
                    kind: lsp::SymbolKind::FUNCTION,
                    tags: None,
                    deprecated: None,
                    location: lsp::Location::new(
                        a_uri,
                        lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 8)),
                    ),
                    container_name: None,
                };
                Ok(Some(lsp::WorkspaceSymbolResponse::Flat(vec![symbol])))
            }
        }
    });
    fake_server.set_request_handler::<lsp::request::GotoDefinition, _, _>(move |params, _| {
        let a_uri = a_uri.clone();
        async move {
            assert_eq!(
                params.text_document_position_params.position,
                lsp::Position::new(0, 13)
            );
            Ok(Some(lsp::GotoDefinitionResponse::Scalar(
                lsp::Location::new(
                    a_uri,
                    lsp::Range::new(lsp::Position::new(0, 3), lsp::Position::new(0, 8)),
                ),
            )))
        }
    });

    let session = cx.update(|cx| IdeToolSession::new(&project, cx));
    let range = json!({"start":{"line":0,"column":3},"end":{"line":0,"column":8}});

    let symbols: Value = serde_json::from_str(
        &run_ide_tool(
            &session,
            "find_workspace_symbols",
            json!({"query":"alpha"}),
            "/workspace",
        )
        .await
        .expect("workspace symbols"),
    )
    .expect("symbol JSON");
    assert_eq!(
        symbols,
        json!([{"name":"alpha","path":"a.rs","range":range.clone()}])
    );

    let definitions: Value = serde_json::from_str(
        &run_ide_tool(
            &session,
            "go_to_definition",
            json!({"path":"b.rs","line":0,"column":13}),
            "/workspace",
        )
        .await
        .expect("definitions"),
    )
    .expect("definition JSON");
    assert_eq!(definitions, json!([{"path":"a.rs","range":range}]));

    let outside = run_ide_tool(
        &session,
        "go_to_definition",
        json!({"path":"../b.rs","line":0,"column":13}),
        "/workspace",
    )
    .await;
    assert!(outside.is_err(), "paths must stay inside the worktree");
}

#[gpui::test]
async fn git_tools_read_the_diff_and_stage_only_the_requested_hunk(cx: &mut TestAppContext) {
    init_ide_test(cx);
    let committed = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
    let working = "ONE\ntwo\nthree\nfour\nfive\nsix\nSEVEN\n";
    let filesystem = FakeFs::new(cx.executor());
    filesystem
        .insert_tree(Path::new("/repo"), json!({".git": {}, "file.txt": working}))
        .await;
    filesystem.set_head_for_repo(
        Path::new("/repo/.git"),
        &[("file.txt", committed.into())],
        "deadbeef",
    );
    filesystem.set_index_for_repo(Path::new("/repo/.git"), &[("file.txt", committed.into())]);
    let project = Project::test(filesystem.clone(), [Path::new("/repo")], cx).await;
    let buffer = project
        .update(cx, |project, cx| {
            project.open_local_buffer("/repo/file.txt", cx)
        })
        .await
        .expect("open buffer");
    cx.executor().run_until_parked();
    let session = cx.update(|cx| IdeToolSession::new(&project, cx));

    run_ide_tool(&session, "read_git_diff", json!({}), "/repo")
        .await
        .expect("diff of the active repository");
    assert!(
        run_ide_tool(&session, "read_git_diff", json!({}), "/repo/nested")
            .await
            .is_err(),
        "a repository outside the working directory must not be read"
    );

    buffer.update(cx, |buffer, cx| buffer.edit([(0..0, "x")], None, cx));
    assert!(
        run_ide_tool(
            &session,
            "stage_git_hunks",
            json!({"path":"file.txt","start":0,"end":4}),
            "/repo",
        )
        .await
        .is_err(),
        "dirty buffers must be saved before staging"
    );
    buffer.update(cx, |buffer, cx| buffer.undo(cx));
    cx.executor().run_until_parked();

    run_ide_tool(
        &session,
        "stage_git_hunks",
        json!({"path":"file.txt","start":0,"end":4}),
        "/repo",
    )
    .await
    .expect("stage the first hunk");
    cx.executor().run_until_parked();
    let index = filesystem
        .with_git_state(Path::new("/repo/.git"), false, |state| {
            state
                .index_contents
                .get(&git::repository::repo_path("file.txt"))
                .cloned()
        })
        .expect("fake repository state")
        .expect("indexed file");
    assert_eq!(index, b"ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n");
}

struct MutatingToolScript(Mutex<Vec<ModelCompletionRequest>>);

#[async_trait]
impl ModelProvider for MutatingToolScript {
    fn provider_id(&self) -> &str {
        "test-mutating-ide-provider"
    }

    async fn list_models(&self, _: bool) -> Result<Vec<Model>> {
        Ok(Vec::new())
    }

    async fn stream_completion(
        &self,
        request: ModelCompletionRequest,
        _: CancellationToken,
    ) -> Result<BoxStream<'static, Result<ModelStreamChunk>>> {
        let mut requests = self.0.lock().expect("mutating tool requests");
        let events = if requests.is_empty() {
            vec![
                ModelStreamChunk::ToolCall(ModelToolCall {
                    id: "stage".into(),
                    name: "stage_git_hunks".into(),
                    input: json!({"path":"file.txt","start":0,"end":4}),
                }),
                ModelStreamChunk::ToolCall(ModelToolCall {
                    id: "edit".into(),
                    name: "edit_editor_buffer".into(),
                    input: json!({"path":"file.txt","old_text":"SEVEN","new_text":"Seven"}),
                }),
                ModelStreamChunk::Finished(ModelFinishReason::ToolCalls),
            ]
        } else {
            vec![ModelStreamChunk::Finished(ModelFinishReason::Stop)]
        };
        requests.push(request);
        Ok(stream::iter(events.into_iter().map(Ok)).boxed())
    }
}

#[gpui::test]
async fn read_only_and_dont_ask_block_buffer_edits_and_git_staging(cx: &mut TestAppContext) {
    init_ide_test(cx);
    let committed = "one\ntwo\nthree\nfour\nfive\nsix\nseven\n";
    let working = "ONE\ntwo\nthree\nfour\nfive\nsix\nSEVEN\n";
    for (permission, allowed) in [
        (PermissionMode::ReadOnly, false),
        (PermissionMode::DontAsk, false),
        (PermissionMode::Ask, true),
        (PermissionMode::AcceptEdits, true),
        (PermissionMode::FullAccess, true),
    ] {
        let filesystem = FakeFs::new(cx.executor());
        filesystem
            .insert_tree(Path::new("/repo"), json!({".git": {}, "file.txt": working}))
            .await;
        filesystem.set_head_for_repo(
            Path::new("/repo/.git"),
            &[("file.txt", committed.into())],
            "deadbeef",
        );
        filesystem.set_index_for_repo(Path::new("/repo/.git"), &[("file.txt", committed.into())]);
        let project = Project::test(filesystem.clone(), [Path::new("/repo")], cx).await;
        let buffer = project
            .update(cx, |project, cx| {
                project.open_local_buffer("/repo/file.txt", cx)
            })
            .await
            .expect("open buffer");
        cx.executor().run_until_parked();
        let session = cx.update(|cx| IdeToolSession::new(&project, cx));
        let provider = Arc::new(MutatingToolScript(Mutex::new(Vec::new())));
        let agent = NativeReactLoop::new(provider.clone(), session.tools().iter().cloned())
            .expect("unique tools");
        let (_steering, steering) = tokio::sync::mpsc::channel(1);
        let (_permissions, permission_receiver) = tokio::sync::watch::channel(permission);
        let events = agent
            .execute_run(
                AgentProfileId::new_static("native-ide-permission-test"),
                RunRequest {
                    prompt: "Stage the first hunk, then edit the buffer.".into(),
                    model: None,
                    reasoning: None,
                    model_options: Default::default(),
                    cwd: "/repo".into(),
                    permission,
                    resume: None,
                    fork: None,
                    attachments: Vec::new(),
                    skills: Vec::new(),
                    auto_compact_tokens: None,
                    agent_options: Default::default(),
                    drop_prompt: None,
                    ephemeral: true,
                },
                Arc::new(SessionEnvironment::default()),
                RunControls {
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
                    permission: permission_receiver,
                },
            )
            .await
            .expect("native run")
            .try_collect::<Vec<_>>()
            .await
            .expect("native events");
        cx.executor().run_until_parked();
        assert!(
            matches!(
                events.last(),
                Some(AgentEvent::Done {
                    status: DoneStatus::Completed,
                    ..
                })
            ),
            "{permission:?}: {events:?}"
        );
        let requests = provider.0.lock().expect("mutating tool requests");
        let failed_calls = requests
            .last()
            .map(|request| {
                request
                    .messages
                    .iter()
                    .filter_map(|message| match message {
                        ModelMessage::ToolResult {
                            call_id,
                            is_error: true,
                            ..
                        } => Some(call_id.as_str()),
                        _ => None,
                    })
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        let expected_failures: &[&str] = if allowed { &[] } else { &["stage", "edit"] };
        assert_eq!(failed_calls, expected_failures, "{permission:?}");
        let index = filesystem
            .with_git_state(Path::new("/repo/.git"), false, |state| {
                state
                    .index_contents
                    .get(&git::repository::repo_path("file.txt"))
                    .cloned()
            })
            .expect("fake repository state")
            .expect("indexed file");
        let expected_index = if allowed {
            "ONE\ntwo\nthree\nfour\nfive\nsix\nseven\n"
        } else {
            committed
        };
        assert_eq!(index, expected_index.as_bytes(), "{permission:?}");
        let expected_text = if allowed {
            "ONE\ntwo\nthree\nfour\nfive\nsix\nSeven\n"
        } else {
            working
        };
        assert_eq!(
            buffer.read_with(cx, |buffer, _| buffer.text()),
            expected_text,
            "{permission:?}"
        );
    }
}
