use super::*;

pub(crate) fn code_font(cx: &App) -> Font {
    ThemeSettings::get_global(cx).buffer_font.clone()
}

pub(super) fn code_text_style(cx: &App) -> TextStyleRefinement {
    let font = code_font(cx);
    TextStyleRefinement {
        font_family: Some(font.family),
        font_features: Some(font.features),
        font_fallbacks: font.fallbacks,
        font_weight: Some(font.weight),
        font_style: Some(font.style),
        ..Default::default()
    }
}

pub(super) fn render_diagram(diagram: Diagram, view: WeakEntity<ChatView>) -> AnyElement {
    let Diagram::Ready {
        image,
        width,
        height,
    } = diagram
    else {
        return gpui::Empty.into_any_element();
    };
    div()
        .id(SharedString::from(format!("agent-diagram-{}", image.id())))
        .w_full()
        .max_w(px(width))
        .mx_auto()
        .max_h(px(DIAGRAM_MAX_HEIGHT))
        .aspect_ratio(width / height.max(1.))
        .cursor_pointer()
        .child(
            img(image.clone())
                .size_full()
                .object_fit(ObjectFit::Contain),
        )
        .on_click(move |_, window, cx| {
            cx.stop_propagation();
            let image = image.clone();
            view.update(cx, |this, cx| this.open_image_data(image, window, cx))
                .ok();
        })
        .into_any_element()
}

pub(super) fn format_bytes(bytes: usize) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.0} KB", bytes as f64 / 1024.)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024. * 1024.))
    }
}

pub(super) fn subagent_title(call: &ToolCall) -> SharedString {
    let (name, input) = match call {
        ToolCall::Unknown { name, input } => (name.as_str(), input.as_ref()),
        ToolCall::Mcp { tool, input, .. } => (tool.as_str(), input.as_ref()),
        _ => return t!("Subagent"),
    };
    let candidates = [
        Some(name),
        input.and_then(|input| input.get("description")?.as_str()),
        input.and_then(|input| input.get("prompt")?.as_str()),
    ];
    candidates
        .into_iter()
        .flatten()
        .map(|text| view::single_line(text.strip_prefix("Agent").unwrap_or(text)))
        .map(|text| text.trim_start_matches(':').trim().to_string())
        .find(|text| !text.is_empty())
        .map_or_else(|| t!("Subagent"), Into::into)
}

pub(super) fn icon(name: IconName, size: f32) -> Svg {
    svg().path(name.path()).size(px(size)).flex_none()
}

pub(super) fn shimmer_amount(x: f32, phase: f32) -> f32 {
    let primary_center = -2.5 + phase.clamp(0., 1.) * 6.;
    (-2..=2)
        .map(|copy| primary_center + copy as f32 * 3.)
        .map(|center| (1. - (x - center).abs() / TOOL_SHIMMER_HALF_WIDTH).clamp(0., 1.))
        .fold(0., f32::max)
}

