use super::*;

#[gpui::test]
async fn the_store_is_notified_of_state_changes_but_not_of_streamed_text(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            AgentProfileId::CLAUDE_CODE,
            directory.path().to_path_buf(),
            cx,
        )
    });
    cx.run_until_parked();
    let (notifications, _subscription) = count_notifications(&store, cx);

    feed_events(&session, vec![text("one")], cx);
    cx.run_until_parked();
    assert_eq!(notifications.get(), 1, "starting to work shows in the list");

    feed_events(
        &session,
        vec![
            text(" two"),
            exec_call("t1", "ls"),
            tool_result("t1", "done"),
            text("three"),
        ],
        cx,
    );
    cx.run_until_parked();
    assert_eq!(
        notifications.get(),
        1,
        "streamed text and tools change nothing the store shows"
    );

    session.update(cx, |session, cx| {
        session.pending_questions.push(PendingQuestion {
            questions: Vec::new(),
            responder: None,
        });
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(notifications.get(), 2, "a question shows in the list");

    feed_events(&session, vec![finished_turn()], cx);
    cx.run_until_parked();
    assert!(notifications.get() > 2, "a finished turn shows in the list");
    store.read_with(cx, |store, cx| {
        let summaries = store.sessions_in(&[directory.path().to_path_buf()], cx);
        assert!(!summaries[0].working);
        assert!(summaries[0].unseen);
    });
}

#[gpui::test]
async fn queued_agent_events_are_applied_together_and_in_order(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(AgentProfileId::CODEX, directory.path().to_path_buf(), cx)
    });
    cx.run_until_parked();
    let (notifications, _subscription) = count_notifications(&session, cx);
    let (responder, _answer) = tokio::sync::oneshot::channel();
    let question = UserInputQuestion {
        id: "q".into(),
        header: "Choice".into(),
        question: "Pick one".into(),
        options: vec!["A".into()],
        multi_select: false,
        prefill: None,
        multiline: false,
        accepts_typed_answer: false,
    };
    let ended = session.update(cx, |session, cx| {
        session.working = true;
        session.apply_run_inputs(
            vec![
                RunInput::Event(Ok(text("one"))),
                RunInput::Event(Ok(text(" two"))),
                RunInput::Event(Err(agent_harness::HarnessError::Protocol(
                    "broken line".into(),
                ))),
                RunInput::Question {
                    questions: vec![question],
                    responder,
                },
                RunInput::Event(Ok(text("three"))),
                RunInput::Ended,
                RunInput::Event(Ok(text("late"))),
            ],
            cx,
        )
    });
    assert!(
        ended.is_break(),
        "nothing after the end of the stream is applied"
    );
    cx.run_until_parked();
    assert_eq!(
        notifications.get(),
        1,
        "one batch wakes the chat's views once"
    );
    session.read_with(cx, |session, cx| {
        let entries = summarize(session.entries(), cx);
        assert_eq!(entries.len(), 3, "{entries:?}");
        assert_eq!(entries[0], "assistant: one two");
        assert!(entries[1].starts_with("notice: "), "{entries:?}");
        assert_eq!(entries[2], "assistant: three");
        assert_eq!(session.pending_questions().len(), 1);
    });
}

