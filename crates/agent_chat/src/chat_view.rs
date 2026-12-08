mod attachments;
mod background_tasks;
mod completion;
mod composer;
mod dictation;
mod diff_view;
mod image_viewer;
mod links;
mod markdown_styles;
mod mermaid;
mod outline;
mod persistence;
mod queue_panel;
mod render_helpers;
mod search;
mod side_pane;
mod todo_panel;
mod tool_rows;
mod transcript;
mod transcript_rows;

pub(crate) use render_helpers::code_font;
use render_helpers::*;
use transcript::*;

use crate::agent_chat_settings::AgentChatSendKey;
use crate::{
    AgentChatSettings, MoveChatToPanel, MoveChatToTab, RenameChat, Send, Stop, SubmitAnswer,
    chat_style::{
        Chip, accent, flavour_seed, flavour_word, format_elapsed, gradient_spinner, hairline, ink,
        mix, page, text_faint, ui, wash, working_animation,
    },
    model_picker::{ModelPicker, Selection, agent_icon},
    session::{AgentSession, AgentStore, Entry, PendingQuestion, Prompt, ToolEntry, ToolStatus},
    slash_commands::{CommandToken, app_command_for_text, contributed_command_for_text},
    usage_rings::{ContextCard, UsageCard, context_chip, usage_chip},
};
use agent_harness::{ToolCall, UserInputAnswer, UserInputQuestion, view};
use collections::{HashMap, HashSet};
use editor::{Editor, EditorEvent};
use gpui::ExternalPaths;
use gpui::Font;
#[cfg(test)]
use gpui::ListOffset;
use gpui::{
    Anchor, Animation, AnimationExt as _, AnyElement, App, Bounds, ClipboardItem, ContentMask,
    Context, Entity, EventEmitter, FillOptions, FillRule, FocusHandle, Focusable, FontWeight, Hsla,
    IntoElement, KeyContext, ObjectFit, ParentElement, PathBuilder, PathStyle, Pixels, Point,
    Render, ScrollHandle, SharedString, StyleRefinement, Styled, Subscription, Svg, Task,
    TextAlign, TextRun, TextStyleRefinement, Transformation, UnderlineStyle, WeakEntity, Window,
    canvas, div, ease_out_quint, img, percentage, point, px, radians, size, svg,
};
use gpui::{FollowMode, ListAlignment, ListState, list};
use i18n::{t, tc};
use markdown::{
    CodeBlockRenderer, HeadingLevelStyles, Markdown, MarkdownElement, MarkdownFont,
    MarkdownOptions, MarkdownStyle, TABLE_GROUP, TableActionsFn, parser::CodeBlockKind,
};
use mermaid_render::{Diagram, DiagramTheme, MermaidDiagrams};
use project::Project;
use settings::Settings as _;
use std::time::Instant;
use std::{
    cell::Cell,
    ops::Range,
    rc::Rc,
    {sync::Arc, time::Duration},
};
use theme::ActiveTheme as _;
use theme_settings::ThemeSettings;
use ui::{Icon, IconName, IconSize, Label, PopoverMenu, PopoverMenuHandle, Tooltip, prelude::*};
use util::ResultExt as _;
use workspace::{
    DraggedSelection, Workspace,
    item::{Item, ItemEvent, TabContentParams},
};

const CONTENT_WIDTH: f32 = 736.;
const COMPOSER_WIDTH: f32 = CONTENT_WIDTH + 32.;
const SIDE_GUTTER: f32 = 48.;
const LIST_OVERDRAW: f32 = 1200.;
const SCROLL_BUTTON_THRESHOLD: f32 = 320.;
const AT_BOTTOM: f32 = 2.;
const COMPOSER_RADIUS: f32 = 26.;
const DOCKED_COMPOSER_RADIUS: f32 = 22.;
const SEND_BUTTON_SIZE: f32 = 28.;
const USER_COLLAPSED_LINES: usize = 5;
const USER_COLLAPSE_CHARS: usize = 400;
const USER_LINE_HEIGHT: f32 = 22.;
const USER_TOGGLE_GAP: f32 = 8.;
const ATTACHMENT_THUMB_WIDTH: f32 = 112.;
const ATTACHMENT_THUMB_HEIGHT: f32 = 80.;
const GENERATED_IMAGE_MAX_WIDTH: f32 = 512.;
const GENERATED_IMAGE_MAX_HEIGHT: f32 = 420.;
const SPACE_SM: f32 = 8.;
const SPACE_MD: f32 = 12.;
const SPACE_LG: f32 = 16.;
const FIRST_ROW_BREATHING_ROOM: f32 = 10.;
const TRANSCRIPT_BOTTOM_PAD: f32 = 32.;
const REVEALED_HIGHLIGHT_PAD: f32 = 10.;
const MD_BLOCK_GAP: f32 = 12.;
const TREE_ROW_HEIGHT: f32 = 32.;
const TREE_GUTTER: f32 = 48.;
const TREE_TRUNK_X: f32 = 12.5;
const TREE_BEND_RADIUS: f32 = 6.;
const TREE_BRANCH_END_X: f32 = 28.;
const TREE_ICON_LEFT: f32 = 32.;
const TREE_ICON_SIZE: f32 = 16.;
const TREE_TEXT_GAP: f32 = 8.;
const CHIP_HEIGHT: f32 = 38.;
const CHIP_CARD_HEIGHT: f32 = 30.;
const CHIP_HEADER_HEIGHT: f32 = CHIP_CARD_HEIGHT - 2.;
const CHIPS_TOP_PAD: f32 = 2.;
const TOOL_GROUP_HEADER_HEIGHT: f32 = 26.;
const GROUP_CHEVRON_WIDTH: f32 = 22.;
const GROUP_HEADER_GAP: f32 = 6.;
const TOOL_TEXT_SIZE: f32 = 12.;
const THOUGHT_BODY_SIZE: f32 = 15.;
const THOUGHT_CODE_SIZE: f32 = 14.;
const TOOL_LINE_HEIGHT: f32 = 18.;
const TOOL_SHIMMER_HALF_WIDTH: f32 = 0.36;
const TOOL_SHIMMER_STRIP_WIDTH: f32 = 2.;
const DETAIL_SEPARATOR: f32 = 1.;
const BLOB_AFFORDANCE_HEIGHT: f32 = 24.;
const CALL_WRAP_COLUMNS: usize = 80;
const OUTPUT_MAX_LINES: usize = 24;
const OUTPUT_LINE_HEIGHT: f32 = 18.;
const CODE_HEADER_HEIGHT: f32 = 28.;
const CODE_ACTION_SIZE: f32 = 22.;
const DIAGRAM_MAX_HEIGHT: f32 = 480.;
const SUBAGENT_SPINNER_CELL: f32 = 2.;
const SUBAGENT_SPINNER_DIM: f32 = 0.1;
const SUBAGENT_SPINNER_PERIOD: Duration = Duration::from_millis(750);
const COPIED_FEEDBACK: Duration = Duration::from_millis(1200);
const DOWNLOADED_FEEDBACK: Duration = Duration::from_secs(3);
const REVEALED_HIGHLIGHT: Duration = Duration::from_secs(2);
const AUTO_ADVANCE: Duration = Duration::from_millis(220);
const USAGE_POLL_INTERVAL: Duration = Duration::from_secs(5 * 60);
const SEARCH_REFRESH_DELAY: Duration = Duration::from_millis(250);
const GROUP_SHIMMER: Duration = Duration::from_millis(3400);
const FADE_IN: Duration = Duration::from_millis(260);
const GLIDE: Duration = Duration::from_millis(280);
const GLIDE_FRAME: Duration = Duration::from_millis(16);

