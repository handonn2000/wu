mod agent_chat_settings;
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
pub use chat_panel::ChatPanel;
pub use chat_view::ChatView;
pub use commit_message::{
    commit_message_agent_label, commit_message_menu, generate_commit_message,
};

use std::{path::PathBuf, sync::Arc};

use command_palette_hooks::CommandPaletteFilter;
use futures::FutureExt as _;
use gpui::{
    App, Entity, PromptButton, PromptLevel, SharedString, Task, Window, WindowHandle, actions,
};
use i18n::t;
use language::LanguageRegistry;
use serde::{Deserialize, Serialize};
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
        NewClaudeChat,
        /// Starts a new Codex chat.
        NewCodexChat,
        /// Starts a new OpenCode chat.
        NewOpencodeChat,
        /// Starts a new Antigravity chat.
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

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Claude,
    Codex,
    Opencode,
    Antigravity,
}

impl AgentKind {
    pub const ALL: [AgentKind; 4] = [
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Opencode,
        AgentKind::Antigravity,
    ];

    pub fn label(self) -> &'static str {
        match self {
            AgentKind::Claude => "Claude Code",
            AgentKind::Codex => "Codex",
            AgentKind::Opencode => "OpenCode",
            AgentKind::Antigravity => "Antigravity",
        }
    }

    pub(crate) fn has_plan_usage(self) -> bool {
        match self {
            AgentKind::Claude | AgentKind::Codex => true,
            AgentKind::Opencode | AgentKind::Antigravity => false,
        }
    }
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
        plugin_context
            .effects()
            .on_before_deactivate(confirm_deactivate_if_working);
        Ok(())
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
    if let Some(loaded) = shell_env_loaded {
        cx.set_global(session::ShellEnvLoaded(loaded.shared()));
    }
    workspace::ensure_agent_activity_changes(cx);
    agent_panel::init(cx);
    chat_panel::init(cx);
    watch_enabled(cx);
}

fn watch_enabled(cx: &mut App) {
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
        content.agent_chat.get_or_insert_default().enabled = None;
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
                    content.agent_chat.get_or_insert_default().enabled = Some(enabled);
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
            store.create_session(AgentKind::Claude, directory.path().to_path_buf(), cx)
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
                store.create_session(AgentKind::Claude, directory.path().to_path_buf(), cx)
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
}
