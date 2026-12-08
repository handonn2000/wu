/// A set of plugins that a desktop profile starts or leaves out. Its id is the feature tag that
/// the kernel's [`wu_kernel::RuntimeProfile`] records.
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

    pub const fn id(self) -> &'static str {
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

const STANDARD_FEATURES: &[&str] = &[
    FeatureGroup::Agents.id(),
    FeatureGroup::Terminal.id(),
    FeatureGroup::Git.id(),
    FeatureGroup::Debugger.id(),
    FeatureGroup::CodeNavigation.id(),
    FeatureGroup::Previews.id(),
    FeatureGroup::Extensions.id(),
];

const AGENT_FOCUS_FEATURES: &[&str] = &[
    FeatureGroup::Agents.id(),
    FeatureGroup::Terminal.id(),
    FeatureGroup::Git.id(),
    FeatureGroup::Previews.id(),
    FeatureGroup::Extensions.id(),
];

const CREATOR_FEATURES: &[&str] = &[
    FeatureGroup::Agents.id(),
    FeatureGroup::Terminal.id(),
    FeatureGroup::Git.id(),
    FeatureGroup::Debugger.id(),
    FeatureGroup::CodeNavigation.id(),
    FeatureGroup::Previews.id(),
    FeatureGroup::Extensions.id(),
    FeatureGroup::KernelInspector.id(),
];

/// Which plugins a desktop run of Wu starts. Every profile is built into the same binary; the
/// profile only decides what activates.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub enum DesktopProfile {
    /// Everything Wu offers.
    #[default]
    Standard,
    /// The editor, file finder and search, for quick edits of config files, logs and notes.
    Minimal,
    /// Agent chats with the terminal and Git, without the debugger and code navigation panels.
    AgentFocus,
    /// Standard, plus the plugin kernel inspector for building and testing plugins.
    Creator,
}

impl DesktopProfile {
    pub const ALL: [Self; 4] = [
        Self::Standard,
        Self::Minimal,
        Self::AgentFocus,
        Self::Creator,
    ];

    pub fn from_id(id: &str) -> Option<Self> {
        let id = id.trim().to_ascii_lowercase();
        if id == "agent" {
            return Some(Self::AgentFocus);
        }
        Self::ALL
            .into_iter()
            .find(|profile| profile.kernel_profile().id == id)
    }

    pub const fn kernel_profile(self) -> wu_kernel::RuntimeProfile {
        match self {
            Self::Standard => wu_kernel::RuntimeProfile::new("standard", STANDARD_FEATURES),
            Self::Minimal => wu_kernel::RuntimeProfile::new("minimal", &[]),
            Self::AgentFocus => wu_kernel::RuntimeProfile::new("agent-focus", AGENT_FOCUS_FEATURES),
            Self::Creator => wu_kernel::RuntimeProfile::new("creator", CREATOR_FEATURES),
        }
    }

    pub fn includes(self, group: FeatureGroup) -> bool {
        self.kernel_profile().includes(group.id())
    }

    pub fn feature_groups(self) -> Vec<FeatureGroup> {
        FeatureGroup::ALL
            .into_iter()
            .filter(|group| self.includes(*group))
            .collect()
    }
}

impl std::fmt::Display for DesktopProfile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.kernel_profile().id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profile_ids_round_trip() {
        for profile in DesktopProfile::ALL {
            assert_eq!(
                DesktopProfile::from_id(profile.kernel_profile().id),
                Some(profile)
            );
        }
        assert_eq!(
            DesktopProfile::from_id(" Agent "),
            Some(DesktopProfile::AgentFocus)
        );
        assert_eq!(DesktopProfile::from_id("fast"), None);
        assert_eq!(DesktopProfile::from_id("headless-server"), None);
    }

    #[test]
    fn profiles_start_the_documented_feature_groups() {
        use FeatureGroup::*;
        let groups = |profile: DesktopProfile| profile.feature_groups();
        assert_eq!(
            groups(DesktopProfile::Standard),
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
        assert_eq!(groups(DesktopProfile::Minimal), []);
        assert_eq!(
            groups(DesktopProfile::AgentFocus),
            [Agents, Terminal, Git, Previews, Extensions]
        );
        assert_eq!(groups(DesktopProfile::Creator), FeatureGroup::ALL);
    }
}