pub(super) fn shimmer_overlay(
    text: SharedString,
    phase: f32,
    base: Hsla,
    peak: Hsla,
) -> impl IntoElement {
    canvas(
        move |bounds, window, _| {
            let font = window.text_style().font();
            let run = |color: Hsla| TextRun {
                len: text.len(),
                font: font.clone(),
                color,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let text_system = window.text_system();
            let probe =
                text_system.shape_line(text.clone(), px(TOOL_TEXT_SIZE), &[run(peak)], None);
            let text_width = f32::from(probe.width()).min(f32::from(bounds.size.width));
            let strip_count = (text_width / TOOL_SHIMMER_STRIP_WIDTH).ceil() as usize;
            let mut strips = Vec::with_capacity(strip_count);
            for strip in 0..strip_count {
                let left = strip as f32 * TOOL_SHIMMER_STRIP_WIDTH;
                let right = ((strip + 1) as f32 * TOOL_SHIMMER_STRIP_WIDTH).min(text_width);
                let x = (left + right) * 0.5 / text_width.max(1.);
                let amount = shimmer_amount(x, phase);
                if amount <= 0.001 {
                    continue;
                }
                let line = text_system.shape_line(
                    text.clone(),
                    px(TOOL_TEXT_SIZE),
                    &[run(mix(base, peak, amount))],
                    None,
                );
                strips.push((left, right, line));
            }
            strips
        },
        move |bounds, strips, window, cx| {
            for (left, right, line) in strips {
                let mask = ContentMask {
                    bounds: Bounds {
                        origin: point(bounds.origin.x + px(left), bounds.origin.y),
                        size: size(px(right - left), bounds.size.height),
                    },
                };
                window.with_content_mask(Some(mask), |window| {
                    line.paint(
                        bounds.origin,
                        px(TOOL_LINE_HEIGHT),
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    )
                    .log_err();
                });
            }
        },
    )
    .absolute()
    .inset_0()
}

pub(super) fn shimmer_title(
    text: SharedString,
    id: ElementId,
    base: Hsla,
    peak: Hsla,
) -> AnyElement {
    div()
        .relative()
        .h_full()
        .min_w_0()
        .flex_1()
        .overflow_hidden()
        .child(text.clone())
        .with_animation(id, working_animation(GROUP_SHIMMER), move |title, phase| {
            title.child(shimmer_overlay(text.clone(), phase, base, peak))
        })
        .into_any_element()
}

pub(super) fn activity_ribbon(path: &mut PathBuilder, points: &[Point<Pixels>]) {
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return;
    };
    let mut left = Vec::with_capacity(points.len());
    let mut right = Vec::with_capacity(points.len());
    for (position, current) in points.iter().enumerate() {
        let previous = points.get(position.wrapping_sub(1)).unwrap_or(first);
        let next = points.get(position + 1).unwrap_or(last);
        let dx = f32::from(next.x - previous.x);
        let dy = f32::from(next.y - previous.y);
        let length = dx.hypot(dy).max(0.0001);
        let normal = point(px(-dy / length * 0.5), px(dx / length * 0.5));
        left.push(*current + normal);
        right.push(*current - normal);
    }
    let Some(start) = left.first() else {
        return;
    };
    path.move_to(*start);
    for corner in left.iter().skip(1).chain(right.iter().rev()) {
        path.line_to(*corner);
    }
    path.close();
}

pub(super) fn activity_branch_points() -> Vec<Point<f32>> {
    let mut points: Vec<Point<f32>> = (0..=24)
        .map(|step| {
            let t = step as f32 / 24.;
            point(
                TREE_BEND_RADIUS * t * t,
                TREE_BEND_RADIUS * (2. * t - t * t),
            )
        })
        .collect();
    points.push(point(TREE_BRANCH_END_X - TREE_TRUNK_X, TREE_BEND_RADIUS));
    points
}

pub(super) fn activity_rail(
    icon_name: IconName,
    tint: Hsla,
    continues: bool,
    color: Hsla,
) -> impl IntoElement {
    div()
        .relative()
        .w(px(TREE_GUTTER))
        .flex_none()
        .child(
            canvas(
                |_, _, _| (),
                move |bounds, _, window, _| {
                    let x = bounds.origin.x + px(TREE_TRUNK_X);
                    let bend_y = bounds.origin.y + px(TREE_ROW_HEIGHT / 2. - TREE_BEND_RADIUS);
                    let bottom = if continues { bounds.bottom() } else { bend_y };
                    let mut tree = PathBuilder::fill().with_style(PathStyle::Fill(
                        FillOptions::default().with_fill_rule(FillRule::NonZero),
                    ));
                    activity_ribbon(&mut tree, &[point(x, bounds.origin.y), point(x, bottom)]);
                    let branch: Vec<Point<Pixels>> = activity_branch_points()
                        .into_iter()
                        .map(|offset| point(x + px(offset.x), bend_y + px(offset.y)))
                        .collect();
                    activity_ribbon(&mut tree, &branch);
                    if let Ok(path) = tree.build() {
                        window.paint_path(path, color);
                    }
                },
            )
            .absolute()
            .inset_0(),
        )
        .child(
            icon(icon_name, TREE_ICON_SIZE)
                .absolute()
                .left(px(TREE_ICON_LEFT))
                .top(px(TREE_ROW_HEIGHT / 2. - TREE_ICON_SIZE / 2.))
                .text_color(tint),
        )
}

pub(super) fn detail_separator() -> impl IntoElement {
    div().h(px(DETAIL_SEPARATOR)).flex_none()
}

pub(super) fn detail_lines(
    lines: Vec<String>,
    hidden: usize,
    color: Hsla,
    font: Font,
) -> impl IntoElement {
    v_flex()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .py(px(6.))
        .font(font)
        .text_size(px(TOOL_TEXT_SIZE))
        .children(lines.into_iter().map(move |line| {
            div()
                .h(px(OUTPUT_LINE_HEIGHT))
                .w_full()
                .min_w_0()
                .flex()
                .items_center()
                .text_color(color)
                .child(div().w_full().min_w_0().truncate().child(line))
        }))
        .when(hidden > 0, |this| {
            this.child(
                div()
                    .h(px(OUTPUT_LINE_HEIGHT))
                    .flex()
                    .items_center()
                    .text_size(px(TOOL_TEXT_SIZE))
                    .text_color(color)
                    .child(t!("… {count} more lines", count = hidden)),
            )
        })
}

