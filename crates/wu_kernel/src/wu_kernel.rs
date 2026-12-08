//! # wu_kernel
//!
//! Spatiotemporal plugin microkernel for Wu.
//!
//! Provides compile-time typed service keys ([`ForegroundServiceKey`] for `!Send`
//! GPUI entities and [`SharedServiceKey`] for `Send + Sync` shared services),
//! deterministic topological plugin activation with cycle/dependency validation,
//! and LIFO [`EffectScope`] disposal for reversible side effects.

#![cfg_attr(
    not(test),
    deny(clippy::unwrap_used, clippy::expect_used, clippy::indexing_slicing)
)]

use std::{
    any::{Any, TypeId},
    cell::RefCell,
    fmt,
    marker::PhantomData,
    rc::Rc,
    sync::Arc,
};

use anyhow::Result;
use collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use gpui::{App, Entity, Global, SharedString, Subscription, Task};
use parking_lot::{Mutex, RwLock};

/// Unique identifier for a plugin (for example, `"wu.git_ui"`).
mod runtime_profile;

pub use runtime_profile::{FeatureGroup, RuntimeProfile, runtime_profile, set_runtime_profile};

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PluginId(pub SharedString);

impl PluginId {
    pub const fn new_static(id: &'static str) -> Self {
        Self(SharedString::new_static(id))
    }

    pub fn as_str(&self) -> &str {
        self.0.as_str()
    }
}

impl fmt::Display for PluginId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.0.as_str())
    }
}

impl From<&'static str> for PluginId {
    fn from(id: &'static str) -> Self {
        Self::new_static(id)
    }
}

/// Compile-time typed service descriptor used for dependency graph resolution.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ServiceDescriptor {
    pub type_id: TypeId,
    pub name: &'static str,
}

/// Typed key for a GPUI foreground-only service stored as [`Entity<T>`].
pub struct ForegroundServiceKey<T: 'static> {
    pub name: &'static str,
    marker: PhantomData<fn() -> T>,
}

impl<T: 'static> Clone for ForegroundServiceKey<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: 'static> Copy for ForegroundServiceKey<T> {}

impl<T: 'static> ForegroundServiceKey<T> {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            marker: PhantomData,
        }
    }

    pub fn descriptor(&self) -> ServiceDescriptor {
        ServiceDescriptor {
            type_id: TypeId::of::<Entity<T>>(),
            name: self.name,
        }
    }
}

/// Typed key for a thread-safe shared service stored as [`Arc<T>`].
///
/// Keying on `TypeId::of::<Arc<T>>()` allows `T` to be `?Sized` (for example,
/// `dyn Fs` or `dyn TextGenerationService`) because `Arc<T>` is always `Sized`.
pub struct SharedServiceKey<T: ?Sized + Send + Sync + 'static> {
    pub name: &'static str,
    marker: PhantomData<fn() -> Arc<T>>,
}

impl<T: ?Sized + Send + Sync + 'static> Clone for SharedServiceKey<T> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<T: ?Sized + Send + Sync + 'static> Copy for SharedServiceKey<T> {}

impl<T: ?Sized + Send + Sync + 'static> SharedServiceKey<T> {
    pub const fn new(name: &'static str) -> Self {
        Self {
            name,
            marker: PhantomData,
        }
    }

    pub fn descriptor(&self) -> ServiceDescriptor {
        ServiceDescriptor {
            type_id: TypeId::of::<Arc<T>>(),
            name: self.name,
        }
    }
}

/// Errors produced by plugin registration, dependency resolution, and lifecycle transitions.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum KernelError {
    #[error("plugin `{plugin_id}` is already registered")]
    DuplicatePlugin { plugin_id: PluginId },
    #[error("plugin `{plugin_id}` is not registered")]
    UnknownPlugin { plugin_id: PluginId },
    #[error("plugin `{plugin_id}` requires missing service `{service_name}`")]
    MissingDependency {
        plugin_id: PluginId,
        service_name: &'static str,
    },
    #[error("cyclic plugin dependency detected: {}", format_cycle(.cycle_path))]
    CycleDetected { cycle_path: Vec<PluginId> },
    #[error("plugin `{plugin_id}` attempted to provide undeclared service `{service_name}`")]
    UndeclaredProvision {
        plugin_id: PluginId,
        service_name: &'static str,
    },
    #[error("plugin `{plugin_id}` requested undeclared dependency `{service_name}`")]
    UndeclaredDependency {
        plugin_id: PluginId,
        service_name: &'static str,
    },
    #[error(
        "service `{service_name}` is already provided by `{existing_owner}` (cannot also be provided by `{new_owner}`)"
    )]
    DuplicateServiceProvision {
        service_name: &'static str,
        existing_owner: PluginId,
        new_owner: PluginId,
    },
    #[error("service `{service_name}` is not registered")]
    ServiceNotFound { service_name: &'static str },
    #[error("plugin `{plugin_id}` is not reloadable and cannot be re-activated")]
    NotReloadable { plugin_id: PluginId },
    #[error("deactivation of plugin `{plugin_id}` was vetoed by a guard")]
    DeactivationVetoed { plugin_id: PluginId },
    #[error("a deactivation guard for plugin `{plugin_id}` failed: {reason}")]
    DeactivationGuardFailed { plugin_id: PluginId, reason: String },
    #[error("deactivation of plugin `{plugin_id}` was superseded by a lifecycle change")]
    DeactivationSuperseded { plugin_id: PluginId },
    #[error("plugin `{plugin_id}` is already being activated")]
    ActivationInProgress { plugin_id: PluginId },
    #[error("plugin `{plugin_id}` failed to activate: {reason}")]
    ActivationFailed { plugin_id: PluginId, reason: String },
}

fn format_cycle(cycle_path: &[PluginId]) -> String {
    cycle_path
        .iter()
        .map(PluginId::as_str)
        .collect::<Vec<_>>()
        .join(" -> ")
}

/// Declarative dependency metadata for a plugin.
#[derive(Clone, Debug)]
pub struct PluginManifest {
    pub id: PluginId,
    pub display_name: SharedString,
    pub requires: Vec<ServiceDescriptor>,
    pub optional_requires: Vec<ServiceDescriptor>,
    pub provides: Vec<ServiceDescriptor>,
    pub reloadable: bool,
}

impl PluginManifest {
    pub fn new(id: PluginId, display_name: SharedString) -> Self {
        Self {
            id,
            display_name,
            requires: Vec::new(),
            optional_requires: Vec::new(),
            provides: Vec::new(),
            reloadable: true,
        }
    }

    pub fn requires_shared<T: ?Sized + Send + Sync + 'static>(
        mut self,
        key: &SharedServiceKey<T>,
    ) -> Self {
        self.requires.push(key.descriptor());
        self
    }

    pub fn requires_foreground<T: 'static>(mut self, key: &ForegroundServiceKey<T>) -> Self {
        self.requires.push(key.descriptor());
        self
    }

    pub fn optional_shared<T: ?Sized + Send + Sync + 'static>(
        mut self,
        key: &SharedServiceKey<T>,
    ) -> Self {
        self.optional_requires.push(key.descriptor());
        self
    }

    pub fn optional_foreground<T: 'static>(mut self, key: &ForegroundServiceKey<T>) -> Self {
        self.optional_requires.push(key.descriptor());
        self
    }

    pub fn provides_shared<T: ?Sized + Send + Sync + 'static>(
        mut self,
        key: &SharedServiceKey<T>,
    ) -> Self {
        self.provides.push(key.descriptor());
        self
    }

    pub fn provides_foreground<T: 'static>(mut self, key: &ForegroundServiceKey<T>) -> Self {
        self.provides.push(key.descriptor());
        self
    }

    pub fn with_reloadable(mut self, reloadable: bool) -> Self {
        self.reloadable = reloadable;
        self
    }
}

type BeforeDeactivateGuard = Rc<dyn Fn(&mut App) -> Task<Result<bool>>>;

struct DeactivationSnapshot {
    plugin_id: PluginId,
    transition_revision: u64,
    guards: Vec<BeforeDeactivateGuard>,
}

/// Reversible side-effect scope bound to a plugin's active lifetime.
///
/// Effects, retained GPUI [`Subscription`]s, and retained [`Task`]s are disposed in strict
/// LIFO order when the plugin is deactivated or rolled back after a failed activation.
#[derive(Default)]
pub struct EffectScope {
    before_deactivate: Vec<BeforeDeactivateGuard>,
    disposers: Vec<Box<dyn FnOnce(&mut App)>>,
}

