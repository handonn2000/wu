//! Portions are MIT licensed, see LICENSE-THIRD-PARTY.

pub use agent_spi::{
    AccountQuotaProvider, AccountSummary, AgentCapabilities, AgentEvent, AgentPlaceholderTitle,
    AgentProfileId, AgentProfileSpellings, BackgroundTaskInfo, BackgroundTaskKind,
    CancellationToken, CatalogFailure, CatalogFailureCode, CommitMessageConfig, DoneStatus,
    ExternalSession, Harness, HarnessDescriptor, HarnessError, LIVE_PLAN_TOOL_ID, Model,
    ModelCatalog, ModelContext, ModelOption, ModelOptionChoice, PermissionChoice, PermissionMode,
    PlanUsage, ReasoningLevel, RunControls, RunRequest, SUBAGENT_INPUT_KEEP, SUBAGENT_MODEL_KEYS,
    SandboxLevel, Skill, SkillRef, SlashCommand, SmallModelHint, Steer, SteerMessage, SteeringMode,
    TodoItem, TodoStatus, ToolCall, ToolDiff, TurnSettings, UsageWindow, UserInputAnswer,
    UserInputQuestion, agent_placeholder_titles, declare_agent_placeholder_title,
    declare_agent_profile_spellings, default_permission_description, default_permission_label,
    standard_permission_choices,
};
use tokio::sync::oneshot;

pub fn acknowledge_stop(stop: &mut Option<oneshot::Sender<()>>) {
    if let Some(stop) = stop.take()
        && stop.send(()).is_err()
    {
        log::debug!("nothing waited for the turn stop to land");
    }
}

/// False once the kill timer may have signalled the agent: the run is then ending, not stopped.
pub fn confirm_stop(
    stop: &mut Option<oneshot::Sender<()>>,
    kill_starts_at: Option<tokio::time::Instant>,
    escalation: &mut Option<tokio::task::JoinHandle<()>>,
) -> bool {
    if !kill_starts_at.is_some_and(|kill_starts_at| tokio::time::Instant::now() < kill_starts_at) {
        return false;
    }
    if let Some(escalation) = escalation.take() {
        escalation.abort();
    }
    acknowledge_stop(stop);
    true
}

pub mod accounts;
pub mod acp;
pub mod catalog;
#[cfg(test)]
mod catalog_failure;
pub mod executable;
pub mod jsonrpc;
pub mod model_context;
pub mod process;
pub mod profiles;
#[cfg(test)]
mod proto;
pub mod update;
pub mod usage;
pub mod view;

pub fn leading_command(text: &str) -> Option<(&str, &str)> {
    let trimmed = text.trim_start_matches([' ', '\t', '\r', '\n']);
    let indent = text[..text.len() - trimmed.len()]
        .rsplit(['\n', '\r'])
        .next()
        .unwrap_or_default();
    if indent.contains('\t') || indent.len() >= 4 {
        return None;
    }
    let rest = trimmed.strip_prefix('/')?;
    let mut parts = rest.splitn(2, char::is_whitespace);
    let name = parts.next().filter(|name| !name.is_empty())?;
    Some((name, parts.next().unwrap_or_default().trim()))
}

/// npm-shim CLIs are `#!/usr/bin/env node` scripts whose `node` sits beside them.
pub fn compose_child_path(cmd: &mut process::Command, exe: &std::path::Path) {
    compose_path(
        cmd.as_std_mut(),
        exe.parent().filter(|d| !d.as_os_str().is_empty()),
    );
}

fn compose_path<'a>(
    cmd: &mut std::process::Command,
    executable_dir: impl IntoIterator<Item = &'a std::path::Path>,
) {
    let mut paths: Vec<std::path::PathBuf> = Vec::new();
    for dir in executable_dir {
        paths.push(dir.to_path_buf());
    }
    if let Some(path) = std::env::var_os("PATH") {
        paths.extend(std::env::split_paths(&path));
    }
    let mut seen = std::collections::HashSet::new();
    paths.retain(|p| !p.as_os_str().is_empty() && seen.insert(p.clone()));
    if let Ok(joined) = std::env::join_paths(paths) {
        cmd.env("PATH", joined);
    }
}