#[gpui::test]
async fn saved_chats_keep_their_file_format(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            AgentProfileId::CLAUDE_CODE,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let user = |text: &str, at: i64| Entry::User {
        text: text.to_string().into(),
        at,
        attachments: Vec::new(),
        skills: Vec::new(),
        undelivered: false,
    };
    session.update(cx, |session, cx| {
        let languages = session.languages.clone();
        let thought = new_markdown("hm".into(), &languages, cx);
        let reply = new_markdown("Hello".into(), &languages, cx);
        session.transcript.entries.extend([
            user("hi", 1),
            Entry::Thinking(thought),
            Entry::Assistant {
                markdown: reply,
                at: 2,
            },
            Entry::Tool(ToolEntry {
                id: "t1".into(),
                call: ToolCall::Exec {
                    command: "ls".into(),
                },
                status: ToolStatus::Completed,
                output: Some("ok".into()),
                diff: None,
            }),
            Entry::Notice {
                text: "note".into(),
                is_error: true,
            },
            Entry::Image {
                path: "/tmp/a.png".into(),
            },
        ]);
        let mut subagent = Subagent::new();
        subagent.transcript.entries.push(user("task", 3));
        subagent.status = Some(DoneStatus::Completed);
        session.subagents.insert("spawn-1".into(), subagent);
        session.enqueue(Prompt::text("later"), cx);
        session.touch(cx);
    });
    cx.executor().advance_clock(SAVE_DEBOUNCE * 2);
    let path = entries_path(directory.path(), &session_id(&session, cx));
    run_until(cx, |_| path.exists());

    let saved = std::fs::read_to_string(&path).expect("saved chat");
    assert_eq!(
        saved,
        concat!(
            r#"{"entries":[{"type":"user","text":"hi","at":1},"#,
            r#"{"type":"thinking","text":"hm"},"#,
            r#"{"type":"assistant","text":"Hello","at":2},"#,
            r#"{"type":"tool","id":"t1","call":{"kind":"exec","command":"ls"},"#,
            r#""status":"completed","output":"ok"},"#,
            r#"{"type":"notice","text":"note","is_error":true},"#,
            r#"{"type":"image","path":"/tmp/a.png"}],"#,
            r#""subagents":[{"id":"spawn-1","#,
            r#""entries":[{"type":"user","text":"task","at":3}],"status":"completed"}],"#,
            r#""queue":[{"text":"later"}]}"#,
        )
    );
    let loaded: SavedTranscript = serde_json::from_str(&saved).expect("loads");
    assert!(matches!(
        loaded,
        SavedTranscript::Current { entries, subagents, queue }
            if entries.len() == 6 && subagents.len() == 1 && queue.len() == 1
    ));
}

#[gpui::test]
async fn only_diffs_from_the_agent_are_saved(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            AgentProfileId::CLAUDE_CODE,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let edit = ToolCall::EditFile {
        path: "a.rs".into(),
        old_string: Some("old".into()),
        new_string: Some("new".into()),
    };
    let from_agent = agent_harness::ToolDiff {
        path: "b.rs".into(),
        old_text: Some("before".into()),
        new_text: "after".into(),
    };
    feed_events(
        &session,
        vec![
            AgentEvent::ToolCall {
                id: "edit".into(),
                call: edit.clone(),
            },
            AgentEvent::ToolResult {
                id: "edit".into(),
                is_error: false,
                output: None,
                diff: None,
            },
            AgentEvent::ToolCall {
                id: "patch".into(),
                call: ToolCall::ApplyPatch {
                    path: Some("b.rs".into()),
                },
            },
            AgentEvent::ToolResult {
                id: "patch".into(),
                is_error: false,
                output: None,
                diff: Some(from_agent.clone()),
            },
            finished_turn(),
        ],
        cx,
    );
    let id = session_id(&session, cx);
    cx.executor().advance_clock(SAVE_DEBOUNCE * 2);
    let path = entries_path(directory.path(), &id);
    run_until(cx, |_| path.exists());
    cx.run_until_parked();

    let saved: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&path).expect("saved chat")).expect("json");
    assert!(saved["entries"][0].get("diff").is_none(), "{saved}");
    assert_eq!(saved["entries"][1]["diff"]["newText"], "after");

    let reopened_store = new_store(directory.path(), cx);
    cx.run_until_parked();
    let reopened = reopened_store
        .update(cx, |store, cx| store.open_session(&id, cx))
        .await
        .expect("chat reopens");
    reopened.read_with(cx, |session, _| {
        let diff = |id: &str| session.tool_entry(id).and_then(|tool| tool.diff.clone());
        assert_eq!(diff("edit"), diff_for_call(&edit));
        assert_eq!(diff("patch"), Some(from_agent.clone()));
    });
}

