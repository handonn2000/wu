use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use agent_harness::{AgentProfileId, ExternalSession, Harness, Model, ReasoningLevel};
use agent_spi::{
    ChatListPrefs, ChatOutcome, ChatSort, RunSettings, SavedMessage, SavedTranscript,
    SerializedEntry, SessionDelta, SessionFilter, SessionMetadata, SessionStorageBackend,
};
use anyhow::Result;
use collections::{HashMap, HashSet};
use futures::{FutureExt as _, future::Shared};
use gpui::{
    App, AppContext as _, Context, Entity, EventEmitter, Global, SharedString, Task, WeakEntity,
};
use i18n::t;
use language::LanguageRegistry;
use settings::Settings as _;
use util::ResultExt as _;

use crate::AgentChatSettings;

use super::{
    FORKED_NOTICE, IDLE_SESSION_TIMEOUT, NEW_CHAT_TITLE, SIDE_CHAT_NOTICE,
    active_session::{AgentSession, IdleCheck, SessionEvent},
    agent_title, display_title, fork_context, fork_title, now,
    storage::JsonFileSessionStorage,
    store_catalogs::{
        AccountsState, AgentUpdate, CommandCatalog, ModelCatalog, PlanUsageState, SkillCatalog,
    },
};

#[derive(Clone)]
pub struct SessionSummary {
    pub id: String,
    pub kind: AgentProfileId,
    pub title: SharedString,
    pub created_at: i64,
    pub updated_at: i64,
    pub working: bool,
    pub needs_input: bool,
    pub pinned: bool,
    pub parent_id: Option<String>,
    pub side_chat: bool,
    pub outcome: Option<ChatOutcome>,
    pub unseen: bool,
    pub project_root: PathBuf,
    pub branch: Option<String>,
    pub native_session_id: Option<String>,
}

pub enum StoreEvent {
    SessionFinished { id: String, errored: bool },
    SessionNeedsInput { id: String },
}

pub(crate) struct ShellEnvLoaded(
    pub futures::future::Shared<futures::channel::oneshot::Receiver<()>>,
);

impl Global for ShellEnvLoaded {}

pub(crate) fn shell_env_loaded(cx: &App) -> impl std::future::Future<Output = ()> + Send + 'static {
    let loaded = cx
        .try_global::<ShellEnvLoaded>()
        .map(|loaded| loaded.0.clone());
    async move {
        if let Some(loaded) = loaded {
            loaded.await.ok();
        }
    }
}

/// Agent CLIs and their config folders come from the login shell's environment, which loads after startup.
pub(super) fn spawn_agent_work<T: 'static, F, R>(
    cx: &Context<T>,
    work: F,
) -> Task<std::result::Result<R, gpui_tokio::JoinError>>
where
    F: std::future::Future<Output = R> + Send + 'static,
    R: Send + 'static,
{
    let env_loaded = shell_env_loaded(cx);
    gpui_tokio::Tokio::spawn(cx, async move {
        env_loaded.await;
        work.await
    })
}

pub(super) fn shell_env_is_loaded(cx: &App) -> bool {
    cx.try_global::<ShellEnvLoaded>()
        .is_none_or(|loaded| loaded.0.peek().is_some())
}

struct GlobalAgentStore(Entity<AgentStore>);

impl Global for GlobalAgentStore {}

impl EventEmitter<StoreEvent> for AgentStore {}

/// The effort to switch to when the model doesn't offer the chat's, so what's sent matches the picker.
pub(crate) fn reasoning_for_model(
    settings: &RunSettings,
    models: &[Model],
) -> Option<Option<ReasoningLevel>> {
    let level = settings.reasoning?;
    let model = agent_harness::view::selected_catalog_model(models, settings.model.as_deref())?;
    if model.reasoning_levels.contains(&level) {
        return None;
    }
    Some(agent_harness::view::clamp_reasoning(
        Some(level),
        &model.reasoning_levels,
    ))
}

pub(crate) fn working_agent_count(cx: &App) -> usize {
    cx.try_global::<GlobalAgentStore>()
        .map_or(0, |store| store.0.read(cx).working_count(cx))
}

pub(crate) fn load_saved_chats(cx: &mut App) {
    if let Some(store) = cx
        .try_global::<GlobalAgentStore>()
        .map(|store| store.0.clone())
    {
        store.update(cx, |store, cx| store.load_saved_chats(cx));
    }
}

