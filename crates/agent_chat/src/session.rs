mod active_session;
mod events;
pub(crate) mod sqlez_storage;
pub(crate) mod storage;
mod store;
mod store_catalogs;
#[cfg(test)]
pub(crate) mod tests;
mod transcript;

use std::{path::PathBuf, time::Duration};

pub use active_session::AgentSession;
#[cfg(test)]
pub(crate) use active_session::{ActiveRun, RunInput};
use agent_harness::{ToolCall, ToolDiff, TurnSettings};
#[cfg(test)]
pub(crate) use agent_spi::SavedTranscript;
pub use agent_spi::{
    ChatListPrefs, ChatOutcome, ContextSnapshot, Prompt, RunSettings, SavedMessage,
    SerializedEntry, SessionMetadata, ToolStatus,
};
use gpui::{App, SharedString};
use i18n::n;
pub use sqlez_storage::{
    SQLEZ_STORAGE_ID, SQLEZ_STORAGE_PLUGIN_ID, SqlezSessionStorage, SqlezSessionStoragePlugin,
};
#[cfg(test)]
pub(crate) use storage::{
    AGENT_UPDATE_INTERVAL, agent_updates_path, chat_list_path, claim_update_attempt, defaults_path,
    entries_path, metadata_path, saved_messages_path,
};
pub use storage::{
    JSON_FILE_STORAGE_ID, JSON_STORAGE_PLUGIN_ID, JsonFileSessionStorage,
    JsonFileSessionStoragePlugin,
};
#[cfg(test)]
pub(crate) use store::announce_activity_changes;
pub use store::{AgentStore, SessionSummary, StoreEvent};
pub(crate) use store::{
    ShellEnvLoaded, load_saved_chats, project_agent_activity, quit_warning, reasoning_for_model,
    shell_env_loaded, stop_all_agents, working_agent_count,
};
pub use store_catalogs::AgentUpdateStatus;
pub use transcript::{Entry, PendingQuestion, ToolEntry};
#[cfg(test)]
pub(crate) use transcript::{Subagent, agent_stopped_waiting, new_markdown};
use util::ResultExt as _;
use wu_kernel::KernelError;

pub(crate) const FIRST_MESSAGE_TITLE_CHARS: usize = 20;
pub(crate) const AGENT_TITLE_CHARS: usize = 60;
pub(crate) const TOOL_OUTPUT_MAX_CHARS: usize = 200_000;
pub(crate) const SAVE_DEBOUNCE: Duration = Duration::from_millis(500);
pub(crate) const STOP_IN_PLACE_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const SAVE_INTERVAL_WHILE_WORKING: Duration = Duration::from_secs(5);
pub(crate) const RUN_INPUT_BATCH: usize = 128;
pub(crate) const IDLE_SESSION_TIMEOUT: Duration = Duration::from_secs(15 * 60);
pub(crate) const IDLE_RECHECK_INTERVAL: Duration = Duration::from_secs(5 * 60);
pub(crate) const USAGE_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
pub(crate) const USAGE_FORCED_MIN_INTERVAL: Duration = Duration::from_secs(30);
pub(crate) const CATALOG_REFRESH_INTERVAL: Duration = Duration::from_secs(5 * 60);
pub(crate) const NEW_CHAT_TITLE: &str = n!("New chat");
pub(crate) const FORKED_NOTICE: &str = n!("Forked from \"{title}\"");
pub(crate) const SIDE_CHAT_NOTICE: &str = n!("Side chat of \"{title}\"");
pub(crate) const CONTINUED_NOTICE: &str = n!("Continued from a saved {source} chat");
pub(crate) const KEEPS_LIMITS_NOTICE: &str =
    n!("{agent} keeps its current limits until this turn ends, then uses the new permission mode.");

