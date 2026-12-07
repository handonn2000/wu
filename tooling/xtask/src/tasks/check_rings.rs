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

const HIGH_LEVEL_NON_SPI_CRATES: &[&str] = &[
    "wu",
    "remote_server",
    "git_ui",
    "debugger_ui",
    "agent_chat",
    "agent_harness",
    "project_panel",
    "outline_panel",
    "terminal_view",
    "search",
    "tasks_ui",
    "extensions_ui",
    "settings_ui",
];

const PLUGIN_BRIDGE_ALLOWLIST: &[&str] = &[];
/// Plugins are wired up only at bootstrap, so that every other crate reaches them through an SPI.
const PLUGIN_HOSTS: &[&str] = &["wu"];
const HYGIENE_ALLOW_COMMENT: &str = "// wu-kernel-allow: legacy-bootstrap";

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
        "check-rings: verified {} workspace crates (Ring 0 purity, *_spi isolation, plugin DAG, and effect hygiene)",
        graph.len()
    );
    Ok(())
}

fn build_workspace_graph(workspace: &Metadata) -> BTreeMap<String, BTreeSet<String>> {
    let packages = workspace.workspace_packages();
    let member_names: BTreeSet<&str> = packages.iter().map(|pkg| pkg.name.as_str()).collect();
    let mut graph = BTreeMap::new();
    for package in packages {
        let deps = package
            .dependencies
            .iter()
            .filter(|dependency| dependency.kind != DependencyKind::Development)
            .map(|dependency| dependency.name.as_str())
            .filter(|name| member_names.contains(name))
            .map(ToOwned::to_owned)
            .collect::<BTreeSet<_>>();
        graph.insert(package.name.to_string(), deps);
    }
    graph
}

pub fn check_ring_dependencies(graph: &BTreeMap<String, BTreeSet<String>>) -> Vec<String> {
    let mut violations = Vec::new();
    let ring_0_set: BTreeSet<&str> = RING_0_ALLOWLIST.iter().copied().collect();
    let high_level_set: BTreeSet<&str> = HIGH_LEVEL_NON_SPI_CRATES.iter().copied().collect();
    let bridge_allowlist: BTreeSet<&str> = PLUGIN_BRIDGE_ALLOWLIST.iter().copied().collect();

    if graph.contains_key("wu_kernel") {
        for (target, path) in transitive_closure(graph, "wu_kernel") {
            if !ring_0_set.contains(target.as_str()) {
                violations.push(format!(
                    "Ring 0 violation: `wu_kernel` transitively depends on non-Ring-0 crate `{target}` via {}",
                    path.join(" -> ")
                ));
            }
        }
    }

    for crate_name in graph.keys() {
        if crate_name.ends_with("_spi") {
            for (target, path) in transitive_closure(graph, crate_name) {
                if target == *crate_name {
                    continue;
                }
                if target.starts_with("plugin_") || high_level_set.contains(target.as_str()) {
                    violations.push(format!(
                        "SPI boundary violation: `{crate_name}` transitively depends on `{target}` via {}",
                        path.join(" -> ")
                    ));
                }
            }
        }

        if !crate_name.starts_with("plugin_") && !PLUGIN_HOSTS.contains(&crate_name.as_str()) {
            for dependency in graph.get(crate_name).into_iter().flatten() {
                if dependency.starts_with("plugin_") {
                    violations.push(format!(
                        "Plugin isolation violation: `{crate_name}` depends on `{dependency}`; only {} may depend on plugin crates",
                        PLUGIN_HOSTS.join(", ")
                    ));
                }
            }
        }

        if crate_name.starts_with("plugin_") && !bridge_allowlist.contains(crate_name.as_str()) {
            for (target, path) in transitive_closure(graph, crate_name) {
                if target != *crate_name && target.starts_with("plugin_") {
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

    fn map(entries: &[(&str, &[&str])]) -> BTreeMap<String, BTreeSet<String>> {
        entries
            .iter()
            .map(|(name, deps)| {
                (
                    (*name).to_owned(),
                    deps.iter().map(|dep| (*dep).to_owned()).collect(),
                )
            })
            .collect()
    }

    #[test]
    fn test_ring_dependency_violations_detected() {
        let bad_kernel = map(&[
            ("wu_kernel", &["gpui", "workspace"]),
            ("gpui", &[]),
            ("workspace", &[]),
        ]);
        let violations = check_ring_dependencies(&bad_kernel);
        assert!(
            violations.iter().any(
                |message| message.contains("Ring 0 violation") && message.contains("workspace")
            )
        );

        let bad_spi = map(&[("workspace_spi", &["git_ui"]), ("git_ui", &[])]);
        let violations = check_ring_dependencies(&bad_spi);
        assert!(violations.iter().any(
            |message| message.contains("SPI boundary violation") && message.contains("git_ui")
        ));

        let bad_sibling = map(&[("plugin_git", &["plugin_agent"]), ("plugin_agent", &[])]);
        let violations = check_ring_dependencies(&bad_sibling);
        assert!(violations.iter().any(|message| {
            message.contains("Sibling plugin violation") && message.contains("plugin_agent")
        }));
    }

    #[test]
    fn test_only_plugin_hosts_depend_on_plugins() {
        let graph = map(&[
            ("wu", &["agent_chat", "plugin_agent"]),
            ("agent_chat", &["agent_spi", "plugin_agent"]),
            ("agent_spi", &[]),
            ("plugin_agent", &["agent_spi"]),
        ]);
        let violations = check_ring_dependencies(&graph);
        assert_eq!(
            violations,
            vec![
                "Plugin isolation violation: `agent_chat` depends on `plugin_agent`; only wu may depend on plugin crates"
                    .to_owned()
            ]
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
