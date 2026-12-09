use super::*;

pub(super) fn notify_settings_errors(
    result: settings::SettingsParseResult,
    is_user: bool,
    cx: &mut App,
) {
    if let settings::ParseStatus::Failed { error: err } = &result.parse_status {
        let settings_type = if is_user { "user" } else { "global" };
        log::error!("Failed to load {} settings: {err}", settings_type);
    }

    let error = match result.parse_status {
        settings::ParseStatus::Failed { error } => Some(anyhow::format_err!(error)),
        settings::ParseStatus::Success => None,
        settings::ParseStatus::Unchanged => return,
    };
    let id = NotificationId::Named(format!("failed-to-parse-settings-{is_user}").into());

    match error {
        Some(error) => {
            // Local settings errors are displayed by the projects
            if error
                .downcast_ref::<InvalidSettingsError>()
                .is_none_or(|error| !matches!(error, InvalidSettingsError::LocalSettings { .. }))
            {
                show_app_notification(id, cx, move |cx| {
                    cx.new(|cx| {
                        MessageNotification::new(
                            t!("Invalid user settings file\n{error}", error = error),
                            cx,
                        )
                        .primary_message(t!("Open Settings File"))
                        .primary_icon(IconName::Settings)
                        .primary_on_click(|window, cx| {
                            window.dispatch_action(wu_actions::OpenSettingsFile.boxed_clone(), cx);
                            cx.emit(DismissEvent);
                        })
                    })
                });
            }
        }
        None => dismiss_app_notification(&id, cx),
    }
}

pub(super) fn init_global_config_error_notifications(cx: &mut App) {
    cx.observe_new(|_: &mut SettingsObserver, _, cx| {
        cx.subscribe_self::<SettingsObserverEvent>(|_, event, cx| {
            let (result, file_kind, message_template, on_click): (
                _,
                _,
                _,
                fn(&mut Window, &mut App),
            ) = match event {
                SettingsObserverEvent::GlobalTasksUpdated(result) => (
                    result,
                    "tasks",
                    n!("Invalid global tasks file\n{error}"),
                    |window, cx| window.dispatch_action(OpenTasks.boxed_clone(), cx),
                ),
                SettingsObserverEvent::GlobalDebugScenariosUpdated(result) => (
                    result,
                    "debug scenarios",
                    n!("Invalid global debug scenarios file\n{error}"),
                    |window, cx| window.dispatch_action(OpenDebugTasks.boxed_clone(), cx),
                ),
                _ => return,
            };
            let id = NotificationId::Named(format!("invalid-global-{file_kind}-file").into());
            match result {
                Ok(_) => dismiss_app_notification(&id, cx),
                Err(error) => {
                    let message = i18n::format(
                        i18n::translate(message_template),
                        &[("error", &error as &dyn std::fmt::Display)],
                    );
                    show_app_notification(id, cx, move |cx| {
                        cx.new(|cx| {
                            MessageNotification::new(message.clone(), cx)
                                .primary_message(t!("Open File"))
                                .primary_icon(IconName::Settings)
                                .primary_on_click(move |window, cx| {
                                    on_click(window, cx);
                                    cx.emit(DismissEvent);
                                })
                        })
                    });
                }
            }
        })
        .detach();
    })
    .detach();
}

#[derive(Copy, Clone, Debug, settings::RegisterSetting)]
pub(super) struct CursorHideModeSetting(gpui::CursorHideMode);

impl Settings for CursorHideModeSetting {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self(match content.hide_mouse.unwrap_or_default() {
            settings::HideMouseMode::Never => gpui::CursorHideMode::Never,
            settings::HideMouseMode::OnTyping => gpui::CursorHideMode::OnTyping,
            settings::HideMouseMode::OnTypingAndAction => gpui::CursorHideMode::OnTypingAndAction,
        })
    }
}

