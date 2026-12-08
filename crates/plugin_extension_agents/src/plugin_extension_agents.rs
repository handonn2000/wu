//! Turns what extensions declare for agent chats into agent tools, slash commands, context
//! providers and ACP agents in the agent registries.

use std::io::Read as _;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use agent_harness::acp::AcpAgentConfig;
use agent_harness::{AcpHarness, HarnessDescriptor, PermissionMode};
use agent_spi::{
    AgentProfileId, AgentTool, CancellationToken, ContextItem, ContextProvider,
    ModelToolDefinition, SlashCommand, SlashCommandProvider, ToolCall, ToolExecutionContext,
    ToolPermissionRequirement,
};
use anyhow::{Context as _, Result, ensure};
use async_trait::async_trait;
use cap_std::{ambient_authority, fs::Dir};
use collections::HashMap;
use extension::{
    AcpAgentManifestEntry, AgentToolPermission, Extension, ExtensionAgentContributionProxy,
    ExtensionHostProxy, WorktreeDelegate,
};
use gpui::{App, AppContext as _, AsyncApp, SharedString};
use parking_lot::Mutex;
use serde_json::Value;
use sha2::{Digest as _, Sha256};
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

#[derive(Default)]
struct ExtensionLoad {
    lifetime: CancellationToken,
    acp_profiles: Vec<AgentProfileId>,
}

#[derive(Default)]
struct ExtensionAgentBridge {
    loads: Arc<Mutex<HashMap<Arc<str>, ExtensionLoad>>>,
}

impl ExtensionAgentBridge {
    fn unregister_all(&self, cx: &mut App) {
        let extension_ids = self.loads.lock().keys().cloned().collect::<Vec<_>>();
        for extension_id in extension_ids {
            self.unregister_agent_contributions(extension_id, cx);
        }
    }
}

impl ExtensionAgentContributionProxy for ExtensionAgentBridge {
    fn register_agent_contributions(
        &self,
        extension: Arc<dyn Extension>,
        extension_dir: PathBuf,
        cx: &mut App,
    ) {
        let manifest = extension.manifest();
        let owner = &manifest.id;
        self.unregister_agent_contributions(owner.clone(), cx);
        let load = ExtensionLoad::default();
        let lifetime = load.lifetime.clone();
        self.loads.lock().insert(owner.clone(), load);

        agent_spi::slash_command_registry(cx).replace_owned_by(
            owner,
            manifest.agent.slash_commands.iter().map(|(name, entry)| {
                (
                    name.to_string(),
                    Arc::new(ExtensionSlashCommand {
                        extension: extension.clone(),
                        lifetime: lifetime.clone(),
                        command: SlashCommand {
                            name: name.to_string(),
                            description: entry.description.clone(),
                            input_hint: entry.input_hint.clone(),
                            is_skill: false,
                        },
                    }) as Arc<dyn SlashCommandProvider>,
                )
            }),
        );

        agent_spi::context_provider_registry(cx).replace_owned_by(
            owner,
            manifest
                .agent
                .context_providers
                .iter()
                .map(|(name, entry)| {
                    (
                        name.to_string(),
                        Arc::new(ExtensionContextProvider {
                            extension: extension.clone(),
                            lifetime: lifetime.clone(),
                            name: name.clone(),
                            description: entry.description.clone(),
                        }) as Arc<dyn ContextProvider>,
                    )
                }),
        );

        let tools = manifest.agent.agent_tools.clone();
        if !tools.is_empty() {
            let owner = owner.clone();
            let extension = extension.clone();
            let lifetime = lifetime.clone();
            let load_tools = cx.background_spawn(async move {
                let mut loaded = Vec::with_capacity(tools.len());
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
                    loaded.push((name, entry, input_schema));
                }
                loaded
            });
            cx.spawn(async move |cx: &mut AsyncApp| {
                let Some(loaded) = lifetime.run_until_cancelled(load_tools).await else {
                    return;
                };
                cx.update(|cx| {
                    // Unload and publication run on the same App thread, so the generation
                    // cannot change between the check and the registry write.
                    if lifetime.is_cancelled() {
                        return;
                    }
                    agent_spi::agent_tool_registry(cx).replace_owned_by(
                        &owner,
                        loaded.into_iter().map(|(name, entry, input_schema)| {
                            (
                                name.to_string(),
                                Arc::new(ExtensionAgentTool {
                                    extension: extension.clone(),
                                    lifetime: lifetime.clone(),
                                    model_name: model_tool_name(&owner, &name),
                                    name,
                                    description: entry.description,
                                    input_schema,
                                    permission: entry.permission,
                                }) as Arc<dyn AgentTool>,
                            )
                        }),
                    );
                });
            })
            .detach();
        }

