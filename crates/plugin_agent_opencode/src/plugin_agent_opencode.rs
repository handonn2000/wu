//! Drives `opencode serve` over HTTP + SSE (not ACP, whose turn end is unreliable in opencode 1.18).

mod discovery;
mod feed;
mod profile;
mod server;
mod session;
#[cfg(test)]
mod tests;
mod v2;

pub use profile::{OPENCODE_PLUGIN_ID, init};

pub const OPENCODE_PROFILE_ID: AgentProfileId = AgentProfileId::new_static("opencode");

agent_harness::declare_agent_profile_spellings!(agent_harness::AgentProfileSpellings {
    id: "opencode",
    stored_as: "opencode",
    aliases: &["open_code", "open-code"],
});

use session::*;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use i18n::{n, t};
use serde_json::{Value, json};
use tokio::sync::mpsc;

use agent_harness::model_context::{ModelContextExt as _, ModelContextSpec};
use agent_harness::{
    AgentEvent, AgentProfileId, DoneStatus, ExternalSession, Model, PermissionMode, ReasoningLevel,
    RunRequest, Skill, SkillRef, SlashCommand, SteeringMode, TurnSettings, UserInputAnswer,
    UserInputQuestion,
};
use agent_harness::{Harness, HarnessError, RunControls, Steer};
use discovery::{
    ProviderCatalog, REASONING_LEVELS, agent_option, command_names, commands_from_wire,
    context_windows, models_from_providers, pick_variant, skills_from_wire,
};
use feed::{
    ChildRun, PendingSpawn, SessionFeed, bind_child, context_usage_event, generated_title,
    map_questions, part_delta_events, part_snapshot_events, tag, task_completion,
};
use server::{BusMessage, Protocol, Server, ServerVersion, bus_task, post_error_message};

const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(300);
const RETRY_REPORT_ATTEMPT: u64 = 3;
const RETRY_ABORT_ATTEMPT: u64 = 8;
const DEFAULT_STALL_BOUND: Duration = Duration::from_secs(60);
const STALL_ENV: &str = "WU_OPENCODE_STALL_MS";
const COMMAND_CACHE_TTL: Duration = Duration::from_secs(120);
const LOOKUP_SERVER_IDLE: Duration = Duration::from_secs(180);
// opencode reads a folder's config once per process, so an old server answers with old commands.
const LOOKUP_SERVER_MAX_AGE: Duration = Duration::from_secs(600);
const UNSUPPORTED_FORM_MESSAGE: &str = "Wu can't show this kind of form, so it was skipped.";
pub const UNTITLED_CHAT: &str = n!("Untitled chat");

agent_harness::declare_agent_placeholder_title!(UNTITLED_CHAT);

fn stall_hint() -> i18n::SharedString {
    t!(
        "The model provider is likely unreachable or rejecting requests. Check the model/provider setup (`opencode auth list`, opencode.json) or the opencode log (~/.local/share/opencode/log)."
    )
}

const SEARCHED_PATHS: &str = "searched PATH, ~/.opencode/bin, ~/.local/bin, ~/.bun/bin, \
     ~/.npm-global/bin, /opt/homebrew/bin, /usr/local/bin, and fnm/nvm/volta/pnpm/bun install \
     dirs; set OPENCODE_EXECUTABLE to override";

fn startup_timeout() -> Duration {
    std::env::var(server::STARTUP_TIMEOUT_ENV)
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_STARTUP_TIMEOUT)
}

fn stall_bound() -> Option<Duration> {
    match std::env::var(STALL_ENV).map(|value| value.parse::<u64>()) {
        Ok(Ok(0)) => None,
        Ok(Ok(milliseconds)) => Some(Duration::from_millis(milliseconds)),
        _ => Some(DEFAULT_STALL_BOUND),
    }
}

