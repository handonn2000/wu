pub mod agent_chat_settings;
mod agent_panel;
mod chat_panel;
mod chat_style;
mod chat_view;
mod commit_message;
mod model_picker;
mod notifications;
mod saved_chats;
mod session;
mod slash_commands;
mod usage_rings;

pub use agent_chat_settings::{AgentChatSettings, CommitMessageSettings};
pub use agent_panel::AgentPanel;
pub use agent_spi::AgentProfileId;
pub use chat_panel::ChatPanel;
pub use chat_view::ChatView;
pub use commit_message::{
    commit_message_agent_label, commit_message_menu, generate_commit_message,
};
pub use session::{
    JSON_FILE_STORAGE_ID, JSON_STORAGE_PLUGIN_ID, JsonFileSessionStorage,
    JsonFileSessionStoragePlugin, SQLEZ_STORAGE_ID, SQLEZ_STORAGE_PLUGIN_ID, SqlezSessionStorage,
    SqlezSessionStoragePlugin,
};

use std::{path::PathBuf, sync::Arc};

use command_palette_hooks::CommandPaletteFilter;
use futures::FutureExt as _;
use gpui::{
    App, Entity, PromptButton, PromptLevel, SharedString, Task, TaskExt as _, Window, WindowHandle,
    actions,
};
use i18n::t;
use language::LanguageRegistry;
use serde::Deserialize;
use settings::{Settings as _, SettingsStore};
use ui::ContextMenu;
use util::ResultExt as _;
use workspace::MultiWorkspace;
use wu_kernel::{EffectScope, KernelError, Plugin, PluginContext, PluginId, PluginManifest};

actions!(
    agent_chat,
    [
        /// Toggles focus on the agent panel.
        ToggleFocus,
        /// Starts a new Claude Code chat.
        #[action(deprecated = "Use agent_chat::NewAgentChat instead")]
        NewClaudeChat,
        /// Starts a new Codex chat.
        #[action(deprecated = "Use agent_chat::NewAgentChat instead")]
        NewCodexChat,
        /// Starts a new OpenCode chat.
        #[action(deprecated = "Use agent_chat::NewAgentChat instead")]
        NewOpencodeChat,
        /// Starts a new Antigravity chat.
        #[action(deprecated = "Use agent_chat::NewAgentChat instead")]
        NewAntigravityChat,
        /// Continues a chat started in Claude Code, Codex, OpenCode or Antigravity.
        ContinueSavedChat,
        /// Sends the message in the chat box.
        Send,
        /// Stops the agent's current turn.
        Stop,
        /// Answers the agent's question and moves to the next one, or submits on the last.
        SubmitAnswer,
        /// Highlights the previous command in the slash command menu.
        SelectPreviousCommand,
        /// Highlights the next command in the slash command menu.
        SelectNextCommand,
        /// Picks the highlighted command in the slash command menu.
        AcceptCommand,
        /// Closes the slash command menu.
        DismissCommands,
        /// Starts or stops dictation in the chat box.
        ToggleDictation,
        /// Renames the chat from its tab.
        RenameChat,
        /// Shows or hides the chat panel.
        ToggleChatPanel,
        /// Moves the chat out of its tab and into the chat panel.
        MoveChatToPanel,
        /// Moves a chat from the chat panel back into a tab.
        MoveChatToTab,
    ]
);

/// Starts a new chat with the specified agent profile.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, schemars::JsonSchema, gpui::Action)]
#[action(namespace = agent_chat)]
pub struct NewAgentChat {
    pub profile_id: AgentProfileId,
}

const AGENT_CHAT_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent_chat");

struct AgentChatTextGeneration;

impl workspace_spi::TextGenerationService for AgentChatTextGeneration {
    fn is_enabled(&self, cx: &App) -> bool {
        AgentChatSettings::get_global(cx).enabled
    }

    fn commit_message_instructions(&self, cx: &App) -> Option<String> {
        AgentChatSettings::get_global(cx)
            .commit_message
            .instructions
            .clone()
    }

    fn commit_message_agent_label(&self, cx: &App) -> Option<SharedString> {
        commit_message_agent_label(cx)
    }

