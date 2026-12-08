// Tests for the `plugin_detached_effect` lint.

#![allow(unused)]

extern crate gpui;

use gpui::*;

trait Plugin {
    fn activate(&self, cx: &mut App);
}

struct Effects;

impl Effects {
    fn retain_task(&mut self, _task: Task<()>) {}
}

// ============================================================
// SHOULD WARN — detaching directly inside `Plugin::activate`
// ============================================================

struct DetachingPlugin;

impl Plugin for DetachingPlugin {
    fn activate(&self, cx: &mut App) {
        cx.observe_global::<u8>(|_| {}).detach();
        Task::ready(()).detach();
        Task::<Result<(), ()>>::ready(Ok(())).detach_and_log_err(cx);
    }
}

// ============================================================
// SHOULD NOT WARN
// ============================================================

// Retaining the task in the plugin's scope.
struct ScopedPlugin;

impl Plugin for ScopedPlugin {
    fn activate(&self, cx: &mut App) {
        let mut effects = Effects;
        effects.retain_task(Task::ready(()));
    }
}

// Detaching later, inside a callback that runs after activation.
struct CallbackPlugin;

impl Plugin for CallbackPlugin {
    fn activate(&self, cx: &mut App) {
        let _subscription = cx.observe_global::<u8>(|_| {
            Task::ready(()).detach();
        });
    }
}

// Detaching outside a plugin.
fn init(cx: &mut App) {
    cx.observe_global::<u8>(|_| {}).detach();
}

// A method named `activate` on something other than a plugin.
struct Window;

impl Window {
    fn activate(&self) {
        Task::ready(()).detach();
    }
}

fn main() {}
