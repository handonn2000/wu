mod accounts;
pub mod catalog;
mod normalize;
mod profile;
mod session;
mod subagents;

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use i18n::t;
use serde_json::{Value, json};
use tokio::io::AsyncBufReadExt;
use tokio::sync::mpsc;

pub use accounts::{CodexSlotBackend, codex_quota_provider};
pub use profile::{CODEX_PLUGIN_ID, init};

pub const CODEX_PROFILE_ID: AgentProfileId = AgentProfileId::new_static("codex");

use agent_harness::model_context::{ModelContextExt as _, ModelContextSpec};
use agent_harness::{
    AgentEvent, AgentProfileId, DoneStatus, ExternalSession, Model, ModelOption, ModelOptionChoice,
    PermissionMode, ReasoningLevel, RunRequest, Skill, SkillRef, SlashCommand, SteeringMode,
    UserInputAnswer, UserInputQuestion,
};

use agent_harness::jsonrpc::{Incoming, RpcClient};
use agent_harness::process::{Child, Stdio};
use agent_harness::shutdown_child;
use agent_harness::{Harness, HarnessError, RunControls, Steer, SteerMessage, TurnSettings};
use catalog::{REASONING_LEVELS, sandbox_mode, sandbox_policy_value, static_models, to_effort};
use normalize::{
    ChildRoute, Phase, ReasoningStream, delta_text, item_id, item_type, notification_thread_id,
    route_child_notification, turn_error_message, turn_id, usage_event,
};
use session::*;

pub fn resolve_codex_executable() -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CODEX_EXECUTABLE").filter(|p| !p.is_empty()) {
        return agent_harness::executable::validate_native_override(&PathBuf::from(p)).ok();
    }
    let mut extra = Vec::new();
    if let Some(home) = agent_harness::executable::home_dir() {
        extra.push(home.join(".local").join("bin").join("codex"));
        extra.push(home.join(".codex").join("bin").join("codex"));
        extra.push(home.join(".npm-global").join("bin").join("codex"));
    }
    extra.push(PathBuf::from("/opt/homebrew/bin/codex"));
    extra.push(PathBuf::from("/usr/local/bin/codex"));
    agent_harness::executable::find_on_paths("codex", extra).or_else(|| {
        chatgpt_app_codex_paths(agent_harness::executable::home_dir())
            .into_iter()
            .find(|path| agent_harness::executable::runnable(path))
    })
}

/// The ChatGPT desktop app bundles its own Codex, used only when no standalone install exists.
fn chatgpt_app_codex_paths(home: Option<PathBuf>) -> Vec<PathBuf> {
    if cfg!(target_os = "macos") {
        let bundled = std::path::Path::new("Applications/ChatGPT.app/Contents/Resources/codex");
        let mut paths = vec![std::path::Path::new("/").join(bundled)];
        paths.extend(home.map(|home| home.join(bundled)));
        paths
    } else if cfg!(target_os = "linux") {
        vec![PathBuf::from("/usr/lib/chatgpt/resources/codex")]
    } else {
        Vec::new()
    }
}

pub struct CodexHarness {
    models_cache: agent_harness::catalog::Catalog,
    executable: Option<PathBuf>,
    interrupt_grace: Duration,
    kill_grace: Duration,
}

const MAX_LISTED_THREADS: usize = 500;
pub(crate) use agent_harness::view::AGENT_CONTROL_TOOL;

impl Default for CodexHarness {
    fn default() -> Self {
        Self {
            models_cache: agent_harness::catalog::Catalog::default(),
            executable: None,
            interrupt_grace: Duration::from_secs(2),
            kill_grace: Duration::from_secs(3),
        }
    }
}

pub const PERMISSION_CHOICES: &[PermissionMode] = &[
    PermissionMode::ReadOnly,
    PermissionMode::Auto,
    PermissionMode::ApproveForMe,
    PermissionMode::FullAccess,
];

pub const MISSING_MESSAGE: &str = i18n::n!(
    "Codex isn't installed. Install it, or use OpenCode to connect your own API or a local model."
);

impl CodexHarness {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_executable(mut self, path: impl Into<PathBuf>) -> Self {
        self.executable = Some(path.into());
        self
    }

    /// `interrupt_grace` runs from `turn/interrupt` to SIGTERM, `kill_grace` from SIGTERM to SIGKILL.
    pub fn with_graces(mut self, interrupt_grace: Duration, kill_grace: Duration) -> Self {
        self.interrupt_grace = interrupt_grace;
        self.kill_grace = kill_grace;
        self
    }

