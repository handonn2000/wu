use rustc_hir::{ExprKind, HirId, ImplItemKind, ItemKind, Node, TraitRef};
use rustc_hir::{Expr, def::Res};
use rustc_lint::{LateContext, LateLintPass};
use rustc_middle::ty::Ty;
use rustc_span::def_id::LOCAL_CRATE;

use crate::span_lint;

rustc_session::declare_lint! {
    /// ### What it does
    ///
    /// Flags `.detach()`, `.detach_and_log_err(..)` and `.detach_and_prompt_err(..)` on a GPUI
    /// `Task` or `Subscription` made directly inside a `Plugin::activate` method.
    ///
    /// ### Why is this bad?
    ///
    /// A detached task or subscription outlives the plugin: deactivating the plugin leaves it
    /// running. Hand it to the plugin's `EffectScope` with `effects().retain_task(..)` or
    /// `effects().retain_subscription(..)` instead, so that deactivation drops it.
    pub PLUGIN_DETACHED_EFFECT,
    Warn,
    "detaching a task or subscription inside `Plugin::activate`"
}

rustc_session::declare_lint! {
    /// ### What it does
    ///
    /// Flags `set_global` and `default_global` calls in crates named `plugin_*`.
    ///
    /// ### Why is this bad?
    ///
    /// A GPUI global set by a plugin stays after the plugin deactivates. Plugins share state
    /// through the services of their `PluginContext`, which the kernel removes with the plugin.
    pub PLUGIN_UNSCOPED_GLOBAL,
    Warn,
    "setting a GPUI global from a plugin crate"
}

pub(crate) struct PluginDetachedEffect;

rustc_session::impl_lint_pass!(PluginDetachedEffect => [PLUGIN_DETACHED_EFFECT]);

impl<'tcx> LateLintPass<'tcx> for PluginDetachedEffect {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if expr.span.from_expansion() {
            return;
        }
        let ExprKind::MethodCall(segment, receiver, _args, _span) = &expr.kind else {
            return;
        };
        if !matches!(
            segment.ident.name.as_str(),
            "detach" | "detach_and_log_err" | "detach_and_prompt_err"
        ) {
            return;
        }
        if !is_gpui_effect(cx, cx.typeck_results().expr_ty(receiver)) {
            return;
        }
        if !is_directly_in_plugin_activate(cx, expr.hir_id) {
            return;
        }
        span_lint(
            cx,
            PLUGIN_DETACHED_EFFECT,
            expr.span,
            "detached inside `Plugin::activate`, so it outlives the plugin; retain it in the plugin's `EffectScope`",
        );
    }
}

pub(crate) struct PluginUnscopedGlobal;

rustc_session::impl_lint_pass!(PluginUnscopedGlobal => [PLUGIN_UNSCOPED_GLOBAL]);

impl<'tcx> LateLintPass<'tcx> for PluginUnscopedGlobal {
    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if expr.span.from_expansion() {
            return;
        }
        let ExprKind::MethodCall(segment, receiver, _args, _span) = &expr.kind else {
            return;
        };
        if !matches!(segment.ident.name.as_str(), "set_global" | "default_global") {
            return;
        }
        if !cx
            .tcx
            .crate_name(LOCAL_CRATE)
            .as_str()
            .starts_with("plugin_")
        {
            return;
        }
        if !is_gpui_type(cx, cx.typeck_results().expr_ty(receiver)) {
            return;
        }
        span_lint(
            cx,
            PLUGIN_UNSCOPED_GLOBAL,
            expr.span,
            "a GPUI global set by a plugin outlives it; provide a service through `PluginContext` instead",
        );
    }
}

fn is_gpui_type(cx: &LateContext<'_>, ty: Ty<'_>) -> bool {
    let Some(adt) = ty.peel_refs().ty_adt_def() else {
        return false;
    };
    cx.tcx.crate_name(adt.did().krate).as_str() == "gpui"
}

/// GPUI re-exports the scheduler's `Task`, so either crate can own it.
fn is_gpui_effect(cx: &LateContext<'_>, ty: Ty<'_>) -> bool {
    let Some(adt) = ty.peel_refs().ty_adt_def() else {
        return false;
    };
    let did = adt.did();
    let crate_name = cx.tcx.crate_name(did.krate);
    if !matches!(crate_name.as_str(), "gpui" | "scheduler") {
        return false;
    }
    matches!(cx.tcx.item_name(did).as_str(), "Task" | "Subscription")
}

/// A closure between the expression and `activate` runs later, outside activation, so it is
/// not flagged.
fn is_directly_in_plugin_activate(cx: &LateContext<'_>, hir_id: HirId) -> bool {
    for (parent_id, node) in cx.tcx.hir_parent_iter(hir_id) {
        match node {
            Node::Expr(expr) if matches!(expr.kind, ExprKind::Closure(_)) => return false,
            Node::ImplItem(impl_item) => {
                return impl_item.ident.name.as_str() == "activate"
                    && matches!(impl_item.kind, ImplItemKind::Fn(..))
                    && implements_trait_named(cx, parent_id, "Plugin");
            }
            _ => {}
        }
    }
    false
}

fn implements_trait_named(cx: &LateContext<'_>, impl_item_hir_id: HirId, name: &str) -> bool {
    let owner = cx.tcx.hir_get_parent_item(impl_item_hir_id);
    let Node::Item(item) = cx.tcx.hir_node(owner.into()) else {
        return false;
    };
    let ItemKind::Impl(implementation) = &item.kind else {
        return false;
    };
    let Some(TraitRef { path, .. }) = implementation.of_trait.as_ref().map(|of| &of.trait_ref)
    else {
        return false;
    };
    match path.res {
        Res::Def(_, def_id) => cx.tcx.item_name(def_id).as_str() == name,
        _ => false,
    }
}
