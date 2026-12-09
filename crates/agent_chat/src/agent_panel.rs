use crate::{
    AgentChatSettings, ContinueSavedChat, NewAgentChat, ToggleFocus,
    chat_style::{accent, ink, selected_row, text_faint, ui, wash, working_animation},
    chat_view::ChatView,
    session::{AgentSession, AgentStore, ChatListPrefs, ChatOutcome, SessionSummary},
};
use agent_harness::AgentProfileId;
use anyhow::Result;
use collections::{HashMap, HashSet};
use editor::{Editor, EditorEvent};
use gpui::{
    Action, AnimationExt as _, AnyElement, App, AsyncWindowContext, Bounds, ClickEvent,
    ClipboardItem, Context, CursorStyle, DismissEvent, EdgeFade, Element, ElementId, Entity,
    EventEmitter, FocusHandle, Focusable, FontWeight, GlobalElementId, Hsla, InspectorElementId,
    IntoElement, LayoutId, MouseButton, MouseDownEvent, ParentElement, Pixels, Point, PromptButton,
    PromptLevel, Render, RenderOnce, ScrollHandle, SharedString, Styled, Subscription, Svg,
    TextStyleRefinement, Transformation, WeakEntity, Window, anchored, deferred, div, percentage,
    point, px, rgb, svg,
};
use i18n::{n, t, tc};
use project::Project;
pub(crate) use session_list::*;
use settings::{DockSide, Settings as _};
use std::{
    cell::Cell,
    path::{Path, PathBuf},
    rc::Rc,
    time::Duration,
};
use time::OffsetDateTime;
use ui::{Clickable, ContextMenu, IconName, PopoverMenu, Toggleable, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    SaveIntent, SplitDirection, Toast, Workspace,
    dock::{DockPosition, Panel, PanelEvent},
    notifications::NotificationId,
};

mod saved_messages;
mod session_list;

const AGENT_PANEL_KEY: &str = "AgentPanel";

const SPACE_SM: f32 = 8.0;
const LIST_GAP: f32 = 2.0;
const LIST_PAD_TOP: f32 = 4.0;
const SECTION_GAP: f32 = 12.0;
const DISCLOSURE_HEADER_HEIGHT: f32 = 28.0;
const DISCLOSURE_BODY_INSET: f32 = 4.0;
pub(crate) const HEADER_CONTROL_SIZE: f32 = 29.0;
const HARNESS_ICON_SIZE: f32 = 13.0;
const COMPACT_TIME_WIDTH: f32 = 30.0;
const LABEL_FADE_BAND: f32 = 20.0;
const LIST_FADE_BAND: f32 = 24.0;
const SPINNER_PERIOD: Duration = Duration::from_millis(750);
const SPINNER_DIM: f32 = 0.1;
const SPINNER_CELL: f32 = 2.0;
const SPINNER_RING: [[f32; 2]; 3] = [[0.0, 1.0], [5.0, 2.0], [4.0, 3.0]];

pub fn init(cx: &mut App) {
    workspace::register_serializable_item::<ChatView>(cx);
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace
            .register_action(|workspace, _: &ToggleFocus, window, cx| {
                if agent_chat_enabled(cx) {
                    workspace.toggle_panel_focus::<AgentPanel>(window, cx);
                }
            })
            .register_action(|workspace, action: &NewAgentChat, window, cx| {
                if agent_chat_enabled(cx) {
                    new_chat(workspace, action.profile_id.clone(), window, cx);
                }
            })
            .register_action(|workspace, _: &ContinueSavedChat, window, cx| {
                if agent_chat_enabled(cx) {
                    crate::saved_chats::toggle(workspace, window, cx);
                }
            });
    })
    .detach();
}

pub(crate) fn agent_chat_enabled(cx: &App) -> bool {
    AgentChatSettings::get_global(cx).enabled
}

pub(crate) fn chat_roots(project: &Entity<Project>, cx: &App) -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = project
        .read(cx)
        .visible_worktrees(cx)
        .map(|worktree| worktree.read(cx).abs_path().to_path_buf())
        .collect();
    if roots.is_empty() {
        vec![paths::home_dir().clone()]
    } else {
        roots
    }
}

pub(crate) fn store_for(workspace: &Workspace, cx: &mut App) -> Entity<AgentStore> {
    AgentStore::global(workspace.app_state().languages.clone(), cx)
}

fn new_chat(
    workspace: &mut Workspace,
    kind: AgentProfileId,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if let Some(session) = create_session(workspace, kind, cx) {
        open_chat(workspace, session, window, cx);
    }
}

