use gpui::{App, Global};

/// Which plugins a run of Wu starts. Every profile is built into the same binary; the profile
/// only decides what activates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum RuntimeProfile {
    /// Everything Wu offers.
    #[default]
    Standard,
    /// The editor, file finder and search, for quick edits of config files, logs and notes.
    Minimal,
    /// Agent chats with the terminal and Git, without the debugger and code navigation panels.
    AgentFocus,
    /// The remote server: no windows, only what serves a remote project.
    HeadlessServer,
    /// The remote server without debug adapter sessions.
    HeadlessMinimal,
    /// Standard, plus the plugin kernel inspector for building and testing plugins.
    Creator,
}

/// A set of plugins that a profile starts or leaves out together.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum FeatureGroup {
    Agents,
    Terminal,
    Git,
    Debugger,
    CodeNavigation,
    Previews,
    Extensions,
    KernelInspector,
}

impl FeatureGroup {
    pub const ALL: [Self; 8] = [
        Self::Agents,
        Self::Terminal,
        Self::Git,
        Self::Debugger,
        Self::CodeNavigation,
        Self::Previews,
        Self::Extensions,
        Self::KernelInspector,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Agents => "agents",
            Self::Terminal => "terminal",
            Self::Git => "git",
            Self::Debugger => "debugger",
            Self::CodeNavigation => "code-navigation",
            Self::Previews => "previews",
            Self::Extensions => "extensions",
            Self::KernelInspector => "kernel-inspector",
        }
    }
}

impl RuntimeProfile {
    pub const ALL: [Self; 6] = [
        Self::Standard,
        Self::Minimal,
        Self::AgentFocus,
        Self::HeadlessServer,
        Self::HeadlessMinimal,
        Self::Creator,
    ];

    pub fn id(self) -> &'static str {
        match self {
            Self::Standard => "standard",
            Self::Minimal => "minimal",
            Self::AgentFocus => "agent-focus",
            Self::HeadlessServer => "headless-server",
            Self::HeadlessMinimal => "headless-minimal",
            Self::Creator => "creator",
        }
    }

    /// Parses a profile id, also accepting `agent` for `agent-focus`.
    pub fn from_id(id: &str) -> Option<Self> {
        let id = id.trim().to_ascii_lowercase();
        if id == "agent" {
            return Some(Self::AgentFocus);
        }
        Self::ALL.into_iter().find(|profile| profile.id() == id)
    }

    pub fn includes(self, group: FeatureGroup) -> bool {
        use FeatureGroup::*;
        match self {
            Self::Standard => group != KernelInspector,
            Self::Creator => true,
            Self::Minimal => false,
            Self::AgentFocus => matches!(group, Agents | Terminal | Git | Previews | Extensions),
            Self::HeadlessServer => matches!(group, Git | Debugger | Extensions),
            Self::HeadlessMinimal => matches!(group, Git | Extensions),
        }
    }

    pub fn feature_groups(self) -> Vec<FeatureGroup> {
        FeatureGroup::ALL
            .into_iter()
            .filter(|group| self.includes(*group))
            .collect()
    }

    pub fn is_headless(self) -> bool {
        matches!(self, Self::HeadlessServer | Self::HeadlessMinimal)
    }
}

impl std::fmt::Display for RuntimeProfile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.id())
    }
}

struct ActiveRuntimeProfile(RuntimeProfile);

impl Global for ActiveRuntimeProfile {}

/// Records the profile this run started with. Set once, at startup, before plugins activate.
pub fn set_runtime_profile(profile: RuntimeProfile, cx: &mut App) {
    cx.set_global(ActiveRuntimeProfile(profile));
}

/// The profile this run started with, or `Standard` when none was set.
pub fn runtime_profile(cx: &App) -> RuntimeProfile {
    cx.try_global::<ActiveRuntimeProfile>()
        .map_or_else(RuntimeProfile::default, |profile| profile.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_ids_round_trip() {
        for profile in RuntimeProfile::ALL {
            assert_eq!(RuntimeProfile::from_id(profile.id()), Some(profile));
        }
        assert_eq!(
            RuntimeProfile::from_id(" Agent "),
            Some(RuntimeProfile::AgentFocus)
        );
        assert_eq!(RuntimeProfile::from_id("fast"), None);
    }

    #[test]
    fn profiles_start_the_documented_feature_groups() {
        use FeatureGroup::*;
        let groups = |profile: RuntimeProfile| profile.feature_groups();
        assert_eq!(
            groups(RuntimeProfile::Standard),
            [
                Agents,
                Terminal,
                Git,
                Debugger,
                CodeNavigation,
                Previews,
                Extensions
            ]
        );
        assert_eq!(groups(RuntimeProfile::Minimal), []);
        assert_eq!(
            groups(RuntimeProfile::AgentFocus),
            [Agents, Terminal, Git, Previews, Extensions]
        );
        assert_eq!(
            groups(RuntimeProfile::HeadlessServer),
            [Git, Debugger, Extensions]
        );
        assert_eq!(groups(RuntimeProfile::HeadlessMinimal), [Git, Extensions]);
        assert_eq!(groups(RuntimeProfile::Creator), FeatureGroup::ALL);
    }
}