#[gpui::test]
async fn saving_encodes_only_the_entries_that_changed(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            AgentProfileId::CLAUDE_CODE,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let encode = |cx: &mut TestAppContext| {
        session.update(cx, |session, cx| {
            session.encoded_transcript(cx).expect("encodes").entries.0
        })
    };
    feed_user(&session, "hi", cx);
    feed_events(
        &session,
        vec![
            text("one"),
            AgentEvent::AssistantMessageCompleted {
                assistant_message_id: String::new(),
            },
            exec_call("t1", "ls"),
            text("two"),
        ],
        cx,
    );
    let first = encode(cx);
    feed_events(&session, vec![text(" more"), tool_result("t1", "done")], cx);
    let second = encode(cx);

    let reused = |index: usize| Arc::ptr_eq(&first[index].json, &second[index].json);
    assert_eq!((first.len(), second.len()), (4, 4));
    assert!(reused(0), "the message is not encoded again");
    assert!(reused(1), "the finished reply is not encoded again");
    assert!(!reused(2), "the finished tool is encoded again");
    assert!(!reused(3), "the growing reply is encoded again");
    assert!(second[3].json.get().contains("two more"));
}

#[gpui::test]
async fn every_kind_of_change_reaches_the_next_save(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(AgentProfileId::CODEX, directory.path().to_path_buf(), cx)
    });
    feed_user(&session, "first", cx);
    feed_events(&session, vec![text("reply"), exec_call("t1", "ls")], cx);
    assert_saves_in_full(&session, cx);

    feed_events(&session, vec![exec_call("t1", "ls -la")], cx);
    assert_saves_in_full(&session, cx);

    feed_events(&session, vec![tool_result("t1", "done"), text("more")], cx);
    assert_saves_in_full(&session, cx);

    feed_subagent(&session, cx);
    assert_saves_in_full(&session, cx);

    session.update(cx, |session, cx| session.run_ended(cx));
    assert_saves_in_full(&session, cx);

    feed_user(&session, "second", cx);
    session.update(cx, |session, cx| session.fail_run("no agent".into(), cx));
    assert_saves_in_full(&session, cx);

    session.update(cx, |session, _| {
        let notice = session.transcript.entries.len() - 1;
        session.transcript.remove(notice - 1..=notice);
    });
    feed_user(&session, "third", cx);
    assert_saves_in_full(&session, cx);

    session.update(cx, |session, _| {
        let last = session.transcript.entries.len() - 1;
        session.transcript.truncate(last);
    });
    feed_user(&session, "fourt", cx);
    assert_saves_in_full(&session, cx);

    enqueue(&session, "later", cx);
    assert_saves_in_full(&session, cx);
}

#[gpui::test]
async fn saves_are_spaced_out_while_working_and_prompt_when_a_turn_ends(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            AgentProfileId::CLAUDE_CODE,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let path = entries_path(directory.path(), &session_id(&session, cx));
    let due = |cx: &mut TestAppContext| {
        session.read_with(cx, |session, _| {
            session
                .pending_entries_save
                .as_ref()
                .map(|pending| pending.due)
        })
    };

    feed_events(&session, vec![text("one")], cx);
    let first_due = due(cx);
    assert!(first_due.is_some());
    feed_events(&session, vec![text(" two"), text(" three")], cx);
    assert_eq!(
        due(cx),
        first_due,
        "more text waits for the save already pending"
    );

    cx.executor().advance_clock(SAVE_DEBOUNCE * 2);
    cx.run_until_parked();
    assert!(
        !path.exists(),
        "a working chat is not written at every pause"
    );
    cx.executor().advance_clock(SAVE_INTERVAL_WHILE_WORKING);
    run_until(cx, |_| path.exists());
    assert!(due(cx).is_none());

    feed_events(&session, vec![text(" four"), finished_turn()], cx);
    cx.executor().advance_clock(SAVE_DEBOUNCE * 2);
    run_until(cx, |_| {
        std::fs::read_to_string(&path).is_ok_and(|saved| saved.contains("four"))
    });
}

