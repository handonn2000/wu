use super::*;

#[gpui::test]
async fn subagent_activity_gets_its_own_saved_transcript(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    feed_subagent(&session, cx);
    session.read_with(cx, |session, cx| {
        assert_eq!(summarize(session.entries(), cx), ["tool spawn-1: Running"]);
        let subagent = session.subagent("spawn-1").expect("subagent recorded");
        assert_eq!(
            summarize(subagent.entries(), cx),
            [
                "user: Scan the repo",
                "assistant: Looking",
                "tool child-tool: Running"
            ]
        );
        assert_eq!(subagent.status(), None);
    });
    session.update(cx, |session, cx| {
        session.apply_event(
            AgentEvent::Subagent {
                parent_tool_use_id: "spawn-1".into(),
                event: Box::new(AgentEvent::Done {
                    status: DoneStatus::Completed,
                    result: None,
                    error: None,
                    session_id: None,
                }),
            },
            cx,
        );
        assert!(!session.subagent_running("spawn-1"));
    });

    let id = session_id(&session, cx);
    session.update(cx, |session, cx| session.touch(cx));
    cx.executor().advance_clock(SAVE_DEBOUNCE * 2);
    cx.run_until_parked();
    let reopened_store = new_store(directory.path(), cx);
    cx.run_until_parked();
    let reopened = reopened_store
        .update(cx, |store, cx| store.open_session(&id, cx))
        .await
        .expect("chat reopens");
    reopened.read_with(cx, |session, cx| {
        let subagent = session.subagent("spawn-1").expect("subagent saved");
        assert_eq!(subagent.status(), Some(DoneStatus::Completed));
        assert_eq!(
            summarize(subagent.entries(), cx),
            [
                "user: Scan the repo",
                "assistant: Looking",
                "tool child-tool: Canceled"
            ]
        );
    });
}

#[gpui::test]
async fn a_background_subagent_runs_after_the_turn_that_spawned_it(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    feed_subagent(&session, cx);
    session.update(cx, |session, cx| {
        let (steering, _) = tokio::sync::mpsc::channel(1);
        session.run = Some(ActiveRun {
            steering,
            interrupt: CancellationToken::new(),
            stopping_turn: false,
            stop_acknowledged: None,
            stop_timeout: None,
            permission: tokio::sync::watch::channel(PermissionMode::Ask).0,
            _events: Task::ready(()),
        });
        for event in [
            AgentEvent::TaskStarted {
                task_id: "agent-task".into(),
                tool_use_id: Some("spawn-1".into()),
                kind: agent_harness::BackgroundTaskKind::Agent,
                description: "Scan the repo".into(),
            },
            AgentEvent::ToolResult {
                id: "spawn-1".into(),
                is_error: false,
                output: Some("Started in the background".into()),
                diff: None,
            },
            AgentEvent::Done {
                status: DoneStatus::Completed,
                result: None,
                error: None,
                session_id: None,
            },
        ] {
            session.apply_event(event, cx);
        }
        assert!(!session.is_working());
        assert!(session.subagent_running("spawn-1"));
        session.apply_event(
            AgentEvent::TaskFinished {
                task_id: "agent-task".into(),
                status: DoneStatus::Completed,
            },
            cx,
        );
        assert!(!session.subagent_running("spawn-1"));
    });
}

#[gpui::test]
async fn claude_background_subagent_traffic_lands_in_its_transcript(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    session.update(cx, |session, cx| session.send_message("scenario:wake", cx));
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| {
            session.run.is_none() && !session.is_working()
        })
    });
    session.read_with(cx, |session, cx| {
        let subagent = session.subagent("toolu_agent").expect("subagent recorded");
        assert_eq!(
            summarize(subagent.entries(), cx),
            ["assistant: sub working", "tool sub-t1: Completed"]
        );
        assert!(!summarize(session.entries(), cx).contains(&"assistant: sub working".into()));
    });
}

