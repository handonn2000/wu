use std::{
    path::{Path, PathBuf},
    sync::Arc,
    time::{Duration, Instant},
};

use agent_harness::{AgentProfileId, Harness, Model, SlashCommand, usage::PlanUsage};
use agent_spi::AgentLoop;
use collections::HashMap;
use gpui::{Context, SharedString, Task};
use i18n::t;
use util::ResultExt as _;

use super::{
    CATALOG_REFRESH_INTERVAL, USAGE_FORCED_MIN_INTERVAL, USAGE_REFRESH_INTERVAL,
    storage::{AGENT_UPDATE_INTERVAL, agent_updates_path, claim_update_attempt_with_gate},
    store::{AgentStore, shell_env_is_loaded, spawn_agent_work},
};

const AGENT_UPDATE_STATUS_SHOWN_FOR: Duration = Duration::from_secs(10);

#[derive(Clone)]
pub enum AgentUpdateStatus {
    Updating,
    Finished(SharedString),
    Failed {
        message: SharedString,
        reason: SharedString,
    },
}

pub(super) struct AgentUpdate {
    pub(super) status: Option<AgentUpdateStatus>,
    pub(super) checked_at: Instant,
    pub(super) _task: Task<()>,
}

#[derive(Default)]
pub(super) struct ModelCatalog {
    pub(super) models: Vec<Model>,
    pub(super) fallback: Vec<Model>,
    pub(super) loaded: bool,
    pub(super) _task: Option<Task<()>>,
}

#[derive(Default)]
pub struct AccountsState {
    pub accounts: Vec<agent_harness::accounts::Account>,
    pub usage: HashMap<String, std::result::Result<PlanUsage, String>>,
    pub error: Option<SharedString>,
    pub loading: bool,
    pub switching: Option<String>,
    pub(super) _listing: Option<Task<()>>,
    pub(super) _activation: Option<Task<()>>,
}

fn accounts_dir() -> PathBuf {
    paths::data_dir().clone()
}

#[derive(Default)]
pub struct SkillCatalog {
    pub skills: Vec<agent_harness::Skill>,
    pub loaded: bool,
    pub(super) fetched_at: Option<Instant>,
    pub(super) _task: Option<Task<()>>,
}

#[derive(Default)]
pub struct CommandCatalog {
    pub commands: Vec<SlashCommand>,
    pub loaded: bool,
    pub error: Option<SharedString>,
    pub(super) fetched_at: Option<Instant>,
    pub(super) _task: Option<Task<()>>,
}

impl CommandCatalog {
    pub fn is_loading(&self) -> bool {
        self._task.is_some()
    }
}

#[derive(Default)]
pub struct PlanUsageState {
    pub usage: Option<PlanUsage>,
    pub error: Option<SharedString>,
    pub loading: bool,
    pub(super) fetched_at: Option<Instant>,
    pub(super) _task: Option<Task<()>>,
}

impl AgentStore {
    pub(crate) fn harness(&mut self, kind: &AgentProfileId) -> Arc<dyn Harness> {
        if !self.registry.contains(kind) {
            self.harnesses.remove(kind);
            return Arc::new(agent_harness::profiles::UnavailableHarness(kind.clone()));
        }
        self.harnesses
            .entry(kind.clone())
            .or_insert_with(|| {
                self.registry.instantiate_harness(kind).unwrap_or_else(|| {
                    Arc::new(agent_harness::profiles::UnavailableHarness(kind.clone()))
                })
            })
            .clone()
    }

    pub(super) fn harness_and_loop(
        &mut self,
        kind: &AgentProfileId,
    ) -> (Arc<dyn Harness>, Arc<dyn AgentLoop>) {
        let harness = self.harness(kind);
        let agent_loop = self.registry.instantiate_loop(kind, harness.clone());
        (harness, agent_loop)
    }

    pub fn models(&self, kind: &AgentProfileId) -> &[Model] {
        match self.catalogs.get(kind) {
            Some(catalog) if !catalog.models.is_empty() => &catalog.models,
            Some(catalog) => &catalog.fallback,
            None => &[],
        }
    }

