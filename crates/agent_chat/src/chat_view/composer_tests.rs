use super::tests::{bind_composer_keys, composer_text, matches};
use super::*;
use crate::session::tests::{new_store, run_until};
use gpui::{TestAppContext, VisualTestContext};
use project::FakeFs;

#[gpui::test]
async fn at_mentions_search_project_files(cx: &mut TestAppContext) {
    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    bind_composer_keys(cx);
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    store.update(cx, |store, _| store.skip_plan_usage());
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/proj",
        serde_json::json!({ "src": { "main.rs": "", "lib.rs": "" }, "README.md": "" }),
    )
    .await;
    let project = project::Project::test(fs, [std::path::Path::new("/proj")], cx).await;
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            "/proj".into(),
            cx,
        )
    });
    let (view, cx) = cx.add_window_view(|window, cx| {
        ChatView::new(
            session.clone(),
            store.clone(),
            project,
            WeakEntity::new_invalid(),
            window,
            cx,
        )
    });
    view.update_in(cx, |view, window, cx| {
        window.focus(&view.composer.focus_handle(cx), cx)
    });
    cx.simulate_input("look at @");
    cx.run_until_parked();
    assert_eq!(matches(&view, cx), ["src", "README.md"]);
    cx.simulate_input("mai");
    cx.run_until_parked();
    assert_eq!(matches(&view, cx), ["main.rs"]);
    cx.simulate_keystrokes("enter");
    assert_eq!(composer_text(&view, cx), "look at @src/main.rs ");
    let shown = view.update(cx, |view, cx| {
        view.composer
            .update(cx, |editor, cx| editor.display_text(cx))
    });
    assert_eq!(shown, "look at ⋯ ");
    view.update_in(cx, |view, window, cx| {
        view.composer.update(cx, |editor, cx| {
            editor.backspace(&editor::actions::Backspace, window, cx);
            editor.backspace(&editor::actions::Backspace, window, cx);
        })
    });
    assert_eq!(composer_text(&view, cx), "look at ");
}

#[gpui::test]
async fn saved_messages_are_found_even_after_the_chat_changes(cx: &mut TestAppContext) {
    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    store.update(cx, |store, _| store.skip_plan_usage());
    let project = project::Project::test(FakeFs::new(cx.executor()), [], cx).await;
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    crate::session::tests::feed_stopped_turn(
        &session,
        "first question",
        1,
        ToolCall::Glob {
            pattern: "*.rs".into(),
        },
        cx,
    );
    crate::session::tests::feed_events(
        &session,
        vec![agent_harness::AgentEvent::TextDelta {
            text: "First answer".into(),
        }],
        cx,
    );
    crate::session::tests::feed_stopped_turn(
        &session,
        "second question",
        1,
        ToolCall::Glob {
            pattern: "*.md".into(),
        },
        cx,
    );
    let (view, cx) = cx.add_window_view(|window, cx| {
        ChatView::new(
            session.clone(),
            store.clone(),
            project,
            WeakEntity::new_invalid(),
            window,
            cx,
        )
    });
    let reveal = |entry: usize, text: &str, cx: &mut VisualTestContext| {
        view.update(cx, |view, cx| {
            view.reveal_message(entry, text, cx)
                .then_some(view.revealed_turn)
                .flatten()
        })
    };
    let answer = session.read_with(cx, |session, _| {
        session
            .entries()
            .iter()
            .position(|entry| matches!(entry, Entry::Assistant { .. }))
    });
    assert_eq!(
        reveal(answer.expect("an answer"), "First answer", cx),
        Some(0)
    );
    assert_eq!(
        reveal(0, "second question", cx),
        Some(1),
        "a stale position falls back to the text"
    );
    assert_eq!(reveal(0, "never sent", cx), None);
}