#[test]
fn transcripts_saved_before_subagents_still_load() {
    let saved: SavedTranscript =
        serde_json::from_str(r#"[{"type":"user","text":"hi","at":1}]"#).expect("parses");
    assert!(matches!(saved, SavedTranscript::EntriesOnly(entries) if entries.len() == 1));
    let saved: SavedTranscript =
        serde_json::from_str(r#"{"entries":[],"subagents":[{"id":"a","entries":[]}]}"#)
            .expect("parses");
    assert!(matches!(saved, SavedTranscript::Current { subagents, .. } if subagents.len() == 1));
    let saved: SavedTranscript =
        serde_json::from_str(r#"{"entries":[],"queue":[{"text":"later"}]}"#).expect("parses");
    assert!(matches!(saved, SavedTranscript::Current { queue, .. } if queue.len() == 1));
}

#[gpui::test]
async fn new_chats_start_with_the_default_effort_and_permission(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let remembered = RunSettings {
        model: Some("opus".into()),
        reasoning: Some(ReasoningLevel::Low),
        permission: PermissionMode::Ask,
        ..RunSettings::default()
    };
    let remembered_without_permission = RunSettings {
        permission: PermissionMode::Auto,
        ..remembered.clone()
    };
    store.update(cx, |store, cx| {
        store.remember_settings(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            remembered.clone(),
            cx,
        );
        store.remember_settings(plugin_agent_codex::CODEX_PROFILE_ID, remembered.clone(), cx);
    });
    let new_chat_settings = |kind: AgentProfileId, cx: &mut TestAppContext| {
        store.update(cx, |store, cx| {
            let session = store.create_session(kind, directory.path().to_path_buf(), cx);
            session.read(cx).settings().clone()
        })
    };
    assert_eq!(
        new_chat_settings(plugin_agent_claude::CLAUDE_CODE_PROFILE_ID, cx),
        remembered_without_permission
    );

    update_chat_settings(cx, |content| {
        content.default_effort = Some(crate::agent_chat_settings::AgentChatDefaultEffort::High);
        content.default_permission = Some(collections::BTreeMap::from_iter([(
            "claude_code".to_string(),
            crate::agent_chat_settings::AgentPermissionDefault::Bypass,
        )]));
    });
    let claude = new_chat_settings(plugin_agent_claude::CLAUDE_CODE_PROFILE_ID, cx);
    assert_eq!(claude.model.as_deref(), Some("opus"));
    assert_eq!(claude.reasoning, Some(ReasoningLevel::High));
    assert_eq!(claude.permission, PermissionMode::FullAccess);
    let codex = new_chat_settings(plugin_agent_codex::CODEX_PROFILE_ID, cx);
    assert_eq!(codex.reasoning, Some(ReasoningLevel::High));
    assert_eq!(codex.permission, PermissionMode::Auto);
}

#[test]
fn effort_the_model_does_not_offer_falls_back_to_the_model_default() {
    let model = |id: &str, levels: Vec<ReasoningLevel>| Model {
        id: id.into(),
        label: id.into(),
        description: None,
        reasoning_levels: levels,
        options: Vec::new(),
    };
    let models = [
        model(
            "gpt",
            vec![
                ReasoningLevel::Low,
                ReasoningLevel::Medium,
                ReasoningLevel::High,
            ],
        ),
        model("haiku", Vec::new()),
    ];
    let settings = |model: &str, reasoning| RunSettings {
        model: Some(model.into()),
        reasoning: Some(reasoning),
        ..RunSettings::default()
    };
    assert_eq!(
        reasoning_for_model(&settings("gpt", ReasoningLevel::Max), &models),
        Some(Some(ReasoningLevel::High))
    );
    assert_eq!(
        reasoning_for_model(&settings("gpt", ReasoningLevel::Low), &models),
        None
    );
    assert_eq!(
        reasoning_for_model(&settings("haiku", ReasoningLevel::High), &models),
        Some(None)
    );
    assert_eq!(
        reasoning_for_model(&settings("custom", ReasoningLevel::Max), &models),
        None
    );
}

#[gpui::test]
async fn messages_sent_while_working_steer_when_set_to(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    use_quick_stopping_claude(&store, cx);
    update_chat_settings(cx, |content| {
        content.while_working = Some(crate::agent_chat_settings::AgentChatWhileWorking::Steer);
    });
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    session.update(cx, |session, cx| {
        session.send_message("scenario:interrupt", cx)
    });
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| session.run.is_some())
    });
    session.update(cx, |session, cx| session.send_message("change of plan", cx));
    assert!(session.read_with(cx, |session, _| session.queue().is_empty()));
    assert_eq!(
        user_texts(&session, cx),
        ["scenario:interrupt", "change of plan"]
    );
}

