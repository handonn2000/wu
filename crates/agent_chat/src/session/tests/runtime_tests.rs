use super::*;

#[gpui::test]
fn unloaded_profile_is_not_reused_for_new_harnesses(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let original = store.update(cx, |store, _| {
        store.harness(&plugin_agent_claude::CLAUDE_CODE_PROFILE_ID)
    });
    cx.update(|cx| {
        wu_kernel::init(cx)
            .deactivate_plugin(&wu_kernel::PluginId::new_static("wu.agent.claude"), cx)
            .expect("deactivate Claude");
    });
    let unavailable = store.update(cx, |store, _| {
        store.harness(&plugin_agent_claude::CLAUDE_CODE_PROFILE_ID)
    });
    assert!(!Arc::ptr_eq(&original, &unavailable));
    assert!(!unavailable.installed());
}

#[gpui::test]
async fn says_once_when_claude_did_not_start_in_auto(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let notices = |cx: &mut TestAppContext| {
        session.read_with(cx, |session, cx| {
            summarize(session.entries(), cx)
                .into_iter()
                .filter(|entry| entry.starts_with("notice: Auto mode isn't available"))
                .count()
        })
    };
    let reported = |mode: &str| {
        vec![AgentEvent::PermissionModeReported {
            mode: mode.to_string(),
        }]
    };
    feed_events(&session, reported("auto"), cx);
    assert_eq!(notices(cx), 0);
    feed_events(&session, reported("default"), cx);
    feed_events(&session, reported("default"), cx);
    assert_eq!(notices(cx), 1);
}

#[gpui::test]
async fn saved_chats_load_only_while_agent_chat_is_on(cx: &mut TestAppContext) {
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
        session.update_settings(|settings| settings.model = Some("opus".into()), cx)
    });
    cx.run_until_parked();

    update_chat_settings(cx, |content| content.enabled = Some(false));
    let reopened = new_store(directory.path(), cx);
    cx.run_until_parked();
    let saved = |cx: &mut TestAppContext| {
        reopened.read_with(cx, |store, _| store.sessions_metadata().count())
    };
    assert_eq!(saved(cx), 0);

    reopened.update(cx, |store, cx| store.load_saved_chats(cx));
    cx.run_until_parked();
    assert_eq!(saved(cx), 1);
}

#[test]
fn each_agent_is_updated_at_most_once_per_interval() {
    let directory = tempfile::tempdir().expect("temporary directory");
    let attempts = agent_updates_path(&directory.path().join("missing"));
    assert!(claim_update_attempt(
        &attempts,
        &plugin_agent_claude::CLAUDE_CODE_PROFILE_ID
    ));
    assert!(!claim_update_attempt(
        &attempts,
        &plugin_agent_claude::CLAUDE_CODE_PROFILE_ID
    ));
    assert!(claim_update_attempt(
        &attempts,
        &plugin_agent_codex::CODEX_PROFILE_ID
    ));

    let interval_old = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock after 1970")
        .as_secs()
        - AGENT_UPDATE_INTERVAL.as_secs();
    std::fs::write(&attempts, format!(r#"{{"claude":{interval_old}}}"#)).expect("write attempts");
    assert!(claim_update_attempt(
        &attempts,
        &plugin_agent_claude::CLAUDE_CODE_PROFILE_ID
    ));
    assert!(!claim_update_attempt(
        &attempts,
        &plugin_agent_claude::CLAUDE_CODE_PROFILE_ID
    ));
}

#[gpui::test]
async fn saved_chats_open_before_the_chat_list_finishes_loading(cx: &mut TestAppContext) {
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
        session.update_settings(
            |settings| settings.permission = PermissionMode::FullAccess,
            cx,
        )
    });
    let id = session_id(&session, cx);
    cx.run_until_parked();

    let reopened_store = new_store(directory.path(), cx);
    let reopened = reopened_store
        .update(cx, |store, cx| {
            store.open_saved_session(id.clone().into(), cx)
        })
        .await
        .expect("chat reopens");
    assert_eq!(session_id(&reopened, cx), id);
}

#[gpui::test]
async fn a_chosen_permission_mode_stays_with_its_chat(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    assert_eq!(
        session.read_with(cx, |session, _| session.settings().permission),
        PermissionMode::Auto
    );
    session.update(cx, |session, cx| {
        session.update_settings(
            |settings| settings.permission = PermissionMode::FullAccess,
            cx,
        )
    });
    let id = session_id(&session, cx);
    cx.run_until_parked();

    let reopened_store = new_store(directory.path(), cx);
    cx.run_until_parked();
    let reopened = reopened_store
        .update(cx, |store, cx| store.open_session(&id, cx))
        .await
        .expect("chat reopens");
    assert_eq!(
        reopened.read_with(cx, |session, _| session.settings().permission),
        PermissionMode::FullAccess
    );
    let fresh = reopened_store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    assert_eq!(
        fresh.read_with(cx, |session, _| session.settings().permission),
        PermissionMode::Auto,
        "new chats always start in auto"
    );
}

