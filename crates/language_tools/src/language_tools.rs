mod highlights_tree_view;
mod key_context_view;
pub mod lsp_button;
pub mod lsp_log_view;
mod syntax_tree_view;

#[cfg(test)]
mod lsp_log_view_tests;

use gpui::{App, AppContext, Entity};

pub use highlights_tree_view::{HighlightsTreeToolbarItemView, HighlightsTreeView};
pub use lsp_log_view::LspLogView;
pub use syntax_tree_view::{SyntaxTreeToolbarItemView, SyntaxTreeView};
use ui::{Context, Window};
use workspace::{Item, ItemHandle, SplitDirection, Workspace};

pub fn init(cx: &mut App) {
    workspace_spi::activate_contributions(
        "wu.language_tools.toolbar",
        |effects, cx| {
            workspace_spi::register_lazy_toolbar_item::<lsp_log_view::LspLogToolbarItemView>(
                effects,
                cx,
                8,
                |item, cx| item.act_as::<lsp_log_view::LspLogView>(cx).is_some(),
                |_workspace, _window, cx| cx.new(|_| lsp_log_view::LspLogToolbarItemView::new()),
            );
            workspace_spi::register_lazy_toolbar_item::<SyntaxTreeToolbarItemView>(
                effects,
                cx,
                10,
                |item, cx| item.act_as::<SyntaxTreeView>(cx).is_some(),
                |_workspace, _window, cx| cx.new(|_| SyntaxTreeToolbarItemView::new()),
            );
            workspace_spi::register_lazy_toolbar_item::<HighlightsTreeToolbarItemView>(
                effects,
                cx,
                11,
                |item, cx| item.act_as::<HighlightsTreeView>(cx).is_some(),
                |_workspace, _window, cx| cx.new(|_| HighlightsTreeToolbarItemView::new()),
            );
        },
        cx,
    );
    workspace_spi::activate_contributions(
        "wu.language_tools.status",
        |effects, cx| {
            workspace_spi::register_status_item(
                effects,
                cx,
                0,
                workspace_spi::StatusSide::Left,
                |workspace, window, cx| {
                    let handle = ui::PopoverMenuHandle::default();
                    let button = cx.new(|cx| {
                        lsp_button::LspButton::new(workspace, handle.clone(), window, cx)
                    });
                    workspace.register_action(move |_, _: &lsp_button::ToggleMenu, window, cx| {
                        handle.toggle(window, cx)
                    });
                    button
                },
            );
        },
        cx,
    );
    highlights_tree_view::init(cx);
    lsp_log_view::init(false, cx);
    syntax_tree_view::init(cx);
    key_context_view::init(cx);
}

fn get_or_create_tool<T>(
    workspace: &mut Workspace,
    destination: SplitDirection,
    window: &mut Window,
    cx: &mut Context<Workspace>,
    new_tool: impl FnOnce(&mut Window, &mut Context<T>) -> T,
) -> Entity<T>
where
    T: Item,
{
    if let Some(item) = workspace.item_of_type::<T>(cx) {
        return item;
    }

    let new_tool = cx.new(|cx| new_tool(window, cx));
    match workspace.find_pane_in_direction(destination, cx) {
        Some(right_pane) => {
            workspace.add_item(
                right_pane,
                new_tool.boxed_clone(),
                None,
                true,
                true,
                window,
                cx,
            );
        }
        None => {
            workspace.split_item(destination, new_tool.boxed_clone(), window, cx);
        }
    }
    new_tool
}