impl EffectScope {
    pub fn effect(&mut self, cleanup: impl FnOnce(&mut App) + 'static) {
        self.disposers.push(Box::new(cleanup));
    }

    pub fn retain_subscription(&mut self, subscription: Subscription) {
        self.effect(move |_cx| drop(subscription));
    }

    pub fn retain_task(&mut self, task: Task<()>) {
        self.effect(move |_cx| drop(task));
    }

    pub fn on_before_deactivate(
        &mut self,
        guard: impl Fn(&mut App) -> Task<Result<bool>> + 'static,
    ) {
        self.before_deactivate.push(Rc::new(guard));
    }

    pub fn effect_count(&self) -> usize {
        self.disposers.len()
    }

    pub fn dispose(&mut self, cx: &mut App) {
        self.before_deactivate.clear();
        while let Some(dispose_effect) = self.disposers.pop() {
            dispose_effect(cx);
        }
    }
}

struct SharedServiceEntry {
    owner: PluginId,
    name: &'static str,
    value: Box<dyn Any + Send + Sync>,
}

struct ForegroundServiceEntry {
    owner: PluginId,
    name: &'static str,
    value: Box<dyn Any>,
}

struct RegisteredPlugin {
    plugin: Arc<dyn Plugin>,
    manifest: PluginManifest,
    active: bool,
    activation_attempted: bool,
    activating: bool,
    transition_revision: u64,
    scope: EffectScope,
}

#[derive(Default)]
struct ForegroundRegistryState {
    foreground_services: BTreeMap<TypeId, ForegroundServiceEntry>,
    plugins: BTreeMap<PluginId, RegisteredPlugin>,
    activation_sequence: Vec<PluginId>,
}

/// What [`PluginRegistry::plugin_summaries`] reports about one plugin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PluginSummary {
    pub id: PluginId,
    pub display_name: SharedString,
    pub active: bool,
    pub effect_count: usize,
    pub requires: Vec<&'static str>,
    pub provides: Vec<&'static str>,
}

/// Handle to the workspace's plugin graph and service registries.
///
/// Cloning is cheap (`Arc`/`Rc` handles). Internal locks are always released before invoking
/// external plugin callbacks so plugins may query or mutate the registry re-entrantly.
#[derive(Clone, Default)]
pub struct PluginRegistry {
    shared_services: Arc<RwLock<BTreeMap<TypeId, SharedServiceEntry>>>,
    foreground_state: Rc<RefCell<ForegroundRegistryState>>,
}

struct GlobalPluginRegistry(PluginRegistry);

impl Global for GlobalPluginRegistry {}

