//! Zed's debugger data layer is implemented in terms of 3 concepts:
//! - DAP store - that knows about all of the available debug sessions.
//! - Debug sessions - that bear responsibility of communicating with debug adapters and managing the state of each individual session.
//!   For the most part it is agnostic over the communication layer (it'll use RPC for peers and actual DAP requests for the host).
//! - Breakpoint store - that knows about all breakpoints set for a project.
//!
//! There are few reasons for this divide:
//! - Breakpoints persist across debug sessions and they're not really specific to any particular session. Sure, we have to send protocol messages for them
//!   (so they're a "thing" in the protocol), but we also want to set them before any session starts up.
//! - Debug clients are doing the heavy lifting, and this is where UI grabs all of it's data from. They also rely on breakpoint store during initialization to obtain
//!   current set of breakpoints.
//! - Since DAP store knows about all of the available debug sessions, it is responsible for routing RPC requests to sessions. It also knows how to find adapters for particular kind of session.

pub mod breakpoint_store;
pub mod dap_command;
pub mod dap_store;
mod inline_values;
pub mod locators;
pub mod memory;
pub mod session;

#[cfg(any(feature = "test-support", test))]
pub mod test;
pub use breakpoint_store::BreakpointWithPosition;
pub use inline_values::inline_values;
pub use memory::MemoryCell;

use std::sync::Arc;

use util::ResultExt as _;

use breakpoint_store::{ActiveStackFrame, BreakpointStore};
use dap::{DapLocator, DapRegistry, adapters::DebugAdapterName};
use dap_store::{DapStore, DapStoreEvent};
use futures::future::BoxFuture;
use gpui::{App, AppContext as _, Context, Entity, Global, SharedString};
use project::{
    Project, ProjectExtensions, ProjectStoreFactory, ProjectStoreInputs,
    task_inventory::DebugScenarioLocator,
};
use session::Session;
use task::{DebugScenario, TaskTemplate};

/// Attaches the breakpoint store to every project created from now on, and the debug adapter
/// store too when `sessions_enabled`. A profile without the debugger passes `false`, so its
/// projects keep breakpoints but never start a debug adapter.
pub fn init(sessions_enabled: bool, cx: &mut App) {
    let first_init = !cx.has_global::<DebugSessionsEnabled>();
    cx.set_global(DebugSessionsEnabled(sessions_enabled));
    if !first_init {
        return;
    }
    dap_store::register_locators(cx);
    project::task_inventory::set_debug_scenario_locators(
        |cx| {
            DapRegistry::global(cx)
                .locators()
                .into_values()
                .map(|locator| {
                    Arc::new(RegisteredLocator(locator)) as Arc<dyn DebugScenarioLocator>
                })
                .collect()
        },
        cx,
    );
    project::register_project_store_factory(DebuggerStoreFactory, cx);
}

/// Whether projects created from now on get a debug adapter store. Calling [`init`] again only
/// changes this, so a test or profile can turn sessions off after the debugger was set up.
struct DebugSessionsEnabled(bool);

impl Global for DebugSessionsEnabled {}

struct DebuggerStoreFactory;

impl ProjectStoreFactory for DebuggerStoreFactory {
    fn attach(
        &self,
        inputs: &ProjectStoreInputs,
        extensions: &mut ProjectExtensions,
        cx: &mut Context<Project>,
    ) {
        let breakpoint_store = cx.new(|_| match &inputs.remote {
            Some(remote) => BreakpointStore::remote(
                remote.project_id,
                remote.proto.clone(),
                inputs.buffer_store.clone(),
                inputs.worktree_store.clone(),
            ),
            None => {
                BreakpointStore::local(inputs.worktree_store.clone(), inputs.buffer_store.clone())
            }
        });
        if let Some(remote) = &inputs.remote {
            remote
                .proto
                .subscribe_to_entity(remote.project_id, &breakpoint_store);
            BreakpointStore::init(&remote.proto);
        }

        if cx.global::<DebugSessionsEnabled>().0 {
            let dap_store = cx.new(|cx| match &inputs.remote {
                Some(remote) => DapStore::new_remote(
                    remote.project_id,
                    remote.client.clone(),
                    breakpoint_store.clone(),
                    inputs.worktree_store.clone(),
                    inputs.node.clone(),
                    inputs.http_client.clone(),
                    inputs.fs.clone(),
                    cx,
                ),
                None => DapStore::new_local(
                    inputs.http_client.clone(),
                    inputs.node.clone(),
                    inputs.fs.clone(),
                    inputs.environment.clone(),
                    inputs
                        .toolchain_store
                        .read(cx)
                        .as_language_toolchain_store(),
                    inputs.worktree_store.clone(),
                    breakpoint_store.clone(),
                    false,
                    cx,
                ),
            });
            if let Some(remote) = &inputs.remote {
                remote
                    .proto
                    .subscribe_to_entity(remote.project_id, &dap_store);
                DapStore::init(&remote.proto, cx);
            }
            cx.subscribe(&dap_store, |_, _, event: &DapStoreEvent, cx| {
                if let DapStoreEvent::Notification(message) = event {
                    cx.emit(project::Event::Toast {
                        notification_id: "dap".into(),
                        message: message.clone(),
                        link: None,
                    });
                }
            })
            .detach();
            extensions.attach(dap_store).log_err();
        }
        extensions.attach(breakpoint_store).log_err();
    }
}

struct RegisteredLocator(Arc<dyn DapLocator>);

impl DebugScenarioLocator for RegisteredLocator {
    fn create_scenario<'a>(
        &'a self,
        task: &'a TaskTemplate,
        resolved_label: &'a str,
        adapter: &'a SharedString,
    ) -> BoxFuture<'a, Option<DebugScenario>> {
        Box::pin(async move {
            self.0
                .create_scenario(task, resolved_label, &DebugAdapterName(adapter.clone()))
                .await
        })
    }
}

/// The debugger's view of a [`Project`]: its stores are attached when the project is created,
/// and absent from projects created before [`init`] ran.
pub trait ProjectDebuggerExt {
    fn breakpoint_store(&self) -> Option<Entity<BreakpointStore>>;
    /// Only projects created while debug sessions are enabled carry one.
    fn dap_store(&self) -> Option<Entity<DapStore>>;
    fn active_debug_session(&self, cx: &App) -> Option<(Entity<Session>, ActiveStackFrame)>;
}

impl ProjectDebuggerExt for Project {
    fn breakpoint_store(&self) -> Option<Entity<BreakpointStore>> {
        self.extension::<BreakpointStore>()
    }

    fn dap_store(&self) -> Option<Entity<DapStore>> {
        self.extension::<DapStore>()
    }

    fn active_debug_session(&self, cx: &App) -> Option<(Entity<Session>, ActiveStackFrame)> {
        let active_position = self.breakpoint_store()?.read(cx).active_position()?.clone();
        let session = self
            .dap_store()?
            .read(cx)
            .session_by_id(active_position.session_id)?;
        Some((session, active_position))
    }
}