#[gpui::test]
async fn editing_a_stopped_message_puts_it_back_in_the_input(cx: &mut TestAppContext) {
    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    store.update(cx, |store, _| store.skip_plan_usage());
    let project = project::Project::test(FakeFs::new(cx.executor()), [], cx).await;
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    crate::session::tests::feed_stopped_turn(
        &session,
        "fix teh bug",
        1,
        ToolCall::Glob {
            pattern: "*.rs".into(),
        },
        cx,
    );
    let (view, cx) = cx.add_window_view(|window, cx| {
        ChatView::new(
            session.clone(),
            store.clone(),
            project,
            WeakEntity::new_invalid(),
            window,
            cx,
        )
    });
    view.update_in(cx, |view, window, cx| {
        view.composer
            .update(cx, |editor, cx| editor.set_text("and the docs", window, cx));
        view.edit_last_message(window, cx);
    });
    assert_eq!(composer_text(&view, cx), "fix teh bug\n\nand the docs");
    assert!(session.read_with(cx, |session, _| session.entries().is_empty()));
    assert_eq!(
        session.read_with(cx, |session, _| session.editable_message()),
        None
    );
}

#[gpui::test]
async fn at_mentions_start_with_recent_files_and_rank_files_first(cx: &mut TestAppContext) {
    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    bind_composer_keys(cx);
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    store.update(cx, |store, _| store.skip_plan_usage());
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/proj",
        serde_json::json!({
            "src": { "main.rs": "", "lib.rs": "" },
            "lib": {},
            "README.md": "",
        }),
    )
    .await;
    let project = project::Project::test(fs, [std::path::Path::new("/proj")], cx).await;
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            "/proj".into(),
            cx,
        )
    });
    let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
        workspace::MultiWorkspace::test_new(project.clone(), window, cx)
    });
    let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
    for path in ["/proj/src/lib.rs", "/proj/src/main.rs"] {
        workspace
            .update_in(cx, |workspace, window, cx| {
                workspace.open_abs_path(path.into(), Default::default(), window, cx)
            })
            .await
            .expect("open file");
    }
    let view = workspace.update_in(cx, |workspace, window, cx| {
        let weak = cx.entity().downgrade();
        let chat = cx.new(|cx| {
            ChatView::new(
                session.clone(),
                store.clone(),
                project.clone(),
                weak,
                window,
                cx,
            )
        });
        workspace.add_item_to_active_pane(Box::new(chat.clone()), None, true, window, cx);
        chat
    });
    view.update_in(cx, |view, window, cx| {
        window.focus(&view.composer.focus_handle(cx), cx)
    });
    cx.simulate_input("@");
    cx.run_until_parked();
    assert_eq!(matches(&view, cx), ["main.rs", "lib.rs"]);
    cx.simulate_input("lib");
    cx.run_until_parked();
    assert_eq!(matches(&view, cx), ["lib.rs", "lib"]);
}

#[gpui::test]
async fn file_links_open_read_only_in_the_side_pane(cx: &mut TestAppContext) {
    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    store.update(cx, |store, _| store.skip_plan_usage());
    let fs = FakeFs::new(cx.executor());
    fs.insert_tree(
        "/proj",
        serde_json::json!({ "src": { "main.rs": "fn main() {}\n" } }),
    )
    .await;
    let project = project::Project::test(fs, [std::path::Path::new("/proj")], cx).await;
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            "/proj".into(),
            cx,
        )
    });
    let (view, cx) = cx.add_window_view(|window, cx| {
        ChatView::new(
            session.clone(),
            store.clone(),
            project,
            WeakEntity::new_invalid(),
            window,
            cx,
        )
    });
    let target = links::FileTarget {
        path: "/proj/src/main.rs".into(),
        line: Some(1),
    };
    view.update_in(cx, |view, window, cx| {
        view.open_file_in_side_pane(target, window, cx)
    });
    cx.run_until_parked();
    view.read_with(cx, |view, cx| {
        let Some(side_pane::SidePaneContent::File { editor, .. }) = view.side_pane_content() else {
            panic!("expected the file in the side pane");
        };
        let editor = editor.read(cx);
        assert!(editor.read_only(cx));
        assert_eq!(editor.text(cx), "fn main() {}\n");
    });
    view.update_in(cx, |view, window, cx| view.close_side_pane(window, cx));
    assert!(view.read_with(cx, |view, _| view.side_pane_content().is_none()));
}

