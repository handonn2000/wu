use super::*;

pub(super) struct ListModel {
    pub(super) roots: Vec<PathBuf>,
    pub(super) language: i18n::Language,
    pub(super) has_any: bool,
    pub(super) searching: bool,
    pub(super) compact: bool,
    pub(super) groups: Vec<GroupModel>,
    pub(super) row_ids: HashSet<SharedString>,
}

impl ListModel {
    pub(super) fn refresh_time_labels(&mut self, now: i64) {
        for row in self.groups.iter_mut().flat_map(|group| &mut group.rows) {
            let elapsed_minutes = elapsed_minutes(row.session.updated_at, now);
            if elapsed_minutes != row.elapsed_minutes {
                row.elapsed_minutes = elapsed_minutes;
                row.time_ago = format_time_ago(row.session.updated_at, now).into();
            }
        }
    }
}

pub(super) struct GroupModel {
    pub(super) key: SharedString,
    pub(super) section_id: SharedString,
    pub(super) label_id: SharedString,
    pub(super) label: SharedString,
    pub(super) collapsed: bool,
    pub(super) top_gap: bool,
    pub(super) rows: Vec<RowModel>,
}

impl GroupModel {
    pub(super) fn new(group: ListGroup, follows_group: bool, now: i64) -> Self {
        let collapsed = group.collapsed;
        let (key, label, top_gap): (SharedString, SharedString, bool) = match &group.kind {
            GroupKind::Pinned => (
                PINNED_KEY.into(),
                disclosure_label(&t!("Pinned"), collapsed, group.total),
                false,
            ),
            GroupKind::Project(project) => (
                project_key(project).into(),
                disclosure_label(&project_name(project), collapsed, group.total),
                true,
            ),
            GroupKind::Chats => (
                CHATS_KEY.into(),
                disclosure_label(&t!("Chats"), collapsed, group.total),
                follows_group,
            ),
        };
        Self {
            section_id: format!("{key}-section").into(),
            label_id: format!("{key}-label").into(),
            key,
            label,
            collapsed,
            top_gap,
            rows: group
                .rows
                .into_iter()
                .map(|row| RowModel::new(row.session.clone(), row.nested, now))
                .collect(),
        }
    }
}

pub(super) struct RowModel {
    pub(super) session: Rc<SessionSummary>,
    pub(super) nested: bool,
    pub(super) id: SharedString,
    pub(super) branch: Option<SharedString>,
    pub(super) row_id: SharedString,
    pub(super) title_id: SharedString,
    pub(super) branch_id: SharedString,
    pub(super) spinner_id: SharedString,
    pub(super) elapsed_minutes: i64,
    pub(super) time_ago: SharedString,
}

impl RowModel {
    pub(super) fn new(session: Rc<SessionSummary>, nested: bool, now: i64) -> Self {
        let id = &session.id;
        Self {
            id: id.clone().into(),
            branch: session.branch.clone().map(SharedString::from),
            row_id: format!("agent-session-row-{id}").into(),
            title_id: format!("agent-session-title-{id}").into(),
            branch_id: format!("agent-session-branch-{id}").into(),
            spinner_id: format!("agent-session-working-{id}").into(),
            elapsed_minutes: elapsed_minutes(session.updated_at, now),
            time_ago: format_time_ago(session.updated_at, now).into(),
            nested,
            session,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum GroupKind {
    Pinned,
    Project(PathBuf),
    Chats,
}

pub(super) struct ListGroup<'a> {
    pub(super) kind: GroupKind,
    pub(super) total: usize,
    pub(super) collapsed: bool,
    pub(super) rows: Vec<ListRow<'a>>,
}

pub(super) struct ListRow<'a> {
    pub(super) session: &'a Rc<SessionSummary>,
    pub(super) nested: bool,
}

pub(super) struct ListLayout<'a> {
    pub(super) active: Vec<ListGroup<'a>>,
}

pub(super) fn needs_attention(session: &SessionSummary) -> bool {
    session.working || session.needs_input || session.unseen
}

