use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result, bail};
use cargo_metadata::{DependencyKind, Metadata};
use clap::Parser;

use crate::workspace::load_workspace_packages;

#[derive(Parser)]
pub struct CheckRingsArgs {}

const RING_0_ALLOWLIST: &[&str] = &[
    "wu_kernel",
    "collections",
    "derive_refineable",
    "gpui",
    "gpui_macros",
    "gpui_shared_string",
    "gpui_util",
    "http_client",
    "path",
    "perf",
    "refineable",
    "scheduler",
    "sum_tree",
    "util",
    "util_macros",
    "zlog",
    "ztracing",
    "ztracing_macro",
];

const KERNEL_CRATE: &str = "wu_kernel";

const PLUGIN_BRIDGE_ALLOWLIST: &[&str] = &[];
const HYGIENE_ALLOW_COMMENT: &str = "// wu-kernel-allow: legacy-bootstrap";

/// A crate's place in the plugin architecture, declared in its `Cargo.toml` as
/// `[package.metadata.wu] ring = "..."`. Crates that declare nothing are ordinary libraries.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ring {
    /// The plugin kernel, which may depend only on Ring 0 crates.
    Kernel,
    /// Traits and value types that plugins and hosts share.
    Spi,
    /// A library that plugins and apps build on but that needs more than SPIs, such as workspace
    /// or extension machinery. No SPI may depend on one.
    Host,
    /// A feature that the app starts as a plugin. Only apps may depend on it.
    Plugin,
    /// A composition root that wires plugins together.
    App,
}

impl Ring {
    fn parse(value: &str) -> Option<Self> {
        match value {
            "kernel" => Some(Self::Kernel),
            "spi" => Some(Self::Spi),
            "host" => Some(Self::Host),
            "plugin" => Some(Self::Plugin),
            "app" => Some(Self::App),
            _ => None,
        }
    }
}

#[derive(Default)]
pub struct WorkspaceGraph {
    pub dependencies: BTreeMap<String, BTreeSet<String>>,
    pub rings: BTreeMap<String, Ring>,
    pub invalid_rings: Vec<String>,
}

impl WorkspaceGraph {
    fn ring(&self, crate_name: &str) -> Option<Ring> {
        self.rings.get(crate_name).copied()
    }

    fn crates_in(&self, ring: Ring) -> Vec<&str> {
        self.rings
            .iter()
            .filter(|(_, crate_ring)| **crate_ring == ring)
            .map(|(crate_name, _)| crate_name.as_str())
            .collect()
    }
}

pub fn run_check_rings(_args: CheckRingsArgs) -> Result<()> {
    let workspace = load_workspace_packages()?;
    let graph = build_workspace_graph(&workspace);
    let mut violations = check_ring_dependencies(&graph);

    let crates_dir = workspace.workspace_root.as_std_path().join("crates");
    violations.extend(check_plugin_source_hygiene(&crates_dir)?);

    if !violations.is_empty() {
        bail!(
            "architectural ring / plugin hygiene violations found:\n- {}",
            violations.join("\n- ")
        );
    }

    println!(
        "check-rings: verified {} workspace crates (Ring 0 purity, SPI isolation, plugin DAG, and effect hygiene)",
        graph.dependencies.len()
    );
    Ok(())
}

#[derive(Parser)]
pub struct PluginLintsArgs {
    /// Print the crates to lint instead of running Dylint.
    #[arg(long)]
    list: bool,
}

/// Runs the plugin Dylint rules on every crate that can implement a plugin.
#[allow(clippy::disallowed_methods, reason = "tooling is exempt")]
pub fn run_plugin_lints(args: PluginLintsArgs) -> Result<()> {
    let workspace = load_workspace_packages()?;
    let graph = build_workspace_graph(&workspace);
    let targets = plugin_lint_targets(&graph);
    if args.list {
        for target in &targets {
            println!("{target}");
        }
        return Ok(());
    }

    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
    let mut command = std::process::Command::new(cargo);
    command.args(["dylint", "--all", "--"]);
    for target in &targets {
        command.args(["-p", target]);
    }
    let status = command.status().context(
        "failed to run `cargo dylint`; install it with `cargo install cargo-dylint dylint-link`",
    )?;
    if !status.success() {
        bail!("plugin lints failed: {status}");
    }
    Ok(())
}