fn resolve_opencode_executable() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os("OPENCODE_EXECUTABLE").filter(|path| !path.is_empty()) {
        return agent_harness::executable::validate_native_override(&PathBuf::from(path)).ok();
    }
    let mut extra = Vec::new();
    if let Some(home) = agent_harness::executable::home_dir() {
        extra.push(home.join(".opencode").join("bin").join("opencode"));
        extra.push(home.join(".local").join("bin").join("opencode"));
        extra.push(home.join(".bun").join("bin").join("opencode"));
        extra.push(home.join(".npm-global").join("bin").join("opencode"));
    }
    extra.push(PathBuf::from("/opt/homebrew/bin/opencode"));
    extra.push(PathBuf::from("/usr/local/bin/opencode"));
    agent_harness::executable::find_on_paths("opencode", extra)
}

const SESSION_RULE_PERMISSIONS: [&str; 4] = ["edit", "bash", "webfetch", "task"];

/// Permissions that must ask instead of being allowed silently; `task` gates subagents, which never inherit asks.
fn forced_asks(mode: PermissionMode) -> &'static [&'static str] {
    match mode {
        PermissionMode::Ask => &["edit", "bash", "webfetch", "task"],
        PermissionMode::AcceptEdits => &["bash", "webfetch", "task"],
        _ => &[],
    }
}

fn auto_approves(mode: PermissionMode, permission: &str) -> bool {
    match mode {
        PermissionMode::FullAccess => true,
        PermissionMode::AcceptEdits => permission == "edit",
        _ => false,
    }
}

fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let text: Vec<char> = text.chars().collect();
    let (mut pattern_index, mut text_index) = (0, 0);
    let mut backtrack: Option<(usize, usize)> = None;
    while text_index < text.len() {
        match pattern.get(pattern_index) {
            Some('*') => {
                backtrack = Some((pattern_index, text_index));
                pattern_index += 1;
            }
            Some(&character) if character == '?' || character == text[text_index] => {
                pattern_index += 1;
                text_index += 1;
            }
            _ => match backtrack {
                Some((star, matched)) => {
                    pattern_index = star + 1;
                    text_index = matched + 1;
                    backtrack = Some((star, matched + 1));
                }
                None => return false,
            },
        }
    }
    pattern[pattern_index..]
        .iter()
        .all(|character| *character == '*')
}

/// Session rules outrank config and agent rules; they restate the agent's own effective rules so denies survive.
fn session_rules(agent_rules: &Value, forced: &[&str]) -> Vec<Value> {
    let rules: Vec<(&str, &str, &str)> = agent_rules
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|rule| {
            Some((
                rule.get("permission")?.as_str()?,
                rule.get("pattern")?.as_str()?,
                rule.get("action")?.as_str()?,
            ))
        })
        .collect();
    let mut result = Vec::new();
    for permission in SESSION_RULE_PERMISSIONS {
        let matching: Vec<_> = rules
            .iter()
            .filter(|(rule_permission, _, _)| wildcard_matches(rule_permission, permission))
            .collect();
        // Children copy every parent deny, so denies an earlier catch-all overrides must not be restated.
        let effective_start = matching
            .iter()
            .rposition(|(_, pattern, _)| *pattern == "*")
            .unwrap_or(0);
        for (_, pattern, action) in &matching[effective_start..] {
            let action = if *action == "allow" && forced.contains(&permission) {
                "ask"
            } else {
                action
            };
            result.push(json!({ "permission": permission, "pattern": pattern, "action": action }));
        }
    }
    result
}

fn primary_agent_rules<'a>(agents: &'a Value, requested: Option<&str>) -> Option<&'a Value> {
    let agents = agents.as_array()?;
    let agent = match requested {
        Some(name) => agents
            .iter()
            .find(|agent| agent.get("name").and_then(Value::as_str) == Some(name))?,
        None => agents.iter().find(|agent| {
            agent.get("mode").and_then(Value::as_str) != Some("subagent")
                && agent.get("hidden").and_then(Value::as_bool) != Some(true)
        })?,
    };
    agent.get("permission").filter(|rules| rules.is_array())
}

