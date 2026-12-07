use std::{path::Path, sync::Arc};

use agent_spi::{
    AgentProfileId, ChatListPrefs, RunSettings, SESSION_STORAGE_SERVICE, SavedMessage,
    SavedTranscript, SessionDelta, SessionFilter, SessionMetadata, SessionStorageBackend,
    SessionStorageDescriptor, register_session_storage_in,
};
use anyhow::{Context as _, Result};
use async_trait::async_trait;
use collections::HashMap;
use db::{
    sqlez::{
        domain::{Domain, Migrator},
        thread_safe_connection::{ThreadSafeConnection, locking_queue},
    },
    sqlez_macros::sql,
};
use gpui::{App, SharedString};
use wu_kernel::{Plugin, PluginContext, PluginId, PluginManifest};

use super::storage::PersistedProfileMap;

pub const SQLEZ_STORAGE_ID: &str = "sqlez";
pub const SQLEZ_STORAGE_PLUGIN_ID: PluginId = PluginId::new_static("wu.agent.storage.sqlez");

const KV_DEFAULTS: &str = "defaults";
const KV_CHAT_LIST: &str = "chat_list";
const KV_SAVED_MESSAGES: &str = "saved_messages";

const DB_INIT_QUERY: &str = "PRAGMA journal_mode = WAL;";
const CONNECTION_INIT_QUERY: &str =
    "PRAGMA synchronous = NORMAL; PRAGMA busy_timeout = 5000; PRAGMA foreign_keys = TRUE;";

enum AgentSessionsDb {}

impl Domain for AgentSessionsDb {
    const NAME: &str = "AgentSessionsDb";

    const MIGRATIONS: &[&str] = &[
        sql!(
            CREATE TABLE IF NOT EXISTS agent_sessions (
                session_id TEXT PRIMARY KEY,
                profile_id TEXT NOT NULL,
                project_root TEXT NOT NULL,
                updated_at INTEGER NOT NULL,
                created_at INTEGER NOT NULL,
                metadata_json BLOB NOT NULL
            ) STRICT;
        ),
        sql!(
            CREATE INDEX IF NOT EXISTS idx_agent_sessions_updated
                ON agent_sessions(updated_at DESC);
        ),
        sql!(
            CREATE INDEX IF NOT EXISTS idx_agent_sessions_project
                ON agent_sessions(project_root, updated_at DESC);
        ),
        sql!(
            CREATE INDEX IF NOT EXISTS idx_agent_sessions_profile
                ON agent_sessions(profile_id, updated_at DESC);
        ),
        sql!(
            CREATE TABLE IF NOT EXISTS agent_session_transcripts (
                session_id TEXT PRIMARY KEY
                    REFERENCES agent_sessions(session_id) ON DELETE CASCADE,
                transcript_json BLOB NOT NULL
            ) STRICT;
        ),
        sql!(
            CREATE TABLE IF NOT EXISTS agent_session_kv (
                key TEXT PRIMARY KEY,
                value_json BLOB NOT NULL
            ) STRICT;
        ),
    ];
}

enum StorageLocation {
    File(Arc<Path>),
    Memory(String),
}

/// Indexed SQLite (`sqlez`) session storage backend supporting fast filtered session queries
/// and single-transaction metadata + transcript writes.
pub struct SqlezSessionStorage {
    location: StorageLocation,
    connection: tokio::sync::OnceCell<ThreadSafeConnection>,
}

impl SqlezSessionStorage {
    pub fn new(directory: Arc<Path>) -> Self {
        Self {
            location: StorageLocation::File(directory),
            connection: tokio::sync::OnceCell::new(),
        }
    }

    pub fn in_memory(name: impl Into<String>) -> Self {
        Self {
            location: StorageLocation::Memory(name.into()),
            connection: tokio::sync::OnceCell::new(),
        }
    }

    async fn connection(&self) -> Result<&ThreadSafeConnection> {
        self.connection
            .get_or_try_init(|| async {
                let (connection, db_init_query) = match &self.location {
                    StorageLocation::File(directory) => {
                        std::fs::create_dir_all(directory)
                            .context("failed to create agent session storage directory")?;
                        let db_path = directory.join("agent_sessions.sqlite");
                        (
                            ThreadSafeConnection::new(
                                db_path.to_string_lossy().as_ref(),
                                true,
                                Some(CONNECTION_INIT_QUERY),
                                None,
                            ),
                            Some(DB_INIT_QUERY),
                        )
                    }
                    StorageLocation::Memory(name) => (
                        ThreadSafeConnection::new(
                            name,
                            false,
                            Some(CONNECTION_INIT_QUERY),
                            Some(locking_queue()),
                        ),
                        None,
                    ),
                };
                connection
                    .write(move |conn| {
                        if let Some(init_query) = db_init_query {
                            conn.exec(init_query)?()?;
                        }
                        conn.exec("PRAGMA foreign_keys = OFF;")?()?;
                        let result = conn.with_savepoint("agent_sessions_migration", || {
                            <AgentSessionsDb as Migrator>::migrate(conn)
                        });
                        conn.exec("PRAGMA foreign_keys = ON;")?()?;
                        result
                    })
                    .await?;
                Ok(connection)
            })
            .await
    }