pub(super) fn init_cursor_hide_mode(cx: &mut App) {
    let apply = |cx: &mut App| cx.set_cursor_hide_mode(CursorHideModeSetting::get_global(cx).0);
    apply(cx);
    cx.observe_global::<SettingsStore>(apply).detach();
}

pub(super) fn init_app_appearance(cx: &mut App) {
    // Force the native window chrome (border + titlebar) to match the selected theme.
    // `System` follows the OS (no override); any other theme forces its appearance, so a
    // dark theme doesn't render a light window border when the system is in light mode.
    let apply = |cx: &mut App| {
        let appearance = match ThemeSettings::get_global(cx).theme.mode() {
            Some(theme_settings::ThemeAppearanceMode::System) => None,
            _ => Some(match cx.theme().appearance() {
                theme::Appearance::Light => gpui::WindowAppearance::Light,
                theme::Appearance::Dark => gpui::WindowAppearance::Dark,
            }),
        };
        cx.set_window_appearance(appearance);
    };
    apply(cx);
    cx.observe_global::<SettingsStore>(apply).detach();
}

#[derive(Copy, Clone, Debug, settings::RegisterSetting)]
pub(super) struct ReduceMotionSetting(settings::ReduceMotionMode);

impl Settings for ReduceMotionSetting {
    fn from_settings(content: &settings::SettingsContent) -> Self {
        Self(content.reduce_motion.unwrap_or_default())
    }
}

pub(super) fn init_reduce_motion(cx: &mut App) {
    let apply = |cx: &mut App| {
        let reduce_motion = ReduceMotionSetting::get_global(cx).0 == settings::ReduceMotionMode::On;
        cx.set_reduce_motion(reduce_motion);
    };
    apply(cx);
    cx.observe_global::<SettingsStore>(apply).detach();
}

pub fn watch_settings_files(fs: Arc<dyn fs::Fs>, cx: &mut App) {
    SettingsStore::update_global(cx, move |store, cx| {
        store.watch_settings_files(fs, cx, |settings_file, result, cx| {
            let is_user = matches!(settings_file, SettingsFile::User);
            notify_settings_errors(result, is_user, cx);
        });
    });
}

pub fn handle_keymap_file_changes(
    mut user_keymap_file_rx: mpsc::UnboundedReceiver<String>,
    user_keymap_watcher: gpui::Task<()>,
    cx: &mut App,
) {
    let (base_keymap_tx, mut base_keymap_rx) = mpsc::unbounded();
    let (keyboard_layout_tx, mut keyboard_layout_rx) = mpsc::unbounded();
    let mut old_base_keymap = *BaseKeymap::get_global(cx);

    cx.observe_global::<SettingsStore>(move |cx| {
        let new_base_keymap = *BaseKeymap::get_global(cx);

        if new_base_keymap != old_base_keymap {
            old_base_keymap = new_base_keymap;

            base_keymap_tx.unbounded_send(()).unwrap();
        }
    })
    .detach();

    #[cfg(target_os = "windows")]
    {
        let mut current_layout_id = cx.keyboard_layout().id().to_string();
        cx.on_keyboard_layout_change(move |cx| {
            let next_layout_id = cx.keyboard_layout().id();
            if next_layout_id != current_layout_id {
                current_layout_id = next_layout_id.to_string();
                keyboard_layout_tx.unbounded_send(()).ok();
            }
        })
        .detach();
    }

    #[cfg(not(target_os = "windows"))]
    {
        let mut current_mapping = cx.keyboard_mapper().get_key_equivalents().cloned();
        cx.on_keyboard_layout_change(move |cx| {
            let next_mapping = cx.keyboard_mapper().get_key_equivalents();
            if current_mapping.as_ref() != next_mapping {
                current_mapping = next_mapping.cloned();
                keyboard_layout_tx.unbounded_send(()).ok();
            }
        })
        .detach();
    }

    load_default_keymap(cx);

    struct KeymapParseErrorNotification;
    let notification_id = NotificationId::unique::<KeymapParseErrorNotification>();

    cx.spawn(async move |cx| {
        let _user_keymap_watcher = user_keymap_watcher;
        let mut user_keymap_content = String::new();
        loop {
            select_biased! {
                _ = base_keymap_rx.next() => {},
                _ = keyboard_layout_rx.next() => {},
                content = user_keymap_file_rx.next() => {
                    if let Some(content) = content {
                        user_keymap_content = content;
                    }
                }
            };
            cx.update(|cx| {
                let load_result = KeymapFile::load(&user_keymap_content, cx);
                match load_result {
                    KeymapFileLoadResult::Success { key_bindings } => {
                        reload_keymaps(cx, key_bindings);
                        dismiss_app_notification(&notification_id.clone(), cx);
                    }
                    KeymapFileLoadResult::SomeFailedToLoad {
                        key_bindings,
                        error_message,
                    } => {
                        if !key_bindings.is_empty() {
                            reload_keymaps(cx, key_bindings);
                        }
                        show_keymap_file_load_error(notification_id.clone(), error_message, cx);
                    }
                    KeymapFileLoadResult::JsonParseFailure { error } => {
                        show_keymap_file_json_error(notification_id.clone(), &error, cx)
                    }
                }
            });
        }
    })
    .detach();
}

