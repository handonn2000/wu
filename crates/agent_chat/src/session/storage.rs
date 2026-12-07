use std::{
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use agent_spi::{
    AgentProfileId, ChatListPrefs, RunSettings, SESSION_STORAGE_SERVICE, SavedMessage,
    SavedTranscript, SessionDelta, SessionFilter, SessionMetadata, SessionStorageBackend,
    SessionStorageDescriptor, register_session_storage_in,
};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use collections::HashMap;
use gpui::{App, SharedString};
use serde::{Deserialize, Serialize};
use util::ResultExt as _;
use wu_kernel::{Plugin, PluginContext, PluginId, PluginManifest};

pub const JSON_FILE_STORAGE_ID: &str = "json-file";
pub const JSON_STORAGE_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.storage.json_file");
pub(crate) const AGENT_UPDATE_INTERVAL: Duration = Duration::from_secs(12 * 60 * 60);

#[derive(Default, Serialize, Deserialize)]
pub(crate) struct PersistedProfileMap<V: Serialize + serde::de::DeserializeOwned>(
    #[serde(with = "agent_spi::legacy_meta_map_serde")] pub(crate) HashMap<AgentProfileId, V>,
);

pub(crate) fn metadata_path(directory: &Path, id: &str) -> PathBuf {
    directory.join(format!("{id}.meta.json"))
}

pub(crate) fn entries_path(directory: &Path, id: &str) -> PathBuf {
    directory.join(format!("{id}.entries.json"))
}

pub(crate) fn defaults_path(directory: &Path) -> PathBuf {
    directory.join("defaults.json")
}

pub(crate) fn chat_list_path(directory: &Path) -> PathBuf {
    directory.join("chat_list.json")
}

pub(crate) fn saved_messages_path(directory: &Path) -> PathBuf {
    directory.join("saved_messages.json")
}

pub(crate) fn agent_updates_path(directory: &Path) -> PathBuf {
    directory.join("agent_updates.json")
}

/// Recorded before updating, so an update that never finishes isn't retried on every new chat.
pub(crate) fn claim_update_attempt_with_gate(
    gate: &parking_lot::Mutex<()>,
    path: &Path,
    kind: &AgentProfileId,
) -> bool {
    let _locked = gate.lock();
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs());
    let mut attempts: HashMap<AgentProfileId, u64> = std::fs::read(path)
        .ok()
        .and_then(|json| serde_json::from_slice::<PersistedProfileMap<u64>>(&json).log_err())
        .map(|persisted| persisted.0)
        .unwrap_or_default();
    if attempts
        .get(kind)
        .is_some_and(|last| now.saturating_sub(*last) < AGENT_UPDATE_INTERVAL.as_secs())
    {
        return false;
    }
    attempts.insert(kind.clone(), now);
    let persisted = PersistedProfileMap(attempts);
    let saved = serde_json::to_vec(&persisted)
        .map_err(anyhow::Error::from)
        .and_then(|json| {
            if let Some(directory) = path.parent() {
                std::fs::create_dir_all(directory)?;
            }
            Ok(std::fs::write(path, json)?)
        });
    if let Err(error) = saved {
        log::warn!("couldn't record the agent update attempt: {error}");
    }
    true
}

#[cfg(test)]
pub(crate) fn claim_update_attempt(path: &Path, kind: &AgentProfileId) -> bool {
    let gate = parking_lot::Mutex::new(());
    claim_update_attempt_with_gate(&gate, path, kind)
}

/// Atomic `.meta.json` + `.entries.json` backend preserving 100% Wu v1.6 on-disk compatibility
/// with per-session scoped async serialization instead of a process-wide static lock.
pub struct JsonFileSessionStorage {
    directory: Arc<Path>,
    session_locks: parking_lot::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    store_lock: tokio::sync::Mutex<()>,
    next_temp_id: AtomicU64,
}

