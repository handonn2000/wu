use super::*;
use assets::Assets;
use collections::HashSet;
use editor::{DisplayPoint, Editor, MultiBufferOffset, SelectionEffects, display_map::DisplayRow};
use extension::ExtensionHostProxy;
use fs::FakeFs;
use gpui::{
    Action, AnyWindowHandle, App, AssetSource, BorrowAppContext, Modifiers, TestAppContext,
    UpdateGlobal, VisualTestContext, WindowHandle, actions, point, px,
};
use http_client::BlockedHttpClient;
use language::LanguageRegistry;
use languages::{markdown_lang, rust_lang};
use node_runtime::NodeRuntime;
use pretty_assertions::{assert_eq, assert_ne};
use project::{Project, ProjectPath};
use project_debugger::ProjectDebuggerExt as _;
use remote::RemoteClient;
use remote_server::{HeadlessAppState, HeadlessProject};
use semver::Version;
use serde_json::json;
use settings::{SettingsStore, SplicingVec, watch_config_file};
use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use theme::ThemeRegistry;
use util::{
    path,
    rel_path::{RelPath, rel_path},
};
use workspace::MultiWorkspace;
use workspace::{
    NewFile, OpenOptions, OpenVisible, SERIALIZATION_THROTTLE_TIME, SaveIntent, SplitDirection,
    WorkspaceHandle,
    item::SaveOptions,
    item::{Item, ItemHandle},
    open_new, open_paths, pane,
};

#[gpui::test]
async fn test_partial_file_index_status_bar_message(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    set_file_scan_depth(cx, 1);

    let fs = app_state.fs.as_fake();
    fs.insert_tree(
        path!("/root"),
        json!({
            "junk": {
                "a": {
                    "b": {
                        "deep.txt": ""
                    }
                }
            },
            "top.txt": ""
        }),
    )
    .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let (multi_workspace, cx) =
        cx.add_window_view(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace =
        multi_workspace.read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone());
    let indicator = workspace.update_in(cx, |workspace, window, cx| {
        activity_indicator::ActivityIndicator::new(workspace, window, cx)
    });
    cx.run_until_parked();

    indicator.update(cx, |indicator, cx| {
        assert_eq!(
            indicator.message_to_render(cx),
            Some("Partial file index".to_string())
        );
    });

    set_file_scan_depth(cx, 0);
    cx.run_until_parked();

    indicator.update(cx, |indicator, cx| {
        assert_eq!(indicator.message_to_render(cx), None);
    });

    set_file_scan_depth(cx, 1);
    cx.run_until_parked();

    indicator.update(cx, |indicator, cx| {
        assert_eq!(
            indicator.message_to_render(cx),
            Some("Partial file index".to_string())
        );
    });

    cx.executor()
        .advance_clock(activity_indicator::DEFERRED_SCAN_MESSAGE_TIMEOUT + Duration::from_secs(1));
    cx.run_until_parked();

    indicator.update(cx, |indicator, cx| {
        assert_eq!(indicator.message_to_render(cx), None);
    });

    fs.insert_tree(
        path!("/root/other"),
        json!({
            "x": {
                "y": ""
            }
        }),
    )
    .await;
    cx.run_until_parked();

    indicator.update(cx, |indicator, cx| {
        assert_eq!(indicator.message_to_render(cx), None);
    });
}

#[gpui::test]
async fn test_open_non_existing_file(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                },
            }),
        )
        .await;

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/a/new"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.read(|cx| cx.windows().len()), 1);

    let multi_workspace = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
    multi_workspace
        .update(cx, |multi_workspace, _, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                assert!(workspace.active_item_as::<Editor>(cx).is_some())
            });
        })
        .unwrap();
}

#[gpui::test]
async fn test_open_remote_from_existing_connection_reuses_window(
    cx: &mut TestAppContext,
    server_cx: &mut TestAppContext,
) {
    let app_state = init_test(cx);
    let executor = cx.executor();

    server_cx.update(|cx| {
        release_channel::init(Version::new(0, 0, 0), cx);
    });

    let (connection_options, server_session, connect_guard) =
        RemoteClient::fake_server(cx, server_cx);
    let remote_fs = FakeFs::new(server_cx.executor());
    remote_fs
        .insert_tree(
            path!("/"),
            json!({
                "project": {},
                "other-project": {},
            }),
        )
        .await;

    server_cx.update(HeadlessProject::init);
    let http_client = Arc::new(BlockedHttpClient);
    let node_runtime = NodeRuntime::unavailable();
    let languages = Arc::new(LanguageRegistry::new(server_cx.executor()));
    let extension_host_proxy = Arc::new(ExtensionHostProxy::new());
    let _headless = server_cx.new(|cx| {
        HeadlessProject::new(
            HeadlessAppState {
                session: server_session,
                fs: remote_fs,
                http_client,
                node_runtime,
                languages,
                extension_host_proxy,
                startup_time: std::time::Instant::now(),
            },
            false,
            cx,
        )
    });
    drop(connect_guard);

    let mut async_cx = cx.to_async();
    open_remote_project(
        connection_options,
        vec![PathBuf::from(path!("/project"))],
        app_state,
        OpenOptions::default(),
        &mut async_cx,
    )
    .await
    .expect("opening the initial remote project should succeed");
    executor.run_until_parked();

    assert_eq!(cx.update(|cx| cx.windows().len()), 1);
    let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

    window
        .update(cx, |multi_workspace, _, cx| {
            let workspace = multi_workspace.workspace().clone();
            workspace.update(cx, |workspace, cx| {
                let remote_client = workspace
                    .project()
                    .read(cx)
                    .remote_client()
                    .expect("initial project should have a remote client");
                remote_client.update(cx, |remote_client, cx| {
                    remote_client.force_server_not_running(cx);
                });
            });
        })
        .unwrap();
    executor.run_until_parked();

    window
        .update(cx, |multi_workspace, window, cx| {
            multi_workspace.workspace().update(cx, |workspace, _cx| {
                workspace.set_prompt_for_open_path(Box::new(|_, _, _, _| {
                    let (sender, receiver) = futures::channel::oneshot::channel();
                    sender
                        .send(Some(vec![PathBuf::from(path!("/other-project"))]))
                        .expect("path prompt receiver should be open");
                    receiver
                }));
            });
            window.dispatch_action(
                Box::new(wu_actions::OpenRemote {
                    from_existing_connection: true,
                    create_new_window: Some(false),
                }),
                cx,
            );
        })
        .unwrap();
    executor.run_until_parked();

    assert_eq!(
        cx.update(|cx| cx.windows().len()),
        1,
        "create_new_window: false should reuse the current window"
    );
    cx.simulate_prompt_answer("Cancel");
    executor.run_until_parked();
}

#[gpui::test]
async fn test_open_paths_action(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "aa": null,
                    "ab": null,
                },
                "b": {
                    "ba": null,
                    "bb": null,
                },
                "c": {
                    "ca": null,
                    "cb": null,
                },
                "d": {
                    "da": null,
                    "db": null,
                },
                "e": {
                    "ea": null,
                    "eb": null,
                }
            }),
        )
        .await;

    cx.update(|cx| {
        open_paths(
            &[
                PathBuf::from(path!("/root/a")),
                PathBuf::from(path!("/root/b")),
            ],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.read(|cx| cx.windows().len()), 1);

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/a"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.read(|cx| cx.windows().len()), 1);
    let multi_workspace_1 = cx
        .read(|cx| cx.windows()[0].downcast::<MultiWorkspace>())
        .unwrap();
    cx.run_until_parked();
    multi_workspace_1
        .update(cx, |multi_workspace, window, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                assert_eq!(workspace.worktrees(cx).count(), 2);
                assert!(workspace.left_dock().read(cx).is_open());
                assert!(
                    workspace
                        .active_pane()
                        .read(cx)
                        .focus_handle(cx)
                        .is_focused(window)
                );
            });
        })
        .unwrap();

    cx.update(|cx| {
        open_paths(
            &[
                PathBuf::from(path!("/root/c")),
                PathBuf::from(path!("/root/d")),
            ],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.read(|cx| cx.windows().len()), 2);
    cx.run_until_parked();
    let multi_workspace_2 = cx
        .read(|cx| cx.windows()[1].downcast::<MultiWorkspace>())
        .unwrap();
    multi_workspace_2
        .update(cx, |multi_workspace, _window, cx| {
            assert_eq!(multi_workspace.workspaces().count(), 1);
            let workspace = multi_workspace.workspace().read(cx);
            assert_eq!(
                workspace
                    .worktrees(cx)
                    .map(|w| w.read(cx).abs_path())
                    .collect::<Vec<_>>(),
                &[
                    Path::new(path!("/root/c")).into(),
                    Path::new(path!("/root/d")).into(),
                ]
            );
        })
        .unwrap();

    // Opening with -n (reuse_worktrees: false) still creates a new window.
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/e"))],
            app_state,
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            cx,
        )
    })
    .await
    .unwrap();
    cx.background_executor.run_until_parked();
    assert_eq!(cx.read(|cx| cx.windows().len()), 3);
}

#[gpui::test]
async fn test_open_add_new(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({"a": "hey", "b": "", "dir": {"c": "f"}}),
        )
        .await;

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/dir"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/a"))],
            app_state.clone(),
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::MatchSubdirectory,
                ..Default::default()
            },
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);

    // Opening a file inside the existing worktree with -n creates a new window.
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/dir/c"))],
            app_state.clone(),
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.update(|cx| cx.windows().len()), 2);

    // Opening a path NOT in any existing worktree with -n creates a new window.
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/b"))],
            app_state.clone(),
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.update(|cx| cx.windows().len()), 3);
}

#[gpui::test]
async fn test_open_file_in_many_spaces(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({"dir1": {"a": "b"}, "dir2": {"c": "d"}}),
        )
        .await;

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/dir1/a"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/dir2/c"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);

    // Opening an unrelated directory with default options creates a new window.
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/dir2"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.update(|cx| cx.windows().len()), 2);

    // Opening a directory already in a worktree with -n creates a new window.
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/dir2"))],
            app_state.clone(),
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.update(|cx| cx.windows().len()), 3);

    // Opening a directory NOT in any worktree with -n creates a new window.
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root"))],
            app_state.clone(),
            workspace::OpenOptions {
                workspace_matching: workspace::WorkspaceMatching::None,
                ..Default::default()
            },
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.update(|cx| cx.windows().len()), 4);
}

#[gpui::test]
async fn test_window_edit_state_restoring_disabled(cx: &mut TestAppContext) {
    let executor = cx.executor();
    let app_state = init_test(cx);

    cx.update(|cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings
                    .session
                    .get_or_insert_default()
                    .restore_unsaved_buffers = Some(false)
            });
        });
    });

    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/root"), json!({"a": "hey"}))
        .await;

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/a"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);

    // When opening the workspace, the window is not in a edited state.
    let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

    let window_is_edited = |window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext| {
        cx.update(|cx| window.read(cx).unwrap().workspace().read(cx).is_edited())
    };
    let pane = window
        .read_with(cx, |multi_workspace, cx| {
            multi_workspace.workspace().read(cx).active_pane().clone()
        })
        .unwrap();
    let editor = window
        .read_with(cx, |multi_workspace, cx| {
            multi_workspace
                .workspace()
                .read(cx)
                .active_item(cx)
                .unwrap()
                .downcast::<Editor>()
                .unwrap()
        })
        .unwrap();

    assert!(!window_is_edited(window, cx));

    // Editing a buffer marks the window as edited.
    window
        .update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| editor.insert("EDIT", window, cx));
        })
        .unwrap();

    assert!(window_is_edited(window, cx));

    // Undoing the edit restores the window's edited state.
    window
        .update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.undo(&Default::default(), window, cx)
            });
        })
        .unwrap();
    assert!(!window_is_edited(window, cx));

    // Redoing the edit marks the window as edited again.
    window
        .update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.redo(&Default::default(), window, cx)
            });
        })
        .unwrap();
    assert!(window_is_edited(window, cx));
    let weak = editor.downgrade();

    // Closing the item restores the window's edited state.
    let close = window
        .update(cx, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                drop(editor);
                pane.close_active_item(&Default::default(), window, cx)
            })
        })
        .unwrap();
    executor.run_until_parked();

    cx.simulate_prompt_answer("Don't Save");
    close.await.unwrap();

    // Advance the clock to ensure that the item has been serialized and dropped from the queue
    cx.executor().advance_clock(Duration::from_secs(1));

    weak.assert_released();
    assert!(!window_is_edited(window, cx));
    // Opening the buffer again doesn't impact the window's edited state.
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/a"))],
            app_state,
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    executor.run_until_parked();

    window
        .update(cx, |multi_workspace, _, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                let editor = workspace
                    .active_item(cx)
                    .unwrap()
                    .downcast::<Editor>()
                    .unwrap();

                editor.update(cx, |editor, cx| {
                    assert_eq!(editor.text(cx), "hey");
                });
            });
        })
        .unwrap();

    let editor = window
        .read_with(cx, |multi_workspace, cx| {
            multi_workspace
                .workspace()
                .read(cx)
                .active_item(cx)
                .unwrap()
                .downcast::<Editor>()
                .unwrap()
        })
        .unwrap();
    assert!(!window_is_edited(window, cx));

    // Editing the buffer marks the window as edited.
    window
        .update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| editor.insert("EDIT", window, cx));
        })
        .unwrap();
    executor.run_until_parked();
    assert!(window_is_edited(window, cx));

    // Ensure closing the window via the mouse gets preempted due to the
    // buffer having unsaved changes.
    assert!(!VisualTestContext::from_window(window.into(), cx).simulate_close());
    executor.run_until_parked();
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);

    // The window is successfully closed after the user dismisses the prompt.
    cx.simulate_prompt_answer("Don't Save");
    executor.run_until_parked();
    assert_eq!(cx.update(|cx| cx.windows().len()), 0);
}