    fn commit_message_menu(
        &self,
        languages: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>> {
        Some(commit_message_menu(languages, window, cx))
    }

    fn generate_commit_message(
        &self,
        prompt: String,
        work_directory: PathBuf,
        languages: Arc<LanguageRegistry>,
        cx: &mut App,
    ) -> Task<anyhow::Result<String>> {
        generate_commit_message(prompt, work_directory, languages, cx)
    }
}

struct AgentChatPlugin;

impl Plugin for AgentChatPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(AGENT_CHAT_PLUGIN_ID, SharedString::new_static("Agent Chat"))
            .provides_shared(&workspace_spi::TEXT_GENERATION_SERVICE)
    }

    fn activate(&self, plugin_context: &mut PluginContext<'_>, cx: &mut App) -> anyhow::Result<()> {
        plugin_context.provide_shared(
            &workspace_spi::TEXT_GENERATION_SERVICE,
            Arc::new(AgentChatTextGeneration),
        )?;
        workspace_spi::register_panel(plugin_context.effects(), cx, AgentPanel::load);
        workspace_spi::register_panel(plugin_context.effects(), cx, ChatPanel::load);
        workspace_spi::register_quit_guard(plugin_context.effects(), cx, session::quit_warning);
        workspace_spi::register_agent_activity_provider(
            plugin_context.effects(),
            cx,
            session::project_agent_activity,
        );
        show_commands(true, cx);
        plugin_context
            .effects()
            .effect(|cx| show_commands(false, cx));
        retain_chat_teardown(plugin_context.effects());
        let changes = agent_spi::ensure_agent_registry_changes(cx);
        let profile_cleanup = cx.observe(&changes, |_, cx| {
            cx.defer(close_unloaded_profile_chats);
        });
        plugin_context
            .effects()
            .retain_subscription(profile_cleanup);
        plugin_context
            .effects()
            .on_before_deactivate(confirm_deactivate_if_working);
        Ok(())
    }
}

fn close_unloaded_profile_chats(cx: &mut App) {
    let registry = agent_spi::agent_registry(cx);
    for window_handle in workspace_windows(cx) {
        window_handle
            .update(cx, |multi_workspace, window, cx| {
                for workspace in multi_workspace.workspaces().cloned().collect::<Vec<_>>() {
                    workspace.update(cx, |workspace, cx| {
                        let mut panes = workspace.panes().to_vec();
                        if let Some(panel) = workspace.panel::<ChatPanel>(cx) {
                            let panel_pane = panel.read(cx).pane().clone();
                            if !panes.contains(&panel_pane) {
                                panes.push(panel_pane);
                            }
                        }
                        for pane in panes {
                            pane.update(cx, |pane, cx| {
                                let stale: std::collections::HashSet<_> = pane
                                    .items_of_type::<ChatView>()
                                    .filter(|view| {
                                        let chat = view.read(cx);
                                        !chat.is_subagent()
                                            && !registry.contains(chat.session().read(cx).kind())
                                    })
                                    .map(|view| view.entity_id())
                                    .collect();
                                if !stale.is_empty() {
                                    pane.close_items(
                                        window,
                                        cx,
                                        workspace::SaveIntent::Skip,
                                        &|id| stale.contains(&id),
                                    )
                                    .detach_and_log_err(cx);
                                }
                            });
                        }
                    });
                }
            })
            .log_err();
    }
}

fn retain_chat_teardown(effects: &mut EffectScope) {
    effects.effect(session::stop_all_agents);
    workspace_spi::retain_workspace_modal::<saved_chats::SavedChatPicker>(effects);
    workspace_spi::retain_workspace_panel::<AgentPanel>(effects);
    workspace_spi::retain_pane_items::<ChatView>(effects, |workspace, cx| {
        workspace
            .panel::<ChatPanel>(cx)
            .map(|panel| panel.read(cx).pane().clone())
            .into_iter()
            .collect()
    });
}

#[cfg(test)]
pub(crate) fn close_agent_chats(cx: &mut App) {
    let mut effects = EffectScope::default();
    retain_chat_teardown(&mut effects);
    effects.dispose(cx);
}

