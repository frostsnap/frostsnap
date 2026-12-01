use crate::flash::{FlashHeader, HEADER_SECTORS};
use crate::ui::{self, UserInteraction};
use alloc::boxed::Box;
use embedded_storage::nor_flash::MultiwriteNorFlash;
use frostsnap_comms::{CommsMisc, DeviceSendBody};
use frostsnap_embedded::{FlashPartition, WipeStep};
use frostsnap_widgets::Frac;

const CHUNK_SIZE: u32 = 16; // 64KB chunks

pub struct Erase {
    state: State,
    n_sectors: u32,
}

/// Erase state machine. We split the erase into two phases so we can send confirmation after the
/// header is invalidated. This proves to the coordinator that data destruction has begun and it's
/// safe to remove the device from access structures, even if the device loses power before
/// completing the full erase.
///
/// The header is an A/B slot, so *both* of its copies must become unreadable before confirming,
/// and stay that way until the rest of NVS is gone: a readable header over the old data means the
/// device boots with its old identity and shares instead of resuming the erase. The header is
/// invalidated first and erased last, see [`frostsnap_embedded::wipe`].
///
/// The first step invalidates the header as soon as it starts, so after the device loop has handled
/// the user's confirmation, no upstream write runs before the header is unreadable.
enum State {
    /// Show progress bar, invalidate the header, send confirmation, transition to ErasingRest
    ErasingFirst,
    /// Erase the rest of NVS and then the header in a blocking loop with progress updates, then
    /// reset
    ErasingRest,
    Done,
}

pub enum ErasePoll {
    SendConfirmation(Box<DeviceSendBody>),
    Reset,
}

impl Erase {
    pub fn new<S>(partition: &FlashPartition<S>) -> Self
    where
        S: embedded_storage::nor_flash::NorFlash,
    {
        Self {
            state: State::ErasingFirst,
            n_sectors: partition.n_sectors(),
        }
    }

    pub fn poll<S>(
        &mut self,
        partition: &FlashPartition<S>,
        ui: &mut impl UserInteraction,
    ) -> ErasePoll
    where
        S: MultiwriteNorFlash,
    {
        match self.state {
            State::ErasingFirst => {
                // Give the progress screen a poll before the erase blocks.
                ui.set_workflow(ui::Workflow::EraseProgress {
                    progress: Frac::ZERO,
                });
                ui.poll();
                let mut nvs = *partition;
                FlashHeader::new(nvs.split_off_front(HEADER_SECTORS)).invalidate();
                ui.set_workflow(ui::Workflow::EraseProgress {
                    progress: Frac::from_ratio(HEADER_SECTORS, self.n_sectors),
                });
                self.state = State::ErasingRest;
                ErasePoll::SendConfirmation(Box::new(DeviceSendBody::Misc(
                    CommsMisc::EraseConfirmed,
                )))
            }
            State::ErasingRest => {
                let mut nvs = *partition;
                let header = FlashHeader::new(nvs.split_off_front(HEADER_SECTORS));
                header.wipe(&nvs, CHUNK_SIZE, |step| {
                    if let WipeStep::DataErased(erased) = step {
                        ui.set_workflow(ui::Workflow::EraseProgress {
                            progress: Frac::from_ratio(HEADER_SECTORS + erased, self.n_sectors),
                        });
                        ui.poll();
                    }
                });
                self.state = State::Done;
                ErasePoll::Reset
            }
            State::Done => ErasePoll::Reset,
        }
    }
}