fn permission_question(properties: &Value) -> UserInputQuestion {
    let permission = properties
        .get("permission")
        .or_else(|| properties.get("action"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let patterns: Vec<&str> = properties
        .get("patterns")
        .or_else(|| properties.get("resources"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_str)
        .collect();
    let metadata = |key: &str| {
        properties
            .pointer(&format!("/metadata/{key}"))
            .and_then(Value::as_str)
            .filter(|value| !value.is_empty())
    };
    let first_pattern = patterns.first().copied();
    let specific = match permission {
        "bash" => metadata("command").map(|command| t!("Run `{command}`?", command = command)),
        "edit" => metadata("filepath")
            .or(first_pattern)
            .map(|path| t!("Edit {path}?", path = path)),
        "read" => metadata("filepath")
            .or(first_pattern)
            .map(|path| t!("Read {path}?", path = path)),
        "webfetch" => metadata("url")
            .or(first_pattern)
            .map(|url| t!("Fetch {url}?", url = url)),
        "websearch" => metadata("query")
            .or(first_pattern)
            .map(|query| t!("Search the web for \"{query}\"?", query = query)),
        "task" => first_pattern.map(|agent| t!("Start a {agent} subagent?", agent = agent)),
        "external_directory" => (!patterns.is_empty()).then(|| {
            t!(
                "Access {paths} outside the project?",
                paths = patterns.join(", ")
            )
        }),
        _ => None,
    };
    let question = specific
        .unwrap_or_else(|| match (permission, patterns.is_empty()) {
            ("", _) => t!("OpenCode wants permission to continue. Allow it?"),
            (permission, true) => t!("Allow {permission}?", permission = permission),
            (permission, false) => t!(
                "Allow {permission} for {paths}?",
                permission = permission,
                paths = patterns.join(", ")
            ),
        })
        .to_string();
    UserInputQuestion {
        id: uuid::Uuid::new_v4().to_string(),
        header: agent_harness::PERMISSION_HEADER.into(),
        question,
        options: vec![
            agent_harness::PERMISSION_ALLOW.into(),
            agent_harness::PERMISSION_DENY.into(),
        ],
        multi_select: false,
        prefill: None,
        multiline: false,
        accepts_typed_answer: false,
    }
}

fn plan_prompt(prompt: &str, skills: &[SkillRef], attachments: &[String]) -> (String, bool) {
    let mut names: Vec<&str> = Vec::new();
    for skill in skills {
        if !names.contains(&skill.name.as_str()) {
            names.push(&skill.name);
        }
    }
    if names.is_empty() {
        return (prompt.to_owned(), false);
    }
    if let [only] = names.as_slice()
        && attachments.is_empty()
        && let Some(rest) = prompt.trim_start().strip_prefix('$')
    {
        let name_end = rest.find(char::is_whitespace).unwrap_or(rest.len());
        if &rest[..name_end] == *only {
            return (format!("/{only}{}", &rest[name_end..]), true);
        }
    }
    let list = names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    (
        format!("{prompt}\n\nBefore you start, load these skills with the `skill` tool: {list}."),
        false,
    )
}

async fn recent_models() -> Vec<String> {
    let state = agent_harness::model_context::root(
        "XDG_STATE_HOME",
        agent_harness::executable::home_or_current_dir()
            .join(".local")
            .join("state"),
    );
    let Ok(raw) = tokio::fs::read(state.join("opencode").join("model.json")).await else {
        return Vec::new();
    };
    serde_json::from_slice::<Value>(&raw)
        .ok()
        .and_then(|state| state.get("recent").cloned())
        .and_then(|recent| recent.as_array().cloned())
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            Some(format!(
                "{}/{}",
                entry.get("providerID")?.as_str()?,
                entry.get("modelID")?.as_str()?
            ))
        })
        .collect()
}

fn default_model_id(
    providers: &ProviderCatalog,
    configured: Option<&str>,
    recent: &[String],
    models: &[Model],
) -> Option<String> {
    let offered = |id: &str| models.iter().any(|model| model.id == id);
    if let Some(configured) = configured.filter(|id| offered(id)) {
        return Some(configured.to_owned());
    }
    if let Some(recent) = recent.iter().find(|id| offered(id)) {
        return Some(recent.clone());
    }
    let defaults = providers.defaults.as_ref()?;
    let first_provider = match providers.connected.as_deref() {
        Some([first, ..]) => first.clone(),
        _ => providers
            .all
            .iter()
            .flatten()
            .find_map(|provider| provider.id.clone())?,
    };
    let id = format!(
        "{first_provider}/{}",
        defaults.get(&first_provider)?.as_str()?
    );
    offered(&id).then_some(id)
}

struct CachedCommands {
    fetched_at: Instant,
    wire: Value,
}

struct LookupServer {
    server: Server,
    context: String,
    booted_at: Instant,
    last_used: Instant,
    runtime: tokio::runtime::Handle,
}

#[derive(Default)]
struct Lookups {
    server: Option<LookupServer>,
    commands: HashMap<PathBuf, CachedCommands>,
    idle_watch: Option<tokio::task::JoinHandle<()>>,
}

impl Lookups {
    fn retire_server(&mut self, kill_grace: Duration) {
        let Some(mut retired) = self.server.take() else {
            return;
        };
        let runtime = retired.runtime.clone();
        runtime.spawn(async move { retired.server.shutdown(kill_grace).await });
    }
}

struct Lookup<'a> {
    lookups: tokio::sync::MutexGuard<'a, Lookups>,
    server: Server,
    kill_grace: Duration,
}