/// `shell_env_loaded` resolves once the login shell's PATH is applied, so agent CLIs can be found.
pub fn init(shell_env_loaded: Option<futures::channel::oneshot::Receiver<()>>, cx: &mut App) {
    if let Err(error) = agent_harness::profiles::init(cx) {
        log::error!("failed to initialize built-in agent profiles: {error}");
    }
    if let Some(loaded) = shell_env_loaded {
        cx.set_global(session::ShellEnvLoaded(loaded.shared()));
    }
    workspace::ensure_agent_activity_changes(cx);
    agent_panel::init(cx);
    chat_panel::init(cx);
    watch_enabled(cx);
}

fn watch_enabled(cx: &mut App) {
    session::init_runtime_services(cx);
    let registry = wu_kernel::init(cx);
    match registry.register(AgentChatPlugin) {
        Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => log::error!("failed to register agent_chat plugin: {error}"),
    }

    let mut enabled = AgentChatSettings::get_global(cx).enabled;
    if enabled {
        registry
            .activate_plugin(&AGENT_CHAT_PLUGIN_ID, cx)
            .log_err();
    } else {
        show_commands(false, cx);
    }

    cx.observe_global::<SettingsStore>(move |cx| {
        let now = AgentChatSettings::get_global(cx).enabled;
        if now == enabled {
            return;
        }
        enabled = now;
        let registry = wu_kernel::init(cx);
        if now {
            registry
                .activate_plugin(&AGENT_CHAT_PLUGIN_ID, cx)
                .log_err();
            session::load_saved_chats(cx);
        } else {
            let deactivate_task = registry.request_deactivate_plugin(&AGENT_CHAT_PLUGIN_ID, cx);
            cx.spawn(async move |cx| {
                if matches!(
                    deactivate_task.await,
                    Err(KernelError::DeactivationVetoed { .. })
                ) {
                    cx.update(turn_back_on);
                }
            })
            .detach();
        }
    })
    .detach();
}

fn show_commands(shown: bool, cx: &mut App) {
    CommandPaletteFilter::update_global(cx, |filter, _| {
        if shown {
            filter.show_namespace("agent_chat");
        } else {
            filter.hide_namespace("agent_chat");
        }
    });
}

fn workspace_windows(cx: &App) -> Vec<WindowHandle<MultiWorkspace>> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .collect()
}

fn confirm_deactivate_if_working(cx: &mut App) -> Task<anyhow::Result<bool>> {
    let working = session::working_agent_count(cx);
    let prompt_window = cx
        .active_window()
        .or_else(|| workspace_windows(cx).first().map(|window| (*window).into()));
    let (true, Some(prompt_window)) = (working > 0, prompt_window) else {
        return Task::ready(Ok(true));
    };
    let message = if working == 1 {
        t!("An agent is still working.")
    } else {
        t!("{count} agents are still working.", count = working)
    };
    let answer = prompt_window.update(cx, |_, window, cx| {
        window.prompt(
            PromptLevel::Warning,
            &message,
            Some(t!("Turning off Agent Chat stops it.").as_str()),
            &[
                PromptButton::cancel(t!("Cancel")),
                PromptButton::new(t!("Turn Off")),
            ],
            cx,
        )
    });
    match answer {
        Ok(answer) => cx.spawn(async move |_| Ok(answer.await.ok() == Some(1))),
        Err(error) => {
            log::error!("couldn't ask before turning off agent chat: {error:#}");
            Task::ready(Ok(true))
        }
    }
}

