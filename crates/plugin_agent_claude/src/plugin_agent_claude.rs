mod accounts;
pub mod catalog;
mod discovery;
mod history;
mod normalize;
mod profile;
mod session;
mod wire;

use session::*;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use futures::StreamExt;
use futures::stream::BoxStream;
use i18n::{n, t};
use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;

use agent_harness::model_context::{ModelContextExt as _, ModelContextSpec};
use agent_harness::{
    AgentEvent, AgentProfileId, DoneStatus, ExternalSession, Model, PermissionMode, ReasoningLevel,
    RunRequest, SkillRef, SlashCommand, SteeringMode, UserInputAnswer, UserInputQuestion,
};

use agent_harness::process::{Child, ChildStdin, Command, Stdio};
use agent_harness::{Harness, HarnessError, RunControls, Steer, TurnSettings, shutdown_child};
use catalog::{apply_ultrathink, to_effort};
use normalize::Normalizer;
use wire::{
    ControlRequestBody, ControlRequestFrame, Frame, allow_response, control_error_line,
    control_response_line, deny_response,
};

pub use accounts::{ClaudeSlotBackend, claude_quota_provider};
use agent_harness::image_media_type;
pub use profile::{CLAUDE_CODE_PLUGIN_ID, init};

/// Lets Claude Code use the browser through the Claude in Chrome extension.
pub const CLAUDE_IN_CHROME_OPTION: &str = "claude_in_chrome";

fn uses_chrome(request: &RunRequest) -> bool {
    request
        .agent_options
        .get(CLAUDE_IN_CHROME_OPTION)
        .and_then(serde_json::Value::as_bool)
        .unwrap_or(false)
}

pub const CLAUDE_CODE_PROFILE_ID: AgentProfileId = AgentProfileId::new_static("claude-code");

agent_harness::declare_agent_profile_spellings!(agent_harness::AgentProfileSpellings {
    id: "claude-code",
    stored_as: "claude",
    aliases: &["claude_code"],
});
pub use agent_harness::{PERMISSION_ALLOW, PERMISSION_DENY, PERMISSION_HEADER, QUESTION_HEADER};

fn permission_question(tool_name: &str, input: &Value) -> UserInputQuestion {
    let call = normalize::decode_tool_use(tool_name, input);
    let question = match &call {
        agent_harness::ToolCall::Exec { command } => t!("Run `{command}`?", command = command),
        agent_harness::ToolCall::WriteFile { path, .. } => t!("Write {path}?", path = path),
        agent_harness::ToolCall::EditFile { path, .. } => t!("Edit {path}?", path = path),
        agent_harness::ToolCall::ReadFile { path } => t!("Read {path}?", path = path),
        agent_harness::ToolCall::WebFetch { url, .. } => t!("Fetch {url}?", url = url),
        agent_harness::ToolCall::WebSearch { query } => {
            t!("Search the web for \"{query}\"?", query = query)
        }
        agent_harness::ToolCall::Mcp { server, tool, .. } => {
            t!("Use {server}: {tool}?", server = server, tool = tool)
        }
        _ => t!("Use {tool}?", tool = tool_name),
    }
    .to_string();
    UserInputQuestion {
        id: uuid::Uuid::new_v4().to_string(),
        header: PERMISSION_HEADER.into(),
        question,
        options: vec![PERMISSION_ALLOW.into(), PERMISSION_DENY.into()],
        multi_select: false,
        prefill: None,
        multiline: false,
        accepts_typed_answer: false,
    }
}

fn resolve_claude_executable() -> Option<PathBuf> {
    let mut extra = Vec::new();
    if let Some(home) = agent_harness::executable::home_dir() {
        extra.push(home.join(".claude").join("local").join("claude"));
        extra.push(home.join(".local").join("bin").join("claude"));
    }
    extra.push(PathBuf::from("/opt/homebrew/bin/claude"));
    extra.push(PathBuf::from("/usr/local/bin/claude"));
    agent_harness::executable::find_on_paths("claude", extra)
}

fn claude_command(executable: &std::path::Path) -> Command {
    let mut command = agent_harness::process::command(executable);
    agent_harness::compose_child_path(&mut command, executable);
    // Shell credentials would take precedence over the Claude Code subscription login.
    command
        .env_remove("ANTHROPIC_API_KEY")
        .env_remove("ANTHROPIC_AUTH_TOKEN");
    command
}