#[gpui::test]
async fn messages_sent_while_working_queue_and_go_out_after_the_turn(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    use_quick_stopping_claude(&store, cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    session.update(cx, |session, cx| {
        session.send_message("scenario:interrupt", cx)
    });
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| session.run.is_some())
    });
    session.update(cx, |session, cx| {
        session.send_message("first queued", cx);
        session.send_message("second queued", cx);
        session.send_message("third queued", cx);
    });
    let ids: Vec<u64> = session.read_with(cx, |session, _| {
        session.queue().iter().map(|queued| queued.id).collect()
    });
    assert_eq!(ids.len(), 3);
    assert_eq!(user_texts(&session, cx), ["scenario:interrupt"]);
    session.update(cx, |session, cx| {
        session.move_queued(ids[2], 0, cx);
        session.remove_queued(ids[1], cx);
    });
    let prompt = session
        .update(cx, |session, cx| session.begin_queued_edit(ids[0], cx))
        .expect("queued message");
    session.update(cx, |session, cx| {
        session.finish_queued_edit(
            ids[0],
            Some(Prompt::text(format!("{} edited", prompt.text))),
            cx,
        )
    });
    let queued: Vec<String> = session.read_with(cx, |session, _| {
        session
            .queue()
            .iter()
            .map(|queued| queued.prompt.text.clone())
            .collect()
    });
    assert_eq!(queued, ["third queued", "first queued edited"]);

    session.update(cx, |session, cx| {
        session.apply_event(
            AgentEvent::Done {
                status: DoneStatus::Completed,
                result: None,
                error: None,
                session_id: None,
            },
            cx,
        );
    });
    assert_eq!(
        user_texts(&session, cx),
        ["scenario:interrupt", "third queued"]
    );
    session.read_with(cx, |session, _| {
        assert_eq!(session.queue().len(), 1);
        assert!(session.is_working());
    });
}

#[gpui::test]
async fn send_now_shows_the_message_and_queue_order_survives_idle(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    use_quick_stopping_claude(&store, cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    session.update(cx, |session, cx| {
        session.send_message("scenario:interrupt", cx)
    });
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| session.run.is_some())
    });
    session.update(cx, |session, cx| session.send_message("scenario:happy", cx));
    let id = session.read_with(cx, |session, _| session.queue()[0].id);
    session.update(cx, |session, cx| session.send_queued_now(id, cx));
    assert_eq!(
        user_texts(&session, cx),
        ["scenario:interrupt", "scenario:happy"]
    );
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
            && last_reply(&session, cx) == "Hello"
    });

    session.update(cx, |session, cx| {
        session.enqueue(Prompt::text("older"), cx);
        session.send_message("newer", cx);
    });
    assert_eq!(
        user_texts(&session, cx).last().map(String::as_str),
        Some("older")
    );
    let queued: Vec<String> = session.read_with(cx, |session, _| {
        session
            .queue()
            .iter()
            .map(|queued| queued.prompt.text.clone())
            .collect()
    });
    assert_eq!(queued, ["newer"]);
}