fn turn_back_on(cx: &mut App) {
    settings::update_settings_file(<dyn fs::Fs>::global(cx), cx, |content, _| {
        content
            .namespace_mut::<crate::agent_chat_settings::AgentChatSettingsContent>()
            .enabled = None;
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::tests::new_store;
    use gpui::{AppContext as _, TestAppContext, UpdateGlobal as _};
    use project::FakeFs;

    fn set_enabled(enabled: bool, cx: &mut gpui::VisualTestContext) {
        cx.update(|_, cx| {
            SettingsStore::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content
                        .namespace_mut::<crate::agent_chat_settings::AgentChatSettingsContent>()
                        .enabled = Some(enabled);
                })
            })
        });
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn turning_agent_chat_off_closes_chats_and_hides_its_commands(cx: &mut TestAppContext) {
        cx.update(|cx| {
            workspace::AppState::test(cx);
            editor::init(cx);
            command_palette_hooks::init(cx);
        });
        let directory = tempfile::tempdir().expect("temporary directory");
        let store = new_store(directory.path(), cx);
        store.update(cx, |store, _| store.skip_plan_usage());
        cx.update(watch_enabled);
        let project = project::Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let session = store.update(cx, |store, cx| {
            store.create_session(
                AgentProfileId::CLAUDE_CODE,
                directory.path().to_path_buf(),
                cx,
            )
        });
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());
        workspace.update_in(cx, |workspace, window, cx| {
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
            workspace.add_item_to_active_pane(Box::new(chat), None, true, window, cx);
        });
        let chat_count = |cx: &mut gpui::VisualTestContext| {
            workspace.read_with(cx, |workspace, cx| {
                workspace.items_of_type::<ChatView>(cx).count()
            })
        };
        let hidden = |cx: &mut gpui::VisualTestContext| {
            cx.update(|_, cx| {
                CommandPaletteFilter::try_global(cx)
                    .is_some_and(|filter| filter.is_hidden(&NewClaudeChat))
            })
        };
        assert_eq!(chat_count(cx), 1);
        assert!(!hidden(cx));

        set_enabled(false, cx);
        assert_eq!(chat_count(cx), 0);
        assert!(hidden(cx));

        set_enabled(true, cx);
        assert!(!hidden(cx));
    }

    #[gpui::test]
    async fn ten_cycle_hot_toggle_releases_entities_and_composes_quit_guards(
        cx: &mut TestAppContext,
    ) {
        cx.update(|cx| {
            workspace::AppState::test(cx);
            editor::init(cx);
            command_palette_hooks::init(cx);
        });
        let directory = tempfile::tempdir().expect("temporary directory");
        let store = new_store(directory.path(), cx);
        store.update(cx, |store, _| store.skip_plan_usage());
        cx.update(watch_enabled);
        let _independent_guard = cx
            .update(|cx| workspace::register_quit_guard(cx, |_| Some("Build running".to_string())));
        let project = project::Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());

        for _cycle in 0..10 {
            let session = store.update(cx, |store, cx| {
                store.create_session(
                    AgentProfileId::CLAUDE_CODE,
                    directory.path().to_path_buf(),
                    cx,
                )
            });
            let weak_chat = workspace.update_in(cx, |workspace, window, cx| {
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
                let weak_chat = chat.downgrade();
                workspace.add_item_to_active_pane(Box::new(chat), None, true, window, cx);
                weak_chat
            });
            cx.update(|_, cx| {
                assert!(workspace_spi::text_generation_service(cx).is_some());
            });

            set_enabled(false, cx);
            weak_chat.assert_released();
            cx.update(|_, cx| {
                assert!(workspace_spi::text_generation_service(cx).is_none());
                assert_eq!(
                    workspace::quit_warning(cx).as_deref(),
                    Some("Build running")
                );
            });

            set_enabled(true, cx);
            cx.update(|_, cx| {
                assert!(workspace_spi::text_generation_service(cx).is_some());
            });
        }
    }

    #[gpui::test]
    async fn parameterized_new_agent_chat_and_legacy_actions_open_chats(cx: &mut TestAppContext) {
        cx.update(|cx| {
            workspace::AppState::test(cx);
            editor::init(cx);
            command_palette_hooks::init(cx);
        });
        let directory = tempfile::tempdir().expect("temporary directory");
        let store = new_store(directory.path(), cx);
        store.update(cx, |store, _| store.skip_plan_usage());
        cx.update(|cx| {
            agent_panel::init(cx);
            chat_panel::init(cx);
            watch_enabled(cx);
            <settings::SettingsStore as gpui::UpdateGlobal>::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content
                        .namespace_mut::<crate::agent_chat_settings::AgentChatSettingsContent>()
                        .while_working =
                        Some(crate::agent_chat_settings::AgentChatWhileWorking::Steer);
                });
            });
        });
        let project = project::Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());

        let cases: Vec<(Box<dyn gpui::Action>, AgentProfileId)> = cx.update(|_, cx| {
            vec![
                (
                    cx.build_action(
                        "agent_chat::NewAgentChat",
                        Some(serde_json::json!({ "profile_id": "claude" })),
                    )
                    .expect("build NewAgentChat for claude alias"),
                    AgentProfileId::CLAUDE_CODE,
                ),
                (
                    cx.build_action("agent_chat::NewClaudeChat", None)
                        .expect("build legacy NewClaudeChat"),
                    AgentProfileId::CLAUDE_CODE,
                ),
                (
                    cx.build_action("agent_chat::NewCodexChat", None)
                        .expect("build legacy NewCodexChat"),
                    AgentProfileId::CODEX,
                ),
                (
                    cx.build_action("agent_chat::NewOpencodeChat", None)
                        .expect("build legacy NewOpencodeChat"),
                    AgentProfileId::OPENCODE,
                ),
                (
                    cx.build_action("agent_chat::NewAntigravityChat", None)
                        .expect("build legacy NewAntigravityChat"),
                    AgentProfileId::ANTIGRAVITY,
                ),
            ]
        });

        for (index, (action, expected_profile)) in cases.into_iter().enumerate() {
            workspace.update_in(cx, |_, window, cx| {
                window.dispatch_action(action, cx);
            });
            cx.run_until_parked();
            workspace.read_with(cx, |workspace, cx| {
                let chats: Vec<_> = workspace.items_of_type::<ChatView>(cx).collect();
                assert_eq!(chats.len(), index + 1);
                let active = workspace
                    .active_item(cx)
                    .and_then(|item| item.downcast::<ChatView>())
                    .expect("active ChatView");
                assert_eq!(active.read(cx).session().read(cx).kind(), &expected_profile);
            });
        }
    }

    #[gpui::test]
    async fn fifth_agent_plugin_works_end_to_end_and_unloads_cleanly(cx: &mut TestAppContext) {
        use agent_harness::{
            AgentEvent, AgentProfileId, DoneStatus, Harness, HarnessDescriptor, HarnessError,
            Model, PermissionChoice, PermissionMode, ReasoningLevel, RunControls, RunRequest,
            Steer, SteeringMode,
        };
        use futures::StreamExt as _;
        use std::sync::{Arc, Mutex};

        const CUSTOM_PLUGIN_ID: PluginId = PluginId::new_static("test.plugin.custom_acp");
        const CUSTOM_PROFILE_ID: &str = "test.custom-acp";

        struct SyntheticCustomHarness {
            profile_id: AgentProfileId,
            observed_steers: Arc<Mutex<Vec<String>>>,
        }

        impl Harness for SyntheticCustomHarness {
            fn id(&self) -> AgentProfileId {
                self.profile_id.clone()
            }

            fn display_name(&self) -> &str {
                "Custom ACP"
            }

            fn supports_steering(&self) -> bool {
                true
            }

            fn steering_mode(&self) -> SteeringMode {
                SteeringMode::StepBoundary
            }

            fn reasoning_levels(&self) -> &[ReasoningLevel] {
                &[ReasoningLevel::Low, ReasoningLevel::High]
            }

            fn models<'life0, 'async_trait>(
                &'life0 self,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<Output = Result<Vec<Model>, HarnessError>>
                        + std::marker::Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                Box::pin(async move {
                    Ok(vec![
                        Model {
                            id: "custom-pro".into(),
                            label: "Custom Pro".into(),
                            description: None,
                            reasoning_levels: vec![ReasoningLevel::Low, ReasoningLevel::High],
                            options: Vec::new(),
                        },
                        Model {
                            id: "custom-fast".into(),
                            label: "Custom Fast".into(),
                            description: None,
                            reasoning_levels: vec![ReasoningLevel::Low],
                            options: Vec::new(),
                        },
                    ])
                })
            }

            fn run<'life0, 'async_trait>(
                &'life0 self,
                request: RunRequest,
                mut controls: RunControls,
            ) -> std::pin::Pin<
                Box<
                    dyn std::future::Future<
                            Output = Result<
                                futures::stream::BoxStream<
                                    'static,
                                    Result<AgentEvent, HarnessError>,
                                >,
                                HarnessError,
                            >,
                        > + std::marker::Send
                        + 'async_trait,
                >,
            >
            where
                'life0: 'async_trait,
                Self: 'async_trait,
            {
                let profile_id = self.profile_id.clone();
                let observed_steers = self.observed_steers.clone();
                Box::pin(async move {
                    let initial_events = vec![
                        Ok(AgentEvent::SessionStarted {
                            harness: profile_id,
                            model: request.model.unwrap_or_else(|| "custom-pro".into()),
                            tools: Vec::new(),
                            cwd: request.cwd,
                            session_id: "custom-session-1".into(),
                            assistant_message_id: "msg-1".into(),
                        }),
                        Ok(AgentEvent::TextDelta {
                            text: "Working on initial request. ".into(),
                        }),
                    ];
                    let tail = futures::stream::once(async move {
                        let mut events = Vec::new();
                        if let Some(Steer::Message(steer)) = controls.steering.recv().await {
                            observed_steers
                                .lock()
                                .expect("lock observed steers")
                                .push(steer.prompt.clone());
                            events.push(Ok(AgentEvent::Steered {
                                assistant_message_id: Some("msg-1".into()),
                                next_assistant_message_id: Some("msg-2".into()),
                            }));
                            events.push(Ok(AgentEvent::TextDelta {
                                text: format!("Steered: {}", steer.prompt),
                            }));
                        }
                        events.push(Ok(AgentEvent::Done {
                            status: DoneStatus::Completed,
                            result: None,
                            error: None,
                            session_id: Some("custom-session-1".into()),
                        }));
                        futures::stream::iter(events)
                    })
                    .flatten();
                    let stream = futures::stream::iter(initial_events).chain(tail);
                    Ok(Box::pin(stream)
                        as futures::stream::BoxStream<
                            'static,
                            Result<AgentEvent, HarnessError>,
                        >)
                })
            }
        }

        struct SyntheticCustomPlugin {
            observed_steers: Arc<Mutex<Vec<String>>>,
        }

        impl Plugin for SyntheticCustomPlugin {
            fn manifest(&self) -> PluginManifest {
                PluginManifest::new(
                    CUSTOM_PLUGIN_ID,
                    SharedString::new_static("Custom ACP Profile"),
                )
                .requires_shared(&agent_spi::AGENT_REGISTRY_SERVICE)
            }

            fn activate(
                &self,
                plugin_context: &mut PluginContext<'_>,
                cx: &mut App,
            ) -> anyhow::Result<()> {
                let registry = plugin_context.shared(&agent_spi::AGENT_REGISTRY_SERVICE)?;
                let observed_steers = self.observed_steers.clone();
                let descriptor = HarnessDescriptor::new(
                    AgentProfileId::new_static(CUSTOM_PROFILE_ID),
                    "Custom ACP",
                    move || {
                        Arc::new(SyntheticCustomHarness {
                            profile_id: AgentProfileId::new_static(CUSTOM_PROFILE_ID),
                            observed_steers: observed_steers.clone(),
                        })
                    },
                )
                .with_priority(50)
                .with_permission_choices(vec![
                    PermissionChoice::standard(PermissionMode::Ask),
                    PermissionChoice::standard(PermissionMode::Auto),
                    PermissionChoice::standard(PermissionMode::FullAccess),
                ]);
                agent_spi::register_agent_profile_in(
                    &registry,
                    plugin_context.effects(),
                    cx,
                    descriptor,
                );
                Ok(())
            }
        }

        cx.update(|cx| {
            workspace::AppState::test(cx);
            editor::init(cx);
            command_palette_hooks::init(cx);
        });
        let directory = tempfile::tempdir().expect("temporary directory");
        let store = new_store(directory.path(), cx);
        store.update(cx, |store, _| store.skip_plan_usage());
        cx.update(|cx| {
            agent_panel::init(cx);
            chat_panel::init(cx);
            watch_enabled(cx);
            <settings::SettingsStore as gpui::UpdateGlobal>::update_global(cx, |store, cx| {
                store.update_user_settings(cx, |content| {
                    content
                        .namespace_mut::<crate::agent_chat_settings::AgentChatSettingsContent>()
                        .while_working =
                        Some(crate::agent_chat_settings::AgentChatWhileWorking::Steer);
                });
            });
        });

        let observed_steers = Arc::new(Mutex::new(Vec::new()));
        let custom_id = AgentProfileId::new_static(CUSTOM_PROFILE_ID);
        cx.update(|cx| {
            let kernel = wu_kernel::init(cx);
            kernel
                .register(SyntheticCustomPlugin {
                    observed_steers: observed_steers.clone(),
                })
                .expect("register custom 5th plugin");
            kernel
                .activate_plugin(&CUSTOM_PLUGIN_ID, cx)
                .expect("activate custom 5th plugin");
            assert!(
                AgentChatSettings::get_global(cx)
                    .visible_agents(cx)
                    .contains(&custom_id)
            );
        });

        let project = project::Project::test(FakeFs::new(cx.executor()), [], cx).await;
        let (multi_workspace, cx) = cx.add_window_view(|window, cx| {
            workspace::MultiWorkspace::test_new(project.clone(), window, cx)
        });
        let workspace = multi_workspace.read_with(cx, |multi, _| multi.workspace().clone());

        workspace.update_in(cx, |_, window, cx| {
            window.dispatch_action(
                Box::new(NewAgentChat {
                    profile_id: custom_id.clone(),
                }),
                cx,
            );
        });
        cx.run_until_parked();

        let (chat, session, weak_chat) = workspace.read_with(cx, |workspace, cx| {
            let chat = workspace
                .active_item(cx)
                .and_then(|item| item.downcast::<ChatView>())
                .expect("5th plugin opened ChatView");
            let session = chat.read(cx).session().clone();
            let weak_chat = chat.downgrade();
            (chat, session, weak_chat)
        });
        assert_eq!(session.read_with(cx, |s, _| s.kind().clone()), custom_id);

        store.update(cx, |store, cx| store.ensure_models(custom_id.clone(), cx));
        crate::session::tests::run_until(cx, |cx| {
            store.read_with(cx, |store, _| !store.models(&custom_id).is_empty())
        });
        store.read_with(cx, |store, _| {
            let ids: Vec<&str> = store
                .models(&custom_id)
                .iter()
                .map(|m| m.id.as_str())
                .collect();
            assert_eq!(ids, ["custom-pro", "custom-fast"]);
        });

        let (picker, picker_cx) = cx.add_window_view(|window, cx| {
            crate::model_picker::ModelPicker::new(session.clone(), store.clone(), window, cx)
        });
        picker.update(picker_cx, |picker, cx| picker.show_permissions(cx));
        picker_cx.run_until_parked();
        picker.update_in(picker_cx, |picker, window, cx| {
            picker.pick_permission(PermissionMode::FullAccess, window, cx)
        });
        assert_eq!(
            session.read_with(picker_cx, |s, _| s.settings().permission),
            PermissionMode::FullAccess
        );
        drop(picker);

        session.update(cx, |session, cx| {
            session.send_message("start custom work", cx);
        });
        crate::session::tests::run_until(cx, |cx| {
            session.read_with(cx, |s, _| s.is_working() && s.entries().len() >= 2)
        });
        session.update(cx, |session, cx| {
            session.send_message("steer mid-turn", cx);
        });
        crate::session::tests::run_until(cx, |cx| session.read_with(cx, |s, _| !s.is_working()));
        assert_eq!(
            observed_steers.lock().expect("lock steers").as_slice(),
            ["steer mid-turn"]
        );

        let transcript_summary = session.read_with(cx, |session, cx| {
            crate::session::tests::summarize(session.entries(), cx)
        });
        assert!(
            transcript_summary
                .iter()
                .any(|line| line.contains("Steered: steer mid-turn")),
            "expected steered output in transcript, got {transcript_summary:?}"
        );
        drop(chat);
        drop(session);

        cx.update(|_, cx| {
            wu_kernel::init(cx)
                .deactivate_plugin(&CUSTOM_PLUGIN_ID, cx)
                .expect("deactivate custom plugin");
        });
        cx.run_until_parked();
        weak_chat.assert_released();
        cx.update(|_, cx| {
            assert!(!agent_spi::agent_registry(cx).contains(&custom_id));
            assert!(
                !AgentChatSettings::get_global(cx)
                    .visible_agents(cx)
                    .contains(&custom_id)
            );
            wu_kernel::verify_plugin_reversibility(
                &wu_kernel::init(cx),
                &CUSTOM_PLUGIN_ID,
                |_, cx| {
                    anyhow::ensure!(agent_spi::agent_registry(cx).contains(&custom_id));
                    Ok(())
                },
                cx,
            )
            .expect("verify 5th plugin reversibility");
        });
    }
}