/// Initializes the global [`PluginRegistry`] if not already present and returns a handle.
pub fn init(cx: &mut App) -> PluginRegistry {
    if let Some(existing) = PluginRegistry::try_global(cx) {
        return existing;
    }
    let registry = PluginRegistry::new();
    cx.set_global(GlobalPluginRegistry(registry.clone()));
    registry
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn global(cx: &App) -> Self {
        cx.global::<GlobalPluginRegistry>().0.clone()
    }

    pub fn try_global(cx: &App) -> Option<Self> {
        cx.try_global::<GlobalPluginRegistry>()
            .map(|global_registry| global_registry.0.clone())
    }

    pub fn register(&self, plugin: impl Plugin) -> std::result::Result<(), KernelError> {
        self.register_arc(Arc::new(plugin))
    }

    pub fn register_arc(&self, plugin: Arc<dyn Plugin>) -> std::result::Result<(), KernelError> {
        let manifest = plugin.manifest();
        let plugin_id = manifest.id.clone();
        let mut state = self.foreground_state.borrow_mut();
        if state.plugins.contains_key(&plugin_id) {
            return Err(KernelError::DuplicatePlugin { plugin_id });
        }
        state.plugins.insert(
            plugin_id,
            RegisteredPlugin {
                plugin,
                manifest,
                active: false,
                activation_attempted: false,
                activating: false,
                transition_revision: 0,
                scope: EffectScope::default(),
            },
        );
        Ok(())
    }

    pub fn is_active(&self, plugin_id: &PluginId) -> bool {
        self.foreground_state
            .borrow()
            .plugins
            .get(plugin_id)
            .is_some_and(|registered| registered.active)
    }

    pub fn active_plugins(&self) -> Vec<PluginId> {
        self.foreground_state.borrow().activation_sequence.clone()
    }

    pub fn active_service_names(&self) -> BTreeSet<&'static str> {
        let mut names = BTreeSet::new();
        {
            let shared = self.shared_services.read();
            for entry in shared.values() {
                names.insert(entry.name);
            }
        }
        {
            let foreground = self.foreground_state.borrow();
            for entry in foreground.foreground_services.values() {
                names.insert(entry.name);
            }
        }
        names
    }

    /// Every registered plugin, active or not, in id order.
    pub fn plugin_summaries(&self) -> Vec<PluginSummary> {
        self.foreground_state
            .borrow()
            .plugins
            .values()
            .map(|registered| PluginSummary {
                id: registered.manifest.id.clone(),
                display_name: registered.manifest.display_name.clone(),
                active: registered.active,
                effect_count: registered.scope.effect_count(),
                requires: registered
                    .manifest
                    .requires
                    .iter()
                    .map(|service| service.name)
                    .collect(),
                provides: registered
                    .manifest
                    .provides
                    .iter()
                    .map(|service| service.name)
                    .collect(),
            })
            .collect()
    }

    pub fn plugin_effect_count(&self, plugin_id: &PluginId) -> Option<usize> {
        self.foreground_state
            .borrow()
            .plugins
            .get(plugin_id)
            .map(|registered| registered.scope.effect_count())
    }

    pub fn shared<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: &SharedServiceKey<T>,
    ) -> std::result::Result<Arc<T>, KernelError> {
        self.try_shared(key).ok_or(KernelError::ServiceNotFound {
            service_name: key.name,
        })
    }

    pub fn try_shared<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: &SharedServiceKey<T>,
    ) -> Option<Arc<T>> {
        let descriptor = key.descriptor();
        let shared = self.shared_services.read();
        shared
            .get(&descriptor.type_id)
            .and_then(|entry| entry.value.downcast_ref::<Arc<T>>())
            .cloned()
    }

    pub fn foreground<T: 'static>(
        &self,
        key: &ForegroundServiceKey<T>,
    ) -> std::result::Result<Entity<T>, KernelError> {
        self.try_foreground(key)
            .ok_or(KernelError::ServiceNotFound {
                service_name: key.name,
            })
    }

    pub fn try_foreground<T: 'static>(&self, key: &ForegroundServiceKey<T>) -> Option<Entity<T>> {
        let descriptor = key.descriptor();
        let state = self.foreground_state.borrow();
        state
            .foreground_services
            .get(&descriptor.type_id)
            .and_then(|entry| entry.value.downcast_ref::<Entity<T>>())
            .cloned()
    }

    /// Activates `plugin_id` and any inactive registered plugins it transitively requires.
    pub fn activate_plugin(
        &self,
        plugin_id: &PluginId,
        cx: &mut App,
    ) -> std::result::Result<Vec<PluginId>, KernelError> {
        if let Some(registered) = self
            .foreground_state
            .borrow_mut()
            .plugins
            .get_mut(plugin_id)
            && registered.active
        {
            // An explicit enable supersedes any pending disable, even if no work is needed yet.
            registered.transition_revision = registered.transition_revision.wrapping_add(1);
            return Ok(Vec::new());
        }
        let target_ids = self.collect_required_inactive_closure(plugin_id)?;
        let ordered = self.resolve_activation_order(&target_ids)?;
        self.activate_ordered(&ordered, cx)
    }

    /// Activates all currently inactive registered plugins in deterministic topological order.
    /// A completed one-shot initializer commits preceding activation because it may leave
    /// effects outside its scope. Failed activation rolls back subsequent reloadable plugins.
    pub fn activate_all(&self, cx: &mut App) -> std::result::Result<Vec<PluginId>, KernelError> {
        let target_ids: BTreeSet<PluginId> = {
            let state = self.foreground_state.borrow();
            state
                .plugins
                .iter()
                .filter(|(_, registered)| !registered.active)
                .map(|(id, _)| id.clone())
                .collect()
        };
        if target_ids.is_empty() {
            return Ok(Vec::new());
        }
        let ordered = self.resolve_activation_order(&target_ids)?;
        self.activate_ordered(&ordered, cx)
    }

    /// Deactivates `plugin_id` and any active plugins that transitively require its services,
    /// unwinding each [`EffectScope`] in reverse topological order.
    pub fn deactivate_plugin(
        &self,
        plugin_id: &PluginId,
        cx: &mut App,
    ) -> std::result::Result<Vec<PluginId>, KernelError> {
        let deactivation_order = self.collect_active_deactivation_order(plugin_id)?;
        self.deactivate_ordered(deactivation_order.iter(), cx);
        Ok(deactivation_order)
    }

    fn deactivate_ordered<'a>(&self, order: impl IntoIterator<Item = &'a PluginId>, cx: &mut App) {
        for current_id in order {
            let mut scope_to_dispose = {
                let mut state = self.foreground_state.borrow_mut();
                let Some(registered) = state.plugins.get_mut(current_id) else {
                    continue;
                };
                if !registered.active {
                    continue;
                }
                registered.active = false;
                registered.transition_revision = registered.transition_revision.wrapping_add(1);
                let scope = std::mem::take(&mut registered.scope);
                state
                    .activation_sequence
                    .retain(|active_id| active_id != current_id);
                scope
            };
            scope_to_dispose.dispose(cx);
        }
    }

    /// Runs async `on_before_deactivate` guards for `plugin_id` and its active dependents before
    /// calling [`Self::deactivate_plugin`].
    pub fn request_deactivate_plugin(
        &self,
        plugin_id: &PluginId,
        cx: &mut App,
    ) -> Task<std::result::Result<Vec<PluginId>, KernelError>> {
        let deactivation_order = match self.collect_active_deactivation_order(plugin_id) {
            Ok(order) => order,
            Err(error) => return Task::ready(Err(error)),
        };
        if deactivation_order.is_empty() {
            return Task::ready(Ok(Vec::new()));
        }

        let guarded_plugins = {
            let mut state = self.foreground_state.borrow_mut();
            if let Some(registered) = state.plugins.get_mut(plugin_id) {
                registered.transition_revision = registered.transition_revision.wrapping_add(1);
            }
            deactivation_order
                .iter()
                .filter_map(|current_id| {
                    state
                        .plugins
                        .get(current_id)
                        .map(|registered| DeactivationSnapshot {
                            plugin_id: current_id.clone(),
                            transition_revision: registered.transition_revision,
                            guards: registered.scope.before_deactivate.clone(),
                        })
                })
                .collect::<Vec<_>>()
        };

        let registry = self.clone();
        let target_id = plugin_id.clone();
        cx.spawn(async move |cx| {
            for snapshot in &guarded_plugins {
                for guard in &snapshot.guards {
                    registry.validate_deactivation(
                        &target_id,
                        &deactivation_order,
                        &guarded_plugins,
                    )?;
                    let decision = cx.update(|cx| guard(cx)).await;
                    registry.validate_deactivation(
                        &target_id,
                        &deactivation_order,
                        &guarded_plugins,
                    )?;
                    match decision {
                        Ok(true) => {}
                        Ok(false) => {
                            return Err(KernelError::DeactivationVetoed {
                                plugin_id: snapshot.plugin_id.clone(),
                            });
                        }
                        Err(error) => {
                            return Err(KernelError::DeactivationGuardFailed {
                                plugin_id: snapshot.plugin_id.clone(),
                                reason: format!("{error:#}"),
                            });
                        }
                    }
                }
            }
            cx.update(|cx| {
                registry.validate_deactivation(
                    &target_id,
                    &deactivation_order,
                    &guarded_plugins,
                )?;
                registry.deactivate_ordered(deactivation_order.iter(), cx);
                Ok(deactivation_order)
            })
        })
    }

    fn validate_deactivation(
        &self,
        plugin_id: &PluginId,
        expected_order: &[PluginId],
        guarded_plugins: &[DeactivationSnapshot],
    ) -> std::result::Result<(), KernelError> {
        let current_order = self.collect_active_deactivation_order(plugin_id)?;
        let state = self.foreground_state.borrow();
        if current_order != expected_order
            || guarded_plugins.iter().any(|snapshot| {
                state
                    .plugins
                    .get(&snapshot.plugin_id)
                    .map(|plugin| plugin.transition_revision)
                    != Some(snapshot.transition_revision)
            })
        {
            return Err(KernelError::DeactivationSuperseded {
                plugin_id: plugin_id.clone(),
            });
        }
        Ok(())
    }

    fn collect_required_inactive_closure(
        &self,
        root_id: &PluginId,
    ) -> std::result::Result<BTreeSet<PluginId>, KernelError> {
        let state = self.foreground_state.borrow();
        let Some(root_plugin) = state.plugins.get(root_id) else {
            return Err(KernelError::UnknownPlugin {
                plugin_id: root_id.clone(),
            });
        };
        if root_plugin.active {
            return Ok(BTreeSet::new());
        }

        let mut provider_by_service: HashMap<TypeId, PluginId> = HashMap::default();
        for (id, registered) in &state.plugins {
            for service in &registered.manifest.provides {
                if let Some(existing_owner) =
                    provider_by_service.insert(service.type_id, id.clone())
                {
                    return Err(KernelError::DuplicateServiceProvision {
                        service_name: service.name,
                        existing_owner,
                        new_owner: id.clone(),
                    });
                }
            }
        }

        let mut closure = BTreeSet::new();
        let mut pending = vec![root_id.clone()];
        while let Some(current_id) = pending.pop() {
            if !closure.insert(current_id.clone()) {
                continue;
            }
            let Some(registered) = state.plugins.get(&current_id) else {
                return Err(KernelError::UnknownPlugin {
                    plugin_id: current_id,
                });
            };
            for required_service in &registered.manifest.requires {
                let Some(provider_id) = provider_by_service.get(&required_service.type_id) else {
                    return Err(KernelError::MissingDependency {
                        plugin_id: current_id,
                        service_name: required_service.name,
                    });
                };
                let is_active = state
                    .plugins
                    .get(provider_id)
                    .is_some_and(|provider| provider.active);
                if !is_active && !closure.contains(provider_id) {
                    pending.push(provider_id.clone());
                }
            }
        }
        Ok(closure)
    }

    fn resolve_activation_order(
        &self,
        target_ids: &BTreeSet<PluginId>,
    ) -> std::result::Result<Vec<PluginId>, KernelError> {
        let active_owners = self.active_service_owners();
        let state = self.foreground_state.borrow();

        let mut target_providers: HashMap<TypeId, PluginId> = HashMap::default();
        for target_id in target_ids {
            let Some(registered) = state.plugins.get(target_id) else {
                return Err(KernelError::UnknownPlugin {
                    plugin_id: target_id.clone(),
                });
            };
            if registered.activating {
                return Err(KernelError::ActivationInProgress {
                    plugin_id: target_id.clone(),
                });
            }
            if !registered.manifest.reloadable && registered.activation_attempted {
                return Err(KernelError::NotReloadable {
                    plugin_id: target_id.clone(),
                });
            }
            for provided in &registered.manifest.provides {
                if let Some(active_owner) = active_owners.get(&provided.type_id) {
                    return Err(KernelError::DuplicateServiceProvision {
                        service_name: provided.name,
                        existing_owner: active_owner.clone(),
                        new_owner: target_id.clone(),
                    });
                }
                if let Some(existing_target_owner) =
                    target_providers.insert(provided.type_id, target_id.clone())
                {
                    return Err(KernelError::DuplicateServiceProvision {
                        service_name: provided.name,
                        existing_owner: existing_target_owner,
                        new_owner: target_id.clone(),
                    });
                }
            }
        }

        let mut dependents_by_provider: BTreeMap<PluginId, BTreeSet<PluginId>> = BTreeMap::new();
        let mut indegree_by_plugin: BTreeMap<PluginId, usize> = BTreeMap::new();
        for target_id in target_ids {
            dependents_by_provider.entry(target_id.clone()).or_default();
            indegree_by_plugin.entry(target_id.clone()).or_insert(0);
        }

        for target_id in target_ids {
            let Some(registered) = state.plugins.get(target_id) else {
                return Err(KernelError::UnknownPlugin {
                    plugin_id: target_id.clone(),
                });
            };
            for required in &registered.manifest.requires {
                if active_owners.contains_key(&required.type_id) {
                    continue;
                }
                let Some(provider_id) = target_providers.get(&required.type_id) else {
                    return Err(KernelError::MissingDependency {
                        plugin_id: target_id.clone(),
                        service_name: required.name,
                    });
                };
                if provider_id == target_id {
                    return Err(KernelError::CycleDetected {
                        cycle_path: vec![target_id.clone(), target_id.clone()],
                    });
                }
                if dependents_by_provider
                    .entry(provider_id.clone())
                    .or_default()
                    .insert(target_id.clone())
                {
                    if let Some(indegree) = indegree_by_plugin.get_mut(target_id) {
                        *indegree += 1;
                    }
                }
            }

            // Optional dependencies still impose an activation edge when the provider is part of
            // the same target batch, without failing if the provider is absent.
            for optional in &registered.manifest.optional_requires {
                if let Some(provider_id) = target_providers.get(&optional.type_id)
                    && provider_id != target_id
                    && dependents_by_provider
                        .entry(provider_id.clone())
                        .or_default()
                        .insert(target_id.clone())
                    && let Some(indegree) = indegree_by_plugin.get_mut(target_id)
                {
                    *indegree += 1;
                }
            }
        }

        let mut ready_queue: BTreeSet<PluginId> = indegree_by_plugin
            .iter()
            .filter_map(|(id, indegree)| (*indegree == 0).then(|| id.clone()))
            .collect();

        let mut ordered = Vec::with_capacity(target_ids.len());
        while let Some(current_id) = ready_queue.pop_first() {
            ordered.push(current_id.clone());
            if let Some(dependents) = dependents_by_provider.get(&current_id) {
                for dependent_id in dependents {
                    if let Some(indegree) = indegree_by_plugin.get_mut(dependent_id) {
                        *indegree = indegree.saturating_sub(1);
                        if *indegree == 0 {
                            ready_queue.insert(dependent_id.clone());
                        }
                    }
                }
            }
        }

        if ordered.len() < target_ids.len() {
            let cycle_path = find_dependency_cycle(target_ids, &state.plugins, &target_providers);
            return Err(KernelError::CycleDetected { cycle_path });
        }

        Ok(ordered)
    }

    fn activate_ordered(
        &self,
        ordered: &[PluginId],
        cx: &mut App,
    ) -> std::result::Result<Vec<PluginId>, KernelError> {
        let previously_active: HashSet<_> = self.active_plugins().into_iter().collect();
        let mut activated = Vec::with_capacity(ordered.len());
        for plugin_id in ordered {
            match self.activate_one(plugin_id, cx) {
                Ok(true) => activated.push(plugin_id.clone()),
                Ok(false) => {}
                Err(error) => {
                    let rollback = {
                        let state = self.foreground_state.borrow();
                        // A one-shot initializer may leave effects the kernel cannot undo. Keep
                        // it and the services it could have obtained up to that point.
                        state
                            .activation_sequence
                            .iter()
                            .rev()
                            .filter(|id| !previously_active.contains(*id))
                            .take_while(|id| {
                                state
                                    .plugins
                                    .get(*id)
                                    .is_some_and(|plugin| plugin.manifest.reloadable)
                            })
                            .cloned()
                            .collect::<Vec<_>>()
                    };
                    self.deactivate_ordered(rollback.iter(), cx);
                    return Err(error);
                }
            }
        }
        Ok(activated)
    }

    fn activate_one(
        &self,
        plugin_id: &PluginId,
        cx: &mut App,
    ) -> std::result::Result<bool, KernelError> {
        let (plugin, manifest) = {
            let mut state = self.foreground_state.borrow_mut();
            let registered =
                state
                    .plugins
                    .get_mut(plugin_id)
                    .ok_or_else(|| KernelError::UnknownPlugin {
                        plugin_id: plugin_id.clone(),
                    })?;
            if registered.active {
                return Ok(false);
            }
            if registered.activating {
                return Err(KernelError::ActivationInProgress {
                    plugin_id: plugin_id.clone(),
                });
            }
            if !registered.manifest.reloadable && registered.activation_attempted {
                return Err(KernelError::NotReloadable {
                    plugin_id: plugin_id.clone(),
                });
            }
            registered.activation_attempted = true;
            registered.activating = true;
            (registered.plugin.clone(), registered.manifest.clone())
        };

        let mut scope = EffectScope::default();
        let result = plugin.activate(
            &mut PluginContext {
                manifest: &manifest,
                scope: &mut scope,
                registry: self,
            },
            cx,
        );

        if let Err(error) = result {
            scope.dispose(cx);
            if let Some(registered) = self
                .foreground_state
                .borrow_mut()
                .plugins
                .get_mut(plugin_id)
            {
                registered.activating = false;
            }
            return Err(KernelError::ActivationFailed {
                plugin_id: plugin_id.clone(),
                reason: format!("{error:#}"),
            });
        }
        let mut state = self.foreground_state.borrow_mut();
        if let Some(registered) = state.plugins.get_mut(plugin_id) {
            registered.activating = false;
            registered.active = true;
            registered.transition_revision = registered.transition_revision.wrapping_add(1);
            registered.scope = scope;
            state.activation_sequence.push(plugin_id.clone());
        }
        Ok(true)
    }

    fn collect_active_deactivation_order(
        &self,
        root_id: &PluginId,
    ) -> std::result::Result<Vec<PluginId>, KernelError> {
        let state = self.foreground_state.borrow();
        let Some(root_plugin) = state.plugins.get(root_id) else {
            return Err(KernelError::UnknownPlugin {
                plugin_id: root_id.clone(),
            });
        };
        if !root_plugin.active {
            return Ok(Vec::new());
        }

        let mut provider_by_service: HashMap<TypeId, PluginId> = HashMap::default();
        for (id, registered) in &state.plugins {
            if registered.active {
                for provided in &registered.manifest.provides {
                    provider_by_service.insert(provided.type_id, id.clone());
                }
            }
        }

        let mut active_dependents: HashMap<PluginId, Vec<PluginId>> = HashMap::default();
        for (id, registered) in &state.plugins {
            if !registered.active {
                continue;
            }
            for required in &registered.manifest.requires {
                if let Some(provider_id) = provider_by_service.get(&required.type_id) {
                    active_dependents
                        .entry(provider_id.clone())
                        .or_default()
                        .push(id.clone());
                }
            }
        }

        let mut affected = HashSet::default();
        let mut pending = vec![root_id.clone()];
        while let Some(current_id) = pending.pop() {
            if !affected.insert(current_id.clone()) {
                continue;
            }
            if let Some(dependents) = active_dependents.get(&current_id) {
                for dependent in dependents {
                    if !affected.contains(dependent) {
                        pending.push(dependent.clone());
                    }
                }
            }
        }

        let order = state
            .activation_sequence
            .iter()
            .rev()
            .filter(|active_id| affected.contains(*active_id))
            .cloned()
            .collect();
        Ok(order)
    }

    fn active_service_owners(&self) -> HashMap<TypeId, PluginId> {
        let mut owners = HashMap::default();
        {
            let shared = self.shared_services.read();
            for (type_id, entry) in shared.iter() {
                owners.insert(*type_id, entry.owner.clone());
            }
        }
        {
            let foreground = self.foreground_state.borrow();
            for (type_id, entry) in &foreground.foreground_services {
                owners.insert(*type_id, entry.owner.clone());
            }
        }
        owners
    }

    fn insert_shared<T: ?Sized + Send + Sync + 'static>(
        &self,
        plugin_id: &PluginId,
        key: &SharedServiceKey<T>,
        service: Arc<T>,
    ) -> std::result::Result<(), KernelError> {
        let descriptor = key.descriptor();
        let mut shared = self.shared_services.write();
        if let Some(existing) = shared.get(&descriptor.type_id) {
            return Err(KernelError::DuplicateServiceProvision {
                service_name: descriptor.name,
                existing_owner: existing.owner.clone(),
                new_owner: plugin_id.clone(),
            });
        }
        shared.insert(
            descriptor.type_id,
            SharedServiceEntry {
                owner: plugin_id.clone(),
                name: descriptor.name,
                value: Box::new(service),
            },
        );
        Ok(())
    }

    fn insert_foreground<T: 'static>(
        &self,
        plugin_id: &PluginId,
        key: &ForegroundServiceKey<T>,
        entity: Entity<T>,
    ) -> std::result::Result<(), KernelError> {
        let descriptor = key.descriptor();
        let mut state = self.foreground_state.borrow_mut();
        if let Some(existing) = state.foreground_services.get(&descriptor.type_id) {
            return Err(KernelError::DuplicateServiceProvision {
                service_name: descriptor.name,
                existing_owner: existing.owner.clone(),
                new_owner: plugin_id.clone(),
            });
        }
        state.foreground_services.insert(
            descriptor.type_id,
            ForegroundServiceEntry {
                owner: plugin_id.clone(),
                name: descriptor.name,
                value: Box::new(entity),
            },
        );
        Ok(())
    }
}