pub(crate) fn stop_all_agents(cx: &mut App) {
    let Some(store) = cx
        .try_global::<GlobalAgentStore>()
        .map(|store| store.0.clone())
    else {
        return;
    };
    let sessions: Vec<Entity<AgentSession>> = store.read(cx).live.values().cloned().collect();
    for session in sessions {
        session.update(cx, |session, cx| {
            if session.is_working() {
                session.stop(cx);
            }
        });
    }
}

pub(crate) fn announce_activity_changes(store: &Entity<AgentStore>, cx: &mut App) {
    if workspace::agent_activity_changes(cx).is_none() {
        return;
    }
    let mut last_seen = Vec::new();
    cx.observe(store, move |store, cx| {
        let activities = store.read(cx).agent_activities(cx);
        if activities != last_seen {
            last_seen = activities;
            workspace::notify_agent_activity_changed(cx);
        }
    })
    .detach();
}

pub(crate) fn project_agent_activity(
    roots: &[PathBuf],
    cx: &App,
) -> Option<workspace::AgentActivity> {
    cx.try_global::<GlobalAgentStore>()?
        .0
        .read(cx)
        .agent_activity_in(roots, cx)
}

pub(crate) fn quit_warning(cx: &App) -> Option<String> {
    let settings = AgentChatSettings::get_global(cx);
    if !settings.enabled || !settings.confirm_quit_while_working {
        return None;
    }
    match working_agent_count(cx) {
        0 => None,
        1 => Some(t!("An agent is still working.").to_string()),
        count => Some(t!("{count} agents are still working.", count = count).to_string()),
    }
}

pub struct AgentStore {
    pub(super) registry: Arc<agent_spi::AgentRegistry>,
    pub(super) directory: Arc<Path>,
    pub(super) storage: Arc<dyn SessionStorageBackend>,
    pub(super) sessions: Vec<SessionMetadata>,
    pub(super) live: HashMap<String, Entity<AgentSession>>,
    pub(super) released: HashMap<String, WeakEntity<AgentSession>>,
    idle_watch: Option<Task<()>>,
    pub(super) languages: Arc<LanguageRegistry>,
    pub(super) harnesses: HashMap<AgentProfileId, Arc<dyn Harness>>,
    pub(super) catalogs: HashMap<AgentProfileId, ModelCatalog>,
    pub(super) unlisted_models: HashMap<AgentProfileId, Vec<String>>,
    pub(super) defaults: HashMap<AgentProfileId, RunSettings>,
    pub(super) plan_usage: HashMap<AgentProfileId, PlanUsageState>,
    pub(super) commands: HashMap<(AgentProfileId, PathBuf), CommandCatalog>,
    pub(super) skills: HashMap<(AgentProfileId, PathBuf), SkillCatalog>,
    pub(super) accounts: HashMap<AgentProfileId, AccountsState>,
    list_prefs: ChatListPrefs,
    save_list_prefs_task: Task<()>,
    saved_messages: Vec<SavedMessage>,
    save_saved_messages_task: Task<()>,
    metadata_writes: HashMap<String, Task<()>>,
    save_defaults_task: Task<()>,
    load_task: Option<Shared<Task<()>>>,
    pub(super) agent_updates: HashMap<AgentProfileId, AgentUpdate>,
    pub(super) update_attempt_gate: Arc<parking_lot::Mutex<()>>,
    idle_sleep_guard: Option<Task<()>>,
}

impl AgentStore {
    pub(crate) fn agent_activity_in(
        &self,
        roots: &[PathBuf],
        cx: &App,
    ) -> Option<workspace::AgentActivity> {
        self.live
            .values()
            .map(|session| session.read(cx))
            .filter(|session| session.metadata.is_in(roots))
            .filter_map(|session| session.agent_activity())
            .max_by_key(|activity| *activity == workspace::AgentActivity::NeedsInput)
    }

    fn agent_activities(&self, cx: &App) -> Vec<(String, workspace::AgentActivity)> {
        let mut activities: Vec<_> = self
            .live
            .iter()
            .filter_map(|(id, session)| Some((id.clone(), session.read(cx).agent_activity()?)))
            .collect();
        activities.sort_by(|a, b| a.0.cmp(&b.0));
        activities
    }

    fn working_count(&self, cx: &App) -> usize {
        self.live
            .values()
            .filter(|session| {
                let session = session.read(cx);
                session.is_working() && !session.is_deleted()
            })
            .count()
    }

