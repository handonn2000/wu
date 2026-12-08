//! Turns what extensions declare for agent chats into agent tools, slash commands, context
//! providers and ACP agents in the agent registries.

use std::path::PathBuf;
use std::sync::Arc;

use agent_harness::acp::AcpAgentConfig;
use agent_harness::{AcpHarness, HarnessDescriptor, PermissionMode};
use agent_spi::{
    AgentProfileId, AgentTool, ContextItem, ContextProvider, ModelToolDefinition, SlashCommand,
    SlashCommandProvider, ToolCall, ToolExecutionContext, ToolPermissionRequirement,
};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use collections::HashMap;
use extension::{
    AcpAgentManifestEntry, AgentToolPermission, Extension, ExtensionAgentContributionProxy,
    ExtensionHostProxy, WorktreeDelegate,
};
use gpui::{App, AppContext as _, AsyncApp, SharedString};
use parking_lot::Mutex;
use serde_json::Value;
use util::rel_path::RelPath;
use wu_kernel::{Plugin, PluginContext, PluginId, PluginManifest};

const PLUGIN_ID: PluginId = PluginId::new_static("wu.extension_agents");

/// Starts turning extensions' agent contributions into registry entries.
pub fn init(cx: &mut App) -> Result<()> {
    let kernel = wu_kernel::init(cx);
    if kernel.is_active(&PLUGIN_ID) {
        return Ok(());
    }
    match kernel.register(ExtensionAgentsPlugin) {
        Ok(()) | Err(wu_kernel::KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => return Err(error.into()),
    }
    kernel.activate_plugin(&PLUGIN_ID, cx)?;
    Ok(())
}

struct ExtensionAgentsPlugin;

impl Plugin for ExtensionAgentsPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            PLUGIN_ID,
            SharedString::new_static("Extension agent tools and commands"),
        )
    }

    fn activate(&self, context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
        agent_spi::ensure_contribution_registries(cx);
        agent_spi::ensure_agent_registry(cx);
        let bridge = Arc::new(ExtensionAgentBridge::default());
        let registration = ExtensionHostProxy::default_global(cx)
            .register::<dyn ExtensionAgentContributionProxy>(bridge.clone());
        context.effects().effect(move |cx| {
            drop(registration);
            bridge.unregister_all(cx);
        });
        Ok(())
    }
}

type Generations = Arc<Mutex<HashMap<Arc<str>, u64>>>;
type AcpAgents = Arc<Mutex<HashMap<Arc<str>, Vec<AgentProfileId>>>>;

/// Unloading an extension bumps its generation, so that agent tools and ACP agents still being
/// prepared in the background for an earlier load are dropped instead of registered.
#[derive(Default)]
struct ExtensionAgentBridge {
    generations: Generations,
    acp_agents: AcpAgents,
}

impl ExtensionAgentBridge {
    fn unregister_all(&self, cx: &mut App) {
        let extension_ids = self.generations.lock().keys().cloned().collect::<Vec<_>>();
        for extension_id in extension_ids {
            self.unregister_agent_contributions(extension_id, cx);
        }
    }
}

fn current_generation(generations: &Generations, extension_id: &Arc<str>) -> u64 {
    generations
        .lock()
        .get(extension_id)
        .copied()
        .unwrap_or_default()
}

