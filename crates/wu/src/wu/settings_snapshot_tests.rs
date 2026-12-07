//! Guards the settings that plugins own: moving a settings struct out of `settings_content`
//! must leave the merged defaults and the JSON schema that users' editors validate against
//! unchanged.

use std::path::{Path, PathBuf};

use collections::HashMap;
use gpui::{App, BorrowAppContext as _};
use settings::{SettingsJsonSchemaParams, SettingsStore};

const UPDATE_ENV_VAR: &str = "UPDATE_SETTINGS_SNAPSHOTS";

fn snapshot_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("test_data/settings_snapshot")
        .join(name)
}

fn assert_matches_snapshot(name: &str, actual: &serde_json::Value) {
    let path = snapshot_path(name);
    if std::env::var_os(UPDATE_ENV_VAR).is_some() {
        let mut text = serde_json::to_string_pretty(actual).expect("snapshot serializes");
        text.push('\n');
        std::fs::write(&path, text).expect("snapshot is writable");
        return;
    }
    let expected_text = std::fs::read_to_string(&path).unwrap_or_else(|error| {
        panic!(
            "missing snapshot {}: {error}. Run with {UPDATE_ENV_VAR}=1 to create it.",
            path.display()
        )
    });
    let expected: serde_json::Value =
        serde_json::from_str(&expected_text).expect("snapshot is valid JSON");
    pretty_assertions::assert_eq!(
        &expected,
        actual,
        "{name} changed. If this is intended, rerun with {UPDATE_ENV_VAR}=1."
    );
}

fn settings_schema() -> serde_json::Value {
    SettingsStore::json_schema(&SettingsJsonSchemaParams {
        language_names: &[],
        font_names: &[],
        theme_names: &[],
        icon_theme_names: &[],
        lsp_adapter_names: &[],
        action_names: &[],
        action_documentation: &HashMap::default(),
        deprecations: &HashMap::default(),
        deprecation_messages: &HashMap::default(),
    })
}

#[gpui::test]
fn test_merged_default_settings_snapshot(cx: &mut App) {
    let store = SettingsStore::test(cx);
    let merged = serde_json::to_value(store.merged_settings()).expect("merged settings serialize");
    assert_matches_snapshot("merged_default_settings.json", &merged);
}

#[gpui::test]
fn test_settings_schema_snapshot(_cx: &mut App) {
    assert_matches_snapshot("settings_schema.json", &settings_schema());
}

#[test]
fn test_settings_namespaces_are_declared_once() {
    settings::validate_settings_namespaces(settings::SettingsContent::NAMED_DESERIALIZE_KEYS)
        .expect("namespace keys are unique");
    let keys = settings::settings_namespace_keys();
    for key in [
        "agent_chat",
        "call_hierarchy",
        "debugger",
        "file_finder",
        "git_panel",
        "native_agent",
    ] {
        assert!(keys.contains(&key), "`{key}` is not a declared namespace");
    }
}

#[gpui::test]
fn test_settings_namespace_layer_precedence(cx: &mut App) {
    use git_ui::git_panel_settings::GitPanelSettings;
    use settings::{
        ActiveSettingsProfileName, LocalSettingsKind, LocalSettingsPath, Settings as _,
        SettingsLocation, WorktreeId,
    };
    use util::rel_path::RelPath;

    let store = SettingsStore::test(cx);
    cx.set_global(store);
    let branch_name = |cx: &App| {
        GitPanelSettings::get_global(cx)
            .fallback_branch_name
            .clone()
    };
    assert_eq!(branch_name(cx), "main", "default.json");

    let channel = release_channel::RELEASE_CHANNEL.dev_name();
    let os = std::env::consts::OS;
    let user_layers = [
        (
            "user",
            r#"{ "git_panel": { "fallback_branch_name": "user" } }"#.to_string(),
        ),
        (
            "channel",
            format!(
                r#"{{
                    "git_panel": {{ "fallback_branch_name": "user" }},
                    "{channel}": {{ "git_panel": {{ "fallback_branch_name": "channel" }} }}
                }}"#
            ),
        ),
        (
            "os",
            format!(
                r#"{{
                    "git_panel": {{ "fallback_branch_name": "user" }},
                    "{channel}": {{ "git_panel": {{ "fallback_branch_name": "channel" }} }},
                    "{os}": {{ "git_panel": {{ "fallback_branch_name": "os" }} }},
                    "profiles": {{
                        "focus": {{ "settings": {{ "git_panel": {{ "fallback_branch_name": "profile" }} }} }}
                    }}
                }}"#
            ),
        ),
    ];
    let mut last_user_settings = String::new();
    for (expected, user_settings) in user_layers {
        cx.update_global::<SettingsStore, _>(|store, cx| {
            store.set_user_settings(&user_settings, cx).unwrap();
        });
        assert_eq!(branch_name(cx), expected);
        last_user_settings = user_settings;
    }

    cx.set_global(ActiveSettingsProfileName("focus".to_string()));
    // The store skips text it has already parsed, so the trailing newline forces a recompute.
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store
            .set_user_settings(&format!("{last_user_settings}\n"), cx)
            .unwrap();
    });
    assert_eq!(branch_name(cx), "profile");

    let worktree_id = WorktreeId::from_usize(1);
    let directory = RelPath::empty();
    cx.update_global::<SettingsStore, _>(|store, cx| {
        store
            .set_local_settings(
                worktree_id,
                LocalSettingsPath::InWorktree(directory.into()),
                LocalSettingsKind::Settings,
                Some(r#"{ "git_panel": { "fallback_branch_name": "local" } }"#),
                cx,
            )
            .unwrap();
    });
    let local = GitPanelSettings::get(
        Some(SettingsLocation {
            worktree_id,
            path: directory,
        }),
        cx,
    );
    // Project settings files only carry project settings, so a plugin namespace in
    // `.wu/settings.json` is ignored, as it was before namespaces existed.
    assert_eq!(local.fallback_branch_name, "profile");
    assert_eq!(branch_name(cx), "profile");
}