#[gpui::test]
async fn dollar_menu_lists_claude_skills(cx: &mut TestAppContext) {
    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    bind_composer_keys(cx);
    let directory = tempfile::tempdir().expect("temporary directory");
    let skill = directory.path().join(".claude/skills/review");
    std::fs::create_dir_all(&skill).expect("skill directory");
    std::fs::write(skill.join("SKILL.md"), "body").expect("skill file");
    let store = new_store(directory.path(), cx);
    store.update(cx, |store, _| store.skip_plan_usage());
    let project = project::Project::test(FakeFs::new(cx.executor()), [], cx).await;
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let (view, cx) = cx.add_window_view(|window, cx| {
        ChatView::new(
            session.clone(),
            store.clone(),
            project,
            WeakEntity::new_invalid(),
            window,
            cx,
        )
    });
    view.update_in(cx, |view, window, cx| {
        window.focus(&view.composer.focus_handle(cx), cx)
    });

    cx.simulate_input("use $");
    run_until(cx, |cx| {
        store.read_with(cx, |store, _| {
            store
                .commands(
                    &plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
                    directory.path(),
                )
                .is_some_and(|catalog| catalog.loaded)
        })
    });
    assert_eq!(matches(&view, cx), ["review"]);
    cx.simulate_keystrokes("enter");
    assert_eq!(composer_text(&view, cx), "use $review ");
    view.read_with(cx, |view, _| {
        assert_eq!(
            view.composer_skills,
            [agent_harness::SkillRef {
                name: "review".into(),
                path: "claude-skill:review".into(),
            }]
        )
    });
}

#[gpui::test]
async fn slash_menu_inserts_agent_commands_and_runs_wu_commands(cx: &mut TestAppContext) {
    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    bind_composer_keys(cx);
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    store.update(cx, |store, _| store.skip_plan_usage());
    let project = project::Project::test(FakeFs::new(cx.executor()), [], cx).await;
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            directory.path().to_path_buf(),
            cx,
        )
    });
    let (view, cx) = cx.add_window_view(|window, cx| {
        ChatView::new(
            session.clone(),
            store.clone(),
            project,
            WeakEntity::new_invalid(),
            window,
            cx,
        )
    });
    view.update_in(cx, |view, window, cx| {
        window.focus(&view.composer.focus_handle(cx), cx)
    });

    cx.simulate_input("/re");
    run_until(cx, |cx| {
        store.read_with(cx, |store, _| {
            store
                .commands(
                    &plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
                    directory.path(),
                )
                .is_some_and(|catalog| catalog.loaded)
        })
    });
    assert_eq!(matches(&view, cx), ["review", "resume"]);
    cx.simulate_keystrokes("down down enter");
    assert_eq!(composer_text(&view, cx), "/review ");
    let shown = view.update(cx, |view, cx| {
        view.composer
            .update(cx, |editor, cx| editor.display_text(cx))
    });
    assert_eq!(shown, "⋯ ");
    view.read_with(cx, |view, _| assert!(view.command_menu.is_none()));

    view.update_in(cx, |view, window, cx| {
        view.composer
            .update(cx, |editor, cx| editor.clear(window, cx))
    });
    cx.simulate_input("/");
    assert!(matches(&view, cx).contains(&"compact".to_string()));
    cx.simulate_keystrokes("escape");
    view.read_with(cx, |view, _| assert!(view.command_menu.is_none()));
    cx.simulate_input("sto");
    assert_eq!(matches(&view, cx), ["stop"]);
    cx.simulate_keystrokes("enter");
    assert_eq!(composer_text(&view, cx), "");

    cx.simulate_input("/");
    let names = matches(&view, cx);
    assert!(!names.contains(&"usage".to_string()));
    assert_eq!(names.iter().filter(|name| *name == "model").count(), 1);
    cx.simulate_keystrokes("escape");
    cx.simulate_input("usage now");
    cx.simulate_keystrokes("enter");
    assert_eq!(composer_text(&view, cx), "");
    session.read_with(cx, |session, _| assert!(session.entries().is_empty()));

    cx.simulate_input("/nothing-like-this");
    assert!(matches(&view, cx).is_empty());
    cx.simulate_keystrokes("enter");
    assert_eq!(composer_text(&view, cx), "");
    session.read_with(cx, |session, _| {
        assert!(matches!(
            session.entries().first(),
            Some(Entry::User { text, .. }) if text.as_ref() == "/nothing-like-this"
        ))
    });
}