impl ExtensionAgentContributionProxy for ExtensionAgentBridge {
    fn register_agent_contributions(
        &self,
        extension: Arc<dyn Extension>,
        extension_dir: PathBuf,
        cx: &mut App,
    ) {
        let manifest = extension.manifest();
        let owner = manifest.id.to_string();
        self.generations
            .lock()
            .entry(manifest.id.clone())
            .or_default();
        let generation = current_generation(&self.generations, &manifest.id);

        let commands = agent_spi::slash_command_registry(cx);
        for (name, entry) in &manifest.agent.slash_commands {
            commands.insert(
                owner.clone(),
                name.to_string(),
                Arc::new(ExtensionSlashCommand {
                    extension: extension.clone(),
                    command: SlashCommand {
                        name: name.to_string(),
                        description: entry.description.clone(),
                        input_hint: entry.input_hint.clone(),
                        is_skill: false,
                    },
                }) as Arc<dyn SlashCommandProvider>,
            );
        }

        let providers = agent_spi::context_provider_registry(cx);
        for (name, entry) in &manifest.agent.context_providers {
            providers.insert(
                owner.clone(),
                name.to_string(),
                Arc::new(ExtensionContextProvider {
                    extension: extension.clone(),
                    name: name.clone(),
                    description: entry.description.clone(),
                }) as Arc<dyn ContextProvider>,
            );
        }

        let tools = manifest.agent.agent_tools.clone();
        if !tools.is_empty() {
            let registry = agent_spi::agent_tool_registry(cx);
            let extension = extension.clone();
            let generations = self.generations.clone();
            cx.background_spawn(async move {
                for (name, entry) in tools {
                    let schema_path = extension_dir.join(entry.input_schema.as_std_path());
                    let input_schema = match smol::fs::read_to_string(&schema_path)
                        .await
                        .with_context(|| format!("reading {}", schema_path.display()))
                        .and_then(|text| {
                            serde_json::from_str::<Value>(&text)
                                .with_context(|| format!("parsing {}", schema_path.display()))
                        }) {
                        Ok(schema) => schema,
                        Err(error) => {
                            log::error!("skipping agent tool {name}: {error:#}");
                            continue;
                        }
                    };
                    if current_generation(&generations, &extension.manifest().id) != generation {
                        return;
                    }
                    registry.insert(
                        extension.manifest().id.to_string(),
                        name.to_string(),
                        Arc::new(ExtensionAgentTool {
                            extension: extension.clone(),
                            name: name.clone(),
                            description: entry.description.clone(),
                            input_schema,
                            permission: entry.permission,
                        }) as Arc<dyn AgentTool>,
                    );
                }
            })
            .detach();
        }

        for (agent_id, entry) in manifest.agent.acp_agents.clone() {
            let extension = extension.clone();
            let generations = self.generations.clone();
            let acp_agents = self.acp_agents.clone();
            cx.spawn(async move |cx: &mut AsyncApp| {
                let worktree: Arc<dyn WorktreeDelegate> = Arc::new(DirectoryWorktree::home());
                let command = extension
                    .acp_agent_command(agent_id.clone(), worktree)
                    .await;
                let command = match command {
                    Ok(command) => command,
                    Err(error) => {
                        log::error!(
                            "ACP agent {agent_id} of {} failed to start: {error:#}",
                            extension.manifest().id
                        );
                        return;
                    }
                };
                cx.update(|cx| {
                    let extension_id = extension.manifest().id.clone();
                    if current_generation(&generations, &extension_id) != generation {
                        return;
                    }
                    let descriptor =
                        acp_agent_descriptor(&extension_id, &agent_id, &entry, command);
                    let profile_id = descriptor.id.clone();
                    agent_spi::agent_registry(cx).insert(descriptor);
                    acp_agents
                        .lock()
                        .entry(extension_id)
                        .or_default()
                        .push(profile_id);
                    agent_spi::notify_agent_registry_changed(cx);
                });
            })
            .detach();
        }
    }

    fn unregister_agent_contributions(&self, extension_id: Arc<str>, cx: &mut App) {
        *self
            .generations
            .lock()
            .entry(extension_id.clone())
            .or_default() += 1;
        let owner = extension_id.to_string();
        agent_spi::agent_tool_registry(cx).remove_owned_by(&owner);
        agent_spi::slash_command_registry(cx).remove_owned_by(&owner);
        agent_spi::context_provider_registry(cx).remove_owned_by(&owner);
        let removed_agents = self.acp_agents.lock().remove(&extension_id);
        if let Some(profile_ids) = removed_agents {
            let registry = agent_spi::agent_registry(cx);
            for profile_id in profile_ids {
                registry.remove(&profile_id);
            }
            agent_spi::notify_agent_registry_changed(cx);
        }
    }
}

fn tool_permission(permission: AgentToolPermission) -> ToolPermissionRequirement {
    match permission {
        AgentToolPermission::Read => ToolPermissionRequirement::Read,
        AgentToolPermission::Edit => ToolPermissionRequirement::Edit,
        AgentToolPermission::Execute => ToolPermissionRequirement::Execute,
    }
}

struct ExtensionAgentTool {
    extension: Arc<dyn Extension>,
    name: Arc<str>,
    description: String,
    input_schema: Value,
    permission: AgentToolPermission,
}

#[async_trait]
impl AgentTool for ExtensionAgentTool {
    fn definition(&self) -> ModelToolDefinition {
        ModelToolDefinition {
            name: self.name.to_string(),
            description: self.description.clone(),
            input_schema: self.input_schema.clone(),
        }
    }

    fn required_permission(&self) -> ToolPermissionRequirement {
        tool_permission(self.permission)
    }

    fn describe(&self, input: &Value) -> ToolCall {
        ToolCall::Mcp {
            server: self.extension.manifest().name.clone(),
            tool: self.name.to_string(),
            input: Some(input.clone()),
        }
    }

