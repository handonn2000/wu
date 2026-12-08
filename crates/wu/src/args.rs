use super::*;

#[derive(Parser, Debug)]
#[command(name = "wu", disable_version_flag = true, max_term_width = 100)]
pub(crate) struct Args {
    /// A sequence of space-separated paths or urls that you want to open.
    ///
    /// Use `path:line:row` syntax to open a file at a specific location.
    /// Non-existing paths and directories will ignore `:line:row` suffix.
    ///
    /// URLs can either be `file://` or `wu://` scheme, or relative to <https://zed.dev>.
    pub(crate) paths_or_urls: Vec<String>,

    /// Pairs of file paths to diff. Can be specified multiple times.
    /// When directories are provided, recurses into them and shows all changed files in a single multi-diff view.
    #[arg(long, action = clap::ArgAction::Append, num_args = 2, value_names = ["OLD_PATH", "NEW_PATH"])]
    pub(crate) diff: Vec<String>,

    /// Sets a custom directory for all user data (e.g., database, extensions, logs).
    ///
    /// This overrides the default platform-specific data directory location.
    /// On macOS, the default is `~/Library/Application Support/Wu`.
    /// On Linux/FreeBSD, the default is `$XDG_DATA_HOME/wu`.
    /// On Windows, the default is `%LOCALAPPDATA%\Wu`.
    #[arg(long, value_name = "DIR", verbatim_doc_comment)]
    pub(crate) user_data_dir: Option<String>,

    /// The username and WSL distribution to use when opening paths. If not specified,
    /// Wu will attempt to open the paths directly.
    ///
    /// The username is optional, and if not specified, the default user for the distribution
    /// will be used.
    ///
    /// Example: `me@Ubuntu` or `Ubuntu`.
    ///
    /// WARN: You should not fill in this field by hand.
    #[cfg(target_os = "windows")]
    #[arg(long, value_name = "USER@DISTRO")]
    pub(crate) wsl: Option<String>,

    /// Open the project in a dev container.
    ///
    /// Automatically triggers "Reopen in Dev Container" if a `.devcontainer/`
    /// configuration is found in the project directory.
    #[arg(long)]
    pub(crate) dev_container: bool,

    /// Instructs wu to run as a dev server on this machine. (not implemented)
    #[arg(long)]
    pub(crate) dev_server_token: Option<String>,

    /// Prints system specs.
    ///
    /// Useful for submitting issues on GitHub when encountering a bug that
    /// prevents Wu from starting, so you can't run `wu: copy system specs to
    /// clipboard`
    #[arg(long)]
    pub(crate) system_specs: bool,

    /// Run wu in the foreground, only used on Windows, to match the behavior on macOS.
    #[arg(long)]
    #[cfg(target_os = "windows")]
    #[arg(hide = true)]
    pub(crate) foreground: bool,

    /// The dock action to perform. This is used on Windows only.
    #[arg(long)]
    #[cfg(target_os = "windows")]
    #[arg(hide = true)]
    pub(crate) dock_action: Option<usize>,

    /// Used for SSH/Git password authentication, to remove the need for netcat as a dependency,
    /// by having Wu act like netcat communicating over a Unix socket.
    #[arg(long)]
    #[cfg(not(target_os = "windows"))]
    #[arg(hide = true)]
    pub(crate) askpass: Option<String>,

    /// The runtime profile, which decides what Wu starts: "standard", "minimal" or "creator".
    /// Defaults to the `WU_PROFILE` environment variable, or "standard".
    #[arg(long, value_name = "PROFILE", value_parser = parse_runtime_profile)]
    pub(crate) profile: Option<DesktopProfile>,

    #[arg(long, hide = true)]
    pub(crate) dump_all_actions: bool,

    /// Output current environment variables as JSON to stdout
    #[arg(long, hide = true)]
    pub(crate) printenv: bool,
}

pub(crate) fn parse_runtime_profile(id: &str) -> std::result::Result<DesktopProfile, String> {
    if let Some(profile) = DesktopProfile::from_id(id) {
        return Ok(profile);
    }
    if id.trim().to_ascii_lowercase().starts_with("headless") {
        return Err(format!(
            "the {} profile is for the remote server; run `wu --profile minimal` for a lean editor",
            id.trim()
        ));
    }
    if matches!(
        id.trim().to_ascii_lowercase().as_str(),
        "agent-focus" | "agent"
    ) {
        return Err(format!(
            "the {} profile was removed because it saved almost nothing over standard; run `wu --profile standard`",
            id.trim()
        ));
    }
    Err(format!(
        "unknown profile {id:?}; choose standard, minimal or creator"
    ))
}

/// The `--profile` flag, then the `WU_PROFILE` environment variable, then "standard".
pub(crate) fn runtime_profile_from(
    flag: Option<DesktopProfile>,
    environment: Option<String>,
) -> std::result::Result<DesktopProfile, String> {
    if let Some(profile) = flag {
        return Ok(profile);
    }
    match environment.filter(|value| !value.trim().is_empty()) {
        Some(value) => {
            parse_runtime_profile(&value).map_err(|error| format!("WU_PROFILE: {error}"))
        }
        None => Ok(DesktopProfile::Standard),
    }
}

pub(crate) fn open_request_from_args(args: &Args) -> RawOpenRequest {
    let urls = args
        .paths_or_urls
        .iter()
        .map(|arg| parse_url_arg(arg))
        .collect();

    let diff_all = args
        .diff
        .chunks(2)
        .any(|pair| Path::new(&pair[0]).is_dir() || Path::new(&pair[1]).is_dir());

    let diff_paths = args
        .diff
        .chunks(2)
        .map(|chunk| [chunk[0].clone(), chunk[1].clone()])
        .collect();

    #[cfg(target_os = "windows")]
    let wsl = args.wsl.clone();
    #[cfg(not(target_os = "windows"))]
    let wsl = None;

    RawOpenRequest {
        urls,
        diff_paths,
        diff_all,
        wsl,
        dev_container: args.dev_container,
        ..Default::default()
    }
}

pub(crate) fn parse_url_arg(arg: &str) -> String {
    match std::fs::canonicalize(Path::new(&arg)) {
        Ok(path) => format!("file://{}", path.display()),
        Err(_) => {
            if arg.starts_with("file://")
                || arg.starts_with("wu://")
                || arg.starts_with("wu-cli://")
                || arg.starts_with("ssh://")
            {
                arg.into()
            } else {
                format!("file://{arg}")
            }
        }
    }
}
