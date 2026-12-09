# Wu architecture

Wu is a Zed-derived editor whose features start through a small plugin kernel. The IDE boots once,
in a fixed order, and never stops. Agents and extensions are plugins that can be started and
stopped while Wu runs. This document is the rulebook for that split: where a crate belongs, how a
plugin is written, and how a profile chooses what starts.

## Rings

Every crate that takes part in the plugin architecture declares its ring in `Cargo.toml`:

```toml
[package.metadata.wu]
ring = "plugin"
```

| Ring | What it holds | May depend on | Examples |
| --- | --- | --- | --- |
| `kernel` | The plugin registry, service keys, effect scopes | Ring 0 crates only (`gpui`, `collections`, `util`, ...) | `wu_kernel` |
| `spi` | Traits and value types that plugins and hosts share | Anything except `host`, `plugin` and `app` crates | `agent_spi`, `agent_chat_settings_content` |
| `host` | Libraries plugins build on that need more than SPIs | Anything except `plugin` and `app` crates | `workspace_spi`, `agent_harness`, `extension_host`, `project_debugger`, `terminal_view`, `search` |
| `plugin` | A feature that an app starts | Kernel, SPI, host and ordinary crates; never another plugin | `agent_chat`, `git_ui`, `debugger_ui`, `plugin_agent_*` |
| `app` | A composition root that wires plugins together | Anything; nothing may depend on an app | `wu`, `remote_server` |

Crates with no ring are ordinary libraries, most of them inherited from Zed. Two kinds must
declare one: a crate named `plugin_*` (it must be `plugin`), and any crate that depends directly
on `wu_kernel`.

`cargo xtask check-rings` enforces the table on every PR. `cargo xtask plugin-lints` runs the
Dylint rules `plugin_detached_effect` and `plugin_unscoped_global` on the kernel and every non-app
crate that depends on it, because only those crates can implement `Plugin`. Run
`cargo xtask plugin-lints --list` to see which crates that is.

## Lifecycle

There are two kinds of plugin, and the kernel enforces the difference.

- **One-way** (`with_reloadable(false)`): starts once and never stops. The desktop bootstrap
  stages and IDE features in `crates/wu/src/bootstrap.rs`, the remote server's stages, and the
  agent SPI registries are one-way. They wrap Zed's `init(cx)` calls in `LegacyInitPlugin`.
- **Reversible** (the default): can be deactivated and activated again while Wu runs. Agent
  profiles (`agent_harness::AgentProfilePlugin`), agent chat, IDE agent tools and extensions are
  reversible.

`PluginRegistry::deactivate_plugin` refuses, with `KernelError::DeactivationBlocked`, any
deactivation whose cascade of dependents reaches a one-way plugin, and changes nothing. Do not try
to make IDE features reversible: they set globals, register actions and patch the workspace in ways
Zed never undoes.

A reversible plugin must leave nothing behind when it stops:

- Register services through `PluginContext` (`provide_shared`, `provide_foreground`), not GPUI
  globals.
- Keep every subscription, task and cleanup in the plugin's `EffectScope`
  (`plugin_context.effects()`); never `.detach()` inside `activate`.
- Test it with `wu_kernel::verify_plugin_reversibility`, which activates, exercises and deactivates
  the plugin twice and checks the registry returns to its baseline.

## Writing a plugin

1. Put it in its own crate with `ring = "plugin"`. Name it `plugin_*` if it is an agent or other
   feature without an upstream Zed crate.
2. Implement `wu_kernel::Plugin`: a `PluginManifest` with a stable `PluginId`, the service keys it
   `requires_*`, `optional_*` and `provides_*`, and `activate`.
3. Share types with other plugins through an SPI or host crate, never by depending on the other
   plugin.
4. Start it from the app in `crates/wu/src/bootstrap.rs`: a one-way IDE feature gets an entry in
   its group's list in `ide_features`; an agent's `init` is called from `start_agents`.
5. Add a reversibility test if the plugin is reversible.

Settings namespaces and agent id spellings are registered at link time with `inventory`, not
through the kernel, because settings files and saved chats are parsed before any plugin starts.

## Optional project stores

A plugin that adds state to every `Project` registers a `project::ProjectStoreFactory` before any
project opens. The factory attaches its stores to `ProjectExtensions`, and consumers look them up as
`Option`s, so a profile without the feature runs without a panic. `project_debugger` is the
example: the bootstrap attaches breakpoint stores in every profile, and the `Debugger` feature
group turns on debug sessions. `project` itself does not depend on `dap` or `extension`.

## Profiles

A profile is data owned by the app, not by the kernel. `wu_kernel::RuntimeProfile` is only an id
and a list of feature tags.

- Desktop: `DesktopProfile` and `FeatureGroup` in `crates/wu/src/wu/runtime_profiles.rs`.
  `standard` (default), `minimal` and `creator`; choose with `wu --profile <id>` or `WU_PROFILE`.
- Remote server: `headless-server` and `headless-minimal` in `crates/remote_server/src/server.rs`;
  choose with `WU_REMOTE_PROFILE`.

To add a profile, add a variant and its feature list in the host crate; the kernel does not change.
To add a feature group, add a `FeatureGroup` variant, its tag, and its features in `ide_features`.

The app starts features in two phases. First the five bootstrap stages activate; a failure there
stops Wu from opening. Then `start_feature_groups` starts each feature of the profile as its own
plugin (`wu.feature.<group>.<feature>`) and each agent through its own `init`. A feature or agent
that fails is logged and left out, and the rest of Wu still opens.
Every profile is built into the same binary, so a profile saves memory and work only for what it
does not start. `docs/memory-benchmark.md` records what each profile costs.
