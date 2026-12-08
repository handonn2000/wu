use super::*;

impl ChatView {
    pub(super) fn row_flags(&self, cx: &App) -> RowFlags {
        RowFlags {
            working: self.is_working(cx),
            compact: AgentChatSettings::get_global(cx).compact_transcript,
            standalone: self.subagent.is_none(),
        }
    }

    pub(super) fn sync_turns(&mut self, cx: &App) {
        let flags = self.row_flags(cx);
        let entries = self.entries(cx);
        let edits = self.transcript.sync(entries, flags, &self.expanded_work);
        self.apply_row_edits(edits);
    }

    pub(super) fn rebuild_rows(&mut self, from_turn: usize, cx: &App) {
        let entries = self.entries(cx);
        let edits = self
            .transcript
            .rebuild_rows(from_turn, entries, &self.expanded_work);
        self.apply_row_edits(edits);
    }

    pub(super) fn apply_row_edits(&self, edits: RowEdits) {
        if let Some((range, count)) = edits.splice {
            self.list.splice(range, count);
        }
        // A list following its tail never uses the scroll anchor a remeasure leaves behind.
        if self.list.is_following_tail() {
            return;
        }
        for row in edits.remeasure {
            self.list.remeasure_items(row..row + 1);
        }
    }

    // The list keeps the height a saved message had before it was parsed, so scrolling up into it would jump.
    pub(super) fn remeasure_when_parsed(&mut self, entry: usize, cx: &mut Context<Self>) {
        let Some(markdown) = self.entries(cx).get(entry).and_then(entry_markdown) else {
            return;
        };
        if !markdown.read(cx).is_parse_deferred()
            || self.parse_watchers.contains_key(&markdown.entity_id())
        {
            return;
        }
        let markdown = markdown.clone();
        let subscription = cx.observe(&markdown, move |this, markdown, cx| {
            if markdown.read(cx).is_parsing() {
                return;
            }
            this.parse_watchers.remove(&markdown.entity_id());
            let still_shown = this
                .entries(cx)
                .get(entry)
                .and_then(entry_markdown)
                .is_some_and(|current| *current == markdown);
            // The scroll-top row is redrawn every frame, and remeasuring it would leave a stale scroll anchor.
            if let Some(row) = this
                .transcript
                .row_for_entry(entry)
                .filter(|&row| still_shown && row != this.list.logical_scroll_top().item_ix)
            {
                this.list.remeasure_items(row..row + 1);
            }
        });
        self.parse_watchers
            .insert(markdown.entity_id(), subscription);
    }

    pub(super) fn sync_transcript(&mut self, cx: &mut Context<Self>) {
        self.sync_turns(cx);
        self.scan_new_entries(cx);
    }

    pub(super) fn scan_new_entries(&mut self, cx: &mut Context<Self>) {
        let entries = self.entries(cx);
        if self.scanned_regroups != self.transcript.regroups || entries.len() < self.scanned_entries
        {
            self.scanned_regroups = self.transcript.regroups;
            self.scanned_entries = 0;
            self.scanned_tail = None;
            self.latest_todo = None;
        }
        let cwd = &self.session.read(cx).metadata().cwd;
        let wants_links = self.has_rendered;
        let wants_diagrams = self.diagram_theme.is_some();
        let mut paths = Vec::new();
        let mut diagrams = Vec::new();
        let mut tail = None;
        let first = self.scanned_entries.saturating_sub(1);
        for (index, entry) in entries.iter().enumerate().skip(first) {
            tail = None;
            match entry {
                Entry::Tool(tool) if matches!(tool.call, ToolCall::Todo { .. }) => {
                    self.latest_todo = Some(index);
                }
                Entry::Assistant { markdown, .. } => {
                    let source = markdown.read(cx).source();
                    tail = Some((markdown.entity_id(), source.len()));
                    if self.scanned_tail == tail {
                        continue;
                    }
                    if wants_links {
                        links::path_candidates(source, cwd, &mut paths);
                    }
                    if wants_diagrams && source.contains("```mermaid") {
                        diagrams.extend(mermaid::mermaid_sources(source));
                    }
                }
                _ => {}
            }
        }
        self.scanned_tail = tail;
        self.scanned_entries = entries.len();
        self.check_paths(paths, cx);
        self.request_diagrams(diagrams, cx);
    }

