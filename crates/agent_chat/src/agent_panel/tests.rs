use super::*;

#[test]
fn time_ago_uses_compact_units() {
    assert_eq!(format_time_ago(1_000, 1_030), "now");
    assert_eq!(format_time_ago(0, 17 * 60), "17m");
    assert_eq!(format_time_ago(0, 5 * 3_600), "5h");
    assert_eq!(format_time_ago(0, 3 * 86_400), "3d");
    assert_eq!(format_time_ago(0, 14 * 86_400), "2w");
    assert_eq!(format_time_ago(0, 90 * 86_400), "3mo");
    assert_eq!(format_time_ago(0, 800 * 86_400), "2y");
    assert_eq!(format_time_ago(100, 0), "now");
}

#[test]
fn time_ago_never_shows_zero_units() {
    const MINUTE: i64 = 60;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    let cases = [
        (59, "now"),
        (60, "1m"),
        (59 * MINUTE, "59m"),
        (60 * MINUTE, "1h"),
        (23 * HOUR, "23h"),
        (24 * HOUR, "1d"),
        (6 * DAY, "6d"),
        (7 * DAY, "1w"),
        (29 * DAY, "4w"),
        (30 * DAY, "1mo"),
        (359 * DAY, "11mo"),
        (360 * DAY, "12mo"),
        (364 * DAY, "12mo"),
        (365 * DAY, "1y"),
    ];
    for (elapsed, expected) in cases {
        assert_eq!(format_time_ago(0, elapsed), expected, "elapsed {elapsed}s");
    }
}

fn session(id: &str, project: &str) -> SessionSummary {
    SessionSummary {
        id: id.to_string(),
        kind: plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
        title: SharedString::from(id.to_string()),
        created_at: 0,
        updated_at: 0,
        working: false,
        needs_input: false,
        pinned: false,
        parent_id: None,
        side_chat: false,
        outcome: None,
        unseen: false,
        project_root: PathBuf::from(project),
        branch: None,
        native_session_id: None,
    }
}

fn shared(sessions: Vec<SessionSummary>) -> Vec<Rc<SessionSummary>> {
    sessions.into_iter().map(Rc::new).collect()
}

fn row_ids(group: &ListGroup) -> Vec<String> {
    group
        .rows
        .iter()
        .map(|row| row.session.id.clone())
        .collect()
}

#[test]
fn collapsed_group_keeps_rows_that_need_attention() {
    let working = SessionSummary {
        working: true,
        ..session("working", "/a")
    };
    let waiting = SessionSummary {
        needs_input: true,
        ..session("waiting", "/a")
    };
    let unseen = SessionSummary {
        unseen: true,
        ..session("unseen", "/a")
    };
    let sessions = shared(vec![working, session("idle", "/a"), waiting, unseen]);
    let prefs = ChatListPrefs {
        collapsed_sections: vec![CHATS_KEY.to_string()],
        ..ChatListPrefs::default()
    };

    let layout = layout_list(&sessions, &prefs, false);
    let [chats] = layout.active.as_slice() else {
        panic!("expected only the Chats group");
    };
    assert_eq!(chats.kind, GroupKind::Chats);
    assert!(chats.collapsed);
    assert_eq!(chats.total, 4);
    assert_eq!(row_ids(chats), ["working", "waiting", "unseen"]);

    let layout = layout_list(&sessions, &prefs, true);
    let [chats] = layout.active.as_slice() else {
        panic!("expected only the Chats group");
    };
    assert!(!chats.collapsed);
    assert_eq!(row_ids(chats), ["working", "idle", "waiting", "unseen"]);
}

#[test]
fn search_hides_the_chats_group_without_matches() {
    let prefs = ChatListPrefs::default();
    let sessions = shared(vec![session("loose", "/a")]);

    let matching = layout_list(&sessions, &prefs, true);
    let kinds: Vec<&GroupKind> = matching.active.iter().map(|group| &group.kind).collect();
    assert_eq!(kinds, [&GroupKind::Chats]);

    let no_match = layout_list(&[], &prefs, true);
    assert!(no_match.active.is_empty());
}

