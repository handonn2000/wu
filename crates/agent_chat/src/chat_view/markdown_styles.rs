use super::*;

impl ChatView {
    pub(super) fn message_style(window: &Window, cx: &App) -> MarkdownStyle {
        let colors = cx.theme().colors();
        let accent = accent(cx);
        let mut style = MarkdownStyle::themed(MarkdownFont::Editor, window, cx);
        style.base_text_style.font_size = ui(14.).into();
        style.base_text_style.line_height = ui(22.).into();
        style.base_text_style.color = colors.text;
        style.paragraph_spacing = px(MD_BLOCK_GAP);
        style.soft_break_as_hard_break = true;
        style.list_spacing = px(MD_BLOCK_GAP);
        style.table_cell_padding = point(px(12.), px(12.));
        style.container_style.margin.bottom = Some(px(-MD_BLOCK_GAP).into());
        style.heading.margin.top = Some(px(0.).into());
        style.heading.margin.bottom = Some(px(MD_BLOCK_GAP).into());
        let is_light = cx.theme().appearance.is_light();
        style.inline_code = TextStyleRefinement {
            color: Some(accent),
            background_color: Some(accent.opacity(if is_light { 0.10 } else { 0.12 })),
            ..code_text_style(cx)
        };
        style.link = TextStyleRefinement {
            color: Some(colors.text),
            underline: Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(colors.text_muted),
                wavy: false,
            }),
            ..Default::default()
        };
        let mut code_block = StyleRefinement::default();
        code_block.padding.left = Some(px(12.).into());
        code_block.padding.right = Some(px(12.).into());
        code_block.padding.top = Some(px(10.).into());
        code_block.padding.bottom = Some(px(10.).into());
        code_block.text = TextStyleRefinement {
            font_size: Some(px(12.5).into()),
            line_height: Some(px(18.).into()),
            ..code_text_style(cx)
        };
        style.code_block = code_block;
        let heading = |size: f32, line_height: f32| {
            Some(TextStyleRefinement {
                font_size: Some(ui(size).into()),
                line_height: Some(ui(line_height).into()),
                font_weight: Some(FontWeight::SEMIBOLD),
                color: Some(colors.text),
                ..Default::default()
            })
        };
        style.heading_level_styles = Some(HeadingLevelStyles {
            h1: heading(19., 27.),
            h2: heading(16., 24.),
            h3: heading(15., 22.),
            h4: heading(14., 22.),
            h5: heading(14., 22.),
            h6: heading(14., 22.),
        });
        style.rule_color = colors.border;
        style.block_quote_border_color = accent.opacity(0.6);
        style.block_quote_border_width = px(2.);
        style.block_quote = TextStyleRefinement {
            color: Some(colors.text_muted),
            ..Default::default()
        };
        style.selection_background_color = accent.opacity(if is_light { 0.24 } else { 0.35 });
        style
    }

    pub(super) fn thought_style(window: &Window, cx: &App) -> MarkdownStyle {
        let faint = text_faint(cx);
        let mut style = Self::message_style(window, cx);
        style.base_text_style.font_size = ui(THOUGHT_BODY_SIZE).into();
        style.base_text_style.line_height = px(OUTPUT_LINE_HEIGHT).into();
        // Markdown body text inherits its size from the container, not from base_text_style.
        style.container_style.text.font_size = Some(ui(THOUGHT_BODY_SIZE).into());
        style.base_text_style.color = faint;
        style.paragraph_spacing = px(OUTPUT_LINE_HEIGHT);
        style.list_spacing = px(OUTPUT_LINE_HEIGHT);
        style.container_style.margin.bottom = Some(px(-OUTPUT_LINE_HEIGHT).into());
        style.heading.margin.bottom = Some(px(OUTPUT_LINE_HEIGHT).into());
        style.inline_code = TextStyleRefinement {
            color: Some(faint),
            ..code_text_style(cx)
        };
        style.link = TextStyleRefinement {
            color: Some(faint),
            underline: Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(faint),
                wavy: false,
            }),
            ..Default::default()
        };
        let mut code_block = StyleRefinement::default();
        code_block.margin.bottom = Some(px(OUTPUT_LINE_HEIGHT).into());
        code_block.text = TextStyleRefinement {
            font_size: Some(ui(THOUGHT_CODE_SIZE).into()),
            line_height: Some(px(OUTPUT_LINE_HEIGHT).into()),
            color: Some(faint),
            ..code_text_style(cx)
        };
        style.code_block = code_block;
        let heading = || {
            Some(TextStyleRefinement {
                font_size: Some(ui(THOUGHT_BODY_SIZE).into()),
                line_height: Some(px(OUTPUT_LINE_HEIGHT).into()),
                font_weight: Some(FontWeight::SEMIBOLD),
                color: Some(faint),
                ..Default::default()
            })
        };
        style.heading_level_styles = Some(HeadingLevelStyles {
            h1: heading(),
            h2: heading(),
            h3: heading(),
            h4: heading(),
            h5: heading(),
            h6: heading(),
        });
        style.block_quote = TextStyleRefinement {
            color: Some(faint),
            ..Default::default()
        };
        style
    }

    pub(super) fn table_actions(&self, message_key: usize, cx: &Context<Self>) -> TableActionsFn {
        let view: WeakEntity<Self> = cx.entity().downgrade();
        let copied = self.copied.clone();
        Arc::new(move |table, range, _, cx| {
            let key: SharedString = format!("table-{message_key}-{}", range.start).into();
            let is_copied = copied.as_ref() == Some(&key);
            let muted = cx.theme().colors().text_muted;
            let table = table.to_string();
            let view = view.clone();
            h_flex()
                .id(ElementId::Name(key.clone()))
                .absolute()
                .top(px(4.))
                .right(px(4.))
                .h(px(CODE_ACTION_SIZE))
                .px(px(6.))
                .gap(px(4.))
                .rounded(px(5.))
                .cursor_pointer()
                .text_size(px(10.5))
                .text_color(muted)
                .bg(cx.theme().colors().editor_background)
                .border_1()
                .border_color(cx.theme().colors().border)
                .when(!is_copied, |this| {
                    this.invisible()
                        .group_hover(TABLE_GROUP, |style| style.visible())
                })
                .hover(|style| style.bg(ink(0.08, cx)))
                .tooltip(Tooltip::text(t!("Copy table as Markdown")))
                .child(
                    icon(
                        if is_copied {
                            IconName::AgentCheck
                        } else {
                            IconName::AgentCopy
                        },
                        12.,
                    )
                    .text_color(muted),
                )
                .when(is_copied, |this| this.child(t!("Copied")))
                .on_click(move |_, _, cx| {
                    cx.stop_propagation();
                    let key = key.clone();
                    let table = table.clone();
                    view.update(cx, |this, cx| this.copy(key, table, cx)).ok();
                })
                .into_any_element()
        })
    }

    pub(super) fn code_block_renderer(
        &self,
        message_key: usize,
        cx: &Context<Self>,
    ) -> CodeBlockRenderer {
        let view: WeakEntity<Self> = cx.entity().downgrade();
        let view_for_hide = view.clone();
        let copied = self.copied.clone();
        CodeBlockRenderer::Custom {
            render: Arc::new(move |kind, parsed, range, metadata, window, cx| {
                let colors = cx.theme().colors();
                let language: SharedString = match kind {
                    CodeBlockKind::FencedLang(language) => language.clone(),
                    CodeBlockKind::FencedSrc(path) => path
                        .path
                        .rsplit(['/', '\\'])
                        .next()
                        .map(|name| SharedString::from(name.to_string()))
                        .unwrap_or_default(),
                    _ => SharedString::default(),
                };
                let code = parsed
                    .source()
                    .get(metadata.content_range)
                    .unwrap_or_default()
                    .to_string();
                let key: SharedString = format!("code-{message_key}-{}", range.start).into();
                let is_copied = copied.as_ref() == Some(&key);
                let view = view.clone();
                let is_mermaid = language.eq_ignore_ascii_case("mermaid");
                let diagram = if is_mermaid {
                    view.upgrade().map(|chat| {
                        let shown_source = chat
                            .read(cx)
                            .diagram_sources_shown
                            .contains(code.trim_end());
                        let diagrams = chat.read(cx).diagrams.read(cx);
                        let diagram = diagrams.get(&code).cloned();
                        if diagrams.was_dropped(&code) {
                            let code = code.clone();
                            window.on_next_frame(move |_, cx| {
                                chat.update(cx, |chat, cx| chat.request_diagrams(vec![code], cx));
                            });
                        }
                        (shown_source, diagram)
                    })
                } else {
                    None
                };
                let toggle_key = key.clone();
                let toggle_code = code.trim_end().to_string();
                let diagram_view = view.clone();
                let muted = colors.text_muted;
                let ready_diagram = diagram.as_ref().and_then(|(shown_source, diagram)| {
                    matches!(diagram, Some(Diagram::Ready { .. })).then_some(*shown_source)
                });
                let failure = diagram.as_ref().and_then(|(_, diagram)| match diagram {
                    Some(Diagram::Failed(error)) => {
                        Some(t!("Couldn't draw this diagram: {error}", error = error))
                    }
                    _ => None,
                });
                let warning = cx.theme().status().warning;
                div()
                    .w_full()
                    .min_w_0()
                    .mb(px(MD_BLOCK_GAP))
                    .flex()
                    .flex_col()
                    .rounded(px(10.))
                    .border_1()
                    .border_color(colors.border)
                    .bg(ink(0.035, cx))
                    .overflow_hidden()
                    .child(
                        h_flex()
                            .h(px(CODE_HEADER_HEIGHT))
                            .flex_none()
                            .pl(px(12.))
                            .pr(px(5.))
                            .justify_between()
                            .border_b_1()
                            .border_color(colors.border)
                            .bg(ink(0.02, cx))
                            .child(
                                div()
                                    .min_w_0()
                                    .text_size(px(11.))
                                    .text_color(muted)
                                    .child(language),
                            )
                            .child(
                                h_flex()
                                    .flex_none()
                                    .gap(px(2.))
                                    .when_some(failure, |this, failure| {
                                        this.child(
                                            div()
                                                .id(ElementId::Name(
                                                    format!("{toggle_key}-failure").into(),
                                                ))
                                                .size(px(CODE_ACTION_SIZE))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .tooltip(Tooltip::text(failure))
                                                .child(
                                                    icon(IconName::AgentDangerTriangle, 13.)
                                                        .text_color(warning),
                                                ),
                                        )
                                    })
                                    .when_some(ready_diagram, |this, shown_source| {
                                        let view = diagram_view.clone();
                                        this.child(
                                            div()
                                                .id(ElementId::Name(
                                                    format!("{toggle_key}-toggle").into(),
                                                ))
                                                .size(px(CODE_ACTION_SIZE))
                                                .rounded(px(6.))
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .cursor_pointer()
                                                .hover(|style| style.bg(ink(0.08, cx)))
                                                .tooltip(Tooltip::text(if shown_source {
                                                    t!("Show diagram")
                                                } else {
                                                    t!("Show source")
                                                }))
                                                .child(
                                                    icon(
                                                        if shown_source {
                                                            IconName::Eye
                                                        } else {
                                                            IconName::FileCode
                                                        },
                                                        13.,
                                                    )
                                                    .text_color(muted),
                                                )
                                                .on_click(move |_, _, cx| {
                                                    cx.stop_propagation();
                                                    let code = toggle_code.clone();
                                                    view.update(cx, |this, cx| {
                                                        if !this.diagram_sources_shown.remove(&code)
                                                        {
                                                            this.diagram_sources_shown.insert(code);
                                                        }
                                                        cx.notify();
                                                    })
                                                    .ok();
                                                }),
                                        )
                                    })
                                    .child(
                                        h_flex()
                                            .id(ElementId::Name(key.clone()))
                                            .h(px(CODE_ACTION_SIZE))
                                            .px(px(6.))
                                            .gap(px(4.))
                                            .rounded(px(5.))
                                            .cursor_pointer()
                                            .text_size(px(10.5))
                                            .text_color(muted)
                                            .hover(|style| style.bg(ink(0.08, cx)))
                                            .tooltip(Tooltip::text(t!("Copy code")))
                                            .child(
                                                icon(
                                                    if is_copied {
                                                        IconName::AgentCheck
                                                    } else {
                                                        IconName::AgentCopy
                                                    },
                                                    12.,
                                                )
                                                .text_color(muted),
                                            )
                                            .when(is_copied, |this| this.child(t!("Copied")))
                                            .on_click(move |_, _, cx| {
                                                cx.stop_propagation();
                                                let key = key.clone();
                                                let code = code.clone();
                                                view.update(cx, |this, cx| {
                                                    this.copy(key, code, cx)
                                                })
                                                .ok();
                                            }),
                                    ),
                            ),
                    )
                    .when_some(
                        diagram.and_then(|(shown_source, diagram)| match diagram {
                            Some(diagram @ Diagram::Ready { .. }) if !shown_source => Some(diagram),
                            _ => None,
                        }),
                        |this, diagram| this.child(render_diagram(diagram, diagram_view.clone())),
                    )
            }),
            transform: None,
            hide_body: Some(Arc::new({
                let view = view_for_hide;
                move |kind, code, cx| {
                    let is_mermaid = matches!(kind, CodeBlockKind::FencedLang(language) if language.eq_ignore_ascii_case("mermaid"));
                    is_mermaid
                        && view.upgrade().is_some_and(|chat| {
                            let chat = chat.read(cx);
                            !chat.diagram_sources_shown.contains(code.trim_end())
                                && chat.diagrams.read(cx).is_ready(code)
                        })
                }
            })),
        }
    }
}