/// The kernel and every non-app crate that depends on it: only they can implement `Plugin`.
/// Apps are left out because their bootstrap stages wrap legacy `init` calls on purpose.
pub fn plugin_lint_targets(graph: &WorkspaceGraph) -> Vec<&str> {
    graph
        .dependencies
        .iter()
        .filter(|(crate_name, crate_dependencies)| {
            crate_name.as_str() == KERNEL_CRATE || crate_dependencies.contains(KERNEL_CRATE)
        })
        .map(|(crate_name, _)| crate_name.as_str())
        .filter(|crate_name| graph.ring(crate_name) != Some(Ring::App))
        .collect()
}

fn build_workspace_graph(workspace: &Metadata) -> WorkspaceGraph {
    let packages = workspace.workspace_packages();
    let member_names: BTreeSet<&str> = packages.iter().map(|pkg| pkg.name.as_str()).collect();
    let mut graph = WorkspaceGraph::default();
    for package in packages {
        let deps = package
            .dependencies
            .iter()
            .filter(|dependency| dependency.kind != DependencyKind::Development)
            .map(|dependency| dependency.name.as_str())
            .filter(|name| member_names.contains(name))
            .map(ToOwned::to_owned)
            .collect::<BTreeSet<_>>();
        graph.dependencies.insert(package.name.to_string(), deps);
        if let Some(value) = package.metadata.pointer("/wu/ring") {
            match value.as_str().and_then(Ring::parse) {
                Some(ring) => {
                    graph.rings.insert(package.name.to_string(), ring);
                }
                None => graph.invalid_rings.push(format!(
                    "`{}` declares unknown ring {value}; use \"kernel\", \"spi\", \"host\", \"plugin\" or \"app\"",
                    package.name
                )),
            }
        }
    }
    graph
}

pub fn check_ring_dependencies(graph: &WorkspaceGraph) -> Vec<String> {
    let mut violations = graph.invalid_rings.clone();
    let dependencies = &graph.dependencies;
    let ring_0_set: BTreeSet<&str> = RING_0_ALLOWLIST.iter().copied().collect();
    let bridge_allowlist: BTreeSet<&str> = PLUGIN_BRIDGE_ALLOWLIST.iter().copied().collect();
    let apps = graph.crates_in(Ring::App);

    for kernel in graph.crates_in(Ring::Kernel) {
        for (target, path) in transitive_closure(dependencies, kernel) {
            if !ring_0_set.contains(target.as_str()) {
                violations.push(format!(
                    "Ring 0 violation: `{kernel}` transitively depends on non-Ring-0 crate `{target}` via {}",
                    path.join(" -> ")
                ));
            }
        }
    }

    for crate_name in dependencies.keys() {
        let ring = graph.ring(crate_name);

        // The `plugin_` prefix is a naming convention only; the ring rules follow the metadata, so a
        // prefixed crate that forgot it would silently escape them.
        if crate_name.starts_with("plugin_") && ring != Some(Ring::Plugin) {
            violations.push(format!(
                "Ring declaration missing: `{crate_name}` must declare `[package.metadata.wu] ring = \"plugin\"`"
            ));
        }

        // Only crates that depend on the kernel can implement a plugin, and `plugin-lints` picks
        // its crates by ring, so an untagged one would escape the plugin lints.
        if ring.is_none()
            && dependencies
                .get(crate_name)
                .is_some_and(|crate_dependencies| crate_dependencies.contains(KERNEL_CRATE))
        {
            violations.push(format!(
                "Ring declaration missing: `{crate_name}` depends on `{KERNEL_CRATE}` and must declare `[package.metadata.wu] ring`"
            ));
        }

        for dependency in dependencies.get(crate_name).into_iter().flatten() {
            if graph.ring(dependency) == Some(Ring::App) {
                violations.push(format!(
                    "App dependency violation: `{crate_name}` depends on the app `{dependency}`"
                ));
            }
        }

        if ring == Some(Ring::Spi) {
            for (target, path) in transitive_closure(dependencies, crate_name) {
                let target_ring = graph.ring(&target);
                if matches!(target_ring, Some(Ring::Host | Ring::Plugin | Ring::App)) {
                    violations.push(format!(
                        "SPI boundary violation: `{crate_name}` transitively depends on `{target}` via {}",
                        path.join(" -> ")
                    ));
                }
            }
        }

        if ring != Some(Ring::App) {
            for dependency in dependencies.get(crate_name).into_iter().flatten() {
                if graph.ring(dependency) == Some(Ring::Plugin) {
                    violations.push(format!(
                        "Plugin isolation violation: `{crate_name}` depends on `{dependency}`; only {} may depend on plugin crates",
                        apps.join(", ")
                    ));
                }
            }
        }

        if ring == Some(Ring::Plugin) && !bridge_allowlist.contains(crate_name.as_str()) {
            for (target, path) in transitive_closure(dependencies, crate_name) {
                if graph.ring(&target) == Some(Ring::Plugin) {
                    violations.push(format!(
                        "Sibling plugin violation: `{crate_name}` transitively depends on `{target}` via {}",
                        path.join(" -> ")
                    ));
                }
            }
        }
    }

    violations
}

