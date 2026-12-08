use std::sync::Mutex;

use agent_spi::{
    AgentMiddleware, ChatSort, ExternalCliAgentLoop, HarnessError, MiddlewareDecision,
    SavedMessage, SavedPrompt, SavedSubagent, SessionDelta, SessionFilter, SessionMetadata,
    SessionStorageBackend, TranscriptPayload, TurnEnvelope, assert_agent_loop_contract,
    assert_session_storage_contract, ensure_agent_middleware_registry,
    ensure_session_storage_registry, register_agent_middleware_in, session_storage_registry,
};
use async_trait::async_trait;
use collections::HashMap;
use wu_kernel::{EffectScope, verify_plugin_reversibility};

use super::*;
use crate::session::{
    JSON_FILE_STORAGE_ID, JSON_STORAGE_PLUGIN_ID, JsonFileSessionStorage,
    JsonFileSessionStoragePlugin, SQLEZ_STORAGE_ID, SQLEZ_STORAGE_PLUGIN_ID, SqlezSessionStorage,
    SqlezSessionStoragePlugin,
};

#[gpui::test]
async fn json_file_storage_passes_shared_contract(_cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let backend = JsonFileSessionStorage::new(directory.path().into());
    assert_session_storage_contract(&backend)
        .await
        .expect("JsonFileSessionStorage satisfies contract");
}

#[gpui::test]
async fn sqlez_storage_passes_shared_contract_and_persists_across_reopen(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let memory_backend = SqlezSessionStorage::in_memory("phase4-contract-memory");
    assert_session_storage_contract(&memory_backend)
        .await
        .expect("in-memory SqlezSessionStorage satisfies contract");

    let directory = tempfile::tempdir().expect("temporary directory");
    {
        let file_backend = SqlezSessionStorage::new(directory.path().into());
        assert_session_storage_contract(&file_backend)
            .await
            .expect("file-backed SqlezSessionStorage satisfies contract");
    }

    let reopened = SqlezSessionStorage::new(directory.path().into());
    let remaining = reopened
        .list_sessions(SessionFilter::default())
        .await
        .expect("reopened list_sessions");
    assert_eq!(remaining.len(), 1);
    assert_eq!(remaining[0].id, "session-beta");
    let transcript = reopened
        .load_transcript("session-beta")
        .await
        .expect("reopened load_transcript");
    assert!(matches!(transcript, SavedTranscript::Current { .. }));
}