    pub fn global(languages: Arc<LanguageRegistry>, cx: &mut App) -> Entity<Self> {
        if let Some(store) = cx.try_global::<GlobalAgentStore>() {
            return store.0.clone();
        }
        let directory: Arc<Path> = paths::data_dir().join("agent_sessions").into();
        let storage = agent_spi::session_storage_registry(cx)
            .instantiate_default(&directory)
            .unwrap_or_else(|| Arc::new(JsonFileSessionStorage::new(directory.clone())));
        let store = cx.new(|cx| Self::with_storage(directory, storage, languages, cx));
        cx.set_global(GlobalAgentStore(store.clone()));
        crate::notifications::watch(&store, cx);
        announce_activity_changes(&store, cx);
        store
    }

    pub(crate) fn with_storage(
        directory: Arc<Path>,
        storage: Arc<dyn SessionStorageBackend>,
        languages: Arc<LanguageRegistry>,
        cx: &mut Context<Self>,
    ) -> Self {
        let registry_missing = wu_kernel::PluginRegistry::try_global(cx)
            .and_then(|kernel| kernel.try_shared(&agent_spi::AGENT_REGISTRY_SERVICE))
            .is_none();
        if registry_missing && let Err(error) = agent_harness::profiles::init(cx) {
            log::error!("failed to initialize built-in agent profiles: {error}");
        }
        let mut store = Self {
            registry: agent_spi::agent_registry(cx),
            directory,
            storage,
            sessions: Vec::new(),
            live: HashMap::default(),
            released: HashMap::default(),
            idle_watch: None,
            languages,
            harnesses: HashMap::default(),
            catalogs: HashMap::default(),
            unlisted_models: HashMap::default(),
            defaults: HashMap::default(),
            plan_usage: HashMap::default(),
            commands: HashMap::default(),
            skills: HashMap::default(),
            accounts: HashMap::default(),
            list_prefs: ChatListPrefs::default(),
            save_list_prefs_task: Task::ready(()),
            saved_messages: Vec::new(),
            save_saved_messages_task: Task::ready(()),
            metadata_writes: HashMap::default(),
            save_defaults_task: Task::ready(()),
            load_task: None,
            agent_updates: HashMap::default(),
            update_attempt_gate: Arc::new(parking_lot::Mutex::new(())),
            idle_sleep_guard: None,
        };
        let registry_changes = agent_spi::ensure_agent_registry_changes(cx);
        cx.observe(&registry_changes, |store, _, cx| {
            store.prune_unloaded_profiles(cx);
        })
        .detach();
        cx.observe_self(|store, cx| store.update_idle_sleep_guard(cx))
            .detach();
        cx.on_app_quit(|store, cx| {
            for harness in store.harnesses.values() {
                harness.app_quitting();
            }
            store.finish_saving(cx)
        })
        .detach();
        cx.observe_global::<settings::SettingsStore>(|store, cx| store.update_idle_sleep_guard(cx))
            .detach();
        if AgentChatSettings::get_global(cx).enabled {
            store.load_saved_chats(cx);
        }
        store
    }

    fn loaded_session(&self, id: &str) -> Option<Entity<AgentSession>> {
        self.live
            .get(id)
            .cloned()
            .or_else(|| self.released.get(id)?.upgrade())
    }

    pub(crate) fn finish_saving(&mut self, cx: &mut Context<Self>) -> Task<()> {
        let sessions: Vec<Entity<AgentSession>> = self
            .live
            .values()
            .cloned()
            .chain(self.released.values().filter_map(WeakEntity::upgrade))
            .collect();
        let writes: Vec<Task<()>> = sessions
            .into_iter()
            .flat_map(|session| session.update(cx, |session, cx| session.finish_saving(cx)))
            .collect();
        cx.background_spawn(async move {
            futures::future::join_all(writes).await;
        })
    }

    fn keep_loaded_while_needed(&mut self, session: &Entity<AgentSession>, cx: &mut Context<Self>) {
        let state = session.read(cx);
        if state.deleted {
            return;
        }
        let (working, must_stay_loaded) = (state.working, state.must_stay_loaded());
        if self.live.contains_key(&state.metadata.id) {
            if !working {
                self.watch_idle_sessions(cx);
            }
        } else if must_stay_loaded {
            let id = state.metadata.id.clone();
            self.released.remove(&id);
            self.live.insert(id, session.clone());
            self.watch_idle_sessions(cx);
        }
    }

    fn watch_idle_sessions(&mut self, cx: &mut Context<Self>) {
        if self.idle_watch.is_some() {
            return;
        }
        self.idle_watch = Some(cx.spawn(async move |this, cx| {
            loop {
                let next_check = this.update(cx, |this, cx| {
                    let next_check = this.release_idle_sessions(IDLE_SESSION_TIMEOUT, cx);
                    if next_check.is_none() {
                        this.idle_watch = None;
                    }
                    next_check
                });
                let Ok(Some(wait)) = next_check else {
                    return;
                };
                cx.background_executor().timer(wait).await;
            }
        }));
    }