    fn resolve_executable(&self) -> Result<PathBuf, HarnessError> {
        if let Some(p) = &self.executable {
            return agent_harness::executable::validate_native_override(p);
        }
        if let Some(p) = std::env::var_os("CODEX_EXECUTABLE")
            && !p.is_empty()
        {
            return agent_harness::executable::validate_native_override(&PathBuf::from(p));
        }
        resolve_codex_executable().ok_or_else(|| {
            HarnessError::agent_missing(
                CODEX_PROFILE_ID,
                MISSING_MESSAGE,
                "searched PATH, ~/.local/bin, \
                 ~/.codex/bin, ~/.npm-global/bin, /opt/homebrew/bin, /usr/local/bin, \
                 and fnm/nvm/volta/pnpm/bun install dirs; Windows also checks USERPROFILE \
                 and explicit NVM_SYMLINK/VOLTA_HOME/PNPM_HOME, then the ChatGPT desktop \
                 app's bundled copy; set CODEX_EXECUTABLE to override",
            )
        })
    }

    fn current_model_context(&self) -> Result<agent_harness::ModelContext, HarnessError> {
        let home = agent_harness::executable::home_or_current_dir();
        let files = [
            agent_harness::model_context::root("CODEX_HOME", home.join(".codex")).join("auth.json"),
        ];
        agent_harness::model_context::compute(
            &self.resolve_executable()?,
            ModelContextSpec {
                files: &files,
                env_prefixes: &["CODEX_", "OPENAI_"],
                ignore_schema_only_json: false,
            },
        )
    }

    async fn probe_app_server<T, F, Fut>(
        &self,
        cwd: Option<&std::path::Path>,
        timeout_message: &str,
        body: F,
    ) -> Result<T, HarnessError>
    where
        F: FnOnce(RpcClient, PathBuf) -> Fut,
        Fut: std::future::Future<Output = Result<T, HarnessError>>,
    {
        let exe = self.resolve_executable()?;
        let mut cmd = agent_harness::process::command(&exe);
        cmd.arg("app-server");
        cmd.current_dir(cwd.map_or_else(
            agent_harness::executable::scratch_dir,
            std::path::Path::to_path_buf,
        ));
        agent_harness::compose_child_path(&mut cmd, &exe);
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::NotInstalled(agent_harness::executable::binary_hint(&exe))
            } else {
                HarnessError::Io(e)
            }
        })?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            shutdown_child(&mut child, self.kill_grace).await;
            return Err(HarnessError::Protocol("codex child has no stdio".into()));
        };
        let (client, incoming) = RpcClient::new(stdin, stdout);
        let probe = async {
            client
                .request(
                    "initialize",
                    json!({
                        "clientInfo": {
                            "name": "wu",
                            "title": "Wu",
                            "version": env!("CARGO_PKG_VERSION"),
                        },
                        "capabilities": { "experimentalApi": true },
                    }),
                )
                .await?;
            client.notify("initialized", None);
            body(client.clone(), exe).await
        };
        let answered = async {
            tokio::select! {
                result = probe => result,
                never = decline_incoming(&client, incoming) => match never {},
            }
        };
        let result = tokio::time::timeout(Duration::from_secs(10), answered).await;
        let kill_grace = self.kill_grace;
        tokio::spawn(async move { shutdown_child(&mut child, kill_grace).await });
        match result {
            Ok(inner) => inner,
            Err(_) => Err(HarnessError::Protocol(timeout_message.into())),
        }
    }

    async fn list_threads(
        &self,
        cwd: &std::path::Path,
    ) -> Result<Vec<ExternalSession>, HarnessError> {
        self.probe_app_server(
            Some(cwd),
            "chat listing timed out",
            |client, _exe| async move {
                let mut sessions = Vec::new();
                let mut seen_cursors = HashSet::new();
                let mut cursor: Option<String> = None;
                loop {
                    let mut params = json!({
                        "cwd": cwd,
                        "sortKey": "updated_at",
                        "limit": 100,
                        "sourceKinds": ["cli", "vscode", "exec", "appServer", "unknown"],
                    });
                    if let Some(cursor) = cursor.as_deref() {
                        params["cursor"] = Value::String(cursor.to_owned());
                    }
                    let page = client.request("thread/list", params).await?;
                    sessions.extend(normalize::external_sessions(&page));
                    match page.get("nextCursor").and_then(Value::as_str) {
                        Some(next)
                            if sessions.len() < MAX_LISTED_THREADS
                                && seen_cursors.insert(next.to_owned()) =>
                        {
                            cursor = Some(next.to_owned());
                        }
                        _ => return Ok(sessions),
                    }
                }
            },
        )
        .await
    }

    async fn discover_skills(&self, cwd: &std::path::Path) -> Result<Vec<Skill>, HarnessError> {
        self.probe_app_server(
            Some(cwd),
            "skill discovery timed out",
            |client, _exe| async move {
                let result = client
                    .request("skills/list", json!({ "cwds": [cwd], "forceReload": true }))
                    .await?;
                Ok(parse_skills(&result))
            },
        )
        .await
    }

    async fn discover_models(&self) -> Result<Vec<Model>, HarnessError> {
        self.probe_app_server(None, "model discovery timed out", |client, exe| async move {
            let mut models = Vec::new();
            let mut model_ids = HashSet::new();
            let mut seen_cursors = HashSet::new();
            let mut cursor: Option<String> = None;
            let mut default_model_id: Option<String> = None;
            loop {
                let mut params = json!({ "limit": 20, "includeHidden": false });
                if let Some(cursor) = cursor.as_deref() {
                    params["cursor"] = Value::String(cursor.to_owned());
                }
                let page = client.request("model/list", params).await?;
                if legacy_model_page(&page) {
                    tracing::warn!(binary_path = %exe.display(), binary_version = ?agent_harness::executable::binary_version(&exe), "Model discovery response lacks hidden flags; CLI may be outdated");
                }
                let (page_models, next_cursor) = parse_model_list_page(&page);
                for (model, is_default) in page_models {
                    if model_ids.insert(model.id.clone()) {
                        if is_default && default_model_id.is_none() {
                            default_model_id = Some(model.id.clone());
                        }
                        models.push(model);
                    }
                }
                let Some(next) = next_cursor.filter(|next| !next.is_empty()) else {
                    break;
                };
                if !seen_cursors.insert(next.clone()) {
                    break;
                }
                cursor = Some(next);
            }

            if let Some(default_id) = default_model_id
                && let Some(index) = models.iter().position(|model| model.id == default_id)
                && index != 0
            {
                let default_model = models.remove(index);
                models.insert(0, default_model);
            }
            if models.is_empty() {
                return Err(agent_harness::CatalogFailure {
                    code: agent_harness::CatalogFailureCode::Failed,
                    message: "Codex returned an empty model catalog".into(),
                }
                .into());
            }
            Ok(models)
        })
        .await
    }
}