#[gpui::test]
async fn the_queue_continues_after_a_failed_turn_but_not_after_stop(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let done = |status| AgentEvent::Done {
        status,
        result: None,
        error: None,
        session_id: None,
    };
    session.update(cx, |session, cx| {
        session.enqueue(Prompt::text("after error"), cx);
        session.working = true;
        session.apply_event(done(DoneStatus::Errored), cx);
    });
    assert_eq!(
        user_texts(&session, cx).last().map(String::as_str),
        Some("after error")
    );

    session.update(cx, |session, cx| {
        session.enqueue(Prompt::text("after stop"), cx);
        session.stop(cx);
        session.working = true;
        session.apply_event(done(DoneStatus::Interrupted), cx);
        session.run_ended(cx);
    });
    session.read_with(cx, |session, _| assert_eq!(session.queue().len(), 1));
}

#[gpui::test]
async fn a_queued_message_being_edited_stays_saved_and_is_not_sent(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    enqueue(&session, "being edited", cx);
    enqueue(&session, "next up", cx);
    let edited_id = session.read_with(cx, |session, _| session.queue()[0].id);
    let prompt = session
        .update(cx, |session, cx| session.begin_queued_edit(edited_id, cx))
        .expect("queued message");
    assert_eq!(prompt.text, "being edited");
    assert_eq!(saved_queue(&session, cx), ["being edited", "next up"]);

    session.update(cx, |session, cx| {
        session.working = true;
        session.apply_event(
            AgentEvent::Done {
                status: DoneStatus::Completed,
                result: None,
                error: None,
                session_id: None,
            },
            cx,
        );
    });
    assert_eq!(
        user_texts(&session, cx).last().map(String::as_str),
        Some("next up")
    );
    assert_eq!(saved_queue(&session, cx), ["being edited"]);

    session.update(cx, |session, cx| {
        session.finish_queued_edit(edited_id, Some(Prompt::text("  ")), cx)
    });
    session.read_with(cx, |session, _| assert_eq!(session.editing_queued(), None));
    assert_eq!(saved_queue(&session, cx), ["being edited"]);
}

#[gpui::test]
async fn retrying_keeps_unrelated_errors(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    session.update(cx, |session, cx| {
        session.transcript.push_notice("older crash".into(), true);
        session
            .transcript
            .push_user("failed".into(), Vec::new(), Vec::new());
        session.fail_run("could not start".into(), cx);
    });
    let index = session.read_with(cx, |session, _| {
        session
            .entries()
            .iter()
            .position(|entry| {
                matches!(
                    entry,
                    Entry::User {
                        undelivered: true,
                        ..
                    }
                )
            })
            .expect("undelivered message")
    });
    session.update(cx, |session, cx| session.retry_undelivered(index, cx));
    session.read_with(cx, |session, cx| {
        let summary = summarize(session.entries(), cx);
        assert_eq!(summary[0], "notice: older crash");
        assert!(!summary.contains(&"notice: could not start".to_string()));
        assert_eq!(
            summary
                .iter()
                .filter(|line| *line == "user: failed")
                .count(),
            1
        );
    });
}

#[gpui::test]
async fn pins_and_names_are_saved_without_opening_the_chat(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let id = store.update(cx, |store, cx| {
        let session = store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        );
        session.update(cx, |session, cx| session.touch(cx));
        session.read(cx).metadata().id.clone()
    });
    store.update(cx, |store, _| store.live.clear());
    store.update(cx, |store, cx| {
        store.rename_session(&id, "  Renamed  ".into(), cx);
        store.set_pinned(&id, true, cx);
    });
    cx.run_until_parked();
    let reopened = new_store(directory.path(), cx);
    cx.run_until_parked();
    reopened.read_with(cx, |store, cx| {
        let summary = &store.sessions_in(&[directory.path().to_path_buf()], cx)[0];
        assert_eq!(summary.title.as_ref(), "Renamed");
        assert!(summary.pinned);
    });
}