#[ignore = "This test has timing issues across platforms."]
#[gpui::test]
async fn test_window_edit_state_restoring_enabled(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/root"), json!({"a": "hey"}))
        .await;

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/a"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();

    assert_eq!(cx.update(|cx| cx.windows().len()), 1);

    // When opening the workspace, the window is not in a edited state.
    let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());

    let window_is_edited = |window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext| {
        cx.update(|cx| window.read(cx).unwrap().workspace().read(cx).is_edited())
    };
    let workspace_database_id = |window: WindowHandle<MultiWorkspace>, cx: &mut TestAppContext| {
        cx.update(|cx| window.read(cx).unwrap().workspace().read(cx).database_id())
    };

    let editor = window
        .read_with(cx, |multi_workspace, cx| {
            multi_workspace
                .workspace()
                .read(cx)
                .active_item(cx)
                .unwrap()
                .downcast::<Editor>()
                .unwrap()
        })
        .unwrap();

    assert!(!window_is_edited(window, cx));
    let initial_database_id = workspace_database_id(window, cx);
    assert!(
        initial_database_id.is_some(),
        "a restored workspace must have a stable database id"
    );

    // Editing a buffer marks the window as edited.
    window
        .update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| editor.insert("EDIT", window, cx));
        })
        .unwrap();
    cx.run_until_parked();

    assert!(window_is_edited(window, cx));

    // Advance the clock to make sure the workspace is serialized
    cx.executor().advance_clock(Duration::from_secs(1));

    // When closing the window, no prompt shows up and the window is closed.
    // buffer having unsaved changes.
    assert!(!VisualTestContext::from_window(window.into(), cx).simulate_close());
    cx.run_until_parked();
    assert_eq!(cx.update(|cx| cx.windows().len()), 0);

    // When we now reopen the window, the edited state and the edited buffer are back
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/a"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();

    assert_eq!(cx.update(|cx| cx.windows().len()), 1);
    assert!(cx.update(|cx| cx.active_window().is_some()));

    cx.run_until_parked();

    // When opening the workspace, the window is not in a edited state.
    let window = cx.update(|cx| {
        cx.active_window()
            .unwrap()
            .downcast::<MultiWorkspace>()
            .unwrap()
    });
    assert!(window_is_edited(window, cx));
    assert_eq!(
        workspace_database_id(window, cx),
        initial_database_id,
        "the workspace must keep the same database id across a close/reopen cycle"
    );

    window
        .update(cx, |multi_workspace, _, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                let editor = workspace
                    .active_item(cx)
                    .unwrap()
                    .downcast::<editor::Editor>()
                    .unwrap();
                editor.update(cx, |editor, cx| {
                    assert_eq!(editor.text(cx), "EDIThey");
                    assert!(editor.is_dirty(cx));
                });
            });
        })
        .unwrap();
}

#[gpui::test]
async fn plain_editor_installs_only_core_toolbar_items(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        open_new(
            Default::default(),
            app_state,
            cx,
            |workspace, window, cx| Editor::new_file(workspace, &Default::default(), window, cx),
        )
    })
    .await
    .unwrap();
    cx.run_until_parked();

    let window = cx
        .windows()
        .first()
        .unwrap()
        .downcast::<MultiWorkspace>()
        .unwrap();
    window
        .update(cx, |multi_workspace, _, cx| {
            let workspace = multi_workspace.workspace().read(cx);
            let toolbar = workspace.active_pane().read(cx).toolbar().read(cx);
            assert!(toolbar.item_count() <= 4);
            let status = workspace.status_bar().read(cx);
            assert_eq!(
                [
                    status.position_of_item::<language_tools::lsp_button::LspButton>(),
                    status.position_of_item::<diagnostics::items::DiagnosticIndicator>(),
                    status.position_of_item::<workspace::active_file_name::ActiveFileName>(),
                    status.position_of_item::<git_ui::GitBlameStatus>(),
                    status.position_of_item::<activity_indicator::ActivityIndicator>(),
                    status.position_of_item::<encoding_selector::ActiveBufferEncoding>(),
                    status.position_of_item::<language_selector::ActiveBufferLanguage>(),
                    status.position_of_item::<toolchain_selector::ActiveToolchain>(),
                    status.position_of_item::<line_ending_selector::LineEndingIndicator>(),
                    status.position_of_item::<go_to_line::cursor_position::CursorPosition>(),
                    status.position_of_item::<image_viewer::ImageInfo>(),
                ],
                [
                    Some(1),
                    Some(2),
                    Some(3),
                    Some(4),
                    Some(5),
                    Some(8),
                    Some(9),
                    Some(10),
                    Some(11),
                    Some(12),
                    Some(13)
                ]
            );
            assert!(toolbar.item_of_type::<search::BufferSearchBar>().is_some());
            assert!(
                toolbar
                    .item_of_type::<git_ui::project_diff::ProjectDiffToolbar>()
                    .is_none()
            );
            assert!(
                toolbar
                    .item_of_type::<image_viewer::ImageViewToolbarControls>()
                    .is_none()
            );
            assert!(
                toolbar
                    .item_of_type::<language_tools::lsp_log_view::LspLogToolbarItemView>()
                    .is_none()
            );
        })
        .unwrap();
    cx.dispatch_action(
        window.into(),
        language_tools::lsp_log_view::OpenLanguageServerLogs,
    );
    cx.run_until_parked();
    window
        .update(cx, |multi_workspace, _, cx| {
            let workspace = multi_workspace.workspace().read(cx);
            let log_pane = workspace
                .panes()
                .iter()
                .find(|pane| {
                    pane.read(cx)
                        .active_item()
                        .is_some_and(|item| item.downcast::<language_tools::LspLogView>().is_some())
                })
                .expect("language server log pane");
            assert!(
                log_pane
                    .read(cx)
                    .toolbar()
                    .read(cx)
                    .item_of_type::<language_tools::lsp_log_view::LspLogToolbarItemView>()
                    .is_some()
            );
        })
        .unwrap();
}

#[gpui::test]
async fn panel_contribution_can_be_reloaded_in_an_existing_workspace(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        open_new(
            Default::default(),
            app_state,
            cx,
            |workspace, window, cx| Editor::new_file(workspace, &Default::default(), window, cx),
        )
    })
    .await
    .unwrap();
    cx.run_until_parked();
    let window = cx
        .windows()
        .first()
        .unwrap()
        .downcast::<MultiWorkspace>()
        .unwrap();
    let has_panel = |cx: &mut TestAppContext| {
        window
            .update(cx, |multi_workspace, _, cx| {
                multi_workspace
                    .workspace()
                    .read(cx)
                    .panel::<ProjectPanel>(cx)
                    .is_some()
            })
            .unwrap()
    };
    assert!(has_panel(cx));
    let registry = cx.update(wu_kernel::init);
    let plugin_id = wu_kernel::PluginId::new_static("wu.project_panel.panels");
    cx.update(|cx| registry.deactivate_plugin(&plugin_id, cx))
        .unwrap();
    cx.run_until_parked();
    cx.refresh().unwrap();
    assert!(!has_panel(cx));
    cx.update(|cx| registry.activate_plugin(&plugin_id, cx))
        .unwrap();
    cx.run_until_parked();
    assert!(has_panel(cx));
    cx.refresh().unwrap();
}

#[gpui::test]
async fn test_new_empty_workspace(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        open_new(
            Default::default(),
            app_state.clone(),
            cx,
            |workspace, window, cx| Editor::new_file(workspace, &Default::default(), window, cx),
        )
    })
    .await
    .unwrap();
    cx.run_until_parked();

    let multi_workspace = cx
        .update(|cx| cx.windows().first().unwrap().downcast::<MultiWorkspace>())
        .unwrap();

    let editor = multi_workspace
        .update(cx, |multi_workspace, _, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                let editor = workspace
                    .active_item(cx)
                    .unwrap()
                    .downcast::<editor::Editor>()
                    .unwrap();
                editor.update(cx, |editor, cx| {
                    assert!(editor.text(cx).is_empty());
                    assert!(!editor.is_dirty(cx));
                });

                editor
            })
        })
        .unwrap();

    let save_task = multi_workspace
        .update(cx, |multi_workspace, window, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
        })
        .unwrap();
    app_state.fs.create_dir(Path::new("/root")).await.unwrap();
    cx.background_executor.run_until_parked();
    cx.simulate_new_path_selection(|_| Some(PathBuf::from("/root/the-new-name")));
    save_task.await.unwrap();
    multi_workspace
        .update(cx, |_, _, cx| {
            editor.update(cx, |editor, cx| {
                assert!(!editor.is_dirty(cx));
                assert_eq!(editor.title(cx), "the-new-name");
            });
        })
        .unwrap();
}

#[gpui::test]
async fn test_open_entry(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "file1": "contents 1",
                    "file2": "contents 2",
                    "file3": "contents 3",
                },
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    let entries = cx.read(|cx| workspace.file_project_paths(cx));
    let file1 = entries[0].clone();
    let file2 = entries[1].clone();
    let file3 = entries[2].clone();

    // Open the first entry
    let entry_1 = window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |w, cx| {
                w.open_path(file1.clone(), None, true, window, cx)
            })
        })
        .unwrap()
        .await
        .unwrap();
    cx.read(|cx| {
        let pane = workspace.read(cx).active_pane().read(cx);
        assert_eq!(
            pane.active_item().unwrap().project_path(cx),
            Some(file1.clone())
        );
        assert_eq!(pane.items_len(), 1);
    });

    // Open the second entry
    window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |w, cx| {
                w.open_path(file2.clone(), None, true, window, cx)
            })
        })
        .unwrap()
        .await
        .unwrap();
    cx.read(|cx| {
        let pane = workspace.read(cx).active_pane().read(cx);
        assert_eq!(
            pane.active_item().unwrap().project_path(cx),
            Some(file2.clone())
        );
        assert_eq!(pane.items_len(), 2);
    });

    // Open the first entry again. The existing pane item is activated.
    let entry_1b = window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |w, cx| {
                w.open_path(file1.clone(), None, true, window, cx)
            })
        })
        .unwrap()
        .await
        .unwrap();
    assert_eq!(entry_1.item_id(), entry_1b.item_id());

    cx.read(|cx| {
        let pane = workspace.read(cx).active_pane().read(cx);
        assert_eq!(
            pane.active_item().unwrap().project_path(cx),
            Some(file1.clone())
        );
        assert_eq!(pane.items_len(), 2);
    });

    // Split the pane with the first entry, then open the second entry again.
    window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |w, cx| {
                w.split_and_clone(w.active_pane().clone(), SplitDirection::Right, window, cx)
            })
        })
        .unwrap()
        .await
        .unwrap();
    window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |w, cx| {
                w.open_path(file2.clone(), None, true, window, cx)
            })
        })
        .unwrap()
        .await
        .unwrap();

    cx.read(|cx| {
        assert_eq!(
            workspace
                .read(cx)
                .active_pane()
                .read(cx)
                .active_item()
                .unwrap()
                .project_path(cx),
            Some(file2.clone())
        );
    });

    // Open the third entry twice concurrently. Only one pane item is added.
    let (t1, t2) = window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |w, cx| {
                (
                    w.open_path(file3.clone(), None, true, window, cx),
                    w.open_path(file3.clone(), None, true, window, cx),
                )
            })
        })
        .unwrap();
    t1.await.unwrap();
    t2.await.unwrap();
    cx.read(|cx| {
        let pane = workspace.read(cx).active_pane().read(cx);
        assert_eq!(
            pane.active_item().unwrap().project_path(cx),
            Some(file3.clone())
        );
        let pane_entries = pane
            .items()
            .map(|i| i.project_path(cx).unwrap())
            .collect::<Vec<_>>();
        assert_eq!(pane_entries, &[file1, file2, file3]);
    });
}