/// A probe reads only replies, so everything else is discarded to keep the reader moving.
async fn decline_incoming(
    client: &RpcClient,
    mut incoming: mpsc::Receiver<Incoming>,
) -> std::convert::Infallible {
    while let Some(message) = incoming.recv().await {
        if let Incoming::Request { id, method, .. } = message {
            client.respond_error(&id, -32601, &format!("unsupported method: {method}"));
        }
    }
    std::future::pending().await
}

fn reasoning_level(value: &str) -> Option<ReasoningLevel> {
    Some(match value {
        "minimal" => ReasoningLevel::Minimal,
        "low" => ReasoningLevel::Low,
        "medium" => ReasoningLevel::Medium,
        "high" => ReasoningLevel::High,
        "xhigh" => ReasoningLevel::XHigh,
        "max" => ReasoningLevel::Max,
        "ultra" => ReasoningLevel::Ultra,
        "ultracode" => ReasoningLevel::Ultracode,
        "ultrathink" => ReasoningLevel::Ultrathink,
        _ => return None,
    })
}

/// Codex accepts `priority` and `fast` for the same tier; saved settings use `fast`.
fn normalized_service_tier(value: &str) -> &str {
    match value {
        "priority" => "fast",
        other => other,
    }
}

fn service_tier_label(value: &str) -> String {
    match value {
        "fast" | "priority" => t!("Fast").to_string(),
        "flex" => t!("Flex").to_string(),
        "ultrafast" => t!("Ultra Fast").to_string(),
        other => other.to_owned(),
    }
}

