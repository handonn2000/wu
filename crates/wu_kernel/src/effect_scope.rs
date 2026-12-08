use std::rc::Rc;

use anyhow::Result;
use gpui::{App, Subscription, Task};

pub(crate) type BeforeDeactivateGuard = Rc<dyn Fn(&mut App) -> Task<Result<bool>>>;

/// Reversible side-effect scope bound to a plugin's active lifetime.
///
/// Effects, retained GPUI [`Subscription`]s, and retained [`Task`]s are disposed in strict
/// LIFO order when the plugin is deactivated or rolled back after a failed activation.
#[derive(Default)]
pub struct EffectScope {
    pub(crate) before_deactivate: Vec<BeforeDeactivateGuard>,
    disposers: Vec<Box<dyn FnOnce(&mut App)>>,
}

impl EffectScope {
    pub fn effect(&mut self, cleanup: impl FnOnce(&mut App) + 'static) {
        self.disposers.push(Box::new(cleanup));
    }

    pub fn retain_subscription(&mut self, subscription: Subscription) {
        self.effect(move |_cx| drop(subscription));
    }

    pub fn retain_task(&mut self, task: Task<()>) {
        self.effect(move |_cx| drop(task));
    }

    pub fn on_before_deactivate(
        &mut self,
        guard: impl Fn(&mut App) -> Task<Result<bool>> + 'static,
    ) {
        self.before_deactivate.push(Rc::new(guard));
    }

    pub fn effect_count(&self) -> usize {
        self.disposers.len()
    }

    pub fn dispose(&mut self, cx: &mut App) {
        self.before_deactivate.clear();
        while let Some(dispose_effect) = self.disposers.pop() {
            dispose_effect(cx);
        }
    }
}
