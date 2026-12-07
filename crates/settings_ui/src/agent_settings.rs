//! Setting fields are plain function pointers, so each agent's fields are instantiated by its
//! position among the declared agents. Agents past `MAX_AGENTS`, and options past `MAX_OPTIONS`,
//! keep working from the settings file but are not shown on the page.

use std::sync::OnceLock;

use agent_chat_settings_content::{
    AgentChatAgentContent, AgentChatSettingsContent, AgentPermissionDefault,
    AgentSettingsDeclaration, agent_settings_declaration, agent_settings_declarations,
};
use gpui::App;
use serde_json::Value;
use settings::SettingsContent;

use crate::{SettingField, SettingItem, SettingsFieldMetadata, SettingsPageItem, USER};

const MAX_AGENTS: usize = 8;
const MAX_OPTIONS: usize = 2;

type Pick<T> = fn(&SettingsContent) -> Option<&T>;
type Write<T> = fn(&mut SettingsContent, Option<T>, &App);

struct AgentPaths {
    shown: &'static str,
    permission: &'static str,
    options: Vec<&'static str>,
}

fn declarations() -> &'static [&'static AgentSettingsDeclaration] {
    static DECLARATIONS: OnceLock<Vec<&'static AgentSettingsDeclaration>> = OnceLock::new();
    DECLARATIONS.get_or_init(agent_settings_declarations)
}

fn declaration(index: usize) -> Option<&'static AgentSettingsDeclaration> {
    declarations().get(index).copied()
}

/// JSON paths are `&'static str`; there is one set per declared agent, made once.
fn paths() -> &'static [AgentPaths] {
    static PATHS: OnceLock<Vec<AgentPaths>> = OnceLock::new();
    PATHS.get_or_init(|| {
        let leak = |path: String| -> &'static str { Box::leak(path.into_boxed_str()) };
        declarations()
            .iter()
            .map(|declaration| AgentPaths {
                shown: leak(format!("agent_chat.agents.{}", declaration.key)),
                permission: leak(format!(
                    "agent_chat.agents.{}.default_permission",
                    declaration.key
                )),
                options: declaration
                    .options
                    .iter()
                    .map(|option| {
                        leak(format!(
                            "agent_chat.agents.{}.{}",
                            declaration.key, option.key
                        ))
                    })
                    .collect(),
            })
            .collect()
    })
}

/// The permission defaults an agent offers, from the JSON path of its permission setting.
pub(crate) fn permission_choices(json_path: &str) -> Option<&'static [AgentPermissionDefault]> {
    let key = json_path
        .strip_prefix("agent_chat.agents.")?
        .strip_suffix(".default_permission")?;
    Some(agent_settings_declaration(key)?.permission_defaults)
}

/// The agents a commit message can be written by, as settings keys and display names.
pub(crate) fn agent_keys_and_names() -> Vec<(&'static str, &'static str)> {
    declarations()
        .iter()
        .map(|declaration| (declaration.key, declaration.display_name))
        .collect()
}

fn agent_content<'a>(content: &'a SettingsContent, key: &str) -> Option<&'a AgentChatAgentContent> {
    content
        .namespace::<AgentChatSettingsContent>()?
        .agents
        .as_ref()?
        .get(key)
}

fn update_agent_content(
    content: &mut SettingsContent,
    key: &str,
    update: impl FnOnce(&mut AgentChatAgentContent),
) {
    let agents = content
        .namespace_mut::<AgentChatSettingsContent>()
        .agents
        .get_or_insert_default();
    let agent = agents.entry(key.to_string()).or_default();
    update(agent);
    if agent.is_empty() {
        agents.remove(key);
    }
}

fn pick_shown<const AGENT: usize>(content: &SettingsContent) -> Option<&bool> {
    agent_content(content, declaration(AGENT)?.key)?.shown()
}

fn write_shown<const AGENT: usize>(content: &mut SettingsContent, value: Option<bool>, _: &App) {
    let Some(declaration) = declaration(AGENT) else {
        return;
    };
    update_agent_content(content, declaration.key, |agent| agent.set_shown(value));
    keep_one_agent_shown(content, declaration.key);
}

/// Hiding the last shown agent would leave nothing to chat with, so that agent stays shown.
fn keep_one_agent_shown(content: &mut SettingsContent, changed_key: &str) {
    let all_hidden = declarations().iter().all(|declaration| {
        agent_content(content, declaration.key).and_then(AgentChatAgentContent::shown)
            == Some(&false)
    });
    if all_hidden {
        update_agent_content(content, changed_key, |agent| agent.set_shown(None));
    }
}

fn pick_permission<const AGENT: usize>(
    content: &SettingsContent,
) -> Option<&AgentPermissionDefault> {
    content
        .namespace::<AgentChatSettingsContent>()?
        .agent_default_permission(declaration(AGENT)?.key)
}

fn write_permission<const AGENT: usize>(
    content: &mut SettingsContent,
    value: Option<AgentPermissionDefault>,
    _: &App,
) {
    let Some(declaration) = declaration(AGENT) else {
        return;
    };
    // A value left at the earlier location would come back once this one is reset.
    let namespace = content.namespace_mut::<AgentChatSettingsContent>();
    if let Some(earlier) = namespace.default_permission.as_mut() {
        earlier.remove(declaration.key);
        if earlier.is_empty() {
            namespace.default_permission = None;
        }
    }
    update_agent_content(content, declaration.key, |agent| {
        agent.settings_mut().default_permission = value;
    });
}