#[gpui::test]
async fn claude_reply_streams_into_the_transcript_and_is_saved(cx: &mut TestAppContext) {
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

    session.read_with(cx, |session, cx| {
        assert_eq!(session.metadata().title, "scenario:happy");
        assert_eq!(
            session.metadata().native_session_id.as_deref(),
            Some("sess-1")
        );
        let summary: Vec<String> = session
            .entries()
            .iter()
            .map(|entry| match entry {
                Entry::User { text, .. } => format!("user: {text}"),
                Entry::Assistant { markdown, .. } => {
                    format!("assistant: {}", markdown.read(cx).source())
                }
                Entry::Thinking(markdown) => {
                    format!("thinking: {}", markdown.read(cx).source())
                }
                Entry::Tool(tool) => format!("tool {}: {:?}", tool.id, tool.status),
                Entry::Notice { text, .. } => format!("notice: {text}"),
                Entry::Image { path } => format!("image: {}", path.display()),
            })
            .collect();
        assert_eq!(
            summary,
            [
                "user: scenario:happy",
                "thinking: pondering",
                "assistant: Hello",
                "tool tool-1: Completed",
                "tool tool-2: Failed",
            ]
        );
    });

    cx.executor().advance_clock(SAVE_DEBOUNCE * 2);
    let saved_entries = entries_path(directory.path(), &session_id(&session, cx));
    run_until(cx, |_| saved_entries.exists());
    let summaries = store.read_with(cx, |store, cx| {
        store.sessions_in(&[directory.path().to_path_buf()], cx)
    });
    assert_eq!(summaries.len(), 1);
    assert!(!summaries[0].working);
}

#[gpui::test]
async fn permissions_and_questions_wait_for_the_user(cx: &mut TestAppContext) {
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
        session.send_message("scenario:askuser", cx)
    });

    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.pending_questions().is_empty())
    });
    let permission_id = session.read_with(cx, |session, _| {
        let pending = &session.pending_questions()[0];
        assert!(pending.is_permission());
        assert_eq!(pending.questions[0].question, "Run `ls`?");
        pending.id().to_string()
    });
    session.update(cx, |session, cx| {
        session.answer_permission(&permission_id, true, cx)
    });

    run_until(cx, |cx| {
        session.read_with(cx, |session, _| {
            session
                .pending_questions()
                .first()
                .is_some_and(|pending| !pending.is_permission())
        })
    });
    let (question_id, answers) = session.read_with(cx, |session, _| {
        let pending = &session.pending_questions()[0];
        let answers = pending
            .questions
            .iter()
            .map(|question| UserInputAnswer {
                question_id: question.id.clone(),
                labels: vec!["B".into()],
            })
            .collect::<Vec<_>>();
        (pending.id().to_string(), answers)
    });
    session.update(cx, |session, cx| session.answer(&question_id, answers, cx));

    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
    });
    session.read_with(cx, |session, _| {
        assert!(session.pending_questions().is_empty());
        assert!(
            !session
                .entries()
                .iter()
                .any(|entry| matches!(entry, Entry::Notice { is_error: true, .. })),
            "the fixture reports an error unless both answers arrive"
        );
    });
}

#[gpui::test]
async fn answers_reach_the_agent_and_withdrawals_are_reported(_cx: &mut TestAppContext) {
    let answer = || {
        vec![UserInputAnswer {
            question_id: "q".into(),
            labels: vec!["A".into()],
        }]
    };

    let (agent_tx, agent_rx) = tokio::sync::oneshot::channel();
    let (chat_tx, chat_rx) = tokio::sync::oneshot::channel();
    chat_tx.send(answer()).unwrap();
    assert!(!agent_stopped_waiting(agent_tx, chat_rx).await);
    assert_eq!(agent_rx.await.unwrap(), answer());

    let (agent_tx, agent_rx) = tokio::sync::oneshot::channel();
    let (chat_tx, chat_rx) = tokio::sync::oneshot::channel::<Vec<UserInputAnswer>>();
    drop(agent_rx);
    assert!(agent_stopped_waiting(agent_tx, chat_rx).await);
    assert!(chat_tx.is_closed());

    let (agent_tx, agent_rx) = tokio::sync::oneshot::channel();
    let (chat_tx, chat_rx) = tokio::sync::oneshot::channel();
    drop(chat_tx);
    assert!(!agent_stopped_waiting(agent_tx, chat_rx).await);
    assert!(agent_rx.await.is_err());
}

#[gpui::test]
async fn withdrawn_questions_leave_the_picker(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_codex::CODEX_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let pending = |id: &str, responder| PendingQuestion {
        questions: vec![UserInputQuestion {
            id: id.into(),
            header: "Choice".into(),
            question: "Pick one".into(),
            options: vec!["A".into()],
            multi_select: false,
            prefill: None,
            multiline: false,
            accepts_typed_answer: false,
        }],
        responder,
    };
    let (withdrawn_tx, withdrawn_rx) = tokio::sync::oneshot::channel();
    let (waiting_tx, _waiting_rx) = tokio::sync::oneshot::channel();
    drop(withdrawn_rx);
    session.update(cx, |session, cx| {
        session
            .pending_questions
            .push(pending("withdrawn", Some(withdrawn_tx)));
        session
            .pending_questions
            .push(pending("waiting", Some(waiting_tx)));
        session.pending_questions.push(pending("local", None));
        session.drop_withdrawn_questions(cx);
        let ids: Vec<&str> = session
            .pending_questions()
            .iter()
            .map(PendingQuestion::id)
            .collect();
        assert_eq!(ids, ["waiting", "local"]);
    });
}