    async fn execute(&self, input: Value, context: &ToolExecutionContext) -> Result<String> {
        self.extension
            .run_agent_tool(
                self.name.clone(),
                input.to_string(),
                context.working_directory.to_string_lossy().into_owned(),
            )
            .await
    }
}

struct ExtensionSlashCommand {
    extension: Arc<dyn Extension>,
    command: SlashCommand,
}

#[async_trait]
impl SlashCommandProvider for ExtensionSlashCommand {
    fn command(&self) -> SlashCommand {
        self.command.clone()
    }

    async fn run(&self, arguments: String, working_directory: Option<PathBuf>) -> Result<String> {
        let worktree = working_directory
            .map(|root| Arc::new(DirectoryWorktree { root }) as Arc<dyn WorktreeDelegate>);
        self.extension
            .run_slash_command(Arc::from(self.command.name.as_str()), arguments, worktree)
            .await
    }
}

struct ExtensionContextProvider {
    extension: Arc<dyn Extension>,
    name: Arc<str>,
    description: String,
}

#[async_trait]
impl ContextProvider for ExtensionContextProvider {
    fn description(&self) -> String {
        self.description.clone()
    }

    async fn items(&self, query: String, working_directory: PathBuf) -> Result<Vec<ContextItem>> {
        let items = self
            .extension
            .context_items(
                self.name.clone(),
                query,
                Arc::new(DirectoryWorktree {
                    root: working_directory,
                }),
            )
            .await?;
        Ok(items
            .into_iter()
            .map(|item| ContextItem {
                label: item.label,
                id: item.id,
            })
            .collect())
    }

    async fn item_text(&self, item_id: String, working_directory: PathBuf) -> Result<String> {
        self.extension
            .context_item_text(
                self.name.clone(),
                item_id,
                Arc::new(DirectoryWorktree {
                    root: working_directory,
                }),
            )
            .await
    }
}

/// A chat's working directory, offered to an extension where it expects a worktree.
struct DirectoryWorktree {
    root: PathBuf,
}

impl DirectoryWorktree {
    fn home() -> Self {
        Self {
            root: util::paths::home_dir().clone(),
        }
    }
}

#[async_trait]
impl WorktreeDelegate for DirectoryWorktree {
    fn id(&self) -> u64 {
        0
    }

    fn root_path(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }

    async fn read_text_file(&self, path: &RelPath) -> Result<String> {
        let path = self.root.join(path.as_std_path());
        smol::fs::read_to_string(&path)
            .await
            .with_context(|| format!("reading {}", path.display()))
    }

    async fn which(&self, binary_name: String) -> Option<String> {
        let path = std::env::var_os("PATH")?;
        std::env::split_paths(&path)
            .map(|directory| directory.join(&binary_name))
            .find(|candidate| candidate.is_file())
            .map(|candidate| candidate.to_string_lossy().into_owned())
    }

    async fn shell_env(&self) -> Vec<(String, String)> {
        std::env::vars().collect()
    }
}

fn permission_mode(id: &str) -> Option<PermissionMode> {
    Some(match id {
        "ask" => PermissionMode::Ask,
        "accept_edits" => PermissionMode::AcceptEdits,
        "auto" => PermissionMode::Auto,
        "dont_ask" => PermissionMode::DontAsk,
        "read_only" => PermissionMode::ReadOnly,
        "approve_for_me" => PermissionMode::ApproveForMe,
        "full_access" => PermissionMode::FullAccess,
        _ => return None,
    })
}

fn acp_agent_descriptor(
    extension_id: &Arc<str>,
    agent_id: &Arc<str>,
    entry: &AcpAgentManifestEntry,
    command: extension::Command,
) -> HarnessDescriptor {
    let profile_id = AgentProfileId::new(format!("extension.{extension_id}.{agent_id}"));
    let mut config = AcpAgentConfig::new(
        profile_id.clone(),
        entry.name.clone(),
        command.command.to_string_lossy().into_owned(),
    )
    .with_args(command.args)
    .with_env(command.env);
    let modes = entry
        .permission_modes
        .iter()
        .filter_map(|(mode, wire)| Some((permission_mode(mode)?, wire.clone())))
        .collect::<Vec<_>>();
    if !modes.is_empty() {
        config = config.with_modes(modes);
    }
    if let Some(hint) = &entry.sign_in_hint {
        config.sign_in_hint = hint.clone().into();
    }
    let permission_choices = config
        .permission_choices
        .iter()
        .copied()
        .map(agent_harness::PermissionChoice::standard)
        .collect();
    HarnessDescriptor::new(
        profile_id,
        SharedString::from(entry.name.clone()),
        move || Arc::new(AcpHarness::from_config(config.clone())),
    )
    .with_priority(100)
    .with_permission_choices(permission_choices)
}