fn option_is_on(options: &serde_json::Map<String, Value>, key: &str) -> bool {
    match options.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "on" || s == "true",
        _ => false,
    }
}

pub struct ClaudeHarness {
    executable: Option<PathBuf>,
    config_dir: Option<PathBuf>,
    titles: Arc<history::TitleCache>,
    interrupt_grace: Duration,
    kill_grace: Duration,
    initialize: discovery::InitializeCache,
    models_cache: agent_harness::catalog::Catalog,
}

impl Default for ClaudeHarness {
    fn default() -> Self {
        Self {
            executable: None,
            config_dir: None,
            titles: Arc::default(),
            interrupt_grace: Duration::from_secs(2),
            kill_grace: Duration::from_secs(3),
            initialize: discovery::InitializeCache::default(),
            models_cache: agent_harness::catalog::Catalog::default(),
        }
    }
}

pub const PERMISSION_CHOICES: &[PermissionMode] = &[
    PermissionMode::Ask,
    PermissionMode::AcceptEdits,
    PermissionMode::Auto,
    PermissionMode::DontAsk,
    PermissionMode::FullAccess,
];

pub const MISSING_MESSAGE: &str = i18n::n!(
    "Claude Code isn't installed. Install it, or use OpenCode to connect your own API or a local model."
);

impl ClaudeHarness {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_executable(mut self, path: impl Into<PathBuf>) -> Self {
        self.executable = Some(path.into());
        self
    }

    pub fn with_config_dir(mut self, path: impl Into<PathBuf>) -> Self {
        self.config_dir = Some(path.into());
        self
    }

    fn config_dir(&self) -> PathBuf {
        self.config_dir.clone().unwrap_or_else(claude_config_dir)
    }

    pub fn with_graces(mut self, interrupt_grace: Duration, kill_grace: Duration) -> Self {
        self.interrupt_grace = interrupt_grace;
        self.kill_grace = kill_grace;
        self
    }

    fn resolve_executable(&self) -> Result<PathBuf, HarnessError> {
        if let Some(p) = &self.executable {
            return agent_harness::executable::validate_native_override(p);
        }
        if let Some(p) = std::env::var_os("CLAUDE_CODE_EXECUTABLE")
            && !p.is_empty()
        {
            return agent_harness::executable::validate_native_override(&PathBuf::from(p));
        }
        resolve_claude_executable().ok_or_else(|| {
            HarnessError::agent_missing(
                CLAUDE_CODE_PROFILE_ID,
                MISSING_MESSAGE,
                "searched PATH, ~/.claude/local, \
                 ~/.local/bin, /opt/homebrew/bin, /usr/local/bin, and \
                 fnm/nvm/volta/pnpm/bun install dirs; Windows also checks USERPROFILE \
                 and explicit NVM_SYMLINK/VOLTA_HOME/PNPM_HOME; set \
                 CLAUDE_CODE_EXECUTABLE to override",
            )
        })
    }

    fn build_command(
        &self,
        exe: &PathBuf,
        request: &RunRequest,
        discovered: Option<&[agent_harness::Model]>,
    ) -> Command {
        let mut cmd = claude_command(exe);
        cmd.args([
            "--print",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            // The CLI rejects stream-json output without --verbose.
            "--verbose",
            "--include-partial-messages",
            "--replay-user-messages",
            // Newer models emit no thinking text unless a summary is requested.
            "--thinking-display",
            "summarized",
            // Undocumented: routes `can_use_tool` requests to the stdio control channel.
            "--permission-prompt-tool",
            "stdio",
        ]);
        if let Some(model) = &request.model {
            cmd.arg("--model");
            cmd.arg(model_argument_for(
                model,
                &request.model_options,
                discovered,
            ));
        }
        if let Some(effort) = to_effort(request.reasoning, request.model.as_deref()) {
            cmd.args(["--effort", effort]);
        }
        cmd.args(permission_args(request.permission));
        // Headless sessions only connect the Chrome extension when asked to.
        cmd.arg(if uses_chrome(&request) {
            "--chrome"
        } else {
            "--no-chrome"
        });
        if let Some(resume) = &request.resume {
            cmd.arg(format!("--resume={resume}"));
        } else if let Some(fork) = &request.fork {
            cmd.arg(format!("--resume={fork}"));
            cmd.arg("--fork-session");
        }
        if request.ephemeral {
            cmd.arg("--no-session-persistence");
        }
        let settings = flag_settings(request);
        if !settings.is_empty() {
            cmd.arg("--settings");
            cmd.arg(Value::Object(settings).to_string());
        }
        if request.cwd.is_empty() {
            cmd.current_dir(agent_harness::executable::scratch_dir());
        } else {
            cmd.current_dir(&request.cwd);
        }
        cmd.stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        cmd
    }