#[test]
fn only_allow_or_deny_permission_requests_count_as_tool_permissions() {
    let question = |options: &[&str]| PendingQuestion {
        questions: vec![UserInputQuestion {
            id: "q".into(),
            header: agent_harness::PERMISSION_HEADER.into(),
            question: "Proceed?".into(),
            options: options.iter().map(|option| option.to_string()).collect(),
            multi_select: false,
            prefill: None,
            multiline: false,
            accepts_typed_answer: false,
        }],
        responder: None,
    };
    assert!(question(&["Allow", "Deny"]).is_tool_permission());
    assert!(!question(&["Yes", "No"]).is_tool_permission());
}

#[gpui::test]
async fn agent_activity_is_reported_per_project(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let working_root = directory.path().join("working");
    let waiting_root = directory.path().join("waiting");
    let idle_root = directory.path().join("idle");
    let working = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            working_root.clone(),
            cx,
        )
    });
    let waiting = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            waiting_root.clone(),
            cx,
        )
    });
    store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            idle_root.clone(),
            cx,
        )
    });
    working.update(cx, |session, _| session.working = true);
    waiting.update(cx, |session, _| {
        session.working = true;
        session.pending_questions.push(PendingQuestion {
            questions: Vec::new(),
            responder: None,
        });
    });

    store.read_with(cx, |store, cx| {
        let activity = |roots: &[PathBuf]| store.agent_activity_in(roots, cx);
        assert_eq!(
            activity(std::slice::from_ref(&working_root)),
            Some(workspace::AgentActivity::Working)
        );
        assert_eq!(
            activity(std::slice::from_ref(&waiting_root)),
            Some(workspace::AgentActivity::NeedsInput)
        );
        assert_eq!(
            activity(&[working_root.clone(), waiting_root.clone()]),
            Some(workspace::AgentActivity::NeedsInput)
        );
        assert_eq!(activity(std::slice::from_ref(&idle_root)), None);
        assert_eq!(activity(&[directory.path().to_path_buf()]), None);
    });
}

#[gpui::test]
async fn agent_activity_changes_are_announced_only_when_they_change(cx: &mut TestAppContext) {
    use std::{cell::Cell, rc::Rc};

    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let (changes, _provider_subscription) = cx.update(|cx| {
        let changes = workspace::ensure_agent_activity_changes(cx);
        let subscription = workspace::register_agent_activity_provider(cx, project_agent_activity);
        announce_activity_changes(&store, cx);
        (changes, subscription)
    });
    let announcements = Rc::new(Cell::new(0));
    let _subscription = cx.update(|cx| {
        let announcements = announcements.clone();
        cx.observe(&changes, move |_, _| {
            announcements.set(announcements.get() + 1)
        })
    });
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    cx.run_until_parked();
    assert_eq!(announcements.get(), 0, "a new idle chat changes nothing");

    session.update(cx, |session, cx| {
        session.working = true;
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(announcements.get(), 1);

    session.update(cx, |_, cx| cx.notify());
    cx.run_until_parked();
    assert_eq!(
        announcements.get(),
        1,
        "streaming updates alone are not announced"
    );

    session.update(cx, |session, cx| {
        session.pending_questions.push(PendingQuestion {
            questions: Vec::new(),
            responder: None,
        });
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(announcements.get(), 2);
}

#[gpui::test]
async fn switching_to_full_access_approves_a_waiting_permission(cx: &mut TestAppContext) {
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
        session.send_message("scenario:askuser", cx)
    });
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.pending_questions().is_empty())
    });

    session.update(cx, |session, cx| {
        session.update_settings(
            |settings| settings.permission = PermissionMode::FullAccess,
            cx,
        )
    });

    run_until(cx, |cx| {
        session.read_with(cx, |session, _| {
            session
                .pending_questions()
                .first()
                .is_some_and(|pending| !pending.is_permission())
        })
    });
}

#[gpui::test]
async fn picked_settings_become_the_default_for_new_chats(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let first = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_codex::CODEX_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    first.update(cx, |session, cx| {
        session.update_settings(
            |settings| {
                settings.model = Some("gpt-5.6-sol".into());
                settings.reasoning = Some(ReasoningLevel::High);
            },
            cx,
        )
    });
    cx.run_until_parked();
    let second = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_codex::CODEX_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    second.read_with(cx, |session, _| {
        assert_eq!(session.settings().model.as_deref(), Some("gpt-5.6-sol"));
        assert_eq!(session.settings().reasoning, Some(ReasoningLevel::High));
    });
    let claude = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    claude.read_with(cx, |session, _| {
        assert_eq!(session.settings(), &RunSettings::default())
    });
}

