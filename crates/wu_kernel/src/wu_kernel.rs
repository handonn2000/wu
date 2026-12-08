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

use std::{any::TypeId, fmt, marker::PhantomData, sync::Arc};

use anyhow::Result;
use gpui::{App, Entity, SharedString};
use parking_lot::Mutex;

mod effect_scope;
mod plugin_registry;
mod runtime_profile;

pub use effect_scope::EffectScope;
pub use plugin_registry::{PluginContext, PluginRegistry, PluginSummary, init};
pub use runtime_profile::{RuntimeProfile, includes_feature, runtime_profile, set_runtime_profile};

/// Unique identifier for a plugin (for example, `"wu.git_ui"`).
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
    #[error(
        "plugin `{plugin_id}` cannot be deactivated because `{blocking_plugin}` would be deactivated with it and is not reloadable"
    )]
    DeactivationBlocked {
        plugin_id: PluginId,
        blocking_plugin: PluginId,
    },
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
mod tests;