    pub(crate) fn release_idle_sessions(
        &mut self,
        idle_for: Duration,
        cx: &mut Context<Self>,
    ) -> Option<Duration> {
        self.released
            .retain(|_, session| session.upgrade().is_some());
        let sessions: Vec<Entity<AgentSession>> = self.live.values().cloned().collect();
        let mut next_check: Option<Duration> = None;
        for session in sessions {
            match session.update(cx, |session, cx| session.release_when_idle(idle_for, cx)) {
                IdleCheck::Busy => {}
                IdleCheck::Wait(wait) => {
                    next_check = Some(next_check.map_or(wait, |known| known.min(wait)));
                }
                IdleCheck::Unneeded => {
                    let id = session.read(cx).metadata.id.clone();
                    self.live.remove(&id);
                    self.released.insert(id, session.downgrade());
                }
            }
        }
        next_check
    }

    fn has_agent_working_unattended(&self, cx: &App) -> bool {
        self.live.values().any(|session| {
            session.read(cx).agent_activity() == Some(workspace::AgentActivity::Working)
        })
    }

    fn update_idle_sleep_guard(&mut self, cx: &mut Context<Self>) {
        let keep_awake = AgentChatSettings::get_global(cx).prevent_idle_sleep
            && self.has_agent_working_unattended(cx);
        if keep_awake == self.idle_sleep_guard.is_some() {
            return;
        }
        self.idle_sleep_guard = keep_awake.then(|| {
            let guard = cx.prevent_idle_sleep(&t!("An agent is working"));
            cx.spawn(async move |_, _| match guard.await {
                Ok(_guard) => futures::future::pending::<()>().await,
                Err(error) => log::warn!("Failed to keep the computer awake: {error:#}"),
            })
        });
    }

    pub(super) fn load_saved_chats(&mut self, cx: &mut Context<Self>) {
        if self.load_task.is_some() {
            return;
        }
        let load = cx.spawn({
            let storage = self.storage.clone();
            async move |this, cx| {
                let (sessions, defaults, list_prefs, saved_messages) = cx
                    .background_spawn(async move {
                        let sessions = storage.list_sessions(SessionFilter::default()).await;
                        let defaults = storage.load_defaults().await.log_err().flatten();
                        let list_prefs = storage.load_list_prefs().await.log_err().flatten();
                        let saved_messages =
                            storage.load_saved_messages().await.log_err().flatten();
                        (sessions, defaults, list_prefs, saved_messages)
                    })
                    .await;
                let sessions = sessions.log_err().unwrap_or_default();
                this.update(cx, |this, cx| {
                    if let Some(defaults) = defaults {
                        this.defaults = defaults;
                    }
                    if let Some(mut list_prefs) = list_prefs {
                        let legacy = std::mem::take(&mut list_prefs.legacy_saved_messages);
                        this.list_prefs = list_prefs;
                        if saved_messages.is_none() && !legacy.is_empty() {
                            this.update_saved_messages(|saved| *saved = legacy, cx);
                            this.update_list_prefs(|_| {}, cx);
                        }
                    }
                    if let Some(saved_messages) = saved_messages {
                        this.saved_messages = saved_messages;
                    }
                    for metadata in sessions {
                        if !this.sessions.iter().any(|known| known.id == metadata.id) {
                            this.sessions.push(metadata);
                        }
                    }
                    this.sort();
                    cx.notify();
                })
                .log_err();
            }
        });
        self.load_task = Some(load.shared());
    }