#[gpui::test]
fn test_settings_keys_of_unloaded_plugins_are_kept(cx: &mut App) {
    use git_ui::git_panel_settings::GitPanelSettingsContent;

    let store = SettingsStore::test(cx);
    let user_settings = r#"{
    "not_a_linked_plugin": { "enabled": true },
    "git_panel": { "tree_view": false }
}"#;
    let (content, status) =
        <settings::UserSettingsContent as settings::RootUserSettings>::parse_json(user_settings);
    assert_eq!(status, settings::ParseStatus::Success);
    assert_eq!(
        content
            .and_then(|content| content
                .content
                .namespace::<GitPanelSettingsContent>()
                .cloned())
            .and_then(|git_panel| git_panel.tree_view),
        Some(false)
    );

    let updated = store
        .new_text_for_update(user_settings.to_string(), |content| {
            content.namespace_mut::<GitPanelSettingsContent>().tree_view = Some(true);
        })
        .unwrap();
    assert!(updated.contains(r#""not_a_linked_plugin": { "enabled": true }"#));
    assert!(updated.contains(r#""tree_view": true"#));
}

#[test]
fn test_invalid_settings_namespace_content_is_reported_without_losing_other_keys() {
    let (content, status) = <settings::SettingsContent as settings::RootUserSettings>::parse_json(
        r#"{ "git_panel": { "tree_view": "yes" }, "auto_update": false }"#,
    );
    assert!(matches!(status, settings::ParseStatus::Failed { .. }));
    let content = content.expect("other keys survive");
    assert_eq!(content.auto_update, Some(false));
}

fn collect_schema_descriptions(
    schema: &serde_json::Value,
    descriptions: &mut std::collections::BTreeSet<String>,
) {
    match schema {
        serde_json::Value::Object(object) => {
            for (key, value) in object {
                match value {
                    serde_json::Value::String(description)
                        if key == "description" || key == "markdownDescription" =>
                    {
                        descriptions.insert(description.clone());
                    }
                    _ => collect_schema_descriptions(value, descriptions),
                }
            }
        }
        serde_json::Value::Array(items) => {
            for item in items {
                collect_schema_descriptions(item, descriptions);
            }
        }
        _ => {}
    }
}

#[test]
fn test_schema_translations_match_schema_descriptions() {
    let mut english = std::collections::BTreeSet::new();
    let params = SettingsJsonSchemaParams {
        language_names: &[],
        font_names: &[],
        theme_names: &[],
        icon_theme_names: &[],
        lsp_adapter_names: &[],
        action_names: &[],
        action_documentation: &HashMap::default(),
        deprecations: &HashMap::default(),
        deprecation_messages: &HashMap::default(),
    };
    let keymap_schema = settings::KeymapFile::generate_json_schema(
        settings::KeymapFile::action_schema_generator(),
        Vec::new(),
        &HashMap::default(),
        &HashMap::default(),
        &HashMap::default(),
    );
    for schema in [
        SettingsStore::json_schema(&params),
        SettingsStore::project_json_schema(&params),
        keymap_schema,
    ] {
        collect_schema_descriptions(&schema, &mut english);
    }

    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../assets/locales/zh-CN/schema");
    let mut stale = Vec::new();
    for entry in std::fs::read_dir(&directory).expect("translations directory exists") {
        let path = entry.expect("translations directory is readable").path();
        if path.extension().is_none_or(|extension| extension != "json") {
            continue;
        }
        let translations: std::collections::BTreeMap<String, String> = serde_json::from_str(
            &std::fs::read_to_string(&path).expect("translation file is readable"),
        )
        .expect("translation file is valid JSON");
        stale.extend(
            translations
                .into_keys()
                .filter(|key| !english.contains(key))
                .map(|key| format!("{}: {key:?}", path.display())),
        );
    }
    assert!(
        stale.is_empty(),
        "Translations that match no schema description:\n{}",
        stale.join("\n")
    );
}