#[gpui::test]
async fn test_open_paths(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/"),
            json!({
                "dir1": {
                    "a.txt": ""
                },
                "dir2": {
                    "b.txt": ""
                },
                "dir3": {
                    "c.txt": ""
                },
                "d.txt": ""
            }),
        )
        .await;

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/dir1/"))],
            app_state,
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    cx.run_until_parked();
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);
    let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    #[track_caller]
    fn assert_project_panel_selection(
        workspace: &Workspace,
        expected_worktree_path: &Path,
        expected_entry_path: &RelPath,
        cx: &App,
    ) {
        let project_panel = [
            workspace.left_dock().read(cx).panel::<ProjectPanel>(),
            workspace.right_dock().read(cx).panel::<ProjectPanel>(),
            workspace.bottom_dock().read(cx).panel::<ProjectPanel>(),
        ]
        .into_iter()
        .find_map(std::convert::identity)
        .expect("found no project panels")
        .read(cx);
        let (selected_worktree, selected_entry) = project_panel
            .selected_entry(cx)
            .expect("project panel should have a selected entry");
        assert_eq!(
            selected_worktree.abs_path().as_ref(),
            expected_worktree_path,
            "Unexpected project panel selected worktree path"
        );
        assert_eq!(
            selected_entry.path.as_ref(),
            expected_entry_path,
            "Unexpected project panel selected entry path"
        );
    }

    // Open a file within an existing worktree.
    window
        .update(cx, |multi_workspace, window, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                workspace.open_paths(
                    vec![path!("/dir1/a.txt").into()],
                    OpenOptions {
                        visible: Some(OpenVisible::All),
                        ..Default::default()
                    },
                    None,
                    window,
                    cx,
                )
            })
        })
        .unwrap()
        .await;
    cx.run_until_parked();
    cx.read(|cx| {
        let workspace = workspace.read(cx);
        assert_project_panel_selection(workspace, Path::new(path!("/dir1")), rel_path("a.txt"), cx);
        assert_eq!(
            workspace
                .active_pane()
                .read(cx)
                .active_item()
                .unwrap()
                .act_as::<Editor>(cx)
                .unwrap()
                .read(cx)
                .title(cx),
            "a.txt"
        );
    });

    // Open a file outside of any existing worktree.
    window
        .update(cx, |multi_workspace, window, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                workspace.open_paths(
                    vec![path!("/dir2/b.txt").into()],
                    OpenOptions {
                        visible: Some(OpenVisible::All),
                        ..Default::default()
                    },
                    None,
                    window,
                    cx,
                )
            })
        })
        .unwrap()
        .await;
    cx.run_until_parked();
    cx.read(|cx| {
        let workspace = workspace.read(cx);
        assert_project_panel_selection(
            workspace,
            Path::new(path!("/dir2/b.txt")),
            rel_path(""),
            cx,
        );
        let worktree_roots = workspace
            .worktrees(cx)
            .map(|w| w.read(cx).as_local().unwrap().abs_path().as_ref())
            .collect::<HashSet<_>>();
        assert_eq!(
            worktree_roots,
            vec![path!("/dir1"), path!("/dir2/b.txt")]
                .into_iter()
                .map(Path::new)
                .collect(),
        );
        assert_eq!(
            workspace
                .active_pane()
                .read(cx)
                .active_item()
                .unwrap()
                .act_as::<Editor>(cx)
                .unwrap()
                .read(cx)
                .title(cx),
            "b.txt"
        );
    });

    // Ensure opening a directory and one of its children only adds one worktree.
    window
        .update(cx, |multi_workspace, window, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                workspace.open_paths(
                    vec![path!("/dir3").into(), path!("/dir3/c.txt").into()],
                    OpenOptions {
                        visible: Some(OpenVisible::All),
                        ..Default::default()
                    },
                    None,
                    window,
                    cx,
                )
            })
        })
        .unwrap()
        .await;
    cx.run_until_parked();
    cx.read(|cx| {
        let workspace = workspace.read(cx);
        assert_project_panel_selection(workspace, Path::new(path!("/dir3")), rel_path("c.txt"), cx);
        let worktree_roots = workspace
            .worktrees(cx)
            .map(|w| w.read(cx).as_local().unwrap().abs_path().as_ref())
            .collect::<HashSet<_>>();
        assert_eq!(
            worktree_roots,
            vec![path!("/dir1"), path!("/dir2/b.txt"), path!("/dir3")]
                .into_iter()
                .map(Path::new)
                .collect(),
        );
        assert_eq!(
            workspace
                .active_pane()
                .read(cx)
                .active_item()
                .unwrap()
                .act_as::<Editor>(cx)
                .unwrap()
                .read(cx)
                .title(cx),
            "c.txt"
        );
    });

    // Ensure opening invisibly a file outside an existing worktree adds a new, invisible worktree.
    window
        .update(cx, |multi_workspace, window, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                workspace.open_paths(
                    vec![path!("/d.txt").into()],
                    OpenOptions {
                        visible: Some(OpenVisible::None),
                        ..Default::default()
                    },
                    None,
                    window,
                    cx,
                )
            })
        })
        .unwrap()
        .await;
    cx.run_until_parked();
    cx.read(|cx| {
        let workspace = workspace.read(cx);
        assert_project_panel_selection(workspace, Path::new(path!("/d.txt")), rel_path(""), cx);
        let worktree_roots = workspace
            .worktrees(cx)
            .map(|w| w.read(cx).as_local().unwrap().abs_path().as_ref())
            .collect::<HashSet<_>>();
        assert_eq!(
            worktree_roots,
            vec![
                path!("/dir1"),
                path!("/dir2/b.txt"),
                path!("/dir3"),
                path!("/d.txt")
            ]
            .into_iter()
            .map(Path::new)
            .collect(),
        );

        let visible_worktree_roots = workspace
            .visible_worktrees(cx)
            .map(|w| w.read(cx).as_local().unwrap().abs_path().as_ref())
            .collect::<HashSet<_>>();
        assert_eq!(
            visible_worktree_roots,
            vec![path!("/dir1"), path!("/dir2/b.txt"), path!("/dir3")]
                .into_iter()
                .map(Path::new)
                .collect(),
        );

        assert_eq!(
            workspace
                .active_pane()
                .read(cx)
                .active_item()
                .unwrap()
                .act_as::<Editor>(cx)
                .unwrap()
                .read(cx)
                .title(cx),
            "d.txt"
        );
    });
}

#[gpui::test]
async fn test_opening_excluded_paths(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |project_settings| {
                project_settings.project.worktree.file_scan_exclusions =
                    Some(SplicingVec::from(vec![
                        "excluded_dir".to_string(),
                        "**/.git".to_string(),
                    ]));
            });
        });
    });
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                ".gitignore": "ignored_dir\n",
                ".git": {
                    "HEAD": "ref: refs/heads/main",
                },
                "regular_dir": {
                    "file": "regular file contents",
                },
                "ignored_dir": {
                    "ignored_subdir": {
                        "file": "ignored subfile contents",
                    },
                    "file": "ignored file contents",
                },
                "excluded_dir": {
                    "file": "excluded file contents",
                    "ignored_subdir": {
                        "file": "ignored subfile contents",
                    },
                },
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
    let window = cx.add_window({
        let project = project.clone();
        |window, cx| MultiWorkspace::test_new(project, window, cx)
    });
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    let initial_entries = cx.read(|cx| workspace.file_project_paths(cx));
    let paths_to_open = [
        PathBuf::from(path!("/root/excluded_dir/file")),
        PathBuf::from(path!("/root/.git/HEAD")),
        PathBuf::from(path!("/root/excluded_dir/ignored_subdir")),
    ];
    let workspace::OpenResult {
        window: opened_workspace,
        opened_items: new_items,
        ..
    } = cx
        .update(|cx| {
            workspace::open_paths(
                &paths_to_open,
                app_state,
                workspace::OpenOptions::default(),
                cx,
            )
        })
        .await
        .unwrap();

    assert_eq!(
        opened_workspace
            .read_with(cx, |mw, _| mw.workspace().entity_id())
            .unwrap(),
        workspace.entity_id(),
        "Excluded files in subfolders of a workspace root should be opened in the workspace"
    );
    let mut opened_paths = cx.read(|cx| {
        assert_eq!(
            new_items.len(),
            paths_to_open.len(),
            "Expect to get the same number of opened items as submitted paths to open"
        );
        new_items
            .iter()
            .zip(paths_to_open.iter())
            .map(|(i, path)| {
                match i {
                    Some(Ok(i)) => Some(i.project_path(cx).map(|p| p.path)),
                    Some(Err(e)) => panic!("Excluded file {path:?} failed to open: {e:?}"),
                    None => None,
                }
                .flatten()
            })
            .collect::<Vec<_>>()
    });
    opened_paths.sort();
    assert_eq!(
        opened_paths,
        vec![
            None,
            Some(rel_path(".git/HEAD").into()),
            Some(rel_path("excluded_dir/file").into()),
        ],
        "Excluded files should get opened, excluded dir should not get opened"
    );

    let entries = cx.read(|cx| workspace.file_project_paths(cx));
    assert_eq!(
        initial_entries, entries,
        "Workspace entries should not change after opening excluded files and directories paths"
    );

    cx.read(|cx| {
            let pane = workspace.read(cx).active_pane().read(cx);
            let mut opened_buffer_paths = pane
                .items()
                .map(|i| {
                    i.project_path(cx)
                        .expect("all excluded files that got open should have a path")
                        .path
                })
                .collect::<Vec<_>>();
            opened_buffer_paths.sort();
            assert_eq!(
                opened_buffer_paths,
                vec![rel_path(".git/HEAD").into(), rel_path("excluded_dir/file").into()],
                "Despite not being present in the worktrees, buffers for excluded files are opened and added to the pane"
            );
        });
}

#[gpui::test]
async fn test_save_conflicting_item(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/root"), json!({ "a.txt": "" }))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    // Open a file within an existing worktree.
    window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_paths(
                    vec![PathBuf::from(path!("/root/a.txt"))],
                    OpenOptions {
                        visible: Some(OpenVisible::All),
                        ..Default::default()
                    },
                    None,
                    window,
                    cx,
                )
            })
        })
        .unwrap()
        .await;
    let editor = cx.read(|cx| {
        let pane = workspace.read(cx).active_pane().read(cx);
        let item = pane.active_item().unwrap();
        item.downcast::<Editor>().unwrap()
    });

    window
        .update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| editor.handle_input("x", window, cx));
        })
        .unwrap();

    app_state
        .fs
        .as_fake()
        .insert_file(path!("/root/a.txt"), b"changed".to_vec())
        .await;

    cx.run_until_parked();
    cx.read(|cx| assert!(editor.is_dirty(cx)));
    cx.read(|cx| assert!(editor.has_conflict(cx)));

    let save_task = window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
        })
        .unwrap();
    cx.background_executor.run_until_parked();
    cx.simulate_prompt_answer("Overwrite");
    save_task.await.unwrap();
    window
        .update(cx, |_, _, cx| {
            editor.update(cx, |editor, cx| {
                assert!(!editor.is_dirty(cx));
                assert!(!editor.has_conflict(cx));
            });
        })
        .unwrap();
}