pub(super) fn show_keymap_file_json_error(
    notification_id: NotificationId,
    error: &anyhow::Error,
    cx: &mut App,
) {
    let message = t!(
        "JSON parse error in keymap file. Bindings not reloaded.\n\n{error}",
        error = error
    );
    show_app_notification(notification_id, cx, move |cx| {
        cx.new(|cx| {
            MessageNotification::new(message.clone(), cx)
                .primary_message(t!("Open Keymap File"))
                .primary_icon(IconName::Settings)
                .primary_on_click(|window, cx| {
                    window.dispatch_action(wu_actions::OpenKeymapFile.boxed_clone(), cx);
                    cx.emit(DismissEvent);
                })
        })
    });
}

pub(super) fn show_keymap_file_load_error(
    notification_id: NotificationId,
    error_message: MarkdownString,
    cx: &mut App,
) {
    show_markdown_app_notification(
        notification_id,
        error_message,
        t!("Open Keymap File"),
        |window, cx| {
            window.dispatch_action(wu_actions::OpenKeymapFile.boxed_clone(), cx);
            cx.emit(DismissEvent);
        },
        cx,
    )
}

pub(super) fn show_markdown_app_notification<F>(
    notification_id: NotificationId,
    message: MarkdownString,
    primary_button_message: SharedString,
    primary_button_on_click: F,
    cx: &mut App,
) where
    F: 'static + Send + Sync + Fn(&mut Window, &mut Context<MessageNotification>),
{
    let markdown = cx.new(|cx| Markdown::new(message.0.into(), None, None, cx));
    let primary_button_on_click = Arc::new(primary_button_on_click);

    show_app_notification(notification_id, cx, move |cx| {
        let markdown = markdown.clone();
        let primary_button_message = primary_button_message.clone();
        let primary_button_on_click = primary_button_on_click.clone();

        cx.new(move |cx| {
            MessageNotification::new_from_builder(cx, move |window, cx| {
                image_cache(retain_all("notification-cache"))
                    .child(div().text_ui(cx).child(MarkdownElement::new(
                        markdown.clone(),
                        MarkdownStyle::themed(MarkdownFont::Editor, window, cx),
                    )))
                    .into_any()
            })
            .primary_message(primary_button_message)
            .primary_icon(IconName::Settings)
            .primary_on_click_arc(primary_button_on_click)
        })
    })
}

pub(super) fn reload_keymaps(cx: &mut App, mut user_key_bindings: Vec<KeyBinding>) {
    cx.clear_key_bindings();
    load_default_keymap(cx);

    for key_binding in &mut user_key_bindings {
        key_binding.set_meta(KeybindSource::User.meta());
    }
    cx.bind_keys(user_key_bindings);

    refresh_app_menus(cx);
    // todo: nicer api here?
    keymap_editor::KeymapEventChannel::trigger_keymap_changed(cx);
}