#[gpui::test]
async fn context_usage_keeps_known_fields_across_partial_reports(cx: &mut TestAppContext) {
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
        session.apply_event(
            AgentEvent::ContextUsage {
                tokens: Some(20_000),
                window: None,
            },
            cx,
        );
        session.apply_event(
            AgentEvent::ContextUsage {
                tokens: None,
                window: Some(200_000),
            },
            cx,
        );
        session.apply_event(
            AgentEvent::ContextUsage {
                tokens: Some(50_000),
                window: Some(0),
            },
            cx,
        );
    });
    session.read_with(cx, |session, _| {
        let context = session.context().expect("context measured");
        assert_eq!(context.tokens, Some(50_000));
        assert_eq!(context.window, Some(200_000));
        assert_eq!(context.fraction(), Some(0.25));
    });
}

#[cfg(unix)]
#[gpui::test]
async fn changed_settings_restart_the_agent_with_new_flags(cx: &mut TestAppContext) {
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
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            Arc::new(ClaudeHarness::new().with_executable(script)),
        );
    });
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    session.update(cx, |session, cx| {
        session.update_settings(
            |settings| {
                settings.model = Some("claude-opus-5-5".into());
                settings.reasoning = Some(ReasoningLevel::High);
            },
            cx,
        );
        session.send_message("first", cx);
    });
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
    });
    let first = last_reply(&session, cx);
    assert!(first.contains("--model claude-opus-5-5"), "{first}");
    assert!(first.contains("--effort high"), "{first}");
    assert!(!first.contains("--resume"), "{first}");

    session.update(cx, |session, cx| {
        session.update_settings(
            |settings| settings.reasoning = Some(ReasoningLevel::Low),
            cx,
        );
        session.send_message("second", cx);
    });
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
            && last_reply(&session, cx) != first
    });
    let second = last_reply(&session, cx);
    assert!(second.contains("--effort low"), "{second}");
    assert!(second.contains("--resume=sess-args"), "{second}");
}

#[cfg(unix)]
#[gpui::test]
async fn manual_compaction_reloads_claude_on_the_next_message(cx: &mut TestAppContext) {
    use std::os::unix::fs::PermissionsExt as _;
    let directory = tempfile::tempdir().expect("temporary directory");
    let script = directory.path().join("steer-aware-claude");
    std::fs::write(
            &script,
            r#"#!/bin/sh
case "$*" in *--resume*) run=resumed;; *) run=new;; esac
printf '{"type":"system","subtype":"init","model":"m","tools":[],"cwd":"/tmp","session_id":"sess-commands"}\n'
while read -r line; do
  case "$line" in *priority*) kind=steer;; *) kind=first;; esac
  case "$line" in
    *'"/compact'*)
      printf '{"type":"system","subtype":"status","status":"compacting","session_id":"sess-commands"}\n'
      printf '{"type":"system","subtype":"compact_boundary","session_id":"sess-commands","compact_metadata":{"trigger":"manual","pre_tokens":900,"post_tokens":120}}\n'
      printf '{"type":"system","subtype":"status","status":null,"compact_result":"success","session_id":"sess-commands"}\n';;
    *'"long task'*)
      printf '{"type":"system","subtype":"compact_boundary","session_id":"sess-commands","compact_metadata":{"trigger":"auto","pre_tokens":900,"post_tokens":150}}\n';;
    *'"doomed'*)
      printf '{"type":"system","subtype":"status","status":"compacting","session_id":"sess-commands"}\n'
      printf '{"type":"system","subtype":"status","status":null,"compact_result":"failed","compact_error":"prompt_too_long","session_id":"sess-commands"}\n';;
  esac
  printf '{"type":"stream_event","parent_tool_use_id":null,"event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"%s %s"}}}\n' "$run" "$kind"
  printf '{"type":"assistant","parent_tool_use_id":null,"message":{"content":[]}}\n'
  printf '{"type":"result","subtype":"success","result":"ok","errors":[],"usage":{"input_tokens":1,"output_tokens":1},"session_id":"sess-commands"}\n'
done
"#,
        )
        .expect("write fixture");
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755))
        .expect("make fixture executable");
    let store = new_store(directory.path(), cx);
    store.update(cx, |store, _| {
        store.harnesses.insert(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            Arc::new(ClaudeHarness::new().with_executable(script)),
        );
    });
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });

    for (message, expected) in [
        ("hello", "new first"),
        ("follow up", "new steer"),
        ("/compact", "new steer"),
        ("after compacting", "resumed first"),
        ("long task", "resumed steer"),
        ("after auto compaction", "resumed steer"),
        ("doomed", "resumed steer"),
    ] {
        let entries_before = session.read_with(cx, |session, _| session.entries().len());
        session.update(cx, |session, cx| session.send_message(message, cx));
        run_until(cx, |cx| {
            session.read_with(cx, |session, _| {
                !session.is_working() && session.entries().len() > entries_before + 1
            })
        });
        assert_eq!(last_reply(&session, cx), expected, "reply to {message:?}");
    }
    session.read_with(cx, |session, _| {
        assert!(!session.is_compacting());
        assert_eq!(
            session.metadata.context.and_then(|context| context.tokens),
            Some(150)
        );
        let notices: Vec<(&str, bool)> = session
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                Entry::Notice { text, is_error } => Some((text.as_ref(), *is_error)),
                _ => None,
            })
            .collect();
        assert_eq!(
            notices,
            [
                ("Context compacted.", false),
                ("Context compacted.", false),
                ("Couldn't compact the conversation: prompt_too_long", true),
            ]
        );
    });
}

