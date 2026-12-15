use alloc::boxed::Box;
use esp_hal::rtc_cntl::SocResetReason;

use crate::{
    frosty_ui::FrostyUi,
    ui::{UserInteraction, Workflow},
    widget_tree::WidgetTree,
};

/// A host can reset the device over its USB serial line without the user knowing, so each such
/// reset blocks boot until the user swipes the warning away.
pub fn show_if_reset_by_computer(ui: &mut FrostyUi) {
    if !is_from_computer(esp_hal::system::reset_reason()) {
        return;
    }
    ui.widget
        .inner_mut()
        .switch_to(WidgetTree::ResetWarning(Box::new(
            frostsnap_widgets::ResetWarning::new(),
        )));
    loop {
        ui.poll();
        if let WidgetTree::ResetWarning(warning) = ui.widget.inner_mut().current_mut() {
            if warning.is_dismissed() {
                break;
            }
        }
    }
    ui.set_workflow(Workflow::Startup);
}

fn is_from_computer(reason: Option<SocResetReason>) -> bool {
    matches!(
        reason,
        Some(SocResetReason::CoreUsbUart | SocResetReason::CoreUsbJtag)
    )
}
