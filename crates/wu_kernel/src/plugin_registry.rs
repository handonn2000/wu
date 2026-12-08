use std::{
    any::{Any, TypeId},
    cell::RefCell,
    rc::Rc,
    sync::Arc,
};

use collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use gpui::{App, Entity, Global, SharedString, Task};
use parking_lot::RwLock;

use crate::{
    ForegroundServiceKey, KernelError, Plugin, PluginId, PluginManifest, ServiceDescriptor,
    SharedServiceKey,
    effect_scope::{BeforeDeactivateGuard, EffectScope},
};

struct DeactivationSnapshot {
    plugin_id: PluginId,
    transition_revision: u64,
    guards: Vec<BeforeDeactivateGuard>,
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
    /// unwinding each [`EffectScope`] in reverse topological order. Fails with
    /// [`KernelError::DeactivationBlocked`], changing nothing, when any of them is not reloadable.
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

        let order: Vec<PluginId> = state
            .activation_sequence
            .iter()
            .rev()
            .filter(|active_id| affected.contains(*active_id))
            .cloned()
            .collect();
        // A non-reloadable plugin's side effects live outside its `EffectScope`, so disposing it
        // would leave them behind with no way to start the plugin again.
        if let Some(blocking_plugin) = order.iter().find(|plugin_id| {
            state
                .plugins
                .get(*plugin_id)
                .is_some_and(|registered| !registered.manifest.reloadable)
        }) {
            return Err(KernelError::DeactivationBlocked {
                plugin_id: root_id.clone(),
                blocking_plugin: blocking_plugin.clone(),
            });
        }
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