#[gpui::test]
async fn saved_messages_toggle_persist_and_leave_with_their_chat(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    cx.run_until_parked();
    let id = store.update(cx, |store, cx| {
        let session = store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        );
        session.read(cx).metadata().id.clone()
    });
    store.update(cx, |store, cx| {
        store.toggle_saved_message(&id, 0, "fix the bug".into(), false, cx);
        store.toggle_saved_message(&id, 1, "Fixed it.".into(), true, cx);
        store.toggle_saved_message(&id, 1, "Fixed it.".into(), true, cx);
        store.toggle_saved_message(&id, 3, "Old reply".into(), true, cx);
        store.toggle_saved_message(&id, 3, "Old reply, then more".into(), true, cx);
    });
    cx.run_until_parked();
    let saved = |store: &Entity<AgentStore>, cx: &mut TestAppContext| {
        store.read_with(cx, |store, _| {
            store
                .saved_messages()
                .iter()
                .map(|message| (message.entry, message.text.clone()))
                .collect::<Vec<_>>()
        })
    };
    let expected = vec![
        (0, "fix the bug".to_string()),
        (3, "Old reply, then more".to_string()),
    ];
    assert_eq!(saved(&store, cx), expected);
    let reopened = new_store(directory.path(), cx);
    cx.run_until_parked();
    assert_eq!(saved(&reopened, cx), expected);

    reopened.update(cx, |store, cx| store.delete_session(&id, cx));
    assert!(saved(&reopened, cx).is_empty());
}

#[gpui::test]
async fn messages_saved_with_the_chat_list_move_to_their_own_file(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let saved = serde_json::json!({
        "chat_id": "a",
        "entry": 2,
        "text": "Fixed it.",
        "from_agent": true,
        "saved_at": 1,
    });
    std::fs::write(
        chat_list_path(directory.path()),
        serde_json::json!({ "compact_rows": true, "saved_messages": [saved] }).to_string(),
    )
    .expect("chat list");
    let store = new_store(directory.path(), cx);
    cx.run_until_parked();
    store.read_with(cx, |store, _| {
        assert!(store.list_prefs().compact_rows);
        assert_eq!(store.saved_text("a", 2), Some("Fixed it."));
    });
    let file = |path: PathBuf| std::fs::read_to_string(path).expect("written");
    assert!(file(saved_messages_path(directory.path())).contains("Fixed it."));
    assert!(!file(chat_list_path(directory.path())).contains("Fixed it."));
}

#[test]
fn chats_and_list_settings_saved_with_sections_or_archived_still_load() {
    let metadata: SessionMetadata = serde_json::from_value(serde_json::json!({
        "id": "a",
        "kind": "claude",
        "title": "",
        "cwd": "/tmp",
        "created_at": 1,
        "updated_at": 1,
        "native_session_id": null,
        "settings": {},
        "section": "old-section",
        "archived": true,
    }))
    .expect("old metadata loads");
    assert_eq!(metadata.id, "a");
    let prefs: ChatListPrefs = serde_json::from_value(serde_json::json!({
        "sections": [{ "id": "old-section", "name": "Later" }],
        "compact_rows": true,
    }))
    .expect("old list settings load");
    assert!(prefs.compact_rows);
}

#[gpui::test]
async fn saved_chats_load_their_history_and_keep_its_context(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let exec = |command: &str| ToolCall::Exec {
        command: command.into(),
    };
    session.update(cx, |session, cx| {
        session.load_external_history(
            vec![
                AgentEvent::UserMessage {
                    text: "Fix the bug".into(),
                },
                AgentEvent::ReasoningDelta {
                    text: "Check the tests".into(),
                },
                AgentEvent::ToolCall {
                    id: "t1".into(),
                    call: exec("cargo test"),
                },
                AgentEvent::ToolResult {
                    id: "t1".into(),
                    is_error: false,
                    output: None,
                    diff: None,
                },
                AgentEvent::TextDelta {
                    text: "Fixed.".into(),
                },
                AgentEvent::AssistantMessageCompleted {
                    assistant_message_id: String::new(),
                },
                AgentEvent::ToolCall {
                    id: "t2".into(),
                    call: exec("git push"),
                },
            ],
            "Claude Code".into(),
            cx,
        )
    });
    session.read_with(cx, |session, cx| {
        assert_eq!(
            summarize(session.entries(), cx),
            [
                "user: Fix the bug",
                "thinking: Check the tests",
                "tool t1: Completed",
                "assistant: Fixed.",
                "tool t2: Canceled",
                "notice: Continued from a saved Claude Code chat",
            ]
        );
        let context = session.metadata().fork_context.clone().expect("history");
        assert!(context.contains("Fix the bug") && context.contains("Fixed."));
        assert!(!session.is_working());
    });
}

