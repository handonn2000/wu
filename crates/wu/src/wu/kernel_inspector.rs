use editor::Editor;
use gpui::{App, AppContext as _, actions};
use workspace::Workspace;
use wu_kernel::{PluginRegistry, PluginSummary, RuntimeProfile};

actions!(
    kernel_inspector,
    [
        /// Opens a report of every plugin the kernel knows: whether it is active, the services it
        /// needs and provides, and how many cleanup steps it holds.
        ShowPlugins,
    ]
);

pub fn init(cx: &mut App) {
    cx.observe_new(|workspace: &mut Workspace, _, _| {
        workspace.register_action(|workspace, _: &ShowPlugins, window, cx| {
            let report = plugin_report(
                wu_kernel::runtime_profile(cx),
                &PluginRegistry::global(cx).plugin_summaries(),
            );
            let project = workspace.project().clone();
            let buffer = project.update(cx, |project, cx| {
                project.create_local_buffer(&report, None, true, cx)
            });
            let editor = cx.new(|cx| Editor::for_buffer(buffer, Some(project), window, cx));
            workspace.add_item_to_active_pane(Box::new(editor), None, true, window, cx);
        });
    })
    .detach();
}

pub(crate) fn plugin_report(profile: RuntimeProfile, plugins: &[PluginSummary]) -> String {
    let active = plugins.iter().filter(|plugin| plugin.active).count();
    let mut report = format!(
        "# Plugin kernel\n\nProfile: {profile}\nPlugins: {active} active of {}\n\n| Plugin | Active | Cleanup steps | Requires | Provides |\n| --- | --- | --- | --- | --- |\n",
        plugins.len()
    );
    for plugin in plugins {
        report.push_str(&format!(
            "| {} (`{}`) | {} | {} | {} | {} |\n",
            plugin.display_name,
            plugin.id,
            if plugin.active { "yes" } else { "no" },
            plugin.effect_count,
            plugin.requires.join(", "),
            plugin.provides.join(", "),
        ));
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use wu_kernel::PluginId;

    #[test]
    fn test_plugin_report_lists_every_plugin() {
        let plugins = [
            PluginSummary {
                id: PluginId::new_static("wu.agent.codex"),
                display_name: "Codex".into(),
                active: true,
                effect_count: 2,
                requires: vec!["AgentRegistry"],
                provides: Vec::new(),
            },
            PluginSummary {
                id: PluginId::new_static("wu.feature.terminal"),
                display_name: "Wu Feature: terminal".into(),
                active: false,
                effect_count: 0,
                requires: Vec::new(),
                provides: vec!["Terminal"],
            },
        ];
        let report = plugin_report(RuntimeProfile::Creator, &plugins);
        assert!(report.contains("Profile: creator\nPlugins: 1 active of 2"));
        assert!(report.contains("| Codex (`wu.agent.codex`) | yes | 2 | AgentRegistry |  |"));
        assert!(
            report.contains(
                "| Wu Feature: terminal (`wu.feature.terminal`) | no | 0 |  | Terminal |"
            )
        );
    }
}