#[derive(Clone)]
struct SubagentRef {
    id: String,
    title: SharedString,
}

pub struct ChatView {
    session: Entity<AgentSession>,
    subagent: Option<SubagentRef>,
    host: Option<WeakEntity<ChatView>>,
    docked: bool,
    side_pane: Option<side_pane::SidePane>,
    side_pane_openings: usize,
    _side_pane_load: Task<()>,
    workspace: WeakEntity<Workspace>,
    focus_handle: FocusHandle,
    store: Entity<AgentStore>,
    project: Entity<Project>,
    composer: Entity<Editor>,
    list: ListState,
    transcript: Transcript,
    hovered_row: Option<Row>,
    frame_message_style: Option<MarkdownStyle>,
    scanned_entries: usize,
    scanned_regroups: usize,
    scanned_tail: Option<(gpui::EntityId, usize)>,
    latest_todo: Option<usize>,
    tab_state: Option<TabState>,
    search_refresh_pending: bool,
    _search_refresh: Task<()>,
    has_rendered: bool,
    update_check_due: bool,
    window_active: bool,
    images: Entity<image_viewer::ChatImageCache>,
    show_scroll_button: bool,
    expanded_rows: HashSet<String>,
    group_overrides: HashMap<String, bool>,
    expanded_users: HashSet<usize>,
    expanded_questions: HashSet<String>,
    user_markdown: HashMap<usize, Entity<Markdown>>,
    parse_watchers: HashMap<gpui::EntityId, Subscription>,
    selected_options: HashMap<String, Vec<String>>,
    question_pages: HashMap<String, usize>,
    answer_editors: HashMap<String, (Entity<Editor>, Subscription)>,
    question_focus: FocusHandle,
    command_menu: Option<completion::CompletionMenu>,
    mention_results: Vec<completion::MentionItem>,
    _mention_search: Task<()>,
    context_results: Vec<completion::ContextRow>,
    _context_search: Task<()>,
    _context_fetch: Task<()>,
    composer_skills: Vec<agent_harness::SkillRef>,
    attachments: Vec<std::path::PathBuf>,
    lightbox: Option<image_viewer::Lightbox>,
    generated_image_layouts: std::cell::RefCell<HashMap<std::path::PathBuf, Option<(Pixels, f32)>>>,
    diff_cache: std::cell::RefCell<HashMap<String, Arc<diff_view::FileDiffView>>>,
    diff_tasks: std::cell::RefCell<Vec<Task<()>>>,
    full_output: HashSet<String>,
    dictation: dictation::DictationState,
    dictation_model_ready: std::cell::Cell<Option<bool>>,
    _dictation_levels: Task<()>,
    _dictation_events: Task<()>,
    _dictation_download: Task<()>,
    _glide: Task<()>,
    contributed_command: Task<()>,
    container_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    root_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    painted_rows: Rc<std::cell::RefCell<HashMap<Row, Bounds<Pixels>>>>,
    this: WeakEntity<ChatView>,
    rename_editor: Option<Entity<Editor>>,
    _rename_subscription: Option<Subscription>,
    background_ticking: bool,
    _background_tick: Task<()>,
    search: search::SearchState,
    outline_hover: Option<usize>,
    expanded_work: HashSet<usize>,
    todo_panel: todo_panel::TodoPanelState,
    known_paths: HashMap<std::path::PathBuf, links::PathState>,
    next_path_recheck: Option<Instant>,
    link_menu: Option<links::LinkMenu>,
    diagrams: Entity<MermaidDiagrams>,
    diagram_theme: Option<(Arc<theme::Theme>, DiagramTheme)>,
    diagram_images: HashMap<u64, Arc<gpui::Image>>,
    diagram_sources: HashSet<String>,
    diagram_generation: usize,
    diagram_sources_shown: HashSet<String>,
    editing_queued: Option<queue_panel::QueuedEdit>,
    lightbox_focus: FocusHandle,
    attachment_error: Option<SharedString>,
    staging_count: usize,
    dismissed_command: Option<CommandToken>,
    command_scroll: ScrollHandle,
    model_picker: PopoverMenuHandle<ModelPicker>,
    copied: Option<SharedString>,
    revealed_turn: Option<usize>,
    flavour_seed: u64,
    _copied_reset: Task<()>,
    _revealed_reset: Task<()>,
    _auto_advance: Task<()>,
    _poll_usage: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl ChatView {
    pub fn new(
        session: Entity<AgentSession>,
        store: Entity<AgentStore>,
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::build(session, None, store, project, workspace, window, cx)
    }

    fn build(
        session: Entity<AgentSession>,
        subagent: Option<SubagentRef>,
        store: Entity<AgentStore>,
        project: Entity<Project>,
        workspace: WeakEntity<Workspace>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let flavour = flavour_seed(&session.read(cx).metadata().id);
        let composer = cx.new(|cx| {
            let mut editor = Editor::auto_height(1, 10, window, cx);
            editor.set_placeholder_text(
                &t!("Ask the agent. @ for files, / for commands"),
                window,
                cx,
            );
            editor.set_bar_cursor_width(px(1.), cx);
            editor.set_text_style_refinement(TextStyleRefinement {
                font_size: Some(ui(14.).into()),
                line_height: Some(ui(22.75).into()),
                ..Default::default()
            });
            editor
        });
        let markdown = store.read(cx).languages().language_for_name("Markdown");
        cx.spawn({
            let composer = composer.clone();
            async move |_, cx| {
                let Some(markdown) = markdown.await.log_err() else {
                    return;
                };
                composer.update(cx, |editor, cx| {
                    if let Some(buffer) = editor.buffer().read(cx).as_singleton() {
                        buffer.update(cx, |buffer, cx| buffer.set_language(Some(markdown), cx));
                    }
                });
            }
        })
        .detach();
        let list = ListState::new(0, ListAlignment::Top, px(LIST_OVERDRAW));
        list.set_follow_mode(FollowMode::Tail);
        let diagrams = cx.new(|_| MermaidDiagrams::default());
        let images = image_viewer::ChatImageCache::new(cx);
        let subscriptions = vec![
            cx.observe_in(&session, window, |this, session, window, cx| {
                if session.read(cx).is_deleted() {
                    cx.emit(ItemEvent::CloseItem);
                    return;
                }
                this.sync_transcript(cx);
                this.schedule_search_refresh(cx);
                if this.subagent.is_none() {
                    this.sync_answer_editors(window, cx);
                }
                this.sync_tab(cx);
                cx.notify();
            }),
            cx.subscribe(&composer, |this, _, event: &EditorEvent, cx| match event {
                EditorEvent::BufferEdited => {
                    this.update_command_menu(cx);
                    cx.notify();
                }
                EditorEvent::SelectionsChanged { .. } => this.update_command_menu(cx),
                _ => {}
            }),
            cx.on_release(|this, cx| {
                this.clear_search_highlights(cx);
                this.release_diagram_images(cx);
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                this.window_active = window.is_window_active();
                if this.window_active && this.has_rendered && this.subagent.is_none() {
                    let kind = this.session.read(cx).kind().clone();
                    this.store
                        .update(cx, |store, cx| store.refresh_plan_usage(&kind, false, cx));
                }
                cx.notify();
            }),
            cx.observe(&store, |this, _, cx| {
                if this.subagent.is_none() {
                    this.pin_default_settings(cx);
                }
                cx.notify();
            }),
            cx.observe(&diagrams, |this, _, cx| {
                this.track_diagram_images(cx);
                cx.notify();
            }),
        ];
        let mut view = Self {
            session,
            subagent,
            host: None,
            docked: false,
            side_pane: None,
            side_pane_openings: 0,
            _side_pane_load: Task::ready(()),
            workspace,
            focus_handle: cx.focus_handle(),
            store,
            project,
            composer,
            list,
            transcript: Transcript::default(),
            hovered_row: None,
            frame_message_style: None,
            scanned_entries: 0,
            scanned_regroups: 0,
            scanned_tail: None,
            latest_todo: None,
            tab_state: None,
            search_refresh_pending: false,
            _search_refresh: Task::ready(()),
            has_rendered: false,
            update_check_due: false,
            window_active: window.is_window_active(),
            images,
            show_scroll_button: false,
            expanded_rows: HashSet::default(),
            group_overrides: HashMap::default(),
            expanded_users: HashSet::default(),
            expanded_questions: HashSet::default(),
            user_markdown: HashMap::default(),
            parse_watchers: HashMap::default(),
            selected_options: HashMap::default(),
            question_pages: HashMap::default(),
            answer_editors: HashMap::default(),
            question_focus: cx.focus_handle(),
            command_menu: None,
            mention_results: Vec::new(),
            _mention_search: Task::ready(()),
            context_results: Vec::new(),
            _context_search: Task::ready(()),
            _context_fetch: Task::ready(()),
            composer_skills: Vec::new(),
            attachments: Vec::new(),
            lightbox: None,
            generated_image_layouts: Default::default(),
            diff_cache: Default::default(),
            diff_tasks: Default::default(),
            full_output: HashSet::default(),
            dictation: dictation::DictationState::Idle,
            dictation_model_ready: Default::default(),
            _dictation_levels: Task::ready(()),
            _dictation_events: Task::ready(()),
            _dictation_download: Task::ready(()),
            _glide: Task::ready(()),
            contributed_command: Task::ready(()),
            container_bounds: Default::default(),
            root_bounds: Default::default(),
            painted_rows: Default::default(),
            this: cx.entity().downgrade(),
            rename_editor: None,
            _rename_subscription: None,
            background_ticking: false,
            _background_tick: Task::ready(()),
            search: Default::default(),
            outline_hover: None,
            expanded_work: HashSet::default(),
            todo_panel: Default::default(),
            known_paths: HashMap::default(),
            next_path_recheck: None,
            link_menu: None,
            diagrams,
            diagram_theme: None,
            diagram_images: HashMap::default(),
            diagram_sources: HashSet::default(),
            diagram_generation: 0,
            diagram_sources_shown: HashSet::default(),
            editing_queued: None,
            lightbox_focus: cx.focus_handle(),
            attachment_error: None,
            staging_count: 0,
            dismissed_command: None,
            command_scroll: ScrollHandle::new(),
            model_picker: PopoverMenuHandle::default(),
            copied: None,
            revealed_turn: None,
            flavour_seed: flavour,
            _copied_reset: Task::ready(()),
            _revealed_reset: Task::ready(()),
            _auto_advance: Task::ready(()),
            _poll_usage: Task::ready(()),
            _subscriptions: subscriptions,
        };
        view.pin_default_settings(cx);
        view.sync_answer_editors(window, cx);
        view.sync_transcript(cx);
        view.tab_state = Some(view.current_tab_state(cx));
        view
    }

    fn start_lookups(&mut self, cx: &mut Context<Self>) {
        let kind = self.session.read(cx).kind().clone();
        let check_update = std::mem::take(&mut self.update_check_due);
        let store = self.store.clone();
        cx.defer(move |cx| {
            store.update(cx, |store, cx| {
                store.ensure_models(kind.clone(), cx);
                store.refresh_plan_usage(&kind, false, cx);
                if check_update {
                    store.update_agent_if_due(&kind, cx);
                }
            })
        });
        self._poll_usage = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(USAGE_POLL_INTERVAL).await;
                let polled = this.update(cx, |this, cx| {
                    if this.window_active {
                        let kind = this.session.read(cx).kind().clone();
                        this.store
                            .update(cx, |store, cx| store.refresh_plan_usage(&kind, false, cx));
                    }
                });
                if polled.is_err() {
                    return;
                }
            }
        });
    }

    fn current_tab_state(&self, cx: &App) -> TabState {
        TabState {
            title: self.title(cx),
            working: self.is_working(cx),
            needs_input: self.subagent.is_none()
                && !self.session.read(cx).pending_questions().is_empty(),
        }
    }

    fn sync_tab(&mut self, cx: &mut Context<Self>) {
        let state = self.current_tab_state(cx);
        if self.tab_state.as_ref() != Some(&state) {
            self.tab_state = Some(state);
            cx.emit(ItemEvent::UpdateTab);
        }
    }

    fn schedule_search_refresh(&mut self, cx: &mut Context<Self>) {
        if self.search.is_empty() || self.search_refresh_pending {
            return;
        }
        self.search_refresh_pending = true;
        self._search_refresh = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(SEARCH_REFRESH_DELAY).await;
            this.update(cx, |this, cx| {
                this.search_refresh_pending = false;
                if !this.search.is_empty() {
                    cx.emit(workspace::searchable::SearchEvent::MatchesInvalidated);
                }
            })
            .ok();
        });
    }

    fn sync_answer_editors(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        self.expanded_questions.retain(|id| {
            session
                .pending_questions()
                .iter()
                .flat_map(|pending| &pending.questions)
                .any(|question| &question.id == id)
        });
        let focus_was_in_question = self.question_focus.is_focused(window)
            || self
                .answer_editors
                .values()
                .any(|(editor, _)| editor.focus_handle(cx).is_focused(window));
        let has_question = !session.pending_questions().is_empty();
        let free_text: Vec<(String, bool, bool)> = session
            .pending_questions()
            .iter()
            .filter(|pending| !pending.is_permission())
            .flat_map(|pending| &pending.questions)
            .filter(|question| question.options.is_empty() || question.accepts_typed_answer)
            .map(|question| {
                (
                    question.id.clone(),
                    question.options.is_empty(),
                    question.multi_select,
                )
            })
            .collect();
        self.answer_editors
            .retain(|question_id, _| free_text.iter().any(|(id, _, _)| id == question_id));
        if has_question && self.composer.focus_handle(cx).is_focused(window) {
            window.focus(&self.question_focus, cx);
        } else if !has_question && focus_was_in_question {
            window.focus(&self.composer.focus_handle(cx), cx);
        }
        for (question_id, standalone, multi_select) in free_text {
            if self.answer_editors.contains_key(&question_id) {
                continue;
            }
            let editor = cx.new(|cx| {
                let mut editor = Editor::auto_height(1, 6, window, cx);
                let (placeholder, font_size, line_height) = if standalone {
                    (t!("Type your answer…"), 14., 22.75)
                } else {
                    (t!("Something else"), 13.5, 20.)
                };
                editor.set_placeholder_text(&placeholder, window, cx);
                editor.set_text_style_refinement(TextStyleRefinement {
                    font_size: Some(ui(font_size).into()),
                    line_height: Some(ui(line_height).into()),
                    ..Default::default()
                });
                editor
            });
            let subscription = cx.subscribe(&editor, {
                let question_id = question_id.clone();
                move |this, editor, event: &EditorEvent, cx| {
                    if !matches!(event, EditorEvent::BufferEdited) {
                        return;
                    }
                    if !multi_select && !editor.read(cx).text(cx).trim().is_empty() {
                        this.selected_options.remove(&question_id);
                        this._auto_advance = Task::ready(());
                    }
                    cx.notify();
                }
            });
            self.answer_editors
                .insert(question_id, (editor, subscription));
        }
    }

    fn answer_labels(&self, question: &UserInputQuestion, cx: &App) -> Vec<String> {
        let mut labels = self
            .selected_options
            .get(&question.id)
            .cloned()
            .unwrap_or_default();
        if (labels.is_empty() || question.multi_select)
            && let Some((editor, _)) = self.answer_editors.get(&question.id)
        {
            let text = editor.read(cx).text(cx).trim().to_string();
            if !text.is_empty() {
                labels.push(text);
            }
        }
        labels
    }

    fn pin_default_settings(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let Some(models) = self.store.read(cx).models_discovered(session.kind()) else {
            return;
        };
        if session.settings().model.is_some() {
            if let Some(reasoning) = crate::session::reasoning_for_model(session.settings(), models)
            {
                self.session.update(cx, |session, cx| {
                    session.pin_settings(|settings| settings.reasoning = reasoning, cx)
                });
            }
            return;
        }
        let Some(model) = view::default_model(models).cloned() else {
            return;
        };
        self.session.update(cx, |session, cx| {
            session.pin_settings(
                |settings| {
                    settings.reasoning =
                        view::clamp_reasoning(settings.reasoning, &model.reasoning_levels);
                    settings.model = Some(model.id.clone());
                },
                cx,
            )
        });
    }

    pub fn session(&self) -> &Entity<AgentSession> {
        &self.session
    }

    pub fn is_subagent(&self) -> bool {
        self.subagent.is_some()
    }

    pub(crate) fn is_docked(&self) -> bool {
        self.docked
    }

    pub(crate) fn set_docked(&mut self, docked: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.docked = docked;
        if docked {
            self.close_side_pane(window, cx);
        }
        cx.notify();
    }

    pub(crate) fn move_to_panel(
        &mut self,
        _: &MoveChatToPanel,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.subagent.is_some() || self.docked {
            cx.propagate();
            return;
        }
        let Some(view) = self.this.upgrade() else {
            return;
        };
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    crate::chat_panel::move_chat_to_panel(workspace, view, window, cx)
                })
                .log_err();
        });
    }

    pub(crate) fn move_to_tab(
        &mut self,
        _: &MoveChatToTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.docked {
            cx.propagate();
            return;
        }
        let Some(view) = self.this.upgrade() else {
            return;
        };
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    crate::chat_panel::move_chat_to_tab(workspace, view, window, cx)
                })
                .log_err();
        });
    }

    fn entries<'a>(&self, cx: &'a App) -> &'a [Entry] {
        let session = self.session.read(cx);
        match &self.subagent {
            Some(subagent) => session
                .subagent(&subagent.id)
                .map_or(&[], |subagent| subagent.entries()),
            None => session.entries(),
        }
    }

    fn is_working(&self, cx: &App) -> bool {
        let session = self.session.read(cx);
        match &self.subagent {
            Some(subagent) => session.subagent_running(&subagent.id),
            None => session.is_working(),
        }
    }

    fn working_since(&self, cx: &App) -> Option<Instant> {
        let session = self.session.read(cx);
        match &self.subagent {
            Some(subagent) => session
                .subagent_running(&subagent.id)
                .then(|| {
                    session
                        .subagent(&subagent.id)
                        .map(|subagent| subagent.started_at())
                })
                .flatten(),
            None => session.working_since(),
        }
    }

    fn open_subagent(
        &mut self,
        id: String,
        call: &ToolCall,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let subagent = SubagentRef {
            id,
            title: subagent_title(call),
        };
        match self.host.as_ref().and_then(|host| host.upgrade()) {
            Some(host) => host.update(cx, |host, cx| {
                host.open_subagent_in_side_pane(subagent, window, cx)
            }),
            None => self.open_subagent_in_side_pane(subagent, window, cx),
        }
    }

    fn open_subagent_in_tab(
        &mut self,
        subagent: SubagentRef,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let session = self.session.clone();
        let store = self.store.clone();
        let project = self.project.clone();
        let workspace = self.workspace.clone();
        window.defer(cx, move |window, cx| {
            workspace
                .update(cx, |workspace, cx| {
                    let existing = workspace.items_of_type::<ChatView>(cx).find(|view| {
                        let view = view.read(cx);
                        view.session == session
                            && view.subagent.as_ref().map(|open| &open.id) == Some(&subagent.id)
                    });
                    if let Some(view) = existing {
                        workspace.activate_item(&view, true, true, window, cx);
                        return;
                    }
                    let weak_workspace = cx.entity().downgrade();
                    let view = cx.new(|cx| {
                        ChatView::build(
                            session,
                            Some(subagent),
                            store,
                            project,
                            weak_workspace,
                            window,
                            cx,
                        )
                    });
                    workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
                })
                .log_err();
        });
    }

    fn rename_chat(&mut self, _: &RenameChat, window: &mut Window, cx: &mut Context<Self>) {
        if self.subagent.is_some() || self.rename_editor.is_some() {
            return;
        }
        let title = self.title(cx);
        let editor = cx.new(|cx| {
            let mut editor = Editor::single_line(window, cx);
            editor.set_text(title, window, cx);
            editor.select_all(&Default::default(), window, cx);
            editor
        });
        let subscription = cx.subscribe_in(&editor, window, {
            let editor = editor.clone();
            move |_, _, event: &EditorEvent, window, cx| {
                if matches!(event, EditorEvent::Blurred) {
                    // Opening from a double-click briefly moves focus, so wait for it to settle.
                    let editor = editor.clone();
                    cx.defer_in(window, move |this, window, cx| {
                        let current = this.rename_editor.as_ref() == Some(&editor);
                        if current && !editor.focus_handle(cx).is_focused(window) {
                            this.finish_renaming(true, window, cx);
                        }
                    });
                }
            }
        });
        window.focus(&editor.focus_handle(cx), cx);
        self.rename_editor = Some(editor);
        self._rename_subscription = Some(subscription);
        cx.emit(ItemEvent::UpdateTab);
        cx.notify();
    }

    fn finish_renaming(&mut self, save: bool, window: &mut Window, cx: &mut Context<Self>) {
        let Some(editor) = self.rename_editor.take() else {
            return;
        };
        self._rename_subscription = None;
        if save {
            let text = editor.read(cx).text(cx);
            let id = self.session.read(cx).metadata().id.clone();
            self.store
                .update(cx, |store, cx| store.rename_session(&id, text, cx));
        }
        if editor.focus_handle(cx).is_focused(window) {
            window.focus(&self.composer.focus_handle(cx), cx);
        }
        cx.emit(ItemEvent::UpdateTab);
        cx.notify();
    }

    pub(crate) fn title(&self, cx: &App) -> SharedString {
        if let Some(subagent) = &self.subagent {
            return subagent.title.clone();
        }
        crate::session::display_title(&self.session.read(cx).metadata().title)
    }

    fn send(&mut self, _: &Send, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.composer.read(cx).text(cx);
        if self.session.read(cx).is_deleted() || self.staging_count > 0 {
            return;
        }
        if text.trim().is_empty() && self.attachments.is_empty() {
            if self.editing_queued.is_some() {
                self.cancel_queued_edit(window, cx);
            } else {
                self.steer_newest_queued(cx);
            }
            return;
        }
        self.composer
            .update(cx, |editor, cx| editor.clear(window, cx));
        if self.attachments.is_empty()
            && self.editing_queued.is_none()
            && let Some(command) = app_command_for_text(&text, &self.command_items(cx))
        {
            self.run_app_command(command, window, cx);
            return;
        }
        if self.attachments.is_empty()
            && self.editing_queued.is_none()
            && self.redirect_hidden_command(&text, window, cx)
        {
            return;
        }
        if self.attachments.is_empty()
            && self.editing_queued.is_none()
            && let Some((contribution_id, arguments)) =
                contributed_command_for_text(&text, &self.command_items(cx))
        {
            self.run_contributed_command(contribution_id, arguments, cx);
            return;
        }
        let skills = std::mem::take(&mut self.composer_skills)
            .into_iter()
            .filter(|skill| text.contains(&format!("${}", skill.name)))
            .collect();
        let prompt = Prompt {
            text,
            attachments: std::mem::take(&mut self.attachments),
            skills,
        };
        self.attachment_error = None;
        if self.editing_queued.is_some() {
            self.save_queued_edit(prompt, window, cx);
            return;
        }
        self.session.update(cx, |session, cx| {
            session.bind_native_project(&self.project);
            session.send_message(prompt, cx);
        });
        self.glide_to_bottom(cx);
    }

    /// Sends what a plugin's or extension's slash command expands to, or shows why it failed.
    fn run_contributed_command(
        &mut self,
        contribution_id: agent_spi::ContributionId,
        arguments: String,
        cx: &mut Context<Self>,
    ) {
        let Some(provider) = agent_spi::slash_command_registry(cx).get(&contribution_id) else {
            return;
        };
        let working_directory = Some(self.session.read(cx).metadata().cwd.clone());
        let expansion =
            cx.background_spawn(async move { provider.run(arguments, working_directory).await });
        self.contributed_command = cx.spawn(async move |this, cx| {
            let expansion = expansion.await;
            this.update(cx, |this, cx| match expansion {
                Ok(text) => {
                    let prompt = Prompt {
                        text,
                        attachments: Vec::new(),
                        skills: Vec::new(),
                    };
                    this.session.update(cx, |session, cx| {
                        session.bind_native_project(&this.project);
                        session.send_message(prompt, cx);
                    });
                    this.glide_to_bottom(cx);
                }
                Err(error) => {
                    let message = t!(
                        "/{name} failed: {error}",
                        name = contribution_id.name,
                        error = format!("{error:#}")
                    )
                    .to_string();
                    this.workspace
                        .update(cx, |workspace, cx| {
                            workspace.show_toast(
                                workspace::Toast::new(
                                    workspace::notifications::NotificationId::unique::<ChatView>(),
                                    message,
                                ),
                                cx,
                            )
                        })
                        .ok();
                }
            })
            .ok();
        });
    }

    fn glide_to_bottom(&mut self, cx: &mut Context<Self>) {
        let start = self.scroll_top();
        self._glide = cx.spawn(async move |this, cx| {
            let frames = (GLIDE.as_millis() / GLIDE_FRAME.as_millis()).max(1) as u32;
            for frame in 1..=frames {
                cx.background_executor().timer(GLIDE_FRAME).await;
                let progress = ease_out_quint()(frame as f32 / frames as f32);
                let still_open = this.update(cx, |this, cx| {
                    let target = this.list.max_offset_for_scrollbar().y;
                    let y = start + (target - start) * progress;
                    this.list.set_offset_from_scrollbar(point(px(0.), -y));
                    cx.notify();
                });
                if still_open.is_err() {
                    return;
                }
            }
            this.update(cx, |this, cx| {
                this.list.set_follow_mode(FollowMode::Tail);
                cx.notify();
            })
            .ok();
        });
    }

    fn steer_newest_queued(&mut self, cx: &mut Context<Self>) {
        let newest = self.session.read(cx).queue().last().map(|queued| queued.id);
        if let Some(id) = newest {
            self.session
                .update(cx, |session, cx| session.steer_queued(id, cx));
        }
    }

    fn stop(&mut self, _: &Stop, _: &mut Window, cx: &mut Context<Self>) {
        self.session.update(cx, |session, cx| session.stop(cx));
    }

    // A tail-following list reports its anchor past the end, so clamp to the real maximum.
    fn scroll_top(&self) -> Pixels {
        (-self.list.scroll_px_offset_for_scrollbar().y).min(self.list.max_offset_for_scrollbar().y)
    }

    fn update_scroll_state(&mut self) {
        let distance = if self.list.is_following_tail() {
            0.
        } else {
            f32::from(self.list.max_offset_for_scrollbar().y - self.scroll_top()).max(0.)
        };
        if distance > SCROLL_BUTTON_THRESHOLD {
            self.show_scroll_button = true;
        } else if distance <= AT_BOTTOM {
            self.show_scroll_button = false;
        }
    }

    fn copy(&mut self, key: SharedString, text: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.show_done(key, COPIED_FEEDBACK, cx);
    }

    /// Scrolls to a saved message, looking it up by its text if the chat has changed since.
    pub(crate) fn reveal_message(
        &mut self,
        entry: usize,
        text: &str,
        cx: &mut Context<Self>,
    ) -> bool {
        self.sync_transcript(cx);
        let count = self.entries(cx).len();
        let Some(target) = std::iter::once(entry)
            .chain(0..count)
            .find(|index| self.saved_text_at(*index, cx).as_deref() == Some(text))
        else {
            return false;
        };
        let Some(turn) = self.transcript.turn_for_entry(target) else {
            return false;
        };
        self.list.pause_following_tail();
        self.list.scroll_to(gpui::ListOffset {
            item_ix: self.transcript.turn_rows(turn).start,
            offset_in_item: px(0.),
        });
        if matches!(self.entries(cx).get(target), Some(Entry::User { .. })) {
            self.expanded_users.insert(target);
        }
        self.revealed_turn = Some(turn);
        self._revealed_reset = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(REVEALED_HIGHLIGHT).await;
            this.update(cx, |this, cx| {
                this.revealed_turn = None;
                cx.notify();
            })
            .ok();
        });
        cx.notify();
        true
    }

    fn saved_text_at(&self, entry: usize, cx: &App) -> Option<String> {
        let entries = self.entries(cx);
        match entries.get(entry)? {
            Entry::User { text, .. } => Some(text.to_string()),
            Entry::Assistant { .. } => {
                let turn = self
                    .transcript
                    .turns
                    .get(self.transcript.turn_for_entry(entry)?)?;
                (turn.first_reply == Some(entry))
                    .then(|| CopySource::Messages(turn.items.clone()).text(self, cx))
            }
            _ => None,
        }
    }

    fn show_done(&mut self, key: SharedString, duration: Duration, cx: &mut Context<Self>) {
        self.copied = Some(key.clone());
        self._copied_reset = cx.spawn(async move |this, cx| {
            cx.background_executor().timer(duration).await;
            this.update(cx, |this, cx| {
                if this.copied.as_ref() == Some(&key) {
                    this.copied = None;
                    cx.notify();
                }
            })
            .ok();
        });
        cx.notify();
    }
}