#[gpui::test]
async fn agent_titles_replace_the_first_message_but_not_a_rename(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_opencode::OPENCODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let prompt = "Can you look at why login redirects twice after the session expires?";
    let title_changed = |title: &str| AgentEvent::TitleChanged {
        title: title.into(),
    };
    let id = session.update(cx, |session, cx| {
        session
            .transcript
            .push_user(prompt.into(), Vec::new(), Vec::new());
        session.metadata.title = title_from(prompt);
        session.apply_event(title_changed("Fix double login redirect"), cx);
        assert_eq!(session.metadata.title, "Fix double login redirect");
        session.apply_event(title_changed("Something else"), cx);
        assert_eq!(session.metadata.title, "Fix double login redirect");
        session.metadata.title = title_from(prompt);
        session.metadata.id.clone()
    });
    store.update(cx, |store, cx| {
        store.rename_session(&id, "Login bug".into(), cx)
    });
    session.update(cx, |session, cx| {
        session.apply_event(title_changed("Fix double login redirect"), cx);
        assert_eq!(session.metadata.title, "Login bug");
    });
}

#[gpui::test]
async fn compacting_label_follows_the_agent(cx: &mut TestAppContext) {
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
        session.working = true;
        session.apply_event(AgentEvent::Compacting { active: true }, cx);
        assert!(session.is_compacting());
        session.apply_event(AgentEvent::Compacting { active: false }, cx);
        assert!(!session.is_compacting());
        session.apply_event(AgentEvent::Compacting { active: true }, cx);
        session.apply_event(
            AgentEvent::Compacted {
                tokens: None,
                manual: false,
            },
            cx,
        );
        assert!(!session.is_compacting());
        assert!(
            !session.restart_on_next_send,
            "auto compaction keeps the process"
        );
        assert_eq!(
            session.metadata.context.and_then(|context| context.tokens),
            None
        );
        session.apply_event(AgentEvent::Compacting { active: true }, cx);
        session.apply_event(
            AgentEvent::Done {
                status: DoneStatus::Completed,
                result: None,
                error: None,
                session_id: None,
            },
            cx,
        );
        assert!(!session.is_compacting());
    });
}

#[gpui::test]
async fn commands_are_never_glued_to_messages_sent_while_stopping(cx: &mut TestAppContext) {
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
        session.read_with(cx, |session, _| {
            session.metadata().native_session_id.is_some()
        })
    });
    session.update(cx, |session, cx| {
        session.stop(cx);
        session.send_message("/compact", cx);
        session.send_message("scenario:happy", cx);
        assert_eq!(
            session
                .prompt_after_stop
                .as_ref()
                .map(|prompt| prompt.text.as_str()),
            Some("/compact")
        );
        let queued: Vec<&str> = session
            .queue()
            .iter()
            .map(|queued| queued.prompt.text.as_str())
            .collect();
        assert_eq!(queued, ["scenario:happy"]);
        assert!(!session.can_steer(&Prompt::from("/compact".to_string())));
    });
}

#[gpui::test]
async fn message_sent_while_stopping_runs_after_the_stop(cx: &mut TestAppContext) {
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
        session.read_with(cx, |session, _| {
            session.metadata().native_session_id.is_some()
        })
    });
    session.update(cx, |session, cx| {
        session.stop(cx);
        session.send_message("scenario:happy", cx);
    });
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
            && last_reply(&session, cx) == "Hello"
    });
}

#[gpui::test]
async fn stopping_keeps_the_agent_for_the_next_message(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    session.update(cx, |session, cx| session.send_message("scenario:stop", cx));
    run_until(cx, |cx| last_reply(&session, cx).starts_with("turn 1 in "));
    let first = last_reply(&session, cx);
    let process = first.trim_start_matches("turn 1 in ").to_string();

    session.update(cx, |session, cx| session.stop(cx));
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
    });
    session.read_with(cx, |session, _| {
        let run = session.run.as_ref().expect("the agent is still running");
        assert!(!run.stopping());
    });

    session.update(cx, |session, cx| {
        session.send_message("scenario:stop", cx);
        session.stop(cx);
        session.send_message("after the stop", cx);
    });
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
            && last_reply(&session, cx).ends_with(": after the stop")
    });
    assert!(
        last_reply(&session, cx).contains(&format!(" in {process}: ")),
        "the same process answers: {}",
        last_reply(&session, cx)
    );
}

#[gpui::test]
async fn deleting_a_running_chat_removes_its_files_for_good(cx: &mut TestAppContext) {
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
        session.read_with(cx, |session, _| {
            session.metadata().native_session_id.is_some()
        })
    });
    let id = session_id(&session, cx);
    let metadata_file = metadata_path(directory.path(), &id);
    run_until(cx, |_| metadata_file.exists());

    store.update(cx, |store, cx| store.delete_session(&id, cx));
    session.update(cx, |session, cx| {
        session.apply_event(
            AgentEvent::ContextUsage {
                tokens: Some(1),
                window: Some(2),
            },
            cx,
        );
        session.send_message("scenario:happy", cx);
    });
    cx.executor().advance_clock(SAVE_DEBOUNCE * 2);
    run_until(cx, |_| !metadata_file.exists());
    cx.executor().advance_clock(SAVE_DEBOUNCE * 2);
    cx.run_until_parked();
    assert!(!metadata_file.exists());
    assert!(!entries_path(directory.path(), &id).exists());
    session.read_with(cx, |session, _| assert!(!session.is_working()));
}