pub(super) fn layout_list<'a>(
    sessions: &'a [Rc<SessionSummary>],
    prefs: &ChatListPrefs,
    searching: bool,
) -> ListLayout<'a> {
    let is_collapsed = |key: &str| prefs.collapsed_sections.iter().any(|id| id == key);
    let ids: HashSet<&str> = sessions.iter().map(|session| session.id.as_str()).collect();
    let mut side_chats: HashMap<&str, Vec<&'a Rc<SessionSummary>>> = HashMap::default();
    let mut pinned = Vec::new();
    let mut rest = Vec::new();
    for session in sessions {
        let shown_parent = session
            .parent_id
            .as_deref()
            .filter(|parent| session.side_chat && ids.contains(parent));
        match shown_parent {
            Some(parent) => side_chats.entry(parent).or_default().push(session),
            None if session.pinned => pinned.push(session),
            None => rest.push(session),
        }
    }
    let group = |kind: GroupKind, members: Vec<&'a Rc<SessionSummary>>, collapsed: bool| {
        let collapsed = collapsed && !searching;
        let mut rows = Vec::new();
        for &session in &members {
            let children = side_chats
                .get(session.id.as_str())
                .map(Vec::as_slice)
                .unwrap_or_default()
                .iter()
                .copied()
                .filter(|child| !collapsed || needs_attention(child));
            if collapsed && !needs_attention(session) && children.clone().next().is_none() {
                continue;
            }
            rows.push(ListRow {
                session,
                nested: false,
            });
            rows.extend(children.map(|session| ListRow {
                session,
                nested: true,
            }));
        }
        ListGroup {
            kind,
            total: members.len(),
            collapsed,
            rows,
        }
    };
    let mut active = Vec::new();
    if !pinned.is_empty() {
        active.push(group(GroupKind::Pinned, pinned, is_collapsed(PINNED_KEY)));
    }
    if prefs.group_by_project && !rest.is_empty() {
        let mut project_positions: HashMap<&Path, usize> = HashMap::default();
        let mut projects: Vec<(&Path, Vec<&'a Rc<SessionSummary>>)> = Vec::new();
        for session in rest {
            let project = session.project_root.as_path();
            let position = *project_positions.entry(project).or_insert_with(|| {
                projects.push((project, Vec::new()));
                projects.len() - 1
            });
            if let Some((_, members)) = projects.get_mut(position) {
                members.push(session);
            }
        }
        for (project, members) in projects {
            active.push(group(
                GroupKind::Project(project.to_path_buf()),
                members,
                is_collapsed(&project_key(project)),
            ));
        }
    } else if !rest.is_empty() {
        active.push(group(GroupKind::Chats, rest, is_collapsed(CHATS_KEY)));
    }
    ListLayout { active }
}

pub(super) const PINNED_KEY: &str = "agent-pinned";
pub(super) const CHATS_KEY: &str = "agent-chats";

pub(super) fn project_key(project: &Path) -> String {
    format!("agent-project:{}", project.to_string_lossy())
}

pub(super) fn disclosure_label(label: &str, collapsed: bool, count: usize) -> SharedString {
    if collapsed {
        t!("{label} ({count})", label = label, count = count)
    } else {
        SharedString::from(label.to_string())
    }
}

pub(super) fn disclosure_chevron(open: bool, color: Hsla) -> impl IntoElement {
    div().flex_none().size(px(12.)).child(
        glyph(IconName::AgentArrowRight, 12., color).with_transformation(Transformation::rotate(
            percentage(if open { 0.25 } else { 0. }),
        )),
    )
}

pub(crate) fn glyph(icon: IconName, size: f32, color: Hsla) -> Svg {
    svg()
        .path(icon.path())
        .size(px(size))
        .flex_none()
        .text_color(color)
}

pub(super) fn row_height(compact: bool, shows_branch: bool) -> f32 {
    if shows_branch && !compact { 45. } else { 29. }
}

pub(super) fn elapsed_minutes(then: i64, now: i64) -> i64 {
    (now - then).max(0) / 60
}