    fn discovery_context(&self) -> Result<agent_harness::ModelContext, HarnessError> {
        let home = agent_harness::executable::home_or_current_dir();
        let root = agent_harness::model_context::root("CLAUDE_CONFIG_DIR", home.join(".claude"));
        let files = [root.join("settings.json"), root.join(".credentials.json")];
        agent_harness::model_context::compute(
            &self.resolve_executable()?,
            ModelContextSpec {
                files: &files,
                env_prefixes: &["CLAUDE_", "ANTHROPIC_", "AWS_"],
                ignore_schema_only_json: false,
            },
        )
    }

    async fn initialize(&self) -> Result<Value, HarnessError> {
        self.initialize
            .get(
                || self.discovery_context().map(|context| context.key()),
                || self.probe_initialize(None),
            )
            .await
    }

    async fn probe_initialize(&self, cwd: Option<&std::path::Path>) -> Result<Value, HarnessError> {
        let exe = self.resolve_executable()?;
        let mut cmd = claude_command(&exe);
        cmd.current_dir(cwd.map_or_else(
            agent_harness::executable::scratch_dir,
            std::path::Path::to_path_buf,
        ));
        cmd.args([
            "--print",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            // The CLI rejects stream-json output without --verbose.
            "--verbose",
        ]);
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
        let (Some(mut stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            shutdown_child(&mut child, self.kill_grace).await;
            return Err(HarnessError::Protocol("claude child has no stdio".into()));
        };
        const PROBE_ID: &str = "wu-initialize-probe";
        let discovery = async {
            let request = serde_json::json!({
                "type": "control_request",
                "request_id": PROBE_ID,
                "request": { "subtype": "initialize" },
            });
            stdin
                .write_all(format!("{request}\n").as_bytes())
                .await
                .map_err(HarnessError::Io)?;
            stdin.flush().await.map_err(HarnessError::Io)?;
            let mut lines = BufReader::new(stdout).lines();
            while let Some(line) = lines.next_line().await.map_err(HarnessError::Io)? {
                let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if frame.get("type").and_then(Value::as_str) != Some("control_response") {
                    continue;
                }
                let response = frame.get("response").cloned().unwrap_or(Value::Null);
                if response.get("request_id").and_then(Value::as_str) != Some(PROBE_ID) {
                    continue;
                }
                if response.get("subtype").and_then(Value::as_str) == Some("error") {
                    let msg = response
                        .get("error")
                        .and_then(Value::as_str)
                        .unwrap_or("initialize control request failed");
                    return Err(HarnessError::Protocol(msg.into()));
                }
                return Ok(response);
            }
            Err(HarnessError::Protocol(
                "claude exited before answering the initialize control request".into(),
            ))
        };
        let result = tokio::time::timeout(Duration::from_secs(10), discovery).await;
        let kill_grace = self.kill_grace;
        tokio::spawn(async move { shutdown_child(&mut child, kill_grace).await });
        match result {
            Ok(inner) => inner,
            Err(_) => Err(HarnessError::Protocol(
                n!("Claude initialize timed out").into(),
            )),
        }
    }
}

// Settings and info commands answer outside the chat, and Wu has its own controls for them.
const HIDDEN_COMMANDS: &[&str] = &[
    "__remote-workflow",
    "add-dir",
    "advisor",
    "agents",
    "auto-mode-setup",
    "autocompact",
    "bashes",
    "bug",
    "clear",
    "color",
    "config",
    "context",
    "cost",
    "design",
    "design-consent",
    "design-revoke",
    "effort",
    "exit",
    "export",
    "extra-usage",
    "fast",
    "feedback",
    "focus",
    "heapdump",
    "help",
    "hooks",
    "ide",
    "import",
    "install-github-app",
    "keybindings",
    "list-agents",
    "login",
    "logout",
    "mcp",
    "memory",
    "migrate-installer",
    "model",
    "output-style",
    "permissions",
    "plugin",
    "privacy-settings",
    "quit",
    "recap",
    "release-notes",
    "reload-plugins",
    "reload-skills",
    "rename",
    "resume",
    "rewind",
    "sandbox",
    "skill-doctor",
    "stats",
    "status",
    "statusline",
    "stickers",
    "tasks",
    "terminal-setup",
    "theme",
    "todos",
    "upgrade",
    "usage",
    "usage-credits",
    "vim",
    "workflow-launch-exec",
];

pub fn is_hidden_command(name: &str) -> bool {
    HIDDEN_COMMANDS.contains(&name)
}

fn claude_config_dir() -> PathBuf {
    std::env::var_os("CLAUDE_CONFIG_DIR")
        .filter(|dir| !dir.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| agent_harness::executable::home_or_current_dir().join(".claude"))
}

fn claude_roots(
    cwd: &std::path::Path,
    config_dir: &std::path::Path,
) -> impl Iterator<Item = PathBuf> {
    cwd.ancestors()
        .map(|dir| dir.join(".claude"))
        .chain(std::iter::once(config_dir.to_path_buf()))
}

fn defined_command_names(cwd: &std::path::Path, config_dir: &std::path::Path) -> HashSet<String> {
    let mut names = HashSet::new();
    for root in claude_roots(cwd, config_dir) {
        collect_markdown_stems(&root.join("commands"), &mut names);
        collect_skill_names(&root.join("skills"), &mut names);
    }
    names
}

fn defined_skill_names(cwd: &std::path::Path, config_dir: &std::path::Path) -> HashSet<String> {
    let mut names = HashSet::new();
    for root in claude_roots(cwd, config_dir) {
        collect_skill_names(&root.join("skills"), &mut names);
    }
    collect_plugin_skill_names(&config_dir.join("plugins"), 0, &mut names);
    names
}

fn collect_skill_names(dir: &std::path::Path, names: &mut HashSet<String>) {
    let Ok(skills) = std::fs::read_dir(dir) else {
        return;
    };
    for skill in skills.flatten() {
        if skill.path().join("SKILL.md").is_file() {
            names.insert(skill.file_name().to_string_lossy().into_owned());
        }
    }
}

const MAX_PLUGIN_DEPTH: usize = 7;

/// Plugin skills are named `plugin:skill`; the plugin folder is one or two levels above `skills`.
fn collect_plugin_skill_names(dir: &std::path::Path, depth: usize, names: &mut HashSet<String>) {
    if depth > MAX_PLUGIN_DEPTH {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let path = entry.path();
        if entry.file_name() == "skills" {
            let mut skills = HashSet::new();
            collect_skill_names(&path, &mut skills);
            let plugins = path
                .ancestors()
                .skip(1)
                .take(2)
                .filter_map(|folder| folder.file_name())
                .map(|folder| folder.to_string_lossy().into_owned())
                .collect::<Vec<_>>();
            for skill in &skills {
                for plugin in &plugins {
                    names.insert(format!("{plugin}:{skill}"));
                }
            }
        } else {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if !name.starts_with('.') && name != "node_modules" {
                collect_plugin_skill_names(&path, depth + 1, names);
            }
        }
    }
}

fn collect_markdown_stems(dir: &std::path::Path, names: &mut HashSet<String>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            collect_markdown_stems(&path, names);
        } else if path.extension().is_some_and(|extension| extension == "md")
            && let Some(stem) = path.file_stem()
        {
            names.insert(stem.to_string_lossy().into_owned());
        }
    }
}

