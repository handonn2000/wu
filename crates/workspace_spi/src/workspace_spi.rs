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

use std::{
    cell::RefCell, collections::BTreeMap, future::Future, path::PathBuf, pin::Pin, rc::Rc,
    sync::Arc,
};

use agent_spi::AgentTool;
use anyhow::Result;
use collections::HashSet;
use futures::{
    FutureExt as _,
    future::{LocalBoxFuture, Shared},
};
use gpui::{
    App, AppContext as _, AsyncWindowContext, Context, Entity, EntityId, Global, SharedString,
    Task, TaskExt as _, WeakEntity, Window, WindowHandle,
};
use language::LanguageRegistry;
use project::Project;
use ui::ContextMenu;
use util::ResultExt as _;
use workspace::{
    AgentActivity, Item, ItemHandle, ModalView, MultiWorkspace, Pane, PaneSearchBarContributor,
    SaveIntent, StatusItemView, ToolbarItemView, Workspace, dock::Panel,
};
use wu_kernel::{
    EffectScope, KernelError, Plugin, PluginContext, PluginId, PluginManifest, PluginRegistry,
    SharedServiceKey,
};

struct ContributionPlugin {
    id: &'static str,
    register: fn(&mut EffectScope, &mut App),
}

impl Plugin for ContributionPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            PluginId::new_static(self.id),
            SharedString::new_static(self.id),
        )
    }

    fn activate(&self, context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
        (self.register)(context.effects(), cx);
        Ok(())
    }
}

/// Activates a built-in feature's workspace contributions for the lifetime of its plugin.
pub fn activate_contributions(
    id: &'static str,
    register: fn(&mut EffectScope, &mut App),
    cx: &mut App,
) {
    let registry = wu_kernel::init(cx);
    match registry.register(ContributionPlugin { id, register }) {
        Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => {
            log::error!("failed to register {id}: {error}");
            return;
        }
    }
    let plugin_id = PluginId::new_static(id);
    if !registry.is_active(&plugin_id) {
        registry.activate_plugin(&plugin_id, cx).log_err();
    }
}

/// Shared service key for agent tools that act on a project's open buffers, language servers, and
/// git state.
pub const PROJECT_AGENT_TOOLS: SharedServiceKey<dyn ProjectAgentTools> =
    SharedServiceKey::new("wu.agent.ide_tools");

pub trait ProjectAgentTools: Send + Sync + 'static {
    fn bind(&self, project: &Entity<Project>, cx: &App) -> Box<dyn ProjectAgentToolSession>;
}

/// Tools bound to one project. The tools stop working once the session is dropped, so it must
/// outlive every run that uses them.
pub trait ProjectAgentToolSession {
    fn tools(&self) -> &[Arc<dyn AgentTool>];
}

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

type PanelLoad = Pin<Box<dyn Future<Output = ()> + 'static>>;
type PanelFactory = Rc<dyn Fn(WeakEntity<Workspace>, AsyncWindowContext) -> PanelLoad>;

#[derive(Default)]
struct PanelFactories {
    next_id: usize,
    factories: BTreeMap<usize, PanelFactory>,
}

struct PanelFactoryRegistry(Rc<RefCell<PanelFactories>>);

impl Global for PanelFactoryRegistry {}

type StatusFactory = Rc<dyn Fn(&mut Workspace, &mut Window, &mut Context<Workspace>)>;

#[derive(Default)]
struct StatusFactories {
    next_id: usize,
    factories: BTreeMap<(i32, usize), StatusFactory>,
}

struct StatusFactoryRegistry(Rc<RefCell<StatusFactories>>);
impl Global for StatusFactoryRegistry {}

type ToolbarPredicate = Rc<dyn Fn(&dyn ItemHandle, &App) -> bool>;
type ToolbarFactory =
    Rc<dyn Fn(&Workspace, &Entity<Pane>, usize, &mut Window, &mut Context<Workspace>) -> bool>;

#[derive(Clone)]
struct ToolbarContribution {
    priority: i32,
    id: usize,
    active: Rc<std::cell::Cell<bool>>,
    matches: Option<ToolbarPredicate>,
    build: ToolbarFactory,
}

#[derive(Default)]
struct ToolbarFactories {
    next_id: usize,
    factories: BTreeMap<(i32, usize), ToolbarContribution>,
}