#[gpui::test]
async fn test_open_and_save_new_file(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .create_dir(Path::new(path!("/root")))
        .await
        .unwrap();

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    project.update(cx, |project, _| {
        project.languages().add(markdown_lang());
        project.languages().add(rust_lang());
    });
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let worktree = cx.read(|cx| workspace.read(cx).worktrees(cx).next().unwrap());

    // Create a new untitled buffer
    cx.dispatch_action(window.into(), NewFile);
    let editor = cx.read(|cx| {
        workspace
            .read(cx)
            .active_item(cx)
            .unwrap()
            .downcast::<Editor>()
            .unwrap()
    });

    window
        .update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(!editor.is_dirty(cx));
                assert_eq!(editor.title(cx), "untitled");
                assert!(Arc::ptr_eq(
                    &editor
                        .buffer()
                        .read(cx)
                        .language_at(MultiBufferOffset(0), cx)
                        .unwrap(),
                    &languages::PLAIN_TEXT
                ));
                editor.handle_input("hi", window, cx);
                assert!(editor.is_dirty(cx));
            });
        })
        .unwrap();

    // Save the buffer. This prompts for a filename.
    let save_task = window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
        })
        .unwrap();
    cx.background_executor.run_until_parked();
    cx.simulate_new_path_selection(|parent_dir| {
        assert_eq!(parent_dir, Path::new(path!("/root")));
        Some(parent_dir.join("the-new-name.rs"))
    });
    cx.read(|cx| {
        assert!(editor.is_dirty(cx));
        assert_eq!(editor.read(cx).title(cx), "hi");
    });

    // When the save completes, the buffer's title is updated and the language is assigned based
    // on the path.
    save_task.await.unwrap();
    window
        .update(cx, |_, _, cx| {
            editor.update(cx, |editor, cx| {
                assert!(!editor.is_dirty(cx));
                assert_eq!(editor.title(cx), "the-new-name.rs");
                assert_eq!(
                    editor
                        .buffer()
                        .read(cx)
                        .language_at(MultiBufferOffset(0), cx)
                        .unwrap()
                        .name(),
                    "Rust"
                );
            });
        })
        .unwrap();

    // Edit the file and save it again. This time, there is no filename prompt.
    window
        .update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| {
                editor.handle_input(" there", window, cx);
                assert!(editor.is_dirty(cx));
            });
        })
        .unwrap();

    let save_task = window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
        })
        .unwrap();
    save_task.await.unwrap();

    assert!(!cx.did_prompt_for_new_path());
    window
        .update(cx, |_, _, cx| {
            editor.update(cx, |editor, cx| {
                assert!(!editor.is_dirty(cx));
                assert_eq!(editor.title(cx), "the-new-name.rs")
            });
        })
        .unwrap();

    // Open the same newly-created file in another pane item. The new editor should reuse
    // the same buffer.
    cx.dispatch_action(window.into(), NewFile);
    window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.split_and_clone(
                    workspace.active_pane().clone(),
                    SplitDirection::Right,
                    window,
                    cx,
                )
            })
        })
        .unwrap()
        .await
        .unwrap();
    window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.open_path(
                    (worktree.read(cx).id(), rel_path("the-new-name.rs")),
                    None,
                    true,
                    window,
                    cx,
                )
            })
        })
        .unwrap()
        .await
        .unwrap();
    let editor2 = cx.read(|cx| {
        workspace
            .read(cx)
            .active_item(cx)
            .unwrap()
            .downcast::<Editor>()
            .unwrap()
    });
    cx.read(|cx| {
        assert_eq!(
            editor2.read(cx).buffer().read(cx).as_singleton().unwrap(),
            editor.read(cx).buffer().read(cx).as_singleton().unwrap()
        );
    })
}

#[gpui::test]
async fn test_setting_language_when_saving_as_single_file_worktree(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state.fs.create_dir(Path::new("/root")).await.unwrap();

    let project = Project::test(app_state.fs.clone(), [], cx).await;
    project.update(cx, |project, _| {
        project.languages().add(language::rust_lang());
        project.languages().add(language::markdown_lang());
    });
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    // Create a new untitled buffer
    cx.dispatch_action(window.into(), NewFile);
    let editor = cx.read(|cx| {
        workspace
            .read(cx)
            .active_item(cx)
            .unwrap()
            .downcast::<Editor>()
            .unwrap()
    });
    window
        .update(cx, |_, window, cx| {
            editor.update(cx, |editor, cx| {
                assert!(Arc::ptr_eq(
                    &editor
                        .buffer()
                        .read(cx)
                        .language_at(MultiBufferOffset(0), cx)
                        .unwrap(),
                    &languages::PLAIN_TEXT
                ));
                editor.handle_input("hi", window, cx);
                assert!(editor.is_dirty(cx));
            });
        })
        .unwrap();

    // Save the buffer. This prompts for a filename.
    let save_task = window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.save_active_item(SaveIntent::Save, window, cx)
            })
        })
        .unwrap();
    cx.background_executor.run_until_parked();
    cx.simulate_new_path_selection(|_| Some(PathBuf::from("/root/the-new-name.rs")));
    save_task.await.unwrap();
    // The buffer is not dirty anymore and the language is assigned based on the path.
    window
        .update(cx, |_, _, cx| {
            editor.update(cx, |editor, cx| {
                assert!(!editor.is_dirty(cx));
                assert_eq!(
                    editor
                        .buffer()
                        .read(cx)
                        .language_at(MultiBufferOffset(0), cx)
                        .unwrap()
                        .name(),
                    "Rust"
                )
            });
        })
        .unwrap();
}

#[gpui::test]
async fn test_pane_actions(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "file1": "contents 1",
                    "file2": "contents 2",
                    "file3": "contents 3",
                },
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let cx = &mut VisualTestContext::from_window(*window, cx);

    let entries = cx.read(|cx| workspace.file_project_paths(cx));
    let file1 = entries[0].clone();

    let pane_1 = cx.read(|cx| workspace.read(cx).active_pane().clone());

    workspace
        .update_in(cx, |w, window, cx| {
            w.open_path(file1.clone(), None, true, window, cx)
        })
        .await
        .unwrap();

    let (editor_1, buffer) = workspace.update_in(cx, |_, window, cx| {
        pane_1.update(cx, |pane_1, cx| {
            let editor = pane_1.active_item().unwrap().downcast::<Editor>().unwrap();
            assert_eq!(editor.read(cx).active_project_path(cx), Some(file1.clone()));
            let buffer = editor.update(cx, |editor, cx| {
                editor.insert("dirt", window, cx);
                editor.buffer().downgrade()
            });
            (editor.downgrade(), buffer)
        })
    });

    cx.dispatch_action(pane::SplitRight::default());
    let editor_2 = cx.update(|_, cx| {
        let pane_2 = workspace.read(cx).active_pane().clone();
        assert_ne!(pane_1, pane_2);

        let pane2_item = pane_2.read(cx).active_item().unwrap();
        assert_eq!(pane2_item.project_path(cx), Some(file1.clone()));

        pane2_item.downcast::<Editor>().unwrap().downgrade()
    });
    cx.dispatch_action(workspace::CloseActiveItem {
        save_intent: None,
        close_pinned: false,
    });

    cx.background_executor.run_until_parked();
    workspace.read_with(cx, |workspace, _| {
        assert_eq!(workspace.panes().len(), 1);
        assert_eq!(workspace.active_pane(), &pane_1);
    });

    cx.dispatch_action(workspace::CloseActiveItem {
        save_intent: None,
        close_pinned: false,
    });
    cx.background_executor.run_until_parked();
    cx.simulate_prompt_answer("Don't Save");
    cx.background_executor.run_until_parked();

    workspace.read_with(cx, |workspace, cx| {
        assert_eq!(workspace.panes().len(), 1);
        assert!(workspace.active_item(cx).is_none());
    });

    cx.background_executor
        .advance_clock(SERIALIZATION_THROTTLE_TIME);
    cx.update(|_, _| {});
    editor_1.assert_released();
    editor_2.assert_released();
    buffer.assert_released();
}

#[gpui::test]
async fn test_editor_zoom_with_scroll_wheel(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/root"), json!({ "file.txt": "hello\nworld\n" }))
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let cx = &mut VisualTestContext::from_window(*window, cx);

    let mouse_position = point(px(600.), px(250.));

    let event_modifiers = {
        #[cfg(target_os = "macos")]
        {
            Modifiers {
                platform: true,
                ..Modifiers::default()
            }
        }

        #[cfg(not(target_os = "macos"))]
        {
            Modifiers {
                control: true,
                ..Modifiers::default()
            }
        }
    };

    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.open_abs_path(
                PathBuf::from(path!("/root/file.txt")),
                OpenOptions::default(),
                window,
                cx,
            )
        })
        .await
        .unwrap()
        .downcast::<Editor>()
        .unwrap();

    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });

    // mouse_wheel_zoom is disabled by default — zoom should not work.
    let initial_font_size =
        cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

    cx.simulate_event(gpui::ScrollWheelEvent {
        position: mouse_position,
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(1.))),
        modifiers: event_modifiers,
        ..Default::default()
    });

    let font_size_after_disabled_zoom =
        cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

    assert_eq!(
        initial_font_size, font_size_after_disabled_zoom,
        "Editor buffer font-size should not change when mouse_wheel_zoom is disabled"
    );

    // Enable mouse_wheel_zoom and verify zoom works.
    cx.update(|_, cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.editor.mouse_wheel_zoom = Some(true);
            });
        });
    });

    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });

    cx.simulate_event(gpui::ScrollWheelEvent {
        position: mouse_position,
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(1.))),
        modifiers: event_modifiers,
        ..Default::default()
    });

    let increased_font_size =
        cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

    assert!(
        increased_font_size > initial_font_size,
        "Editor buffer font-size should have increased from scroll-zoom"
    );

    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });

    cx.simulate_event(gpui::ScrollWheelEvent {
        position: mouse_position,
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(-1.))),
        modifiers: event_modifiers,
        ..Default::default()
    });

    let decreased_font_size =
        cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

    assert!(
        decreased_font_size < increased_font_size,
        "Editor buffer font-size should have decreased from scroll-zoom"
    );

    // Disable mouse_wheel_zoom again and verify zoom stops working.
    cx.update(|_, cx| {
        SettingsStore::update_global(cx, |store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.editor.mouse_wheel_zoom = Some(false);
            });
        });
    });

    let font_size_before =
        cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

    cx.update(|window, cx| {
        window.draw(cx).clear(cx);
    });

    cx.simulate_event(gpui::ScrollWheelEvent {
        position: mouse_position,
        delta: gpui::ScrollDelta::Pixels(point(px(0.), px(1.))),
        modifiers: event_modifiers,
        ..Default::default()
    });

    let font_size_after =
        cx.update(|_, cx| ThemeSettings::get_global(cx).buffer_font_size(cx).as_f32());

    assert_eq!(
        font_size_before, font_size_after,
        "Editor buffer font-size should not change when mouse_wheel_zoom is re-disabled"
    );
}