impl ChatView {
    fn key_context(&self) -> KeyContext {
        let mut context = KeyContext::default();
        context.add("AgentChat");
        context
    }

    fn gutter(&self) -> f32 {
        if self.docked { SPACE_LG } else { SIDE_GUTTER }
    }

    fn first_row_inset(&self) -> f32 {
        if self.subagent.is_some() {
            SPACE_LG
        } else {
            SPACE_LG + FIRST_ROW_BREATHING_ROOM
        }
    }

    fn begin_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .hovered_row
            .is_some_and(|row| !self.painted_rows.borrow().contains_key(&row))
        {
            self.hovered_row = None;
        }
        self.painted_rows.borrow_mut().clear();
        self.frame_message_style = None;
        self.ensure_background_tick(cx);
        if !self.has_rendered {
            self.has_rendered = true;
            self.scanned_entries = 0;
            self.scanned_tail = None;
            if self.subagent.is_none() {
                self.start_lookups(cx);
            }
        }
        self.sync_transcript(cx);
        self.update_scroll_state();
        self.refresh_diagrams(cx);
        self.release_dropped_diagram_images(window, cx);
        self.observe_todo(cx);
        self.images
            .update(cx, |images, cx| images.start_frame(window, cx));
    }

    fn render_transcript(&self, cx: &Context<Self>) -> impl IntoElement {
        let container = self.container_bounds.clone();
        div()
            .relative()
            .flex_1()
            .min_h_0()
            .child(
                canvas(
                    move |bounds, _, _| container.set(Some(bounds)),
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .child(
                list(
                    self.list.clone(),
                    cx.processor(|this, row_index, window, cx| {
                        this.render_row(row_index, window, cx)
                    }),
                )
                .size_full(),
            )
            .when(self.show_scroll_button, |this| {
                this.child(self.render_scroll_button(cx))
            })
            .children(self.render_outline(cx))
    }

    fn render_subagent(&self, cx: &Context<Self>) -> impl IntoElement {
        let root = v_flex()
            .key_context("AgentChat")
            .track_focus(&self.focus_handle)
            .relative()
            .size_full()
            .when(self.side_pane.is_none(), |root| {
                root.bg(cx.theme().colors().editor_background)
            })
            .child(self.track_root_bounds())
            .children(self.render_lightbox(cx))
            .children(self.render_link_menu());
        if self.entries(cx).is_empty() {
            let message = if self.is_working(cx) {
                t!("Waiting for the subagent…")
            } else {
                t!("This subagent has no recorded activity.")
            };
            return root.child(
                div()
                    .flex_1()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_size(ui(13.))
                    .text_color(cx.theme().colors().text_muted)
                    .child(message),
            );
        }
        root.child(self.render_with_side_pane(self.render_transcript(cx).into_any_element(), cx))
    }
}

impl Render for ChatView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.begin_frame(window, cx);
        if self.subagent.is_none()
            && window.is_window_active()
            && self.session.read(cx).metadata().unseen
        {
            let session = self.session.clone();
            cx.defer(move |cx| session.update(cx, |session, cx| session.mark_seen(cx)));
        }
        if self.subagent.is_some() {
            return self.render_subagent(cx).into_any_element();
        }
        let session = self.session.read(cx);
        let is_new_chat = session.entries().is_empty() && !session.is_working();
        let pending = session
            .pending_questions()
            .first()
            .map(|pending| pending.id().to_string());
        let drop_highlight = cx.theme().colors().drop_target_background;
        let root = v_flex()
            .key_context(self.key_context())
            .relative()
            .size_full()
            .when(self.side_pane.is_none(), |root| {
                root.bg(cx.theme().colors().editor_background)
            })
            .child(self.track_root_bounds())
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(drop_highlight))
            .drag_over::<DraggedSelection>(move |style, _, _, _| style.bg(drop_highlight))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                this.drop_external_paths(paths, window, cx)
            }))
            .on_drop(
                cx.listener(|this, selection: &DraggedSelection, window, cx| {
                    let paths = this.selection_paths(selection, cx);
                    this.drop_paths(paths, window, cx)
                }),
            )
            .children(self.render_lightbox(cx))
            .children(self.render_link_menu())
            .on_action(cx.listener(Self::send))
            .on_action(cx.listener(Self::stop))
            .on_action(cx.listener(Self::submit_answer))
            .on_action(cx.listener(Self::select_previous_command))
            .on_action(cx.listener(Self::select_next_command))
            .on_action(cx.listener(Self::accept_command))
            .on_action(cx.listener(Self::dismiss_commands))
            .on_action(cx.listener(Self::toggle_dictation))
            .on_action(cx.listener(Self::rename_chat))
            .on_action(cx.listener(Self::move_to_panel))
            .on_action(cx.listener(Self::move_to_tab))
            .on_key_up(cx.listener(|this, event: &gpui::KeyUpEvent, _, cx| {
                this.dictation_key_up(event, cx)
            }));
        if is_new_chat {
            let new_chat = self.render_new_chat(window, cx).into_any_element();
            return root
                .child(self.render_with_side_pane(new_chat, cx))
                .into_any_element();
        }
        let composer_area = match pending.and_then(|id| {
            self.session
                .read(cx)
                .pending_questions()
                .iter()
                .find(|pending| pending.id() == id)
                .map(|pending| self.render_question_panel(pending, cx))
        }) {
            Some(panel) => panel,
            None => self.render_pill(DOCKED_COMPOSER_RADIUS, window, cx),
        };
        let chat = v_flex()
            .size_full()
            .child(self.render_transcript(cx))
            .child(
                h_flex().w_full().justify_center().child(
                    v_flex()
                        .w_full()
                        .max_w(px(COMPOSER_WIDTH))
                        .px(px(16.))
                        .pb(px(8.))
                        .child(self.render_status_strip(cx))
                        .children(self.render_todo_panel(cx))
                        .children(self.render_queue_panel(cx))
                        .child(composer_area)
                        .child(div().pt(px(8.)).child(self.render_footer(cx))),
                ),
            );
        root.child(self.render_with_side_pane(chat.into_any_element(), cx))
            .into_any_element()
    }
}