    async fn read_kv(&self, key: &str) -> Result<Option<Vec<u8>>> {
        let connection = self.connection().await?;
        connection.select_row_bound::<&str, Vec<u8>>(
            "SELECT value_json FROM agent_session_kv WHERE key = (?)",
        )?(key)
        .with_context(|| format!("failed to read {key} from agent_session_kv"))
    }

    async fn write_kv(&self, key: &'static str, value_json: Vec<u8>) -> Result<()> {
        let connection = self.connection().await?;
        connection
            .write(move |conn| {
                conn.exec_bound::<(&str, Vec<u8>)>(
                    "INSERT OR REPLACE INTO agent_session_kv(key, value_json) VALUES ((?), (?))",
                )?((key, value_json))
                .with_context(|| format!("failed to write {key} into agent_session_kv"))
            })
            .await
    }
}

#[async_trait]
impl SessionStorageBackend for SqlezSessionStorage {
    fn backend_id(&self) -> &str {
        SQLEZ_STORAGE_ID
    }

    async fn list_sessions(&self, filter: SessionFilter) -> Result<Vec<SessionMetadata>> {
        let connection = self.connection().await?;
        let raw_rows: Vec<Vec<u8>> = if let Some(profile_id) = &filter.profile_id {
            connection.select_bound::<&str, Vec<u8>>(
                "SELECT metadata_json FROM agent_sessions WHERE profile_id = (?) ORDER BY updated_at DESC",
            )?(profile_id.as_str())?
        } else if let Some([single_root]) = filter.project_roots.as_deref() {
            let root_str = single_root.to_string_lossy();
            connection.select_bound::<&str, Vec<u8>>(
                "SELECT metadata_json FROM agent_sessions WHERE project_root = (?) ORDER BY updated_at DESC",
            )?(root_str.as_ref())?
        } else {
            connection.select::<Vec<u8>>(
                "SELECT metadata_json FROM agent_sessions ORDER BY updated_at DESC",
            )?()?
        };

        let mut sessions = Vec::with_capacity(raw_rows.len());
        for bytes in raw_rows {
            let metadata = serde_json::from_slice::<SessionMetadata>(&bytes)
                .context("failed to deserialize session metadata from sqlez")?;
            if filter.matches(&metadata) {
                sessions.push(metadata);
            }
        }
        sessions.sort_by_key(|metadata| std::cmp::Reverse(metadata.updated_at));
        Ok(sessions)
    }

    async fn load_transcript(&self, session_id: &str) -> Result<SavedTranscript> {
        let connection = self.connection().await?;
        let maybe_bytes = connection.select_row_bound::<&str, Vec<u8>>(
            "SELECT transcript_json FROM agent_session_transcripts WHERE session_id = (?)",
        )?(session_id)
        .context("failed to query session transcript from sqlez")?;
        match maybe_bytes {
            Some(bytes) => serde_json::from_slice::<SavedTranscript>(&bytes)
                .context("failed to parse session transcript from sqlez"),
            None => Ok(SavedTranscript::EntriesOnly(Vec::new())),
        }
    }