#[gpui::test]
async fn unsaved_chats_are_written_when_the_app_quits(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            AgentProfileId::CLAUDE_CODE,
            directory.path().to_path_buf(),
            cx,
        )
    });
    feed_user(&session, "question", cx);
    feed_events(&session, vec![text("answer")], cx);
    let path = entries_path(directory.path(), &session_id(&session, cx));
    assert!(!path.exists());

    store.update(cx, |store, cx| store.finish_saving(cx)).await;
    let saved = std::fs::read_to_string(&path).expect("saved chat");
    assert!(
        saved.contains("question") && saved.contains("answer"),
        "{saved}"
    );
}

#[cfg(unix)]
#[gpui::test]
async fn an_idle_agent_is_ended_and_the_next_message_resumes_it(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().expect("temporary directory");
    let script = directory.path().join("echo-args-claude");
    std::fs::write(
            &script,
            r#"#!/bin/sh
args="$*"
printf '{"type":"system","subtype":"init","model":"m","tools":[],"cwd":"/tmp","session_id":"sess-args"}\n'
while read -r line; do
  printf '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"%s"}}}\n' "$args"
  printf '{"type":"assistant","parent_tool_use_id":null,"message":{"content":[]}}\n'
  printf '{"type":"result","subtype":"success","result":"ok","errors":[],"usage":{"input_tokens":1,"output_tokens":1},"session_id":"sess-args"}\n'
done
"#,
        )
        .expect("write fixture");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("make fixture executable");
    let store = new_store(directory.path(), cx);
    store.update(cx, |store, _| {
        store.harnesses.insert(
            AgentProfileId::CLAUDE_CODE,
            Arc::new(ClaudeHarness::new().with_executable(script)),
        );
    });
    let session = store.update(cx, |store, cx| {
        store.create_session(
            AgentProfileId::CLAUDE_CODE,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let id = session_id(&session, cx);
    session.update(cx, |session, cx| session.send_message("first", cx));
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
    });
    let first = last_reply(&session, cx);
    assert!(!first.contains("--resume"), "{first}");
    session.read_with(cx, |session, _| assert!(session.run.is_some()));

    cx.executor().advance_clock(SAVE_DEBOUNCE * 2);
    let path = entries_path(directory.path(), &id);
    run_until(cx, |_| path.exists());
    cx.run_until_parked();

    let next_check = store.update(cx, |store, cx| {
        store.release_idle_sessions(IDLE_SESSION_TIMEOUT, cx)
    });
    assert!(next_check.is_some_and(|wait| wait <= IDLE_SESSION_TIMEOUT));
    session.read_with(cx, |session, _| {
        assert!(
            session.run.is_some(),
            "a chat used a moment ago keeps its agent"
        )
    });

    let next_check = store.update(cx, |store, cx| {
        store.release_idle_sessions(Duration::ZERO, cx)
    });
    assert_eq!(next_check, None);
    session.read_with(cx, |session, _| assert!(session.run.is_none()));
    store.read_with(cx, |store, _| {
        assert!(!store.live.contains_key(&id));
        assert!(store.released.contains_key(&id));
    });

    session.update(cx, |session, cx| session.send_message("second", cx));
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
            && last_reply(&session, cx) != first
    });
    let second = last_reply(&session, cx);
    assert!(second.contains("--resume=sess-args"), "{second}");
    store.read_with(cx, |store, _| assert!(store.live.contains_key(&id)));
}