impl Focusable for ChatView {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        if self.subagent.is_some() {
            return self.focus_handle.clone();
        }
        if !self.session.read(cx).pending_questions().is_empty() {
            return self.question_focus.clone();
        }
        self.composer.focus_handle(cx)
    }
}

impl EventEmitter<ItemEvent> for ChatView {}

impl Item for ChatView {
    type Event = ItemEvent;

    fn tab_content(&self, params: TabContentParams, _: &Window, cx: &App) -> AnyElement {
        let session = self.session.read(cx);
        let needs_input = self.subagent.is_none() && !session.pending_questions().is_empty();
        let is_working = self.is_working(cx);
        let renaming = self.rename_editor.is_some();
        let this = self.this.clone();
        h_flex()
            .gap_1()
            // A background tab's chat isn't rendered, so the tab itself receives the rename.
            .when(!params.selected, |this| {
                this.track_focus(&Focusable::focus_handle(self, cx))
            })
            .on_action({
                let this = this.clone();
                move |action: &RenameChat, window, cx| {
                    this.update(cx, |this, cx| this.rename_chat(action, window, cx))
                        .ok();
                }
            })
            .on_action({
                let this = this.clone();
                move |action: &MoveChatToPanel, window, cx| {
                    this.update(cx, |this, cx| this.move_to_panel(action, window, cx))
                        .ok();
                }
            })
            .on_action(move |action: &MoveChatToTab, window, cx| {
                this.update(cx, |this, cx| this.move_to_tab(action, window, cx))
                    .ok();
            })
            .child(
                div()
                    .relative()
                    .child(
                        Label::new(self.title(cx))
                            .single_line()
                            .color(params.text_color())
                            .when(renaming, |this| this.alpha(0.)),
                    )
                    .when_some(self.rename_editor.clone(), |this, editor| {
                        let confirm = self.this.clone();
                        let cancel = self.this.clone();
                        this.child(
                            div()
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full()
                                .child(editor)
                                .on_action(move |_: &menu::Confirm, window, cx| {
                                    confirm
                                        .update(cx, |this, cx| {
                                            this.finish_renaming(true, window, cx)
                                        })
                                        .ok();
                                })
                                .on_action(move |_: &menu::Cancel, window, cx| {
                                    cancel
                                        .update(cx, |this, cx| {
                                            this.finish_renaming(false, window, cx)
                                        })
                                        .ok();
                                }),
                        )
                    }),
            )
            .when(needs_input, |this| {
                this.child(
                    Icon::new(IconName::AgentChatRoundLine)
                        .size(IconSize::XSmall)
                        .color(Color::Accent),
                )
            })
            .when(!needs_input && is_working, |this| {
                this.child(
                    svg()
                        .path(IconName::LoadCircle.path())
                        .flex_none()
                        .size(IconSize::XSmall.rems())
                        .text_color(Color::Muted.color(cx))
                        .with_animation(
                            "agent-chat-tab-working",
                            working_animation(Duration::from_secs(2)),
                            |icon, delta| {
                                icon.with_transformation(Transformation::rotate(percentage(delta)))
                            },
                        ),
                )
            })
            .into_any_element()
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.title(cx)
    }