pub(crate) fn create_session(
    workspace: &mut Workspace,
    kind: AgentProfileId,
    cx: &mut Context<Workspace>,
) -> Option<Entity<AgentSession>> {
    let project = workspace.project().clone();
    if project.read(cx).is_via_remote_server() {
        workspace.show_toast(
            Toast::new(
                NotificationId::unique::<AgentPanel>(),
                t!("Agent chats only work in local projects for now.").to_string(),
            )
            .autohide(),
            cx,
        );
        return None;
    }
    let cwd = chat_roots(&project, cx)
        .into_iter()
        .next()
        .unwrap_or_else(|| paths::home_dir().clone());
    let store = store_for(workspace, cx);
    Some(store.update(cx, |store, cx| store.create_session(kind, cwd, cx)))
}

pub(crate) fn chat_view_for(
    workspace: &Workspace,
    session: &Entity<AgentSession>,
    cx: &App,
) -> Option<Entity<ChatView>> {
    workspace
        .items_of_type::<ChatView>(cx)
        .find(|view| {
            let view = view.read(cx);
            view.session() == session && !view.is_subagent()
        })
        .or_else(|| crate::chat_panel::docked_chat_for(workspace, session, cx))
}

pub(crate) fn open_chat(
    workspace: &mut Workspace,
    session: Entity<AgentSession>,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    open_chat_in(workspace, session, false, window, cx)
}

fn open_chat_in(
    workspace: &mut Workspace,
    session: Entity<AgentSession>,
    split: bool,
    window: &mut Window,
    cx: &mut Context<Workspace>,
) {
    if !agent_chat_enabled(cx) {
        return;
    }
    let kind = session.read(cx).kind().clone();
    let store = store_for(workspace, cx);
    store.update(cx, |store, cx| store.update_agent_if_due(&kind, cx));
    if !split && crate::chat_panel::should_open_in_panel(workspace, cx) {
        crate::chat_panel::show_chat_in_panel(workspace, session, store, window, cx);
        return;
    }
    if let Some(view) = chat_view_for(workspace, &session, cx) {
        if view.read(cx).is_docked() {
            crate::chat_panel::reveal_chat(workspace, &view, window, cx);
        } else {
            workspace.activate_item(&view, true, true, window, cx);
        }
        return;
    }
    let project = workspace.project().clone();
    let weak_workspace = cx.entity().downgrade();
    let view = cx.new(|cx| ChatView::new(session, store, project, weak_workspace, window, cx));
    if split {
        workspace.split_item(SplitDirection::Right, Box::new(view), window, cx);
    } else {
        workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
    }
}

enum Renaming {
    Chat(SharedString),
}

struct RenameField {
    target: Renaming,
    editor: Entity<Editor>,
    _subscription: Subscription,
}

struct RowMenu {
    menu: Entity<ContextMenu>,
    position: Point<Pixels>,
    _dismiss: Subscription,
}

pub struct AgentPanel {
    workspace: WeakEntity<Workspace>,
    project: Entity<Project>,
    store: Entity<AgentStore>,
    focus_handle: FocusHandle,
    search: Entity<Editor>,
    renaming: Option<RenameField>,
    row_menu: Option<RowMenu>,
    hovered_row: Option<SharedString>,
    list_scroll: ScrollHandle,
    list_model: Option<ListModel>,
    showing_saved: bool,
    _subscriptions: Vec<Subscription>,
}

impl AgentPanel {
    pub async fn load(
        workspace: WeakEntity<Workspace>,
        mut cx: AsyncWindowContext,
    ) -> Result<Entity<Self>> {
        workspace.update_in(&mut cx, |workspace, window, cx| {
            let store = store_for(workspace, cx);
            let project = workspace.project().clone();
            let workspace = cx.entity();
            cx.new(|cx| Self::new(store, project, workspace, window, cx))
        })
    }

