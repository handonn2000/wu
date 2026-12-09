use super::*;

pub(crate) fn agent_icon(kind: &AgentProfileId, cx: &App) -> Icon {
    let registry = agent_spi::agent_registry(cx);
    let icon = Icon::new(registry.icon(kind));
    match registry.brand_rgb(kind) {
        Some(hex) => icon.color(Color::Custom(rgb(hex).into())),
        None => icon,
    }
}

pub(super) fn glyph(name: IconName, size: f32, color: Hsla) -> Svg {
    svg()
        .path(name.path())
        .size(px(size))
        .flex_none()
        .text_color(color)
}

pub(super) fn brand_glyph(kind: &AgentProfileId, size: f32, untinted: Hsla, cx: &App) -> Svg {
    let registry = agent_spi::agent_registry(cx);
    glyph(
        registry.icon(kind),
        size,
        registry
            .brand_rgb(kind)
            .map(|hex| rgb(hex).into())
            .unwrap_or(untinted),
    )
}

pub(super) fn back_glyph(size: f32, color: Hsla) -> Svg {
    glyph(IconName::AgentArrowRight, size, color)
        .with_transformation(Transformation::rotate(radians(std::f32::consts::PI)))
}

pub(super) fn is_dark(cx: &App) -> bool {
    !cx.theme().appearance.is_light()
}

pub(super) fn menu_row(id: impl Into<ElementId>, cx: &App) -> Stateful<Div> {
    let text = cx.theme().colors().text;
    let hover = selected_row(cx);
    h_flex()
        .id(id)
        .gap(px(10.))
        .px(px(8.))
        .py(px(6.))
        .rounded(px(MENU_ITEM_RADIUS))
        .text_size(ui(13.))
        .cursor_pointer()
        .text_color(text.opacity(0.9))
        .hover(move |style| style.bg(hover).text_color(text))
}

pub(super) fn permission_color(mode: PermissionMode, resting: Hsla, cx: &App) -> Hsla {
    if mode == PermissionMode::FullAccess {
        cx.theme().status().error
    } else {
        resting
    }
}

pub(super) fn selected_ring(cx: &App) -> Vec<BoxShadow> {
    let color = if is_dark(cx) {
        hairline(0.09, cx)
    } else {
        hsla(0., 0., 0., 0.07)
    };
    vec![BoxShadow {
        color,
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(1.),
        inset: true,
    }]
}

pub(super) fn empty_list_note(copy: SharedString, cx: &App) -> AnyElement {
    div()
        .px(px(8.))
        .py(px(24.))
        .text_size(ui(12.))
        .text_color(cx.theme().colors().text_muted)
        .text_center()
        .child(copy)
        .into_any_element()
}

pub(super) fn skeleton_rows(cx: &App) -> AnyElement {
    let wash = ink(0.05, cx);
    v_flex()
        .gap(px(8.))
        .py(px(6.))
        .px(px(4.))
        .children((0..5).map(move |index| {
            div()
                .h(px(14.))
                .w(relative(SKELETON_WIDTHS[index % SKELETON_WIDTHS.len()]))
                .rounded(px(7.))
                .bg(wash)
                .opacity(0.55)
        }))
        .into_any_element()
}

pub(super) fn compact_list_height(rows: usize) -> f32 {
    let rows = if rows == 0 {
        4.
    } else {
        (rows as f32).min(COMPACT_LIST_ROWS)
    };
    rows * (COMPACT_ROW_HEIGHT + MENU_GAP) + 2. * CARD_INSET
}

pub(super) fn full_tray_height(setting_count: usize, has_slider: bool) -> f32 {
    if setting_count == 0 && !has_slider {
        return 0.;
    }
    let slider = if has_slider {
        FULL_SLIDER_LABEL_HEIGHT + SLIDER_HEIGHT + MENU_GAP
    } else {
        0.
    };
    (setting_count as f32 * (FULL_SETTING_HEIGHT + MENU_GAP) + slider + 7.)
        .min(FULL_TRAY_MAX_HEIGHT)
}