#[derive(Clone, Default)]
pub struct StderrTail(std::sync::Arc<std::sync::Mutex<std::collections::VecDeque<String>>>);

impl StderrTail {
    const KEEP_LINES: usize = 6;
    const KEEP_BYTES: usize = 700;

    pub fn push(&self, line: &str) {
        let line = line.trim();
        if line.is_empty() {
            return;
        }
        let mut tail = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        tail.push_back(line.chars().take(Self::KEEP_BYTES).collect());
        while tail.len() > Self::KEEP_LINES {
            tail.pop_front();
        }
    }

    pub fn snapshot(&self) -> Option<String> {
        let tail = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if tail.is_empty() {
            return None;
        }
        let mut joined = tail.iter().cloned().collect::<Vec<_>>().join("\n");
        let mut start = joined.len().saturating_sub(Self::KEEP_BYTES * 2);
        while !joined.is_char_boundary(start) {
            start += 1;
        }
        joined.drain(..start);
        Some(joined)
    }
}

pub fn describe_exit(status: Option<std::process::ExitStatus>) -> String {
    let Some(status) = status else {
        return i18n::t!("still running").to_string();
    };
    if let Some(code) = status.code() {
        return i18n::t!("exit code {code}", code = code).to_string();
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(signal) = status.signal() {
            return i18n::t!("killed by signal {signal}", signal = signal).to_string();
        }
    }
    i18n::t!("unknown exit").to_string()
}

#[cfg(test)]
#[test]
fn crash_diagnostics_redact_credentials_but_keep_context() {
    let raw = "request failed: Bearer secret-one Basic secret-two sk-private ghp-private ghp_private xoxp-private api_key=private&code=401 café";
    let clean = util::redact::redact_secrets(raw);
    assert_eq!(
        clean,
        "request failed: Bearer [REDACTED] Basic [REDACTED] [REDACTED] ghp-private [REDACTED] [REDACTED] api_key=[REDACTED]&code=401 café"
    );
    assert_eq!(
        util::redact::redact_secrets("Authorization: bEaReR token"),
        "Authorization: bEaReR [REDACTED]"
    );
    assert_eq!(
        util::redact::redact_secrets("Bearer   hidden api_key=\"secret\""),
        "Bearer   [REDACTED] api_key=\"[REDACTED]\""
    );
    let tail = StderrTail::default();
    tail.push(raw);
    let message = crash_message("agent", None, &tail);
    assert!(message.ends_with(&clean));
    assert!(!message.contains("secret-one"));
}

pub fn crash_message(
    name: &str,
    status: Option<std::process::ExitStatus>,
    stderr: &StderrTail,
) -> String {
    let status = describe_exit(status);
    match stderr.snapshot() {
        Some(tail) => i18n::t!(
            "{name} exited unexpectedly ({status}): {output}",
            name = name,
            status = status,
            output = util::redact::redact_secrets(&tail)
        )
        .to_string(),
        None => i18n::t!(
            "{name} exited unexpectedly ({status})",
            name = name,
            status = status
        )
        .to_string(),
    }
}

pub use acp::{AcpAgent, AcpAgentConfig, AcpHarness};

/// The header of a question asking to allow one action, answered with [`PERMISSION_ALLOW`] or
/// [`PERMISSION_DENY`].
pub const PERMISSION_HEADER: &str = "Permission";
pub const PERMISSION_ALLOW: &str = "Allow";
pub const PERMISSION_DENY: &str = "Deny";
/// The header of a question an agent asks without giving one of its own.
pub const QUESTION_HEADER: &str = i18n::n!("Question");

pub fn image_media_type(path: &std::path::Path, bytes: &[u8]) -> Option<&'static str> {
    let by_extension = match path
        .extension()
        .and_then(|extension| extension.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("png") => Some("image/png"),
        Some("jpg" | "jpeg") => Some("image/jpeg"),
        Some("gif") => Some("image/gif"),
        Some("webp") => Some("image/webp"),
        _ => None,
    };
    let by_content = match bytes {
        [0x89, b'P', b'N', b'G', ..] => Some("image/png"),
        [0xFF, 0xD8, 0xFF, ..] => Some("image/jpeg"),
        [b'G', b'I', b'F', b'8', ..] => Some("image/gif"),
        [b'R', b'I', b'F', b'F', _, _, _, _, rest @ ..] if rest.starts_with(b"WEBP") => {
            Some("image/webp")
        }
        _ => None,
    };
    by_content.or(by_extension)
}

