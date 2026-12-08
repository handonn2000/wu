use gpui::{App, Global};

/// The profile a run of Wu started with: its name and the feature tags it starts.
///
/// The kernel knows no features. Each host (the desktop app, the remote server) defines its own
/// profiles and tags, and records the chosen one here so that code anywhere in the process can
/// ask which features this run includes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct RuntimeProfile {
    pub id: &'static str,
    pub feature_tags: &'static [&'static str],
}

impl RuntimeProfile {
    pub const fn new(id: &'static str, feature_tags: &'static [&'static str]) -> Self {
        Self { id, feature_tags }
    }

    pub fn includes(self, feature_tag: &str) -> bool {
        self.feature_tags.contains(&feature_tag)
    }
}

impl std::fmt::Display for RuntimeProfile {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.id)
    }
}

struct ActiveRuntimeProfile(RuntimeProfile);

impl Global for ActiveRuntimeProfile {}

/// Records the profile this run started with. Set once, at startup, before plugins activate.
pub fn set_runtime_profile(profile: RuntimeProfile, cx: &mut App) {
    cx.set_global(ActiveRuntimeProfile(profile));
}

/// The profile this run started with, or `None` when the host did not choose one, as in tests
/// that start no host.
pub fn runtime_profile(cx: &App) -> Option<RuntimeProfile> {
    cx.try_global::<ActiveRuntimeProfile>()
        .map(|profile| profile.0)
}

/// Whether this run includes `feature_tag`. A run without a profile includes every feature, so
/// tests and embedders that never choose one get the full behaviour.
pub fn includes_feature(feature_tag: &str, cx: &App) -> bool {
    runtime_profile(cx).is_none_or(|profile| profile.includes(feature_tag))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[gpui::test]
    fn a_run_without_a_profile_includes_every_feature(cx: &mut gpui::TestAppContext) {
        cx.update(|cx| {
            assert!(includes_feature("anything", cx));
            set_runtime_profile(RuntimeProfile::new("lean", &["git"]), cx);
            assert!(includes_feature("git", cx));
            assert!(!includes_feature("debugger", cx));
            assert_eq!(runtime_profile(cx).map(|profile| profile.id), Some("lean"));
        });
    }
}