#[gpui::test]
async fn forks_get_the_next_free_number(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let parent = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let parent_id = session_id(&parent, cx);
    store.update(cx, |store, cx| {
        store.rename_session(&parent_id, "Chat".to_string(), cx)
    });

    let mut titles = Vec::new();
    for _ in 0..2 {
        let fork = store
            .update(cx, |store, cx| store.fork_session(&parent_id, false, cx))
            .await
            .expect("fork");
        titles.push(fork.read_with(cx, |fork, _| fork.metadata().title.clone()));
    }
    let fork_of_fork_id = store
        .update(cx, |store, cx| store.fork_session(&parent_id, false, cx))
        .await
        .map(|fork| session_id(&fork, cx))
        .expect("fork");
    let fork_of_fork = store
        .update(cx, |store, cx| {
            store.fork_session(&fork_of_fork_id, false, cx)
        })
        .await
        .expect("fork of fork");
    titles.push(fork_of_fork.read_with(cx, |fork, _| fork.metadata().title.clone()));

    assert_eq!(titles, ["Chat (2)", "Chat (3)", "Chat (5)"]);
}

#[gpui::test]
async fn unlisted_models_stay_pickable_after_switching_away(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let ids = |selected: &str, cx: &mut TestAppContext| {
        store.read_with(cx, |store, _| {
            store
                .picker_models(&plugin_agent_codex::CODEX_PROFILE_ID, Some(selected))
                .into_iter()
                .map(|model| model.id)
                .collect::<Vec<_>>()
        })
    };
    assert_eq!(ids("gpt-6.1-sol", cx), ["gpt-6.1-sol"]);

    store.update(cx, |store, _| {
        store.remember_unlisted_model(&plugin_agent_codex::CODEX_PROFILE_ID, "gpt-6.1-sol")
    });
    assert_eq!(ids("gpt-6-astra", cx), ["gpt-6-astra", "gpt-6.1-sol"]);
    assert_eq!(ids("gpt-6.1-sol", cx), ["gpt-6.1-sol"]);
}

#[gpui::test]
async fn forks_copy_history_and_send_it_with_their_first_message(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let parent = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    parent.update(cx, |session, cx| session.send_message("scenario:happy", cx));
    run_until(cx, |cx| {
        parent.read_with(cx, |session, _| !session.is_working())
    });
    parent.update(cx, |session, cx| {
        session.update_settings(
            |settings| settings.permission = PermissionMode::FullAccess,
            cx,
        )
    });
    let parent_id = session_id(&parent, cx);

    let fork = store
        .update(cx, |store, cx| store.fork_session(&parent_id, false, cx))
        .await
        .expect("fork");
    fork.read_with(cx, |fork, cx| {
        let summary = summarize(fork.entries(), cx);
        assert_eq!(
            summary.first().map(String::as_str),
            Some("user: scenario:happy")
        );
        assert!(
            summary
                .last()
                .is_some_and(|last| last.starts_with("notice: Forked from"))
        );
        let context = fork.metadata().fork_context.clone().expect("history");
        assert!(context.contains("scenario:happy") && context.contains("Hello"));
        assert_eq!(
            fork.metadata().parent_id.as_deref(),
            Some(parent_id.as_str())
        );
        assert!(!fork.metadata().side_chat);
        assert_eq!(fork.settings().permission, PermissionMode::FullAccess);
    });

    let side = store
        .update(cx, |store, cx| store.fork_session(&parent_id, true, cx))
        .await
        .expect("side chat");
    side.read_with(cx, |side, cx| {
        assert_eq!(summarize(side.entries(), cx).len(), 1);
        assert!(side.metadata().side_chat);
        assert!(side.metadata().fork_context.is_some());
    });
    side.update(cx, |side, cx| side.send_message("scenario:happy", cx));
    run_until(cx, |cx| {
        side.read_with(cx, |session, _| !session.is_working())
    });
    side.read_with(cx, |side, _| {
        assert!(side.metadata().fork_context.is_none())
    });
}

