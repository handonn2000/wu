use std::{any::Any, borrow::Cow, collections::BTreeMap, fmt};

use schemars::{JsonSchema, Schema, SchemaGenerator, json_schema};
use serde::{Serialize, Serializer, de::DeserializeOwned, ser::SerializeMap as _};

use crate::merge_from::MergeFrom;

/// A top-level settings key whose content type is owned by the crate that reads it, instead of
/// by `settings_content`.
///
/// Implement it with [`settings_namespace!`](crate::settings_namespace), which also declares the
/// key so that settings files can be parsed into it.
pub trait SettingsNamespace:
    'static
    + Clone
    + Default
    + fmt::Debug
    + PartialEq
    + Send
    + Sync
    + Serialize
    + DeserializeOwned
    + JsonSchema
    + MergeFrom
{
    /// The top-level key in settings files.
    const KEY: &'static str;
}

/// Declares a [`SettingsNamespace`].
///
/// Namespaces are declared when the program is linked rather than when a plugin starts, because
/// settings files are parsed before any plugin runs and a key that is unknown at parse time
/// would be dropped. A plugin that is linked but turned off therefore keeps its settings, with
/// no parse errors, and the JSON schema keeps describing them.
///
/// ```ignore
/// settings::settings_namespace!(GitPanelSettingsContent, "git_panel");
/// settings::settings_namespace!(FileFinderSettingsContent, "file_finder", "Settings related to the file finder.");
/// ```
#[macro_export]
macro_rules! settings_namespace {
    ($type:ty, $key:literal $(,)?) => {
        $crate::settings_namespace!(@declare $type, $key, None);
    };
    ($type:ty, $key:literal, $description:literal $(,)?) => {
        $crate::settings_namespace!(@declare $type, $key, Some($description));
    };
    (@declare $type:ty, $key:literal, $description:expr) => {
        impl $crate::SettingsNamespace for $type {
            const KEY: &'static str = $key;
        }

        $crate::__private_inventory::submit! {
            $crate::SettingsNamespaceDescriptor::of::<$type>($description)
        }
    };
}

#[doc(hidden)]
pub use inventory as __private_inventory;

#[doc(hidden)]
pub struct SettingsNamespaceDescriptor {
    key: &'static str,
    description: Option<&'static str>,
    type_name: fn() -> &'static str,
    deserialize: fn(&serde_json::Value) -> Result<Box<dyn AnySettingsNamespace>, serde_json::Error>,
    json_schema: fn(&mut SchemaGenerator) -> Schema,
}

inventory::collect!(SettingsNamespaceDescriptor);

impl SettingsNamespaceDescriptor {
    pub const fn of<T: SettingsNamespace>(description: Option<&'static str>) -> Self {
        Self {
            key: T::KEY,
            description,
            type_name: std::any::type_name::<T>,
            deserialize: deserialize_namespace::<T>,
            json_schema: generator_subschema::<Option<T>>,
        }
    }

    pub fn key(&self) -> &'static str {
        self.key
    }
}

fn deserialize_namespace<T: SettingsNamespace>(
    value: &serde_json::Value,
) -> Result<Box<dyn AnySettingsNamespace>, serde_json::Error> {
    Ok(Box::new(T::deserialize(value)?))
}

fn generator_subschema<T: JsonSchema>(generator: &mut SchemaGenerator) -> Schema {
    generator.subschema_for::<T>()
}

fn descriptors() -> impl Iterator<Item = &'static SettingsNamespaceDescriptor> {
    inventory::iter::<SettingsNamespaceDescriptor>.into_iter()
}

fn descriptor_for_key(key: &str) -> Option<&'static SettingsNamespaceDescriptor> {
    descriptors().find(|descriptor| descriptor.key == key)
}

/// The keys of every settings namespace linked into this program, sorted.
pub fn settings_namespace_keys() -> Vec<&'static str> {
    let mut keys = descriptors()
        .map(|descriptor| descriptor.key)
        .collect::<Vec<_>>();
    keys.sort_unstable();
    keys
}

/// Checks that no two linked namespaces claim the same key, and that no namespace reuses a key
/// that `settings_content` parses itself.
pub fn validate_settings_namespaces(reserved_keys: &[&str]) -> anyhow::Result<()> {
    let mut owners = BTreeMap::<&str, &str>::new();
    for descriptor in descriptors() {
        let type_name = (descriptor.type_name)();
        if reserved_keys.contains(&descriptor.key) {
            anyhow::bail!(
                "settings namespace `{}` ({type_name}) reuses a key that settings_content already parses",
                descriptor.key
            );
        }
        if let Some(previous) = owners.insert(descriptor.key, type_name) {
            anyhow::bail!(
                "settings namespace `{}` is declared by both {previous} and {type_name}",
                descriptor.key
            );
        }
    }
    Ok(())
}