    fn new(
        store: Entity<AgentStore>,
        project: Entity<Project>,
        workspace: Entity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let search = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_placeholder_text(&t!("Search chats…"), window, cx);
            editor.set_text_style_refinement(TextStyleRefinement {
                font_size: Some(ui(13.).into()),
                ..Default::default()
            });
            editor
        });
        let registry_changes = agent_spi::ensure_agent_registry_changes(cx);
        Self {
            _subscriptions: vec![
                cx.observe(&store, |this, _, cx| {
                    this.list_model = None;
                    cx.notify();
                }),
                cx.observe(&registry_changes, |this, _, cx| {
                    this.list_model = None;
                    cx.notify();
                }),
                cx.observe(&project, |this, project, cx| {
                    let same_roots = this
                        .list_model
                        .as_ref()
                        .is_some_and(|model| model.roots == chat_roots(&project, cx));
                    if !same_roots {
                        this.list_model = None;
                        cx.notify();
                    }
                }),
                cx.subscribe(&search, |this, _, event: &EditorEvent, cx| {
                    if matches!(event, EditorEvent::BufferEdited) {
                        this.list_model = None;
                        cx.notify();
                    }
                }),
                cx.subscribe(&workspace, |_, _, event: &workspace::Event, cx| {
                    if matches!(event, workspace::Event::ActiveItemChanged) {
                        cx.notify();
                    }
                }),
            ],
            workspace: workspace.downgrade(),
            project,
            store,
            focus_handle: cx.focus_handle(),
            search,
            renaming: None,
            row_menu: None,
            hovered_row: None,
            list_scroll: ScrollHandle::new(),
            list_model: None,
            showing_saved: false,
        }
    }

    fn open_session(&mut self, id: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let task = self
            .store
            .update(cx, |store, cx| store.open_session(&id, cx));
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let session = task.await?;
            workspace.update_in(cx, |workspace, window, cx| {
                open_chat(workspace, session, window, cx)
            })
        })
        .detach_and_log_err(cx);
    }

    fn fork(&mut self, id: SharedString, window: &mut Window, cx: &mut Context<Self>) {
        let task = self
            .store
            .update(cx, |store, cx| store.fork_session(&id, false, cx));
        let workspace = self.workspace.clone();
        cx.spawn_in(window, async move |_, cx| {
            let session = task.await?;
            workspace.update_in(cx, |workspace, window, cx| {
                open_chat_in(workspace, session, false, window, cx)
            })
        })
        .detach_and_log_err(cx);
    }

    fn close_views(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace
            .update(cx, |workspace, cx| {
                let open_views: Vec<_> = workspace
                    .items_of_type::<ChatView>(cx)
                    .filter(|view| view.read(cx).session().read(cx).metadata().id == id)
                    .collect();
                for view in open_views {
                    for pane in workspace.panes().to_vec() {
                        pane.update(cx, |pane, cx| {
                            if pane.index_for_item(&view).is_some() {
                                pane.close_item_by_id(
                                    view.entity_id(),
                                    SaveIntent::Skip,
                                    window,
                                    cx,
                                )
                                .detach_and_log_err(cx);
                            }
                        });
                    }
                }
            })
            .log_err();
    }

    fn confirm_delete(
        &mut self,
        id: SharedString,
        title: SharedString,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let answer = window.prompt(
            PromptLevel::Warning,
            &t!("Delete \"{title}\"?", title = title),
            Some(&t!(
                "The chat and its history are removed from Wu. This can't be undone."
            )),
            &[
                PromptButton::new(t!("Delete")),
                PromptButton::cancel(t!("Cancel")),
            ],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            if answer.await.ok() != Some(0) {
                return;
            }
            this.update_in(cx, |this, window, cx| {
                this.close_views(&id, window, cx);
                this.store
                    .update(cx, |store, cx| store.delete_session(&id, cx));
            })
            .log_err();
        })
        .detach();
    }

    fn start_rename(
        &mut self,
        target: Renaming,
        current: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let font_size = match target {
            Renaming::Chat(_) => ui(13.),
        };
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text_style_refinement(TextStyleRefinement {
                font_size: Some(font_size.into()),
                ..Default::default()
            });
            editor.set_text(current, window, cx);
            editor.select_all(&Default::default(), window, cx);
            editor
        });
        let subscription = cx.subscribe_in(
            &editor,
            window,
            |this, _, event: &EditorEvent, window, cx| {
                if matches!(event, EditorEvent::Blurred) {
                    this.finish_rename(true, window, cx);
                }
            },
        );
        window.focus(&editor.focus_handle(cx), cx);
        self.renaming = Some(RenameField {
            target,
            editor,
            _subscription: subscription,
        });
        cx.notify();
    }

    fn finish_rename(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(field) = self.renaming.take() else {
            return;
        };
        if save {
            let text = field.editor.read(cx).text(cx);
            self.store.update(cx, |store, cx| match &field.target {
                Renaming::Chat(id) => store.rename_session(id, text, cx),
            });
        }
        window.focus(&self.focus_handle, cx);
        cx.notify();
    }

    fn show_row_menu(
        &mut self,
        session: &SessionSummary,
        position: Point<Pixels>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id: SharedString = session.id.clone().into();
        let title = session.title.clone();
        let pinned = session.pinned;
        let native_id = session.native_session_id.clone();
        let panel = cx.entity().downgrade();
        let menu = ContextMenu::build(window, cx, move |menu, _, _| {
            let action = |panel: &WeakEntity<AgentPanel>,
                          handler: Box<
                dyn Fn(&mut AgentPanel, &mut Window, &mut Context<AgentPanel>),
            >| {
                let panel = panel.clone();
                move |window: &mut Window, cx: &mut App| {
                    panel
                        .update(cx, |panel, cx| handler(panel, window, cx))
                        .log_err();
                }
            };
            let pin_label = if pinned {
                tc!("chat", "Unpin")
            } else {
                tc!("chat", "Pin")
            };
            let menu = menu
                .entry(t!("Rename"), None, {
                    let (id, title) = (id.clone(), title.clone());
                    action(
                        &panel,
                        Box::new(move |panel, window, cx| {
                            panel.start_rename(
                                Renaming::Chat(id.clone()),
                                title.to_string(),
                                window,
                                cx,
                            )
                        }),
                    )
                })
                .entry(pin_label, None, {
                    let id = id.clone();
                    action(
                        &panel,
                        Box::new(move |panel, _, cx| {
                            panel
                                .store
                                .update(cx, |store, cx| store.set_pinned(&id, !pinned, cx))
                        }),
                    )
                })
                .separator()
                .entry(t!("Fork Chat"), None, {
                    let id = id.clone();
                    action(
                        &panel,
                        Box::new(move |panel, window, cx| panel.fork(id.clone(), window, cx)),
                    )
                });
            let menu = match native_id.clone() {
                Some(native_id) => menu.entry(t!("Copy Agent Session ID"), None, move |_, cx| {
                    cx.write_to_clipboard(ClipboardItem::new_string(native_id.clone()))
                }),
                None => menu,
            };
            menu.separator().entry(t!("Delete…"), None, {
                let (id, title) = (id.clone(), title.clone());
                action(
                    &panel,
                    Box::new(move |panel, window, cx| {
                        panel.confirm_delete(id.clone(), title.clone(), window, cx)
                    }),
                )
            })
        });
        let dismiss = cx.subscribe_in(&menu, window, |this, _, _: &DismissEvent, _, cx| {
            this.row_menu = None;
            cx.notify();
        });
        window.focus(&menu.focus_handle(cx), cx);
        self.row_menu = Some(RowMenu {
            menu,
            position,
            _dismiss: dismiss,
        });
        cx.notify();
    }

    fn new_chat_menu(&self) -> impl IntoElement {
        let workspace = self.workspace.clone();
        PopoverMenu::new("agent-panel-new-chat")
            .trigger(HeaderButton::new(
                "agent-panel-new-chat-trigger",
                IconName::Plus,
                t!("New Chat"),
            ))
            .anchor(gpui::Anchor::TopRight)
            .menu(move |window, cx| {
                let workspace = workspace.clone();
                let agents = AgentChatSettings::get_global(cx).visible_agents(cx);
                let registry = agent_spi::agent_registry(cx);
                Some(ContextMenu::build(window, cx, move |menu, _, _| {
                    let menu = agents.into_iter().fold(menu, |menu, kind| {
                        let workspace = workspace.clone();
                        let label = registry.display_name(&kind);
                        let action = new_chat_action(&kind);
                        menu.entry(label, Some(action), move |window, cx| {
                            let kind = kind.clone();
                            workspace
                                .update(cx, |workspace, cx| new_chat(workspace, kind, window, cx))
                                .log_err();
                        })
                    });
                    menu.separator().entry(
                        t!("Continue Saved Chat…"),
                        Some(ContinueSavedChat.boxed_clone()),
                        move |window, cx| {
                            workspace
                                .update(cx, |workspace, cx| {
                                    crate::saved_chats::toggle(workspace, window, cx)
                                })
                                .log_err();
                        },
                    )
                }))
            })
    }

    fn toggle_saved_messages(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.showing_saved = !self.showing_saved;
        let placeholder = if self.showing_saved {
            t!("Search saved messages…")
        } else {
            t!("Search chats…")
        };
        self.search.update(cx, |editor, cx| {
            editor.set_placeholder_text(&placeholder, window, cx)
        });
        cx.notify();
    }

    fn render_toolbar(&self, cx: &Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        v_flex()
            .flex_none()
            .child(
                h_flex()
                    .gap(px(4.))
                    .px(px(SPACE_SM))
                    .pt(px(8.))
                    .pb(px(4.))
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .h(px(HEADER_CONTROL_SIZE))
                            .gap(px(SPACE_SM))
                            .px(px(SPACE_SM))
                            .text_size(ui(13.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(colors.text.opacity(0.8))
                            .child(faded_label(
                                "agent-panel-title",
                                false,
                                if self.showing_saved {
                                    t!("Saved Messages")
                                } else {
                                    t!("Chats")
                                },
                            )),
                    )
                    .child(
                        HeaderButton::new(
                            "agent-panel-saved-messages",
                            IconName::Bookmark,
                            if self.showing_saved {
                                t!("Back to Chats")
                            } else {
                                t!("Saved Messages")
                            },
                        )
                        .toggle_state(self.showing_saved)
                        .on_click(
                            cx.listener(|this, _, window, cx| {
                                this.toggle_saved_messages(window, cx)
                            }),
                        ),
                    )
                    .child(self.new_chat_menu()),
            )
            .child(
                div().px(px(SPACE_SM)).pb(px(4.)).child(
                    h_flex()
                        .gap(px(SPACE_SM))
                        .px(px(10.))
                        .py(px(6.))
                        .rounded(px(7.))
                        .bg(ink(0.04, cx))
                        .text_size(ui(13.))
                        .child(glyph(IconName::AgentMagnifer, 16., colors.text_muted))
                        .child(div().flex_1().min_w_0().child(self.search.clone())),
                ),
            )
    }

    fn render_empty_state(&self, cx: &Context<Self>) -> impl IntoElement {
        let colors = cx.theme().colors();
        let text = colors.text;
        let hover = colors.element_hover;
        let registry = agent_spi::agent_registry(cx);
        let agents = AgentChatSettings::get_global(cx).visible_agents(cx);
        let only_one = agents.len() == 1;
        let new_chat_button = |kind: AgentProfileId| {
            let workspace = self.workspace.clone();
            let label = registry.display_name(&kind);
            let icon = registry.icon(&kind);
            let tint = registry.brand_rgb(&kind).map(|hex| rgb(hex).into());
            let button_id = SharedString::from(format!("agent-panel-empty-{}", kind.as_str()));
            h_flex()
                .id(button_id)
                .w_full()
                .h(px(32.))
                .gap(px(SPACE_SM))
                .px(px(10.))
                .rounded(px(7.))
                .border_1()
                .border_color(ink(0.06, cx))
                .bg(ink(0.04, cx))
                .text_size(ui(13.))
                .text_color(text)
                .cursor_pointer()
                .hover(move |style| style.bg(hover))
                .on_click(move |_, window, cx| {
                    let kind = kind.clone();
                    workspace
                        .update(cx, |workspace, cx| new_chat(workspace, kind, window, cx))
                        .log_err();
                })
                .child(glyph(icon, 16., tint.unwrap_or(text)))
                .child(if only_one {
                    t!("New {agent} chat", agent = label)
                } else {
                    label
                })
        };
        v_flex()
            .size_full()
            .items_center()
            .justify_center()
            .px(px(SPACE_SM * 2.))
            .pb(px(40.))
            .child(glyph(IconName::AgentChatRoundLine, 28., text_faint(cx)))
            .child(
                div()
                    .pt(px(10.))
                    .text_size(ui(13.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text)
                    .child(t!("No chats yet")),
            )
            .child(
                div()
                    .pt(px(2.))
                    .text_size(ui(12.))
                    .text_color(text_faint(cx))
                    .child(t!("Start one with an agent.")),
            )
            .child(
                v_flex()
                    .w_full()
                    .max_w(px(220.))
                    .pt(px(16.))
                    .gap(px(6.))
                    .children(agents.iter().map(|kind| new_chat_button(kind.clone()))),
            )
    }

    fn active_chat_id(&self, cx: &App) -> Option<String> {
        let workspace = self.workspace.upgrade()?;
        let workspace = workspace.read(cx);
        let view = workspace
            .active_item(cx)
            .and_then(|item| item.downcast::<ChatView>())
            .or_else(|| crate::chat_panel::visible_chat(workspace, cx))?;
        let id = view.read(cx).session().read(cx).metadata().id.clone();
        Some(id)
    }

    fn rename_field(&self, editor: &Entity<Editor>, cx: &Context<Self>) -> AnyElement {
        div()
            .flex_1()
            .min_w_0()
            .h(px(21.))
            .my(px(-2.))
            .px(px(4.))
            .flex()
            .items_center()
            .rounded(px(4.))
            .border_1()
            .border_color(accent(cx))
            .bg(ink(0.03, cx))
            .text_color(cx.theme().colors().text)
            .cursor_text()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_action(cx.listener(|this, _: &menu::Confirm, window, cx| {
                this.finish_rename(true, window, cx)
            }))
            .on_action(cx.listener(|this, _: &menu::Cancel, window, cx| {
                this.finish_rename(false, window, cx)
            }))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .child(editor.clone()),
            )
            .into_any_element()
    }

    fn row_action(
        &self,
        session_id: &SharedString,
        action: RowAction,
        compact: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let colors = cx.theme().colors();
        let text_muted = colors.text_muted;
        let (key, icon, text, show_label, icon_color) = match action {
            RowAction::Pin { pinned } => (
                "pin",
                IconName::AgentPin,
                if pinned {
                    tc!("chat", "Unpin")
                } else {
                    tc!("chat", "Pin")
                },
                false,
                if pinned { colors.text } else { text_muted },
            ),
        };
        let rest = wash(0.10, cx);
        let pressed = wash(0.18, cx);
        let id = session_id.clone();
        h_flex()
            .id(SharedString::from(format!(
                "agent-session-{key}-{session_id}"
            )))
            .flex_none()
            .h(px(18.))
            .gap(px(4.))
            .cursor_pointer()
            .map(|this| {
                if compact {
                    this.w(px(18.)).justify_center()
                } else {
                    this.px(px(4.))
                        .rounded(px(5.))
                        .bg(rest)
                        .hover(move |style| style.bg(pressed))
                }
            })
            .child(glyph(
                icon,
                if compact { HARNESS_ICON_SIZE } else { 11. },
                icon_color,
            ))
            .when(show_label, |this| {
                this.child(
                    div()
                        .text_size(ui(10.))
                        .text_color(text_muted)
                        .child(text.clone()),
                )
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_click(cx.listener(move |this, _, _, cx| {
                cx.stop_propagation();
                this.hovered_row = None;
                this.store.update(cx, |store, cx| match action {
                    RowAction::Pin { pinned } => store.set_pinned(&id, !pinned, cx),
                });
            }))
            .tooltip(Tooltip::text(text))
            .into_any_element()
    }

    fn render_session(
        &self,
        row: &RowModel,
        compact: bool,
        selected: bool,
        cx: &Context<Self>,
    ) -> AnyElement {
        let session = &row.session;
        let id = row.id.clone();
        let colors = cx.theme().colors();
        let text = colors.text;
        let subline = colors.text_muted.opacity(0.5);
        let time_color = colors.text_muted.opacity(0.8);
        let hovered = self.hovered_row.as_ref() == Some(&id);
        let status = RowStatus::of(session);
        let status_color = status.color(cx);
        let time_ago = row.time_ago.clone();
        let branch = row.branch.clone();
        let row_height = row_height(compact, branch.is_some());
        let renaming = self.renaming.as_ref().filter(
            |field| matches!(&field.target, Renaming::Chat(renaming_id) if *renaming_id == id),
        );
        let title = session.title.clone();
        let menu_session = session.clone();
        let status_glyph = || -> AnyElement {
            match status {
                RowStatus::Working => mini_spinner(row.spinner_id.clone(), cx).into_any_element(),
                RowStatus::Done => {
                    glyph(IconName::AgentCheck, 11., status_color).into_any_element()
                }
                _ => div()
                    .size(px(6.))
                    .flex_none()
                    .rounded_full()
                    .bg(status_color)
                    .into_any_element(),
            }
        };
        let compact_status = compact.then(|| {
            div()
                .size(px(HARNESS_ICON_SIZE))
                .flex_none()
                .flex()
                .items_center()
                .justify_center()
                .child(status_glyph())
        });
        let corner_body: AnyElement = if hovered {
            h_flex()
                .gap(px(4.))
                .when(!compact, |this| this.mr(px(-4.)))
                .child(self.row_action(
                    &id,
                    RowAction::Pin {
                        pinned: session.pinned,
                    },
                    compact,
                    cx,
                ))
                .into_any_element()
        } else {
            match status.label() {
                Some(label) => h_flex()
                    .gap(px(4.))
                    .child(status_glyph())
                    .child(
                        div()
                            .text_size(ui(10.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(status_color)
                            .child(label),
                    )
                    .into_any_element(),
                None => div()
                    .text_size(ui(10.))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(time_color)
                    .child(time_ago.clone())
                    .into_any_element(),
            }
        };
        let mut corner = Some(
            div()
                .flex_none()
                .h(px(14.))
                .flex()
                .items_center()
                .text_color(subline)
                .child(corner_body),
        );
        let registry = agent_spi::agent_registry(cx);
        let harness_icon = registry.icon(&session.kind);
        let harness_tint: Option<Hsla> =
            registry.brand_rgb(&session.kind).map(|hex| rgb(hex).into());
        let title_content = match renaming {
            Some(field) => self.rename_field(&field.editor, cx),
            None => faded_label(
                row.title_id.clone(),
                true,
                div().text_size(ui(13.)).line_height(px(17.)).child(title),
            )
            .into_any_element(),
        };
        let hover_bg = if selected {
            selected_row(cx)
        } else {
            colors.element_hover
        };
        let rest_text = if selected { text } else { text.opacity(0.8) };
        let row_element = div()
            .id(row.row_id.clone())
            .h(px(row_height))
            .flex()
            .flex_col()
            .gap(px(2.))
            .rounded(px(8.))
            .px(px(SPACE_SM))
            .py(px(6.))
            .text_color(rest_text)
            .when(selected, |this| this.bg(selected_row(cx)))
            .hover(move |style| style.bg(hover_bg).text_color(text))
            .cursor_pointer()
            .on_hover(cx.listener({
                let id = id.clone();
                move |this, hovered: &bool, _, cx| {
                    if *hovered {
                        if this.hovered_row.as_ref() != Some(&id) {
                            this.hovered_row = Some(id.clone());
                            cx.notify();
                        }
                    } else if this.hovered_row.as_ref() == Some(&id) {
                        this.hovered_row = None;
                        cx.notify();
                    }
                }
            }))
            .on_click(cx.listener({
                let id = id.clone();
                move |this, _, window, cx| this.open_session(id.clone(), window, cx)
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    this.show_row_menu(&menu_session, event.position, window, cx)
                }),
            )
            .child(
                h_flex()
                    .w_full()
                    .gap(px(if compact { 4. } else { SPACE_SM }))
                    .children(compact_status)
                    .child(glyph(
                        harness_icon,
                        HARNESS_ICON_SIZE,
                        harness_tint.map_or(colors.text_muted, |tint| tint.opacity(0.8)),
                    ))
                    .child(title_content)
                    .when(!compact || hovered, |this| this.children(corner.take()))
                    .when(compact, |this| {
                        this.child(
                            div()
                                .w(px(COMPACT_TIME_WIDTH))
                                .flex_none()
                                .whitespace_nowrap()
                                .text_right()
                                .text_size(ui(11.))
                                .text_color(time_color)
                                .child(time_ago.clone()),
                        )
                    }),
            )
            .when_some(branch.filter(|_| !compact), |this, branch| {
                this.child(
                    h_flex()
                        .w_full()
                        .gap(px(4.))
                        .child(glyph(IconName::AgentGitBranch, 11., subline))
                        .child(faded_label(
                            row.branch_id.clone(),
                            false,
                            div()
                                .text_size(ui(11.))
                                .line_height(px(14.))
                                .text_color(subline)
                                .child(branch),
                        ))
                        .child(div().flex_1().min_w_0()),
                )
            });
        if row.nested {
            div()
                .pl(px(HARNESS_ICON_SIZE + SPACE_SM))
                .child(row_element)
                .into_any_element()
        } else {
            row_element.into_any_element()
        }
    }

    fn section_header(&self, group: &GroupModel, cx: &Context<Self>) -> AnyElement {
        let colors = cx.theme().colors();
        let faint = colors.text_muted.opacity(0.5);
        let key = group.key.clone();
        let collapsed = group.collapsed;
        let label_element = faded_label(
            group.label_id.clone(),
            false,
            div()
                .text_size(ui(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(faint)
                .child(group.label.clone()),
        );
        h_flex()
            .id(key.clone())
            .h(px(DISCLOSURE_HEADER_HEIGHT))
            .px(px(SPACE_SM))
            .gap(px(SPACE_SM))
            .cursor_pointer()
            .child(label_element)
            .child(div().flex_1())
            .child(disclosure_chevron(!collapsed, faint))
            .on_click(cx.listener(move |this, _, _, cx| {
                let key = key.to_string();
                this.store.update(cx, |store, cx| {
                    store.update_list_prefs(
                        |prefs| {
                            if let Some(position) =
                                prefs.collapsed_sections.iter().position(|id| *id == key)
                            {
                                prefs.collapsed_sections.remove(position);
                            } else {
                                prefs.collapsed_sections.push(key);
                            }
                        },
                        cx,
                    )
                })
            }))
            .into_any_element()
    }

    fn matches_search(session: &SessionSummary, query: &str) -> bool {
        if query.is_empty() {
            return true;
        }
        let project = session
            .project_root
            .file_name()
            .map(|name| name.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        session.title.to_lowercase().contains(query)
            || project.contains(query)
            || session
                .branch
                .as_ref()
                .is_some_and(|branch| branch.to_lowercase().contains(query))
    }

    fn build_list_model(&self, now: i64, cx: &App) -> ListModel {
        let roots = chat_roots(&self.project, cx);
        let store = self.store.read(cx);
        let prefs = store.list_prefs();
        let query = self.search.read(cx).text(cx).trim().to_lowercase();
        let searching = !query.is_empty();
        let in_roots = store.sessions_in(&roots, cx);
        let has_any = !in_roots.is_empty();
        let sessions: Vec<Rc<SessionSummary>> = in_roots
            .into_iter()
            .filter(|session| Self::matches_search(session, &query))
            .map(Rc::new)
            .collect();
        let groups: Vec<GroupModel> = layout_list(&sessions, prefs, searching)
            .active
            .into_iter()
            .enumerate()
            .map(|(index, group)| GroupModel::new(group, index > 0, now))
            .collect();
        let row_ids = groups
            .iter()
            .flat_map(|group| group.rows.iter().map(|row| row.id.clone()))
            .collect();
        ListModel {
            roots,
            language: i18n::language(),
            has_any,
            searching,
            compact: prefs.compact_rows,
            groups,
            row_ids,
        }
    }

    fn refresh_list_model(&mut self, now: i64, cx: &App) {
        let language = i18n::language();
        if self
            .list_model
            .as_ref()
            .is_none_or(|model| model.language != language)
        {
            self.list_model = Some(self.build_list_model(now, cx));
        }
        let Some(model) = &mut self.list_model else {
            return;
        };
        model.refresh_time_labels(now);
        if self
            .hovered_row
            .as_ref()
            .is_some_and(|id| !model.row_ids.contains(id))
        {
            self.hovered_row = None;
        }
    }

    fn render_list(&self, model: &ListModel, cx: &Context<Self>) -> AnyElement {
        let active: Option<AnyElement> = if model.groups.is_empty() {
            Some(
                div()
                    .px(px(SPACE_SM))
                    .pb(px(SPACE_SM))
                    .text_size(ui(12.))
                    .text_color(text_faint(cx))
                    .child(if model.searching {
                        t!("No matching chats")
                    } else {
                        t!("No chats yet")
                    })
                    .into_any_element(),
            )
        } else {
            let active_id = self.active_chat_id(cx);
            Some(
                v_flex()
                    .gap(px(LIST_GAP))
                    .pb(px(SPACE_SM))
                    .children(model.groups.iter().map(|group| {
                        self.render_group(group, model.compact, active_id.as_deref(), cx)
                    }))
                    .into_any_element(),
            )
        };
        faded_list(
            &self.list_scroll,
            v_flex()
                .id("agent-sessions")
                .size_full()
                .overflow_y_scroll()
                .track_scroll(&self.list_scroll)
                .px(px(SPACE_SM))
                .pt(px(LIST_PAD_TOP))
                .children(active),
        )
        .into_any_element()
    }

    fn render_group(
        &self,
        group: &GroupModel,
        compact: bool,
        active_id: Option<&str>,
        cx: &Context<Self>,
    ) -> AnyElement {
        let header = self.section_header(group, cx);
        let section = v_flex()
            .id(group.section_id.clone())
            .w_full()
            .rounded(px(8.))
            .child(header)
            .when(!group.rows.is_empty(), |this| {
                this.child(
                    v_flex()
                        .w_full()
                        .pt(px(DISCLOSURE_BODY_INSET))
                        .gap(px(LIST_GAP))
                        .children(group.rows.iter().map(|row| {
                            let selected = active_id == Some(row.session.id.as_str());
                            self.render_session(row, compact, selected, cx)
                        })),
                )
            });
        div()
            .w_full()
            .when(group.top_gap, |this| this.pt(px(SECTION_GAP)))
            .child(section)
            .into_any_element()
    }
}

impl EventEmitter<PanelEvent> for AgentPanel {}

impl Focusable for AgentPanel {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for AgentPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let body: AnyElement = if self.showing_saved {
            self.render_saved_messages(cx)
        } else {
            self.refresh_list_model(OffsetDateTime::now_utc().unix_timestamp(), cx);
            match &self.list_model {
                Some(model) if model.has_any => self.render_list(model, cx),
                _ => self.render_empty_state(cx).into_any_element(),
            }
        };
        v_flex()
            .id("agent-panel")
            .key_context("AgentPanel")
            .track_focus(&self.focus_handle)
            .size_full()
            .bg(cx.theme().colors().panel_background)
            .child(self.render_toolbar(cx))
            .child(div().flex_1().min_h_0().child(body))
            .when_some(self.row_menu.as_ref(), |this, row_menu| {
                this.child(
                    deferred(
                        anchored()
                            .position(row_menu.position)
                            .anchor(gpui::Anchor::TopLeft)
                            .child(row_menu.menu.clone()),
                    )
                    .with_priority(1),
                )
            })
    }
}

impl Panel for AgentPanel {
    fn persistent_name() -> &'static str {
        "Agent Panel"
    }

    fn panel_key() -> &'static str {
        AGENT_PANEL_KEY
    }

    fn position(&self, _: &Window, cx: &App) -> DockPosition {
        match AgentChatSettings::get_global(cx).dock {
            DockSide::Left => DockPosition::Left,
            DockSide::Right => DockPosition::Right,
        }
    }

    fn position_is_valid(&self, position: DockPosition) -> bool {
        matches!(position, DockPosition::Left | DockPosition::Right)
    }

    fn set_position(&mut self, position: DockPosition, _: &mut Window, cx: &mut Context<Self>) {
        let dock = match position {
            DockPosition::Left | DockPosition::Bottom => DockSide::Left,
            DockPosition::Right => DockSide::Right,
        };
        settings::update_settings_file(<dyn fs::Fs>::global(cx), cx, move |content, _| {
            content
                .namespace_mut::<crate::agent_chat_settings::AgentChatSettingsContent>()
                .dock = Some(dock);
        });
    }

    fn default_size(&self, _: &Window, _: &App) -> Pixels {
        px(300.)
    }

    fn icon(&self, _: &Window, cx: &App) -> Option<IconName> {
        agent_chat_enabled(cx).then_some(IconName::AgentBot)
    }

    fn icon_tooltip(&self, _: &Window, _: &App) -> Option<&'static str> {
        Some(n!("Agent Chats"))
    }

    fn toggle_action(&self) -> Box<dyn Action> {
        Box::new(ToggleFocus)
    }

    fn activation_priority(&self) -> u32 {
        8
    }

    fn enabled(&self, cx: &App) -> bool {
        agent_chat_enabled(cx)
    }

    fn set_active(&mut self, active: bool, _: &mut Window, cx: &mut Context<Self>) {
        if active && !agent_chat_enabled(cx) {
            cx.emit(PanelEvent::Close);
        }
    }
}

#[cfg(test)]
mod tests;