pub(crate) fn init_runtime_services(cx: &mut App) {
    agent_spi::ensure_session_storage_registry(cx);
    agent_spi::ensure_agent_middleware_registry(cx);
    init_native_agent(cx).log_err();
    let kernel = wu_kernel::init(cx);
    match kernel.register(JsonFileSessionStoragePlugin::default()) {
        Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => log::error!("failed to register json session storage plugin: {error}"),
    }
    if !kernel.is_active(&JSON_STORAGE_PLUGIN_ID) {
        kernel
            .activate_plugin(&JSON_STORAGE_PLUGIN_ID, cx)
            .log_err();
    }
    match kernel.register(SqlezSessionStoragePlugin::default()) {
        Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => log::error!("failed to register sqlez session storage plugin: {error}"),
    }
}

fn init_native_agent(cx: &mut App) -> anyhow::Result<()> {
    let Ok(api_key) = std::env::var("WU_NATIVE_DEEPSEEK_API_KEY") else {
        return Ok(());
    };
    let plugin_id = wu_kernel::PluginId::new_static("wu.agent.native");
    let kernel = wu_kernel::init(cx);
    if kernel.is_active(&plugin_id) {
        return Ok(());
    }
    agent_spi::ensure_agent_registry(cx);
    let model =
        std::env::var("WU_NATIVE_DEEPSEEK_MODEL").unwrap_or_else(|_| "deepseek-flash".into());
    let provider = std::sync::Arc::new(plugin_agent_native_dsh::DeepSeekProvider::new(
        cx.http_client(),
        api_key,
        model,
    )?);
    let tools = [
        std::sync::Arc::new(plugin_agent_native_dsh::ReadSandboxFile)
            as std::sync::Arc<dyn agent_spi::AgentTool>,
    ];
    let programmatic = std::env::var("WU_NATIVE_DEEPSEEK_LOOP")
        .is_ok_and(|selected| selected == plugin_agent_native_dsh::PROGRAMMATIC_TOOL_LOOP_ID);
    let ide_plugin = &plugin_ide_agent_tools::IDE_AGENT_TOOLS_PLUGIN_ID;
    if !kernel.is_active(ide_plugin) {
        match kernel.register(plugin_ide_agent_tools::IdeAgentToolsPlugin) {
            Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
            Err(error) => return Err(error.into()),
        }
        kernel.activate_plugin(ide_plugin, cx)?;
    }
    let profile_id = agent_spi::AgentProfileId::new_static("dsh-native");
    let display_name = SharedString::new_static("DeepSeek");
    let plugin = if programmatic {
        let native_loop =
            plugin_agent_native_dsh::ProgrammaticToolLoop::new(provider.clone(), tools)?;
        plugin_agent_native_dsh::NativeAgentPlugin::new(
            profile_id,
            display_name,
            provider,
            std::sync::Arc::new(native_loop),
        )
    } else {
        let native_loop = plugin_agent_native_dsh::NativeReactLoop::new(provider.clone(), tools)?;
        plugin_agent_native_dsh::NativeAgentPlugin::new(
            profile_id,
            display_name,
            provider,
            std::sync::Arc::new(native_loop),
        )
    };
    kernel.register(plugin)?;
    kernel.activate_plugin(&plugin_id, cx)?;
    Ok(())
}

pub(crate) fn display_title(title: &str) -> SharedString {
    if title.is_empty() {
        i18n::translate(NEW_CHAT_TITLE)
    } else if title == agent_harness::opencode::UNTITLED_CHAT {
        i18n::translate(agent_harness::opencode::UNTITLED_CHAT)
    } else {
        SharedString::from(title.to_owned())
    }
}

pub(crate) fn translated_notice(text: &SharedString) -> SharedString {
    if let Some(translation) = i18n::lookup(text) {
        return translation;
    }
    for template in [FORKED_NOTICE, SIDE_CHAT_NOTICE] {
        for default_title in [NEW_CHAT_TITLE, agent_harness::opencode::UNTITLED_CHAT] {
            let filled = i18n::format(
                SharedString::new_static(template),
                &[("title", &default_title)],
            );
            if filled == *text {
                return i18n::format(
                    i18n::translate(template),
                    &[("title", &i18n::translate(default_title))],
                );
            }
        }
    }
    i18n::translate_filled(
        text,
        &[
            FORKED_NOTICE,
            SIDE_CHAT_NOTICE,
            CONTINUED_NOTICE,
            KEEPS_LIMITS_NOTICE,
        ],
    )
    .unwrap_or_else(|| text.clone())
}

