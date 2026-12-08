//! # agent_spi
//!
//! Ring 1 service-provider interfaces, open [`AgentProfileId`] identity, protocol value types,
//! and [`EffectScope`]-bound [`AgentRegistry`] for Wu's composable agent runtime.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

use std::{collections::BTreeMap, fmt, sync::Arc};

use anyhow::Result;
use collections::HashMap;
use gpui::{App, AppContext as _, Entity, Global, SharedString};
use i18n::n;
use icons::IconName;
use parking_lot::RwLock;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
pub use tokio_util::sync::CancellationToken;
use wu_kernel::{
    EffectScope, KernelError, Plugin, PluginContext, PluginId, PluginManifest, SharedServiceKey,
};

/// Open, extensible identifier for an agent profile (for example, `"codex"` or
/// `"test.custom-acp"`).
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct AgentProfileId(pub SharedString);

/// Other spellings of an agent profile's id, declared at link time by the plugin that provides
/// the agent with [`declare_agent_profile_spellings!`]. Settings files and saved chats are read
/// before any plugin starts, and must keep naming the same agent when written with an older
/// spelling.
pub struct AgentProfileSpellings {
    pub id: &'static str,
    /// The spelling `.meta.json` and `defaults.json` store, which older versions of Wu read.
    pub stored_as: &'static str,
    pub aliases: &'static [&'static str],
}

inventory::collect!(AgentProfileSpellings);

#[doc(hidden)]
pub use inventory;

/// Declares an [`AgentProfileSpellings`] for an agent profile.
#[macro_export]
macro_rules! declare_agent_profile_spellings {
    ($spellings:expr) => {
        $crate::inventory::submit! { $spellings }
    };
}

/// A title an agent gives a chat before the chat has one of its own, declared with
/// [`declare_agent_placeholder_title!`] so that Wu shows it translated.
pub struct AgentPlaceholderTitle(pub &'static str);

inventory::collect!(AgentPlaceholderTitle);

/// Declares an [`AgentPlaceholderTitle`], an `n!` key.
#[macro_export]
macro_rules! declare_agent_placeholder_title {
    ($title:expr) => {
        $crate::inventory::submit! { $crate::AgentPlaceholderTitle($title) }
    };
}

pub fn agent_placeholder_titles() -> impl Iterator<Item = &'static str> {
    inventory::iter::<AgentPlaceholderTitle>().map(|title| title.0)
}

impl AgentProfileId {
    pub const fn new_static(id: &'static str) -> Self {
        Self(SharedString::new_static(id))
    }

    pub fn new(raw: impl AsRef<str>) -> Self {
        let raw = raw.as_ref();
        match inventory::iter::<AgentProfileSpellings>().find(|spellings| {
            spellings.id == raw || spellings.stored_as == raw || spellings.aliases.contains(&raw)
        }) {
            Some(spellings) => Self::new_static(spellings.id),
            None => Self(SharedString::from(Arc::<str>::from(raw))),
        }
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }

    /// Returns the spelling `.meta.json` / `defaults.json` store, so session files stay readable
    /// by older versions of Wu.
    pub fn legacy_meta_slug(&self) -> &str {
        inventory::iter::<AgentProfileSpellings>()
            .find(|spellings| spellings.id == self.as_str())
            .map_or(self.as_str(), |spellings| spellings.stored_as)
    }
}

impl fmt::Display for AgentProfileId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl From<&'static str> for AgentProfileId {
    fn from(raw: &'static str) -> Self {
        Self::new(raw)
    }
}

impl From<String> for AgentProfileId {
    fn from(raw: String) -> Self {
        Self::new(raw)
    }
}

impl From<Arc<str>> for AgentProfileId {
    fn from(raw: Arc<str>) -> Self {
        Self::new(raw.as_ref())
    }
}

impl Serialize for AgentProfileId {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for AgentProfileId {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let raw = String::deserialize(deserializer)?;
        Ok(Self::new(raw))
    }
}

impl JsonSchema for AgentProfileId {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("AgentProfileId")
    }

    fn json_schema(generator: &mut schemars::SchemaGenerator) -> schemars::Schema {
        String::json_schema(generator)
    }
}

pub mod legacy_meta_serde {
    use super::AgentProfileId;
    use serde::{Deserialize as _, Deserializer, Serializer};

    pub fn serialize<S>(id: &AgentProfileId, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(id.legacy_meta_slug())
    }