struct ToolbarFactoryRegistry(Rc<RefCell<ToolbarFactories>>);
impl Global for ToolbarFactoryRegistry {}

/// Registers a toolbar item created the first time a matching pane item becomes active.
pub fn register_lazy_toolbar_item<T: ToolbarItemView>(
    effects: &mut EffectScope,
    cx: &mut App,
    priority: i32,
    matches: impl Fn(&dyn ItemHandle, &App) -> bool + 'static,
    build: impl Fn(&Workspace, &mut Window, &mut Context<Workspace>) -> Entity<T> + 'static,
) {
    register_toolbar_item(
        effects,
        cx,
        priority,
        Some(Rc::new(matches)),
        move |workspace, _, window, cx| Some(build(workspace, window, cx)),
    );
}

/// Registers a toolbar item created as each pane is initialized.
pub fn register_eager_toolbar_item<T: ToolbarItemView>(
    effects: &mut EffectScope,
    cx: &mut App,
    priority: i32,
    build: impl Fn(&Workspace, &Entity<Pane>, &mut Window, &mut Context<Workspace>) -> Option<Entity<T>>
    + 'static,
) {
    register_toolbar_item(effects, cx, priority, None, build);
}

fn register_toolbar_item<T: ToolbarItemView>(
    effects: &mut EffectScope,
    cx: &mut App,
    priority: i32,
    matches: Option<ToolbarPredicate>,
    build: impl Fn(&Workspace, &Entity<Pane>, &mut Window, &mut Context<Workspace>) -> Option<Entity<T>>
    + 'static,
) {
    let registry = if let Some(registry) = cx.try_global::<ToolbarFactoryRegistry>() {
        registry.0.clone()
    } else {
        let registry = Rc::new(RefCell::new(ToolbarFactories::default()));
        cx.set_global(ToolbarFactoryRegistry(registry.clone()));
        registry
    };
    let active = Rc::new(std::cell::Cell::new(true));
    let key = {
        let mut registry = registry.borrow_mut();
        let id = registry.next_id;
        registry.next_id += 1;
        let contribution = ToolbarContribution {
            priority,
            id,
            active: active.clone(),
            matches,
            build: Rc::new(move |workspace, pane, position, window, cx| {
                let Some(item) = build(workspace, pane, window, cx) else {
                    return false;
                };
                let toolbar = pane.read(cx).toolbar().clone();
                toolbar.update(cx, |toolbar, cx| {
                    toolbar.insert_item(position, item, window, cx)
                });
                true
            }),
        };
        let key = (priority, id);
        registry.factories.insert(key, contribution);
        key
    };
    effects.effect(move |cx| {
        active.set(false);
        registry.borrow_mut().factories.remove(&key);
        for window in workspace_windows(cx) {
            window
                .update(cx, |multi_workspace, _, cx| {
                    for workspace in multi_workspace.workspaces() {
                        let panes = workspace.read(cx).panes().to_vec();
                        for pane in panes {
                            let toolbar = pane.read(cx).toolbar().clone();
                            toolbar.update(cx, |toolbar, cx| toolbar.remove_item::<T>(cx));
                        }
                    }
                })
                .log_err();
        }
    });
}

fn refresh_toolbar(
    workspace: &Workspace,
    pane: &Entity<Pane>,
    installed: &mut Vec<ToolbarContribution>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    installed.retain(|contribution| contribution.active.get());
    let item = pane.read(cx).active_item();
    let factories: Vec<_> = cx
        .try_global::<ToolbarFactoryRegistry>()
        .map(|registry| registry.0.borrow().factories.values().cloned().collect())
        .unwrap_or_default();
    for contribution in factories {
        if installed
            .iter()
            .any(|current| current.id == contribution.id)
            || contribution
                .matches
                .as_ref()
                .is_some_and(|matches| !item.as_deref().is_some_and(|item| matches(item, cx)))
        {
            continue;
        }
        let position = installed
            .iter()
            .filter(|current| {
                (current.priority, current.id) < (contribution.priority, contribution.id)
            })
            .count();
        if (contribution.build)(workspace, pane, position, window, cx) {
            installed.push(contribution);
        }
    }
}