#[gpui::test]
async fn a_steer_started_after_a_turn_ends_counts_as_working(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_codex::CODEX_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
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
        assert!(!session.is_working());
        session.apply_event(
            AgentEvent::Steered {
                assistant_message_id: None,
                next_assistant_message_id: None,
            },
            cx,
        );
        assert!(session.is_working());
    });
}

#[gpui::test]
async fn the_computer_stays_awake_while_an_agent_works(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_codex::CODEX_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let set_working = |working: bool, cx: &mut TestAppContext| {
        session.update(cx, |session, cx| {
            let event = if working {
                AgentEvent::Steered {
                    assistant_message_id: None,
                    next_assistant_message_id: None,
                }
            } else {
                AgentEvent::Done {
                    status: DoneStatus::Completed,
                    result: None,
                    error: None,
                    session_id: None,
                }
            };
            session.apply_event(event, cx);
        });
        cx.run_until_parked();
    };
    assert_eq!(cx.active_idle_sleep_preventions(), 0);

    set_working(true, cx);
    assert_eq!(cx.active_idle_sleep_preventions(), 1);

    update_chat_settings(cx, |settings| settings.prevent_idle_sleep = Some(false));
    cx.run_until_parked();
    assert_eq!(cx.active_idle_sleep_preventions(), 0);

    update_chat_settings(cx, |settings| settings.prevent_idle_sleep = Some(true));
    cx.run_until_parked();
    assert_eq!(cx.active_idle_sleep_preventions(), 1);

    session.update(cx, |session, cx| {
        session.pending_questions.push(PendingQuestion {
            questions: Vec::new(),
            responder: None,
        });
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(cx.active_idle_sleep_preventions(), 0);

    session.update(cx, |session, cx| {
        session.pending_questions.clear();
        cx.notify();
    });
    cx.run_until_parked();
    assert_eq!(cx.active_idle_sleep_preventions(), 1);

    set_working(false, cx);
    assert_eq!(cx.active_idle_sleep_preventions(), 0);
}

#[gpui::test]
async fn a_stopped_message_can_be_edited_until_the_agent_changes_something(
    cx: &mut TestAppContext,
) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let stopped_turn = |session: &Entity<AgentSession>, prompts, call, cx: &mut _| {
        feed_stopped_turn(session, "fix teh bug", prompts, call, cx)
    };
    let read = || ToolCall::ReadFile {
        path: "src/main.rs".into(),
    };
    let editable =
        |cx: &mut TestAppContext| session.read_with(cx, |session, _| session.editable_message());

    stopped_turn(&session, 1, read(), cx);
    assert_eq!(editable(cx), Some(0));
    let prompt = session.update(cx, |session, cx| session.edit_last_message(cx));
    assert_eq!(
        prompt.map(|prompt| prompt.text),
        Some("fix teh bug".to_string())
    );
    session.read_with(cx, |session, _| {
        assert!(session.entries().is_empty());
        assert_eq!(
            session.metadata().dropped_prompt.as_deref(),
            Some("prompt-1")
        );
        assert_eq!(session.metadata().title, "");
    });

    session.update(cx, |session, _| session.transcript.entries.clear());
    stopped_turn(
        &session,
        1,
        ToolCall::Exec {
            command: "rm -rf build".into(),
        },
        cx,
    );
    assert_eq!(editable(cx), None);

    session.update(cx, |session, _| session.transcript.entries.clear());
    stopped_turn(&session, 2, read(), cx);
    assert_eq!(
        editable(cx),
        None,
        "a steered turn holds more than the last message"
    );

    session.update(cx, |session, _| session.transcript.entries.clear());
    stopped_turn(&session, 1, read(), cx);
    session.update(cx, |session, cx| session.send_message("scenario:happy", cx));
    assert_eq!(editable(cx), None);
    session.read_with(cx, |session, _| {
        assert_eq!(
            session.metadata().dropped_prompt,
            None,
            "the next run forgets it"
        );
    });
}

#[gpui::test]
async fn a_turn_the_agent_starts_on_its_own_counts_as_working(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let done = || AgentEvent::Done {
        status: DoneStatus::Completed,
        result: None,
        error: None,
        session_id: None,
    };
    session.update(cx, |session, cx| {
        for wake in [
            AgentEvent::TextDelta {
                text: "The build finished.".into(),
            },
            AgentEvent::ReasoningDelta {
                text: "Checking the output".into(),
            },
            AgentEvent::ToolCall {
                id: "tool-1".into(),
                call: ToolCall::Exec {
                    command: "cat build.log".into(),
                },
            },
        ] {
            session.apply_event(done(), cx);
            assert!(!session.is_working());
            session.apply_event(wake, cx);
            assert!(session.is_working());
            assert!(session.working_since().is_some());
        }
        session.apply_event(done(), cx);
        session.apply_event(
            AgentEvent::TaskFinished {
                task_id: "task-1".into(),
                status: DoneStatus::Completed,
            },
            cx,
        );
        session.apply_event(
            AgentEvent::ContextUsage {
                tokens: Some(10),
                window: None,
            },
            cx,
        );
        assert!(!session.is_working());
    });
}

#[gpui::test]
async fn a_chat_deleted_while_opening_stays_deleted(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let id = store.update(cx, |store, cx| {
        let session = store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        );
        session.read(cx).metadata().id.clone()
    });
    store.update(cx, |store, _| store.live.clear());
    let opening = store.update(cx, |store, cx| store.open_session(&id, cx));
    store.update(cx, |store, cx| store.delete_session(&id, cx));
    assert!(opening.await.is_err());
    store.read_with(cx, |store, _| assert!(!store.live.contains_key(&id)));
}