pub(super) fn now() -> i64 {
    time::OffsetDateTime::now_utc().unix_timestamp()
}

pub(crate) fn diff_for_call(call: &ToolCall) -> Option<ToolDiff> {
    match call {
        ToolCall::EditFile {
            path,
            old_string,
            new_string: Some(new_string),
        } => Some(ToolDiff {
            path: path.clone(),
            old_text: Some(old_string.clone().unwrap_or_default()),
            new_text: new_string.clone(),
        }),
        ToolCall::WriteFile {
            path,
            content: Some(content),
        } => Some(ToolDiff {
            path: path.clone(),
            old_text: None,
            new_text: content.clone(),
        }),
        _ => None,
    }
}

pub(super) fn attachment_paths(attachments: &[PathBuf]) -> Vec<String> {
    attachments
        .iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect()
}

pub(super) fn turn_settings(settings: &RunSettings) -> TurnSettings {
    TurnSettings {
        model: settings.model.clone(),
        reasoning: settings.reasoning,
        model_options: settings.options.clone(),
    }
}

pub(super) fn title_from(text: &str) -> String {
    shortened_title(text, FIRST_MESSAGE_TITLE_CHARS)
}

pub(super) fn agent_title(text: &str) -> String {
    shortened_title(text, AGENT_TITLE_CHARS)
}

fn shortened_title(text: &str, max_chars: usize) -> String {
    let line = agent_harness::view::single_line(text);
    if line.chars().count() <= max_chars {
        return line;
    }
    let mut title: String = line.chars().take(max_chars - 1).collect();
    title.push('…');
    title
}

pub(super) fn truncate_output(text: String) -> String {
    if text.chars().count() <= TOOL_OUTPUT_MAX_CHARS {
        return text;
    }
    let mut truncated: String = text.chars().take(TOOL_OUTPUT_MAX_CHARS).collect();
    truncated.push('…');
    truncated
}

pub(super) fn fork_title(parent_title: &str, sessions: &[SessionMetadata]) -> String {
    if parent_title.is_empty() {
        return String::new();
    }
    let base = parent_title
        .strip_suffix(')')
        .and_then(|rest| rest.rsplit_once(" ("))
        .filter(|(_, number)| number.parse::<u32>().is_ok_and(|number| number >= 2))
        .map_or(parent_title, |(base, _)| base);
    (2..)
        .map(|number| format!("{base} ({number})"))
        .find(|title| !sessions.iter().any(|session| session.title == *title))
        .unwrap_or_default()
}

pub(super) fn fork_context(entries: &[SerializedEntry]) -> Option<String> {
    let history: Vec<serde_json::Value> = entries
        .iter()
        .filter_map(|entry| match entry {
            SerializedEntry::User { text, .. } => Some(("user", text.clone())),
            SerializedEntry::Assistant { text, .. } => Some(("assistant", text.clone())),
            SerializedEntry::Tool { call, output, .. } => Some((
                "assistant",
                format!(
                    "Tool: {}\n{}",
                    serde_json::to_string(call).unwrap_or_default(),
                    output.clone().unwrap_or_default()
                ),
            )),
            SerializedEntry::Thinking { .. }
            | SerializedEntry::Notice { .. }
            | SerializedEntry::Image { .. } => None,
        })
        .filter(|(_, text)| !text.trim().is_empty())
        .map(|(role, text)| serde_json::json!({ "role": role, "text": text }))
        .collect();
    (!history.is_empty()).then(|| serde_json::Value::Array(history).to_string())
}