fn pick_option<const AGENT: usize, const OPTION: usize>(
    content: &SettingsContent,
) -> Option<&bool> {
    let declaration = declaration(AGENT)?;
    let option = declaration.options.get(OPTION)?;
    match content
        .namespace::<AgentChatSettingsContent>()?
        .agent_option(declaration, option.key)?
    {
        Value::Bool(value) => Some(value),
        _ => None,
    }
}

fn write_option<const AGENT: usize, const OPTION: usize>(
    content: &mut SettingsContent,
    value: Option<bool>,
    _: &App,
) {
    let Some(declaration) = declaration(AGENT) else {
        return;
    };
    let Some(option) = declaration.options.get(OPTION) else {
        return;
    };
    if declaration.earlier_top_level_options.contains(&option.key) {
        content
            .namespace_mut::<AgentChatSettingsContent>()
            .earlier_agent_options
            .0
            .remove(option.key);
    }
    update_agent_content(content, declaration.key, |agent| {
        let options = &mut agent.settings_mut().options.0;
        match value {
            Some(value) => {
                options.insert(option.key.to_string(), Value::Bool(value));
            }
            None => {
                options.remove(option.key);
            }
        }
    });
}

macro_rules! per_agent {
    ($function:ident, $type:ty) => {
        [
            $function::<0> as $type,
            $function::<1>,
            $function::<2>,
            $function::<3>,
            $function::<4>,
            $function::<5>,
            $function::<6>,
            $function::<7>,
        ]
    };
}

macro_rules! per_agent_option {
    ($function:ident, $type:ty) => {
        [
            [$function::<0, 0> as $type, $function::<0, 1>],
            [$function::<1, 0>, $function::<1, 1>],
            [$function::<2, 0>, $function::<2, 1>],
            [$function::<3, 0>, $function::<3, 1>],
            [$function::<4, 0>, $function::<4, 1>],
            [$function::<5, 0>, $function::<5, 1>],
            [$function::<6, 0>, $function::<6, 1>],
            [$function::<7, 0>, $function::<7, 1>],
        ]
    };
}

const SHOWN_PICKS: [Pick<bool>; MAX_AGENTS] = per_agent!(pick_shown, Pick<bool>);
const SHOWN_WRITES: [Write<bool>; MAX_AGENTS] = per_agent!(write_shown, Write<bool>);
const PERMISSION_PICKS: [Pick<AgentPermissionDefault>; MAX_AGENTS] =
    per_agent!(pick_permission, Pick<AgentPermissionDefault>);
const PERMISSION_WRITES: [Write<AgentPermissionDefault>; MAX_AGENTS] =
    per_agent!(write_permission, Write<AgentPermissionDefault>);
const OPTION_PICKS: [[Pick<bool>; MAX_OPTIONS]; MAX_AGENTS] =
    per_agent_option!(pick_option, Pick<bool>);
const OPTION_WRITES: [[Write<bool>; MAX_OPTIONS]; MAX_AGENTS] =
    per_agent_option!(write_option, Write<bool>);

fn shown_declarations() -> impl Iterator<Item = (usize, &'static AgentSettingsDeclaration)> {
    declarations().iter().copied().enumerate().take(MAX_AGENTS)
}

pub(crate) fn permission_items() -> Vec<SettingsPageItem> {
    shown_declarations()
        .filter_map(|(index, declaration)| {
            Some(SettingsPageItem::SettingItem(SettingItem {
                title: declaration.permission_title,
                description: declaration.permission_description,
                field: Box::new(SettingField {
                    json_path: Some(paths().get(index)?.permission),
                    pick: *PERMISSION_PICKS.get(index)?,
                    write: *PERMISSION_WRITES.get(index)?,
                }),
                metadata: Some(Box::new(SettingsFieldMetadata {
                    should_do_titlecase: Some(false),
                    ..Default::default()
                })),
                files: USER,
            }))
        })
        .collect()
}

pub(crate) fn option_items() -> Vec<SettingsPageItem> {
    shown_declarations()
        .flat_map(|(index, declaration)| {
            declaration
                .options
                .iter()
                .enumerate()
                .take(MAX_OPTIONS)
                .filter_map(move |(option_index, option)| {
                    Some(SettingsPageItem::SettingItem(SettingItem {
                        title: option.title,
                        description: option.description,
                        field: Box::new(SettingField {
                            json_path: Some(*paths().get(index)?.options.get(option_index)?),
                            pick: *OPTION_PICKS.get(index)?.get(option_index)?,
                            write: *OPTION_WRITES.get(index)?.get(option_index)?,
                        }),
                        metadata: None,
                        files: USER,
                    }))
                })
        })
        .collect()
}

pub(crate) fn shown_items() -> Vec<SettingsPageItem> {
    shown_declarations()
        .filter_map(|(index, declaration)| {
            Some(SettingsPageItem::SettingItem(SettingItem {
                title: declaration.display_name,
                description: declaration.show_description,
                field: Box::new(SettingField {
                    json_path: Some(paths().get(index)?.shown),
                    pick: *SHOWN_PICKS.get(index)?,
                    write: *SHOWN_WRITES.get(index)?,
                }),
                metadata: None,
                files: USER,
            }))
        })
        .collect()
}