impl JsonFileSessionStorage {
    pub fn new(directory: Arc<Path>) -> Self {
        Self {
            directory,
            session_locks: parking_lot::Mutex::new(HashMap::default()),
            store_lock: tokio::sync::Mutex::new(()),
            next_temp_id: AtomicU64::new(1),
        }
    }

    fn session_lock(&self, session_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.session_locks.lock();
        locks
            .entry(session_id.to_owned())
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    fn prune_session_lock(&self, session_id: &str) {
        let mut locks = self.session_locks.lock();
        if let Some(lock) = locks.get(session_id)
            && Arc::strong_count(lock) == 1
        {
            locks.remove(session_id);
        }
    }

    fn write_file_atomically(&self, path: &Path, contents: &[u8]) -> Result<()> {
        let directory = path
            .parent()
            .context("session file has no parent directory")?;
        std::fs::create_dir_all(directory)?;
        let file_name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("session");
        let nonce = self.next_temp_id.fetch_add(1, Ordering::Relaxed);
        let temporary = directory.join(format!(".{file_name}.{nonce}.tmp"));
        std::fs::write(&temporary, contents)?;
        if let Err(error) = std::fs::rename(&temporary, path) {
            if let Err(cleanup_error) = std::fs::remove_file(&temporary)
                && cleanup_error.kind() != std::io::ErrorKind::NotFound
            {
                log::warn!(
                    "failed to remove temporary file {}: {cleanup_error}",
                    temporary.display()
                );
            }
            return Err(error).with_context(|| {
                format!(
                    "failed to atomically replace {} from {}",
                    path.display(),
                    temporary.display()
                )
            });
        }
        Ok(())
    }

    fn read_all_metadata(&self) -> Result<Vec<SessionMetadata>> {
        let entries = match std::fs::read_dir(&self.directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
            Err(error) => return Err(error).context("failed to list saved chats"),
        };
        let mut sessions = Vec::new();
        for entry in entries {
            let path = entry?.path();
            let is_metadata = path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(".meta.json"));
            if !is_metadata {
                continue;
            }
            let parsed = std::fs::read(&path)
                .map_err(anyhow::Error::from)
                .and_then(|json| Ok(serde_json::from_slice::<SessionMetadata>(&json)?))
                .with_context(|| format!("failed to load {}", path.display()));
            if let Some(metadata) = parsed.log_err() {
                sessions.push(metadata);
            }
        }
        Ok(sessions)
    }
}

#[async_trait]
impl SessionStorageBackend for JsonFileSessionStorage {
    fn backend_id(&self) -> &str {
        JSON_FILE_STORAGE_ID
    }

    async fn list_sessions(&self, filter: SessionFilter) -> Result<Vec<SessionMetadata>> {
        let mut sessions: Vec<SessionMetadata> = self
            .read_all_metadata()?
            .into_iter()
            .filter(|metadata| filter.matches(metadata))
            .collect();
        sessions.sort_by_key(|metadata| std::cmp::Reverse(metadata.updated_at));
        Ok(sessions)
    }