    pub fn deserialize<'de, D>(deserializer: D) -> Result<AgentProfileId, D::Error>
    where
        D: Deserializer<'de>,
    {
        AgentProfileId::deserialize(deserializer)
    }
}

pub mod legacy_meta_map_serde {
    use super::AgentProfileId;
    use collections::HashMap;
    use serde::{Deserialize, Deserializer, Serialize, Serializer, ser::SerializeMap as _};

    pub fn serialize<V, S>(
        map: &HashMap<AgentProfileId, V>,
        serializer: S,
    ) -> Result<S::Ok, S::Error>
    where
        V: Serialize,
        S: Serializer,
    {
        let mut out = serializer.serialize_map(Some(map.len()))?;
        for (key, value) in map {
            out.serialize_entry(key.legacy_meta_slug(), value)?;
        }
        out.end()
    }

    pub fn deserialize<'de, V, D>(deserializer: D) -> Result<HashMap<AgentProfileId, V>, D::Error>
    where
        V: Deserialize<'de>,
        D: Deserializer<'de>,
    {
        let raw = std::collections::BTreeMap::<String, V>::deserialize(deserializer)?;
        Ok(raw
            .into_iter()
            .map(|(key, value)| (AgentProfileId::new(key), value))
            .collect())
    }
}

/// Starts a new chat with the specified agent profile.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize, JsonSchema, gpui::Action)]
#[action(namespace = agent_chat)]
pub struct NewAgentChat {
    pub profile_id: AgentProfileId,
}

/// Makes an agent's own new chat action, kept for keybindings that still name it, start a chat
/// with that agent while it is registered.
pub fn route_new_chat_action<A: gpui::Action>(profile_id: AgentProfileId, cx: &mut App) {
    cx.on_action(move |_: &A, cx| {
        if !agent_registry(cx).contains(&profile_id) {
            return;
        }
        let Some(window) = cx.active_window() else {
            return;
        };
        let action = NewAgentChat {
            profile_id: profile_id.clone(),
        };
        // The window is still dispatching this action, so it can only be updated afterwards.
        cx.defer(move |cx| {
            if let Err(error) = window.update(cx, |_, window, cx| {
                window.dispatch_action(Box::new(action), cx)
            }) {
                log::error!("failed to start a new agent chat: {error}");
            }
        });
    });
}

mod agent_loop;
mod agent_sandbox;
mod agent_tool;
#[cfg(any(test, feature = "test-support"))]
pub mod contracts;
mod contributions;
mod model_provider;
mod protocol;
mod session_storage;

pub use agent_loop::*;
pub use agent_sandbox::*;
pub use agent_tool::*;
#[cfg(any(test, feature = "test-support"))]
pub use contracts::*;
pub use contributions::*;
pub use model_provider::*;
pub use protocol::*;
pub use session_storage::*;

#[derive(Default)]
struct RegistryState {
    next_sequence: usize,
    by_order: BTreeMap<(i32, usize), HarnessDescriptor>,
    key_by_id: HashMap<AgentProfileId, (i32, usize)>,
}

/// Thread-safe open registry of active agent profiles.
#[derive(Default)]
pub struct AgentRegistry {
    state: RwLock<RegistryState>,
}