#[gpui::test]
async fn an_agent_with_work_pending_is_not_ended(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            AgentProfileId::CLAUDE_CODE,
            directory.path().to_path_buf(),
            cx,
        )
    });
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
        session.enqueue(Prompt::text("later"), cx);
    });
    let release = |cx: &mut TestAppContext| {
        store.update(cx, |store, cx| {
            store.release_idle_sessions(Duration::ZERO, cx)
        })
    };
    assert_eq!(release(cx), Some(IDLE_RECHECK_INTERVAL));
    session.read_with(cx, |session, _| {
        assert!(session.run.is_some(), "a queued message keeps the agent")
    });

    session.update(cx, |session, cx| {
        session.queue.clear();
        session.apply_event(
            AgentEvent::TaskStarted {
                task_id: "server".into(),
                tool_use_id: None,
                kind: agent_harness::BackgroundTaskKind::Agent,
                description: "dev server".into(),
            },
            cx,
        );
    });
    assert_eq!(release(cx), Some(IDLE_RECHECK_INTERVAL));
    session.read_with(cx, |session, _| {
        assert!(session.run.is_some(), "a background task keeps the agent")
    });

    session.update(cx, |session, _| session.working = true);
    assert_eq!(release(cx), None);
    session.read_with(cx, |session, _| {
        assert!(session.run.is_some(), "a working agent is left alone")
    });
}

#[gpui::test]
async fn idle_chats_leave_memory_once_saved_and_reload_on_demand(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            AgentProfileId::CLAUDE_CODE,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let id = session_id(&session, cx);
    feed_user(&session, "remember me", cx);
    session.update(cx, |session, cx| session.touch(cx));
    let in_memory = session.downgrade();
    drop(session);
    let release = |cx: &mut TestAppContext| {
        store.update(cx, |store, cx| {
            store.release_idle_sessions(Duration::ZERO, cx)
        })
    };

    assert_eq!(release(cx), Some(IDLE_RECHECK_INTERVAL));
    assert!(
        in_memory.upgrade().is_some(),
        "a chat with unsaved changes stays in memory"
    );

    cx.executor().advance_clock(SAVE_DEBOUNCE * 2);
    let path = entries_path(directory.path(), &id);
    run_until(cx, |_| path.exists());
    cx.run_until_parked();
    assert_eq!(release(cx), None);
    cx.run_until_parked();
    assert!(in_memory.upgrade().is_none(), "a saved idle chat is let go");
    store.read_with(cx, |store, cx| {
        assert_eq!(
            store
                .sessions_in(&[directory.path().to_path_buf()], cx)
                .len(),
            1
        );
    });

    let reopened = store
        .update(cx, |store, cx| store.open_session(&id, cx))
        .await
        .expect("chat reloads");
    assert_eq!(user_texts(&reopened, cx), ["remember me"]);
}