    async fn load_transcript(&self, session_id: &str) -> Result<SavedTranscript> {
        let lock = self.session_lock(session_id);
        let _guard = lock.lock().await;
        let path = entries_path(&self.directory, session_id);
        match std::fs::read(&path) {
            Ok(json) => serde_json::from_slice::<SavedTranscript>(&json)
                .context("failed to parse the chat transcript"),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                Ok(SavedTranscript::EntriesOnly(Vec::new()))
            }
            Err(error) => Err(error).context("failed to read the chat transcript"),
        }
    }

    async fn append_or_save(&self, metadata: &SessionMetadata, delta: SessionDelta) -> Result<()> {
        let lock = self.session_lock(&metadata.id);
        let _guard = lock.lock().await;
        if delta.save_metadata {
            let path = metadata_path(&self.directory, &metadata.id);
            let json = serde_json::to_vec_pretty(metadata)?;
            self.write_file_atomically(&path, &json)?;
        }
        if let Some(transcript) = delta.transcript {
            let path = entries_path(&self.directory, &metadata.id);
            let json = transcript.to_json_bytes()?;
            self.write_file_atomically(&path, &json)?;
        }
        Ok(())
    }

    async fn delete_session(&self, session_id: &str) -> Result<()> {
        {
            let lock = self.session_lock(session_id);
            let _guard = lock.lock().await;
            for path in [
                metadata_path(&self.directory, session_id),
                entries_path(&self.directory, session_id),
            ] {
                match std::fs::remove_file(&path) {
                    Ok(()) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => {
                        return Err(error)
                            .with_context(|| format!("failed to delete {}", path.display()));
                    }
                }
            }
        }
        self.prune_session_lock(session_id);
        Ok(())
    }

    async fn load_defaults(&self) -> Result<Option<HashMap<AgentProfileId, RunSettings>>> {
        let _guard = self.store_lock.lock().await;
        let path = defaults_path(&self.directory);
        match std::fs::read(&path) {
            Ok(json) => Ok(Some(
                serde_json::from_slice::<PersistedProfileMap<RunSettings>>(&json)
                    .context("failed to parse defaults.json")?
                    .0,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("failed to read defaults.json"),
        }
    }

    async fn save_defaults(&self, defaults: &HashMap<AgentProfileId, RunSettings>) -> Result<()> {
        let _guard = self.store_lock.lock().await;
        let persisted = PersistedProfileMap(defaults.clone());
        let json = serde_json::to_vec_pretty(&persisted)?;
        self.write_file_atomically(&defaults_path(&self.directory), &json)
    }

    async fn load_list_prefs(&self) -> Result<Option<ChatListPrefs>> {
        let _guard = self.store_lock.lock().await;
        let path = chat_list_path(&self.directory);
        match std::fs::read(&path) {
            Ok(json) => Ok(Some(
                serde_json::from_slice::<ChatListPrefs>(&json)
                    .context("failed to parse chat_list.json")?,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("failed to read chat_list.json"),
        }
    }

    async fn save_list_prefs(&self, prefs: &ChatListPrefs) -> Result<()> {
        let _guard = self.store_lock.lock().await;
        let json = serde_json::to_vec_pretty(prefs)?;
        self.write_file_atomically(&chat_list_path(&self.directory), &json)
    }

    async fn load_saved_messages(&self) -> Result<Option<Vec<SavedMessage>>> {
        let _guard = self.store_lock.lock().await;
        let path = saved_messages_path(&self.directory);
        match std::fs::read(&path) {
            Ok(json) => Ok(Some(
                serde_json::from_slice::<Vec<SavedMessage>>(&json)
                    .context("failed to parse saved_messages.json")?,
            )),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error).context("failed to read saved_messages.json"),
        }
    }

    async fn save_saved_messages(&self, messages: &[SavedMessage]) -> Result<()> {
        let _guard = self.store_lock.lock().await;
        let json = serde_json::to_vec_pretty(messages)?;
        self.write_file_atomically(&saved_messages_path(&self.directory), &json)
    }
}

pub struct JsonFileSessionStoragePlugin {
    priority: i32,
}

impl Default for JsonFileSessionStoragePlugin {
    fn default() -> Self {
        Self { priority: 100 }
    }
}

impl JsonFileSessionStoragePlugin {
    pub fn with_priority(priority: i32) -> Self {
        Self { priority }
    }
}

impl Plugin for JsonFileSessionStoragePlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            JSON_STORAGE_PLUGIN_ID,
            SharedString::new_static("JSON Session Storage"),
        )
        .requires_shared(&SESSION_STORAGE_SERVICE)
    }

    fn activate(&self, plugin_context: &mut PluginContext<'_>, _cx: &mut App) -> Result<()> {
        let registry = plugin_context.shared(&SESSION_STORAGE_SERVICE)?;
        register_session_storage_in(
            &registry,
            plugin_context.effects(),
            SessionStorageDescriptor::new(JSON_FILE_STORAGE_ID, self.priority, |directory| {
                Arc::new(JsonFileSessionStorage::new(Arc::from(directory)))
            }),
        );
        Ok(())
    }
}