#[gpui::test]
async fn test_navigation(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "file1": "contents 1\n".repeat(20),
                    "file2": "contents 2\n".repeat(20),
                    "file3": "contents 3\n".repeat(20),
                },
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let cx = &mut VisualTestContext::from_window(*window, cx);
    let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

    let entries = cx.read(|cx| workspace.file_project_paths(cx));
    let file1 = entries[0].clone();
    let file2 = entries[1].clone();
    let file3 = entries[2].clone();

    let editor1 = workspace
        .update_in(cx, |w, window, cx| {
            w.open_path(file1.clone(), None, true, window, cx)
        })
        .await
        .unwrap()
        .downcast::<Editor>()
        .unwrap();
    workspace.update_in(cx, |_, window, cx| {
        editor1.update(cx, |editor, cx| {
            editor.change_selections(Default::default(), window, cx, |s| {
                s.select_display_ranges([
                    DisplayPoint::new(DisplayRow(10), 0)..DisplayPoint::new(DisplayRow(10), 0)
                ])
            });
        });
    });

    let editor2 = workspace
        .update_in(cx, |w, window, cx| {
            w.open_path(file2.clone(), None, true, window, cx)
        })
        .await
        .unwrap()
        .downcast::<Editor>()
        .unwrap();
    let editor3 = workspace
        .update_in(cx, |w, window, cx| {
            w.open_path(file3.clone(), None, true, window, cx)
        })
        .await
        .unwrap()
        .downcast::<Editor>()
        .unwrap();

    workspace
        .update_in(cx, |_, window, cx| {
            editor3.update(cx, |editor, cx| {
                editor.change_selections(Default::default(), window, cx, |s| {
                    s.select_display_ranges([
                        DisplayPoint::new(DisplayRow(12), 0)..DisplayPoint::new(DisplayRow(12), 0)
                    ])
                });
                editor.newline(&Default::default(), window, cx);
                editor.newline(&Default::default(), window, cx);
                editor.move_down(&Default::default(), window, cx);
                editor.move_down(&Default::default(), window, cx);
                editor.save(
                    SaveOptions {
                        format: true,
                        force_format: false,
                        autosave: false,
                    },
                    project.clone(),
                    window,
                    cx,
                )
            })
        })
        .await
        .unwrap();
    workspace.update_in(cx, |_, window, cx| {
        editor3.update(cx, |editor, cx| {
            editor.set_scroll_position(point(0., 12.5), window, cx)
        });
    });
    assert_eq!(
        active_location(&workspace, cx),
        (file3.clone(), DisplayPoint::new(DisplayRow(16), 0), 12.5)
    );

    workspace
        .update_in(cx, |w, window, cx| {
            w.go_back(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file3.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
    );

    workspace
        .update_in(cx, |w, window, cx| {
            w.go_back(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file2.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
    );

    workspace
        .update_in(cx, |w, window, cx| {
            w.go_back(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file1.clone(), DisplayPoint::new(DisplayRow(10), 0), 0.)
    );

    workspace
        .update_in(cx, |w, window, cx| {
            w.go_back(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file1.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
    );

    // Go back one more time and ensure we don't navigate past the first item in the history.
    workspace
        .update_in(cx, |w, window, cx| {
            w.go_back(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file1.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
    );

    workspace
        .update_in(cx, |w, window, cx| {
            w.go_forward(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file1.clone(), DisplayPoint::new(DisplayRow(10), 0), 0.)
    );

    workspace
        .update_in(cx, |w, window, cx| {
            w.go_forward(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file2.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
    );

    // Go forward to an item that has been closed, ensuring it gets re-opened at the same
    // location.
    workspace
        .update_in(cx, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let editor3_id = editor3.entity_id();
                drop(editor3);
                pane.close_item_by_id(editor3_id, SaveIntent::Close, window, cx)
            })
        })
        .await
        .unwrap();
    workspace
        .update_in(cx, |w, window, cx| {
            w.go_forward(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file3.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
    );

    workspace
        .update_in(cx, |w, window, cx| {
            w.go_forward(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file3.clone(), DisplayPoint::new(DisplayRow(16), 0), 12.5)
    );

    workspace
        .update_in(cx, |w, window, cx| {
            w.go_back(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file3.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
    );

    // Go back to an item that has been closed and removed from disk
    workspace
        .update_in(cx, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                let editor2_id = editor2.entity_id();
                drop(editor2);
                pane.close_item_by_id(editor2_id, SaveIntent::Close, window, cx)
            })
        })
        .await
        .unwrap();
    app_state
        .fs
        .remove_file(Path::new(path!("/root/a/file2")), Default::default())
        .await
        .unwrap();
    cx.background_executor.run_until_parked();

    workspace
        .update_in(cx, |w, window, cx| {
            w.go_back(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file2.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
    );
    workspace
        .update_in(cx, |w, window, cx| {
            w.go_forward(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file3.clone(), DisplayPoint::new(DisplayRow(0), 0), 0.)
    );

    // Modify file to collapse multiple nav history entries into the same location.
    // Ensure we don't visit the same location twice when navigating.
    workspace.update_in(cx, |_, window, cx| {
        editor1.update(cx, |editor, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                s.select_display_ranges([
                    DisplayPoint::new(DisplayRow(15), 0)..DisplayPoint::new(DisplayRow(15), 0)
                ])
            })
        });
    });
    for _ in 0..5 {
        workspace.update_in(cx, |_, window, cx| {
            editor1.update(cx, |editor, cx| {
                editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                    s.select_display_ranges([
                        DisplayPoint::new(DisplayRow(3), 0)..DisplayPoint::new(DisplayRow(3), 0)
                    ])
                });
            });
        });

        workspace.update_in(cx, |_, window, cx| {
            editor1.update(cx, |editor, cx| {
                editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                    s.select_display_ranges([
                        DisplayPoint::new(DisplayRow(13), 0)..DisplayPoint::new(DisplayRow(13), 0)
                    ])
                });
            });
        });
    }
    workspace.update_in(cx, |_, window, cx| {
        editor1.update(cx, |editor, cx| {
            editor.transact(window, cx, |editor, window, cx| {
                editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                    s.select_display_ranges([
                        DisplayPoint::new(DisplayRow(2), 0)..DisplayPoint::new(DisplayRow(14), 0)
                    ])
                });
                editor.insert("", window, cx);
            })
        });
    });

    workspace.update_in(cx, |_, window, cx| {
        editor1.update(cx, |editor, cx| {
            editor.change_selections(SelectionEffects::no_scroll(), window, cx, |s| {
                s.select_display_ranges([
                    DisplayPoint::new(DisplayRow(1), 0)..DisplayPoint::new(DisplayRow(1), 0)
                ])
            })
        });
    });
    workspace
        .update_in(cx, |w, window, cx| {
            w.go_back(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file1.clone(), DisplayPoint::new(DisplayRow(2), 0), 0.)
    );
    workspace
        .update_in(cx, |w, window, cx| {
            w.go_back(w.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();
    assert_eq!(
        active_location(&workspace, cx),
        (file1.clone(), DisplayPoint::new(DisplayRow(3), 0), 0.)
    );

    fn active_location(
        workspace: &Entity<Workspace>,
        cx: &mut VisualTestContext,
    ) -> (ProjectPath, DisplayPoint, f64) {
        workspace.update(cx, |workspace, cx| {
            let item = workspace.active_item(cx).unwrap();
            let editor = item.downcast::<Editor>().unwrap();

            editor.update(cx, |editor_ref, cx| {
                let selections = editor_ref
                    .selections
                    .display_ranges(&editor_ref.display_snapshot(cx));
                let scroll_position = editor_ref.scroll_position(cx);

                (
                    editor_ref.active_project_path(cx).unwrap(),
                    selections[0].start,
                    scroll_position.y,
                )
            })
        })
    }
}

#[gpui::test]
async fn test_reopening_closed_items(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/root"),
            json!({
                "a": {
                    "file1": "",
                    "file2": "",
                    "file3": "",
                    "file4": "",
                },
            }),
        )
        .await;

    let project = Project::test(app_state.fs.clone(), [path!("/root").as_ref()], cx).await;
    project.update(cx, |project, _cx| project.languages().add(markdown_lang()));
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    let cx = &mut VisualTestContext::from_window(*window, cx);
    let pane = workspace.read_with(cx, |workspace, _| workspace.active_pane().clone());

    let entries = cx.read(|cx| workspace.file_project_paths(cx));
    let file1 = entries[0].clone();
    let file2 = entries[1].clone();
    let file3 = entries[2].clone();
    let file4 = entries[3].clone();

    let file1_item_id = workspace
        .update_in(cx, |w, window, cx| {
            w.open_path(file1.clone(), None, true, window, cx)
        })
        .await
        .unwrap()
        .item_id();
    let file2_item_id = workspace
        .update_in(cx, |w, window, cx| {
            w.open_path(file2.clone(), None, true, window, cx)
        })
        .await
        .unwrap()
        .item_id();
    let file3_item_id = workspace
        .update_in(cx, |w, window, cx| {
            w.open_path(file3.clone(), None, true, window, cx)
        })
        .await
        .unwrap()
        .item_id();
    let file4_item_id = workspace
        .update_in(cx, |w, window, cx| {
            w.open_path(file4.clone(), None, true, window, cx)
        })
        .await
        .unwrap()
        .item_id();
    assert_eq!(active_path(&workspace, cx), Some(file4.clone()));

    // Close all the pane items in some arbitrary order.
    workspace
        .update_in(cx, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.close_item_by_id(file1_item_id, SaveIntent::Close, window, cx)
            })
        })
        .await
        .unwrap();
    assert_eq!(active_path(&workspace, cx), Some(file4.clone()));

    workspace
        .update_in(cx, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.close_item_by_id(file4_item_id, SaveIntent::Close, window, cx)
            })
        })
        .await
        .unwrap();
    assert_eq!(active_path(&workspace, cx), Some(file3.clone()));

    workspace
        .update_in(cx, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.close_item_by_id(file2_item_id, SaveIntent::Close, window, cx)
            })
        })
        .await
        .unwrap();
    assert_eq!(active_path(&workspace, cx), Some(file3.clone()));
    workspace
        .update_in(cx, |_, window, cx| {
            pane.update(cx, |pane, cx| {
                pane.close_item_by_id(file3_item_id, SaveIntent::Close, window, cx)
            })
        })
        .await
        .unwrap();

    assert_eq!(active_path(&workspace, cx), None);

    // Reopen all the closed items, ensuring they are reopened in the same order
    // in which they were closed.
    workspace
        .update_in(cx, Workspace::reopen_closed_item)
        .await
        .unwrap();
    assert_eq!(active_path(&workspace, cx), Some(file3.clone()));

    workspace
        .update_in(cx, Workspace::reopen_closed_item)
        .await
        .unwrap();
    assert_eq!(active_path(&workspace, cx), Some(file2.clone()));

    workspace
        .update_in(cx, Workspace::reopen_closed_item)
        .await
        .unwrap();
    assert_eq!(active_path(&workspace, cx), Some(file4.clone()));

    workspace
        .update_in(cx, Workspace::reopen_closed_item)
        .await
        .unwrap();
    assert_eq!(active_path(&workspace, cx), Some(file1.clone()));

    // Reopening past the last closed item is a no-op.
    workspace
        .update_in(cx, Workspace::reopen_closed_item)
        .await
        .unwrap();
    assert_eq!(active_path(&workspace, cx), Some(file1.clone()));

    // Reopening closed items doesn't interfere with navigation history.
    // Verify we can navigate back through the history after reopening items.
    workspace
        .update_in(cx, |workspace, window, cx| {
            workspace.go_back(workspace.active_pane().downgrade(), window, cx)
        })
        .await
        .unwrap();

    // After go_back, we should be at a different file than file1
    let after_go_back = active_path(&workspace, cx);
    assert!(
        after_go_back.is_some() && after_go_back != Some(file1.clone()),
        "After go_back from file1, should be at a different file"
    );

    pane.read_with(cx, |pane, _| {
        assert!(pane.can_navigate_forward(), "Should be able to go forward");
    });

    fn active_path(workspace: &Entity<Workspace>, cx: &VisualTestContext) -> Option<ProjectPath> {
        workspace.read_with(cx, |workspace, cx| {
            let item = workspace.active_item(cx)?;
            item.project_path(cx)
        })
    }
}

fn init_keymap_test(cx: &mut TestAppContext) -> Arc<AppState> {
    cx.update(|cx| {
        let app_state = AppState::test(cx);

        theme_settings::init(theme::LoadThemes::JustBase, cx);
        workspace::init(app_state.clone(), cx);
        onboarding::init(cx);
        app_state
    })
}

actions!(test_only, [ActionA, ActionB]);