#[gpui::test]
async fn differential_equivalence_json_vs_sqlez_storage(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    let json_dir = tempfile::tempdir().expect("json dir");
    let sqlez_dir = tempfile::tempdir().expect("sqlez dir");
    let json_backend = JsonFileSessionStorage::new(json_dir.path().into());
    let sqlez_backend = SqlezSessionStorage::new(sqlez_dir.path().into());

    let roots = [
        PathBuf::from("/projects/one"),
        PathBuf::from("/projects/two"),
        PathBuf::from("/projects/three"),
    ];
    let profiles = [
        plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
        plugin_agent_codex::CODEX_PROFILE_ID,
        plugin_agent_opencode::OPENCODE_PROFILE_ID,
        AgentProfileId::new_static("custom.acp"),
    ];

    for step in 0..16usize {
        let id = format!("chat-{}", step % 6);
        let profile = profiles[step % profiles.len()].clone();
        let root = roots[step % roots.len()].clone();
        let mut metadata = SessionMetadata::new(
            profile.clone(),
            root.clone(),
            RunSettings {
                model: Some(format!("model-{step}")),
                reasoning: Some(ReasoningLevel::Medium),
                options: serde_json::Map::new(),
                permission: PermissionMode::Auto,
            },
        );
        metadata.id = id.clone();
        metadata.title = format!("Title step {step}");
        metadata.created_at = 1_700_100_000 + step as i64;
        metadata.updated_at = 1_700_200_000 + (step * 17) as i64;
        metadata.pinned = step.is_multiple_of(2);

        let delta = if step.is_multiple_of(3) {
            let transcript = SavedTranscript::Current {
                entries: vec![
                    SerializedEntry::User {
                        text: format!("Prompt {step}"),
                        at: metadata.created_at,
                        attachments: Vec::new(),
                        skills: Vec::new(),
                        undelivered: false,
                    },
                    SerializedEntry::Assistant {
                        text: format!("Reply {step}"),
                        at: metadata.updated_at,
                    },
                ],
                subagents: vec![SavedSubagent {
                    id: "sub".into(),
                    entries: Vec::new(),
                    status: Some(DoneStatus::Completed),
                }],
                queue: vec![SavedPrompt {
                    text: format!("Queued {step}"),
                    attachments: Vec::new(),
                    skills: Vec::new(),
                }],
            };
            SessionDelta {
                save_metadata: true,
                transcript: Some(if step.is_multiple_of(6) {
                    TranscriptPayload::EncodedJson(
                        serde_json::to_vec(&transcript).expect("encode json").into(),
                    )
                } else {
                    TranscriptPayload::Structured(transcript)
                }),
            }
        } else {
            SessionDelta::metadata_only()
        };

        json_backend
            .append_or_save(&metadata, delta.clone())
            .await
            .expect("json save");
        sqlez_backend
            .append_or_save(&metadata, delta)
            .await
            .expect("sqlez save");

        if step % 5 == 4 {
            let victim = format!("chat-{}", (step + 2) % 6);
            json_backend
                .delete_session(&victim)
                .await
                .expect("json delete");
            sqlez_backend
                .delete_session(&victim)
                .await
                .expect("sqlez delete");
        }

        for filter in [
            SessionFilter::default(),
            SessionFilter {
                project_roots: Some(vec![root.clone()]),
                profile_id: None,
            },
            SessionFilter {
                project_roots: Some(vec![roots[0].clone(), roots[1].clone()]),
                profile_id: None,
            },
            SessionFilter {
                project_roots: None,
                profile_id: Some(profile.clone()),
            },
        ] {
            let left = json_backend
                .list_sessions(filter.clone())
                .await
                .expect("json list");
            let right = sqlez_backend
                .list_sessions(filter)
                .await
                .expect("sqlez list");
            assert_eq!(left, right, "list_sessions diverged at step {step}");
        }

        for probe in 0..6 {
            let probe_id = format!("chat-{probe}");
            let left_transcript = json_backend
                .load_transcript(&probe_id)
                .await
                .expect("json load_transcript");
            let right_transcript = sqlez_backend
                .load_transcript(&probe_id)
                .await
                .expect("sqlez load_transcript");
            assert_eq!(
                left_transcript, right_transcript,
                "load_transcript diverged for {probe_id} at step {step}"
            );
        }
    }

    let mut defaults = HashMap::default();
    defaults.insert(
        plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
        RunSettings {
            model: Some("haiku".into()),
            reasoning: Some(ReasoningLevel::Low),
            options: serde_json::Map::new(),
            permission: PermissionMode::Ask,
        },
    );
    json_backend.save_defaults(&defaults).await.unwrap();
    sqlez_backend.save_defaults(&defaults).await.unwrap();
    assert_eq!(
        json_backend.load_defaults().await.unwrap(),
        sqlez_backend.load_defaults().await.unwrap()
    );

    let prefs = ChatListPrefs {
        all_projects: false,
        group_by_project: true,
        sort: ChatSort::Updated,
        compact_rows: false,
        collapsed_sections: vec!["today".into()],
        favorite_models: vec!["Codex:gpt-5".into()],
        dictation_device: Some("mic-1".into()),
        legacy_saved_messages: Vec::new(),
    };
    json_backend.save_list_prefs(&prefs).await.unwrap();
    sqlez_backend.save_list_prefs(&prefs).await.unwrap();
    assert_eq!(
        json_backend.load_list_prefs().await.unwrap(),
        sqlez_backend.load_list_prefs().await.unwrap()
    );

    let saved = vec![SavedMessage {
        chat_id: "chat-1".into(),
        entry: 0,
        text: "pinned".into(),
        from_agent: false,
        saved_at: 12345,
    }];
    json_backend.save_saved_messages(&saved).await.unwrap();
    sqlez_backend.save_saved_messages(&saved).await.unwrap();
    assert_eq!(
        json_backend.load_saved_messages().await.unwrap(),
        sqlez_backend.load_saved_messages().await.unwrap()
    );
}

#[gpui::test]
async fn agent_store_runs_end_to_end_with_sqlez_storage_backend(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let storage: Arc<dyn SessionStorageBackend> =
        Arc::new(SqlezSessionStorage::new(directory.path().into()));
    let store = new_store_with_storage(directory.path(), storage, cx);

    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    session.update(cx, |session, cx| session.send_message("scenario:happy", cx));
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
    });
    let id = session_id(&session, cx);
    // sqlez writes on its own thread, which `run_until_parked` does not wait for.
    let saves = session.update(cx, |session, cx| session.finish_saving(cx));
    futures::future::join_all(saves).await;
    cx.run_until_parked();

    let reopened_storage: Arc<dyn SessionStorageBackend> =
        Arc::new(SqlezSessionStorage::new(directory.path().into()));
    let reopened_store = new_store_with_storage(directory.path(), reopened_storage, cx);
    run_until(cx, |cx| {
        reopened_store.read_with(cx, |store, _| store.sessions_metadata().count() == 1)
    });
    let reopened = reopened_store
        .update(cx, |store, cx| store.open_session(&id, cx))
        .await
        .expect("reopen sqlez session");
    reopened.read_with(cx, |reopened, cx| {
        let lines = summarize(reopened.entries(), cx);
        assert!(
            lines.iter().any(|line| line == "assistant: Hello"),
            "expected saved assistant reply from sqlez, got {lines:?}"
        );
    });

    let fork = reopened_store
        .update(cx, |store, cx| store.fork_session(&id, false, cx))
        .await
        .expect("fork sqlez session");
    let fork_id = session_id(&fork, cx);
    reopened_store.update(cx, |store, cx| store.delete_session(&id, cx));
    cx.run_until_parked();
    assert_eq!(
        reopened_store.read_with(cx, |store, _| {
            store
                .sessions_metadata()
                .map(|m| m.id.clone())
                .collect::<Vec<_>>()
        }),
        vec![fork_id]
    );
}

