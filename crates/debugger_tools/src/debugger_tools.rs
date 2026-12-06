use gpui::AppContext as _;
mod dap_log;
pub use dap_log::*;

use gpui::App;

pub fn init(cx: &mut App) {
    workspace_spi::activate_contributions(
        "wu.debugger_tools.toolbar",
        |effects, cx| {
            workspace_spi::register_lazy_toolbar_item::<DapLogToolbarItemView>(
                effects,
                cx,
                9,
                |item, cx| item.act_as::<dap_log::DapLogView>(cx).is_some(),
                |_workspace, _window, cx| cx.new(|_| DapLogToolbarItemView::new()),
            );
        },
        cx,
    );
    dap_log::init(cx);
}