    /// Waits for the saved chat list, which may still be loading at startup.
    pub fn open_saved_session(
        &mut self,
        id: SharedString,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<AgentSession>>> {
        let loaded = self.load_task.clone();
        cx.spawn(async move |this, cx| {
            if let Some(loaded) = loaded {
                loaded.await;
            }
            this.update(cx, |this, cx| this.open_session(&id, cx))?
                .await
        })
    }

    fn prune_unloaded_profiles(&mut self, cx: &mut Context<Self>) {
        self.registry = agent_spi::agent_registry(cx);
        self.harnesses.retain(|id, _| self.registry.contains(id));
        self.catalogs.retain(|id, _| self.registry.contains(id));
        self.accounts.retain(|id, _| self.registry.contains(id));
        self.plan_usage.retain(|id, _| self.registry.contains(id));
        self.commands
            .retain(|(id, _), _| self.registry.contains(id));
        self.skills.retain(|(id, _), _| self.registry.contains(id));
        let unloaded_live: Vec<_> = self
            .live
            .values()
            .filter(|session| !self.registry.contains(session.read(cx).kind()))
            .cloned()
            .collect();
        for session in unloaded_live {
            session.update(cx, |session, cx| session.stop(cx));
        }
        cx.notify();
    }

    pub fn languages(&self) -> &Arc<LanguageRegistry> {
        &self.languages
    }

    fn new_chat_settings(&self, kind: &AgentProfileId, cx: &App) -> RunSettings {
        let mut settings = self.defaults.get(kind).cloned().unwrap_or_default();
        let chat_settings = AgentChatSettings::get_global(cx);
        if let Some(effort) = chat_settings.default_effort {
            settings.reasoning = Some(effort);
            if let Some(reasoning) = self
                .models_discovered(kind)
                .and_then(|models| reasoning_for_model(&settings, models))
            {
                settings.reasoning = reasoning;
            }
        }
        settings.permission = chat_settings.default_permission(kind);
        settings
    }

    pub(crate) fn remember_settings(
        &mut self,
        kind: AgentProfileId,
        settings: RunSettings,
        cx: &mut Context<Self>,
    ) {
        if self.defaults.get(&kind) == Some(&settings) {
            return;
        }
        self.defaults.insert(kind, settings);
        let defaults = self.defaults.clone();
        let storage = self.storage.clone();
        let previous_save = std::mem::replace(&mut self.save_defaults_task, Task::ready(()));
        self.save_defaults_task = cx.background_spawn(async move {
            previous_save.await;
            storage.save_defaults(&defaults).await.log_err();
        });
    }

    pub fn sessions_in(&self, roots: &[PathBuf], cx: &App) -> Vec<SessionSummary> {
        let all_projects = self.list_prefs.all_projects;
        let mut summaries: Vec<SessionSummary> = self
            .sessions
            .iter()
            .filter(|metadata| all_projects || metadata.is_in(roots))
            .map(|metadata| {
                let live = self.live.get(&metadata.id).map(|session| session.read(cx));
                SessionSummary {
                    id: metadata.id.clone(),
                    kind: metadata.kind.clone(),
                    title: display_title(&metadata.title),
                    created_at: metadata.created_at,
                    updated_at: metadata.updated_at,
                    working: live.is_some_and(|session| session.is_working()),
                    needs_input: live.is_some_and(|session| !session.pending_questions.is_empty()),
                    pinned: metadata.pinned,
                    parent_id: metadata.parent_id.clone(),
                    side_chat: metadata.side_chat,
                    outcome: metadata.outcome,
                    unseen: metadata.unseen,
                    project_root: metadata.project_root().to_path_buf(),
                    branch: metadata.branch.clone(),
                    native_session_id: metadata.native_session_id.clone(),
                }
            })
            .collect();
        if self.list_prefs.sort == ChatSort::Created {
            summaries.sort_by_key(|summary| std::cmp::Reverse(summary.created_at));
        }
        summaries
    }

    pub fn sessions_metadata(&self) -> impl Iterator<Item = &SessionMetadata> {
        self.sessions.iter()
    }

    pub fn list_prefs(&self) -> &ChatListPrefs {
        &self.list_prefs
    }

    pub fn update_list_prefs(
        &mut self,
        change: impl FnOnce(&mut ChatListPrefs),
        cx: &mut Context<Self>,
    ) {
        change(&mut self.list_prefs);
        let prefs = self.list_prefs.clone();
        let storage = self.storage.clone();
        let previous_save = std::mem::replace(&mut self.save_list_prefs_task, Task::ready(()));
        self.save_list_prefs_task = cx.background_spawn(async move {
            previous_save.await;
            storage.save_list_prefs(&prefs).await.log_err();
        });
        cx.notify();
    }

    pub fn saved_messages(&self) -> &[SavedMessage] {
        &self.saved_messages
    }

    pub fn saved_text(&self, chat_id: &str, entry: usize) -> Option<&str> {
        self.saved_messages
            .iter()
            .find(|saved| saved.chat_id == chat_id && saved.entry == entry)
            .map(|saved| saved.text.as_str())
    }

    fn update_saved_messages(
        &mut self,
        change: impl FnOnce(&mut Vec<SavedMessage>),
        cx: &mut Context<Self>,
    ) {
        change(&mut self.saved_messages);
        let saved = self.saved_messages.clone();
        let storage = self.storage.clone();
        let previous_save = std::mem::replace(&mut self.save_saved_messages_task, Task::ready(()));
        self.save_saved_messages_task = cx.background_spawn(async move {
            previous_save.await;
            storage.save_saved_messages(&saved).await.log_err();
        });
        cx.notify();
    }

    pub fn toggle_saved_message(
        &mut self,
        chat_id: &str,
        entry: usize,
        text: String,
        from_agent: bool,
        cx: &mut Context<Self>,
    ) {
        let saved = self.saved_text(chat_id, entry) == Some(text.as_str());
        self.update_saved_messages(
            |saved_messages| {
                saved_messages
                    .retain(|message| !(message.chat_id == chat_id && message.entry == entry));
                if !saved {
                    saved_messages.push(SavedMessage {
                        chat_id: chat_id.to_string(),
                        entry,
                        text,
                        from_agent,
                        saved_at: now(),
                    });
                }
            },
            cx,
        );
    }

    pub fn update_session_metadata(
        &mut self,
        id: &str,
        change: impl FnOnce(&mut SessionMetadata),
        cx: &mut Context<Self>,
    ) {
        if let Some(session) = self.loaded_session(id) {
            session.update(cx, |session, cx| session.update_metadata(change, cx));
            return;
        }
        let Some(metadata) = self.sessions.iter_mut().find(|metadata| metadata.id == id) else {
            return;
        };
        change(metadata);
        let metadata = metadata.clone();
        let storage = self.storage.clone();
        let previous_write = self
            .metadata_writes
            .remove(&metadata.id)
            .unwrap_or_else(|| Task::ready(()));
        let write = cx.background_spawn(async move {
            previous_write.await;
            storage
                .append_or_save(&metadata, SessionDelta::metadata_only())
                .await
                .log_err();
        });
        self.metadata_writes.insert(id.to_string(), write);
        self.sort();
        cx.notify();
    }

    pub fn rename_session(&mut self, id: &str, title: String, cx: &mut Context<Self>) {
        let title = title.trim().to_string();
        if title.is_empty() {
            return;
        }
        self.update_session_metadata(id, |metadata| metadata.title = title, cx);
    }

    pub fn set_pinned(&mut self, id: &str, pinned: bool, cx: &mut Context<Self>) {
        self.update_session_metadata(id, |metadata| metadata.pinned = pinned, cx);
    }

    pub fn fork_session(
        &mut self,
        id: &str,
        side_chat: bool,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<AgentSession>>> {
        let opening = self.open_session(id, cx);
        cx.spawn(async move |this, cx| {
            let parent = opening.await?;
            this.update(cx, |this, cx| {
                let (parent_metadata, mut entries, parent_working) =
                    parent.read_with(cx, |parent, cx| {
                        let mut entries = parent.transcript.serialize(cx);
                        if parent.is_working()
                            && let Some(last_user) = entries
                                .iter()
                                .rposition(|entry| matches!(entry, SerializedEntry::User { .. }))
                        {
                            entries.truncate(last_user);
                        }
                        (parent.metadata.clone(), entries, parent.is_working())
                    });
                let mut metadata = SessionMetadata::new(
                    parent_metadata.kind.clone(),
                    parent_metadata.cwd.clone(),
                    parent_metadata.settings.clone(),
                );
                metadata.parent_id = Some(parent_metadata.id.clone());
                metadata.settings.permission = parent_metadata.settings.permission;
                metadata.side_chat = side_chat;
                metadata.project_root = parent_metadata.project_root.clone();
                metadata.branch = parent_metadata.branch.clone();
                metadata.fork_context = fork_context(&entries);
                if !parent_working {
                    metadata.fork_source = parent_metadata.native_session_id.clone();
                }
                let parent_title = if parent_metadata.title.is_empty() {
                    NEW_CHAT_TITLE.to_string()
                } else {
                    parent_metadata.title.clone()
                };
                let template = if side_chat {
                    entries.clear();
                    SIDE_CHAT_NOTICE
                } else {
                    metadata.title = fork_title(&parent_metadata.title, &this.sessions);
                    FORKED_NOTICE
                };
                let notice = i18n::format(
                    SharedString::new_static(template),
                    &[("title", &parent_title)],
                );
                entries.push(SerializedEntry::Notice {
                    text: notice.to_string(),
                    is_error: false,
                });
                Ok(this.insert_session(metadata, SavedTranscript::EntriesOnly(entries), cx))
            })?
        })
    }

    fn insert_session(
        &mut self,
        metadata: SessionMetadata,
        saved: SavedTranscript,
        cx: &mut Context<Self>,
    ) -> Entity<AgentSession> {
        let languages = self.languages.clone();
        let storage = self.storage.clone();
        let (harness, agent_loop) = self.harness_and_loop(&metadata.kind);
        let session = cx.new(|cx| {
            let mut session = AgentSession::new(
                storage,
                harness,
                agent_loop,
                metadata.clone(),
                saved,
                languages,
                cx,
            );
            session.touch(cx);
            session
        });
        self.sessions.push(metadata);
        self.sort();
        self.track(session.clone(), cx);
        session
    }

    /// Chats the agent's own app saved for `cwd`, minus the ones Wu runs itself.
    pub fn external_sessions(
        &mut self,
        kind: &AgentProfileId,
        cwd: PathBuf,
        cx: &mut Context<Self>,
    ) -> Task<Result<Vec<ExternalSession>>> {
        let harness = self.harness(kind);
        let listing = spawn_agent_work(cx, async move { harness.external_sessions(&cwd).await });
        cx.spawn(async move |this, cx| {
            let sessions = listing.await??;
            this.read_with(cx, |this, _| {
                let own: HashSet<&str> = this
                    .sessions
                    .iter()
                    .filter_map(|metadata| metadata.native_session_id.as_deref())
                    .collect();
                sessions
                    .into_iter()
                    .filter(|session| !own.contains(session.id.as_str()))
                    .collect()
            })
        })
    }

    /// The agent copies the saved chat on the first message, so the original stays as it was.
    pub fn continue_external(
        &mut self,
        kind: AgentProfileId,
        cwd: PathBuf,
        external: ExternalSession,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<AgentSession>>> {
        let harness = self.harness(&kind);
        let label = self.registry.display_name(&kind);
        let history = spawn_agent_work(cx, {
            let cwd = cwd.clone();
            let id = external.id.clone();
            async move { harness.external_history(&cwd, &id).await }
        });
        cx.spawn(async move |this, cx| {
            let events = history.await??;
            this.update(cx, |this, cx| {
                let settings = this.new_chat_settings(&kind, cx);
                let mut metadata = SessionMetadata::new(kind, cwd, settings);
                metadata.title = agent_title(&external.title);
                metadata.fork_source = Some(external.id);
                let session =
                    this.insert_session(metadata, SavedTranscript::EntriesOnly(Vec::new()), cx);
                session.update(cx, |session, cx| {
                    session.load_external_history(events, label.to_string(), cx)
                });
                session
            })
        })
    }

    pub fn create_session(
        &mut self,
        kind: AgentProfileId,
        cwd: PathBuf,
        cx: &mut Context<Self>,
    ) -> Entity<AgentSession> {
        self.create_session_in(kind, cwd, None, None, cx)
    }

    pub fn create_session_in(
        &mut self,
        kind: AgentProfileId,
        cwd: PathBuf,
        project_root: Option<PathBuf>,
        branch: Option<String>,
        cx: &mut Context<Self>,
    ) -> Entity<AgentSession> {
        let settings = self.new_chat_settings(&kind, cx);
        let mut metadata = SessionMetadata::new(kind.clone(), cwd, settings);
        metadata.project_root = project_root.filter(|root| *root != metadata.cwd);
        metadata.branch = branch;
        let languages = self.languages.clone();
        let storage = self.storage.clone();
        let (harness, agent_loop) = self.harness_and_loop(&kind);
        let session = cx.new(|cx| {
            AgentSession::new(
                storage,
                harness,
                agent_loop,
                metadata.clone(),
                SavedTranscript::EntriesOnly(Vec::new()),
                languages,
                cx,
            )
        });
        self.sessions.push(metadata);
        self.sort();
        self.track(session.clone(), cx);
        session
    }

    pub fn open_session(
        &mut self,
        id: &str,
        cx: &mut Context<Self>,
    ) -> Task<Result<Entity<AgentSession>>> {
        if let Some(session) = self.loaded_session(id) {
            return Task::ready(Ok(session));
        }
        let Some(metadata) = self
            .sessions
            .iter()
            .find(|metadata| metadata.id == id)
            .cloned()
        else {
            return Task::ready(Err(anyhow::anyhow!("chat {id} not found")));
        };
        let storage = self.storage.clone();
        cx.spawn(async move |this, cx| {
            let session_id = metadata.id.clone();
            let entries = cx
                .background_spawn({
                    let storage = storage.clone();
                    async move { storage.load_transcript(&session_id).await }
                })
                .await?;
            this.update(cx, |this, cx| {
                if let Some(session) = this.loaded_session(&metadata.id) {
                    return Ok(session);
                }
                if !this.sessions.iter().any(|known| known.id == metadata.id) {
                    anyhow::bail!("chat {} was deleted", metadata.id);
                }
                let languages = this.languages.clone();
                let (harness, agent_loop) = this.harness_and_loop(&metadata.kind);
                let pending_write = this.metadata_writes.remove(&metadata.id);
                let session = cx.new(|cx| {
                    let mut session = AgentSession::new(
                        storage, harness, agent_loop, metadata, entries, languages, cx,
                    );
                    if let Some(pending_write) = pending_write {
                        session.save_metadata_task = pending_write;
                    }
                    session
                });
                this.track(session.clone(), cx);
                Ok(session)
            })?
        })
    }

    pub fn delete_session(&mut self, id: &str, cx: &mut Context<Self>) {
        let session = self
            .live
            .remove(id)
            .or_else(|| self.released.remove(id)?.upgrade());
        let mut pending_writes = session
            .map(|session| session.update(cx, |session, cx| session.close_for_deletion(cx)))
            .unwrap_or_default();
        pending_writes.extend(self.metadata_writes.remove(id));
        self.sessions.retain(|metadata| metadata.id != id);
        if self
            .saved_messages
            .iter()
            .any(|message| message.chat_id == id)
        {
            self.update_saved_messages(|saved| saved.retain(|message| message.chat_id != id), cx);
        }
        let id = id.to_string();
        let storage = self.storage.clone();
        cx.background_spawn(async move {
            futures::future::join_all(pending_writes).await;
            storage.delete_session(&id).await.log_err();
        })
        .detach();
        cx.notify();
    }

    fn track(&mut self, session: Entity<AgentSession>, cx: &mut Context<Self>) {
        let id = session.read(cx).metadata.id.clone();
        let mut listed = session.read(cx).listed_state();
        cx.observe(&session, move |this, session, cx| {
            this.keep_loaded_while_needed(&session, cx);
            let now_listed = session.read(cx).listed_state();
            if now_listed != listed {
                listed = now_listed;
                cx.notify();
            }
        })
        .detach();
        cx.subscribe(&session, |this, session, event, cx| match event {
            SessionEvent::MetadataChanged => {
                this.keep_loaded_while_needed(&session, cx);
                let metadata = session.read(cx).metadata.clone();
                // A native fork copies the parent as it is at the fork's first run, so it must not have moved on.
                let stale_forks: Vec<String> = this
                    .sessions
                    .iter()
                    .filter(|fork| {
                        fork.parent_id.as_deref() == Some(metadata.id.as_str())
                            && fork.fork_source.is_some()
                            && fork.native_session_id.is_none()
                            && metadata.updated_at >= fork.created_at
                    })
                    .map(|fork| fork.id.clone())
                    .collect();
                if let Some(known) = this
                    .sessions
                    .iter_mut()
                    .find(|known| known.id == metadata.id)
                {
                    *known = metadata;
                }
                for fork in stale_forks {
                    this.update_session_metadata(&fork, |fork| fork.fork_source = None, cx);
                }
                this.sort();
                cx.notify();
            }
            SessionEvent::SettingsChanged => {
                let session = session.read(cx);
                let (kind, settings) = (session.kind().clone(), session.settings().clone());
                this.remember_settings(kind, settings, cx);
            }
            SessionEvent::Finished { errored } => {
                let id = session.read(cx).metadata.id.clone();
                cx.emit(StoreEvent::SessionFinished {
                    id,
                    errored: *errored,
                });
            }
            SessionEvent::NeedsInput => {
                let id = session.read(cx).metadata.id.clone();
                cx.emit(StoreEvent::SessionNeedsInput { id });
            }
            SessionEvent::CommandsReported(commands) => {
                let session = session.read(cx);
                let key = (session.kind().clone(), session.metadata.cwd.clone());
                let catalog = this.commands.entry(key).or_default();
                catalog.commands = commands.clone();
                catalog.error = None;
                catalog.loaded = true;
                catalog.fetched_at = Some(Instant::now());
                cx.notify();
            }
        })
        .detach();
        self.released.remove(&id);
        self.live.insert(id, session);
        self.watch_idle_sessions(cx);
        cx.notify();
    }

    fn sort(&mut self) {
        self.sessions
            .sort_by_key(|metadata| std::cmp::Reverse(metadata.updated_at));
    }
}