impl AgentRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, descriptor: HarnessDescriptor) {
        self.insert_with_key(descriptor);
    }

    fn insert_with_key(&self, descriptor: HarnessDescriptor) -> (i32, usize) {
        let mut state = self.state.write();
        if let Some(previous_key) = state.key_by_id.remove(&descriptor.id) {
            state.by_order.remove(&previous_key);
        }
        let sequence = state.next_sequence;
        state.next_sequence += 1;
        let key = (descriptor.priority, sequence);
        state.key_by_id.insert(descriptor.id.clone(), key);
        state.by_order.insert(key, descriptor);
        key
    }

    fn remove_if_current(&self, id: &AgentProfileId, key: (i32, usize)) -> bool {
        let mut state = self.state.write();
        if state.key_by_id.get(id) != Some(&key) {
            return false;
        }
        state.key_by_id.remove(id);
        state.by_order.remove(&key);
        true
    }

    pub fn remove(&self, id: &AgentProfileId) -> bool {
        let mut state = self.state.write();
        if let Some(key) = state.key_by_id.remove(id) {
            state.by_order.remove(&key);
            true
        } else {
            false
        }
    }

    pub fn contains(&self, id: &AgentProfileId) -> bool {
        self.state.read().key_by_id.contains_key(id)
    }

    pub fn get(&self, id: &AgentProfileId) -> Option<HarnessDescriptor> {
        let state = self.state.read();
        let key = state.key_by_id.get(id)?;
        state.by_order.get(key).cloned()
    }

    pub fn descriptors(&self) -> Vec<HarnessDescriptor> {
        self.state.read().by_order.values().cloned().collect()
    }

    pub fn profile_ids(&self) -> Vec<AgentProfileId> {
        self.state
            .read()
            .by_order
            .values()
            .map(|descriptor| descriptor.id.clone())
            .collect()
    }

    pub fn display_name(&self, id: &AgentProfileId) -> SharedString {
        self.get(id)
            .map(|descriptor| descriptor.display_name)
            .unwrap_or_else(|| SharedString::from(id.as_str().to_owned()))
    }

    pub fn icon(&self, id: &AgentProfileId) -> IconName {
        self.get(id)
            .map(|descriptor| descriptor.icon)
            .unwrap_or(IconName::AgentBot)
    }

    pub fn brand_rgb(&self, id: &AgentProfileId) -> Option<u32> {
        self.get(id).and_then(|descriptor| descriptor.brand_rgb)
    }

    pub fn permission_choices(&self, id: &AgentProfileId) -> Vec<PermissionChoice> {
        self.get(id)
            .map(|descriptor| descriptor.permission_choices)
            .unwrap_or_else(standard_permission_choices)
    }

    pub fn permission_modes(&self, id: &AgentProfileId) -> Vec<PermissionMode> {
        self.permission_choices(id)
            .into_iter()
            .map(|choice| choice.mode)
            .collect()
    }

    pub fn permission_label(&self, id: &AgentProfileId, mode: PermissionMode) -> SharedString {
        self.permission_choices(id)
            .into_iter()
            .find(|choice| choice.mode == mode)
            .map_or_else(
                || default_permission_label(mode),
                |choice| choice.resolved_label(),
            )
    }

    pub fn permission_description(
        &self,
        id: &AgentProfileId,
        mode: PermissionMode,
    ) -> SharedString {
        self.permission_choices(id)
            .into_iter()
            .find(|choice| choice.mode == mode)
            .map_or_else(
                || default_permission_description(mode),
                |choice| choice.resolved_description(),
            )
    }

    pub fn capabilities(&self, id: &AgentProfileId) -> AgentCapabilities {
        self.get(id)
            .map(|descriptor| descriptor.capabilities)
            .unwrap_or_default()
    }

    pub fn commit_message_config(&self, id: &AgentProfileId) -> CommitMessageConfig {
        self.get(id)
            .map(|descriptor| descriptor.commit_message)
            .unwrap_or_default()
    }

    pub fn quota_provider(&self, id: &AgentProfileId) -> Option<Arc<dyn AccountQuotaProvider>> {
        self.get(id)
            .and_then(|descriptor| descriptor.quota_provider)
    }

    pub fn has_plan_usage(&self, id: &AgentProfileId) -> bool {
        self.quota_provider(id)
            .is_some_and(|provider| provider.supports_plan_usage())
    }

    pub fn instantiate_harness(&self, id: &AgentProfileId) -> Option<Arc<dyn Harness>> {
        self.get(id)
            .map(|descriptor| (descriptor.harness_factory)())
    }

    pub fn instantiate_loop(
        &self,
        id: &AgentProfileId,
        harness: Arc<dyn Harness>,
    ) -> Arc<dyn AgentLoop> {
        if let Some(factory) = self.get(id).and_then(|descriptor| descriptor.loop_factory) {
            factory(harness)
        } else {
            Arc::new(ExternalCliAgentLoop::new(harness))
        }
    }
}

/// Shared service key for the open [`AgentRegistry`].
pub const AGENT_REGISTRY_SERVICE: SharedServiceKey<AgentRegistry> =
    SharedServiceKey::new("wu.agent.registry");

const AGENT_REGISTRY_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.registry");

struct AgentRegistryCorePlugin {
    registry: Arc<AgentRegistry>,
}

impl Plugin for AgentRegistryCorePlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            AGENT_REGISTRY_PLUGIN_ID,
            SharedString::new_static(n!("Agent Chat")),
        )
        .provides_shared(&AGENT_REGISTRY_SERVICE)
        .with_reloadable(false)
    }

    fn activate(&self, plugin_context: &mut PluginContext<'_>, _cx: &mut App) -> Result<()> {
        plugin_context.provide_shared(&AGENT_REGISTRY_SERVICE, self.registry.clone())?;
        Ok(())
    }
}