fn transitive_closure(
    graph: &BTreeMap<String, BTreeSet<String>>,
    root: &str,
) -> Vec<(String, Vec<String>)> {
    let mut results = Vec::new();
    let mut visited = BTreeSet::from([root.to_owned()]);
    let mut parents: BTreeMap<String, String> = BTreeMap::new();
    let mut queue = VecDeque::from([root.to_owned()]);

    while let Some(current) = queue.pop_front() {
        if let Some(deps) = graph.get(&current) {
            for dep in deps {
                if visited.insert(dep.clone()) {
                    parents.insert(dep.clone(), current.clone());
                    let path = reconstruct_path(&parents, root, dep);
                    results.push((dep.clone(), path));
                    queue.push_back(dep.clone());
                }
            }
        }
    }

    results
}

fn reconstruct_path(parents: &BTreeMap<String, String>, root: &str, target: &str) -> Vec<String> {
    let mut path = vec![target.to_owned()];
    let mut cursor = target;
    while cursor != root {
        let Some(parent) = parents.get(cursor) else {
            break;
        };
        path.push(parent.clone());
        cursor = parent.as_str();
    }
    path.reverse();
    path
}

pub fn check_plugin_source_hygiene(crates_dir: &Path) -> Result<Vec<String>> {
    let mut violations = Vec::new();
    if !crates_dir.exists() {
        return Ok(violations);
    }

    let mut rs_files = Vec::new();
    collect_rust_files(crates_dir, &mut rs_files)?;
    rs_files.sort();

    for path in rs_files {
        let relative = path.strip_prefix(crates_dir).unwrap_or(&path);
        let is_plugin_crate = relative
            .components()
            .next()
            .and_then(|component| component.as_os_str().to_str())
            .is_some_and(|dir_name| dir_name.starts_with("plugin_"));

        let content = fs::read_to_string(&path)
            .with_context(|| format!("reading plugin source {}", path.display()))?;
        scan_plugin_file_hygiene(&path, &content, is_plugin_crate, &mut violations);
    }

    Ok(violations)
}