fn model_service_tier(item: &Value) -> Option<ModelOption> {
    let mut choices = vec![ModelOptionChoice {
        id: "default".into(),
        label: t!("Standard").to_string(),
    }];
    let mut seen = HashSet::from(["default".to_owned()]);
    for tier in item
        .get("serviceTiers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let Some(wire_id) = tier.get("id").and_then(Value::as_str) else {
            continue;
        };
        let id = normalized_service_tier(wire_id).to_owned();
        if !seen.insert(id.clone()) {
            continue;
        }
        let label = tier
            .get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| service_tier_label(wire_id));
        choices.push(ModelOptionChoice { id, label });
    }
    for tier in item
        .get("additionalSpeedTiers")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        let Some(wire_id) = tier.as_str() else {
            continue;
        };
        let id = normalized_service_tier(wire_id).to_owned();
        if seen.insert(id.clone()) {
            choices.push(ModelOptionChoice {
                id,
                label: service_tier_label(wire_id),
            });
        }
    }
    if choices.len() == 1 {
        return None;
    }
    let default_choice = item
        .get("defaultServiceTier")
        .and_then(Value::as_str)
        .map(normalized_service_tier)
        .filter(|id| seen.contains(*id))
        .unwrap_or("default")
        .to_owned();
    Some(ModelOption {
        id: "serviceTier".into(),
        label: t!("Service Tier").to_string(),
        choices,
        default_choice,
    })
}

fn legacy_model_page(page: &Value) -> bool {
    page.get("data")
        .and_then(Value::as_array)
        .is_some_and(|items| {
            !items.is_empty() && items.iter().all(|item| item.get("hidden").is_none())
        })
}

fn parse_model_list_page(result: &Value) -> (Vec<(Model, bool)>, Option<String>) {
    let mut models = Vec::new();
    for item in result
        .get("data")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default()
    {
        if item.get("hidden").and_then(Value::as_bool) == Some(true) {
            continue;
        }
        let Some(id) = item
            .get("model")
            .and_then(Value::as_str)
            .or_else(|| item.get("id").and_then(Value::as_str))
            .map(str::trim)
            .filter(|id| !id.is_empty())
        else {
            continue;
        };
        let label = item
            .get("displayName")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|label| !label.is_empty())
            .unwrap_or(id)
            .to_owned();
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|description| !description.is_empty())
            .map(str::to_owned);
        let description = match item
            .get("upgrade")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            Some(upgrade) => Some(format!(
                "{}(upgrade: {upgrade})",
                description.map(|d| format!("{d} ")).unwrap_or_default()
            )),
            None => description,
        };
        let reasoning_levels = item
            .get("supportedReasoningEfforts")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|effort| {
                effort
                    .get("reasoningEffort")
                    .and_then(Value::as_str)
                    .or_else(|| effort.as_str())
                    .and_then(reasoning_level)
            })
            .collect();
        let options = model_service_tier(item).into_iter().collect();
        models.push((
            Model {
                id: id.to_owned(),
                label,
                description,
                reasoning_levels,
                options,
            },
            item.get("isDefault").and_then(Value::as_bool) == Some(true),
        ));
    }
    let next_cursor = result
        .get("nextCursor")
        .and_then(Value::as_str)
        .map(str::to_owned);
    (models, next_cursor)
}

#[async_trait]
impl Harness for CodexHarness {
    fn id(&self) -> AgentProfileId {
        CODEX_PROFILE_ID
    }
    fn permission_choices(&self) -> &[PermissionMode] {
        PERMISSION_CHOICES
    }
    fn display_name(&self) -> &str {
        // Must match the registry's lazy descriptor so the catalog entry stays stable.
        "Codex"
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
    fn applies_settings_live(&self, before: &TurnSettings, after: &TurnSettings) -> bool {
        // Codex keeps a turn override until another replaces it, so one cannot be cleared.
        let replaced =
            |before: Option<&str>, after: Option<&str>| after.is_some() || before.is_none();
        let other_options = |settings: &TurnSettings| {
            let mut options = settings.model_options.clone();
            options.remove(SERVICE_TIER_OPTION);
            options
        };
        replaced(before.model.as_deref(), after.model.as_deref())
            && replaced(to_effort(before.reasoning), to_effort(after.reasoning))
            && replaced(
                service_tier_choice(&before.model_options).as_deref(),
                service_tier_choice(&after.model_options).as_deref(),
            )
            && other_options(before) == other_options(after)
    }
    fn installed(&self) -> bool {
        self.resolve_executable().is_ok()
    }
    fn executable_path(&self) -> Option<PathBuf> {
        self.resolve_executable().ok()
    }
    fn update_args(&self) -> &'static [&'static str] {
        &["update"]
    }
    fn model_context(&self) -> Result<Option<agent_harness::ModelContext>, HarnessError> {
        self.current_model_context().map(Some)
    }
    fn fallback_models(&self) -> Vec<Model> {
        static_models()
    }
    async fn model_catalog(
        &self,
        force: bool,
    ) -> Result<agent_harness::ModelCatalog, HarnessError> {
        self.current_model_context()?.log();
        self.models_cache
            .get_with(
                force,
                || self.current_model_context().map(|context| context.key()),
                || self.discover_models(),
            )
            .await
    }
    async fn commands(&self, _cwd: &std::path::Path) -> Result<Vec<SlashCommand>, HarnessError> {
        Ok(vec![
            SlashCommand {
                name: "compact".into(),
                description: t!("Compact this conversation's context").to_string(),
                input_hint: None,
                is_skill: false,
            },
            SlashCommand {
                name: "review".into(),
                description: t!("Review uncommitted changes, or supply review instructions")
                    .to_string(),
                input_hint: Some(t!("optional instructions").to_string()),
                is_skill: false,
            },
        ])
    }