#[gpui::test]
async fn background_tasks_follow_the_live_list(cx: &mut TestAppContext) {
    use agent_harness::{BackgroundTaskInfo, BackgroundTaskKind};
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let info = |task_id: &str, kind| BackgroundTaskInfo {
        task_id: task_id.into(),
        kind,
        description: String::new(),
    };
    feed_events(
        &session,
        vec![
            AgentEvent::TaskStarted {
                task_id: "fg1".into(),
                tool_use_id: Some("toolu_fg".into()),
                kind: BackgroundTaskKind::Shell,
                description: "Foreground command".into(),
            },
            AgentEvent::TaskStarted {
                task_id: "bg1".into(),
                tool_use_id: Some("toolu_bg".into()),
                kind: BackgroundTaskKind::Shell,
                description: "Run tests".into(),
            },
        ],
        cx,
    );
    let tasks = |cx: &mut TestAppContext| {
        session.read_with(cx, |session, _| {
            session
                .background_tasks()
                .iter()
                .map(|task| {
                    (
                        task.task_id.clone(),
                        task.description.clone(),
                        task.tool_use_id.clone(),
                    )
                })
                .collect::<Vec<_>>()
        })
    };
    assert!(
        tasks(cx).is_empty(),
        "started tasks are not background work by themselves"
    );
    feed_events(
        &session,
        vec![AgentEvent::BackgroundTasksChanged {
            tasks: vec![
                info("bg1", BackgroundTaskKind::Shell),
                info("a1", BackgroundTaskKind::Agent),
            ],
        }],
        cx,
    );
    assert_eq!(
        tasks(cx),
        [
            ("bg1".into(), "Run tests".into(), Some("toolu_bg".into())),
            ("a1".into(), String::new(), None),
        ]
    );
    feed_events(
        &session,
        vec![AgentEvent::TaskStarted {
            task_id: "a1".into(),
            tool_use_id: Some("toolu_agent".into()),
            kind: BackgroundTaskKind::Agent,
            description: "Explore".into(),
        }],
        cx,
    );
    assert_eq!(
        tasks(cx)[1],
        ("a1".into(), "Explore".into(), Some("toolu_agent".into())),
        "a start message after the list fills in the task"
    );
    feed_events(
        &session,
        vec![AgentEvent::BackgroundTasksChanged {
            tasks: vec![info("a1", BackgroundTaskKind::Agent)],
        }],
        cx,
    );
    assert_eq!(
        tasks(cx).len(),
        1,
        "the list replaces the set even without an end message"
    );
    feed_events(
        &session,
        vec![AgentEvent::TaskFinished {
            task_id: "a1".into(),
            status: DoneStatus::Completed,
        }],
        cx,
    );
    assert!(tasks(cx).is_empty());
    feed_events(
        &session,
        vec![AgentEvent::BackgroundTasksChanged {
            tasks: vec![info("bg2", BackgroundTaskKind::Shell)],
        }],
        cx,
    );
    session.update(cx, |session, cx| session.run_ended(cx));
    assert!(tasks(cx).is_empty(), "tasks end with the agent process");
}

#[gpui::test]
async fn empty_reasoning_never_adds_a_thought(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    feed_events(
        &session,
        vec![
            AgentEvent::ReasoningDelta {
                text: String::new(),
            },
            AgentEvent::TextDelta {
                text: "one ".into(),
            },
            AgentEvent::ReasoningDelta {
                text: String::new(),
            },
            AgentEvent::TextDelta { text: "two".into() },
        ],
        cx,
    );
    assert_eq!(last_reply(&session, cx), "one two");
    session.read_with(cx, |session, _| {
        assert_eq!(session.entries().len(), 1);
    });
}

struct SandboxReadScript(std::sync::Mutex<Vec<agent_spi::ModelCompletionRequest>>);

#[async_trait::async_trait]
impl agent_spi::ModelProvider for SandboxReadScript {
    fn provider_id(&self) -> &str {
        "test-sandbox-read"
    }

    async fn list_models(&self, _: bool) -> anyhow::Result<Vec<Model>> {
        Ok(Vec::new())
    }

