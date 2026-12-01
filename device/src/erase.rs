use crate::flash::{FlashHeader, HEADER_SECTORS};
use crate::ui::{self, UserInteraction};
use embedded_storage::nor_flash::MultiwriteNorFlash;
use frostsnap_embedded::{FlashPartition, WipeStep};
use frostsnap_widgets::Frac;

const CHUNK_SIZE: u32 = 16; // 64KB chunks

/// Erases all of NVS in one go. Nothing else runs until it's done, so nothing can stall or
/// interrupt it while the shares are still in flash. The caller must reset the device afterwards:
/// this stops UART receiving for good, as nothing reads the receive queues while it runs and a
/// full queue panics.
///
/// `committed` runs as soon as the header is unreadable. From then on the device can't come back
/// with its identity and shares, even if it loses power, because boot finishes an erase it finds
/// cut short. That makes it the point to tell the coordinator, which can then drop the device from
/// its access structures.
///
/// The header is an A/B slot, so *both* of its copies must become unreadable before that, and stay
/// that way until the rest of NVS is gone: a readable header over the old data means the device
/// boots with its old identity and shares instead of resuming the erase. The header is invalidated
/// first and erased last, see [`frostsnap_embedded::wipe`].
pub fn erase_nvs<S: MultiwriteNorFlash>(
    nvs: &FlashPartition<S>,
    ui: &mut impl UserInteraction,
    committed: impl FnOnce(),
) {
    crate::uart_interrupt::stop_receiving();
    show_progress(ui, Frac::ZERO);

    let mut rest = *nvs;
    let header = FlashHeader::new(rest.split_off_front(HEADER_SECTORS));
    let rest_sectors = rest.n_sectors();
    let mut committed = Some(committed);
    header.wipe(&rest, CHUNK_SIZE, |step| match step {
        WipeStep::HeaderInvalidated => {
            if let Some(committed) = committed.take() {
                committed();
            }
        }
        WipeStep::DataErased(erased) => show_progress(ui, Frac::from_ratio(erased, rest_sectors)),
    });
}

fn show_progress(ui: &mut impl UserInteraction, progress: Frac) {
    ui.set_workflow(ui::Workflow::EraseProgress { progress });
    ui.poll();
}