/// Initializes a center pane's contributions and watches for item changes.
pub fn initialize_lazy_toolbar(
    workspace: &Workspace,
    pane: &Entity<Pane>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let installed = Rc::new(RefCell::new(Vec::new()));
    refresh_toolbar(workspace, pane, &mut installed.borrow_mut(), window, cx);
    cx.subscribe_in(pane, window, {
        let installed = installed.clone();
        move |workspace, pane, event, window, cx| {
            if matches!(event, workspace::pane::Event::ActivateItem { .. }) {
                refresh_toolbar(workspace, pane, &mut installed.borrow_mut(), window, cx);
            }
        }
    })
    .detach();
    let workspace_handle = cx.entity();
    let pane = pane.downgrade();
    cx.subscribe_in(
        &workspace_handle,
        window,
        move |workspace, _, event, window, cx| {
            if matches!(event, workspace::Event::ActiveItemChanged)
                && let Some(pane) = pane.upgrade()
                && pane == *workspace.active_pane()
            {
                refresh_toolbar(workspace, &pane, &mut installed.borrow_mut(), window, cx);
            }
        },
    )
    .detach();
}

#[derive(Clone, Copy)]
pub enum StatusSide {
    Left,
    Right,
}

pub fn register_core_status_items(cx: &mut App) {
    activate_contributions(
        "wu.workspace.status",
        |effects, cx| {
            register_status_item(effects, cx, 20, StatusSide::Left, |_, _, cx| {
                cx.new(|_| workspace::active_file_name::ActiveFileName::new())
            });
        },
        cx,
    );
}

/// Registers an ordered status item and removes its instances when the scope ends.
pub fn register_status_item<T: StatusItemView>(
    effects: &mut EffectScope,
    cx: &mut App,
    priority: i32,
    side: StatusSide,
    build: impl Fn(&mut Workspace, &mut Window, &mut Context<Workspace>) -> Entity<T> + 'static,
) {
    let registry = if let Some(registry) = cx.try_global::<StatusFactoryRegistry>() {
        registry.0.clone()
    } else {
        let registry = Rc::new(RefCell::new(StatusFactories::default()));
        cx.set_global(StatusFactoryRegistry(registry.clone()));
        registry
    };
    let factory: StatusFactory = Rc::new(move |workspace, window, cx| {
        let item = build(workspace, window, cx);
        workspace.status_bar().update(cx, |status, cx| match side {
            StatusSide::Left => status.add_left_item(item, window, cx),
            StatusSide::Right => status.add_right_item(item, window, cx),
        });
    });
    let key = {
        let mut registry = registry.borrow_mut();
        let key = (priority, registry.next_id);
        registry.next_id += 1;
        registry.factories.insert(key, factory);
        key
    };
    effects.effect(move |cx| {
        registry.borrow_mut().factories.remove(&key);
        for window in workspace_windows(cx) {
            window
                .update(cx, |multi_workspace, _, cx| {
                    for workspace in multi_workspace.workspaces() {
                        let status_bar = workspace.read(cx).status_bar().clone();
                        status_bar.update(cx, |status, cx| {
                            if let Some(position) = status.position_of_item::<T>() {
                                status.remove_item_at(position, cx);
                            }
                        });
                    }
                })
                .log_err();
        }
    });
}

pub fn initialize_status_items(
    workspace: &mut Workspace,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    let factories: Vec<_> = cx
        .try_global::<StatusFactoryRegistry>()
        .map(|registry| registry.0.borrow().factories.values().cloned().collect())
        .unwrap_or_default();
    for factory in factories {
        factory(workspace, window, cx);
    }
}