    /// The catalog plus models chats used that it doesn't list, so a switch away can be undone.
    pub fn picker_models(&self, kind: &AgentProfileId, selected: Option<&str>) -> Vec<Model> {
        let mut models = self.models(kind).to_vec();
        let remembered = self.unlisted_models.get(kind).into_iter().flatten();
        for id in selected.into_iter().chain(remembered.map(String::as_str)) {
            if agent_harness::view::selected_catalog_model(&models, Some(id)).is_none() {
                models.push(Model {
                    id: id.to_owned(),
                    label: id.to_owned(),
                    description: None,
                    reasoning_levels: Vec::new(),
                    options: Vec::new(),
                });
            }
        }
        models
    }

    pub fn remember_unlisted_model(&mut self, kind: &AgentProfileId, id: &str) {
        if agent_harness::view::selected_catalog_model(self.models(kind), Some(id)).is_some() {
            return;
        }
        let remembered = self.unlisted_models.entry(kind.clone()).or_default();
        if !remembered.iter().any(|remembered| remembered == id) {
            remembered.push(id.to_owned());
        }
    }

    pub(crate) fn discovered_models(&self, kind: &AgentProfileId) -> Option<&[Model]> {
        self.catalogs
            .get(kind)
            .filter(|catalog| catalog.loaded)
            .map(|catalog| catalog.models.as_slice())
    }

    pub fn models_discovered(&self, kind: &AgentProfileId) -> Option<&[Model]> {
        self.catalogs
            .get(kind)
            .filter(|catalog| catalog.loaded && !catalog.models.is_empty())
            .map(|catalog| catalog.models.as_slice())
    }

    pub fn ensure_models(&mut self, kind: AgentProfileId, cx: &mut Context<Self>) {
        let harness = self.harness(&kind);
        let label = self.registry.display_name(&kind);
        let env_loaded = shell_env_is_loaded(cx);
        let catalog = self.catalogs.entry(kind.clone()).or_default();
        if catalog.fallback.is_empty() && env_loaded {
            catalog.fallback = harness.fallback_models();
        }
        if catalog.loaded || catalog._task.is_some() {
            return;
        }
        let discovery = spawn_agent_work(cx, async move { harness.models().await });
        let task = cx.spawn({
            let kind = kind.clone();
            async move |this, cx| {
                let models = match discovery.await {
                    Ok(Ok(models)) => {
                        log::info!(
                            "{} model discovery found {} models, starting with {:?}",
                            label,
                            models.len(),
                            models.first().map(|model| &model.id)
                        );
                        models
                    }
                    Ok(Err(error)) => {
                        log::info!("{} model discovery failed: {error}", label);
                        Vec::new()
                    }
                    Err(error) => {
                        log::error!("{} model discovery stopped: {error}", label);
                        Vec::new()
                    }
                };
                this.update(cx, |this, cx| {
                    let fallback = this.harness(&kind).fallback_models();
                    let catalog = this.catalogs.entry(kind).or_default();
                    catalog.fallback = fallback;
                    catalog.loaded = !models.is_empty();
                    catalog.models = models;
                    catalog._task = None;
                    cx.notify();
                })
                .log_err();
            }
        });
        if let Some(catalog) = self.catalogs.get_mut(&kind) {
            catalog._task = Some(task);
        }
    }

    pub fn skills(&self, kind: &AgentProfileId, cwd: &Path) -> Option<&SkillCatalog> {
        self.skills.get(&(kind.clone(), cwd.to_path_buf()))
    }