pub(crate) fn format_time_ago(then: i64, now: i64) -> String {
    let minutes = elapsed_minutes(then, now);
    if minutes < 1 {
        return t!("now").to_string();
    }
    if minutes < 60 {
        return t!("{count}m", count = minutes).to_string();
    }
    let hours = minutes / 60;
    if hours < 24 {
        return t!("{count}h", count = hours).to_string();
    }
    let days = hours / 24;
    if days < 7 {
        return t!("{count}d", count = days).to_string();
    }
    if days < 30 {
        return t!("{count}w", count = days / 7).to_string();
    }
    if days < 365 {
        return t!("{count}mo", count = days / 30).to_string();
    }
    t!("{count}y", count = days / 365).to_string()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum RowStatus {
    Working,
    Input,
    Failed,
    Done,
    Idle,
}

impl RowStatus {
    pub(super) fn of(session: &SessionSummary) -> Self {
        if session.needs_input {
            Self::Input
        } else if session.working {
            Self::Working
        } else {
            match (session.outcome, session.unseen) {
                (Some(ChatOutcome::Errored), _) => Self::Failed,
                (Some(ChatOutcome::Completed), true) => Self::Done,
                _ => Self::Idle,
            }
        }
    }

    pub(super) fn label(self) -> Option<SharedString> {
        match self {
            Self::Working => Some(t!("Working")),
            Self::Input => Some(t!("Input")),
            Self::Failed => Some(t!("Failed")),
            Self::Done => Some(t!("Done")),
            Self::Idle => None,
        }
    }

    pub(super) fn color(self, cx: &App) -> Hsla {
        let status = cx.theme().status();
        match self {
            Self::Working => accent(cx).opacity(0.55),
            Self::Input => accent(cx).opacity(0.6),
            Self::Failed => status.error.opacity(0.65),
            Self::Done => status.success.opacity(0.9),
            Self::Idle => ink(0.14, cx),
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum RowAction {
    Pin { pinned: bool },
}

pub(super) fn glyph_rows(cx: &App) -> [Hsla; 3] {
    let primary = accent(cx);
    let mut light = primary;
    let mut deep = primary;
    if cx.theme().appearance.is_light() {
        light.l = (light.l + 0.11).min(0.76);
        light.s *= 0.78;
        deep.l = (deep.l - 0.09).max(0.22);
    } else {
        light.l = (light.l + 0.14).min(0.90);
        light.s *= 0.72;
        deep.l = (deep.l - 0.08).max(0.);
    }
    [light, primary, deep]
}

pub(super) fn spinner_opacity(phase: f32) -> f32 {
    let phase = phase.rem_euclid(1.0);
    if phase < 0.45 {
        1.0 + (SPINNER_DIM - 1.0) * (phase / 0.45)
    } else if phase < 0.92 {
        SPINNER_DIM
    } else {
        SPINNER_DIM + (1.0 - SPINNER_DIM) * ((phase - 0.92) / 0.08)
    }
}

pub(super) fn mini_spinner(id: SharedString, cx: &App) -> impl IntoElement {
    let ring_length = (SPINNER_RING.len() * 2) as f32;
    v_flex().flex_none().gap(px(SPINNER_CELL / 2.)).children(
        SPINNER_RING
            .iter()
            .zip(glyph_rows(cx))
            .enumerate()
            .map(move |(row, (ring, tint))| {
                let id = id.clone();
                h_flex()
                    .gap(px(SPINNER_CELL / 2.))
                    .children(ring.iter().enumerate().map(move |(column, position)| {
                        let phase = position / ring_length;
                        let cell = (row * ring.len() + column) as u64;
                        div()
                            .size(px(SPINNER_CELL))
                            .rounded(px(SPINNER_CELL / 2.))
                            .bg(tint)
                            .with_animation(
                                ElementId::NamedInteger(id.clone(), cell),
                                working_animation(SPINNER_PERIOD),
                                move |cell, delta| cell.opacity(spinner_opacity(delta + phase)),
                            )
                    }))
            }),
    )
}

thread_local! {
    static LIST_FADE: Cell<Option<EdgeFade>> = const { Cell::new(None) };
}

pub(super) enum FadeTarget {
    Label,
    List,
}

pub(super) struct EdgeFaded {
    pub(super) child: AnyElement,
    pub(super) scroll: ScrollHandle,
    pub(super) target: FadeTarget,
}

pub(super) fn faded_label(
    id: impl Into<ElementId>,
    fill: bool,
    label: impl IntoElement,
) -> EdgeFaded {
    let scroll = ScrollHandle::new();
    EdgeFaded {
        child: div()
            .id(id)
            .when(fill, |this| this.flex_1())
            .min_w_0()
            .overflow_hidden()
            .track_scroll(&scroll)
            .flex()
            .child(div().flex_none().whitespace_nowrap().child(label))
            .into_any_element(),
        scroll,
        target: FadeTarget::Label,
    }
}

pub(super) fn faded_list(scroll: &ScrollHandle, list: impl IntoElement) -> EdgeFaded {
    EdgeFaded {
        child: list.into_any_element(),
        scroll: scroll.clone(),
        target: FadeTarget::List,
    }
}

impl EdgeFaded {
    pub(super) fn fade(&self, bounds: Bounds<Pixels>) -> Option<EdgeFade> {
        let unfaded = EdgeFade {
            bounds,
            band: px(LABEL_FADE_BAND),
            band_top: None,
            band_bottom: None,
            band_left: None,
            band_right: None,
            top: false,
            bottom: false,
            left: false,
            right: false,
        };
        match self.target {
            FadeTarget::Label => {
                if self.scroll.max_offset().x <= px(0.5) {
                    return None;
                }
                Some(match LIST_FADE.with(Cell::get) {
                    Some(list) => EdgeFade {
                        bounds: Bounds::from_corners(
                            point(bounds.left(), list.bounds.top()),
                            point(bounds.right(), list.bounds.bottom()),
                        ),
                        band: list.band,
                        band_right: Some(px(LABEL_FADE_BAND)),
                        top: list.top,
                        bottom: list.bottom,
                        right: true,
                        ..unfaded
                    },
                    None => EdgeFade {
                        right: true,
                        ..unfaded
                    },
                })
            }
            FadeTarget::List => {
                let offset = self.scroll.offset().y;
                let top = offset < px(-0.5);
                let bottom = offset > -self.scroll.max_offset().y + px(0.5);
                (top || bottom).then_some(EdgeFade {
                    band: px(LIST_FADE_BAND),
                    top,
                    bottom,
                    ..unfaded
                })
            }
        }
    }
}

impl Element for EdgeFaded {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, ()) {
        (self.child.request_layout(window, cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        self.child.prepaint(window, cx);
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut (),
        _prepaint: &mut (),
        window: &mut Window,
        cx: &mut App,
    ) {
        let fade = self.fade(bounds);
        match self.target {
            FadeTarget::Label => window.with_edge_fade(fade, |window| self.child.paint(window, cx)),
            FadeTarget::List => {
                let previous = LIST_FADE.with(|cell| cell.replace(fade));
                window.with_edge_fade(fade, |window| self.child.paint(window, cx));
                LIST_FADE.with(|cell| cell.set(previous));
            }
        }
    }
}

impl IntoElement for EdgeFaded {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

#[derive(IntoElement)]
pub(crate) struct HeaderButton {
    id: ElementId,
    icon: IconName,
    tooltip: SharedString,
    open: bool,
    on_click: Option<Box<dyn Fn(&ClickEvent, &mut Window, &mut App) + 'static>>,
}

impl HeaderButton {
    pub(crate) fn new(
        id: impl Into<ElementId>,
        icon: IconName,
        tooltip: impl Into<SharedString>,
    ) -> Self {
        Self {
            id: id.into(),
            icon,
            tooltip: tooltip.into(),
            open: false,
            on_click: None,
        }
    }
}

impl Clickable for HeaderButton {
    fn on_click(mut self, handler: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static) -> Self {
        self.on_click = Some(Box::new(handler));
        self
    }

    fn cursor_style(self, _: CursorStyle) -> Self {
        self
    }
}

impl Toggleable for HeaderButton {
    fn toggle_state(mut self, selected: bool) -> Self {
        self.open = selected;
        self
    }
}

impl RenderOnce for HeaderButton {
    fn render(self, _: &mut Window, cx: &mut App) -> impl IntoElement {
        let colors = cx.theme().colors();
        let hover = colors.element_hover;
        div()
            .id(self.id)
            .size(px(HEADER_CONTROL_SIZE))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(8.))
            .cursor_pointer()
            .when(self.open, |this| this.bg(hover))
            .hover(move |style| style.bg(hover))
            .tooltip(Tooltip::text(self.tooltip))
            .when_some(self.on_click, |this, on_click| {
                this.on_click(move |event, window, cx| on_click(event, window, cx))
            })
            .child(glyph(self.icon, 16., colors.text_muted.opacity(0.8)))
    }
}

pub(super) fn project_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.to_string_lossy().into_owned())
}

pub(crate) fn new_chat_action(kind: &AgentProfileId) -> Box<dyn Action> {
    Box::new(NewAgentChat {
        profile_id: kind.clone(),
    })
}