/// Registers a dock panel loader for subsequently created workspaces.
/// The panel is closed and its loader removed when the effect scope is disposed.
pub fn register_panel<P, F, Fut>(effects: &mut EffectScope, cx: &mut App, load: F)
where
    P: Panel,
    F: Fn(WeakEntity<Workspace>, AsyncWindowContext) -> Fut + 'static,
    Fut: Future<Output = Result<Entity<P>>> + 'static,
{
    let registry = if let Some(registry) = cx.try_global::<PanelFactoryRegistry>() {
        registry.0.clone()
    } else {
        let registry = Rc::new(RefCell::new(PanelFactories::default()));
        cx.set_global(PanelFactoryRegistry(registry.clone()));
        registry
    };
    let active = Rc::new(std::cell::Cell::new(true));
    let loading: Rc<
        RefCell<std::collections::HashMap<EntityId, Shared<LocalBoxFuture<'static, ()>>>>,
    > = Rc::new(RefCell::new(std::collections::HashMap::new()));
    let factory: PanelFactory = Rc::new({
        let active = active.clone();
        let loading = loading.clone();
        move |workspace, mut cx| {
            let workspace_id = workspace.entity_id();
            if !active.get() {
                return Box::pin(async {});
            }
            if let Some(future) = loading.borrow().get(&workspace_id).cloned() {
                return Box::pin(future);
            }
            let future = load(workspace.clone(), cx.clone());
            let active = active.clone();
            let weak_loading = Rc::downgrade(&loading);
            let future = async move {
                if let Some(panel) = future.await.log_err() {
                    if active.get() {
                        workspace
                            .update_in(&mut cx, |workspace, window, cx| {
                                workspace.add_panel(panel, window, cx);
                            })
                            .log_err();
                    }
                }
                if let Some(loading) = weak_loading.upgrade() {
                    loading.borrow_mut().remove(&workspace_id);
                }
            }
            .boxed_local()
            .shared();
            loading.borrow_mut().insert(workspace_id, future.clone());
            Box::pin(future)
        }
    });
    let id = {
        let mut registry = registry.borrow_mut();
        let id = registry.next_id;
        registry.next_id += 1;
        registry.factories.insert(id, factory.clone());
        id
    };
    cx.defer({
        let active = active.clone();
        move |cx| {
            if !active.get() {
                return;
            }
            for window in workspace_windows(cx) {
                window
                    .update(cx, |multi_workspace, window, cx| {
                        let workspaces: Vec<_> = multi_workspace.workspaces().cloned().collect();
                        for workspace in workspaces {
                            if workspace.read(cx).panel::<P>(cx).is_some() {
                                continue;
                            }
                            workspace.update(cx, |_, cx| {
                                let factory = factory.clone();
                                cx.spawn_in(window, async move |workspace, cx| {
                                    factory(workspace, cx.clone()).await;
                                })
                                .detach();
                            });
                        }
                    })
                    .log_err();
            }
        }
    });
    effects.effect(move |cx| {
        active.set(false);
        registry.borrow_mut().factories.remove(&id);
        for window in workspace_windows(cx) {
            window
                .update(cx, |multi_workspace, window, cx| {
                    let workspaces: Vec<_> = multi_workspace.workspaces().cloned().collect();
                    for workspace in workspaces {
                        workspace.update(cx, |workspace, cx| {
                            if let Some(panel) = workspace.panel::<P>(cx) {
                                workspace.remove_panel(&panel, window, cx);
                            }
                        });
                    }
                })
                .log_err();
        }
    });
}

/// Loads registered panels concurrently, then completes dock restoration.
pub fn initialize_panels(window: &mut Window, cx: &mut Context<Workspace>) -> Task<Result<()>> {
    let factories: Vec<_> = cx
        .try_global::<PanelFactoryRegistry>()
        .map(|registry| registry.0.borrow().factories.values().cloned().collect())
        .unwrap_or_default();
    cx.spawn_in(window, async move |workspace, cx| {
        futures::future::join_all(
            factories
                .into_iter()
                .map(|factory| factory(workspace.clone(), cx.clone())),
        )
        .await;
        workspace.update(cx, |workspace, cx| workspace.finish_dock_restoration(cx))?;
        Ok(())
    })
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

    #[gpui::test]
    fn panel_registrations_are_removed_with_their_effect_scopes(cx: &mut TestAppContext) {
        let mut first = EffectScope::default();
        let mut second = EffectScope::default();
        cx.update(|cx| {
            register_panel::<workspace::dock::test::TestPanel, _, _>(
                &mut first,
                cx,
                |_, _| async { Err(anyhow::anyhow!("unused test loader")) },
            );
            register_panel::<workspace::dock::test::TestPanel, _, _>(
                &mut second,
                cx,
                |_, _| async { Err(anyhow::anyhow!("unused test loader")) },
            );
            assert_eq!(
                cx.global::<PanelFactoryRegistry>()
                    .0
                    .borrow()
                    .factories
                    .len(),
                2
            );
            first.dispose(cx);
            assert_eq!(
                cx.global::<PanelFactoryRegistry>()
                    .0
                    .borrow()
                    .factories
                    .len(),
                1
            );
            second.dispose(cx);
            assert!(
                cx.global::<PanelFactoryRegistry>()
                    .0
                    .borrow()
                    .factories
                    .is_empty()
            );
        });
    }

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