impl Lookup<'_> {
    /// A failed request may mean a broken server, so the next lookup starts a new one.
    fn finish<T>(mut self, result: Result<T, HarnessError>) -> Result<T, HarnessError> {
        if result.is_err() {
            self.lookups.retire_server(self.kill_grace);
        }
        result
    }
}

impl Drop for Lookup<'_> {
    fn drop(&mut self) {
        if let Some(server) = &mut self.lookups.server {
            server.last_used = Instant::now();
        }
    }
}

pub struct OpencodeHarness {
    executable: Option<PathBuf>,
    base_url: Option<String>,
    interrupt_grace: Duration,
    kill_grace: Duration,
    startup_timeout: Duration,
    models_cache: agent_harness::catalog::Catalog,
    /// Held for a whole lookup; several cold opencode starts at once are slower than one.
    lookups: Arc<tokio::sync::Mutex<Lookups>>,
    lookup_idle: Duration,
}

impl Default for OpencodeHarness {
    fn default() -> Self {
        Self {
            executable: None,
            base_url: None,
            interrupt_grace: Duration::from_secs(2),
            kill_grace: Duration::from_secs(3),
            startup_timeout: startup_timeout(),
            models_cache: agent_harness::catalog::Catalog::default(),
            lookups: Arc::default(),
            lookup_idle: LOOKUP_SERVER_IDLE,
        }
    }
}

impl Drop for OpencodeHarness {
    fn drop(&mut self) {
        if let Ok(mut lookups) = self.lookups.try_lock() {
            if let Some(watch) = lookups.idle_watch.take() {
                watch.abort();
            }
            lookups.retire_server(self.kill_grace);
        }
    }
}

pub const PERMISSION_CHOICES: &[PermissionMode] = &[
    PermissionMode::Ask,
    PermissionMode::AcceptEdits,
    PermissionMode::Auto,
    PermissionMode::FullAccess,
];

pub const MISSING_MESSAGE: &str = i18n::n!("OpenCode isn't installed. Install it and try again.");

impl OpencodeHarness {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_executable(mut self, path: impl Into<PathBuf>) -> Self {
        self.executable = Some(path.into());
        self
    }

    /// Drives an already running server instead of spawning one, without authentication.
    pub fn with_base_url(mut self, base: impl Into<String>) -> Self {
        self.base_url = Some(base.into());
        self
    }

    pub fn with_graces(mut self, interrupt_grace: Duration, kill_grace: Duration) -> Self {
        self.interrupt_grace = interrupt_grace;
        self.kill_grace = kill_grace;
        self
    }

