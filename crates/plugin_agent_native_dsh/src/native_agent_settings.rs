use std::{cell::RefCell, rc::Rc, sync::Arc};

use agent_spi::{AGENT_REGISTRY_SERVICE, AgentProfileId, AgentTool};
use anyhow::{Context as _, Result};
use gpui::{App, SharedString};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings::{MergeFrom, SettingsStore, with_fallible_options};
use wu_kernel::{Plugin, PluginContext, PluginId, PluginManifest, PluginRegistry};

use crate::{
    DeepSeekProvider, NATIVE_AGENT_PLUGIN_ID, NativeAgentPlugin, NativeReactLoop,
    PROGRAMMATIC_TOOL_LOOP_ID, ProgrammaticToolLoop, ReadSandboxFile,
};

const DEEPSEEK_API_KEY_VAR: &str = "WU_NATIVE_DEEPSEEK_API_KEY";
const DEEPSEEK_MODEL_VAR: &str = "WU_NATIVE_DEEPSEEK_MODEL";
const DEEPSEEK_LOOP_VAR: &str = "WU_NATIVE_DEEPSEEK_LOOP";
const DEFAULT_DEEPSEEK_MODEL: &str = "deepseek-flash";

pub(crate) const NATIVE_AGENT_SETTINGS_PLUGIN_ID: PluginId =
    PluginId::new_static("wu.agent.native.settings");

/// Settings for the native agent, which runs its own loop against a model provider's API.
#[with_fallible_options]
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize, JsonSchema, MergeFrom)]
pub struct NativeAgentSettingsContent {
    /// The model provider the native agent uses. Its API key is read from the provider's
    /// environment variable, `WU_NATIVE_DEEPSEEK_API_KEY` for DeepSeek, and the agent is
    /// only available while that variable is set.
    ///
    /// Default: "deepseek"
    pub provider: Option<NativeAgentProvider>,
    /// The model the native agent uses.
    ///
    /// Default: the `WU_NATIVE_DEEPSEEK_MODEL` environment variable, or "deepseek-flash"
    pub model: Option<String>,
    /// How the native agent calls tools: "react" calls them one step at a time, and
    /// "programmatic" lets the model write a script that calls several of them.
    ///
    /// Default: the `WU_NATIVE_DEEPSEEK_LOOP` environment variable, or "react"
    pub tool_loop: Option<NativeAgentToolLoop>,
}

settings::settings_namespace!(
    NativeAgentSettingsContent,
    "native_agent",
    "Settings for the native agent."
);

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom,
)]
#[serde(rename_all = "snake_case")]
pub enum NativeAgentProvider {
    #[default]
    Deepseek,
}

#[derive(
    Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize, JsonSchema, MergeFrom,
)]
#[serde(rename_all = "snake_case")]
pub enum NativeAgentToolLoop {
    #[default]
    React,
    Programmatic,
}

/// What the native agent is built from: its settings, completed by environment variables.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct NativeAgentConfig {
    provider: NativeAgentProvider,
    api_key: String,
    model: String,
    tool_loop: NativeAgentToolLoop,
}

impl NativeAgentConfig {
    /// Returns `None` when the provider has no API key, in which case the agent is unavailable.
    pub(crate) fn resolve(
        content: Option<&NativeAgentSettingsContent>,
        environment_variable: impl Fn(&str) -> Option<String>,
    ) -> Option<Self> {
        let content = content.cloned().unwrap_or_default();
        let provider = content.provider.unwrap_or_default();
        let api_key = match provider {
            NativeAgentProvider::Deepseek => environment_variable(DEEPSEEK_API_KEY_VAR)?,
        };
        if api_key.trim().is_empty() {
            return None;
        }
        let model = content
            .model
            .filter(|model| !model.trim().is_empty())
            .or_else(|| environment_variable(DEEPSEEK_MODEL_VAR))
            .unwrap_or_else(|| DEFAULT_DEEPSEEK_MODEL.to_string());
        let tool_loop =
            content
                .tool_loop
                .unwrap_or_else(|| match environment_variable(DEEPSEEK_LOOP_VAR) {
                    Some(selected) if selected == PROGRAMMATIC_TOOL_LOOP_ID => {
                        NativeAgentToolLoop::Programmatic
                    }
                    _ => NativeAgentToolLoop::React,
                });
        Some(Self {
            provider,
            api_key,
            model,
            tool_loop,
        })
    }

    fn current(cx: &App) -> Option<Self> {
        let content = cx.try_global::<SettingsStore>().and_then(|store| {
            store
                .merged_settings()
                .namespace::<NativeAgentSettingsContent>()
        });
        Self::resolve(content, |name| std::env::var(name).ok())
    }
}

/// The native agent, built from the configuration current when it activates, so that
/// reactivating it applies changed settings.
pub(crate) struct ConfiguredNativeAgentPlugin;

