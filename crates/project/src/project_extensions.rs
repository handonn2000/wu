use std::any::{TypeId, type_name};

use anyhow::{Result, bail};
use collections::TypeIdHashMap;
use gpui::{AnyEntity, Entity};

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

    /// Returns a store that every project of this kind is created with.
    pub(crate) fn required<T: 'static>(&self) -> Entity<T> {
        match self.get::<T>() {
            Some(entity) => entity,
            None => panic!(
                "{} is attached when the project is created and never detached",
                type_name::<T>()
            ),
        }
    }

    pub fn entities(&self) -> impl Iterator<Item = &AnyEntity> {
        self.entities.values()
    }
}