pub struct AgentRegistryChanges;

struct GlobalAgentRegistryChanges(Entity<AgentRegistryChanges>);

impl Global for GlobalAgentRegistryChanges {}

pub fn ensure_agent_registry_changes(cx: &mut App) -> Entity<AgentRegistryChanges> {
    if let Some(existing) = cx.try_global::<GlobalAgentRegistryChanges>() {
        return existing.0.clone();
    }
    let changes = cx.new(|_| AgentRegistryChanges);
    cx.set_global(GlobalAgentRegistryChanges(changes.clone()));
    changes
}

pub fn agent_registry_changes(cx: &App) -> Option<Entity<AgentRegistryChanges>> {
    cx.try_global::<GlobalAgentRegistryChanges>()
        .map(|global| global.0.clone())
}

pub fn notify_agent_registry_changed(cx: &mut App) {
    if let Some(changes) = agent_registry_changes(cx) {
        changes.update(cx, |_, cx| cx.notify());
    }
}

/// Ensures the foundational [`AGENT_REGISTRY_SERVICE`] plugin is registered and active.
pub fn ensure_agent_registry(cx: &mut App) -> Arc<AgentRegistry> {
    let kernel = wu_kernel::init(cx);
    if let Some(existing) = kernel.try_shared(&AGENT_REGISTRY_SERVICE) {
        ensure_agent_registry_changes(cx);
        return existing;
    }
    let registry = Arc::new(AgentRegistry::new());
    match kernel.register(AgentRegistryCorePlugin {
        registry: registry.clone(),
    }) {
        Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => log::error!("failed to register agent registry plugin: {error}"),
    }
    if let Err(error) = kernel.activate_plugin(&AGENT_REGISTRY_PLUGIN_ID, cx) {
        log::error!("failed to activate agent registry plugin: {error}");
    }
    ensure_agent_registry_changes(cx);
    kernel
        .try_shared(&AGENT_REGISTRY_SERVICE)
        .unwrap_or(registry)
}

/// Returns the active [`AgentRegistry`] if initialized, or an empty fallback snapshot.
pub fn agent_registry(cx: &App) -> Arc<AgentRegistry> {
    wu_kernel::PluginRegistry::try_global(cx)
        .and_then(|kernel| kernel.try_shared(&AGENT_REGISTRY_SERVICE))
        .unwrap_or_else(|| Arc::new(AgentRegistry::new()))
}