/// The actions the emacs keymap resolves for `keystroke` in `context`.
fn emacs_bindings_for(keystroke: &str, context: &str, cx: &mut TestAppContext) -> Vec<String> {
    cx.update(|cx| {
        let mut bindings = settings::KeymapFile::load_asset_allow_partial_failure(
            "keymaps/default-linux.json",
            cx,
        )
        .unwrap();
        for binding in &mut bindings {
            binding.set_meta(settings::KeybindSource::Default.meta());
        }
        let mut emacs_bindings =
            settings::KeymapFile::load_asset_allow_partial_failure("keymaps/linux/emacs.json", cx)
                .unwrap();
        for binding in &mut emacs_bindings {
            binding.set_meta(settings::KeybindSource::Base.meta());
        }
        bindings.extend(emacs_bindings);

        gpui::Keymap::new(bindings)
            .bindings_for_input(
                &[gpui::Keystroke::parse(keystroke).unwrap()],
                &[gpui::KeyContext::parse(context).unwrap()],
            )
            .0
            .iter()
            .map(|binding| binding.action().name().to_string())
            .collect()
    })
}

/// `editor::MoveDown` and `editor::MoveUp` propagate when the cursor doesn't move, which at the
/// ends of a buffer let `ctrl-n` and `ctrl-p` fall through to the default bindings and open a
/// new file / the file finder.
#[gpui::test]
fn test_emacs_cursor_keys_do_not_fall_back_to_default_bindings(cx: &mut TestAppContext) {
    init_keymap_test(cx);

    let ctrl_n = emacs_bindings_for("ctrl-n", "Workspace Editor", cx);
    assert!(
        ctrl_n.contains(&"editor::MoveDown".to_string()),
        "ctrl-n should still move down, got {ctrl_n:?}"
    );
    assert!(
        !ctrl_n.contains(&"workspace::NewFile".to_string()),
        "ctrl-n should not fall through to workspace::NewFile, got {ctrl_n:?}"
    );

    let ctrl_p = emacs_bindings_for("ctrl-p", "Workspace Editor", cx);
    assert!(
        ctrl_p.contains(&"editor::MoveUp".to_string()),
        "ctrl-p should still move up, got {ctrl_p:?}"
    );
    assert!(
        !ctrl_p.contains(&"file_finder::Toggle".to_string()),
        "ctrl-p should not fall through to file_finder::Toggle, got {ctrl_p:?}"
    );
}

/// The unbind above only targets `workspace::NewFile` / `file_finder::Toggle`, so the narrower
/// `ctrl-n` and `ctrl-p` bindings still win where they apply.
#[gpui::test]
fn test_emacs_cursor_keys_keep_narrower_bindings(cx: &mut TestAppContext) {
    init_keymap_test(cx);

    let completions = "Workspace Editor showing_completions";
    assert_eq!(
        emacs_bindings_for("ctrl-n", completions, cx).first(),
        Some(&"editor::ContextMenuNext".to_string())
    );
    assert_eq!(
        emacs_bindings_for("ctrl-p", completions, cx).first(),
        Some(&"editor::ContextMenuPrevious".to_string())
    );

    let selection_mode = "Workspace Editor selection_mode";
    assert_eq!(
        emacs_bindings_for("ctrl-n", selection_mode, cx).first(),
        Some(&"editor::SelectDown".to_string())
    );
    assert_eq!(
        emacs_bindings_for("ctrl-p", selection_mode, cx).first(),
        Some(&"editor::SelectUp".to_string())
    );
}

#[gpui::test]
async fn test_base_keymap(cx: &mut gpui::TestAppContext) {
    let executor = cx.executor();
    let app_state = init_keymap_test(cx);
    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    // From the Atom keymap
    use workspace::ActivatePreviousPane;
    // From the JetBrains keymap
    use workspace::ActivatePreviousItem;
    // From the VSCode keymap
    use debugger_ui::Start;

    app_state
        .fs
        .save(
            paths::settings_file(),
            &r#"{"base_keymap": "Atom"}"#.into(),
            Default::default(),
        )
        .await
        .unwrap();

    app_state
        .fs
        .save(
            "/keymap.json".as_ref(),
            &r#"[{"bindings": {"backspace": "test_only::ActionA"}}]"#.into(),
            Default::default(),
        )
        .await
        .unwrap();
    executor.run_until_parked();
    cx.update(|cx| {
        let (keymap_rx, keymap_watcher) = watch_config_file(
            &executor,
            app_state.fs.clone(),
            PathBuf::from("/keymap.json"),
        );
        watch_settings_files(app_state.fs.clone(), cx);
        handle_keymap_file_changes(keymap_rx, keymap_watcher, cx);
    });
    window
        .update(cx, |_, _, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.register_action(|_, _: &ActionA, _window, _cx| {});
                workspace.register_action(|_, _: &ActionB, _window, _cx| {});
                workspace.register_action(|_, _: &ActivatePreviousPane, _window, _cx| {});
                workspace.register_action(|_, _: &ActivatePreviousItem, _window, _cx| {});
                cx.notify();
            });
        })
        .unwrap();
    executor.run_until_parked();
    // Test loading the keymap base at all
    assert_key_bindings_for(
        window.into(),
        cx,
        vec![("backspace", &ActionA), ("k", &ActivatePreviousPane)],
        line!(),
    );

    // Test modifying the users keymap, while retaining the base keymap
    app_state
        .fs
        .save(
            "/keymap.json".as_ref(),
            &r#"[{"bindings": {"backspace": "test_only::ActionB"}}]"#.into(),
            Default::default(),
        )
        .await
        .unwrap();

    executor.run_until_parked();

    assert_key_bindings_for(
        window.into(),
        cx,
        vec![("backspace", &ActionB), ("k", &ActivatePreviousPane)],
        line!(),
    );

    // Test modifying the base, while retaining the users keymap
    app_state
        .fs
        .save(
            paths::settings_file(),
            &r#"{"base_keymap": "JetBrains"}"#.into(),
            Default::default(),
        )
        .await
        .unwrap();

    executor.run_until_parked();

    assert_key_bindings_for(
        window.into(),
        cx,
        vec![
            ("backspace", &ActionB),
            ("{", &ActivatePreviousItem::default()),
        ],
        line!(),
    );

    // Test the VSCode keymap overlay
    app_state
        .fs
        .save(
            paths::settings_file(),
            &r#"{"base_keymap": "VSCode"}"#.into(),
            Default::default(),
        )
        .await
        .unwrap();

    executor.run_until_parked();

    window
        .update(cx, |_, _, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.register_action(|_, _: &Start, _window, _cx| {});
                cx.notify();
            });
        })
        .unwrap();
    executor.run_until_parked();

    assert_key_bindings_for(
        window.into(),
        cx,
        vec![("backspace", &ActionB), ("f5", &Start)],
        line!(),
    );
}

#[gpui::test]
async fn test_disabled_keymap_binding(cx: &mut gpui::TestAppContext) {
    let executor = cx.executor();
    let app_state = init_keymap_test(cx);
    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();

    // From the Atom keymap
    use workspace::ActivatePreviousPane;
    // From the JetBrains keymap
    use diagnostics::Deploy;

    window
        .update(cx, |_, _, cx| {
            workspace.update(cx, |workspace, cx| {
                workspace.register_action(|_, _: &ActionA, _window, _cx| {});
                workspace.register_action(|_, _: &ActionB, _window, _cx| {});
                workspace.register_action(|_, _: &Deploy, _window, _cx| {});
                cx.notify();
            });
        })
        .unwrap();
    app_state
        .fs
        .save(
            paths::settings_file(),
            &r#"{"base_keymap": "Atom"}"#.into(),
            Default::default(),
        )
        .await
        .unwrap();
    app_state
        .fs
        .save(
            "/keymap.json".as_ref(),
            &r#"[{"bindings": {"backspace": "test_only::ActionA"}}]"#.into(),
            Default::default(),
        )
        .await
        .unwrap();

    cx.update(|cx| {
        let (keymap_rx, keymap_watcher) = watch_config_file(
            &executor,
            app_state.fs.clone(),
            PathBuf::from("/keymap.json"),
        );

        watch_settings_files(app_state.fs.clone(), cx);
        handle_keymap_file_changes(keymap_rx, keymap_watcher, cx);
    });

    cx.background_executor.run_until_parked();

    cx.background_executor.run_until_parked();
    // Test loading the keymap base at all
    assert_key_bindings_for(
        window.into(),
        cx,
        vec![("backspace", &ActionA), ("k", &ActivatePreviousPane)],
        line!(),
    );

    // Test disabling the key binding for the base keymap
    app_state
        .fs
        .save(
            "/keymap.json".as_ref(),
            &r#"[{"bindings": {"backspace": null}}]"#.into(),
            Default::default(),
        )
        .await
        .unwrap();

    cx.background_executor.run_until_parked();

    assert_key_bindings_for(
        window.into(),
        cx,
        vec![("k", &ActivatePreviousPane)],
        line!(),
    );

    // Test modifying the base, while retaining the users keymap
    app_state
        .fs
        .save(
            paths::settings_file(),
            &r#"{"base_keymap": "JetBrains"}"#.into(),
            Default::default(),
        )
        .await
        .unwrap();

    cx.background_executor.run_until_parked();

    assert_key_bindings_for(window.into(), cx, vec![("6", &Deploy)], line!());
}

#[gpui::test]
async fn test_generate_keymap_json_schema_for_registered_actions(cx: &mut gpui::TestAppContext) {
    init_keymap_test(cx);
    cx.update(|cx| {
        // Make sure it doesn't panic.
        KeymapFile::generate_json_schema_for_registered_actions(cx);
    });
}

/// Checks that action namespaces are the expected set. The purpose of this is to prevent typos
/// and let you know when introducing a new namespace.
#[gpui::test]
async fn test_action_namespaces(cx: &mut gpui::TestAppContext) {
    use itertools::Itertools;

    init_keymap_test(cx);
    cx.update(|cx| {
        let all_actions = cx.all_action_names();

        let mut actions_without_namespace = Vec::new();
        let all_namespaces = all_actions
            .iter()
            .filter_map(|action_name| {
                let namespace = action_name
                    .split("::")
                    .collect::<Vec<_>>()
                    .into_iter()
                    .rev()
                    .skip(1)
                    .rev()
                    .join("::");
                if namespace.is_empty() {
                    actions_without_namespace.push(*action_name);
                }
                if &namespace == "test_only" || &namespace == "stories" {
                    None
                } else {
                    Some(namespace)
                }
            })
            .sorted()
            .dedup()
            .collect::<Vec<_>>();
        assert_eq!(actions_without_namespace, Vec::<&str>::new());

        let expected_namespaces = vec![
            "action",
            "activity_indicator",
            "agent_chat",
            "app_menu",
            "auto_update",
            "branch_picker",
            "branches",
            "buffer_search",
            "call_hierarchy",
            "cli",
            "command_palette",
            "console",
            "debug_panel",
            "debugger",
            "dev",
            "diagnostics",
            "editor",
            "encoding_selector",
            "file_finder",
            "git",
            "git_graph",
            "git_onboarding",
            "git_panel",
            "git_picker",
            "go_to_line",
            "highlights_tree_view",
            "icon_theme_selector",
            "image_viewer",
            "keymap_editor",
            "keystroke_input",
            "language_selector",
            "welcome",
            "line_ending_selector",
            "kernel_inspector",
            "lsp_command_selector",
            "lsp_tool",
            "markdown",
            "menu",
            "new_process_modal",
            "onboarding",
            "outline",
            "outline_panel",
            "pane",
            "panel",
            "picker",
            "project_panel",
            "project_search",
            "project_symbols",
            "projects",
            "recent_projects",
            "remote_debug",
            "search",
            "search_panel",
            "settings_editor",
            "settings_profile_selector",
            "snippets",
            "stash_picker",
            "svg",
            "syntax_tree_view",
            "tab_switcher",
            "tabular_data",
            "task",
            "terminal",
            "terminal_panel",
            "text_finder",
            "theme",
            "theme_selector",
            "title_bar",
            "toast",
            "toolchain",
            "variable_list",
            "window",
            "workspace",
            "worktree_picker",
            "wu",
            "wu_actions",
        ];
        assert_eq!(
            all_namespaces,
            expected_namespaces
                .into_iter()
                .map(|namespace| namespace.to_string())
                .sorted()
                .collect::<Vec<_>>()
        );
    });
}