fn with_skills(prompt: &str, skills: &[SkillRef]) -> String {
    let mut names: Vec<&str> = Vec::new();
    for skill in skills {
        if !names.contains(&skill.name.as_str()) {
            names.push(&skill.name);
        }
    }
    if names.is_empty() {
        return prompt.to_owned();
    }
    let list = names
        .iter()
        .map(|name| format!("`{name}`"))
        .collect::<Vec<_>>()
        .join(", ");
    format!("{prompt}\n\nBefore you start, use these skills with the `Skill` tool: {list}.")
}

fn parse_initialize_commands(response: &Value) -> Vec<SlashCommand> {
    response
        .pointer("/response/commands")
        .and_then(Value::as_array)
        .map(|commands| commands.as_slice())
        .unwrap_or_default()
        .iter()
        .filter_map(|command| {
            let name = command.get("name").and_then(Value::as_str)?.trim();
            if name.is_empty() {
                return None;
            }
            Some(SlashCommand {
                name: name.to_owned(),
                description: command
                    .get("description")
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned(),
                input_hint: command
                    .get("argumentHint")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|hint| !hint.is_empty())
                    .map(str::to_owned),
                is_skill: false,
            })
        })
        .collect()
}

async fn listed_commands(
    initialize_response: &Value,
    project: PathBuf,
    config_dir: PathBuf,
) -> Result<Vec<SlashCommand>, HarnessError> {
    let mut commands = parse_initialize_commands(initialize_response);
    let (defined, skills) = tokio::task::spawn_blocking(move || {
        (
            defined_command_names(&project, &config_dir),
            defined_skill_names(&project, &config_dir),
        )
    })
    .await
    .map_err(|error| HarnessError::Protocol(error.to_string()))?;
    commands.retain(|command| !is_hidden_command(&command.name) || defined.contains(&command.name));
    for command in &mut commands {
        command.is_skill = skills.contains(&command.name);
    }
    Ok(commands)
}