    fn resolve_executable(&self) -> Result<PathBuf, HarnessError> {
        if let Some(path) = &self.executable {
            return agent_harness::executable::validate_native_override(path);
        }
        resolve_opencode_executable().ok_or_else(|| {
            HarnessError::agent_missing(OPENCODE_PROFILE_ID, MISSING_MESSAGE, SEARCHED_PATHS)
        })
    }

    fn discovery_context(&self) -> Result<agent_harness::ModelContext, HarnessError> {
        if let Some(base) = &self.base_url {
            return Ok(agent_harness::ModelContext {
                hash: format!("attached:{base}"),
                binary_path: PathBuf::from(base),
                binary_version: None,
            });
        }
        let home = agent_harness::executable::home_or_current_dir();
        let files = opencode_files(&home);
        agent_harness::model_context::compute(
            &self.resolve_executable()?,
            ModelContextSpec {
                files: &files,
                env_prefixes: &["OPENCODE_", "OPENAI_", "ANTHROPIC_", "GOOGLE_"],
                ignore_schema_only_json: true,
            },
        )
    }

    fn boot(&self, cwd: Option<&str>) -> Result<ServerBoot, HarnessError> {
        if let Some(cwd) = cwd {
            existing_folder(cwd)?;
        }
        if let Some(base) = &self.base_url {
            let server = Server::attached(base.clone())?;
            return Ok(Box::pin(async move { Ok(server) }));
        }
        let executable = self.resolve_executable()?;
        let cwd = cwd.map(str::to_owned);
        let startup = self.startup_timeout;
        Ok(Box::pin(async move {
            Server::spawn(&executable, cwd.as_deref(), startup).await
        }))
    }

    async fn lookup(&self, fresh: bool) -> Result<Lookup<'_>, HarnessError> {
        self.lookup_holding(self.lookups.lock().await, fresh).await
    }

    async fn lookup_holding<'a>(
        &'a self,
        mut lookups: tokio::sync::MutexGuard<'a, Lookups>,
        fresh: bool,
    ) -> Result<Lookup<'a>, HarnessError> {
        let context = self.discovery_context()?.hash;
        let reusable = !fresh
            && lookups.server.as_mut().is_some_and(|current| {
                current.context == context
                    && current.booted_at.elapsed() < LOOKUP_SERVER_MAX_AGE
                    && current.server.child_exit_status().is_none()
            });
        let server = if reusable && let Some(current) = &lookups.server {
            current.server.handle()
        } else {
            lookups.retire_server(self.kill_grace);
            lookups.commands.clear();
            let runtime = tokio::runtime::Handle::try_current()
                .map_err(|error| HarnessError::Protocol(error.to_string()))?;
            let server = self.boot(None)?.await?;
            let handle = server.handle();
            lookups.server = Some(LookupServer {
                server,
                context,
                booted_at: Instant::now(),
                last_used: Instant::now(),
                runtime,
            });
            self.stop_lookup_server_when_idle(&mut lookups);
            handle
        };
        Ok(Lookup {
            lookups,
            server,
            kill_grace: self.kill_grace,
        })
    }

    fn stop_lookup_server_when_idle(&self, lookups: &mut Lookups) {
        if let Some(watch) = lookups.idle_watch.take() {
            watch.abort();
        }
        let shared = Arc::downgrade(&self.lookups);
        let (idle, kill_grace) = (self.lookup_idle, self.kill_grace);
        lookups.idle_watch = Some(tokio::spawn(async move {
            let mut wait = idle;
            loop {
                tokio::time::sleep(wait).await;
                let Some(shared) = shared.upgrade() else {
                    return;
                };
                let mut lookups = shared.lock().await;
                let Some(current) = &lookups.server else {
                    return;
                };
                let unused = current.last_used.elapsed();
                if unused >= idle {
                    lookups.retire_server(kill_grace);
                    return;
                }
                wait = idle - unused;
            }
        }));
    }

    async fn probe_models(&self, fresh: bool) -> Result<Vec<Model>, HarnessError> {
        let lookup = self.lookup(fresh).await?;
        let server = &lookup.server;
        let result = async {
            let providers = server.provider_catalog(None).await?;
            let mut models = models_from_providers(&providers);
            let default_model = match server.protocol().await {
                Protocol::V1 => {
                    let configured = match server.get_json("/config", None).await {
                        Ok(config) => config
                            .get("model")
                            .and_then(Value::as_str)
                            .map(str::to_owned),
                        Err(error) => {
                            tracing::debug!(target: "agent_harness::opencode", "config unavailable: {error}");
                            None
                        }
                    };
                    let recent = if self.base_url.is_none() {
                        recent_models().await
                    } else {
                        Vec::new()
                    };
                    default_model_id(&providers, configured.as_deref(), &recent, &models)
                }
                Protocol::V2 => {
                    let agents = server.get_json("/api/agent", None).await?;
                    let option = agent_option(&agents);
                    for model in &mut models {
                        model.options.push(option.clone());
                    }
                    None
                }
            };
            if let Some(default_model) = default_model
                && let Some(index) = models.iter().position(|model| model.id == default_model)
            {
                let model = models.remove(index);
                models.insert(0, model);
            }
            if models.is_empty() {
                return Err(HarnessError::Protocol(
                    "opencode advertised no models (`opencode auth login` to configure a provider)"
                        .into(),
                ));
            }
            Ok(models)
        }
        .await;
        lookup.finish(result)
    }

    async fn project_commands(&self, cwd: &Path) -> Result<Value, HarnessError> {
        let lookups = self.lookups.lock().await;
        if let Some(cached) = lookups.commands.get(cwd)
            && cached.fetched_at.elapsed() < COMMAND_CACHE_TTL
        {
            return Ok(cached.wire.clone());
        }
        let directory = project_directory(cwd)?;
        let mut lookup = self.lookup_holding(lookups, false).await?;
        let result = lookup.server.commands_wire(directory).await;
        if let Ok(wire) = &result {
            let commands = &mut lookup.lookups.commands;
            commands.retain(|_, cached| cached.fetched_at.elapsed() < COMMAND_CACHE_TTL);
            commands.insert(
                cwd.to_path_buf(),
                CachedCommands {
                    fetched_at: Instant::now(),
                    wire: wire.clone(),
                },
            );
        }
        lookup.finish(result)
    }
}

