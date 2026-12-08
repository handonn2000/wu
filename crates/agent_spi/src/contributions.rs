use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;
use gpui::{App, SharedString};
use parking_lot::RwLock;
use wu_kernel::{KernelError, Plugin, PluginContext, PluginId, PluginManifest, SharedServiceKey};

use crate::{AgentTool, SlashCommand};

/// A slash command that a plugin or extension adds to every chat.
#[async_trait]
pub trait SlashCommandProvider: Send + Sync + 'static {
    fn command(&self) -> SlashCommand;

    /// The text sent to the agent in place of the command.
    async fn run(&self, arguments: String, working_directory: Option<PathBuf>) -> Result<String>;
}

/// An item a context provider offers in the chat box's `@` menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ContextItem {
    pub label: String,
    pub id: String,
}

/// A source of text the chat box can attach to a message through its `@` menu.
#[async_trait]
pub trait ContextProvider: Send + Sync + 'static {
    fn description(&self) -> String;

    async fn items(&self, query: String, working_directory: PathBuf) -> Result<Vec<ContextItem>>;

    async fn item_text(&self, item_id: String, working_directory: PathBuf) -> Result<String>;
}

/// Contribution names are unique only within their owner.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ContributionId {
    pub owner: String,
    pub name: String,
}

impl ContributionId {
    pub fn new(owner: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            owner: owner.into(),
            name: name.into(),
        }
    }
}

/// Contributions of one kind, keyed by owner and name.
pub struct ContributionRegistry<T: ?Sized> {
    entries: RwLock<BTreeMap<ContributionId, Arc<T>>>,
}

impl<T: ?Sized> Default for ContributionRegistry<T> {
    fn default() -> Self {
        Self {
            entries: RwLock::default(),
        }
    }
}

impl<T: ?Sized> ContributionRegistry<T> {
    /// Adds or replaces a contribution from the same owner.
    pub fn insert(&self, owner: impl Into<String>, name: impl Into<String>, contribution: Arc<T>) {
        self.entries
            .write()
            .insert(ContributionId::new(owner, name), contribution);
    }

    /// Publishes a complete set of contributions from one owner in a single write.
    pub fn replace_owned_by(
        &self,
        owner: &str,
        contributions: impl IntoIterator<Item = (String, Arc<T>)>,
    ) {
        let contributions = contributions
            .into_iter()
            .map(|(name, contribution)| (ContributionId::new(owner, name), contribution))
            .collect::<Vec<_>>();
        let mut entries = self.entries.write();
        entries.retain(|id, _| id.owner != owner);
        entries.extend(contributions);
    }

    /// Removes every contribution `owner` added, returning how many there were.
    pub fn remove_owned_by(&self, owner: &str) -> usize {
        let mut entries = self.entries.write();
        let before = entries.len();
        entries.retain(|id, _| id.owner != owner);
        before - entries.len()
    }

    pub fn get(&self, id: &ContributionId) -> Option<Arc<T>> {
        self.entries.read().get(id).cloned()
    }

    pub fn all(&self) -> Vec<(ContributionId, Arc<T>)> {
        self.entries
            .read()
            .iter()
            .map(|(id, contribution)| (id.clone(), contribution.clone()))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.entries.read().len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.read().is_empty()
    }
}

pub type AgentToolRegistry = ContributionRegistry<dyn AgentTool>;
pub type SlashCommandRegistry = ContributionRegistry<dyn SlashCommandProvider>;
pub type ContextProviderRegistry = ContributionRegistry<dyn ContextProvider>;

pub const AGENT_TOOL_REGISTRY_SERVICE: SharedServiceKey<AgentToolRegistry> =
    SharedServiceKey::new("wu.agent.tools");
pub const SLASH_COMMAND_REGISTRY_SERVICE: SharedServiceKey<SlashCommandRegistry> =
    SharedServiceKey::new("wu.agent.slash_commands");
pub const CONTEXT_PROVIDER_REGISTRY_SERVICE: SharedServiceKey<ContextProviderRegistry> =
    SharedServiceKey::new("wu.agent.context_providers");

const CONTRIBUTION_REGISTRIES_PLUGIN_ID: PluginId =
    PluginId::new_static("wu.agent.contribution_registries");

struct ContributionRegistriesPlugin;