fn collect_rust_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    for entry in fs::read_dir(dir).with_context(|| format!("reading dir {}", dir.display()))? {
        let entry = entry?;
        let path = entry.path();
        if path.is_dir() {
            collect_rust_files(&path, out)?;
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
    Ok(())
}

fn scan_plugin_file_hygiene(
    path: &Path,
    content: &str,
    is_plugin_crate: bool,
    violations: &mut Vec<String>,
) {
    let non_test_content = strip_cfg_test_tail(content);
    let mut in_plugin_impl = false;
    let mut plugin_impl_depth: i32 = 0;
    let mut in_activate_fn = false;
    let mut activate_fn_depth: i32 = 0;

    for (zero_based_line, raw_line) in non_test_content.lines().enumerate() {
        let line_number = zero_based_line + 1;
        let line = raw_line.trim();

        if line.contains(HYGIENE_ALLOW_COMMENT) {
            continue;
        }

        if is_plugin_crate
            && (line.contains("cx.set_global(") || line.contains("cx.default_global"))
        {
            violations.push(format!(
                "{}:{line_number}: plugin_unscoped_global — register services via `PluginContext` instead of raw GPUI globals",
                path.display()
            ));
        }

        if !in_plugin_impl && line.contains("impl ") && line.contains("Plugin for ") {
            in_plugin_impl = true;
            plugin_impl_depth = 0;
        }

        if in_plugin_impl && !in_activate_fn && line.contains("fn activate(") {
            in_activate_fn = true;
            activate_fn_depth = 0;
        }

        let enforce_activate = in_activate_fn && (in_plugin_impl || is_plugin_crate);
        if enforce_activate && (line.contains(".detach()") || line.contains(".detach_and_log_err("))
        {
            violations.push(format!(
                "{}:{line_number}: plugin_detached_effect — bind subscriptions/tasks to `plugin_context.effects()` instead of `.detach()` inside `Plugin::activate`",
                path.display()
            ));
        }

        let open_braces = raw_line.matches('{').count() as i32;
        let close_braces = raw_line.matches('}').count() as i32;
        if in_activate_fn {
            activate_fn_depth += open_braces - close_braces;
            if activate_fn_depth <= 0 && close_braces > 0 {
                in_activate_fn = false;
            }
        }
        if in_plugin_impl {
            plugin_impl_depth += open_braces - close_braces;
            if plugin_impl_depth <= 0 && close_braces > 0 {
                in_plugin_impl = false;
            }
        }
    }
}

fn strip_cfg_test_tail(content: &str) -> &str {
    content.split("#[cfg(test)]").next().unwrap_or(content)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn graph(entries: &[(&str, &[&str])], rings: &[(&str, Ring)]) -> WorkspaceGraph {
        WorkspaceGraph {
            dependencies: entries
                .iter()
                .map(|(name, deps)| {
                    (
                        (*name).to_owned(),
                        deps.iter().map(|dep| (*dep).to_owned()).collect(),
                    )
                })
                .collect(),
            rings: rings
                .iter()
                .map(|(name, ring)| ((*name).to_owned(), *ring))
                .collect(),
            invalid_rings: Vec::new(),
        }
    }

    #[test]
    fn test_ring_dependency_violations_detected() {
        let bad_kernel = graph(
            &[
                ("wu_kernel", &["gpui", "workspace"]),
                ("gpui", &[]),
                ("workspace", &[]),
            ],
            &[("wu_kernel", Ring::Kernel)],
        );
        let violations = check_ring_dependencies(&bad_kernel);
        assert!(
            violations.iter().any(
                |message| message.contains("Ring 0 violation") && message.contains("workspace")
            )
        );

        let bad_spi = graph(
            &[("agent_spi", &["git_ui"]), ("git_ui", &[])],
            &[("agent_spi", Ring::Spi), ("git_ui", Ring::Plugin)],
        );
        let violations = check_ring_dependencies(&bad_spi);
        assert!(violations.iter().any(
            |message| message.contains("SPI boundary violation") && message.contains("git_ui")
        ));

        let bad_sibling = graph(
            &[("debugger_ui", &["git_ui"]), ("git_ui", &[])],
            &[("debugger_ui", Ring::Plugin), ("git_ui", Ring::Plugin)],
        );
        let violations = check_ring_dependencies(&bad_sibling);
        assert!(violations.iter().any(|message| {
            message.contains("Sibling plugin violation") && message.contains("`git_ui`")
        }));
    }

    #[test]
    fn test_only_apps_depend_on_plugins() {
        let graph = graph(
            &[
                ("wu", &["agent_chat", "plugin_agent"]),
                ("settings_ui", &["agent_chat"]),
                ("agent_chat", &["agent_spi"]),
                ("agent_spi", &[]),
                ("plugin_agent", &["agent_spi"]),
            ],
            &[
                ("wu", Ring::App),
                ("agent_chat", Ring::Plugin),
                ("agent_spi", Ring::Spi),
                ("plugin_agent", Ring::Plugin),
            ],
        );
        let violations = check_ring_dependencies(&graph);
        assert_eq!(
            violations,
            vec![
                "Plugin isolation violation: `settings_ui` depends on `agent_chat`; only wu may depend on plugin crates"
                    .to_owned()
            ]
        );
    }

    #[test]
    fn test_prefixed_plugin_crates_must_declare_their_ring() {
        let graph = graph(&[("plugin_demo", &[])], &[]);
        assert_eq!(
            check_ring_dependencies(&graph),
            vec![
                "Ring declaration missing: `plugin_demo` must declare `[package.metadata.wu] ring = \"plugin\"`"
                    .to_owned()
            ]
        );
    }

    #[test]
    fn test_kernel_dependents_must_declare_a_ring_and_nothing_depends_on_an_app() {
        let graph = graph(
            &[
                ("wu_kernel", &[]),
                ("helper", &["wu_kernel"]),
                ("tool", &["wu"]),
                ("wu", &["wu_kernel"]),
            ],
            &[("wu_kernel", Ring::Kernel), ("wu", Ring::App)],
        );
        assert_eq!(
            check_ring_dependencies(&graph),
            vec![
                "Ring declaration missing: `helper` depends on `wu_kernel` and must declare `[package.metadata.wu] ring`"
                    .to_owned(),
                "App dependency violation: `tool` depends on the app `wu`".to_owned(),
            ]
        );
    }

    #[test]
    fn test_spi_must_not_depend_on_a_host() {
        let graph = graph(
            &[("agent_spi", &["workspace_host"]), ("workspace_host", &[])],
            &[("agent_spi", Ring::Spi), ("workspace_host", Ring::Host)],
        );
        assert!(check_ring_dependencies(&graph).iter().any(|message| {
            message.contains("SPI boundary violation") && message.contains("workspace_host")
        }));
    }

    #[test]
    fn test_plugin_lints_cover_kernel_dependents_except_apps() {
        let graph = graph(
            &[
                ("wu_kernel", &[]),
                ("agent_spi", &["wu_kernel"]),
                ("plugin_demo", &["wu_kernel", "agent_spi"]),
                ("git_ui", &["agent_spi"]),
                ("wu", &["wu_kernel", "plugin_demo"]),
            ],
            &[
                ("wu_kernel", Ring::Kernel),
                ("agent_spi", Ring::Spi),
                ("plugin_demo", Ring::Plugin),
                ("git_ui", Ring::Plugin),
                ("wu", Ring::App),
            ],
        );
        assert_eq!(
            plugin_lint_targets(&graph),
            vec!["agent_spi", "plugin_demo", "wu_kernel"]
        );
    }

    #[test]
    fn test_plugin_source_hygiene_scanner() {
        let source = r#"
pub struct MyPlugin;
impl Plugin for MyPlugin {
    fn activate(&self, ctx: &mut PluginContext<'_>, cx: &mut App) -> Result<()> {
        cx.set_global(Foo);
        cx.observe_global::<Foo>(|_| {}).detach();
        cx.observe_global::<Foo>(|_| {}).detach(); // wu-kernel-allow: legacy-bootstrap
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    fn helper(cx: &mut App) {
        cx.set_global(Foo);
        cx.observe_global::<Foo>(|_| {}).detach();
    }
}
"#;
        let mut violations = Vec::new();
        scan_plugin_file_hygiene(
            Path::new("crates/plugin_demo/src/plugin_demo.rs"),
            source,
            true,
            &mut violations,
        );
        assert_eq!(violations.len(), 2);
        assert!(violations[0].contains("plugin_unscoped_global"));
        assert!(violations[1].contains("plugin_detached_effect"));
    }
}