#[async_trait]
impl Harness for OpencodeHarness {
    fn id(&self) -> AgentProfileId {
        OPENCODE_PROFILE_ID
    }
    fn permission_choices(&self) -> &[PermissionMode] {
        PERMISSION_CHOICES
    }
    fn display_name(&self) -> &str {
        "OpenCode"
    }
    fn supports_steering(&self) -> bool {
        true
    }
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::StepBoundary
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        REASONING_LEVELS
    }
    fn stops_turn_in_place(&self) -> bool {
        true
    }
    fn app_quitting(&self) {
        if let Ok(mut lookups) = self.lookups.try_lock()
            && let Some(mut lookup_server) = lookups.server.take()
        {
            lookup_server.server.kill_now();
        }
    }
    fn applies_settings_live(&self, before: &TurnSettings, after: &TurnSettings) -> bool {
        let model_known = after.model == before.model
            || after
                .model
                .as_deref()
                .is_some_and(|model| model.contains('/'));
        model_known && after.model_options == before.model_options
    }
    fn installed(&self) -> bool {
        self.base_url.is_some() || self.resolve_executable().is_ok()
    }
    fn executable_path(&self) -> Option<PathBuf> {
        self.resolve_executable().ok()
    }
    fn update_args(&self) -> &'static [&'static str] {
        &["upgrade", "latest"]
    }
    fn model_context(&self) -> Result<Option<agent_harness::ModelContext>, HarnessError> {
        self.discovery_context().map(Some)
    }
    async fn model_catalog(
        &self,
        force: bool,
    ) -> Result<agent_harness::ModelCatalog, HarnessError> {
        self.discovery_context()?.log();
        self.models_cache
            .get_with_timeout(
                force,
                self.startup_timeout * 3 + Duration::from_secs(1),
                || self.discovery_context().map(|context| context.key()),
                || self.probe_models(force),
            )
            .await
    }
    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        self.model_catalog(false)
            .await
            .map(|catalog| catalog.models)
    }
    async fn commands(&self, cwd: &Path) -> Result<Vec<SlashCommand>, HarnessError> {
        Ok(commands_from_wire(&self.project_commands(cwd).await?))
    }
    async fn skills(&self, cwd: &Path) -> Result<Vec<Skill>, HarnessError> {
        Ok(skills_from_wire(&self.project_commands(cwd).await?))
    }
    async fn external_sessions(&self, cwd: &Path) -> Result<Vec<ExternalSession>, HarnessError> {
        let directory = project_directory(cwd)?;
        let lookup = self.lookup(false).await?;
        let result = lookup.server.saved_sessions(directory).await;
        Ok(lookup
            .finish(result)?
            .map(|list| feed::external_sessions(&list))
            .unwrap_or_default())
    }
    async fn external_history(
        &self,
        cwd: &Path,
        session_id: &str,
    ) -> Result<Vec<AgentEvent>, HarnessError> {
        let directory = project_directory(cwd)?;
        let lookup = self.lookup(false).await?;
        let result = lookup.server.saved_messages(session_id, directory).await;
        lookup
            .finish(result)?
            .map(|messages| feed::history_events(&messages))
            .ok_or_else(|| {
                HarnessError::Protocol(
                    n!("This OpenCode version can't share its saved chats.").into(),
                )
            })
    }

    async fn run(
        &self,
        request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let (prompt, initial_native_command_selected) =
            plan_prompt(&request.prompt, &request.skills, &request.attachments);
        let permission = request.permission.for_choices(PERMISSION_CHOICES);
        let cwd = (!request.cwd.is_empty()).then(|| request.cwd.clone());
        let server = self.boot(cwd.as_deref())?;
        let (event_tx, event_rx) = mpsc::channel::<Result<AgentEvent, HarnessError>>(256);
        tokio::spawn(run_session(Session {
            server,
            event_tx,
            controls,
            request: RunRequest { prompt, ..request },
            permission,
            interrupt_grace: self.interrupt_grace,
            kill_grace: self.kill_grace,
            known_commands: None,
            initial_native_command_selected,
        }));
        Ok(
            futures::stream::unfold(event_rx, |mut receiver| async move {
                receiver.recv().await.map(|event| (event, receiver))
            })
            .boxed(),
        )
    }
}

