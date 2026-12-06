//! # workspace_spi
//!
//! Ring 1 service-provider interfaces and [`EffectScope`]-bound workspace integration helpers.
//!
//! Decouples sibling UI plugins (such as `git_ui` and `agent_chat`) and replaces singleton global
//! callback slots on `workspace` with reversible multi-contributor registrations.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

use std::{path::PathBuf, sync::Arc};

use anyhow::Result;
use collections::HashSet;
use gpui::{App, Entity, EntityId, SharedString, Task, TaskExt as _, Window, WindowHandle};
use language::LanguageRegistry;
use ui::ContextMenu;
use util::ResultExt as _;
use workspace::{
    AgentActivity, Item, ModalView, MultiWorkspace, Pane, PaneSearchBarContributor, SaveIntent,
    Workspace, dock::Panel,
};
use wu_kernel::{EffectScope, PluginRegistry, SharedServiceKey};

/// Shared service key for AI-assisted text generation (for example, commit message drafting).
pub const TEXT_GENERATION_SERVICE: SharedServiceKey<dyn TextGenerationService> =
    SharedServiceKey::new("wu.workspace.text_generation");

/// Capability seam decoupling `git_ui` from concrete agent chat crates.
pub trait TextGenerationService: Send + Sync + 'static {
    fn is_enabled(&self, cx: &App) -> bool {
        let _ = cx;
        true
    }

    fn commit_message_instructions(&self, cx: &App) -> Option<String>;

    fn commit_message_agent_label(&self, cx: &App) -> Option<SharedString>;

    fn commit_message_menu(
        &self,
        languages: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut App,
    ) -> Option<Entity<ContextMenu>>;

    fn generate_commit_message(
        &self,
        prompt: String,
        work_directory: PathBuf,
        languages: Arc<LanguageRegistry>,
        cx: &mut App,
    ) -> Task<Result<String>>;
}

/// Returns the active [`TextGenerationService`] if registered and currently enabled.
pub fn text_generation_service(cx: &App) -> Option<Arc<dyn TextGenerationService>> {
    PluginRegistry::try_global(cx)?
        .try_shared(&TEXT_GENERATION_SERVICE)
        .filter(|service| service.is_enabled(cx))
}

/// Registers a quit-confirmation guard whose lifetime is bound to `effects`.
pub fn register_quit_guard(
    effects: &mut EffectScope,
    cx: &mut App,
    guard: impl Fn(&App) -> Option<String> + 'static,
) {
    let subscription = workspace::register_quit_guard(cx, guard);
    effects.retain_subscription(subscription);
}

/// Registers a project agent-activity provider whose lifetime is bound to `effects`.
pub fn register_agent_activity_provider(
    effects: &mut EffectScope,
    cx: &mut App,
    provider: impl Fn(&[PathBuf], &App) -> Option<AgentActivity> + 'static,
) {
    workspace::ensure_agent_activity_changes(cx);
    // Register the change notification effect *before* retaining the subscription so LIFO
    // disposal drops the provider subscription first and then notifies observers of the removal.
    effects.effect(|cx| workspace::notify_agent_activity_changed(cx));
    let subscription = workspace::register_agent_activity_provider(cx, provider);
    effects.retain_subscription(subscription);
}

/// Registers a pane search bar contributor whose lifetime is bound to `effects`.
pub fn register_pane_search_bar(
    effects: &mut EffectScope,
    cx: &mut App,
    contributor: PaneSearchBarContributor,
) {
    let subscription = workspace::register_pane_search_bar(cx, contributor);
    effects.retain_subscription(subscription);
}

fn workspace_windows(cx: &App) -> Vec<WindowHandle<MultiWorkspace>> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<MultiWorkspace>())
        .collect()
}

/// Ensures active modals of type `M` across all workspace windows are dismissed when `effects`
/// is disposed.
pub fn retain_workspace_modal<M: ModalView>(effects: &mut EffectScope) {
    effects.effect(|cx| {
        for window in workspace_windows(cx) {
            window
                .update(cx, |multi_workspace, window, cx| {
                    let workspaces: Vec<_> = multi_workspace.workspaces().cloned().collect();
                    for workspace in workspaces {
                        workspace.update(cx, |workspace, cx| {
                            if workspace.active_modal::<M>(cx).is_some() {
                                workspace.hide_modal(window, cx);
                            }
                        });
                    }
                })
                .log_err();
        }
    });
}

