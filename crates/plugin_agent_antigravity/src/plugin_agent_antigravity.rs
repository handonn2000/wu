use std::path::{Path, PathBuf};

use agent_harness::acp::AcpAgent;
use agent_harness::{AgentProfileId, PermissionMode, ReasoningLevel};

mod profile;

pub use profile::{ANTIGRAVITY_PLUGIN_ID, init};

pub const ANTIGRAVITY_PROFILE_ID: AgentProfileId = AgentProfileId::new_static("antigravity");

pub const MISSING_MESSAGE: &str =
    i18n::n!("Antigravity isn't installed. Install the Antigravity CLI and try again.");

pub static ANTIGRAVITY: AcpAgent = AcpAgent {
    id: ANTIGRAVITY_PROFILE_ID,
    name: "Antigravity",
    program: "agy",
    args: &["acp"],
    executable_env: "AGY_EXECUTABLE",
    install_paths,
    searched: "searched PATH, ~/.local/bin, /opt/homebrew/bin and /usr/local/bin; \
               set AGY_EXECUTABLE to override",
    update_args: &["update"],
    modes: &[
        (PermissionMode::Ask, "default"),
        (PermissionMode::AcceptEdits, "accept-edits"),
        (PermissionMode::Auto, "auto"),
        (PermissionMode::FullAccess, "auto"),
    ],
    steers_mid_turn: true,
    sign_in_hint: i18n::n!(
        "Antigravity isn't signed in. Run `agy` in a terminal to sign in, then try again."
    ),
    missing_message: MISSING_MESSAGE,
    command_output,
    reasoning_levels: &[
        ReasoningLevel::Low,
        ReasoningLevel::Medium,
        ReasoningLevel::High,
    ],
    config_files,
    env_prefixes: &["AGY_", "GEMINI_", "GOOGLE_"],
};

fn install_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    if let Some(home) = agent_harness::executable::home_dir() {
        paths.push(home.join(".local").join("bin").join("agy"));
    }
    paths.push(PathBuf::from("/opt/homebrew/bin/agy"));
    paths.push(PathBuf::from("/usr/local/bin/agy"));
    paths
}

fn config_files(home: &Path) -> Vec<PathBuf> {
    let root = home.join(".gemini");
    vec![
        root.join("config").join("config.json"),
        root.join("antigravity-cli").join("installation_id"),
    ]
}

/// Antigravity puts timestamps and the exit code ahead of a command's real output.
fn command_output(text: &str) -> &str {
    text.split_once("\nCommand output:\n")
        .map_or(text, |(_, output)| output)
}

#[cfg(test)]
mod tests {
    #[test]
    fn command_output_drops_the_status_lines() {
        let text = "Created At: now\nCompleted At: now\nCommand exited with code 0.\n\nCommand output:\nhello.txt\r\n";
        assert_eq!(super::command_output(text), "hello.txt\r\n");
        assert_eq!(super::command_output("plain"), "plain");
    }
}