        for (agent_id, entry) in manifest.agent.acp_agents.clone() {
            let extension = extension.clone();
            let lifetime = lifetime.clone();
            let loads = self.loads.clone();
            cx.spawn(async move |cx: &mut AsyncApp| {
                let worktree: Arc<dyn WorktreeDelegate> = Arc::new(DirectoryWorktree::discovery());
                let Some(command) = lifetime
                    .run_until_cancelled(extension.acp_agent_command(agent_id.clone(), worktree))
                    .await
                else {
                    return;
                };
                let command = match command {
                    Ok(command) => command,
                    Err(error) => {
                        log::error!(
                            "ACP agent {agent_id} of {} is unavailable: {error:#}",
                            extension.manifest().id
                        );
                        return;
                    }
                };
                cx.update(|cx| {
                    if lifetime.is_cancelled() {
                        return;
                    }
                    let extension_id = extension.manifest().id.clone();
                    let descriptor = acp_agent_descriptor(
                        &extension_id,
                        &agent_id,
                        &entry,
                        command,
                        lifetime.clone(),
                    );
                    let profile_id = descriptor.id.clone();
                    let mut loads = loads.lock();
                    if let Some(load) = loads.get_mut(&extension_id) {
                        agent_spi::agent_registry(cx).insert(descriptor);
                        load.acp_profiles.push(profile_id);
                    } else {
                        return;
                    }
                    drop(loads);
                    agent_spi::notify_agent_registry_changed(cx);
                });
            })
            .detach();
        }
    }

    fn unregister_agent_contributions(&self, extension_id: Arc<str>, cx: &mut App) {
        let Some(load) = self.loads.lock().remove(&extension_id) else {
            return;
        };
        load.lifetime.cancel();
        agent_spi::agent_tool_registry(cx).remove_owned_by(&extension_id);
        agent_spi::slash_command_registry(cx).remove_owned_by(&extension_id);
        agent_spi::context_provider_registry(cx).remove_owned_by(&extension_id);
        if !load.acp_profiles.is_empty() {
            let registry = agent_spi::agent_registry(cx);
            for profile_id in load.acp_profiles {
                registry.remove(&profile_id);
            }
            agent_spi::notify_agent_registry_changed(cx);
        }
    }
}

fn model_tool_name(owner: &str, name: &str) -> String {
    let mut hash = Sha256::new();
    hash.update((owner.len() as u64).to_be_bytes());
    hash.update(owner.as_bytes());
    hash.update(name.as_bytes());
    let digest = format!("{:x}", hash.finalize());
    let label = name
        .chars()
        .take(32)
        .map(|character| {
            if character.is_ascii_alphanumeric() || matches!(character, '-' | '_') {
                character
            } else {
                '_'
            }
        })
        .collect::<String>();
    format!("ext_{label}_{digest:.24}")
}