/// Registers an agent profile descriptor into `registry` for the lifetime of `effects`,
/// automatically removing it and notifying UI observers on LIFO disposal.
pub fn register_agent_profile_in(
    registry: &Arc<AgentRegistry>,
    effects: &mut EffectScope,
    cx: &mut App,
    descriptor: HarnessDescriptor,
) {
    ensure_agent_registry_changes(cx);
    let profile_id = descriptor.id.clone();
    let key = registry.insert_with_key(descriptor);
    // EffectScope unwinds in LIFO order, so register the notification disposer before the removal
    // disposer so the entry is removed before observers read the updated registry.
    effects.effect(|cx| notify_agent_registry_changed(cx));
    let registry_for_cleanup = registry.clone();
    effects.effect(move |_cx| {
        registry_for_cleanup.remove_if_current(&profile_id, key);
    });
    notify_agent_registry_changed(cx);
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_trait::async_trait;
    use futures::stream::BoxStream;
    use gpui::TestAppContext;
    use serde_json::json;
    use wu_kernel::verify_plugin_reversibility;

    struct DummyHarness {
        id: AgentProfileId,
        name: &'static str,
    }

    #[async_trait]
    impl Harness for DummyHarness {
        fn id(&self) -> AgentProfileId {
            self.id.clone()
        }

        fn display_name(&self) -> &str {
            self.name
        }

        fn supports_steering(&self) -> bool {
            true
        }

        fn steering_mode(&self) -> SteeringMode {
            SteeringMode::StepBoundary
        }

        fn reasoning_levels(&self) -> &[ReasoningLevel] {
            &[ReasoningLevel::Low, ReasoningLevel::Medium]
        }

        async fn models(&self) -> std::result::Result<Vec<Model>, HarnessError> {
            Ok(vec![Model {
                id: "dummy-1".into(),
                label: "Dummy 1".into(),
                description: None,
                reasoning_levels: vec![ReasoningLevel::Low],
                options: Vec::new(),
            }])
        }

        async fn run(
            &self,
            _request: RunRequest,
            _controls: RunControls,
        ) -> std::result::Result<
            BoxStream<'static, std::result::Result<AgentEvent, HarnessError>>,
            HarnessError,
        > {
            Ok(Box::pin(futures::stream::empty()))
        }
    }

    struct DummyAgentPlugin;

    impl Plugin for DummyAgentPlugin {
        fn manifest(&self) -> PluginManifest {
            PluginManifest::new(
                PluginId::new_static("test.agent.custom"),
                SharedString::new_static("Custom Test Agent"),
            )
            .requires_shared(&AGENT_REGISTRY_SERVICE)
        }

        fn activate(&self, plugin_context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
            let registry = plugin_context.shared(&AGENT_REGISTRY_SERVICE)?;
            register_agent_profile_in(
                &registry,
                plugin_context.effects(),
                cx,
                HarnessDescriptor::new("test.custom-acp", "Custom ACP", || {
                    Arc::new(DummyHarness {
                        id: AgentProfileId::new_static("test.custom-acp"),
                        name: "Custom ACP",
                    })
                }),
            );
            Ok(())
        }
    }

    declare_agent_profile_spellings!(AgentProfileSpellings {
        id: "test.spelled-agent",
        stored_as: "test.spelled",
        aliases: &["test_spelled_agent"],
    });

    #[test]
    fn profile_id_aliases_normalize_and_preserve_custom_ids() {
        for spelling in ["test.spelled", "test_spelled_agent", "test.spelled-agent"] {
            let parsed: AgentProfileId = serde_json::from_value(json!(spelling)).unwrap();
            assert_eq!(parsed.as_str(), "test.spelled-agent");
            assert_eq!(parsed.legacy_meta_slug(), "test.spelled");
        }
        let custom: AgentProfileId = serde_json::from_value(json!("test.custom-acp")).unwrap();
        assert_eq!(custom.as_str(), "test.custom-acp");
        assert_eq!(custom.legacy_meta_slug(), "test.custom-acp");
    }

    #[gpui::test]
    fn disposing_replaced_profile_keeps_new_registration(cx: &mut TestAppContext) {
        let registry = Arc::new(AgentRegistry::new());
        let mut first = EffectScope::default();
        let mut second = EffectScope::default();
        let descriptor = |name| {
            HarnessDescriptor::new("test.custom-acp", name, || {
                Arc::new(DummyHarness {
                    id: AgentProfileId::new_static("test.custom-acp"),
                    name: "Custom ACP",
                })
            })
        };
        cx.update(|cx| {
            register_agent_profile_in(&registry, &mut first, cx, descriptor("First"));
            register_agent_profile_in(&registry, &mut second, cx, descriptor("Second"));
            first.dispose(cx);
            assert_eq!(
                registry.display_name(&AgentProfileId::new_static("test.custom-acp")),
                "Second"
            );
            second.dispose(cx);
        });
        assert!(!registry.contains(&AgentProfileId::new_static("test.custom-acp")));
    }

    #[gpui::test]
    fn agent_profile_registration_unwinds_cleanly_on_deactivate(cx: &mut TestAppContext) {
        let kernel = cx.update(wu_kernel::init);
        cx.update(|cx| {
            ensure_agent_registry(cx);
        });
        kernel.register(DummyAgentPlugin).unwrap();

        let custom_id = AgentProfileId::new_static("test.custom-acp");
        assert!(!cx.update(|cx| agent_registry(cx).contains(&custom_id)));

        cx.update(|cx| {
            verify_plugin_reversibility(
                &kernel,
                &PluginId::new_static("test.agent.custom"),
                |_, cx| {
                    let registry = agent_registry(cx);
                    anyhow::ensure!(registry.contains(&custom_id));
                    anyhow::ensure!(registry.display_name(&custom_id).as_ref() == "Custom ACP");
                    Ok(())
                },
                cx,
            )
            .unwrap();
        });

        assert!(!cx.update(|cx| agent_registry(cx).contains(&custom_id)));
    }

    #[gpui::test]
    async fn external_cli_loop_passes_contract_and_orders_middlewares(cx: &mut TestAppContext) {
        use futures::StreamExt as _;
        use std::sync::Mutex;

        struct RecordingHarness;

        #[async_trait]
        impl Harness for RecordingHarness {
            fn id(&self) -> AgentProfileId {
                AgentProfileId::new_static("test.loop")
            }

            fn display_name(&self) -> &str {
                "Loop Test"
            }

            fn supports_steering(&self) -> bool {
                true
            }

            fn steering_mode(&self) -> SteeringMode {
                SteeringMode::StepBoundary
            }

            fn reasoning_levels(&self) -> &[ReasoningLevel] {
                &[]
            }

            async fn models(&self) -> std::result::Result<Vec<Model>, HarnessError> {
                Ok(Vec::new())
            }

            async fn run(
                &self,
                request: RunRequest,
                _controls: RunControls,
            ) -> std::result::Result<
                BoxStream<'static, std::result::Result<AgentEvent, HarnessError>>,
                HarnessError,
            > {
                let events = vec![
                    Ok(AgentEvent::TextDelta {
                        text: request.prompt,
                    }),
                    Ok(AgentEvent::Done {
                        status: DoneStatus::Completed,
                        result: None,
                        error: None,
                        session_id: Some("s1".into()),
                    }),
                ];
                Ok(Box::pin(futures::stream::iter(events)))
            }
        }

        struct TagMiddleware {
            priority: i32,
            tag: &'static str,
            order: Arc<Mutex<Vec<&'static str>>>,
        }

        #[async_trait]
        impl AgentMiddleware for TagMiddleware {
            fn priority(&self) -> i32 {
                self.priority
            }

            async fn on_pre_turn(
                &self,
                turn: &mut TurnEnvelope,
            ) -> std::result::Result<MiddlewareDecision, HarnessError> {
                self.order.lock().unwrap().push(self.tag);
                turn.request.prompt.push_str(self.tag);
                Ok(MiddlewareDecision::Continue)
            }

            async fn on_post_event(
                &self,
                _profile_id: &AgentProfileId,
                event: &mut AgentEvent,
            ) -> std::result::Result<(), HarnessError> {
                if let AgentEvent::TextDelta { text } = event {
                    text.push_str(self.tag);
                }
                Ok(())
            }
        }

        let agent_loop = ExternalCliAgentLoop::new(Arc::new(RecordingHarness));
        assert_agent_loop_contract(
            &agent_loop,
            AgentProfileId::new_static("test.loop"),
            "hello",
        )
        .await
        .unwrap();

        let order = Arc::new(Mutex::new(Vec::new()));
        let middleware_registry = cx.update(ensure_agent_middleware_registry);
        let mut scope = EffectScope::default();
        register_agent_middleware_in(
            &middleware_registry,
            &mut scope,
            Arc::new(TagMiddleware {
                priority: 20,
                tag: ":second",
                order: order.clone(),
            }),
        );
        register_agent_middleware_in(
            &middleware_registry,
            &mut scope,
            Arc::new(TagMiddleware {
                priority: 5,
                tag: ":first",
                order: order.clone(),
            }),
        );

        let environment = Arc::new(cx.update(|cx| SessionEnvironment::from_app(cx)));
        let (_steer_tx, steer_rx) = tokio::sync::mpsc::channel(4);
        let (_perm_tx, perm_rx) = tokio::sync::watch::channel(PermissionMode::Auto);
        let controls = RunControls {
            request_input: Box::new(|_| {
                let (_tx, rx) = tokio::sync::oneshot::channel();
                rx
            }),
            steering: steer_rx,
            interrupt: CancellationToken::new(),
            permission: perm_rx,
        };
        let request = RunRequest {
            prompt: "base".into(),
            model: None,
            reasoning: None,
            model_options: serde_json::Map::new(),
            cwd: "/tmp".into(),
            permission: PermissionMode::Auto,
            resume: None,
            fork: None,
            attachments: Vec::new(),
            skills: Vec::new(),
            auto_compact_tokens: None,
            agent_options: Default::default(),
            drop_prompt: None,
            ephemeral: false,
        };
        let events: Vec<_> = agent_loop
            .execute_run(
                AgentProfileId::new_static("test.loop"),
                request,
                environment,
                controls,
            )
            .await
            .unwrap()
            .collect()
            .await;
        assert_eq!(order.lock().unwrap().as_slice(), [":first", ":second"]);
        match &events[0] {
            Ok(AgentEvent::TextDelta { text }) => {
                assert_eq!(text, "base:first:second:first:second");
            }
            other => panic!("unexpected event: {other:?}"),
        }

        cx.update(|cx| scope.dispose(cx));
        assert!(middleware_registry.is_empty());
    }
}