pub(super) fn compact_options_height(count: usize) -> f32 {
    CARD_INSET - MENU_GAP + count.min(OPTIONS_MAX_ROWS) as f32 * (COMPACT_SETTING_HEIGHT + MENU_GAP)
}

pub(super) fn shadow(color: Hsla, y: f32, blur: f32, spread: f32, inset: bool) -> BoxShadow {
    BoxShadow {
        color,
        offset: point(px(0.), px(y)),
        blur_radius: px(blur),
        spread_radius: px(spread),
        inset,
    }
}

pub(super) fn white(alpha: f32) -> Hsla {
    hsla(0., 0., 1., alpha)
}

pub(super) fn black(alpha: f32) -> Hsla {
    hsla(0., 0., 0., alpha)
}

pub(super) fn vertical(top: Hsla, bottom: Hsla) -> Background {
    linear_gradient(
        180.,
        linear_color_stop(top, 0.),
        linear_color_stop(bottom, 1.),
    )
}

pub(super) struct Plate {
    pub(super) background: Background,
    pub(super) rim: Hsla,
    pub(super) shadows: Vec<BoxShadow>,
}

impl Plate {
    pub(super) fn light(dark: bool) -> Self {
        if dark {
            return Self {
                background: vertical(white(0.08), white(0.05)),
                rim: white(0.09),
                shadows: vec![
                    shadow(white(0.07), 1., 0., 0., true),
                    shadow(black(0.16), 1., 2., 0., false),
                ],
            };
        }
        Self {
            background: vertical(black(0.075), black(0.04)),
            rim: black(0.08),
            shadows: vec![
                shadow(black(0.08), 1., 2., 0., true),
                shadow(white(0.55), -1., 0., 0., true),
            ],
        }
    }

    pub(super) fn accent(base: Hsla, dark: bool, glow: f32) -> Self {
        let top = mix(base, white(base.a), if dark { 0.06 } else { 0.22 });
        let rim = if dark {
            mix(base, white(base.a), 0.35).opacity(0.35)
        } else {
            mix(base, black(1.), 0.14)
        };
        let highlight = white(if dark { 0.12 } else { 0.32 });
        let ring = white(if dark { 0. } else { 0.22 });
        let halo = base.opacity(if dark { 0. } else { 0.14 } + 0.3 * glow);
        Self {
            background: vertical(top, base),
            rim,
            shadows: vec![
                shadow(highlight, 1., 0., 0., true),
                shadow(ring, 0., 0., 1., true),
                shadow(halo, 2. + 2. * glow, 6. + 14. * glow, 0., false),
            ],
        }
    }

    pub(super) fn thumb(dark: bool) -> Self {
        let mut shadows = vec![
            shadow(white(0.8), 1., 0., 0., true),
            shadow(black(if dark { 0.22 } else { 0.14 }), 1., 2., 0., false),
        ];
        if !dark {
            shadows.push(shadow(black(0.06), 2., 6., 0., false));
        }
        Self {
            background: vertical(hsla(0., 0., 1., 1.), hsla(0., 0., 0.965, 1.)),
            rim: black(if dark { 0.12 } else { 0.11 }),
            shadows,
        }
    }

    pub(super) fn apply<E: Styled>(self, element: E) -> E {
        element
            .bg(self.background)
            .border_1()
            .border_color(self.rim)
            .shadow(self.shadows)
    }

    pub(super) fn paint(&self, window: &mut Window, bounds: Bounds<Pixels>, radius: f32) {
        let corners = Corners::all(px(radius));
        window.paint_drop_shadows(bounds, corners, &self.shadows);
        window.paint_quad(gpui::quad(
            bounds,
            corners,
            self.background,
            px(1.),
            self.rim,
            gpui::BorderStyle::default(),
        ));
        window.paint_inset_shadows(bounds, corners, &self.shadows);
    }
}