fn find_dependency_cycle(
    target_ids: &BTreeSet<PluginId>,
    plugins: &BTreeMap<PluginId, RegisteredPlugin>,
    target_providers: &HashMap<TypeId, PluginId>,
) -> Vec<PluginId> {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum VisitState {
        Visiting,
        Visited,
    }

    fn depth_first_search(
        node: &PluginId,
        target_ids: &BTreeSet<PluginId>,
        plugins: &BTreeMap<PluginId, RegisteredPlugin>,
        target_providers: &HashMap<TypeId, PluginId>,
        visit_states: &mut HashMap<PluginId, VisitState>,
        stack: &mut Vec<PluginId>,
    ) -> Option<Vec<PluginId>> {
        visit_states.insert(node.clone(), VisitState::Visiting);
        stack.push(node.clone());

        if let Some(registered) = plugins.get(node) {
            let mut next_nodes = BTreeSet::new();
            for dependency in registered
                .manifest
                .requires
                .iter()
                .chain(registered.manifest.optional_requires.iter())
            {
                if let Some(provider_id) = target_providers.get(&dependency.type_id)
                    && target_ids.contains(provider_id)
                {
                    next_nodes.insert(provider_id.clone());
                }
            }

            for next_node in next_nodes {
                match visit_states.get(&next_node).copied() {
                    Some(VisitState::Visiting) => {
                        if let Some(start_index) = stack.iter().position(|item| item == &next_node)
                            && let Some(slice) = stack.get(start_index..)
                        {
                            let mut cycle = slice.to_vec();
                            cycle.push(next_node);
                            cycle.reverse();
                            return Some(cycle);
                        }
                    }
                    Some(VisitState::Visited) => {}
                    None => {
                        if let Some(cycle) = depth_first_search(
                            &next_node,
                            target_ids,
                            plugins,
                            target_providers,
                            visit_states,
                            stack,
                        ) {
                            return Some(cycle);
                        }
                    }
                }
            }
        }

        stack.pop();
        visit_states.insert(node.clone(), VisitState::Visited);
        None
    }

    let mut visit_states = HashMap::default();
    let mut stack = Vec::new();
    for target_id in target_ids {
        if !visit_states.contains_key(target_id)
            && let Some(cycle) = depth_first_search(
                target_id,
                target_ids,
                plugins,
                target_providers,
                &mut visit_states,
                &mut stack,
            )
        {
            return cycle;
        }
    }
    Vec::new()
}