async fn run_while_loaded<T>(
    lifetime: &CancellationToken,
    operation: impl Future<Output = Result<T>>,
) -> Result<T> {
    match lifetime.run_until_cancelled(operation).await {
        Some(result) if !lifetime.is_cancelled() => result,
        _ => anyhow::bail!("the extension was unloaded"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        future,
        pin::pin,
        task::{Context, Waker},
    };

    #[test]
    fn model_names_are_bounded_and_use_owner_and_original_spelling() {
        let name = "name.with spaces/or unicode 🚀".repeat(10);
        let model_name = model_tool_name("first", &name);
        assert!(model_name.len() <= 64);
        assert!(
            model_name
                .bytes()
                .all(|byte| { byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_') })
        );
        assert_eq!(model_name, model_tool_name("first", &name));
        assert_ne!(model_name, model_tool_name("second", &name));
        assert_ne!(
            model_name,
            model_tool_name("first", &format!("{name}.alternative"))
        );
    }

    #[test]
    fn unload_cancels_an_in_flight_contribution() {
        let lifetime = CancellationToken::new();
        let mut call = pin!(run_while_loaded(&lifetime, future::pending::<Result<()>>()));
        let context = &mut Context::from_waker(Waker::noop());
        assert!(call.as_mut().poll(context).is_pending());
        lifetime.cancel();
        let failure = smol::block_on(call).unwrap_err();
        assert_eq!(failure.to_string(), "the extension was unloaded");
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
    lifetime: CancellationToken,
    model_name: String,
    name: Arc<str>,
    description: String,
    input_schema: Value,
    permission: AgentToolPermission,
}

#[async_trait]
impl AgentTool for ExtensionAgentTool {
    fn definition(&self) -> ModelToolDefinition {
        ModelToolDefinition {
            name: self.model_name.clone(),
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
        context
            .cancellation
            .run_until_cancelled(run_while_loaded(
                &self.lifetime,
                self.extension.run_agent_tool(
                    self.name.clone(),
                    input.to_string(),
                    context.working_directory.to_string_lossy().into_owned(),
                ),
            ))
            .await
            .context("the tool call was cancelled")?
    }
}

struct ExtensionSlashCommand {
    extension: Arc<dyn Extension>,
    lifetime: CancellationToken,
    command: SlashCommand,
}

#[async_trait]
impl SlashCommandProvider for ExtensionSlashCommand {
    fn command(&self) -> SlashCommand {
        self.command.clone()
    }

    async fn run(&self, arguments: String, working_directory: Option<PathBuf>) -> Result<String> {
        let worktree = working_directory.map(|root| {
            Arc::new(DirectoryWorktree { root: Some(root) }) as Arc<dyn WorktreeDelegate>
        });
        run_while_loaded(
            &self.lifetime,
            self.extension.run_slash_command(
                Arc::from(self.command.name.as_str()),
                arguments,
                worktree,
            ),
        )
        .await
    }
}

struct ExtensionContextProvider {
    extension: Arc<dyn Extension>,
    lifetime: CancellationToken,
    name: Arc<str>,
    description: String,
}

#[async_trait]
impl ContextProvider for ExtensionContextProvider {
    fn description(&self) -> String {
        self.description.clone()
    }

    async fn items(&self, query: String, working_directory: PathBuf) -> Result<Vec<ContextItem>> {
        let items = run_while_loaded(
            &self.lifetime,
            self.extension.context_items(
                self.name.clone(),
                query,
                Arc::new(DirectoryWorktree {
                    root: Some(working_directory),
                }),
            ),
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
        run_while_loaded(
            &self.lifetime,
            self.extension.context_item_text(
                self.name.clone(),
                item_id,
                Arc::new(DirectoryWorktree {
                    root: Some(working_directory),
                }),
            ),
        )
        .await
    }
}

/// A chat's working directory, offered to an extension where it expects a worktree.
struct DirectoryWorktree {
    root: Option<PathBuf>,
}

impl DirectoryWorktree {
    fn discovery() -> Self {
        Self { root: None }
    }
}

#[async_trait]
impl WorktreeDelegate for DirectoryWorktree {
    fn id(&self) -> u64 {
        0
    }

    fn root_path(&self) -> String {
        self.root
            .as_deref()
            .map_or_else(String::new, |root| root.display().to_string())
    }

    async fn read_text_file(&self, path: &RelPath) -> Result<String> {
        const MAX_TEXT_BYTES: u64 = 4 * 1024 * 1024;
        let root = self
            .root
            .clone()
            .context("no worktree is available during ACP discovery")?;
        let path = path.as_std_path().to_path_buf();
        ensure!(
            root.is_absolute(),
            "extension worktree root must be absolute"
        );
        smol::unblock(move || {
            let directory = Dir::open_ambient_dir(root, ambient_authority())?;
            ensure!(
                directory.metadata(&path)?.is_file(),
                "extension worktree reads require regular files"
            );
            let mut text = String::new();
            directory
                .open(&path)?
                .take(MAX_TEXT_BYTES + 1)
                .read_to_string(&mut text)?;
            ensure!(
                text.len() as u64 <= MAX_TEXT_BYTES,
                "extension worktree file exceeds the read limit"
            );
            Ok(text)
        })
        .await
    }

    async fn which(&self, binary_name: String) -> Option<String> {
        let mut components = Path::new(&binary_name).components();
        if !matches!(components.next(), Some(Component::Normal(_))) || components.next().is_some() {
            return None;
        }
        let path = std::env::var_os("PATH")?;
        smol::unblock(move || {
            std::env::split_paths(&path)
                .filter(|directory| directory.is_absolute())
                .map(|directory| directory.join(&binary_name))
                .find(|candidate| agent_harness::executable::runnable(candidate))
                .and_then(|candidate| candidate.into_os_string().into_string().ok())
        })
        .await
    }

    async fn shell_env(&self) -> Vec<(String, String)> {
        Vec::new()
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
    lifetime: agent_spi::CancellationToken,
) -> HarnessDescriptor {
    let profile_id = AgentProfileId::new(format!("extension.{extension_id}.{agent_id}"));
    let mut config = AcpAgentConfig::new(
        profile_id.clone(),
        entry.name.clone(),
        command.command.to_string_lossy().into_owned(),
    )
    .with_args(command.args);
    let executable = command.command;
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
        move || {
            Arc::new(
                AcpHarness::from_config(config.clone())
                    .with_executable(executable.clone())
                    .with_extension_lifetime(lifetime.clone()),
            )
        },
    )
    .with_priority(100)
    .with_permission_choices(permission_choices)
}