#[doc(hidden)]
pub trait AnySettingsNamespace: Any + Send + Sync + fmt::Debug {
    fn clone_box(&self) -> Box<dyn AnySettingsNamespace>;
    fn merge_from_any(&mut self, other: &dyn AnySettingsNamespace) -> bool;
    fn eq_any(&self, other: &dyn AnySettingsNamespace) -> bool;
    fn to_json(&self) -> Result<serde_json::Value, serde_json::Error>;
    fn as_any(&self) -> &dyn Any;
    fn as_any_mut(&mut self) -> &mut dyn Any;
}

impl<T: SettingsNamespace> AnySettingsNamespace for T {
    fn clone_box(&self) -> Box<dyn AnySettingsNamespace> {
        Box::new(self.clone())
    }

    fn merge_from_any(&mut self, other: &dyn AnySettingsNamespace) -> bool {
        match other.as_any().downcast_ref::<T>() {
            Some(other) => {
                self.merge_from(other);
                true
            }
            None => false,
        }
    }

    fn eq_any(&self, other: &dyn AnySettingsNamespace) -> bool {
        other.as_any().downcast_ref::<T>() == Some(self)
    }

    fn to_json(&self) -> Result<serde_json::Value, serde_json::Error> {
        serde_json::to_value(self)
    }

    fn as_any(&self) -> &dyn Any {
        self
    }

    fn as_any_mut(&mut self) -> &mut dyn Any {
        self
    }
}

#[derive(Debug)]
enum NamespaceValue {
    Typed(Box<dyn AnySettingsNamespace>),
    /// Content for a key that no linked crate declares. It only arises from
    /// [`SettingsNamespaces::merge_json`], since parsing drops keys nobody declares.
    Raw(serde_json::Value),
}

impl NamespaceValue {
    fn to_json(&self) -> Result<serde_json::Value, serde_json::Error> {
        match self {
            NamespaceValue::Typed(value) => value.to_json(),
            NamespaceValue::Raw(value) => Ok(value.clone()),
        }
    }
}

impl Clone for NamespaceValue {
    fn clone(&self) -> Self {
        match self {
            NamespaceValue::Typed(value) => NamespaceValue::Typed(value.clone_box()),
            NamespaceValue::Raw(value) => NamespaceValue::Raw(value.clone()),
        }
    }
}

impl PartialEq for NamespaceValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (NamespaceValue::Typed(this), NamespaceValue::Typed(other)) => {
                this.eq_any(other.as_ref())
            }
            (NamespaceValue::Raw(this), NamespaceValue::Raw(other)) => this == other,
            _ => match (self.to_json(), other.to_json()) {
                (Ok(this), Ok(other)) => this == other,
                _ => false,
            },
        }
    }
}

/// The plugin-owned settings namespaces present in one settings file, or in the result of
/// merging several. See [`SettingsNamespace`].
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SettingsNamespaces {
    values: BTreeMap<Cow<'static, str>, NamespaceValue>,
}

impl SettingsNamespaces {
    pub fn get<T: SettingsNamespace>(&self) -> Option<&T> {
        match self.values.get(T::KEY)? {
            NamespaceValue::Typed(value) => value.as_any().downcast_ref::<T>(),
            NamespaceValue::Raw(_) => None,
        }
    }

    /// Returns the namespace's content, inserting the default content if the namespace is absent.
    pub fn get_or_insert_default<T: SettingsNamespace>(&mut self) -> &mut T {
        let is_typed = matches!(
            self.values.get(T::KEY),
            Some(NamespaceValue::Typed(value)) if value.as_any().is::<T>()
        );
        if !is_typed {
            let content = match self.values.get(T::KEY) {
                Some(existing) => existing
                    .to_json()
                    .and_then(|content| T::deserialize(&content))
                    .unwrap_or_else(|error| {
                        log::error!("dropping invalid `{}` settings: {error}", T::KEY);
                        T::default()
                    }),
                None => T::default(),
            };
            self.values.insert(
                Cow::Borrowed(T::KEY),
                NamespaceValue::Typed(Box::new(content)),
            );
        }
        match self.values.get_mut(T::KEY) {
            Some(NamespaceValue::Typed(value)) => match value.as_any_mut().downcast_mut::<T>() {
                Some(content) => content,
                None => unreachable!("`{}` was just stored with this content type", T::KEY),
            },
            _ => unreachable!("`{}` was just stored with this content type", T::KEY),
        }
    }