pub(super) fn refresh_app_menus(cx: &mut App) {
    let menus = app_menus(cx);
    cx.set_menus(menus);
    // On Windows, this is set in the `update_jump_list` method of the `HistoryManager`.
    #[cfg(not(target_os = "windows"))]
    cx.set_dock_menu(vec![gpui::MenuItem::action(
        t!("New Window"),
        workspace::NewWindow,
    )]);
}

pub fn init_ui_language(cx: &mut App) {
    let ui_language = |cx: &App| {
        if cfg!(debug_assertions) && std::env::var_os("WU_PSEUDO_TRANSLATION").is_some() {
            i18n::Language::Pseudo
        } else {
            ThemeSettings::get_global(cx).ui_language
        }
    };
    i18n::set_language(ui_language(cx));
    #[cfg(target_os = "macos")]
    let mut macos_text_language = {
        let choice = macos_text_language_choice(cx);
        set_macos_system_text_language(choice);
        choice
    };
    cx.observe_global::<SettingsStore>(move |cx| {
        #[cfg(target_os = "macos")]
        {
            let choice = macos_text_language_choice(cx);
            if choice != macos_text_language {
                macos_text_language = choice;
                set_macos_system_text_language(choice);
            }
        }
        let language = ui_language(cx);
        if language != i18n::language() {
            i18n::set_language(language);
            refresh_app_menus(cx);
            cx.refresh_windows();
        }
    })
    .detach();
}

#[cfg(target_os = "macos")]
pub(super) fn macos_text_language_choice(cx: &App) -> Option<i18n::Language> {
    let settings = ThemeSettings::get_global(cx);
    (!settings.ui_language_follows_system).then_some(settings.ui_language)
}

// macOS reads `AppleLanguages` at launch, so the menus and dialogs it adds itself change after a restart.
#[cfg(target_os = "macos")]
#[allow(clippy::disallowed_methods, reason = "both strings are autoreleased")]
pub(super) fn set_macos_system_text_language(choice: Option<i18n::Language>) {
    use cocoa::{
        base::{id, nil},
        foundation::{NSArray, NSAutoreleasePool, NSString},
    };
    use objc::{class, msg_send, sel, sel_impl};

    let code = match choice {
        None => None,
        Some(i18n::Language::English) => Some("en"),
        Some(i18n::Language::SimplifiedChinese) => Some("zh-Hans"),
        Some(i18n::Language::Pseudo) => return,
    };
    unsafe {
        let pool = NSAutoreleasePool::new(nil);
        let defaults: id = msg_send![class!(NSUserDefaults), standardUserDefaults];
        let key = NSString::alloc(nil)
            .init_str("AppleLanguages")
            .autorelease();
        match code {
            Some(code) => {
                let code = NSString::alloc(nil).init_str(code).autorelease();
                let languages = NSArray::arrayWithObject(nil, code);
                let () = msg_send![defaults, setObject: languages forKey: key];
            }
            None => {
                let () = msg_send![defaults, removeObjectForKey: key];
            }
        }
        pool.drain();
    }
}

pub fn load_default_keymap(cx: &mut App) {
    let base_keymap = *BaseKeymap::get_global(cx);
    if base_keymap == BaseKeymap::None {
        return;
    }

    cx.bind_keys(
        KeymapFile::load_asset(DEFAULT_KEYMAP_PATH, Some(KeybindSource::Default), cx).unwrap(),
    );

    if let Some(asset_path) = base_keymap.asset_path() {
        cx.bind_keys(KeymapFile::load_asset(asset_path, Some(KeybindSource::Base), cx).unwrap());
    }

    cx.bind_keys(
        KeymapFile::load_asset(
            SPECIFIC_OVERRIDES_KEYMAP_PATH,
            Some(KeybindSource::Default),
            cx,
        )
        .unwrap(),
    );
}