use agent_harness::EventSender;

type RequestInput = Box<
    dyn Fn(Vec<UserInputQuestion>) -> tokio::sync::oneshot::Receiver<Vec<UserInputAnswer>>
        + Send
        + Sync,
>;

type ServerBoot =
    std::pin::Pin<Box<dyn std::future::Future<Output = Result<Server, HarnessError>> + Send>>;

/// The files that shape opencode's discovery run, which boots in Wu's scratch folder.
fn opencode_files(home: &Path) -> Vec<PathBuf> {
    let data =
        agent_harness::model_context::root("XDG_DATA_HOME", home.join(".local").join("share"));
    let config = agent_harness::model_context::root("XDG_CONFIG_HOME", home.join(".config"))
        .join("opencode");
    let mut files = vec![
        data.join("opencode").join("auth.json"),
        config.join("config.json"),
        config.join("opencode.json"),
        config.join("opencode.jsonc"),
    ];
    for directory in agent_harness::executable::scratch_dir().ancestors() {
        for name in [
            "opencode.json",
            "opencode.jsonc",
            ".opencode/opencode.json",
            ".opencode/opencode.jsonc",
        ] {
            files.push(directory.join(name));
        }
    }
    if let Some(directory) =
        std::env::var_os("OPENCODE_CONFIG_DIR").filter(|value| !value.is_empty())
    {
        let directory = PathBuf::from(directory);
        files.push(directory.join("opencode.json"));
        files.push(directory.join("opencode.jsonc"));
    }
    if let Some(path) = std::env::var_os("OPENCODE_CONFIG").filter(|path| !path.is_empty()) {
        files.push(path.into());
    }
    files
}