/// Ensures dock panels of type `P` across all workspace windows are closed when `effects` is
/// disposed.
pub fn retain_workspace_panel<P: Panel>(effects: &mut EffectScope) {
    effects.effect(|cx| {
        for window in workspace_windows(cx) {
            window
                .update(cx, |multi_workspace, window, cx| {
                    let workspaces: Vec<_> = multi_workspace.workspaces().cloned().collect();
                    for workspace in workspaces {
                        workspace.update(cx, |workspace, cx| {
                            workspace.close_panel::<P>(window, cx);
                        });
                    }
                })
                .log_err();
        }
    });
}

/// Ensures pane items of type `I` across all workspace panes (plus any `extra_panes` such as
/// docked panel panes) are closed when `effects` is disposed.
pub fn retain_pane_items<I: Item>(
    effects: &mut EffectScope,
    extra_panes: impl Fn(&Workspace, &App) -> Vec<Entity<Pane>> + 'static,
) {
    effects.effect(move |cx| {
        for window in workspace_windows(cx) {
            window
                .update(cx, |multi_workspace, window, cx| {
                    let workspaces: Vec<_> = multi_workspace.workspaces().cloned().collect();
                    for workspace in workspaces {
                        workspace.update(cx, |workspace, cx| {
                            let mut panes = workspace.panes().to_vec();
                            panes.extend(extra_panes(workspace, cx));
                            for pane in panes {
                                pane.update(cx, |pane, cx| {
                                    let matching_ids: HashSet<EntityId> = pane
                                        .items_of_type::<I>()
                                        .map(|item| item.entity_id())
                                        .collect();
                                    if !matching_ids.is_empty() {
                                        pane.close_items(window, cx, SaveIntent::Skip, &|id| {
                                            matching_ids.contains(&id)
                                        })
                                        .detach_and_log_err(cx);
                                    }
                                });
                            }
                        });
                    }
                })
                .log_err();
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::TestAppContext;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use wu_kernel::{Plugin, PluginContext, PluginId, PluginManifest, verify_plugin_reversibility};

    struct QuitGuardPlugin {
        id: &'static str,
        message: &'static str,
    }

    impl Plugin for QuitGuardPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest::new(
                PluginId::new_static(self.id),
                SharedString::new_static(self.id),
            )
        }

        fn activate(&self, plugin_context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
            let message = self.message;
            register_quit_guard(plugin_context.effects(), cx, move |_| {
                Some(message.to_owned())
            });
            Ok(())
        }
    }

    struct ActivityPlugin {
        id: &'static str,
        activity: AgentActivity,
    }

    impl Plugin for ActivityPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest::new(
                PluginId::new_static(self.id),
                SharedString::new_static(self.id),
            )
        }

        fn activate(&self, plugin_context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
            let activity = self.activity;
            register_agent_activity_provider(plugin_context.effects(), cx, move |_, _| {
                Some(activity)
            });
            Ok(())
        }
    }

    struct DummyTextGen {
        enabled: Arc<AtomicBool>,
    }

    impl TextGenerationService for DummyTextGen {
        fn is_enabled(&self, _cx: &App) -> bool {
            self.enabled.load(Ordering::SeqCst)
        }

        fn commit_message_instructions(&self, _cx: &App) -> Option<String> {
            Some("Keep it concise".to_owned())
        }

        fn commit_message_agent_label(&self, _cx: &App) -> Option<SharedString> {
            Some(SharedString::new_static("DummyAgent"))
        }

        fn commit_message_menu(
            &self,
            _languages: Arc<LanguageRegistry>,
            _window: &mut Window,
            _cx: &mut App,
        ) -> Option<Entity<ContextMenu>> {
            None
        }

        fn generate_commit_message(
            &self,
            _prompt: String,
            _work_directory: PathBuf,
            _languages: Arc<LanguageRegistry>,
            _cx: &mut App,
        ) -> Task<Result<String>> {
            Task::ready(Ok("Summary".to_owned()))
        }
    }

    struct TextGenPlugin {
        enabled: Arc<AtomicBool>,
    }

    impl Plugin for TextGenPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest::new(
                PluginId::new_static("test.text_gen"),
                SharedString::new_static("Test Text Gen"),
            )
            .provides_shared(&TEXT_GENERATION_SERVICE)
        }

        fn activate(&self, plugin_context: &mut PluginContext<'_>, _cx: &mut App) -> Result<()> {
            plugin_context.provide_shared(
                &TEXT_GENERATION_SERVICE,
                Arc::new(DummyTextGen {
                    enabled: self.enabled.clone(),
                }),
            )?;
            Ok(())
        }
    }

    #[gpui::test]
    fn multiple_quit_guards_compose_and_unwind_independently(cx: &mut TestAppContext) {
        let registry = cx.update(wu_kernel::init);
        registry
            .register(QuitGuardPlugin {
                id: "test.quit_a",
                message: "Agent running",
            })
            .unwrap();
        registry
            .register(QuitGuardPlugin {
                id: "test.quit_b",
                message: "Build running",
            })
            .unwrap();

        cx.update(|cx| registry.activate_all(cx)).unwrap();
        let warning = cx.update(|cx| workspace::quit_warning(cx)).unwrap();
        assert!(warning.contains("Agent running"));
        assert!(warning.contains("Build running"));

        cx.update(|cx| registry.deactivate_plugin(&PluginId::new_static("test.quit_a"), cx))
            .unwrap();
        assert_eq!(
            cx.update(|cx| workspace::quit_warning(cx)).as_deref(),
            Some("Build running")
        );

        cx.update(|cx| registry.deactivate_plugin(&PluginId::new_static("test.quit_b"), cx))
            .unwrap();
        assert_eq!(cx.update(|cx| workspace::quit_warning(cx)), None);
    }

    #[gpui::test]
    fn activity_providers_aggregate_notify_on_lifo_unload_and_reverse_cleanly(
        cx: &mut TestAppContext,
    ) {
        let registry = cx.update(wu_kernel::init);
        registry
            .register(ActivityPlugin {
                id: "test.activity_working",
                activity: AgentActivity::Working,
            })
            .unwrap();
        registry
            .register(ActivityPlugin {
                id: "test.activity_needs_input",
                activity: AgentActivity::NeedsInput,
            })
            .unwrap();

        let changes = cx.update(workspace::ensure_agent_activity_changes);
        let change_notifications = Arc::new(AtomicUsize::new(0));
        let _subscription = cx.update(|cx| {
            let change_notifications = change_notifications.clone();
            cx.observe(&changes, move |_, _| {
                change_notifications.fetch_add(1, Ordering::SeqCst);
            })
        });

        cx.update(|cx| registry.activate_all(cx)).unwrap();
        assert_eq!(
            cx.update(|cx| workspace::project_agent_activity(&[], cx)),
            Some(AgentActivity::NeedsInput)
        );

        // Deactivating the NeedsInput provider drops its subscription before firing `changes`,
        // so observers immediately see the downgraded Working activity.
        cx.update(|cx| {
            registry.deactivate_plugin(&PluginId::new_static("test.activity_needs_input"), cx)
        })
        .unwrap();
        assert_eq!(change_notifications.load(Ordering::SeqCst), 1);
        assert_eq!(
            cx.update(|cx| workspace::project_agent_activity(&[], cx)),
            Some(AgentActivity::Working)
        );

        cx.update(|cx| {
            registry.deactivate_plugin(&PluginId::new_static("test.activity_working"), cx)
        })
        .unwrap();
        assert_eq!(change_notifications.load(Ordering::SeqCst), 2);
        assert_eq!(
            cx.update(|cx| workspace::project_agent_activity(&[], cx)),
            None
        );

        cx.update(|cx| {
            verify_plugin_reversibility(
                &registry,
                &PluginId::new_static("test.activity_working"),
                |_, cx| {
                    assert_eq!(
                        workspace::project_agent_activity(&[], cx),
                        Some(AgentActivity::Working)
                    );
                    Ok(())
                },
                cx,
            )
            .unwrap();
        });
    }

    #[gpui::test]
    fn text_generation_service_resolves_only_when_active_and_enabled(cx: &mut TestAppContext) {
        let registry = cx.update(wu_kernel::init);
        let enabled = Arc::new(AtomicBool::new(true));
        registry
            .register(TextGenPlugin {
                enabled: enabled.clone(),
            })
            .unwrap();

        assert!(cx.update(|cx| text_generation_service(cx)).is_none());

        cx.update(|cx| {
            verify_plugin_reversibility(
                &registry,
                &PluginId::new_static("test.text_gen"),
                |_, cx| {
                    let service = text_generation_service(cx)
                        .ok_or_else(|| anyhow::anyhow!("missing text generation service"))?;
                    assert_eq!(
                        service.commit_message_agent_label(cx),
                        Some(SharedString::new_static("DummyAgent"))
                    );
                    enabled.store(false, Ordering::SeqCst);
                    assert!(text_generation_service(cx).is_none());
                    enabled.store(true, Ordering::SeqCst);
                    Ok(())
                },
                cx,
            )
            .unwrap();
        });

        assert!(cx.update(|cx| text_generation_service(cx)).is_none());
    }
}
