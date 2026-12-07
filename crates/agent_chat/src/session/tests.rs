mod contract_tests;
mod persistence_tests;
mod queue_and_fork_tests;
mod runtime_tests;

use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};

use agent_harness::{
    AgentEvent, AgentProfileId, CancellationToken, ClaudeHarness, DoneStatus, Model,
    PermissionMode, ReasoningLevel, ToolCall, UserInputAnswer, UserInputQuestion,
};
use gpui::{App, AppContext as _, Entity, Task, TestAppContext};
use language::LanguageRegistry;

use super::{
    AGENT_UPDATE_INTERVAL, ActiveRun, AgentSession, AgentStore, ChatListPrefs, ChatOutcome, Entry,
    IDLE_RECHECK_INTERVAL, IDLE_SESSION_TIMEOUT, PendingQuestion, Prompt, RunInput, RunSettings,
    SAVE_DEBOUNCE, SAVE_INTERVAL_WHILE_WORKING, SavedTranscript, SerializedEntry, SessionMetadata,
    Subagent, ToolEntry, ToolStatus, agent_stopped_waiting, agent_updates_path,
    announce_activity_changes, chat_list_path, claim_update_attempt, defaults_path, diff_for_call,
    entries_path, metadata_path, new_markdown, project_agent_activity, reasoning_for_model,
    saved_messages_path, title_from,
};

pub(super) fn fake_claude() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../agent_harness/tests/fixtures/fake-claude.sh")
}

pub(crate) fn new_store(directory: &Path, cx: &mut TestAppContext) -> Entity<AgentStore> {
    cx.executor().allow_parking();
    // SAFETY: tests in this crate only ever set these variables to the same fixtures.
    unsafe {
        std::env::set_var("CLAUDE_CODE_EXECUTABLE", fake_claude());
        std::env::set_var(
            "CLAUDE_CONFIG_DIR",
            fake_claude().with_file_name("claude-config"),
        );
    }
    cx.update(|cx| {
        gpui_tokio::init(cx);
        agent_harness::profiles::init(cx).expect("initialize agent profiles");
        if !cx.has_global::<settings::SettingsStore>() {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
        }
    });
    let storage = Arc::new(super::storage::JsonFileSessionStorage::new(
        directory.into(),
    ));
    new_store_with_storage(directory, storage, cx)
}

pub(crate) fn new_store_with_storage(
    directory: &Path,
    storage: Arc<dyn agent_spi::SessionStorageBackend>,
    cx: &mut TestAppContext,
) -> Entity<AgentStore> {
    cx.executor().allow_parking();
    // SAFETY: tests in this crate only ever set these variables to the same fixtures.
    unsafe {
        std::env::set_var("CLAUDE_CODE_EXECUTABLE", fake_claude());
        std::env::set_var(
            "CLAUDE_CONFIG_DIR",
            fake_claude().with_file_name("claude-config"),
        );
    }
    cx.update(|cx| {
        gpui_tokio::init(cx);
        agent_harness::profiles::init(cx).expect("initialize agent profiles");
        if !cx.has_global::<settings::SettingsStore>() {
            let settings = settings::SettingsStore::test(cx);
            cx.set_global(settings);
        }
    });
    let languages = Arc::new(LanguageRegistry::test(cx.background_executor.clone()));
    cx.new(|cx| AgentStore::with_storage(directory.into(), storage, languages, cx))
}
pub(crate) fn run_until(
    cx: &mut TestAppContext,
    mut done: impl FnMut(&mut TestAppContext) -> bool,
) {
    for _ in 0..500 {
        cx.run_until_parked();
        if done(cx) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("the agent never reached the expected state");
}
pub(super) fn last_reply(session: &Entity<AgentSession>, cx: &mut TestAppContext) -> String {
    session.read_with(cx, |session, cx| {
        session
            .entries()
            .iter()
            .rev()
            .find_map(|entry| match entry {
                Entry::Assistant { markdown, .. } => Some(markdown.read(cx).source().to_string()),
                _ => None,
            })
            .unwrap_or_default()
    })
}
pub(super) fn use_quick_stopping_claude(store: &Entity<AgentStore>, cx: &mut TestAppContext) {
    store.update(cx, |store, _| {
        store.harnesses.insert(
            AgentProfileId::CLAUDE_CODE,
            Arc::new(
                ClaudeHarness::new()
                    .with_executable(fake_claude())
                    .with_graces(Duration::from_millis(50), Duration::from_millis(50)),
            ),
        );
    });
}
pub(crate) fn feed_user(session: &Entity<AgentSession>, text: &str, cx: &mut TestAppContext) {
    session.update(cx, |session, cx| {
        session
            .transcript
            .push_user(text.to_string(), Vec::new(), Vec::new());
        cx.notify();
    });
}

pub(crate) fn feed_events(
    session: &Entity<AgentSession>,
    events: Vec<AgentEvent>,
    cx: &mut TestAppContext,
) {
    session.update(cx, |session, cx| {
        session.working = true;
        for event in events {
            session.apply_event(event, cx);
        }
    });
}

pub(crate) fn feed_stopped_turn(
    session: &Entity<AgentSession>,
    text: &str,
    prompts: usize,
    call: ToolCall,
    cx: &mut TestAppContext,
) {
    session.update(cx, |session, _| {
        session
            .transcript
            .push_user(text.into(), Vec::new(), Vec::new());
        session.metadata.title = title_from(text);
        session.turn_prompts = prompts;
        session.turn_prompt_id = None;
        session.editable_prompt = None;
        session.user_stopped = true;
    });
    feed_events(
        session,
        vec![
            AgentEvent::PromptRecorded {
                id: "prompt-1".into(),
            },
            AgentEvent::PromptRecorded {
                id: "prompt-2".into(),
            },
            AgentEvent::ToolCall {
                id: "tool-1".into(),
                call,
            },
            AgentEvent::Done {
                status: DoneStatus::Interrupted,
                result: None,
                error: None,
                session_id: None,
            },
        ],
        cx,
    );
}

pub(crate) fn feed_subagent(session: &Entity<AgentSession>, cx: &mut TestAppContext) {
    let child = |event| AgentEvent::Subagent {
        parent_tool_use_id: "spawn-1".into(),
        event: Box::new(event),
    };
    session.update(cx, |session, cx| {
        session.working = true;
        for event in [
            AgentEvent::ToolCall {
                id: "spawn-1".into(),
                call: ToolCall::Unknown {
                    name: "Agent: scan the repo".into(),
                    input: None,
                },
            },
            child(AgentEvent::UserMessage {
                text: "Scan the repo".into(),
            }),
            child(AgentEvent::TextDelta {
                text: "Looking".into(),
            }),
            child(AgentEvent::ToolCall {
                id: "child-tool".into(),
                call: ToolCall::Exec {
                    command: "ls".into(),
                },
            }),
        ] {
            session.apply_event(event, cx);
        }
    });
}

pub(crate) fn summarize(entries: &[Entry], cx: &App) -> Vec<String> {
    entries
        .iter()
        .map(|entry| match entry {
            Entry::User { text, .. } => format!("user: {text}"),
            Entry::Assistant { markdown, .. } => {
                format!("assistant: {}", markdown.read(cx).source())
            }
            Entry::Thinking(markdown) => format!("thinking: {}", markdown.read(cx).source()),
            Entry::Tool(tool) => format!("tool {}: {:?}", tool.id, tool.status),
            Entry::Notice { text, .. } => format!("notice: {text}"),
            Entry::Image { path } => format!("image: {}", path.display()),
        })
        .collect()
}
pub(super) fn user_texts(session: &Entity<AgentSession>, cx: &mut TestAppContext) -> Vec<String> {
    session.read_with(cx, |session, _| {
        session
            .entries()
            .iter()
            .filter_map(|entry| match entry {
                Entry::User { text, .. } => Some(text.to_string()),
                _ => None,
            })
            .collect()
    })
}

pub(super) fn update_chat_settings(
    cx: &mut TestAppContext,
    update: impl FnOnce(&mut crate::agent_chat_settings::AgentChatSettingsContent),
) {
    cx.update(|cx| {
        <settings::SettingsStore as gpui::UpdateGlobal>::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |content| {
                update(
                    content.namespace_mut::<crate::agent_chat_settings::AgentChatSettingsContent>(),
                )
            })
        })
    });
}
pub(crate) fn enqueue(session: &Entity<AgentSession>, text: &str, cx: &mut TestAppContext) {
    session.update(cx, |session, cx| session.enqueue(Prompt::text(text), cx));
}