#[test]
fn side_chats_sit_under_their_parent_and_projects_keep_their_order() {
    let side_chat = |id: &str, parent: &str| SessionSummary {
        side_chat: true,
        parent_id: Some(parent.to_string()),
        ..session(id, "/a")
    };
    let pinned = SessionSummary {
        pinned: true,
        ..session("pinned", "/b")
    };
    let sessions = shared(vec![
        session("a1", "/a"),
        side_chat("a1-side", "a1"),
        session("b1", "/b"),
        pinned,
        side_chat("orphan", "gone"),
        side_chat("pinned-side", "pinned"),
        session("a2", "/a"),
    ]);
    let prefs = ChatListPrefs {
        group_by_project: true,
        ..ChatListPrefs::default()
    };

    let layout = layout_list(&sessions, &prefs, false);
    let groups: Vec<(GroupKind, Vec<String>)> = layout
        .active
        .iter()
        .map(|group| (group.kind.clone(), row_ids(group)))
        .collect();
    let ids = |ids: &[&str]| ids.iter().map(|id| id.to_string()).collect::<Vec<_>>();
    assert_eq!(
        groups,
        [
            (GroupKind::Pinned, ids(&["pinned", "pinned-side"])),
            (
                GroupKind::Project("/a".into()),
                ids(&["a1", "a1-side", "orphan", "a2"])
            ),
            (GroupKind::Project("/b".into()), ids(&["b1"])),
        ]
    );
    let nested: Vec<&str> = layout
        .active
        .iter()
        .flat_map(|group| &group.rows)
        .filter(|row| row.nested)
        .map(|row| row.session.id.as_str())
        .collect();
    assert_eq!(nested, ["pinned-side", "a1-side"]);
}

#[gpui::test]
async fn the_list_is_rebuilt_only_when_what_it_shows_changes(cx: &mut gpui::TestAppContext) {
    use crate::session::tests::{feed_events, new_store};
    use agent_harness::AgentEvent;

    cx.update(|cx| {
        workspace::AppState::test(cx);
        editor::init(cx);
    });
    let directory = tempfile::tempdir().expect("temporary directory");
    let store = new_store(directory.path(), cx);
    let project = Project::test(project::FakeFs::new(cx.executor()), [], cx).await;
    let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
        workspace::MultiWorkspace::test_new(project.clone(), window, cx)
    });
    let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
    let panel = workspace.update_in(cx, |workspace, window, cx| {
        let project = workspace.project().clone();
        let workspace = cx.entity();
        cx.new(|cx| AgentPanel::new(store.clone(), project, workspace, window, cx))
    });
    let session = store.update(cx, |store, cx| {
        store.create_session(
            plugin_agent_claude::CLAUDE_CODE_PROFILE_ID,
            paths::home_dir().clone(),
            cx,
        )
    });
    let text = |text: &str| vec![AgentEvent::TextDelta { text: text.into() }];
    let rows = |cx: &mut gpui::VisualTestContext| {
        cx.run_until_parked();
        panel.update(cx, |panel, cx| {
            panel.refresh_list_model(0, cx);
            let model = panel.list_model.as_ref().expect("list model");
            assert!(model.has_any);
            model
                .groups
                .iter()
                .flat_map(|group| group.rows.iter().map(|row| row.session.clone()))
                .collect::<Vec<_>>()
        })
    };

    feed_events(&session, text("one"), cx);
    let working = rows(cx);
    assert_eq!(working.len(), 1);
    assert!(working[0].working);

    feed_events(&session, text(" two"), cx);
    let streaming = rows(cx);
    assert!(
        Rc::ptr_eq(&working[0], &streaming[0]),
        "streamed text does not rebuild the list"
    );

    panel.update_in(cx, |panel, window, cx| {
        panel
            .search
            .update(cx, |search, cx| search.set_text("no such chat", window, cx))
    });
    assert!(rows(cx).is_empty(), "a search rebuilds the list");
}

#[test]
fn row_height_tracks_visible_lines() {
    assert_eq!(row_height(true, true), 29.);
    assert_eq!(row_height(false, false), 29.);
    assert_eq!(row_height(false, true), 45.);
}