    async fn skills(&self, cwd: &std::path::Path) -> Result<Vec<Skill>, HarnessError> {
        self.discover_skills(cwd).await
    }

    async fn external_sessions(
        &self,
        cwd: &std::path::Path,
    ) -> Result<Vec<ExternalSession>, HarnessError> {
        self.list_threads(cwd).await
    }

    async fn external_history(
        &self,
        cwd: &std::path::Path,
        session_id: &str,
    ) -> Result<Vec<AgentEvent>, HarnessError> {
        self.probe_app_server(
            Some(cwd),
            "reading the chat timed out",
            |client, _exe| async move {
                let read = client
                    .request(
                        "thread/read",
                        json!({ "threadId": session_id, "includeTurns": true }),
                    )
                    .await?;
                Ok(normalize::history_events(&read["thread"]))
            },
        )
        .await
    }

    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        self.resolve_executable()?;
        match self.model_catalog(false).await {
            Ok(catalog) => Ok(catalog.models),
            Err(error) if !agent_harness::CatalogFailure::classify(&error).allows_stale() => {
                Err(error)
            }
            Err(error) => {
                tracing::warn!(%error, source = "static", "Model discovery failed");
                Ok(self.fallback_models())
            }
        }
    }

    async fn run(
        &self,
        request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        self.run_with_mode(request, controls).await
    }
}

impl CodexHarness {
    async fn run_with_mode(
        &self,
        request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let native = command_request(&request.prompt, "")?;
        if native
            .as_ref()
            .is_some_and(|(method, _)| *method == "thread/compact/start")
            && request.resume.is_none()
            && request.fork.is_none()
        {
            return Err(HarnessError::Protocol(
                t!("/compact needs an existing Codex conversation").to_string(),
            ));
        }
        if native.is_some() && (!request.attachments.is_empty() || !request.skills.is_empty()) {
            return Err(command_with_extras_error());
        }
        let exe = self.resolve_executable()?;
        let mut cmd = agent_harness::process::command(&exe);
        cmd.arg("app-server");
        if let Some(tokens) = request.auto_compact_tokens {
            cmd.arg("-c");
            cmd.arg(format!("model_auto_compact_token_limit={tokens}"));
        }
        agent_harness::compose_child_path(&mut cmd, &exe);
        if request.cwd.is_empty() {
            cmd.current_dir(agent_harness::executable::scratch_dir());
        } else {
            cmd.current_dir(&request.cwd);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        let mut child = cmd.spawn().map_err(|e| {
            if e.kind() == std::io::ErrorKind::NotFound {
                HarnessError::NotInstalled(agent_harness::executable::binary_hint(&exe))
            } else {
                HarnessError::Io(e)
            }
        })?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| HarnessError::Protocol("codex child has no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("codex child has no stdout".into()))?;
        let stderr_tail = agent_harness::StderrTail::default();
        if let Some(stderr) = child.stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = tokio::io::BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    tracing::debug!(target: "agent_harness::codex", "stderr: {line}");
                    tail.push(&line);
                }
            });
        }

        let (client, incoming) = RpcClient::new(stdin, stdout);
        let (event_tx, event_rx) = mpsc::channel::<Result<AgentEvent, HarnessError>>(256);
        tokio::spawn(run_session(Session {
            child,
            client,
            incoming,
            event_tx,
            controls,
            request,
            interrupt_grace: self.interrupt_grace,
            kill_grace: self.kill_grace,
            stderr_tail,
        }));

        Ok(futures::stream::unfold(event_rx, |mut rx| async move {
            rx.recv().await.map(|ev| (ev, rx))
        })
        .boxed())
    }
}

#[cfg(test)]
mod tests;