#[async_trait]
impl Harness for ClaudeHarness {
    fn id(&self) -> AgentProfileId {
        CLAUDE_CODE_PROFILE_ID
    }
    fn permission_choices(&self) -> &[PermissionMode] {
        PERMISSION_CHOICES
    }
    fn display_name(&self) -> &str {
        "Claude Code"
    }
    fn supports_steering(&self) -> bool {
        true
    }
    fn steering_mode(&self) -> SteeringMode {
        SteeringMode::StepBoundary
    }
    fn reasoning_levels(&self) -> &[ReasoningLevel] {
        &[
            ReasoningLevel::Low,
            ReasoningLevel::Medium,
            ReasoningLevel::High,
            ReasoningLevel::XHigh,
            ReasoningLevel::Max,
        ]
    }
    fn stops_turn_in_place(&self) -> bool {
        true
    }
    fn applies_settings_live(&self, before: &TurnSettings, after: &TurnSettings) -> bool {
        let launch_only = |settings: &TurnSettings| {
            let mut options = settings.model_options.clone();
            options.remove(catalog::CONTEXT_WINDOW_OPTION);
            (
                to_effort(settings.reasoning, settings.model.as_deref()),
                settings.reasoning == Some(ReasoningLevel::Ultracode),
                options,
            )
        };
        after.model.is_some() && launch_only(before) == launch_only(after)
    }
    fn installed(&self) -> bool {
        // Must match launch resolution, including CLAUDE_CODE_EXECUTABLE.
        self.resolve_executable().is_ok()
    }
    fn executable_path(&self) -> Option<PathBuf> {
        self.resolve_executable().ok()
    }
    fn update_args(&self) -> &'static [&'static str] {
        &["update"]
    }
    fn model_context(&self) -> Result<Option<agent_harness::ModelContext>, HarnessError> {
        self.discovery_context().map(Some)
    }
    fn fallback_models(&self) -> Vec<Model> {
        catalog::configured_models()
    }
    async fn model_catalog(
        &self,
        force: bool,
    ) -> Result<agent_harness::ModelCatalog, HarnessError> {
        self.discovery_context()?.log();
        self.models_cache
            .get_with_timeout(
                force,
                Duration::from_secs(35),
                || self.discovery_context().map(|context| context.key()),
                || async {
                    let response = self.initialize().await?;
                    catalog::with_discovered_models(catalog::configured_models(), &response)
                },
            )
            .await
    }
    async fn commands(&self, cwd: &std::path::Path) -> Result<Vec<SlashCommand>, HarnessError> {
        let response = self.probe_initialize(Some(cwd)).await?;
        listed_commands(&response, cwd.to_owned(), self.config_dir()).await
    }

    async fn external_sessions(
        &self,
        cwd: &std::path::Path,
    ) -> Result<Vec<ExternalSession>, HarnessError> {
        let config_dir = self.config_dir();
        let cwd = cwd.to_owned();
        let titles = self.titles.clone();
        tokio::task::spawn_blocking(move || history::list_sessions(&config_dir, &cwd, &titles))
            .await
            .map_err(|error| HarnessError::Protocol(error.to_string()))
    }

    async fn external_history(
        &self,
        cwd: &std::path::Path,
        session_id: &str,
    ) -> Result<Vec<AgentEvent>, HarnessError> {
        let config_dir = self.config_dir();
        let cwd = cwd.to_owned();
        let session_id = session_id.to_owned();
        tokio::task::spawn_blocking(move || history::read_history(&config_dir, &cwd, &session_id))
            .await
            .map_err(|error| HarnessError::Protocol(error.to_string()))?
    }

    async fn models(&self) -> Result<Vec<Model>, HarnessError> {
        self.resolve_executable()?;
        match self.model_catalog(false).await {
            Ok(catalog) => Ok(catalog.models),
            Err(error) => {
                tracing::warn!(%error, source = "static", "Claude model discovery failed");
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

impl ClaudeHarness {
    async fn run_with_mode(
        &self,
        mut request: RunRequest,
        controls: RunControls,
    ) -> Result<BoxStream<'static, Result<AgentEvent, HarnessError>>, HarnessError> {
        let exe = self.resolve_executable()?;
        let mut resume_at = None;
        let mut drop_problem = None;
        if let (Some(session_id), Some(prompt)) =
            (request.resume.clone(), request.drop_prompt.take())
        {
            let config_dir = self.config_dir();
            let point = tokio::task::spawn_blocking(move || {
                history::resume_point(&config_dir, &session_id, &prompt)
            })
            .await
            .unwrap_or(history::ResumePoint::NotFound);
            match point {
                history::ResumePoint::At(id) => resume_at = Some(id),
                history::ResumePoint::Empty => request.resume = None,
                history::ResumePoint::NotFound => drop_problem = Some(
                    t!("Claude Code couldn't find your earlier message, so it may still see it.")
                        .to_string(),
                ),
            }
        }
        let discovered = self.models_cache.peek();
        let mut cmd = self.build_command(&exe, &request, discovered.as_deref());
        if let Some(id) = &resume_at {
            cmd.arg(format!("--resume-session-at={id}"));
        }
        let normalizer = if let Some(session_id) = request.resume.as_ref().or(request.fork.as_ref())
        {
            Normalizer::for_resume(&self.config_dir(), session_id).await
        } else {
            Normalizer::new()
        };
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
            .ok_or_else(|| HarnessError::Protocol("claude child has no stdin".into()))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| HarnessError::Protocol("claude child has no stdout".into()))?;
        let stderr_tail = agent_harness::StderrTail::default();
        if let Some(stderr) = child.stderr.take() {
            let tail = stderr_tail.clone();
            tokio::spawn(async move {
                let mut lines = BufReader::new(stderr).lines();
                while let Ok(Some(line)) = lines.next_line().await {
                    log::debug!("stderr: {line}");
                    tail.push(&line);
                }
            });
        }

        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<StdinMsg>();
        tokio::spawn(stdin_writer(stdin, stdin_rx));

        let commands_scan =
            (!request.cwd.is_empty()).then(|| (PathBuf::from(&request.cwd), self.config_dir()));
        if commands_scan.is_some() {
            let line = wire::initialize_request_line(RUN_INITIALIZE_REQUEST);
            stdin_tx.send(StdinMsg::Line(line)).ok();
        }

        let (images, image_problems) = load_image_blocks(&request.attachments).await;
        let first_prompt_id = uuid::Uuid::new_v4().to_string();
        let first = wire::user_message_line(
            &apply_ultrathink(
                request.reasoning,
                &with_skills(&request.prompt, &request.skills),
            ),
            &images,
            &first_prompt_id,
        );
        stdin_tx.send(StdinMsg::Line(first)).ok();

        let (event_tx, event_rx) = mpsc::channel::<Result<AgentEvent, HarnessError>>(256);
        for message in drop_problem.into_iter().chain(image_problems) {
            if event_tx
                .try_send(Ok(AgentEvent::Error { message }))
                .is_err()
            {
                log::debug!("claude run consumer gone before an image problem was reported");
            }
        }
        tokio::spawn(run_session(Session {
            normalizer,
            first_prompt_id,
            skip_prompts: request.permission.skips_prompts(),
            child,
            stdout_lines: BufReader::new(stdout).lines(),
            stdin_tx,
            event_tx,
            controls,
            reasoning: request.reasoning,
            model_argument: request.model.as_deref().map(|model| {
                model_argument_for(model, &request.model_options, discovered.as_deref())
            }),
            discovered,
            commands_scan,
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