    pub fn refresh_skills(&mut self, kind: AgentProfileId, cwd: PathBuf, cx: &mut Context<Self>) {
        let key = (kind.clone(), cwd.clone());
        if self.skills.get(&key).is_some_and(|catalog| {
            catalog._task.is_some()
                || catalog
                    .fetched_at
                    .is_some_and(|fetched_at| fetched_at.elapsed() < CATALOG_REFRESH_INTERVAL)
        }) {
            return;
        }
        let harness = self.harness(&kind);
        let label = self.registry.display_name(&kind);
        let discovery = spawn_agent_work(cx, async move { harness.skills(&cwd).await });
        let task = cx.spawn({
            let key = key.clone();
            async move |this, cx| {
                let skills = match discovery.await {
                    Ok(Ok(skills)) => skills,
                    Ok(Err(error)) => {
                        log::info!("{} skill discovery failed: {error}", label);
                        Vec::new()
                    }
                    Err(error) => {
                        log::error!("{} skill discovery stopped: {error}", label);
                        Vec::new()
                    }
                };
                this.update(cx, |this, cx| {
                    let catalog = this.skills.entry(key).or_default();
                    catalog._task = None;
                    catalog.loaded = true;
                    catalog.fetched_at = Some(Instant::now());
                    catalog.skills = skills;
                    cx.notify();
                })
                .log_err();
            }
        });
        self.skills.entry(key).or_default()._task = Some(task);
    }

    pub fn commands(&self, kind: &AgentProfileId, cwd: &Path) -> Option<&CommandCatalog> {
        self.commands.get(&(kind.clone(), cwd.to_path_buf()))
    }