#[gpui::test]
async fn legacy_v1_6_persistence_fixtures_load_and_preserve_disk_compatibility(
    cx: &mut TestAppContext,
) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let root = directory.path();

    std::fs::write(
        defaults_path(root),
        r#"{
  "claude": { "model": "opus", "permission": "ask" },
  "codex": { "model": "gpt-5", "permission": "auto" },
  "opencode": { "model": "local", "permission": "ask" },
  "antigravity": { "model": "gemini-flash", "permission": "auto" }
}"#,
    )
    .expect("write defaults.json");

    let legacy_updates = agent_updates_path(root);
    let now_secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after 1970")
        .as_secs();
    std::fs::write(
        &legacy_updates,
        format!(r#"{{"claude":{now_secs},"codex":{now_secs}}}"#),
    )
    .expect("write agent_updates.json");
    assert!(!claim_update_attempt(
        &legacy_updates,
        &AgentProfileId::CLAUDE_CODE
    ));
    assert!(!claim_update_attempt(
        &legacy_updates,
        &AgentProfileId::CODEX
    ));

    let custom_id = AgentProfileId::new_static("test.custom-acp");
    assert!(claim_update_attempt(&legacy_updates, &custom_id));
    let updates_raw = std::fs::read_to_string(&legacy_updates).expect("read agent_updates");
    let updates_json: serde_json::Value =
        serde_json::from_str(&updates_raw).expect("parse agent_updates");
    assert!(updates_json.get("claude").is_some());
    assert!(updates_json.get("claude-code").is_none());
    assert!(updates_json.get("test.custom-acp").is_some());

    let fixtures = [
        (
            "v16-claude",
            "claude",
            AgentProfileId::CLAUDE_CODE,
            "Claude fix",
        ),
        (
            "v16-claude-alias",
            "claude_code",
            AgentProfileId::CLAUDE_CODE,
            "Alias fix",
        ),
        ("v16-codex", "codex", AgentProfileId::CODEX, "Codex fix"),
        (
            "v16-opencode",
            "open-code",
            AgentProfileId::OPENCODE,
            "OpenCode fix",
        ),
        (
            "v16-agy",
            "antigravity",
            AgentProfileId::ANTIGRAVITY,
            "Antigravity fix",
        ),
        (
            "v17-custom",
            "test.custom-acp",
            custom_id.clone(),
            "Custom ACP fix",
        ),
    ];
    for (id, raw_kind, _, title) in &fixtures {
        let meta = serde_json::json!({
            "id": id,
            "kind": raw_kind,
            "title": title,
            "cwd": "/repo",
            "created_at": 1000,
            "updated_at": 1001,
            "native_session_id": null,
            "settings": { "permission": "ask" },
        });
        std::fs::write(
            metadata_path(root, id),
            serde_json::to_vec_pretty(&meta).expect("serialize meta"),
        )
        .expect("write meta");
        std::fs::write(
            entries_path(root, id),
            serde_json::to_vec(&serde_json::json!([
                { "type": "user", "text": "hello" },
                { "type": "assistant", "text": "world", "at": 1001 }
            ]))
            .expect("serialize entries"),
        )
        .expect("write entries");
    }

    let store = new_store(root, cx);
    cx.run_until_parked();

    store.read_with(cx, |store, _| {
        for (id, _, expected_kind, expected_title) in &fixtures {
            let meta = store
                .sessions_metadata()
                .find(|meta| meta.id == *id)
                .expect("loaded fixture metadata");
            assert_eq!(&meta.kind, expected_kind);
            assert_eq!(meta.title, *expected_title);
            let round_tripped = serde_json::to_value(meta).expect("re-serialize metadata");
            if *expected_kind == AgentProfileId::CLAUDE_CODE {
                assert_eq!(round_tripped["kind"], "claude");
            } else {
                assert_eq!(round_tripped["kind"], expected_kind.as_str());
            }
        }
        assert_eq!(
            store
                .defaults
                .get(&AgentProfileId::CLAUDE_CODE)
                .and_then(|s| s.model.as_deref()),
            Some("opus")
        );
        assert_eq!(
            store
                .defaults
                .get(&AgentProfileId::CODEX)
                .and_then(|s| s.model.as_deref()),
            Some("gpt-5")
        );
        assert_eq!(
            store
                .defaults
                .get(&AgentProfileId::OPENCODE)
                .and_then(|s| s.model.as_deref()),
            Some("local")
        );
        assert_eq!(
            store
                .defaults
                .get(&AgentProfileId::ANTIGRAVITY)
                .and_then(|s| s.model.as_deref()),
            Some("gemini-flash")
        );
    });

    let reopened_claude = store
        .update(cx, |store, cx| store.open_session("v16-claude", cx))
        .await
        .expect("open v1.6 claude session");
    assert_eq!(user_texts(&reopened_claude, cx), ["hello"]);

    store.update(cx, |store, cx| {
        store.remember_settings(
            AgentProfileId::CLAUDE_CODE,
            RunSettings {
                model: Some("sonnet".into()),
                ..RunSettings::default()
            },
            cx,
        );
    });
    cx.run_until_parked();
    let saved_defaults = std::fs::read_to_string(defaults_path(root)).expect("read defaults");
    let saved_defaults_json: serde_json::Value =
        serde_json::from_str(&saved_defaults).expect("parse saved defaults");
    assert_eq!(saved_defaults_json["claude"]["model"], "sonnet");
    assert!(saved_defaults_json.get("claude-code").is_none());
}