impl ConfiguredNativeAgentPlugin {
    fn build(config: &NativeAgentConfig, cx: &App) -> Result<NativeAgentPlugin> {
        let provider = match config.provider {
            NativeAgentProvider::Deepseek => Arc::new(DeepSeekProvider::new(
                cx.http_client(),
                config.api_key.clone(),
                config.model.clone(),
            )?),
        };
        let tools = [Arc::new(ReadSandboxFile) as Arc<dyn AgentTool>];
        let profile_id = AgentProfileId::new_static("dsh-native");
        let display_name = SharedString::new_static("DeepSeek");
        Ok(match config.tool_loop {
            NativeAgentToolLoop::React => {
                let native_loop = NativeReactLoop::new(provider.clone(), tools)?;
                NativeAgentPlugin::new(profile_id, display_name, provider, Arc::new(native_loop))
            }
            NativeAgentToolLoop::Programmatic => {
                let native_loop = ProgrammaticToolLoop::new(provider.clone(), tools)?;
                NativeAgentPlugin::new(profile_id, display_name, provider, Arc::new(native_loop))
            }
        })
    }
}

impl Plugin for ConfiguredNativeAgentPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(NATIVE_AGENT_PLUGIN_ID, SharedString::new_static("DeepSeek"))
            .requires_shared(&AGENT_REGISTRY_SERVICE)
    }

    fn activate(&self, context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
        let config =
            NativeAgentConfig::current(cx).context("the native agent's provider has no API key")?;
        Self::build(&config, cx)?.activate(context, cx)
    }
}

/// Keeps the native agent in step with its settings: it starts the agent when the provider has
/// an API key, and restarts it whenever the configuration it was built from changes.
pub(crate) struct NativeAgentSettingsPlugin;

impl Plugin for NativeAgentSettingsPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            NATIVE_AGENT_SETTINGS_PLUGIN_ID,
            SharedString::new_static("Native agent settings"),
        )
    }

    fn activate(&self, context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
        let kernel = PluginRegistry::global(cx);
        let applied = Rc::new(RefCell::new(None::<NativeAgentConfig>));
        sync_native_agent(&kernel, &applied, cx);
        let subscription = cx.observe_global::<SettingsStore>({
            let applied = applied.clone();
            move |cx| sync_native_agent(&kernel, &applied, cx)
        });
        context.effects().retain_subscription(subscription);
        context.effects().effect(move |cx| {
            if applied.borrow_mut().take().is_some() {
                let kernel = PluginRegistry::global(cx);
                if let Err(error) = kernel.deactivate_plugin(&NATIVE_AGENT_PLUGIN_ID, cx) {
                    log::error!("failed to stop the native agent: {error}");
                }
            }
        });
        Ok(())
    }
}

fn sync_native_agent(
    kernel: &PluginRegistry,
    applied: &Rc<RefCell<Option<NativeAgentConfig>>>,
    cx: &mut App,
) {
    let config = NativeAgentConfig::current(cx);
    if *applied.borrow() == config {
        return;
    }
    if kernel.is_active(&NATIVE_AGENT_PLUGIN_ID)
        && let Err(error) = kernel.deactivate_plugin(&NATIVE_AGENT_PLUGIN_ID, cx)
    {
        log::error!("failed to stop the native agent: {error}");
        return;
    }
    *applied.borrow_mut() = None;
    if config.is_none() {
        return;
    }
    match kernel.activate_plugin(&NATIVE_AGENT_PLUGIN_ID, cx) {
        Ok(_) => *applied.borrow_mut() = config,
        Err(error) => log::error!("failed to start the native agent: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(variables: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let variables = variables
            .iter()
            .map(|(name, value)| (name.to_string(), value.to_string()))
            .collect::<Vec<_>>();
        move |name| {
            variables
                .iter()
                .find(|(variable, _)| variable == name)
                .map(|(_, value)| value.clone())
        }
    }

    #[test]
    fn test_native_agent_needs_an_api_key() {
        assert!(NativeAgentConfig::resolve(None, environment(&[])).is_none());
        assert!(
            NativeAgentConfig::resolve(None, environment(&[(DEEPSEEK_API_KEY_VAR, " ")])).is_none()
        );
    }

    #[test]
    fn test_native_agent_settings_override_environment_variables() {
        let environment = environment(&[
            (DEEPSEEK_API_KEY_VAR, "key"),
            (DEEPSEEK_MODEL_VAR, "deepseek-from-env"),
            (DEEPSEEK_LOOP_VAR, PROGRAMMATIC_TOOL_LOOP_ID),
        ]);

        let from_environment = NativeAgentConfig::resolve(None, &environment).unwrap();
        assert_eq!(from_environment.model, "deepseek-from-env");
        assert_eq!(
            from_environment.tool_loop,
            NativeAgentToolLoop::Programmatic
        );

        let settings = NativeAgentSettingsContent {
            provider: Some(NativeAgentProvider::Deepseek),
            model: Some("deepseek-from-settings".to_string()),
            tool_loop: Some(NativeAgentToolLoop::React),
        };
        let from_settings = NativeAgentConfig::resolve(Some(&settings), &environment).unwrap();
        assert_eq!(from_settings.model, "deepseek-from-settings");
        assert_eq!(from_settings.tool_loop, NativeAgentToolLoop::React);
        assert!(from_settings != from_environment);
    }

    #[test]
    fn test_native_agent_defaults() {
        let config =
            NativeAgentConfig::resolve(None, environment(&[(DEEPSEEK_API_KEY_VAR, "key")]))
                .unwrap();
        assert_eq!(config.provider, NativeAgentProvider::Deepseek);
        assert_eq!(config.model, DEFAULT_DEEPSEEK_MODEL);
        assert_eq!(config.tool_loop, NativeAgentToolLoop::React);
    }
}