#[gpui::test]
async fn forks_continue_a_copy_of_the_agents_own_session(cx: &mut TestAppContext) {
    let (_directory, fork) = forked_from_finished_parent(cx).await;
    fork.update(cx, |fork, cx| fork.send_message("scenario:fork", cx));
    run_until(cx, |cx| {
        fork.read_with(cx, |session, _| !session.is_working())
    });
    fork.read_with(cx, |fork, cx| {
        assert!(!fork.run_failed(), "{:?}", summarize(fork.entries(), cx));
        assert_eq!(
            fork.metadata().native_session_id.as_deref(),
            Some("sess-forked")
        );
        assert!(fork.metadata().fork_source.is_none());
        assert!(fork.metadata().fork_context.is_none());
    });
}

#[gpui::test]
async fn a_fork_drops_the_native_copy_once_its_parent_moves_on(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let parent = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    parent.update(cx, |session, cx| session.send_message("scenario:happy", cx));
    run_until(cx, |cx| {
        parent.read_with(cx, |session, _| !session.is_working())
    });
    let parent_id = session_id(&parent, cx);
    let fork = store
        .update(cx, |store, cx| store.fork_session(&parent_id, false, cx))
        .await
        .expect("fork");
    fork.read_with(cx, |fork, _| assert!(fork.metadata().fork_source.is_some()));

    parent.update(cx, |session, cx| session.send_message("scenario:happy", cx));
    run_until(cx, |cx| {
        parent.read_with(cx, |session, _| !session.is_working())
    });
    fork.read_with(cx, |fork, _| {
        assert!(fork.metadata().fork_source.is_none());
        assert!(
            fork.metadata().fork_context.is_some(),
            "the fork keeps its own history"
        );
    });
}

#[gpui::test]
async fn a_failed_native_fork_falls_back_to_sending_the_history(cx: &mut TestAppContext) {
    let (_directory, fork) = forked_from_finished_parent(cx).await;
    fork.update(cx, |fork, cx| {
        fork.send_message("scenario:fork-fallback", cx)
    });
    run_until(cx, |cx| {
        fork.read_with(cx, |session, _| !session.is_working())
    });
    fork.read_with(cx, |fork, cx| {
        let summary = summarize(fork.entries(), cx);
        assert!(!fork.run_failed(), "{summary:?}");
        assert!(
            !fork
                .entries()
                .iter()
                .any(|entry| matches!(entry, Entry::Notice { is_error: true, .. })),
            "the failed attempt stays out of the chat: {summary:?}"
        );
        assert_eq!(
            fork.metadata().native_session_id.as_deref(),
            Some("sess-fallback")
        );
        assert!(fork.metadata().fork_source.is_none());
        assert!(fork.metadata().fork_context.is_none());
    });
}

#[gpui::test]
async fn finished_runs_stay_unseen_until_viewed(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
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
    session.read_with(cx, |session, _| {
        assert_eq!(session.metadata().outcome, Some(ChatOutcome::Completed));
        assert!(session.metadata().unseen);
    });
    session.update(cx, |session, cx| session.mark_seen(cx));
    session.read_with(cx, |session, _| assert!(!session.metadata().unseen));
}
