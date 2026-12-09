use std::{
    any::{TypeId, type_name},
    rc::Rc,
    sync::Arc,
};

use anyhow::{Result, bail};
use collections::TypeIdHashMap;
use fs::Fs;
use gpui::{AnyEntity, App, Context, Entity, Global};
use http_client::HttpClient;
use node_runtime::NodeRuntime;
use remote::RemoteClient;
use rpc::AnyProtoClient;

use crate::{
    Project, ProjectEnvironment, buffer_store::BufferStore, toolchain_store::ToolchainStore,
    worktree_store::WorktreeStore,
};

/// The domain stores a project carries besides its core ones, at most one of each type.
///
/// Stores are attached when the project is created and never detached, so that a store that is
/// present once stays present for the project's whole life, and dropping the project releases
/// every store with it.
#[derive(Default)]
pub struct ProjectExtensions {
    entities: TypeIdHashMap<AnyEntity>,
}

impl ProjectExtensions {
    /// Adds a store while the project is being built, replacing any store of the same type.
    pub fn with<T: 'static>(mut self, entity: Entity<T>) -> Self {
        self.entities.insert(TypeId::of::<T>(), entity.into_any());
        self
    }

    pub fn with_optional<T: 'static>(self, entity: Option<Entity<T>>) -> Self {
        match entity {
            Some(entity) => self.with(entity),
            None => self,
        }
    }

    /// Attaches a store of a type the project doesn't carry yet.
    pub fn attach<T: 'static>(&mut self, entity: Entity<T>) -> Result<()> {
        let type_id = TypeId::of::<T>();
        if self.entities.contains_key(&type_id) {
            bail!("the project already has a {}", type_name::<T>());
        }
        self.entities.insert(type_id, entity.into_any());
        Ok(())
    }

    pub fn get<T: 'static>(&self) -> Option<Entity<T>> {
        self.entities
            .get(&TypeId::of::<T>())?
            .clone()
            .downcast::<T>()
            .ok()
    }

    pub fn entities(&self) -> impl Iterator<Item = &AnyEntity> {
        self.entities.values()
    }
}

/// The core stores and services of a project being created, which a [`ProjectStoreFactory`]
/// builds its own stores from.
pub struct ProjectStoreInputs {
    pub worktree_store: Entity<WorktreeStore>,
    pub buffer_store: Entity<BufferStore>,
    pub toolchain_store: Entity<ToolchainStore>,
    pub environment: Entity<ProjectEnvironment>,
    pub fs: Arc<dyn Fs>,
    pub node: NodeRuntime,
    pub http_client: Arc<dyn HttpClient>,
    /// Set when the project mirrors one on a remote server.
    pub remote: Option<RemoteProjectInputs>,
}

pub struct RemoteProjectInputs {
    pub client: Entity<RemoteClient>,
    pub proto: AnyProtoClient,
    pub project_id: u64,
}

/// Attaches a feature's stores to every project when the project is created, so that `project`
/// doesn't depend on the features that keep per-project state.
pub trait ProjectStoreFactory: 'static {
    fn attach(
        &self,
        inputs: &ProjectStoreInputs,
        extensions: &mut ProjectExtensions,
        cx: &mut Context<Project>,
    );
}

#[derive(Default)]
struct ProjectStoreFactories(Vec<Rc<dyn ProjectStoreFactory>>);

impl Global for ProjectStoreFactories {}

/// Registers a factory for projects created from now on. Projects that already exist keep the
/// stores they were created with.
pub fn register_project_store_factory(factory: impl ProjectStoreFactory, cx: &mut App) {
    cx.default_global::<ProjectStoreFactories>()
        .0
        .push(Rc::new(factory));
}

pub(crate) fn attach_project_stores(
    inputs: &ProjectStoreInputs,
    cx: &mut Context<Project>,
) -> ProjectExtensions {
    let factories = cx
        .try_global::<ProjectStoreFactories>()
        .map(|factories| factories.0.clone())
        .unwrap_or_default();
    let mut extensions = ProjectExtensions::default();
    for factory in factories {
        factory.attach(inputs, &mut extensions, cx);
    }
    extensions
}