#[derive(Debug, PartialEq)]
pub(super) struct ClippedLines {
    pub(super) lines: Vec<String>,
    pub(super) hidden: usize,
}

pub(super) fn wrapped_line_count(line: &str, columns: usize) -> usize {
    line.chars().count().div_ceil(columns).max(1)
}

pub(super) fn clip_lines(text: &str, columns: usize, max_lines: usize) -> ClippedLines {
    let mut lines = Vec::new();
    let mut hidden = 0;
    for line in text.trim_end().lines() {
        if lines.len() >= max_lines {
            hidden += wrapped_line_count(line, columns);
            continue;
        }
        let mut rest = line;
        loop {
            let split = rest
                .char_indices()
                .nth(columns)
                .map_or(rest.len(), |(index, _)| index);
            let (chunk, tail) = rest.split_at(split);
            lines.push(chunk.to_string());
            rest = tail;
            if rest.is_empty() {
                break;
            }
            if lines.len() >= max_lines {
                hidden += wrapped_line_count(rest, columns);
                break;
            }
        }
    }
    ClippedLines { lines, hidden }
}

pub(super) fn plain_code_block_renderer() -> CodeBlockRenderer {
    CodeBlockRenderer::Custom {
        render: Arc::new(|_, _, _, _, _, _| div().w_full()),
        transform: None,
        hide_body: None,
    }
}

pub(super) fn spinner_opacity(t: f32) -> f32 {
    let t = t.rem_euclid(1.);
    if t < 0.45 {
        1. + (SUBAGENT_SPINNER_DIM - 1.) * (t / 0.45)
    } else if t < 0.92 {
        SUBAGENT_SPINNER_DIM
    } else {
        SUBAGENT_SPINNER_DIM + (1. - SUBAGENT_SPINNER_DIM) * ((t - 0.92) / 0.08)
    }
}

pub(super) fn subagent_spinner(id: SharedString, accent: Hsla, is_light: bool) -> impl IntoElement {
    const RING: [[usize; 2]; 3] = [[0, 1], [5, 2], [4, 3]];
    let mut light = accent;
    let mut deep = accent;
    if is_light {
        light.l = (light.l + 0.11).min(0.76);
        light.s *= 0.78;
        deep.l = (deep.l - 0.09).max(0.22);
    } else {
        light.l = (light.l + 0.14).min(0.9);
        light.s *= 0.72;
        deep.l = (deep.l - 0.08).max(0.22);
    }
    let tints = [light, accent, deep];
    let cell = SUBAGENT_SPINNER_CELL;
    v_flex()
        .flex_none()
        .gap(px(cell / 2.))
        .children(tints.into_iter().enumerate().map(move |(row, tint)| {
            let id = id.clone();
            h_flex()
                .gap(px(cell / 2.))
                .children((0..2).map(move |column| {
                    let phase = RING[row][column] as f32 / 6.;
                    div()
                        .size(px(cell))
                        .rounded(px(cell / 2.))
                        .bg(tint)
                        .with_animation(
                            ElementId::Name(format!("{id}-{row}-{column}").into()),
                            working_animation(SUBAGENT_SPINNER_PERIOD),
                            move |cell, delta| cell.opacity(spinner_opacity(delta + phase)),
                        )
                }))
        }))
}

pub(super) fn tool_icon(call: &ToolCall) -> IconName {
    match call {
        ToolCall::Exec { .. } => IconName::AgentTerminal,
        ToolCall::ReadFile { .. } | ToolCall::ApplyPatch { .. } => IconName::AgentDocument,
        ToolCall::WriteFile { .. } => IconName::AgentDocumentAdd,
        ToolCall::EditFile { .. } => IconName::AgentPen,
        ToolCall::Search { .. } => IconName::AgentMagnifer,
        ToolCall::Glob { .. } => IconName::AgentFolderWithFiles,
        ToolCall::WebFetch { .. } | ToolCall::WebSearch { .. } => IconName::AgentGlobal,
        ToolCall::Todo { .. } => IconName::AgentChecklist,
        call if call.is_subagent_spawn() => IconName::AgentBot,
        ToolCall::Unknown { name, .. } if name == "Wait for agents" => IconName::AgentBot,
        ToolCall::Mcp { .. } | ToolCall::Unknown { .. } => IconName::AgentWidget,
    }
}