#[gpui::test]
fn test_bundled_settings_and_themes(cx: &mut App) {
    cx.text_system()
        .add_fonts(vec![
            Assets
                .load("fonts/jetbrains-mono/JetBrainsMono-Regular.ttf")
                .unwrap()
                .unwrap(),
            Assets
                .load("fonts/inter/Inter-Regular.ttf")
                .unwrap()
                .unwrap(),
        ])
        .unwrap();
    let themes = ThemeRegistry::default();
    settings::init(cx);
    theme_settings::init(theme::LoadThemes::JustBase, cx);

    let mut has_default_theme = false;
    for theme_name in themes.list().into_iter().map(|meta| meta.name) {
        let theme = themes.get(&theme_name).unwrap();
        assert_eq!(theme.name, theme_name);
        if theme.name.as_ref() == theme::DEFAULT_DARK_THEME {
            has_default_theme = true;
        }
    }
    assert!(has_default_theme);
}

#[gpui::test]
async fn test_bundled_files_editor(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(init);

    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let _window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

    cx.update(|cx| {
        cx.dispatch_action(&OpenDefaultSettings);
    });
    cx.run_until_parked();

    assert_eq!(cx.read(|cx| cx.windows().len()), 1);

    let multi_workspace = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
    let active_editor = multi_workspace
        .update(cx, |multi_workspace, _, cx| {
            multi_workspace
                .workspace()
                .update(cx, |workspace, cx| workspace.active_item_as::<Editor>(cx))
        })
        .unwrap();
    assert!(
        active_editor.is_some(),
        "Settings action should have opened an editor with the default file contents"
    );

    let active_editor = active_editor.unwrap();
    assert!(
        active_editor.read_with(cx, |editor, cx| editor.read_only(cx)),
        "Default settings should be readonly"
    );
    assert!(
        active_editor.read_with(cx, |editor, cx| editor.buffer().read(cx).read_only()),
        "The underlying buffer should also be readonly for the shipped default settings"
    );
}

#[gpui::test]
async fn test_bundled_files_reuse_existing_editor(cx: &mut TestAppContext) {
    let app_state = init_test(cx);
    cx.update(init);

    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let _window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));

    cx.update(|cx| {
        cx.dispatch_action(&OpenDefaultSettings);
    });
    cx.run_until_parked();

    let multi_workspace = cx.windows()[0].downcast::<MultiWorkspace>().unwrap();
    let first_item_id = multi_workspace
        .update(cx, |multi_workspace, _, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                workspace
                    .active_item(cx)
                    .expect("default settings should be open")
                    .item_id()
            })
        })
        .unwrap();

    cx.update(|cx| {
        cx.dispatch_action(&OpenDefaultSettings);
    });
    cx.run_until_parked();

    let (second_item_id, item_count) = multi_workspace
        .update(cx, |multi_workspace, _, cx| {
            multi_workspace.workspace().update(cx, |workspace, cx| {
                let pane = workspace.active_pane().read(cx);
                (
                    pane.active_item()
                        .expect("default settings should still be open")
                        .item_id(),
                    pane.items_len(),
                )
            })
        })
        .unwrap();

    assert_eq!(first_item_id, second_item_id);
    assert_eq!(item_count, 1);
}

#[gpui::test]
async fn test_bundled_languages(cx: &mut TestAppContext) {
    let fs = fs::FakeFs::new(cx.background_executor.clone());
    env_logger::builder().is_test(true).try_init().ok();
    let settings = cx.update(SettingsStore::test);
    cx.set_global(settings);
    let languages = LanguageRegistry::test(cx.executor());
    let languages = Arc::new(languages);
    let node_runtime = node_runtime::NodeRuntime::unavailable();
    cx.update(|cx| {
        languages::init(languages.clone(), fs, node_runtime, cx);
    });
    for name in languages.language_names() {
        languages
            .language_for_name(name.as_ref())
            .await
            .with_context(|| format!("language name {name}"))
            .unwrap();
    }
    cx.run_until_parked();
}

/// Projects opened while the debugger is off carry no debugger store, so every action, the
/// debugger's own included, has to cope with its absence instead of panicking.
#[gpui::test]
async fn test_every_action_runs_without_the_debugger(cx: &mut TestAppContext) {
    // These close the window or the app, which would leave no window for the actions after
    // them; none of them reach the debugger store.
    const CLOSING_ACTIONS: &[&str] = &[
        "wu::Quit",
        "workspace::CloseWindow",
        "workspace::CloseProject",
        "workspace::Restart",
    ];
    // The test platform can't reveal files, and the test themes lack the onboarding page's.
    const UNSUPPORTED_IN_TESTS: &[&str] = &["editor::RevealInFileManager", "wu::OpenOnboarding"];
    // New chats start the CLI agents installed on the machine, which run outside the test
    // scheduler.
    const STARTS_EXTERNAL_AGENTS: &str = "agent_chat::New";

    let app_state = init_test(cx);
    cx.update(|cx| project_debugger::init(false, cx));
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/root"), json!({ "main.rs": "fn main() {}\n" }))
        .await;
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/root/main.rs"))],
            app_state,
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    cx.run_until_parked();

    let window = cx.update(|cx| cx.windows()[0].downcast::<MultiWorkspace>().unwrap());
    let project = window
        .read_with(cx, |multi_workspace, cx| {
            multi_workspace.workspace().read(cx).project().clone()
        })
        .unwrap();
    assert!(project.read_with(cx, |project, _| project.dap_store().is_none()));

    let action_names = cx.update(|cx| cx.all_action_names().to_vec());
    let mut dispatched = 0;
    for action_name in action_names {
        if CLOSING_ACTIONS.contains(&action_name)
            || UNSUPPORTED_IN_TESTS.contains(&action_name)
            || action_name.starts_with(STARTS_EXTERNAL_AGENTS)
        {
            continue;
        }
        // Actions that need arguments can't be built without them.
        let Ok(action) = cx.update(|cx| cx.build_action(action_name, None)) else {
            continue;
        };
        eprintln!("dispatching {action_name}");
        window
            .update(cx, |_, window, cx| window.dispatch_action(action, cx))
            .unwrap_or_else(|error| {
                panic!("the window closed before dispatching {action_name}: {error}")
            });
        cx.run_until_parked();
        dispatched += 1;
    }
    assert!(
        dispatched > 100,
        "only {dispatched} actions were dispatched"
    );
}

pub(crate) fn init_test(cx: &mut TestAppContext) -> Arc<AppState> {
    init_test_with_state(cx, cx.update(AppState::test))
}

fn set_file_scan_depth(cx: &mut TestAppContext, depth: u32) {
    cx.update(|cx| {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.update_user_settings(cx, |settings| {
                settings.project.worktree.file_scan_depth = Some(depth);
            });
        });
    });
}

fn init_test_with_state(cx: &mut TestAppContext, mut app_state: Arc<AppState>) -> Arc<AppState> {
    cx.update(move |cx| {
        env_logger::builder().is_test(true).try_init().ok();

        let state = Arc::get_mut(&mut app_state).unwrap();
        state.build_window_options = build_window_options;
        app_state.languages.add(markdown_lang());

        gpui_tokio::init(cx);
        AppState::set_global(app_state.clone(), cx);
        theme_settings::init(theme::LoadThemes::JustBase, cx);
        workspace::init(app_state.clone(), cx);
        release_channel::init(Version::new(0, 0, 0), cx);
        command_palette::init(cx);
        editor::init(cx);
        git_ui::init(cx);
        project_panel::init(cx);
        outline_panel::init(cx);
        plugin_agent_claude::init(cx).unwrap();
        plugin_agent_codex::init(cx).unwrap();
        plugin_agent_opencode::init(cx).unwrap();
        plugin_agent_antigravity::init(cx).unwrap();
        agent_chat::init(None, cx);
        terminal_view::init(cx);
        image_viewer::init(cx);
        diagnostics::init(cx);
        debugger_tools::init(cx);
        language_tools::init(cx);
        onboarding::init(cx);
        encoding_selector::init(cx);
        language_selector::init(cx);
        toolchain_selector::init(cx);
        line_ending_selector::init(cx);
        go_to_line::init(cx);
        tasks_ui::init(cx);
        project_debugger::init(true, cx);
        debugger_ui::init(cx);
        initialize_workspace(app_state.clone(), cx);
        search::init(cx);
        lsp_locations::init(cx);
        app_state
    })
}

#[track_caller]
fn assert_key_bindings_for(
    window: AnyWindowHandle,
    cx: &TestAppContext,
    actions: Vec<(&'static str, &dyn Action)>,
    line: u32,
) {
    let available_actions = cx
        .update(|cx| window.update(cx, |_, window, cx| window.available_actions(cx)))
        .unwrap();
    for (key, action) in actions {
        let bindings = cx
            .update(|cx| window.update(cx, |_, window, _| window.bindings_for_action(action)))
            .unwrap();
        // assert that...
        assert!(
            available_actions.iter().any(|bound_action| {
                // actions match...
                bound_action.partial_eq(action)
            }),
            "On {} Failed to find {}",
            line,
            action.name(),
        );
        assert!(
            // and key strokes contain the given key
            bindings
                .into_iter()
                .any(|binding| binding.keystrokes().iter().any(|k| k.key() == key)),
            "On {} Failed to find {} with key binding {}",
            line,
            action.name(),
            key
        );
    }
}

#[gpui::test]
async fn test_opening_project_settings_when_excluded(cx: &mut gpui::TestAppContext) {
    // Use the proper initialization for runtime state
    let app_state = init_keymap_test(cx);

    eprintln!("Running test_opening_project_settings_when_excluded");

    // 1. Set up a project with some project settings
    let settings_init =
        r#"{ "UNIQUEVALUE": true, "git": { "inline_blame": { "enabled": false } } }"#;
    app_state
        .fs
        .as_fake()
        .insert_tree(
            Path::new("/root"),
            json!({
                ".zed": {
                    "settings.json": settings_init
                }
            }),
        )
        .await;

    eprintln!("Created project with .zed/settings.json containing UNIQUEVALUE");

    // 2. Create a project with the file system and load it
    let project = Project::test(app_state.fs.clone(), [Path::new("/root")], cx).await;

    // Save original settings content for comparison
    let original_settings = app_state
        .fs
        .load(Path::new("/root/.zed/settings.json"))
        .await
        .unwrap();

    let original_settings_str = original_settings.clone();

    // Verify settings exist on disk and have expected content
    eprintln!("Original settings content: {}", original_settings_str);
    assert!(
        original_settings_str.contains("UNIQUEVALUE"),
        "Test setup failed - settings file doesn't contain our marker"
    );

    // 3. Add .zed to file scan exclusions in user settings
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store.update_user_settings(cx, |worktree_settings| {
            worktree_settings.project.worktree.file_scan_exclusions =
                Some(SplicingVec::from(vec![".zed".to_string()]));
        });
    });

    eprintln!("Added .zed to file_scan_exclusions in settings");

    // 4. Run tasks to apply settings
    cx.background_executor.run_until_parked();

    // 5. Critical: Verify .zed is actually excluded from worktree
    let worktree = cx.update(|cx| project.read(cx).worktrees(cx).next().unwrap());

    let has_zed_entry =
        cx.update(|cx| worktree.read(cx).entry_for_path(rel_path(".zed")).is_some());

    eprintln!(
        "Is .zed directory visible in worktree after exclusion: {}",
        has_zed_entry
    );

    // This assertion verifies the test is set up correctly to show the bug
    // If .zed is not excluded, the test will fail here
    assert!(
        !has_zed_entry,
        "Test precondition failed: .zed directory should be excluded but was found in worktree"
    );

    // 6. Create workspace and trigger the actual function that causes the bug
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project.clone(), window, cx));
    let workspace = window
        .read_with(cx, |mw, _| mw.workspace().clone())
        .unwrap();
    window
        .update(cx, |_, window, cx| {
            workspace.update(cx, |workspace, cx| {
                // Call the exact function that contains the bug
                eprintln!("About to call open_project_settings_file");
                open_project_settings_file(workspace, &OpenProjectSettingsFile, window, cx);
            });
        })
        .unwrap();

    // 7. Run background tasks until completion
    cx.background_executor.run_until_parked();

    // 8. Verify file contents after calling function
    let new_content = app_state
        .fs
        .load(Path::new("/root/.zed/settings.json"))
        .await
        .unwrap();

    let new_content_str = new_content;
    eprintln!("New settings content: {}", new_content_str);

    // The bug causes the settings to be overwritten with empty settings
    // So if the unique value is no longer present, the bug has been reproduced
    let bug_exists = !new_content_str.contains("UNIQUEVALUE");
    eprintln!("Bug reproduced: {}", bug_exists);

    // This assertion should fail if the bug exists - showing the bug is real
    assert!(
        new_content_str.contains("UNIQUEVALUE"),
        "BUG FOUND: Project settings were overwritten when opening via command - original custom content was lost"
    );
}