    async fn append_or_save(&self, metadata: &SessionMetadata, delta: SessionDelta) -> Result<()> {
        if !delta.save_metadata && delta.transcript.is_none() {
            return Ok(());
        }
        let connection = self.connection().await?;
        let session_id = metadata.id.clone();
        let profile_id = metadata.kind.as_str().to_owned();
        let project_root = metadata.project_root().to_string_lossy().into_owned();
        let updated_at = metadata.updated_at;
        let created_at = metadata.created_at;
        let metadata_bytes = serde_json::to_vec(metadata)?;
        let transcript_bytes = delta
            .transcript
            .as_ref()
            .map(|payload| payload.to_json_bytes())
            .transpose()?;
        let save_metadata = delta.save_metadata;

        connection
            .write(move |conn| {
                if save_metadata {
                    conn.exec_bound::<(&str, &str, &str, i64, i64, Vec<u8>)>(
                        "INSERT INTO agent_sessions (
                            session_id, profile_id, project_root, updated_at, created_at, metadata_json
                        ) VALUES ((?), (?), (?), (?), (?), (?))
                        ON CONFLICT(session_id) DO UPDATE SET
                            profile_id = excluded.profile_id,
                            project_root = excluded.project_root,
                            updated_at = excluded.updated_at,
                            created_at = excluded.created_at,
                            metadata_json = excluded.metadata_json",
                    )?((
                        &session_id,
                        &profile_id,
                        &project_root,
                        updated_at,
                        created_at,
                        metadata_bytes,
                    ))
                    .context("failed to upsert session metadata into sqlez")?;
                } else {
                    conn.exec_bound::<(&str, &str, &str, i64, i64, Vec<u8>)>(
                        "INSERT INTO agent_sessions (
                            session_id, profile_id, project_root, updated_at, created_at, metadata_json
                        ) VALUES ((?), (?), (?), (?), (?), (?))
                        ON CONFLICT(session_id) DO NOTHING",
                    )?((
                        &session_id,
                        &profile_id,
                        &project_root,
                        updated_at,
                        created_at,
                        metadata_bytes,
                    ))
                    .context("failed to ensure parent session row in sqlez")?;
                }

                if let Some(transcript_bytes) = transcript_bytes {
                    conn.exec_bound::<(&str, Vec<u8>)>(
                        "INSERT OR REPLACE INTO agent_session_transcripts (
                            session_id, transcript_json
                        ) VALUES ((?), (?))",
                    )?((&session_id, transcript_bytes))
                    .context("failed to upsert session transcript into sqlez")?;
                }
                Ok(())
            })
            .await
    }

    async fn delete_session(&self, session_id: &str) -> Result<()> {
        let connection = self.connection().await?;
        let id = session_id.to_owned();
        connection
            .write(move |conn| {
                conn.exec_bound::<&str>(
                    "DELETE FROM agent_session_transcripts WHERE session_id = (?)",
                )?(&id)?;
                conn.exec_bound::<&str>("DELETE FROM agent_sessions WHERE session_id = (?)")?(&id)
                    .context("failed to delete session from sqlez")
            })
            .await
    }

    async fn load_defaults(&self) -> Result<Option<HashMap<AgentProfileId, RunSettings>>> {
        let Some(bytes) = self.read_kv(KV_DEFAULTS).await? else {
            return Ok(None);
        };
        Ok(Some(
            serde_json::from_slice::<PersistedProfileMap<RunSettings>>(&bytes)
                .context("failed to parse sqlez defaults")?
                .0,
        ))
    }

    async fn save_defaults(&self, defaults: &HashMap<AgentProfileId, RunSettings>) -> Result<()> {
        let persisted = PersistedProfileMap(defaults.clone());
        let bytes = serde_json::to_vec(&persisted)?;
        self.write_kv(KV_DEFAULTS, bytes).await
    }

    async fn load_list_prefs(&self) -> Result<Option<ChatListPrefs>> {
        let Some(bytes) = self.read_kv(KV_CHAT_LIST).await? else {
            return Ok(None);
        };
        Ok(Some(
            serde_json::from_slice::<ChatListPrefs>(&bytes)
                .context("failed to parse sqlez list_prefs")?,
        ))
    }

    async fn save_list_prefs(&self, prefs: &ChatListPrefs) -> Result<()> {
        let bytes = serde_json::to_vec(prefs)?;
        self.write_kv(KV_CHAT_LIST, bytes).await
    }

    async fn load_saved_messages(&self) -> Result<Option<Vec<SavedMessage>>> {
        let Some(bytes) = self.read_kv(KV_SAVED_MESSAGES).await? else {
            return Ok(None);
        };
        Ok(Some(
            serde_json::from_slice::<Vec<SavedMessage>>(&bytes)
                .context("failed to parse sqlez saved_messages")?,
        ))
    }

    async fn save_saved_messages(&self, messages: &[SavedMessage]) -> Result<()> {
        let bytes = serde_json::to_vec(messages)?;
        self.write_kv(KV_SAVED_MESSAGES, bytes).await
    }
}

pub struct SqlezSessionStoragePlugin {
    priority: i32,
}

impl Default for SqlezSessionStoragePlugin {
    fn default() -> Self {
        Self { priority: 10 }
    }
}

impl SqlezSessionStoragePlugin {
    pub fn with_priority(priority: i32) -> Self {
        Self { priority }
    }
}

impl Plugin for SqlezSessionStoragePlugin {
    fn manifest(&self) -> PluginManifest {
        PluginManifest::new(
            SQLEZ_STORAGE_PLUGIN_ID,
            SharedString::new_static("SQLite Session Storage"),
        )
        .requires_shared(&SESSION_STORAGE_SERVICE)
    }

    fn activate(&self, plugin_context: &mut PluginContext<'_>, _cx: &mut App) -> Result<()> {
        let registry = plugin_context.shared(&SESSION_STORAGE_SERVICE)?;
        register_session_storage_in(
            &registry,
            plugin_context.effects(),
            SessionStorageDescriptor::new(SQLEZ_STORAGE_ID, self.priority, |directory| {
                Arc::new(SqlezSessionStorage::new(Arc::from(directory)))
            }),
        );
        Ok(())
    }
}
