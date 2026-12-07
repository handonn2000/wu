use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::Arc,
};

use anyhow::{Context as _, Result};
use async_trait::async_trait;
use chrono::Utc;
use collections::HashMap;
use gpui::{App, SharedString};
use i18n::n;
use parking_lot::RwLock;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use wu_kernel::{
    EffectScope, KernelError, Plugin, PluginContext, PluginId, PluginManifest, SharedServiceKey,
};

use crate::{
    AgentProfileId, DoneStatus, PermissionMode, ReasoningLevel, SkillRef, ToolCall, ToolDiff,
};

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct RunSettings {
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning: Option<ReasoningLevel>,
    #[serde(default)]
    pub options: serde_json::Map<String, Value>,
    #[serde(default)]
    pub permission: PermissionMode,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContextSnapshot {
    pub tokens: Option<u64>,
    pub window: Option<u64>,
}

impl ContextSnapshot {
    pub fn fraction(self) -> Option<f64> {
        Some(self.tokens? as f64 / self.window.filter(|window| *window > 0)? as f64)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatOutcome {
    Completed,
    Errored,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SessionMetadata {
    pub id: String,
    #[serde(with = "crate::legacy_meta_serde")]
    pub kind: AgentProfileId,
    pub title: String,
    pub cwd: PathBuf,
    pub created_at: i64,
    pub updated_at: i64,
    #[serde(default)]
    pub native_session_id: Option<String>,
    #[serde(default)]
    pub settings: RunSettings,
    #[serde(default)]
    pub context: Option<ContextSnapshot>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(default)]
    pub side_chat: bool,
    #[serde(default)]
    pub fork_context: Option<String>,
    /// The parent's agent session, copied by the agent itself on the fork's first run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fork_source: Option<String>,
    #[serde(default)]
    pub outcome: Option<ChatOutcome>,
    #[serde(default)]
    pub unseen: bool,
    #[serde(default)]
    pub project_root: Option<PathBuf>,
    #[serde(default)]
    pub branch: Option<String>,
    /// The agent's id for a message taken back to edit, forgotten by the agent on the next run.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dropped_prompt: Option<String>,
}

impl SessionMetadata {
    pub fn new(kind: AgentProfileId, cwd: PathBuf, settings: RunSettings) -> Self {
        let created_at = Utc::now().timestamp();
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            kind,
            title: String::new(),
            cwd,
            created_at,
            updated_at: created_at,
            native_session_id: None,
            settings,
            context: None,
            pinned: false,
            parent_id: None,
            side_chat: false,
            fork_context: None,
            fork_source: None,
            outcome: None,
            unseen: false,
            project_root: None,
            branch: None,
            dropped_prompt: None,
        }
    }

    pub fn project_root(&self) -> &Path {
        self.project_root.as_deref().unwrap_or(&self.cwd)
    }

    pub fn is_in(&self, roots: &[PathBuf]) -> bool {
        roots.iter().any(|root| root == self.project_root())
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Prompt {
    pub text: String,
    pub attachments: Vec<PathBuf>,
    pub skills: Vec<SkillRef>,
}

impl Prompt {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            text: text.into(),
            ..Default::default()
        }
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty() && self.attachments.is_empty()
    }

    pub fn merge(&mut self, other: Prompt) {
        if !other.text.trim().is_empty() {
            if !self.text.trim().is_empty() {
                self.text.push_str("\n\n");
            }
            self.text.push_str(&other.text);
        }
        self.attachments.extend(other.attachments);
        self.skills.extend(other.skills);
    }
}

impl From<String> for Prompt {
    fn from(text: String) -> Self {
        Self::text(text)
    }
}

impl From<&str> for Prompt {
    fn from(text: &str) -> Self {
        Self::text(text)
    }
}

#[derive(Clone, Debug)]
pub struct QueuedMessage {
    pub id: u64,
    pub prompt: Prompt,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolStatus {
    Running,
    Completed,
    Failed,
    Canceled,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SerializedEntry {
    User {
        text: String,
        #[serde(default)]
        at: i64,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<PathBuf>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        skills: Vec<SkillRef>,
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        undelivered: bool,
    },
    Assistant {
        text: String,
        #[serde(default)]
        at: i64,
    },
    Thinking {
        text: String,
    },
    Tool {
        id: String,
        call: ToolCall,
        status: ToolStatus,
        #[serde(default)]
        output: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff: Option<ToolDiff>,
    },
    Notice {
        text: String,
        is_error: bool,
    },
    Image {
        path: PathBuf,
    },
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SavedTranscript {
    EntriesOnly(Vec<SerializedEntry>),
    Current {
        entries: Vec<SerializedEntry>,
        #[serde(default)]
        subagents: Vec<SavedSubagent>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        queue: Vec<SavedPrompt>,
    },
}

impl Default for SavedTranscript {
    fn default() -> Self {
        Self::EntriesOnly(Vec::new())
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPrompt {
    pub text: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<PathBuf>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skills: Vec<SkillRef>,
}

impl From<SavedPrompt> for Prompt {
    fn from(saved: SavedPrompt) -> Self {
        Self {
            text: saved.text,
            attachments: saved.attachments,
            skills: saved.skills,
        }
    }
}

impl From<&Prompt> for SavedPrompt {
    fn from(prompt: &Prompt) -> Self {
        Self {
            text: prompt.text.clone(),
            attachments: prompt.attachments.clone(),
            skills: prompt.skills.clone(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedSubagent {
    pub id: String,
    pub entries: Vec<SerializedEntry>,
    #[serde(default)]
    pub status: Option<DoneStatus>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatSort {
    #[default]
    Updated,
    Created,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ChatListPrefs {
    pub all_projects: bool,
    pub group_by_project: bool,
    pub sort: ChatSort,
    pub compact_rows: bool,
    pub collapsed_sections: Vec<String>,
    pub favorite_models: Vec<String>,
    pub dictation_device: Option<String>,
    /// 1.1.11 kept saved messages here; they now live in their own file.
    #[serde(rename = "saved_messages", skip_serializing)]
    pub legacy_saved_messages: Vec<SavedMessage>,
}

impl ChatListPrefs {
    pub fn favorite_key(label: &str, model_id: &str) -> String {
        format!("{label}:{model_id}")
    }

    pub fn is_favorite(&self, label: &str, model_id: &str) -> bool {
        self.favorite_models
            .contains(&Self::favorite_key(label, model_id))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedMessage {
    pub chat_id: String,
    /// Where the message was in its chat; checked against `text` because chats can drop messages.
    pub entry: usize,
    pub text: String,
    pub from_agent: bool,
    pub saved_at: i64,
}

#[derive(Clone, Debug, Default)]
pub struct SessionFilter {
    pub project_roots: Option<Vec<PathBuf>>,
    pub profile_id: Option<AgentProfileId>,
}

impl SessionFilter {
    pub fn matches(&self, metadata: &SessionMetadata) -> bool {
        if let Some(roots) = &self.project_roots
            && !metadata.is_in(roots)
        {
            return false;
        }
        if let Some(profile_id) = &self.profile_id
            && &metadata.kind != profile_id
        {
            return false;
        }
        true
    }
}

#[derive(Clone, Debug)]
pub enum TranscriptPayload {
    Structured(SavedTranscript),
    /// Pre-encoded JSON document matching [`SavedTranscript`] (preserves incremental `RawValue` reuse).
    EncodedJson(Arc<[u8]>),
}

impl TranscriptPayload {
    pub fn to_json_bytes(&self) -> Result<Vec<u8>> {
        match self {
            Self::Structured(transcript) => {
                serde_json::to_vec(transcript).context("failed to serialize chat transcript")
            }
            Self::EncodedJson(bytes) => Ok(bytes.to_vec()),
        }
    }

    pub fn decode(&self) -> Result<SavedTranscript> {
        match self {
            Self::Structured(transcript) => Ok(transcript.clone()),
            Self::EncodedJson(bytes) => {
                serde_json::from_slice(bytes).context("failed to parse encoded chat transcript")
            }
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SessionDelta {
    pub save_metadata: bool,
    pub transcript: Option<TranscriptPayload>,
}

impl SessionDelta {
    pub fn metadata_only() -> Self {
        Self {
            save_metadata: true,
            transcript: None,
        }
    }

    pub fn transcript_only(payload: TranscriptPayload) -> Self {
        Self {
            save_metadata: false,
            transcript: Some(payload),
        }
    }
}

/// Pluggable session persistence contract replacing hardcoded `.meta.json` and global file-lock logic.
#[async_trait]
pub trait SessionStorageBackend: Send + Sync + 'static {
    fn backend_id(&self) -> &str;

    async fn list_sessions(&self, filter: SessionFilter) -> Result<Vec<SessionMetadata>>;

    async fn load_transcript(&self, session_id: &str) -> Result<SavedTranscript>;

    async fn append_or_save(&self, metadata: &SessionMetadata, delta: SessionDelta) -> Result<()>;

    async fn delete_session(&self, session_id: &str) -> Result<()>;

    async fn load_defaults(&self) -> Result<Option<HashMap<AgentProfileId, RunSettings>>> {
        Ok(None)
    }

    async fn save_defaults(&self, _defaults: &HashMap<AgentProfileId, RunSettings>) -> Result<()> {
        Ok(())
    }

    async fn load_list_prefs(&self) -> Result<Option<ChatListPrefs>> {
        Ok(None)
    }

    async fn save_list_prefs(&self, _prefs: &ChatListPrefs) -> Result<()> {
        Ok(())
    }

    async fn load_saved_messages(&self) -> Result<Option<Vec<SavedMessage>>> {
        Ok(None)
    }

    async fn save_saved_messages(&self, _messages: &[SavedMessage]) -> Result<()> {
        Ok(())
    }
}

pub type SessionStorageFactory = Arc<dyn Fn(&Path) -> Arc<dyn SessionStorageBackend> + Send + Sync>;

#[derive(Clone)]
pub struct SessionStorageDescriptor {
    pub id: SharedString,
    pub priority: i32,
    pub factory: SessionStorageFactory,
}

impl SessionStorageDescriptor {
    pub fn new(
        id: impl Into<SharedString>,
        priority: i32,
        factory: impl Fn(&Path) -> Arc<dyn SessionStorageBackend> + Send + Sync + 'static,
    ) -> Self {
        Self {
            id: id.into(),
            priority,
            factory: Arc::new(factory),
        }
    }
}

#[derive(Default)]
struct StorageRegistryState {
    next_sequence: usize,
    by_order: BTreeMap<(i32, usize), SessionStorageDescriptor>,
    key_by_id: HashMap<SharedString, (i32, usize)>,
}

/// Thread-safe registry of session storage backends ordered by `(priority, sequence)`.
#[derive(Default)]
pub struct SessionStorageRegistry {
    state: RwLock<StorageRegistryState>,
}

impl SessionStorageRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert(&self, descriptor: SessionStorageDescriptor) -> (i32, usize) {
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

    pub fn remove_if_current(&self, id: &SharedString, key: (i32, usize)) -> bool {
        let mut state = self.state.write();
        if state.key_by_id.get(id) != Some(&key) {
            return false;
        }
        state.key_by_id.remove(id);
        state.by_order.remove(&key);
        true
    }

    pub fn contains(&self, id: &str) -> bool {
        self.state.read().key_by_id.contains_key(id)
    }

    pub fn backend_ids(&self) -> Vec<SharedString> {
        self.state
            .read()
            .by_order
            .values()
            .map(|descriptor| descriptor.id.clone())
            .collect()
    }

    pub fn instantiate(
        &self,
        id: &str,
        directory: &Path,
    ) -> Option<Arc<dyn SessionStorageBackend>> {
        let descriptor = {
            let state = self.state.read();
            let key = state.key_by_id.get(id)?;
            state.by_order.get(key).cloned()?
        };
        Some((descriptor.factory)(directory))
    }

    pub fn instantiate_default(&self, directory: &Path) -> Option<Arc<dyn SessionStorageBackend>> {
        let descriptor = self.state.read().by_order.values().next().cloned()?;
        Some((descriptor.factory)(directory))
    }
}

/// Shared service key for [`SessionStorageRegistry`].
pub const SESSION_STORAGE_SERVICE: SharedServiceKey<SessionStorageRegistry> =
    SharedServiceKey::new("wu.agent.session_storage");

const SESSION_STORAGE_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.session_storage");

struct SessionStorageCorePlugin {
    registry: Arc<SessionStorageRegistry>,
}

impl Plugin for SessionStorageCorePlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            SESSION_STORAGE_PLUGIN_ID,
            SharedString::new_static(n!("Agent Chat")),
        )
        .provides_shared(&SESSION_STORAGE_SERVICE)
        .with_reloadable(false)
    }

    fn activate(&self, plugin_context: &mut PluginContext<'_>, _cx: &mut App) -> Result<()> {
        plugin_context.provide_shared(&SESSION_STORAGE_SERVICE, self.registry.clone())?;
        Ok(())
    }
}

pub fn ensure_session_storage_registry(cx: &mut App) -> Arc<SessionStorageRegistry> {
    let kernel = wu_kernel::init(cx);
    if let Some(existing) = kernel.try_shared(&SESSION_STORAGE_SERVICE) {
        return existing;
    }
    let registry = Arc::new(SessionStorageRegistry::new());
    match kernel.register(SessionStorageCorePlugin {
        registry: registry.clone(),
    }) {
        Ok(()) | Err(KernelError::DuplicatePlugin { .. }) => {}
        Err(error) => log::error!("failed to register session storage plugin: {error}"),
    }
    if let Err(error) = kernel.activate_plugin(&SESSION_STORAGE_PLUGIN_ID, cx) {
        log::error!("failed to activate session storage plugin: {error}");
    }
    kernel
        .try_shared(&SESSION_STORAGE_SERVICE)
        .unwrap_or(registry)
}

pub fn session_storage_registry(cx: &App) -> Arc<SessionStorageRegistry> {
    wu_kernel::PluginRegistry::try_global(cx)
        .and_then(|kernel| kernel.try_shared(&SESSION_STORAGE_SERVICE))
        .unwrap_or_else(|| Arc::new(SessionStorageRegistry::new()))
}

pub fn register_session_storage_in(
    registry: &Arc<SessionStorageRegistry>,
    effects: &mut EffectScope,
    descriptor: SessionStorageDescriptor,
) {
    let id = descriptor.id.clone();
    let key = registry.insert(descriptor);
    let registry_for_cleanup = registry.clone();
    effects.effect(move |_cx| {
        registry_for_cleanup.remove_if_current(&id, key);
    });
}