    pub(super) fn message_style_for_frame(&mut self, window: &Window, cx: &App) -> MarkdownStyle {
        self.frame_message_style
            .get_or_insert_with(|| Self::message_style(window, cx))
            .clone()
    }

    pub(super) fn set_row_hovered(&mut self, row: Row, hovered: bool, cx: &mut Context<Self>) {
        let turn_before = self.hovered_row.map(|row| row.turn);
        if hovered {
            self.hovered_row = Some(row);
        } else if self.hovered_row == Some(row) {
            self.hovered_row = None;
        }
        if self.hovered_row.map(|row| row.turn) != turn_before {
            cx.notify();
        }
    }

    pub(super) fn render_row(
        &mut self,
        row_index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(row) = self.transcript.rows.get(row_index).copied() else {
            return div().into_any_element();
        };
        let Some(turn) = self.transcript.turns.get(row.turn).cloned() else {
            return div().into_any_element();
        };
        let is_first_turn = row.turn == 0;
        let is_last_turn = row.turn + 1 == self.transcript.turns.len();
        let previous = row_index
            .checked_sub(1)
            .and_then(|previous| self.transcript.rows.get(previous))
            .filter(|previous| previous.turn == row.turn)
            .copied();
        let is_last_in_turn = self
            .transcript
            .rows
            .get(row_index + 1)
            .is_none_or(|next| next.turn != row.turn);
        let top_pad = match previous {
            Some(_) => 0.,
            None if is_first_turn => self.first_row_inset(),
            None => SPACE_LG,
        };
        let bottom_pad = if is_last_turn && is_last_in_turn {
            TRANSCRIPT_BOTTOM_PAD
        } else {
            0.
        };
        let gap = match (
            previous.and_then(|row| row.kind.spacing()),
            row.kind.spacing(),
        ) {
            (Some(previous), Some(current)) => top_gap(previous, current),
            (None, Some(_)) if is_first_turn && turn.user.is_none() => 0.,
            (None, Some(_)) => SPACE_LG,
            (_, None) => 0.,
        };
        let content = match row.kind {
            RowKind::User(index) => {
                let user_text = self.user_markdown(index, cx);
                let user_style = Self::user_style(self.message_style_for_frame(window, cx));
                self.render_user_message(index, user_text, user_style, cx)
            }
            RowKind::Worked => self.render_worked_header(row.turn, &turn, cx),
            RowKind::ToolGroup { start, end } => {
                for entry in start..end {
                    self.remeasure_when_parsed(entry, cx);
                }
                let last_entry = self.entries(cx).len().saturating_sub(1);
                let is_live = self.is_working(cx) && (start..end).contains(&last_entry);
                self.render_tool_group(start..end, is_live, window, cx)
            }
            RowKind::Message(index) => {
                self.remeasure_when_parsed(index, cx);
                let style = self.message_style_for_frame(window, cx);
                self.render_reply(index, style, cx)
            }
            RowKind::Notice(index) => self.render_notice(index, cx),
            RowKind::Image(index) => self.render_generated_image(index, cx),
            RowKind::Actions => self.render_turn_actions(row.turn, &turn, cx),
            RowKind::Working => self.render_working_trailer(cx),
            RowKind::Retry(index) => self.render_retry(index, cx),
        };
        let content = match row.kind.hover_id(row.turn) {
            Some(id) => {
                let hovered_row = row.identity();
                let wrapper = if row.kind.spacing().is_some() {
                    div()
                } else {
                    v_flex()
                };
                wrapper
                    .id(id)
                    .w_full()
                    .pt(px(gap))
                    .on_hover(cx.listener(move |this, hovered: &bool, _, cx| {
                        this.set_row_hovered(hovered_row, *hovered, cx)
                    }))
                    .child(content)
                    .into_any_element()
            }
            None => content,
        };
        let painted_rows = self.painted_rows.clone();
        let painted_row = row.identity();
        let row_element = v_flex()
            .relative()
            .w_full()
            .when(self.revealed_turn == Some(row.turn), |this| {
                let top = if previous.is_none() {
                    top_pad - REVEALED_HIGHLIGHT_PAD
                } else {
                    0.
                };
                let bottom = if is_last_in_turn {
                    bottom_pad - REVEALED_HIGHLIGHT_PAD
                } else {
                    0.
                };
                this.child(
                    div()
                        .absolute()
                        .top(px(top))
                        .bottom(px(bottom))
                        .left(px(-REVEALED_HIGHLIGHT_PAD))
                        .right(px(-REVEALED_HIGHLIGHT_PAD))
                        .when(previous.is_none(), |this| this.rounded_t(px(12.)))
                        .when(is_last_in_turn, |this| this.rounded_b(px(12.)))
                        .bg(accent(cx).opacity(0.08)),
                )
            })
            .child(
                canvas(
                    move |bounds, _, _| {
                        painted_rows.borrow_mut().insert(painted_row, bounds);
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full(),
            )
            .pt(px(top_pad))
            .pb(px(bottom_pad))
            .child(content);
        column(row_element, self.gutter()).into_any_element()
    }

    pub(super) fn hover_strip(
        &self,
        reveal: StripReveal,
        at: i64,
        copy: Option<(SharedString, CopySource)>,
        save: Option<SaveTarget>,
        editable: bool,
        align_end: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let timestamp = chrono::DateTime::from_timestamp(at, 0)
            .filter(|_| at > 0)
            .map(|time| {
                time.with_timezone(&chrono::Local)
                    .format(&t!("%b %-d, %-I:%M %p"))
                    .to_string()
            });
        let muted = cx.theme().colors().text_muted;
        h_flex()
            .h(px(SPACE_SM + SPACE_MD * 2.))
            .pt(px(SPACE_SM))
            .w_full()
            .when(align_end, |this| this.justify_end())
            .gap(px(SPACE_SM))
            .child(
                reveal
                    .apply(h_flex().gap(px(SPACE_SM)))
                    .when_some(timestamp, |this, timestamp| {
                        this.child(
                            div()
                                .text_size(ui(12.))
                                .text_color(muted.opacity(0.55))
                                .child(timestamp),
                        )
                    })
                    .when(editable, |this| {
                        this.child(
                            div()
                                .id("edit-last-message")
                                .size(px(SPACE_MD * 2.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(6.))
                                .cursor_pointer()
                                .hover(|style| style.bg(ink(0.08, cx)))
                                .tooltip(Tooltip::text(t!("Edit message")))
                                .child(icon(IconName::AgentPen, 14.).text_color(muted))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    cx.stop_propagation();
                                    this.edit_last_message(window, cx)
                                })),
                        )
                    })
                    .when_some(copy, |this, (copy_key, copy_source)| {
                        let is_copied = self.copied.as_ref() == Some(&copy_key);
                        this.child(
                            div()
                                .id(ElementId::Name(copy_key.clone()))
                                .size(px(SPACE_MD * 2.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(6.))
                                .cursor_pointer()
                                .hover(|style| style.bg(ink(0.08, cx)))
                                .tooltip(Tooltip::text(t!("Copy message")))
                                .child(
                                    icon(
                                        if is_copied {
                                            IconName::AgentCheck
                                        } else {
                                            IconName::AgentCopy
                                        },
                                        14.,
                                    )
                                    .text_color(muted),
                                )
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    let text = copy_source.text(this, cx);
                                    this.copy(copy_key.clone(), text, cx)
                                })),
                        )
                    }),
            )
            .when_some(save, |this, target| {
                let chat_id = self.session.read(cx).metadata().id.clone();
                let saved = self
                    .store
                    .read(cx)
                    .saved_text(&chat_id, target.entry)
                    .is_some_and(|saved| saved == target.source.text(self, cx));
                this.child(
                    reveal
                        .apply(
                            div()
                                .id(("save-message", target.entry))
                                .size(px(SPACE_MD * 2.))
                                .flex()
                                .items_center()
                                .justify_center()
                                .rounded(px(6.))
                                .cursor_pointer(),
                        )
                        .hover(|style| style.bg(ink(0.08, cx)))
                        .tooltip(Tooltip::text(if saved {
                            tc!("chat", "Remove from saved")
                        } else {
                            tc!("chat", "Save message")
                        }))
                        .child(
                            icon(
                                if saved {
                                    IconName::AgentBookmarkFilled
                                } else {
                                    IconName::AgentBookmark
                                },
                                14.,
                            )
                            .text_color(if saved {
                                accent(cx)
                            } else {
                                muted
                            }),
                        )
                        .on_click(cx.listener(move |this, _, _, cx| {
                            cx.stop_propagation();
                            let text = target.source.text(this, cx);
                            this.store.update(cx, |store, cx| {
                                store.toggle_saved_message(
                                    &chat_id,
                                    target.entry,
                                    text,
                                    target.from_agent,
                                    cx,
                                )
                            });
                        })),
                )
            })
    }

    pub(super) fn user_markdown(
        &mut self,
        index: usize,
        cx: &mut Context<Self>,
    ) -> Option<Entity<Markdown>> {
        let Some(Entry::User { text, .. }) = self.entries(cx).get(index) else {
            return None;
        };
        let text = text.clone();
        if let Some(markdown) = self.user_markdown.get(&index)
            && markdown.read(cx).source() == text.as_ref()
        {
            return Some(markdown.clone());
        }
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                text,
                None,
                None,
                MarkdownOptions {
                    parse_links_only: true,
                    parse_block_quotes: true,
                    ..Default::default()
                },
                cx,
            )
        });
        self.highlight_new_message(index, &markdown, cx);
        self.user_markdown.insert(index, markdown.clone());
        Some(markdown)
    }

    pub(super) fn user_style(mut style: MarkdownStyle) -> MarkdownStyle {
        style.base_text_style.line_height = ui(USER_LINE_HEIGHT).into();
        style.container_style.text.font_size = Some(ui(14.).into());
        style.container_style.text.line_height = Some(ui(USER_LINE_HEIGHT).into());
        style.container_style.margin.bottom = None;
        style.paragraph_spacing = px(0.);
        style
    }

    pub(super) fn render_user_message(
        &self,
        index: usize,
        markdown: Option<Entity<Markdown>>,
        style: MarkdownStyle,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some(Entry::User {
            text,
            at,
            attachments,
            ..
        }) = self.entries(cx).get(index)
        else {
            return div().into_any_element();
        };
        let text = text.clone();
        let attachments = attachments.clone();
        let editable =
            self.subagent.is_none() && self.session.read(cx).editable_message() == Some(index);
        let line_count = text.lines().count();
        let collapsible =
            line_count > USER_COLLAPSED_LINES || text.chars().count() > USER_COLLAPSE_CHARS;
        let expanded = self.expanded_users.contains(&index);
        let collapsed = collapsible && !expanded;
        let group: SharedString = format!("agent-user-{index}").into();
        let toggle_group: SharedString = format!("agent-user-toggle-{index}").into();
        let colors = cx.theme().colors();
        let bubble_background = if cx.theme().appearance.is_light() {
            wash(0.04, cx)
        } else {
            wash(0.08, cx)
        };
        let user_text = markdown.map(|markdown| MarkdownElement::new(markdown, style));
        let copy = (!text.trim().is_empty()).then(|| {
            (
                SharedString::from(format!("copy-user-{index}")),
                CopySource::Text(text.clone()),
            )
        });
        let save = (self.subagent.is_none() && !text.trim().is_empty()).then(|| SaveTarget {
            entry: index,
            source: CopySource::Text(text.clone()),
            from_agent: false,
        });
        v_flex()
            .group(group.clone())
            .w_full()
            .items_end()
            .when(!attachments.is_empty(), |this| {
                this.child(
                    h_flex()
                        .w_full()
                        .min_w_0()
                        .flex_none()
                        .flex_wrap()
                        .justify_end()
                        .items_start()
                        .gap(px(8.))
                        .px(px(4.))
                        .pt(px(4.))
                        .pb(px(6.))
                        .children(attachments.into_iter().enumerate().map(|(position, path)| {
                            div()
                                .id(SharedString::from(format!(
                                    "agent-sent-image-{index}-{position}"
                                )))
                                .flex_none()
                                .w(px(ATTACHMENT_THUMB_WIDTH))
                                .h(px(ATTACHMENT_THUMB_HEIGHT))
                                .rounded(px(8.))
                                .overflow_hidden()
                                .border_1()
                                .border_color(hairline(0.11, cx))
                                .bg(ink(0.035, cx))
                                .cursor_pointer()
                                .child(
                                    img(path.clone())
                                        .image_cache(&self.images)
                                        .w(px(ATTACHMENT_THUMB_WIDTH - 2.))
                                        .h(px(ATTACHMENT_THUMB_HEIGHT - 2.))
                                        .rounded(px(7.))
                                        .object_fit(ObjectFit::Cover),
                                )
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.open_image(path.clone(), window, cx)
                                }))
                        })),
                )
            })
            .child(
                v_flex()
                    .when(text.trim().is_empty(), |this| this.hidden())
                    .min_w_0()
                    .max_w(px(CONTENT_WIDTH * 0.8))
                    .px(px(16.))
                    .py(px(10.))
                    .rounded(px(16.))
                    .bg(bubble_background)
                    .text_size(ui(14.))
                    .line_height(ui(USER_LINE_HEIGHT))
                    .text_color(colors.text)
                    .map(|this| {
                        if collapsed {
                            this.child(
                                div()
                                    .max_h(ui(USER_LINE_HEIGHT * USER_COLLAPSED_LINES as f32))
                                    .overflow_hidden()
                                    .children(user_text),
                            )
                            .child(div().h(ui(USER_LINE_HEIGHT)).child("..."))
                        } else {
                            this.children(user_text)
                        }
                    })
                    .when(collapsible, |this| {
                        this.child(
                            div().mt(px(USER_TOGGLE_GAP)).flex().items_start().child(
                                h_flex()
                                    .id(("agent-user-expand", index))
                                    .group(toggle_group.clone())
                                    .gap(px(5.))
                                    .text_size(ui(14.))
                                    .line_height(ui(USER_LINE_HEIGHT))
                                    .text_color(colors.text_muted)
                                    .cursor_pointer()
                                    .hover(|style| style.text_color(colors.text))
                                    .child(if expanded {
                                        t!("Show less")
                                    } else {
                                        t!("Show more")
                                    })
                                    .child(
                                        icon(
                                            if expanded {
                                                IconName::AgentArrowUp
                                            } else {
                                                IconName::AgentArrowDown
                                            },
                                            12.,
                                        )
                                        .text_color(colors.text_muted)
                                        .group_hover(toggle_group, |style| {
                                            style.text_color(colors.text)
                                        }),
                                    )
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if !this.expanded_users.remove(&index) {
                                            this.expanded_users.insert(index);
                                        }
                                        cx.notify();
                                    })),
                            ),
                        )
                    }),
            )
            .child(self.hover_strip(
                StripReveal::OnGroupHover(group),
                *at,
                copy,
                save,
                editable,
                true,
                cx,
            ))
            .into_any_element()
    }

    pub(super) fn render_retry(&self, index: usize, cx: &Context<Self>) -> AnyElement {
        h_flex()
            .id(("agent-retry", index))
            .gap(px(SPACE_SM))
            .pt(px(SPACE_LG))
            .text_size(ui(12.))
            .text_color(cx.theme().status().error)
            .cursor_pointer()
            .child(t!("Not delivered. Click to retry."))
            .on_click(cx.listener(move |this, _, _, cx| {
                this.session
                    .update(cx, |session, cx| session.retry_undelivered(index, cx))
            }))
            .into_any_element()
    }

    pub(super) fn group_header(
        &self,
        id: ElementId,
        open: bool,
        title: AnyElement,
        cx: &Context<Self>,
    ) -> gpui::Stateful<gpui::Div> {
        let colors = cx.theme().colors();
        let muted = colors.text_muted;
        let text = colors.text;
        let rotation = if open {
            0.
        } else {
            -std::f32::consts::FRAC_PI_2
        };
        h_flex()
            .id(id)
            .relative()
            .gap(px(GROUP_HEADER_GAP))
            .pr(px(4.))
            .h(px(TOOL_GROUP_HEADER_HEIGHT))
            .cursor_pointer()
            .text_size(px(TOOL_TEXT_SIZE))
            .line_height(px(TOOL_LINE_HEIGHT))
            .text_color(muted)
            .hover(|style| style.text_color(text))
            .child(
                div()
                    .w(px(GROUP_CHEVRON_WIDTH))
                    .h(px(TOOL_LINE_HEIGHT))
                    .flex_none()
                    .relative()
                    .child(
                        icon(IconName::AgentArrowDown, 14.)
                            .absolute()
                            .left(px(TREE_TRUNK_X - 7.))
                            .top(px(2.))
                            .with_transformation(Transformation::rotate(radians(rotation)))
                            .text_color(muted),
                    ),
            )
            .child(
                div()
                    .min_w_0()
                    .h(px(TOOL_LINE_HEIGHT))
                    .flex()
                    .items_center()
                    .overflow_hidden()
                    .child(title),
            )
    }

    pub(super) fn render_worked_header(
        &self,
        turn_index: usize,
        turn: &Turn,
        cx: &Context<Self>,
    ) -> AnyElement {
        let entries = self.entries(cx);
        let started = turn.user.and_then(|index| match entries.get(index) {
            Some(Entry::User { at, .. }) => Some(*at),
            _ => None,
        });
        let finished = turn.last_reply.and_then(|index| match entries.get(index) {
            Some(Entry::Assistant { at, .. }) => Some(*at),
            _ => None,
        });
        let label = match (started, finished) {
            (Some(started), Some(finished)) if finished > started => t!(
                "Worked for {duration}",
                duration = format_elapsed((finished - started) as u64)
            )
            .to_string(),
            _ => t!("Worked").to_string(),
        };
        let open = self.expanded_work.contains(&turn_index);
        self.group_header(
            ("agent-worked", turn_index).into(),
            open,
            SharedString::from(label).into_any_element(),
            cx,
        )
        .on_click(cx.listener(move |this, _, _, cx| {
            if !this.expanded_work.remove(&turn_index) {
                this.expanded_work.insert(turn_index);
            }
            this.rebuild_rows(turn_index, cx);
            cx.notify();
        }))
        .into_any_element()
    }

    pub(super) fn render_reply(
        &self,
        index: usize,
        style: MarkdownStyle,
        cx: &Context<Self>,
    ) -> AnyElement {
        let Some(Entry::Assistant { markdown, .. }) = self.entries(cx).get(index) else {
            return div().into_any_element();
        };
        let view = cx.entity().downgrade();
        let link_view = view.clone();
        let cwd = self.session.read(cx).metadata().cwd.clone();
        let menu_markdown = markdown.clone();
        div()
            .w_full()
            .on_mouse_down(
                gpui::MouseButton::Right,
                cx.listener(move |this, event: &gpui::MouseDownEvent, window, cx| {
                    if let Some(url) = menu_markdown.read(cx).context_menu_link().cloned() {
                        this.show_link_menu(url, event.position, window, cx);
                        cx.stop_propagation();
                    }
                }),
            )
            .with_animation(
                ("agent-reply-fade", index),
                Animation::new(FADE_IN).with_easing(ease_out_quint()),
                |this, delta| this.opacity(delta),
            )
            .child(
                MarkdownElement::new(markdown.clone(), style)
                    .code_block_renderer(self.code_block_renderer(index, cx))
                    .table_actions(self.table_actions(index, cx))
                    .on_url_click(move |url, window, cx| {
                        link_view
                            .update(cx, |this, cx| this.open_link(url, window, cx))
                            .ok();
                    })
                    .on_code_span_link(move |text, cx| {
                        view.upgrade()?.read(cx).code_span_url(text, &cwd)
                    }),
            )
            .into_any_element()
    }

    pub(super) fn render_notice(&self, index: usize, cx: &Context<Self>) -> AnyElement {
        let Some(Entry::Notice { text, is_error }) = self.entries(cx).get(index) else {
            return div().into_any_element();
        };
        let text = crate::session::translated_notice(text);
        if *is_error {
            self.render_error(index, text, cx)
        } else {
            div()
                .text_size(ui(12.))
                .text_color(cx.theme().colors().text_muted)
                .child(text)
                .into_any_element()
        }
    }

    pub(super) fn render_generated_image(&self, index: usize, cx: &Context<Self>) -> AnyElement {
        let Some(Entry::Image { path }) = self.entries(cx).get(index) else {
            return div().into_any_element();
        };
        let path = path.clone();
        let layout = self.generated_image_layout(&path);
        let group = SharedString::from(format!("agent-generated-image-{index}"));
        let download = {
            let image = image_viewer::ChatImage::File(path.clone());
            let downloaded = self.copied.as_ref() == Some(&image.download_key());
            div()
                .id(("agent-generated-image-download", index))
                .absolute()
                .top(px(8.))
                .right(px(8.))
                .size(px(28.))
                .flex()
                .items_center()
                .justify_center()
                .rounded_full()
                .bg(gpui::hsla(0., 0., 0., 0.55))
                .cursor_pointer()
                .hover(|style| style.bg(gpui::hsla(0., 0., 0., 0.75)))
                .when(!downloaded, |this| this.visible_on_hover(group.clone()))
                .tooltip(Tooltip::text(if downloaded {
                    t!("Saved to Downloads")
                } else {
                    t!("Download")
                }))
                .child(
                    ui::Icon::new(if downloaded {
                        IconName::Check
                    } else {
                        IconName::Download
                    })
                    .size(ui::IconSize::Small)
                    .color(Color::Custom(gpui::white())),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    cx.stop_propagation();
                    this.download_image(image.clone(), window, cx)
                }))
        };
        div()
            .id(("agent-generated-image", index))
            .group(group)
            .relative()
            .max_w(px(GENERATED_IMAGE_MAX_WIDTH))
            .max_h(px(GENERATED_IMAGE_MAX_HEIGHT))
            .when_some(layout, |this, (width, aspect_ratio)| {
                this.w_full().max_w(width).aspect_ratio(aspect_ratio)
            })
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(12.))
            .overflow_hidden()
            .bg(ink(0.045, cx))
            .cursor_pointer()
            .child(
                img(path.clone())
                    .image_cache(&self.images)
                    .map(|image| match layout {
                        Some(_) => image.size_full(),
                        None => image
                            .max_w(px(GENERATED_IMAGE_MAX_WIDTH))
                            .max_h(px(GENERATED_IMAGE_MAX_HEIGHT)),
                    })
                    .rounded(px(12.))
                    .object_fit(ObjectFit::Contain),
            )
            .child(download)
            .on_click(
                cx.listener(move |this, _, window, cx| this.open_image(path.clone(), window, cx)),
            )
            .into_any_element()
    }

    pub(super) fn render_turn_actions(
        &self,
        turn_index: usize,
        turn: &Turn,
        cx: &Context<Self>,
    ) -> AnyElement {
        let last_at = turn
            .last_reply
            .and_then(|index| match self.entries(cx).get(index) {
                Some(Entry::Assistant { at, .. }) => Some(*at),
                _ => None,
            })
            .unwrap_or_default();
        let save = turn
            .first_reply
            .filter(|_| self.subagent.is_none())
            .map(|entry| SaveTarget {
                entry,
                source: CopySource::Messages(turn.items.clone()),
                from_agent: true,
            });
        let copy = turn.first_reply.map(|_| {
            (
                SharedString::from(format!("copy-turn-{turn_index}")),
                CopySource::Messages(turn.items.clone()),
            )
        });
        let hovered = self.hovered_row.is_some_and(|row| row.turn == turn_index);
        self.hover_strip(
            StripReveal::When(hovered),
            last_at,
            copy,
            save,
            false,
            false,
            cx,
        )
        .into_any_element()
    }

    pub(super) fn render_working_trailer(&self, cx: &Context<Self>) -> AnyElement {
        let elapsed = self
            .working_since(cx)
            .map(|since| since.elapsed().as_secs())
            .unwrap_or(0);
        let label = if self.subagent.is_none() && self.session.read(cx).is_compacting() {
            t!("Compacting conversation…").to_string()
        } else {
            format!(
                "{}…",
                i18n::translate(flavour_word(self.flavour_seed, elapsed))
            )
        };
        let colors = cx.theme().colors();
        h_flex()
            .gap(px(SPACE_SM))
            .pt(px(SPACE_LG))
            .text_size(ui(11.))
            .child(gradient_spinner(
                format!("agent-working-{}", cx.entity_id()).into(),
                14.,
            ))
            .child(
                div()
                    .text_size(ui(12.))
                    .text_color(colors.text_muted)
                    .child(label),
            )
            .child(
                div()
                    .relative()
                    .top(px(1.))
                    .text_color(text_faint(cx))
                    .child(format_elapsed(elapsed)),
            )
            .into_any_element()
    }

    pub(super) fn render_error(
        &self,
        index: usize,
        text: SharedString,
        cx: &Context<Self>,
    ) -> AnyElement {
        let danger = cx.theme().status().error;
        let danger_muted = mix(danger, cx.theme().colors().text, 0.28).opacity(0.8);
        let copy_key: SharedString = format!("copy-error-{index}").into();
        let is_copied = self.copied.as_ref() == Some(&copy_key);
        div()
            .py(px(4.))
            .w_full()
            .child(
                v_flex()
                    .w_full()
                    .overflow_hidden()
                    .gap(px(6.))
                    .rounded(px(10.))
                    .border_1()
                    .border_color(danger.opacity(0.16))
                    .bg(danger.opacity(0.05))
                    .px(px(10.))
                    .py(px(8.))
                    .text_size(px(12.))
                    .child(
                        h_flex()
                            .gap(px(8.))
                            .child(
                                div()
                                    .flex_none()
                                    .size(px(20.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(6.))
                                    .bg(danger.opacity(0.12))
                                    .child(
                                        icon(IconName::AgentDangerTriangle, 12.)
                                            .text_color(danger_muted),
                                    ),
                            )
                            .child(
                                div()
                                    .font_weight(FontWeight::MEDIUM)
                                    .text_color(danger_muted)
                                    .child(t!("Error")),
                            )
                            .child(div().flex_1())
                            .child(
                                div()
                                    .id(ElementId::Name(copy_key.clone()))
                                    .flex_none()
                                    .size(px(20.))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(6.))
                                    .cursor_pointer()
                                    .hover(|style| style.bg(danger.opacity(0.12)))
                                    .tooltip(Tooltip::text(t!("Copy message")))
                                    .child(
                                        icon(
                                            if is_copied {
                                                IconName::AgentCheck
                                            } else {
                                                IconName::AgentCopy
                                            },
                                            12.,
                                        )
                                        .text_color(danger_muted),
                                    )
                                    .on_click(cx.listener({
                                        let text = text.to_string();
                                        move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.copy(copy_key.clone(), text.clone(), cx)
                                        }
                                    })),
                            ),
                    )
                    .child(
                        div()
                            .min_w_0()
                            .w_full()
                            .text_color(cx.theme().colors().text.opacity(0.8))
                            .child(text),
                    ),
            )
            .into_any_element()
    }
}