#[gpui::test]
async fn test_invalid_global_tasks_file_shows_notification_on_startup(
    cx: &mut gpui::TestAppContext,
) {
    let app_state = init_test(cx);
    let tasks_file_path = paths::tasks_file().as_path();
    app_state
        .fs
        .create_dir(tasks_file_path.parent().unwrap())
        .await
        .unwrap();
    app_state
        .fs
        .save(
            tasks_file_path,
            &r#"[{ "label": "first" }] [{ "label": "trailing garbage" }]"#.into(),
            Default::default(),
        )
        .await
        .unwrap();

    let project = Project::test(app_state.fs.clone(), [], cx).await;
    let window = cx.add_window(|window, cx| MultiWorkspace::test_new(project, window, cx));
    cx.run_until_parked();

    let workspace = window
        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
        .unwrap();
    let notification_id = NotificationId::Named("invalid-global-tasks-file".into());
    let shown_notifications = workspace.read_with(cx, |workspace, _| {
        workspace
            .notification_ids()
            .into_iter()
            .filter(|id| *id == notification_id)
            .count()
    });
    assert_eq!(
        shown_notifications, 1,
        "invalid global tasks file at startup should show an app notification"
    );

    app_state
        .fs
        .save(
            tasks_file_path,
            &r#"[{ "label": "first", "command": "echo" }]"#.into(),
            Default::default(),
        )
        .await
        .unwrap();
    cx.run_until_parked();

    let shown_notifications = workspace.read_with(cx, |workspace, _| {
        workspace
            .notification_ids()
            .into_iter()
            .filter(|id| *id == notification_id)
            .count()
    });
    assert_eq!(
        shown_notifications, 0,
        "fixing the global tasks file should dismiss the notification"
    );
}

#[gpui::test]
async fn test_prefer_focused_window(cx: &mut gpui::TestAppContext) {
    let app_state = init_test(cx);
    let paths = [PathBuf::from(path!("/dir/document.txt"))];

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/dir"),
            json!({
                "document.txt": "Some of the documentation's content."
            }),
        )
        .await;

    let project_a = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
    let window_a = cx.add_window({
        let project = project_a.clone();
        |window, cx| MultiWorkspace::test_new(project, window, cx)
    });

    let project_b = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
    let window_b = cx.add_window({
        let project = project_b.clone();
        |window, cx| MultiWorkspace::test_new(project, window, cx)
    });

    let project_c = Project::test(app_state.fs.clone(), [path!("/dir").as_ref()], cx).await;
    let window_c = cx.add_window({
        let project = project_c.clone();
        |window, cx| MultiWorkspace::test_new(project, window, cx)
    });

    for window in [window_a, window_b, window_c] {
        let _ = cx.update_window(*window, |_, window, _| {
            window.activate_window();
        });

        cx.update(|cx| {
            let open_options = OpenOptions {
                wait: true,
                ..Default::default()
            };

            workspace::open_paths(&paths, app_state.clone(), open_options, cx)
        })
        .await
        .unwrap();

        cx.update_window(*window, |_, window, _| assert!(window.is_window_active()))
            .unwrap();

        let _ = window.read_with(cx, |multi_workspace, cx| {
            let pane = multi_workspace.workspace().read(cx).active_pane().read(cx);
            let project_path = pane.active_item().unwrap().project_path(cx).unwrap();

            assert_eq!(
                project_path.path.as_ref().as_std_path().to_str().unwrap(),
                path!("document.txt")
            )
        });
    }
}

#[gpui::test]
async fn test_open_paths_in_gitignored_dir_opens_new_workspace(cx: &mut TestAppContext) {
    let app_state = init_test(cx);

    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/project"),
            json!({
                ".git": {},
                ".gitignore": ".checkouts/\n",
                "src": {
                    "main.rs": "fn main() {}"
                },
                ".checkouts": {
                    "worktrees": {
                        "foo": {
                            "README.md": "hello"
                        }
                    }
                }
            }),
        )
        .await;

    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/project"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    cx.run_until_parked();
    assert_eq!(cx.update(|cx| cx.windows().len()), 1);

    // Opening a directory inside a gitignored folder must not be treated
    // as contained by the open project: its contents were never scanned,
    // and it may be an independent checkout (e.g. a git worktree kept in
    // an ignored directory). It should become its own workspace root
    // instead.
    cx.update(|cx| {
        open_paths(
            &[PathBuf::from(path!("/project/.checkouts/worktrees/foo"))],
            app_state.clone(),
            workspace::OpenOptions::default(),
            cx,
        )
    })
    .await
    .unwrap();
    cx.run_until_parked();

    let workspace_roots = cx.update(|cx| {
        cx.windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .flat_map(|window| {
                let mut roots = Vec::new();
                if let Ok(multi_workspace) = window.read(cx) {
                    for workspace in multi_workspace.workspaces() {
                        roots.push(
                            workspace
                                .read(cx)
                                .worktrees(cx)
                                .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
                                .collect::<Vec<_>>(),
                        );
                    }
                }
                roots
            })
            .collect::<Vec<_>>()
    });
    assert!(
        workspace_roots.contains(&vec![PathBuf::from(path!(
            "/project/.checkouts/worktrees/foo"
        ))]),
        "the gitignored directory should be the root of its own workspace, got {workspace_roots:?}"
    );
    assert!(
        workspace_roots.contains(&vec![PathBuf::from(path!("/project"))]),
        "the original project workspace should be unchanged, got {workspace_roots:?}"
    );
}

#[gpui::test]
async fn test_reload_restores_project_windows_and_tabs(cx: &mut TestAppContext) {
    use session::Session;

    let app_state = init_test(cx);
    cx.update(init);

    let first_dir = format!("reload-restore-{}", uuid::Uuid::new_v4());
    let second_dir = format!("reload-restore-{}", uuid::Uuid::new_v4());
    app_state
        .fs
        .as_fake()
        .insert_tree(
            path!("/"),
            json!({
                first_dir.clone(): {
                    "a.txt": "a",
                    "b.txt": "b"
                },
                second_dir.clone(): {
                    "c.txt": "c",
                    "d.txt": "d"
                }
            }),
        )
        .await;
    let mut first_dir = PathBuf::from(path!("/")).join(first_dir);
    let mut second_dir = PathBuf::from(path!("/")).join(second_dir);
    if second_dir < first_dir {
        std::mem::swap(&mut first_dir, &mut second_dir);
    }

    let session_id = cx.read(|cx| app_state.session.read(cx).id().to_owned());
    let first_window = open_test_project_window_with_tabs(
        &app_state,
        &first_dir,
        &[rel_path("a.txt"), rel_path("b.txt")],
        cx,
    )
    .await;
    let second_window = open_test_project_window_with_tabs(
        &app_state,
        &second_dir,
        &[rel_path("c.txt"), rel_path("d.txt")],
        cx,
    )
    .await;

    let restart = cx.expect_restart();
    cx.update(workspace::reload);
    let (restart_path, restart_arguments) = restart.await.expect("restart was not requested");
    assert_eq!(restart_path, None);
    assert!(restart_arguments.is_empty());

    let database = cx.update(|cx| workspace::WorkspaceDb::global(cx));
    let locations = workspace::last_session_workspace_locations(
        &database,
        &session_id,
        None,
        app_state.fs.as_ref(),
    )
    .await
    .expect("failed to read session workspaces");
    assert_eq!(locations.len(), 2);

    for window in [first_window, second_window] {
        window
            .update(cx, |_, window, _| window.remove_window())
            .expect("workspace window was closed");
    }
    cx.run_until_parked();

    cx.update(|cx| {
        app_state.session.update(cx, |app_session, _cx| {
            app_session
                .replace_session_for_test(Session::test_with_old_session(session_id.clone()));
        });
    });

    let mut async_cx = cx.to_async();
    crate::restore_or_create_workspace(app_state.clone(), &mut async_cx)
        .await
        .expect("failed to restore workspaces");
    cx.run_until_parked();

    let mut restored_tabs = cx.read(|cx| {
        cx.windows()
            .into_iter()
            .filter_map(|window| window.downcast::<MultiWorkspace>())
            .map(|window| {
                window
                    .read_with(cx, |multi_workspace, cx| {
                        let workspace = multi_workspace.workspace().read(cx);
                        let root_path = workspace
                            .root_paths(cx)
                            .into_iter()
                            .next()
                            .expect("restored project should have a root path")
                            .as_ref()
                            .to_path_buf();
                        let tab_paths = workspace
                            .active_pane()
                            .read(cx)
                            .items()
                            .map(|item| {
                                item.project_path(cx)
                                    .expect("restored tab should have a project path")
                                    .path
                            })
                            .collect::<Vec<_>>();
                        (root_path, tab_paths)
                    })
                    .expect("restored workspace window was closed")
            })
            .collect::<Vec<_>>()
    });
    restored_tabs.sort_by(|left, right| left.0.cmp(&right.0));

    assert_eq!(
        restored_tabs,
        vec![
            (
                first_dir,
                vec![rel_path("a.txt").into(), rel_path("b.txt").into()]
            ),
            (
                second_dir,
                vec![rel_path("c.txt").into(), rel_path("d.txt").into()]
            ),
        ]
    );
}

#[gpui::test]
async fn test_closing_a_window_releases_its_project_and_project_extensions(
    cx: &mut TestAppContext,
) {
    let app_state = init_test(cx);
    app_state
        .fs
        .as_fake()
        .insert_tree(path!("/release"), json!({ "a.txt": "a" }))
        .await;
    let window = open_test_project_window_with_tabs(
        &app_state,
        Path::new(path!("/release")),
        &[rel_path("a.txt")],
        cx,
    )
    .await;

    let (project_handle, extension_handles) = window
        .read_with(cx, |multi_workspace, cx| {
            let project = multi_workspace.workspace().read(cx).project().read(cx);
            let extension_handles = project
                .extensions()
                .entities()
                .map(gpui::AnyEntity::downgrade)
                .collect::<Vec<_>>();
            (
                multi_workspace.workspace().read(cx).project().downgrade(),
                extension_handles,
            )
        })
        .expect("workspace window is open");
    assert!(!extension_handles.is_empty());

    // The test platform remembers its active window, along with the focused editor's text
    // input handler, after the window is gone; a real platform window releases both.
    VisualTestContext::from_window(window.into(), cx).deactivate_window();
    window
        .update(cx, |_, window, _| window.remove_window())
        .expect("workspace window is open");
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_secs(2));
    cx.run_until_parked();
    cx.update(|_| {});

    project_handle.assert_released();
    for extension_handle in extension_handles {
        extension_handle.assert_released();
    }
}

async fn open_test_project_window_with_tabs(
    app_state: &Arc<AppState>,
    root_path: &Path,
    tab_paths: &[&RelPath],
    cx: &mut TestAppContext,
) -> WindowHandle<MultiWorkspace> {
    let workspace::OpenResult { window, .. } = cx
        .update(|cx| {
            Workspace::new_local(
                vec![root_path.into()],
                app_state.clone(),
                None,
                None,
                None,
                workspace::OpenMode::Activate,
                cx,
            )
        })
        .await
        .expect("failed to open project workspace");

    let workspace = window
        .read_with(cx, |multi_workspace, _| multi_workspace.workspace().clone())
        .expect("workspace window was closed");
    let worktree_id = workspace.read_with(cx, |workspace, cx| {
        workspace
            .project()
            .read(cx)
            .worktrees(cx)
            .next()
            .expect("project should have a worktree")
            .read(cx)
            .id()
    });

    for tab_path in tab_paths {
        window
            .update(cx, |_, window, cx| {
                workspace.update(cx, |workspace, cx| {
                    workspace.open_path((worktree_id, *tab_path), None, true, window, cx)
                })
            })
            .expect("workspace window was closed")
            .await
            .expect("failed to open project tab");
    }

    window
}