/// Scoped activation context passed to [`Plugin::activate`].
///
/// Enforces that services provided or queried match the plugin's [`PluginManifest`] and ties
/// every service registration to the plugin's [`EffectScope`].
pub struct PluginContext<'a> {
    manifest: &'a PluginManifest,
    scope: &'a mut EffectScope,
    registry: &'a PluginRegistry,
}

impl<'a> PluginContext<'a> {
    pub fn plugin_id(&self) -> &PluginId {
        &self.manifest.id
    }

    pub fn effects(&mut self) -> &mut EffectScope {
        self.scope
    }

    pub fn provide_shared<T: ?Sized + Send + Sync + 'static>(
        &mut self,
        key: &SharedServiceKey<T>,
        service: Arc<T>,
    ) -> std::result::Result<(), KernelError> {
        let descriptor = key.descriptor();
        if !self.manifest.provides.contains(&descriptor) {
            return Err(KernelError::UndeclaredProvision {
                plugin_id: self.manifest.id.clone(),
                service_name: descriptor.name,
            });
        }
        let owner = self.manifest.id.clone();
        let shared_services = Arc::downgrade(&self.registry.shared_services);
        self.registry.insert_shared(&owner, key, service)?;
        self.scope.effect(move |_cx| {
            if let Some(shared_services) = shared_services.upgrade() {
                let removed = {
                    let mut entries = shared_services.write();
                    if entries
                        .get(&descriptor.type_id)
                        .is_some_and(|entry| entry.owner == owner)
                    {
                        entries.remove(&descriptor.type_id)
                    } else {
                        None
                    }
                };
                drop(removed);
            }
        });
        Ok(())
    }

    pub fn provide_foreground<T: 'static>(
        &mut self,
        key: &ForegroundServiceKey<T>,
        entity: Entity<T>,
    ) -> std::result::Result<(), KernelError> {
        let descriptor = key.descriptor();
        if !self.manifest.provides.contains(&descriptor) {
            return Err(KernelError::UndeclaredProvision {
                plugin_id: self.manifest.id.clone(),
                service_name: descriptor.name,
            });
        }
        let owner = self.manifest.id.clone();
        let foreground_state = Rc::downgrade(&self.registry.foreground_state);
        self.registry.insert_foreground(&owner, key, entity)?;
        self.scope.effect(move |_cx| {
            if let Some(foreground_state) = foreground_state.upgrade() {
                let removed = {
                    let mut state = foreground_state.borrow_mut();
                    let entries = &mut state.foreground_services;
                    if entries
                        .get(&descriptor.type_id)
                        .is_some_and(|entry| entry.owner == owner)
                    {
                        entries.remove(&descriptor.type_id)
                    } else {
                        None
                    }
                };
                drop(removed);
            }
        });
        Ok(())
    }

    pub fn shared<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: &SharedServiceKey<T>,
    ) -> std::result::Result<Arc<T>, KernelError> {
        self.ensure_declared_dependency(key.descriptor())?;
        self.registry.shared(key)
    }

    pub fn try_shared<T: ?Sized + Send + Sync + 'static>(
        &self,
        key: &SharedServiceKey<T>,
    ) -> std::result::Result<Option<Arc<T>>, KernelError> {
        self.ensure_declared_dependency(key.descriptor())?;
        Ok(self.registry.try_shared(key))
    }

    pub fn foreground<T: 'static>(
        &self,
        key: &ForegroundServiceKey<T>,
    ) -> std::result::Result<Entity<T>, KernelError> {
        self.ensure_declared_dependency(key.descriptor())?;
        self.registry.foreground(key)
    }

    pub fn try_foreground<T: 'static>(
        &self,
        key: &ForegroundServiceKey<T>,
    ) -> std::result::Result<Option<Entity<T>>, KernelError> {
        self.ensure_declared_dependency(key.descriptor())?;
        Ok(self.registry.try_foreground(key))
    }

    fn ensure_declared_dependency(
        &self,
        descriptor: ServiceDescriptor,
    ) -> std::result::Result<(), KernelError> {
        let is_declared = self.manifest.requires.contains(&descriptor)
            || self.manifest.optional_requires.contains(&descriptor)
            || self.manifest.provides.contains(&descriptor);
        if !is_declared {
            return Err(KernelError::UndeclaredDependency {
                plugin_id: self.manifest.id.clone(),
                service_name: descriptor.name,
            });
        }
        Ok(())
    }
}

/// Contract implemented by every plugin and bootstrap stage managed by [`PluginRegistry`].
pub trait Plugin: Send + Sync + 'static {
    fn manifest(&self) -> PluginManifest;
    fn activate(&self, plugin_context: &mut PluginContext<'_>, cx: &mut App) -> Result<()>;
}