    async fn stream_completion(
        &self,
        request: agent_spi::ModelCompletionRequest,
        _: CancellationToken,
    ) -> anyhow::Result<
        futures::stream::BoxStream<'static, anyhow::Result<agent_spi::ModelStreamChunk>>,
    > {
        use futures::StreamExt as _;
        let answered = matches!(
            request.messages.last(),
            Some(agent_spi::ModelMessage::ToolResult { .. })
        );
        let mut requests = self.0.lock().expect("sandbox read requests");
        let events = if answered {
            vec![
                agent_spi::ModelStreamChunk::TextDelta("done".into()),
                agent_spi::ModelStreamChunk::Finished(agent_spi::ModelFinishReason::Stop),
            ]
        } else {
            vec![
                agent_spi::ModelStreamChunk::ToolCall(agent_spi::ModelToolCall {
                    id: format!("read-{}", requests.len()),
                    name: "read_sandbox_file".into(),
                    input: serde_json::json!({"path":"marker"}),
                }),
                agent_spi::ModelStreamChunk::Finished(agent_spi::ModelFinishReason::ToolCalls),
            ]
        };
        requests.push(request);
        Ok(futures::stream::iter(events.into_iter().map(Ok)).boxed())
    }
}

struct MockDevContainer;

#[async_trait::async_trait]
impl agent_spi::SandboxProvider for MockDevContainer {
    fn id(&self) -> &str {
        "mock-dev-container"
    }

    async fn open(
        &self,
        _: &Path,
        _: &CancellationToken,
    ) -> anyhow::Result<Arc<dyn agent_spi::ActiveSandbox>> {
        Ok(Arc::new(MockDevContainer))
    }
}

#[async_trait::async_trait]
impl agent_spi::ActiveSandbox for MockDevContainer {
    async fn read_file(&self, _: &Path, _: &CancellationToken) -> anyhow::Result<Vec<u8>> {
        Ok(b"container Authorization: Bearer private-marker".to_vec())
    }

    async fn write_file(&self, _: &Path, _: &[u8], _: &CancellationToken) -> anyhow::Result<()> {
        anyhow::bail!("unexpected write");
    }

    async fn execute(
        &self,
        _: agent_spi::SandboxCommand,
        _: &CancellationToken,
    ) -> anyhow::Result<agent_spi::SandboxOutput> {
        anyhow::bail!("unexpected process");
    }
}

#[gpui::test]
async fn native_chat_switches_sandbox_between_turns_without_restarting(cx: &mut TestAppContext) {
    let directory = tempfile::tempdir().expect("temporary directory");
    std::fs::write(directory.path().join("marker"), "local").expect("write marker");
    let store = new_store(directory.path(), cx);
    let provider = Arc::new(SandboxReadScript(std::sync::Mutex::new(Vec::new())));
    let native_loop = Arc::new(
        plugin_agent_native_dsh::NativeReactLoop::new(
            provider.clone(),
            [Arc::new(plugin_agent_native_dsh::ReadSandboxFile) as Arc<dyn agent_spi::AgentTool>],
        )
        .expect("native loop"),
    );
    let profile = AgentProfileId::new_static("test.native-chat");
    cx.update(|cx| {
        let kernel = wu_kernel::init(cx);
        agent_spi::ensure_agent_registry(cx);
        kernel
            .register(plugin_agent_native_dsh::NativeAgentPlugin::new(
                profile.clone(),
                gpui::SharedString::new_static("Native test chat"),
                provider.clone(),
                native_loop,
            ))
            .expect("register native agent");
        kernel
            .activate_plugin(&wu_kernel::PluginId::new_static("wu.agent.native"), cx)
            .expect("activate native agent");
    });
    let session = store.update(cx, |store, cx| {
        store.create_session(profile.clone(), directory.path().to_path_buf(), cx)
    });
    let chat_id = session_id(&session, cx);
    session.update(cx, |session, cx| {
        session.update_settings(
            |settings| settings.permission = PermissionMode::ReadOnly,
            cx,
        );
        session.set_native_sandbox(Arc::new(plugin_agent_native_dsh::LocalHostSandbox));
        session.send_message("read the marker", cx);
    });
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
    });

    session.update(cx, |session, cx| {
        session.set_native_sandbox(Arc::new(MockDevContainer));
        session.send_message("read the marker again", cx);
    });
    run_until(cx, |cx| {
        session.read_with(cx, |session, _| !session.is_working())
    });

    assert_eq!(session_id(&session, cx), chat_id);
    let requests = provider.0.lock().expect("sandbox read requests");
    let tool_results = requests
        .last()
        .expect("final model request")
        .messages
        .iter()
        .filter_map(|message| match message {
            agent_spi::ModelMessage::ToolResult {
                content,
                is_error: false,
                ..
            } => Some(content.as_str()),
            _ => None,
        })
        .collect::<Vec<_>>();
    assert_eq!(
        tool_results,
        ["local", "container Authorization: Bearer [REDACTED]"],
        "the second turn must keep the first turn's history and read from the new sandbox"
    );
    session.read_with(cx, |session, cx| {
        let transcript = summarize(session.entries(), cx).join("\n");
        assert!(!transcript.contains("private-marker"), "{transcript}");
    });
}