impl Plugin for ContributionRegistriesPlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            CONTRIBUTION_REGISTRIES_PLUGIN_ID,
            SharedString::new_static("Agent tools, slash commands and context providers"),
        )
        .provides_shared(&AGENT_TOOL_REGISTRY_SERVICE)
        .provides_shared(&SLASH_COMMAND_REGISTRY_SERVICE)
        .provides_shared(&CONTEXT_PROVIDER_REGISTRY_SERVICE)
    }

    fn activate(&self, context: &mut PluginContext<'_>, _cx: &mut App) -> Result<()> {
        context.provide_shared(
            &AGENT_TOOL_REGISTRY_SERVICE,
            Arc::new(AgentToolRegistry::default()),
        )?;
        context.provide_shared(
            &SLASH_COMMAND_REGISTRY_SERVICE,
            Arc::new(SlashCommandRegistry::default()),
        )?;
        context.provide_shared(
            &CONTEXT_PROVIDER_REGISTRY_SERVICE,
            Arc::new(ContextProviderRegistry::default()),
        )?;
        Ok(())
    }
}

/// Ensures the registries for agent tools, slash commands and context providers are active.
pub fn ensure_contribution_registries(cx: &mut App) {
    let kernel = wu_kernel::init(cx);
    if kernel.is_active(&CONTRIBUTION_REGISTRIES_PLUGIN_ID) {
        return;
    }
    match kernel.register(ContributionRegistriesPlugin) {
        Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => log::error!("failed to register agent contribution registries: {error}"),
    }
    if let Err(error) = kernel.activate_plugin(&CONTRIBUTION_REGISTRIES_PLUGIN_ID, cx) {
        log::error!("failed to activate agent contribution registries: {error}");
    }
}

fn registry<T: ?Sized + Send + Sync + 'static>(
    key: &SharedServiceKey<ContributionRegistry<T>>,
    cx: &App,
) -> Arc<ContributionRegistry<T>> {
    wu_kernel::PluginRegistry::try_global(cx)
        .and_then(|kernel| kernel.try_shared(key))
        .unwrap_or_default()
}

/// The agent tools plugins and extensions add, or an empty registry when none are active.
pub fn agent_tool_registry(cx: &App) -> Arc<AgentToolRegistry> {
    registry(&AGENT_TOOL_REGISTRY_SERVICE, cx)
}

pub fn slash_command_registry(cx: &App) -> Arc<SlashCommandRegistry> {
    registry(&SLASH_COMMAND_REGISTRY_SERVICE, cx)
}

pub fn context_provider_registry(cx: &App) -> Arc<ContextProviderRegistry> {
    registry(&CONTEXT_PROVIDER_REGISTRY_SERVICE, cx)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contributions_are_removed_by_owner() {
        let registry = ContributionRegistry::<str>::default();
        registry.insert("first", "a", Arc::from("one"));
        registry.insert("first", "b", Arc::from("two"));
        registry.insert("second", "c", Arc::from("three"));
        assert_eq!(registry.len(), 3);
        assert_eq!(registry.remove_owned_by("first"), 2);
        assert_eq!(
            registry
                .all()
                .into_iter()
                .map(|(id, value)| (id.name, value.to_string()))
                .collect::<Vec<_>>(),
            [("c".to_string(), "three".to_string())]
        );
        assert_eq!(registry.remove_owned_by("first"), 0);
    }

    #[test]
    fn same_name_from_different_owners_survives_replacement_and_removal() {
        let registry = ContributionRegistry::<str>::default();
        let first = ContributionId::new("first", "review");
        let second = ContributionId::new("second", "review");
        registry.insert("first", "review", Arc::from("old first"));
        registry.insert("second", "review", Arc::from("second"));
        registry.replace_owned_by("first", [("review".into(), Arc::from("new first"))]);

        assert_eq!(registry.get(&first).as_deref(), Some("new first"));
        assert_eq!(registry.get(&second).as_deref(), Some("second"));
        assert_eq!(registry.remove_owned_by("first"), 1);
        assert!(registry.get(&first).is_none());
        assert_eq!(registry.get(&second).as_deref(), Some("second"));
    }

    #[gpui::test]
    fn registries_are_shared_services(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            assert!(agent_tool_registry(cx).is_empty());
            ensure_contribution_registries(cx);
            ensure_contribution_registries(cx);
            let commands = slash_command_registry(cx);
            commands.insert(
                "test",
                "hello",
                Arc::new(EchoCommand) as Arc<dyn SlashCommandProvider>,
            );
            assert!(
                slash_command_registry(cx)
                    .get(&ContributionId::new("test", "hello"))
                    .is_some()
            );
        });
    }

    struct EchoCommand;

    #[async_trait]
    impl SlashCommandProvider for EchoCommand {
        fn command(&self) -> SlashCommand {
            SlashCommand {
                name: "hello".into(),
                description: "Says hello".into(),
                input_hint: None,
                is_skill: false,
            }
        }

        async fn run(&self, arguments: String, _: Option<PathBuf>) -> Result<String> {
            Ok(format!("hello {arguments}"))
        }
    }
}