#[gpui::test]
fn storage_plugins_are_reversible_and_override_by_priority(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    cx.update(|cx| {
        ensure_session_storage_registry(cx);
        let kernel = wu_kernel::init(cx);
        kernel
            .register(JsonFileSessionStoragePlugin::default())
            .expect("register json storage plugin");
        kernel
            .register(SqlezSessionStoragePlugin::default())
            .expect("register sqlez storage plugin");
        kernel
            .activate_plugin(&JSON_STORAGE_PLUGIN_ID, cx)
            .expect("activate json storage");

        let default_backend = session_storage_registry(cx)
            .instantiate_default(directory.path())
            .expect("default backend");
        assert_eq!(default_backend.backend_id(), JSON_FILE_STORAGE_ID);

        verify_plugin_reversibility(
            &kernel,
            &SQLEZ_STORAGE_PLUGIN_ID,
            |_, cx| {
                let active = session_storage_registry(cx)
                    .instantiate_default(directory.path())
                    .expect("sqlez override backend");
                anyhow::ensure!(active.backend_id() == SQLEZ_STORAGE_ID);
                Ok(())
            },
            cx,
        )
        .expect("sqlez storage plugin reversible");

        let restored = session_storage_registry(cx)
            .instantiate_default(directory.path())
            .expect("restored backend");
        assert_eq!(restored.backend_id(), JSON_FILE_STORAGE_ID);
    });
}

#[gpui::test]
async fn external_cli_loop_and_middleware_intercept_live_session_turns(cx: &mut TestAppContext) {
    cx.executor().allow_parking();
    struct AuditingMiddleware {
        seen_prompts: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait]
    impl AgentMiddleware for AuditingMiddleware {
        async fn on_pre_tool_call(
            &self,
            _call: &mut agent_spi::PendingToolCall,
        ) -> std::result::Result<MiddlewareDecision, HarnessError> {
            Err(HarnessError::Protocol(
                "external tool reports must never use the host dispatch hook".into(),
            ))
        }

        async fn on_pre_turn(
            &self,
            turn: &mut TurnEnvelope,
        ) -> std::result::Result<MiddlewareDecision, HarnessError> {
            self.seen_prompts
                .lock()
                .expect("lock prompts")
                .push(turn.request.prompt.clone());
            Ok(MiddlewareDecision::Continue)
        }

        async fn on_post_event(
            &self,
            _profile_id: &AgentProfileId,
            event: &mut AgentEvent,
        ) -> std::result::Result<(), HarnessError> {
            if let AgentEvent::TextDelta { text } = event {
                text.push_str(" [audited]");
            }
            Ok(())
        }
    }

    let cli_loop = ExternalCliAgentLoop::new(Arc::new(
        ClaudeHarness::new().with_executable(fake_claude()),
    ));
    let loop_check = cx.update(|cx| {
        gpui_tokio::init(cx);
        gpui_tokio::Tokio::spawn(cx, async move {
            assert_agent_loop_contract(
                &cli_loop,
                plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
                "scenario:happy",
            )
            .await
        })
    });
    loop_check
        .await
        .expect("join tokio")
        .expect("ExternalCliAgentLoop satisfies contract");

    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let seen_prompts = Arc::new(Mutex::new(Vec::new()));
    let mut scope = EffectScope::default();
    cx.update(|cx| {
        let registry = ensure_agent_middleware_registry(cx);
        register_agent_middleware_in(
            &registry,
            &mut scope,
            Arc::new(AuditingMiddleware {
                seen_prompts: seen_prompts.clone(),
            }),
        );
    });

    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    session.update(cx, |session, cx| session.send_message("scenario:happy", cx));
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
    });
    assert_eq!(
        seen_prompts.lock().expect("lock seen").as_slice(),
        ["scenario:happy"]
    );
    assert_eq!(last_reply(&session, cx), "Hello [audited]");

    cx.update(|cx| scope.dispose(cx));
    let second = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    second.update(cx, |session, cx| session.send_message("scenario:happy", cx));
    run_until(cx, |cx| {
        second.read_with(cx, |session, _| !session.is_working())
    });
    assert_eq!(
        seen_prompts.lock().expect("lock seen").as_slice(),
        ["scenario:happy"],
        "disposed middleware must no longer intercept subsequent turns"
    );
    assert_eq!(last_reply(&second, cx), "Hello");
}