pub(super) fn saved_queue(session: &Entity<AgentSession>, cx: &mut TestAppContext) -> Vec<String> {
    session.read_with(cx, |session, cx| match session.saved_transcript(cx) {
        SavedTranscript::Current { queue, .. } => {
            queue.into_iter().map(|prompt| prompt.text).collect()
        }
        SavedTranscript::EntriesOnly(_) => Vec::new(),
    })
}
pub(super) async fn forked_from_finished_parent(
    cx: &mut TestAppContext,
) -> (tempfile::TempDir, Entity<AgentSession>) {
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let parent = store.update(cx, |store, cx| {
        store.create_session(
            AgentProfileId::CLAUDE_CODE,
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
    fork.read_with(cx, |fork, _| {
        assert_eq!(fork.metadata().fork_source.as_deref(), Some("sess-1"));
        assert!(fork.metadata().fork_context.is_some());
    });
    (directory, fork)
}
pub(super) fn session_id(session: &Entity<AgentSession>, cx: &mut TestAppContext) -> String {
    session.read_with(cx, |session, _| session.metadata().id.clone())
}

pub(super) fn count_notifications<T: 'static>(
    entity: &Entity<T>,
    cx: &mut TestAppContext,
) -> (std::rc::Rc<std::cell::Cell<usize>>, gpui::Subscription) {
    let count = std::rc::Rc::new(std::cell::Cell::new(0));
    let subscription = cx.update(|cx| {
        let count = count.clone();
        cx.observe(entity, move |_, _| count.set(count.get() + 1))
    });
    (count, subscription)
}

pub(super) fn text(text: &str) -> AgentEvent {
    AgentEvent::TextDelta { text: text.into() }
}

pub(super) fn finished_turn() -> AgentEvent {
    AgentEvent::Done {
        status: DoneStatus::Completed,
        result: None,
        error: None,
        session_id: None,
    }
}

pub(super) fn exec_call(id: &str, command: &str) -> AgentEvent {
    AgentEvent::ToolCall {
        id: id.into(),
        call: ToolCall::Exec {
            command: command.into(),
        },
    }
}

pub(super) fn tool_result(id: &str, output: &str) -> AgentEvent {
    AgentEvent::ToolResult {
        id: id.into(),
        is_error: false,
        output: Some(output.into()),
        diff: None,
    }
}
pub(super) fn assert_saves_in_full(session: &Entity<AgentSession>, cx: &mut TestAppContext) {
    session.update(cx, |session, cx| {
        let incremental =
            serde_json::to_string(&session.encoded_transcript(cx).expect("encodes")).expect("json");
        let full = serde_json::to_string(&session.saved_transcript(cx)).expect("json");
        assert_eq!(incremental, full);
    });
}