pub(super) fn next_choice(option: &ModelOption, current: &str) -> Option<String> {
    option
        .choices
        .iter()
        .position(|choice| choice.id == current)
        .and_then(|index| option.choices.get((index + 1) % option.choices.len()))
        .or_else(|| option.choices.first())
        .map(|choice| choice.id.clone())
}

pub(super) enum SettingAction {
    Option { id: String, choice: String },
}

pub(super) struct SettingRow {
    pub(super) id: SharedString,
    pub(super) label: SharedString,
    pub(super) value: SharedString,
    pub(super) action: Option<SettingAction>,
    pub(super) choices: Option<OptionChoices>,
}

pub(super) struct OptionChoices {
    pub(super) option_id: String,
    pub(super) current: String,
    pub(super) choices: Vec<(String, SharedString)>,
}

impl SettingRow {
    pub(super) fn option(selection: &Selection, option: &ModelOption) -> Self {
        let current = selection.choice(option).to_string();
        let value = option
            .choices
            .iter()
            .find(|choice| choice.id == current)
            .map(|choice| choice.label.clone())
            .unwrap_or_else(|| current.clone());
        Self {
            id: SharedString::from(format!("option-{}", option.id)),
            label: option.label.clone().into(),
            value: value.into(),
            action: next_choice(option, &current).map(|choice| SettingAction::Option {
                id: option.id.clone(),
                choice,
            }),
            choices: (option.choices.len() <= MAX_SEGMENTED_CHOICES).then(|| OptionChoices {
                option_id: option.id.clone(),
                current,
                choices: option
                    .choices
                    .iter()
                    .map(|choice| (choice.id.clone(), choice.label.clone().into()))
                    .collect(),
            }),
        }
    }
}

pub(crate) struct Selection {
    pub model: Option<Model>,
    pub reasoning: Option<ReasoningLevel>,
    pub options: serde_json::Map<String, serde_json::Value>,
}

impl Selection {
    pub fn resolve(models: &[Model], settings: &RunSettings) -> Self {
        let model = view::selected_catalog_model(models, settings.model.as_deref()).cloned();
        let reasoning = model
            .as_ref()
            .and_then(|model| view::clamp_reasoning(settings.reasoning, &model.reasoning_levels));
        let options = model
            .as_ref()
            .map(|model| view::offered_options(model, settings.options.clone()))
            .unwrap_or_default();
        Self {
            model,
            reasoning,
            options,
        }
    }

    pub fn model_label(
        &self,
        settings: &RunSettings,
        kind: &AgentProfileId,
        cx: &App,
    ) -> SharedString {
        match (&self.model, &settings.model) {
            (Some(model), _) => model.label.clone().into(),
            (None, Some(id)) => id.clone().into(),
            (None, None) => agent_spi::agent_registry(cx).display_name(kind),
        }
    }

    pub fn choice<'a>(&'a self, option: &'a ModelOption) -> &'a str {
        self.options
            .get(&option.id)
            .and_then(|choice| choice.as_str())
            .unwrap_or(&option.default_choice)
    }

    pub fn fast_on(&self) -> bool {
        self.fast().is_some_and(|(_, _, _, is_on)| is_on)
    }

    pub(super) fn fast(&self) -> Option<(String, String, String, bool)> {
        let model = self.model.as_ref()?;
        model.options.iter().find_map(|option| {
            let (on, off) = view::fast_mode_values(option)?;
            let is_on = self.choice(option) == on;
            Some((option.id.clone(), on.to_string(), off.to_string(), is_on))
        })
    }

    pub(super) fn ladder(&self) -> Vec<ReasoningLevel> {
        self.model
            .as_ref()
            .map(|model| model.reasoning_levels.clone())
            .unwrap_or_default()
    }

    pub(super) fn option_rows(&self, hidden: impl Fn(&ModelOption) -> bool) -> Vec<SettingRow> {
        self.model
            .iter()
            .flat_map(|model| model.options.iter())
            .filter(|option| !option.choices.is_empty() && !hidden(option))
            .map(|option| SettingRow::option(self, option))
            .collect()
    }
}