    fn tab_extra_context_menu_actions(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Vec<(SharedString, Box<dyn gpui::Action>)> {
        if self.subagent.is_some() {
            return Vec::new();
        }
        let move_action: (SharedString, Box<dyn gpui::Action>) = if self.docked {
            (t!("Open in Tab"), Box::new(MoveChatToTab))
        } else {
            (t!("Move to Side Panel"), Box::new(MoveChatToPanel))
        };
        vec![(t!("Rename"), Box::new(RenameChat)), move_action]
    }

    fn tab_icon(&self, _: &Window, cx: &App) -> Option<Icon> {
        if self.subagent.is_some() {
            return Some(Icon::new(IconName::AgentBot));
        }
        Some(agent_icon(self.session.read(cx).kind(), cx))
    }

    fn tab_tooltip_text(&self, cx: &App) -> Option<SharedString> {
        let kind = if self.subagent.is_some() {
            t!("Subagent")
        } else {
            agent_spi::agent_registry(cx).display_name(self.session.read(cx).kind())
        };
        Some(format!("{kind} · {}", self.title(cx)).into())
    }

    fn to_item_events(event: &Self::Event, f: &mut dyn FnMut(ItemEvent)) {
        f(*event)
    }

    fn show_toolbar(&self) -> bool {
        true
    }

    fn handle_drop(
        &self,
        active_pane: &workspace::Pane,
        dropped: &dyn std::any::Any,
        window: &mut Window,
        cx: &mut App,
    ) -> bool {
        if self.subagent.is_some() {
            return false;
        }
        let paths = self.dropped_paths(dropped, cx);
        let has_image = paths
            .iter()
            .any(|path| attachments::is_attachable_image(path));
        // Drops on a pane edge split the pane, unless they carry an image to attach.
        if paths.is_empty() || (active_pane.drag_split_direction().is_some() && !has_image) {
            return false;
        }
        // The pane calls this while it is already updating the chat.
        let this = self.this.clone();
        window.defer(cx, move |window, cx| {
            this.update(cx, |chat, cx| chat.drop_paths(paths, window, cx))
                .log_err();
        });
        true
    }

    fn claims_drop(&self, dragged: &dyn std::any::Any, cx: &App) -> bool {
        self.subagent.is_none()
            && self
                .dropped_paths(dragged, cx)
                .iter()
                .any(|path| attachments::is_attachable_image(path))
    }

    fn as_searchable(
        &self,
        handle: &Entity<Self>,
        _: &App,
    ) -> Option<Box<dyn workspace::searchable::SearchableItemHandle>> {
        Some(Box::new(handle.clone()))
    }
}

impl EventEmitter<workspace::searchable::SearchEvent> for ChatView {}

#[cfg(test)]
mod composer_tests;
#[cfg(test)]
mod tests;