    pub fn refresh_commands(&mut self, kind: AgentProfileId, cwd: PathBuf, cx: &mut Context<Self>) {
        let key = (kind.clone(), cwd.clone());
        if self.commands.get(&key).is_some_and(|catalog| {
            catalog.is_loading()
                || catalog
                    .fetched_at
                    .is_some_and(|fetched_at| fetched_at.elapsed() < CATALOG_REFRESH_INTERVAL)
        }) {
            return;
        }
        let harness = self.harness(&kind);
        let label = self.registry.display_name(&kind);
        let discovery = spawn_agent_work(cx, async move { harness.commands(&cwd).await });
        let task = cx.spawn({
            let key = key.clone();
            async move |this, cx| {
                let result = match discovery.await {
                    Ok(result) => result.map_err(|error| error.to_string()),
                    Err(error) => Err(error.to_string()),
                };
                this.update(cx, |this, cx| {
                    let catalog = this.commands.entry(key).or_default();
                    catalog._task = None;
                    catalog.loaded = true;
                    catalog.fetched_at = Some(Instant::now());
                    match result {
                        Ok(commands) => {
                            catalog.commands = commands;
                            catalog.error = None;
                        }
                        Err(error) => {
                            log::info!("{} command discovery failed: {error}", label);
                            catalog.error = Some(error.into());
                        }
                    }
                    cx.notify();
                })
                .log_err();
            }
        });
        self.commands.entry(key).or_default()._task = Some(task);
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn skip_plan_usage(&mut self) {
        for kind in self.registry.profile_ids() {
            self.plan_usage.entry(kind).or_default().loading = true;
        }
    }

    pub fn accounts(&self, kind: &AgentProfileId) -> Option<&AccountsState> {
        self.accounts.get(kind)
    }

    pub fn refresh_accounts(&mut self, kind: &AgentProfileId, cx: &mut Context<Self>) {
        if !self.registry.has_plan_usage(kind) {
            return;
        }
        let Some(provider) = self.registry.quota_provider(kind) else {
            self.accounts.entry(kind.clone()).or_default().error =
                Some(t!("Account provider unavailable"));
            cx.notify();
            return;
        };
        let state = self.accounts.entry(kind.clone()).or_default();
        if state.loading {
            return;
        }
        state.loading = true;
        let listing = spawn_agent_work(cx, {
            let provider = provider.clone();
            async move { provider.list_accounts(&accounts_dir()).await }
        });
        let http = cx.http_client();
        let task = cx.spawn({
            let kind = kind.clone();
            async move |this, cx| {
                let accounts = match listing.await {
                    Ok(result) => result,
                    Err(error) => Err(error.to_string()),
                };
                let others: Vec<String> = accounts
                    .as_ref()
                    .map(|accounts| {
                        accounts
                            .iter()
                            .filter(|account| !account.active)
                            .map(|account| account.id.clone())
                            .collect()
                    })
                    .unwrap_or_default();
                this.update(cx, |this, cx| {
                    let state = this.accounts.entry(kind.clone()).or_default();
                    state.loading = false;
                    match accounts {
                        Ok(accounts) => {
                            state.accounts = accounts;
                            state.error = None;
                        }
                        Err(error) => state.error = Some(error.into()),
                    }
                    cx.notify();
                })
                .log_err();
                for account_id in others {
                    let usage = {
                        let account_id = account_id.clone();
                        let provider = provider.clone();
                        let http = http.clone();
                        let Ok(request) = this.update(cx, |_, cx| {
                            spawn_agent_work(cx, async move {
                                provider
                                    .fetch_plan_usage(Some(&account_id), &accounts_dir(), http)
                                    .await
                            })
                        }) else {
                            return;
                        };
                        request
                            .await
                            .map_err(|error| error.to_string())
                            .and_then(|result| result)
                    };
                    this.update(cx, |this, cx| {
                        this.accounts
                            .entry(kind.clone())
                            .or_default()
                            .usage
                            .insert(account_id, usage);
                        cx.notify();
                    })
                    .log_err();
                }
            }
        });
        if let Some(state) = self.accounts.get_mut(kind) {
            state._listing = Some(task);
        }
        cx.notify();
    }

    pub fn activate_account(
        &mut self,
        kind: &AgentProfileId,
        account_id: String,
        cx: &mut Context<Self>,
    ) {
        let Some(provider) = self.registry.quota_provider(kind) else {
            self.accounts.entry(kind.clone()).or_default().error =
                Some(t!("Account provider unavailable"));
            cx.notify();
            return;
        };
        let state = self.accounts.entry(kind.clone()).or_default();
        if state.switching.is_some() {
            return;
        }
        state.switching = Some(account_id.clone());
        let activation = spawn_agent_work(cx, async move {
            provider
                .activate_account(&account_id, &accounts_dir())
                .await
        });
        let task = cx.spawn({
            let kind = kind.clone();
            async move |this, cx| {
                let result = match activation.await {
                    Ok(result) => result,
                    Err(error) => Err(error.to_string()),
                };
                this.update(cx, |this, cx| {
                    let state = this.accounts.entry(kind.clone()).or_default();
                    state.switching = None;
                    if let Err(error) = result {
                        state.error = Some(error.into());
                    }
                    if let Some(usage) = this.plan_usage.get_mut(&kind) {
                        usage.fetched_at = None;
                    }
                    if let Some(catalog) = this.catalogs.get_mut(&kind) {
                        catalog.loaded = false;
                    }
                    this.refresh_plan_usage(&kind, true, cx);
                    this.ensure_models(kind.clone(), cx);
                    this.refresh_accounts(&kind, cx);
                })
                .log_err();
            }
        });
        if let Some(state) = self.accounts.get_mut(kind) {
            state._activation = Some(task);
        }
        cx.notify();
    }

    pub fn agent_update(&self, kind: &AgentProfileId) -> Option<&AgentUpdateStatus> {
        self.agent_updates.get(kind)?.status.as_ref()
    }

    pub fn update_agent_if_due(&mut self, kind: &AgentProfileId, cx: &mut Context<Self>) {
        if self
            .agent_updates
            .get(kind)
            .is_some_and(|update| update.checked_at.elapsed() < AGENT_UPDATE_INTERVAL)
        {
            return;
        }
        let harness = self.harness(kind);
        let label = self.registry.display_name(kind);
        let attempts = agent_updates_path(&self.directory);
        let gate = self.update_attempt_gate.clone();
        let claim = spawn_agent_work(cx, {
            let harness = harness.clone();
            let kind = kind.clone();
            async move {
                let args = harness.update_args();
                let executable = harness.executable_path().filter(|_| !args.is_empty())?;
                claim_update_attempt_with_gate(&gate, &attempts, &kind)
                    .then_some((executable, args))
            }
        });
        let task = cx.spawn({
            let kind = kind.clone();
            async move |this, cx| {
                let Ok(Some((executable, args))) = claim.await else {
                    return;
                };
                let Some(run) = this
                    .update(cx, |this, cx| {
                        this.set_agent_update(&kind, Some(AgentUpdateStatus::Updating), cx);
                        spawn_agent_work(
                            cx,
                            agent_harness::update::update_cli(executable, args, move || {
                                harness.executable_path()
                            }),
                        )
                    })
                    .log_err()
                else {
                    return;
                };
                let failed = |reason: String| AgentUpdateStatus::Failed {
                    message: t!("Couldn't update {agent}", agent = label),
                    reason: reason.into(),
                };
                let status = match run.await {
                    Ok(Ok(agent_harness::update::UpdateOutcome::Updated(Some(version)))) => {
                        AgentUpdateStatus::Finished(t!(
                            "{agent} updated to {version}",
                            agent = label,
                            version = version
                        ))
                    }
                    Ok(Ok(agent_harness::update::UpdateOutcome::Updated(None))) => {
                        AgentUpdateStatus::Finished(t!("{agent} updated", agent = label))
                    }
                    Ok(Ok(agent_harness::update::UpdateOutcome::UpToDate)) => {
                        AgentUpdateStatus::Finished(t!("{agent} is up to date", agent = label))
                    }
                    Ok(Err(error)) => failed(error.0),
                    Err(error) => failed(error.to_string()),
                };
                this.update(cx, |this, cx| {
                    this.set_agent_update(&kind, Some(status), cx)
                })
                .log_err();
                cx.background_executor()
                    .timer(AGENT_UPDATE_STATUS_SHOWN_FOR)
                    .await;
                this.update(cx, |this, cx| this.set_agent_update(&kind, None, cx))
                    .log_err();
            }
        });
        self.agent_updates.insert(
            kind.clone(),
            AgentUpdate {
                status: None,
                checked_at: Instant::now(),
                _task: task,
            },
        );
    }

    fn set_agent_update(
        &mut self,
        kind: &AgentProfileId,
        status: Option<AgentUpdateStatus>,
        cx: &mut Context<Self>,
    ) {
        if let Some(update) = self.agent_updates.get_mut(kind) {
            update.status = status;
            cx.notify();
        }
    }

    pub fn plan_usage(&self, kind: &AgentProfileId) -> Option<&PlanUsageState> {
        self.plan_usage.get(kind)
    }

    pub fn refresh_plan_usage(
        &mut self,
        kind: &AgentProfileId,
        force: bool,
        cx: &mut Context<Self>,
    ) {
        if !self.registry.has_plan_usage(kind) {
            return;
        }
        let Some(provider) = self.registry.quota_provider(kind) else {
            self.plan_usage.entry(kind.clone()).or_default().error =
                Some(t!("Usage provider unavailable"));
            cx.notify();
            return;
        };
        let state = self.plan_usage.entry(kind.clone()).or_default();
        let min_age = if force {
            USAGE_FORCED_MIN_INTERVAL
        } else {
            USAGE_REFRESH_INTERVAL
        };
        if state.loading
            || state
                .fetched_at
                .is_some_and(|fetched_at| fetched_at.elapsed() < min_age)
        {
            return;
        }
        state.loading = true;
        let http = cx.http_client();
        let request = spawn_agent_work(cx, async move {
            provider.fetch_plan_usage(None, &accounts_dir(), http).await
        });
        let task = cx.spawn({
            let kind = kind.clone();
            async move |this, cx| {
                let result = request
                    .await
                    .map_err(|error| error.to_string())
                    .and_then(|result| result);
                this.update(cx, |this, cx| {
                    let state = this.plan_usage.entry(kind).or_default();
                    state.loading = false;
                    state.fetched_at = Some(Instant::now());
                    state._task = None;
                    match result {
                        Ok(usage) => {
                            state.usage = Some(usage);
                            state.error = None;
                        }
                        Err(error) => state.error = Some(error.into()),
                    }
                    cx.notify();
                })
                .log_err();
            }
        });
        if let Some(state) = self.plan_usage.get_mut(kind) {
            state._task = Some(task);
        }
    }
}