type LegacyInitFn = Box<dyn FnOnce(&mut PluginContext<'_>, &mut App) -> Result<()> + Send>;

/// One-shot adapter for legacy `init(cx)` sequences wrapped into explicit DAG stages.
pub struct LegacyInitPlugin {
    manifest: PluginManifest,
    initializer: Mutex<Option<LegacyInitFn>>,
}

impl LegacyInitPlugin {
    pub fn new(
        manifest: PluginManifest,
        initializer: impl FnOnce(&mut PluginContext<'_>, &mut App) -> Result<()> + Send + 'static,
    ) -> Self {
        Self {
            manifest: manifest.with_reloadable(false),
            initializer: Mutex::new(Some(Box::new(initializer))),
        }
    }
}

impl Plugin for LegacyInitPlugin {
    fn manifest(&self) -> PluginManifest {
        self.manifest.clone()
    }

    fn activate(&self, plugin_context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
        let Some(initializer) = self.initializer.lock().take() else {
            return Err(KernelError::NotReloadable {
                plugin_id: self.manifest.id.clone(),
            }
            .into());
        };
        initializer(plugin_context, cx)
    }
}

/// Shared contract verifier asserting that activating, exercising, and deactivating a reloadable
/// plugin twice leaves [`PluginRegistry`] services and active state cleanly restored to baseline.
#[cfg(any(test, feature = "test-support"))]
pub fn verify_plugin_reversibility(
    registry: &PluginRegistry,
    plugin_id: &PluginId,
    exercise: impl Fn(&PluginRegistry, &mut App) -> Result<()>,
    cx: &mut App,
) -> Result<()> {
    let baseline_services = registry.active_service_names();
    let baseline_active = registry.active_plugins();

    for cycle in 0..2 {
        registry
            .activate_plugin(plugin_id, cx)
            .map_err(|error| anyhow::anyhow!("cycle {cycle} activate failed: {error}"))?;
        anyhow::ensure!(
            registry.is_active(plugin_id),
            "cycle {cycle}: plugin `{plugin_id}` not active after activation"
        );
        exercise(registry, cx)?;
        registry
            .deactivate_plugin(plugin_id, cx)
            .map_err(|error| anyhow::anyhow!("cycle {cycle} deactivate failed: {error}"))?;
        anyhow::ensure!(
            !registry.is_active(plugin_id),
            "cycle {cycle}: plugin `{plugin_id}` still active after deactivation"
        );
        anyhow::ensure!(
            registry.active_service_names() == baseline_services,
            "cycle {cycle}: leaked services after deactivating `{plugin_id}`"
        );
        anyhow::ensure!(
            registry.active_plugins() == baseline_active,
            "cycle {cycle}: active plugin list did not match baseline after deactivating `{plugin_id}`"
        );
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{AppContext as _, TestAppContext, WeakEntity};
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::time::Duration;

    trait TestGreeter: Send + Sync {
        fn greet(&self) -> &'static str;
    }

    struct FriendlyGreeter;

    impl TestGreeter for FriendlyGreeter {
        fn greet(&self) -> &'static str {
            "hello from trait service"
        }
    }

    struct TestModel {
        label: &'static str,
    }

    #[derive(Debug)]
    struct ServiceA;
    #[derive(Debug)]
    struct ServiceB;
    #[derive(Debug)]
    struct ServiceC;

    const KEY_A: SharedServiceKey<ServiceA> = SharedServiceKey::new("test.service_a");
    const KEY_B: SharedServiceKey<ServiceB> = SharedServiceKey::new("test.service_b");
    const KEY_C: SharedServiceKey<ServiceC> = SharedServiceKey::new("test.service_c");
    const KEY_GREETER: SharedServiceKey<dyn TestGreeter> = SharedServiceKey::new("test.greeter");
    const KEY_MODEL: ForegroundServiceKey<TestModel> = ForegroundServiceKey::new("test.model");

    struct ClosurePlugin {
        manifest: PluginManifest,
        on_activate: Box<dyn Fn(&mut PluginContext<'_>, &mut App) -> Result<()> + Send + Sync>,
    }

    impl ClosurePlugin {
        fn new(
            manifest: PluginManifest,
            on_activate: impl Fn(&mut PluginContext<'_>, &mut App) -> Result<()> + Send + Sync + 'static,
        ) -> Self {
            Self {
                manifest,
                on_activate: Box::new(on_activate),
            }
        }
    }

    impl Plugin for ClosurePlugin {
        fn manifest(&self) -> PluginManifest {
            self.manifest.clone()
        }

        fn activate(&self, plugin_context: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
            (self.on_activate)(plugin_context, cx)
        }
    }

    #[gpui::test]
    fn test_deterministic_topological_order_and_optional_dependencies(cx: &mut TestAppContext) {
        let build_plugins = |order: &[&str]| {
            let log = Arc::new(Mutex::new(Vec::<PluginId>::new()));
            let registry = PluginRegistry::new();

            for &name in order {
                let log_clone = log.clone();
                match name {
                    "a" => registry
                        .register(ClosurePlugin::new(
                            PluginManifest::new("plugin.a".into(), "A".into())
                                .provides_shared(&KEY_A),
                            move |plugin_context, _| {
                                plugin_context.provide_shared(&KEY_A, Arc::new(ServiceA))?;
                                log_clone.lock().push("plugin.a".into());
                                Ok(())
                            },
                        ))
                        .unwrap(),
                    "b" => registry
                        .register(ClosurePlugin::new(
                            PluginManifest::new("plugin.b".into(), "B".into())
                                .requires_shared(&KEY_A)
                                .provides_shared(&KEY_B),
                            move |plugin_context, _| {
                                let _a = plugin_context.shared(&KEY_A)?;
                                plugin_context.provide_shared(&KEY_B, Arc::new(ServiceB))?;
                                log_clone.lock().push("plugin.b".into());
                                Ok(())
                            },
                        ))
                        .unwrap(),
                    "c" => registry
                        .register(ClosurePlugin::new(
                            PluginManifest::new("plugin.c".into(), "C".into())
                                .requires_shared(&KEY_B)
                                .optional_shared(&KEY_GREETER),
                            move |plugin_context, _| {
                                let _b = plugin_context.shared(&KEY_B)?;
                                assert!(plugin_context.try_shared(&KEY_GREETER)?.is_none());
                                log_clone.lock().push("plugin.c".into());
                                Ok(())
                            },
                        ))
                        .unwrap(),
                    _ => unreachable!(),
                }
            }
            (registry, log)
        };

        let expected: Vec<PluginId> = vec!["plugin.a".into(), "plugin.b".into(), "plugin.c".into()];
        for permutation in [
            &["a", "b", "c"][..],
            &["c", "b", "a"][..],
            &["b", "c", "a"][..],
        ] {
            let (registry, log) = build_plugins(permutation);
            let activated = cx.update(|cx| registry.activate_all(cx)).unwrap();
            assert_eq!(activated, expected);
            assert_eq!(*log.lock(), expected);
        }
    }

    #[gpui::test]
    fn test_missing_dependency_error(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.consumer".into(), "Consumer".into())
                    .requires_shared(&KEY_A),
                |_, _| Ok(()),
            ))
            .unwrap();

        let error = cx.update(|cx| registry.activate_all(cx)).unwrap_err();
        assert_eq!(
            error,
            KernelError::MissingDependency {
                plugin_id: "plugin.consumer".into(),
                service_name: "test.service_a",
            }
        );
    }

    #[gpui::test]
    fn test_cycle_detection_reports_exact_cycle(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.a".into(), "A".into())
                    .provides_shared(&KEY_A)
                    .requires_shared(&KEY_C),
                |_, _| Ok(()),
            ))
            .unwrap();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.b".into(), "B".into())
                    .provides_shared(&KEY_B)
                    .requires_shared(&KEY_A),
                |_, _| Ok(()),
            ))
            .unwrap();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.c".into(), "C".into())
                    .provides_shared(&KEY_C)
                    .requires_shared(&KEY_B),
                |_, _| Ok(()),
            ))
            .unwrap();

        let error = cx.update(|cx| registry.activate_all(cx)).unwrap_err();
        match error {
            KernelError::CycleDetected { cycle_path } => {
                assert_eq!(cycle_path.first(), cycle_path.last());
                assert_eq!(cycle_path.len(), 4);
                assert!(cycle_path.contains(&PluginId::from("plugin.a")));
                assert!(cycle_path.contains(&PluginId::from("plugin.b")));
                assert!(cycle_path.contains(&PluginId::from("plugin.c")));
            }
            other => panic!("expected CycleDetected, got {other:?}"),
        }
    }

    #[gpui::test]
    fn test_undeclared_provision_and_dependency_rejected(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.bad_provide".into(), "Bad Provide".into()),
                |plugin_context, _| {
                    let error = plugin_context
                        .provide_shared(&KEY_A, Arc::new(ServiceA))
                        .unwrap_err();
                    assert_eq!(
                        error,
                        KernelError::UndeclaredProvision {
                            plugin_id: "plugin.bad_provide".into(),
                            service_name: "test.service_a",
                        }
                    );
                    Ok(())
                },
            ))
            .unwrap();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.bad_read".into(), "Bad Read".into()),
                |plugin_context, _| {
                    let error = plugin_context.shared(&KEY_A).unwrap_err();
                    assert_eq!(
                        error,
                        KernelError::UndeclaredDependency {
                            plugin_id: "plugin.bad_read".into(),
                            service_name: "test.service_a",
                        }
                    );
                    Ok(())
                },
            ))
            .unwrap();

        cx.update(|cx| registry.activate_all(cx)).unwrap();
    }

    #[gpui::test]
    fn test_effect_scope_lifo_subscription_and_task_cancellation(cx: &mut TestAppContext) {
        struct PingGlobal;
        impl Global for PingGlobal {}

        cx.update(|cx| cx.set_global(PingGlobal));
        let registry = cx.update(|cx| init(cx));
        let disposal_order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let observer_hits = Arc::new(AtomicUsize::new(0));
        let timer_completed = Arc::new(AtomicBool::new(false));

        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.effects".into(), "Effects".into()),
                {
                    let disposal_order = disposal_order.clone();
                    let observer_hits = observer_hits.clone();
                    let timer_completed = timer_completed.clone();
                    move |plugin_context, cx| {
                        let first_order = disposal_order.clone();
                        plugin_context.effects().effect(move |_| {
                            first_order.lock().push("first");
                        });

                        let hits = observer_hits.clone();
                        let subscription = cx.observe_global::<PingGlobal>(move |_| {
                            hits.fetch_add(1, Ordering::SeqCst);
                        });
                        plugin_context.effects().retain_subscription(subscription);

                        let completed = timer_completed.clone();
                        let task = cx.spawn(async move |cx| {
                            cx.background_executor()
                                .timer(Duration::from_millis(50))
                                .await;
                            completed.store(true, Ordering::SeqCst);
                        });
                        plugin_context.effects().retain_task(task);

                        let second_order = disposal_order.clone();
                        plugin_context.effects().effect(move |_| {
                            second_order.lock().push("second");
                        });
                        Ok(())
                    }
                },
            ))
            .unwrap();

        cx.update(|cx| registry.activate_all(cx)).unwrap();
        cx.update(|cx| cx.set_global(PingGlobal));
        assert_eq!(observer_hits.load(Ordering::SeqCst), 1);

        cx.update(|cx| registry.deactivate_plugin(&"plugin.effects".into(), cx))
            .unwrap();
        assert_eq!(*disposal_order.lock(), vec!["second", "first"]);

        cx.update(|cx| cx.set_global(PingGlobal));
        assert_eq!(observer_hits.load(Ordering::SeqCst), 1);

        cx.executor().advance_clock(Duration::from_millis(100));
        cx.run_until_parked();
        assert!(!timer_completed.load(Ordering::SeqCst));
    }

    #[gpui::test]
    fn test_activation_failure_rolls_back_partial_effects_and_services(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        let rolled_back = Arc::new(AtomicBool::new(false));

        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.failing".into(), "Failing".into())
                    .provides_shared(&KEY_A),
                {
                    let rolled_back = rolled_back.clone();
                    move |plugin_context, _| {
                        plugin_context.provide_shared(&KEY_A, Arc::new(ServiceA))?;
                        let rolled_back = rolled_back.clone();
                        plugin_context.effects().effect(move |_| {
                            rolled_back.store(true, Ordering::SeqCst);
                        });
                        anyhow::bail!("simulated startup failure");
                    }
                },
            ))
            .unwrap();

        let error = cx.update(|cx| registry.activate_all(cx)).unwrap_err();
        assert!(matches!(error, KernelError::ActivationFailed { .. }));
        assert!(rolled_back.load(Ordering::SeqCst));
        assert!(registry.try_shared(&KEY_A).is_none());
        assert!(!registry.is_active(&"plugin.failing".into()));
    }

    #[gpui::test]
    fn failed_batch_undoes_new_dependencies_in_reverse_order(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        let cleanup_order = Arc::new(Mutex::new(Vec::new()));
        let existing = PluginId::from("plugin.existing");
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new(existing.clone(), "Existing".into()).provides_shared(&KEY_A),
                |context, _| Ok(context.provide_shared(&KEY_A, Arc::new(ServiceA))?),
            ))
            .unwrap();
        cx.update(|cx| registry.activate_plugin(&existing, cx))
            .unwrap();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.dependency".into(), "Dependency".into())
                    .requires_shared(&KEY_A)
                    .provides_shared(&KEY_B),
                {
                    let cleanup_order = cleanup_order.clone();
                    move |context, _| {
                        context.provide_shared(&KEY_B, Arc::new(ServiceB))?;
                        let cleanup_order = cleanup_order.clone();
                        context
                            .effects()
                            .effect(move |_| cleanup_order.lock().push("dependency"));
                        Ok(())
                    }
                },
            ))
            .unwrap();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.middle".into(), "Middle".into())
                    .requires_shared(&KEY_B)
                    .provides_shared(&KEY_C),
                {
                    let cleanup_order = cleanup_order.clone();
                    move |context, _| {
                        context.provide_shared(&KEY_C, Arc::new(ServiceC))?;
                        let cleanup_order = cleanup_order.clone();
                        context
                            .effects()
                            .effect(move |_| cleanup_order.lock().push("middle"));
                        Ok(())
                    }
                },
            ))
            .unwrap();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.failing".into(), "Failing".into())
                    .requires_shared(&KEY_C),
                |_, _| anyhow::bail!("activation failure"),
            ))
            .unwrap();

        let result = cx.update(|cx| registry.activate_plugin(&"plugin.failing".into(), cx));
        assert!(matches!(result, Err(KernelError::ActivationFailed { .. })));
        assert_eq!(*cleanup_order.lock(), ["middle", "dependency"]);
        assert_eq!(registry.active_plugins(), [existing]);
        assert!(registry.try_shared(&KEY_A).is_some());
        assert!(registry.try_shared(&KEY_B).is_none());
        assert!(registry.try_shared(&KEY_C).is_none());
    }

    #[gpui::test]
    fn failed_batch_keeps_a_completed_one_shot_and_its_services(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        let dependency = PluginId::from("plugin.dependency");
        let legacy = PluginId::from("plugin.legacy");
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new(dependency.clone(), "Dependency".into())
                    .provides_shared(&KEY_A),
                |context, _| Ok(context.provide_shared(&KEY_A, Arc::new(ServiceA))?),
            ))
            .unwrap();
        registry
            .register(LegacyInitPlugin::new(
                PluginManifest::new(legacy.clone(), "Legacy".into())
                    .requires_shared(&KEY_A)
                    .provides_shared(&KEY_B),
                |context, _| Ok(context.provide_shared(&KEY_B, Arc::new(ServiceB))?),
            ))
            .unwrap();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.scoped".into(), "Scoped".into())
                    .requires_shared(&KEY_B)
                    .provides_shared(&KEY_C),
                |context, _| Ok(context.provide_shared(&KEY_C, Arc::new(ServiceC))?),
            ))
            .unwrap();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.failing".into(), "Failing".into())
                    .requires_shared(&KEY_C),
                |_, _| anyhow::bail!("activation failure"),
            ))
            .unwrap();

        let result = cx.update(|cx| registry.activate_all(cx));
        assert!(matches!(result, Err(KernelError::ActivationFailed { .. })));
        assert_eq!(registry.active_plugins(), [dependency, legacy]);
        assert!(registry.try_shared(&KEY_A).is_some());
        assert!(registry.try_shared(&KEY_B).is_some());
        assert!(registry.try_shared(&KEY_C).is_none());
    }

    #[gpui::test]
    fn test_cascading_reverse_topological_deactivation(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        let teardown_order = Arc::new(Mutex::new(Vec::<&'static str>::new()));

        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.a".into(), "A".into()).provides_shared(&KEY_A),
                {
                    let teardown_order = teardown_order.clone();
                    move |plugin_context, _| {
                        plugin_context.provide_shared(&KEY_A, Arc::new(ServiceA))?;
                        let teardown_order = teardown_order.clone();
                        plugin_context
                            .effects()
                            .effect(move |_| teardown_order.lock().push("a"));
                        Ok(())
                    }
                },
            ))
            .unwrap();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.b".into(), "B".into())
                    .requires_shared(&KEY_A)
                    .provides_shared(&KEY_B),
                {
                    let teardown_order = teardown_order.clone();
                    move |plugin_context, _| {
                        plugin_context.provide_shared(&KEY_B, Arc::new(ServiceB))?;
                        let teardown_order = teardown_order.clone();
                        plugin_context
                            .effects()
                            .effect(move |_| teardown_order.lock().push("b"));
                        Ok(())
                    }
                },
            ))
            .unwrap();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.c".into(), "C".into()).requires_shared(&KEY_B),
                {
                    let teardown_order = teardown_order.clone();
                    move |plugin_context, _| {
                        let teardown_order = teardown_order.clone();
                        plugin_context
                            .effects()
                            .effect(move |_| teardown_order.lock().push("c"));
                        Ok(())
                    }
                },
            ))
            .unwrap();

        cx.update(|cx| registry.activate_all(cx)).unwrap();
        let deactivated = cx
            .update(|cx| registry.deactivate_plugin(&"plugin.a".into(), cx))
            .unwrap();
        assert_eq!(
            deactivated,
            vec![
                PluginId::from("plugin.c"),
                PluginId::from("plugin.b"),
                PluginId::from("plugin.a"),
            ]
        );
        assert_eq!(*teardown_order.lock(), vec!["c", "b", "a"]);
        assert!(registry.active_plugins().is_empty());
    }

    #[gpui::test]
    async fn test_before_deactivate_guard_veto_and_approval(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        let allow_unload = Arc::new(AtomicBool::new(false));

        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.guarded".into(), "Guarded".into()),
                {
                    let allow_unload = allow_unload.clone();
                    move |plugin_context, _| {
                        let allow_unload = allow_unload.clone();
                        plugin_context.effects().on_before_deactivate(move |cx| {
                            let allow = allow_unload.load(Ordering::SeqCst);
                            cx.spawn(async move |_| Ok(allow))
                        });
                        Ok(())
                    }
                },
            ))
            .unwrap();

        cx.update(|cx| registry.activate_all(cx)).unwrap();

        let veto_task =
            cx.update(|cx| registry.request_deactivate_plugin(&"plugin.guarded".into(), cx));
        cx.run_until_parked();
        assert_eq!(
            veto_task.await.unwrap_err(),
            KernelError::DeactivationVetoed {
                plugin_id: "plugin.guarded".into(),
            }
        );
        assert!(registry.is_active(&"plugin.guarded".into()));

        allow_unload.store(true, Ordering::SeqCst);
        let approve_task =
            cx.update(|cx| registry.request_deactivate_plugin(&"plugin.guarded".into(), cx));
        cx.run_until_parked();
        assert_eq!(
            approve_task.await.unwrap(),
            vec![PluginId::from("plugin.guarded")]
        );
        assert!(!registry.is_active(&"plugin.guarded".into()));
    }

    #[gpui::test]
    async fn a_pending_disable_cannot_override_a_new_enable(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        let plugin_id = PluginId::from("plugin.guarded");
        let guard_started = Arc::new(AtomicBool::new(false));
        let guard_delay = Duration::from_millis(50);
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new(plugin_id.clone(), "Guarded".into()),
                {
                    let guard_started = guard_started.clone();
                    move |context, _| {
                        let guard_started = guard_started.clone();
                        context.effects().on_before_deactivate(move |cx| {
                            guard_started.store(true, Ordering::SeqCst);
                            cx.spawn(async move |cx| {
                                cx.background_executor().timer(guard_delay).await;
                                Ok(true)
                            })
                        });
                        Ok(())
                    }
                },
            ))
            .unwrap();
        cx.update(|cx| registry.activate_plugin(&plugin_id, cx))
            .unwrap();

        let disable = cx.update(|cx| registry.request_deactivate_plugin(&plugin_id, cx));
        cx.run_until_parked();
        assert!(guard_started.load(Ordering::SeqCst));
        assert!(
            cx.update(|cx| registry.activate_plugin(&plugin_id, cx))
                .unwrap()
                .is_empty()
        );
        cx.executor().advance_clock(guard_delay);
        cx.run_until_parked();

        assert_eq!(
            disable.await.unwrap_err(),
            KernelError::DeactivationSuperseded {
                plugin_id: plugin_id.clone(),
            }
        );
        assert!(registry.is_active(&plugin_id));
    }

    #[gpui::test]
    async fn a_changed_cascade_does_not_use_an_old_approval(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        let plugin_id = PluginId::from("plugin.guarded");
        let dependent_id = PluginId::from("plugin.dependent");
        let guard_delay = Duration::from_millis(50);
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new(plugin_id.clone(), "Guarded".into()).provides_shared(&KEY_A),
                move |context, _| {
                    context.provide_shared(&KEY_A, Arc::new(ServiceA))?;
                    context.effects().on_before_deactivate(move |cx| {
                        cx.spawn(async move |cx| {
                            cx.background_executor().timer(guard_delay).await;
                            Ok(true)
                        })
                    });
                    Ok(())
                },
            ))
            .unwrap();
        registry
            .register(ClosurePlugin::new(
                PluginManifest::new(dependent_id.clone(), "Dependent".into())
                    .requires_shared(&KEY_A),
                |context, _| {
                    context
                        .effects()
                        .on_before_deactivate(|_| Task::ready(Ok(false)));
                    Ok(())
                },
            ))
            .unwrap();
        cx.update(|cx| registry.activate_plugin(&plugin_id, cx))
            .unwrap();

        let disable = cx.update(|cx| registry.request_deactivate_plugin(&plugin_id, cx));
        cx.run_until_parked();
        cx.update(|cx| registry.activate_plugin(&dependent_id, cx))
            .unwrap();
        cx.executor().advance_clock(guard_delay);
        cx.run_until_parked();

        assert_eq!(
            disable.await.unwrap_err(),
            KernelError::DeactivationSuperseded {
                plugin_id: plugin_id.clone(),
            }
        );
        assert!(registry.is_active(&plugin_id));
        assert!(registry.is_active(&dependent_id));
    }

    #[gpui::test]
    fn test_trait_object_foreground_service_and_reversibility(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        let weak_model: Arc<Mutex<Option<WeakEntity<TestModel>>>> = Arc::new(Mutex::new(None));

        registry
            .register(ClosurePlugin::new(
                PluginManifest::new("plugin.reversible".into(), "Reversible".into())
                    .provides_shared(&KEY_GREETER)
                    .provides_foreground(&KEY_MODEL),
                {
                    let weak_model = weak_model.clone();
                    move |plugin_context, cx| {
                        plugin_context.provide_shared(&KEY_GREETER, Arc::new(FriendlyGreeter))?;
                        let entity = cx.new(|_| TestModel { label: "active" });
                        *weak_model.lock() = Some(entity.downgrade());
                        plugin_context.provide_foreground(&KEY_MODEL, entity)?;
                        Ok(())
                    }
                },
            ))
            .unwrap();

        cx.update(|cx| {
            verify_plugin_reversibility(
                &registry,
                &"plugin.reversible".into(),
                |registry, cx| {
                    let greeter = registry.shared(&KEY_GREETER)?;
                    assert_eq!(greeter.greet(), "hello from trait service");
                    let model = registry.foreground(&KEY_MODEL)?;
                    assert_eq!(model.read(cx).label, "active");
                    Ok(())
                },
                cx,
            )
            .unwrap();
        });

        cx.run_until_parked();
        let weak = weak_model.lock().take().unwrap();
        weak.assert_released();
    }

    #[gpui::test]
    fn test_legacy_init_plugin_is_not_reloadable(cx: &mut TestAppContext) {
        let registry = PluginRegistry::new();
        registry
            .register(LegacyInitPlugin::new(
                PluginManifest::new("plugin.legacy".into(), "Legacy".into())
                    .provides_shared(&KEY_A),
                |plugin_context, _| {
                    plugin_context.provide_shared(&KEY_A, Arc::new(ServiceA))?;
                    Ok(())
                },
            ))
            .unwrap();

        cx.update(|cx| registry.activate_all(cx)).unwrap();
        assert!(registry.shared(&KEY_A).is_ok());

        cx.update(|cx| registry.deactivate_plugin(&"plugin.legacy".into(), cx))
            .unwrap();
        let error = cx
            .update(|cx| registry.activate_plugin(&"plugin.legacy".into(), cx))
            .unwrap_err();
        assert_eq!(
            error,
            KernelError::NotReloadable {
                plugin_id: "plugin.legacy".into(),
            }
        );
    }
}