    pub fn set<T: SettingsNamespace>(&mut self, value: Option<T>) {
        match value {
            Some(value) => {
                self.values.insert(
                    Cow::Borrowed(T::KEY),
                    NamespaceValue::Typed(Box::new(value)),
                );
            }
            None => {
                self.values.remove(T::KEY);
            }
        }
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.values.contains_key(key)
    }

    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.values.keys().map(|key| key.as_ref())
    }

    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    /// Merges JSON content into a namespace, for code that writes a namespace without being able
    /// to name its type.
    pub fn merge_json(
        &mut self,
        key: &str,
        content: serde_json::Value,
    ) -> Result<(), serde_json::Error> {
        let incoming = match descriptor_for_key(key) {
            Some(descriptor) => NamespaceValue::Typed((descriptor.deserialize)(&content)?),
            None => NamespaceValue::Raw(content),
        };
        let key = match descriptor_for_key(key) {
            Some(descriptor) => Cow::Borrowed(descriptor.key),
            None => Cow::Owned(key.to_string()),
        };
        self.merge_value(key, &incoming);
        Ok(())
    }

    /// Removes every declared namespace key from a settings object being parsed, and parses it
    /// into its namespace. Keys that no linked crate declares stay in the object.
    #[doc(hidden)]
    pub fn take_from_object(
        object: &mut serde_json::Map<String, serde_json::Value>,
    ) -> Result<Self, serde_json::Error> {
        let mut namespaces = Self::default();
        for descriptor in descriptors() {
            let Some(content) = object.remove(descriptor.key) else {
                continue;
            };
            if content.is_null() {
                continue;
            }
            match (descriptor.deserialize)(&content) {
                Ok(value) => {
                    namespaces
                        .values
                        .insert(Cow::Borrowed(descriptor.key), NamespaceValue::Typed(value));
                }
                Err(error) => crate::fallible_options::recover_from_error::<(), _>(error)?,
            }
        }
        Ok(namespaces)
    }

    fn merge_value(&mut self, key: Cow<'static, str>, incoming: &NamespaceValue) {
        let Some(existing) = self.values.get_mut(key.as_ref()) else {
            self.values.insert(key, incoming.clone());
            return;
        };
        match (existing, incoming) {
            (NamespaceValue::Typed(existing), NamespaceValue::Typed(incoming)) => {
                if !existing.merge_from_any(incoming.as_ref()) {
                    log::error!("settings namespace `{key}` holds two different content types");
                }
            }
            (existing, incoming) => {
                let merged = existing
                    .to_json()
                    .and_then(|mut merged| {
                        merge_json_values(&mut merged, &incoming.to_json()?);
                        Ok(merged)
                    })
                    .and_then(|merged| match descriptor_for_key(&key) {
                        Some(descriptor) => {
                            Ok(NamespaceValue::Typed((descriptor.deserialize)(&merged)?))
                        }
                        None => Ok(NamespaceValue::Raw(merged)),
                    });
                match merged {
                    Ok(merged) => *existing = merged,
                    Err(error) => log::error!("failed to merge `{key}` settings: {error}"),
                }
            }
        }
    }
}

fn merge_json_values(target: &mut serde_json::Value, source: &serde_json::Value) {
    match (target, source) {
        (serde_json::Value::Object(target), serde_json::Value::Object(source)) => {
            for (key, value) in source {
                match target.get_mut(key) {
                    Some(existing) => merge_json_values(existing, value),
                    None => {
                        target.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        (_, serde_json::Value::Null) => {}
        (target, source) => *target = source.clone(),
    }
}

impl MergeFrom for SettingsNamespaces {
    fn merge_from(&mut self, other: &Self) {
        for (key, value) in &other.values {
            self.merge_value(key.clone(), value);
        }
    }
}

impl Serialize for SettingsNamespaces {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let mut map = serializer.serialize_map(Some(self.values.len()))?;
        for (key, value) in &self.values {
            let value = value.to_json().map_err(serde::ser::Error::custom)?;
            map.serialize_entry(key.as_ref(), &value)?;
        }
        map.end()
    }
}

impl JsonSchema for SettingsNamespaces {
    fn schema_name() -> Cow<'static, str> {
        "SettingsNamespaces".into()
    }

    fn inline_schema() -> bool {
        true
    }

    fn json_schema(generator: &mut SchemaGenerator) -> Schema {
        let mut descriptors = descriptors().collect::<Vec<_>>();
        descriptors.sort_unstable_by_key(|descriptor| descriptor.key);
        let mut properties = serde_json::Map::new();
        for descriptor in descriptors {
            let mut schema = (descriptor.json_schema)(generator);
            if let Some(description) = descriptor.description {
                schema.insert("description".into(), description.into());
            }
            properties.insert(descriptor.key.to_string(), schema.to_value());
        }
        json_schema!({
            "type": "object",
            "properties": properties,
        })
    }
}