/// The channel a harness streams a turn's events into.
pub type EventSender = tokio::sync::mpsc::Sender<Result<AgentEvent, HarnessError>>;

pub fn new_message_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

/// Gives `message_id` a new id and returns the previous and the new one.
pub fn rotate_message_id(message_id: &mut String) -> (String, String) {
    let previous = std::mem::replace(message_id, new_message_id());
    (previous, message_id.clone())
}

/// Sends `event`, returning false once the receiver is gone.
pub async fn send_event(event_tx: &EventSender, event: AgentEvent) -> bool {
    event_tx.send(Ok(event)).await.is_ok()
}

/// Sends a turn's last event. A receiver that is already gone has stopped listening, so losing
/// the event is not an error.
pub async fn send_final_event(event_tx: &EventSender, event: AgentEvent) {
    if !send_event(event_tx, event).await {
        tracing::debug!("event receiver gone, dropping final event");
    }
}

#[cfg_attr(not(unix), allow(unused_variables))]
pub async fn shutdown_child(child: &mut process::Child, kill_grace: std::time::Duration) {
    #[cfg(not(unix))]
    {
        child.start_kill().ok();
        child.wait().await.ok();
    }
    #[cfg(unix)]
    {
        let target = process::signal_target(child);
        if matches!(child.try_wait(), Ok(Some(_))) {
            if let Some(group) = target.filter(|pid| *pid < 0) {
                send_signal(&group, Signal::Kill);
            }
            return;
        }
        if let Some(pid) = target {
            send_signal(&pid, Signal::Term);
            if tokio::time::timeout(kill_grace, child.wait()).await.is_ok() {
                if pid < 0 {
                    send_signal(&pid, Signal::Kill);
                }
                return;
            }
        }
        if let Some(pid) = target {
            send_signal(&pid, Signal::Kill);
        }
        child.start_kill().ok();
        if let Err(error) = child.wait().await {
            log::warn!("failed to reap agent process: {error}");
        }
    }
}

#[cfg(unix)]
#[derive(Clone, Copy)]
pub enum Signal {
    Term,
    Kill,
}

#[cfg(unix)]
pub fn send_signal(pid: &i32, signal: Signal) {
    let sig = match signal {
        Signal::Term => libc::SIGTERM,
        Signal::Kill => libc::SIGKILL,
    };
    // SAFETY: kill(2) targets an owned child or its private process group.
    unsafe {
        libc::kill(*pid, sig);
    }
}

#[cfg(test)]
mod image_tests {
    use super::image_media_type;

    #[test]
    fn image_media_type_prefers_file_contents_over_extension() {
        let path = std::path::Path::new;
        assert_eq!(
            image_media_type(path("renamed.png"), b"\xFF\xD8\xFFjpeg"),
            Some("image/jpeg")
        );
    }

    #[test]
    fn image_media_type_falls_back_to_extension_then_magic_bytes() {
        let path = std::path::Path::new;
        assert_eq!(image_media_type(path("a.PNG"), b""), Some("image/png"));
        assert_eq!(image_media_type(path("a.jpg"), b""), Some("image/jpeg"));
        assert_eq!(image_media_type(path("a.gif"), b""), Some("image/gif"));
        assert_eq!(image_media_type(path("a.webp"), b""), Some("image/webp"));
        assert_eq!(
            image_media_type(path("paste"), b"\x89PNG\r\n"),
            Some("image/png")
        );
        assert_eq!(
            image_media_type(path("paste"), b"RIFF\0\0\0\0WEBPVP8"),
            Some("image/webp")
        );
        assert_eq!(image_media_type(path("a.svg"), b"<svg"), None);
    }
}

#[cfg(test)]
mod stderr_tests {
    #[test]
    fn stderr_tail_truncates_at_utf8_boundaries() {
        let tail = super::StderrTail::default();
        tail.push(&"界".repeat(700));
        tail.push(&"界".repeat(700));
        tail.push("last stderr line");
        let snapshot = tail.snapshot().unwrap();
        assert!(snapshot.len() <= 1400);
        assert!(snapshot.ends_with("last stderr line"));
    }
}
