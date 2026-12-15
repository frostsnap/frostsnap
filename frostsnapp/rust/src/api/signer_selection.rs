use std::collections::{BTreeMap, BTreeSet, HashSet};

use flutter_rust_bridge::frb;
use frostsnap_core::schnorr_fun::frost::ShareIndex;
use frostsnap_core::DeviceId;

use super::broadcast::Broadcast;
use super::transaction::UnitBcast;
use crate::coordinator::{SignerDevice, Signers};

/// A device short of nonces tops up before it signs, so a signer's limit, and the cap on inputs
/// it sets, is what it will have then: a full stream, unless unfinished signing holds every
/// stream it has. Only starting a signing session takes nonces, and none can start over a screen
/// holding a selection. Top-ups in the background only add them, and names and share indices
/// don't change for the lifetime of such a screen either, so the signers are read once, when the
/// selection is made.
pub struct SignerSelection {
    signers: Signers,
    selected: HashSet<DeviceId>,
    nonces_required: u32,
    changed: Broadcast<()>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SignerRefusal {
    NotMember,
    TooFewNonces { available: u32, needed: u32 },
    ShareAlreadySelected { share_index: u32 },
    ThresholdReached { threshold: u16 },
}

pub struct SignerRow {
    pub id: DeviceId,
    pub name: Option<String>,
    pub share_index: u32,
    pub selected: bool,
    pub refusal: Option<SignerRefusal>,
}

fn short(share_index: ShareIndex) -> u32 {
    u32::try_from(share_index).expect("share index should fit in u32")
}

impl SignerSelection {
    pub(crate) fn new(signers: Signers) -> Self {
        Self {
            signers,
            selected: HashSet::new(),
            nonces_required: 1,
            changed: Broadcast::default(),
        }
    }

    fn selected_shares(&self) -> BTreeSet<ShareIndex> {
        self.signers
            .devices
            .iter()
            .filter(|device| self.selected.contains(&device.id))
            .map(|device| device.share_index)
            .collect()
    }

    fn refusal(&self, device: &SignerDevice) -> Option<SignerRefusal> {
        if device.nonces < self.nonces_required {
            return Some(SignerRefusal::TooFewNonces {
                available: device.nonces,
                needed: self.nonces_required,
            });
        }
        if self.selected.contains(&device.id) {
            return None;
        }
        let shares = self.selected_shares();
        if shares.contains(&device.share_index) {
            return Some(SignerRefusal::ShareAlreadySelected {
                share_index: short(device.share_index),
            });
        }
        (shares.len() >= usize::from(self.signers.threshold)).then_some(
            SignerRefusal::ThresholdReached {
                threshold: self.signers.threshold,
            },
        )
    }

    #[frb(sync)]
    pub fn changes(&self) -> UnitBcast {
        UnitBcast::new(self.changed.clone())
    }

    #[frb(sync)]
    pub fn rows(&self) -> Vec<SignerRow> {
        self.signers
            .devices
            .iter()
            .map(|device| SignerRow {
                id: device.id,
                name: device.name.clone(),
                share_index: short(device.share_index),
                selected: self.selected.contains(&device.id),
                refusal: self.refusal(device),
            })
            .collect()
    }

    #[frb(sync)]
    pub fn threshold(&self) -> u16 {
        self.signers.threshold
    }

    /// The most inputs a transaction can have and still be signed by devices on `threshold`
    /// distinct shares. 0 means nothing can be signed.
    #[frb(sync)]
    pub fn max_signable_inputs(&self) -> u32 {
        signable_input_cap(
            self.signers
                .devices
                .iter()
                .map(|device| (device.share_index, device.nonces)),
            usize::from(self.signers.threshold),
        )
    }

    #[frb(sync)]
    pub fn remaining(&self) -> u32 {
        usize::from(self.signers.threshold).saturating_sub(self.selected_shares().len()) as u32
    }

    #[frb(sync)]
    pub fn selected(&self) -> Vec<DeviceId> {
        self.selected.iter().copied().collect()
    }

    #[frb(sync)]
    pub fn require_nonces(&mut self, nonces: u32) {
        self.nonces_required = nonces.max(1);
        let signers = &self.signers;
        let required = self.nonces_required;
        self.selected.retain(|id| {
            signers
                .devices
                .iter()
                .any(|device| device.id == *id && device.nonces >= required)
        });
        self.changed.add(&());
    }

    #[frb(sync)]
    pub fn select(&mut self, d_id: DeviceId) -> Result<(), SignerRefusal> {
        let device = self
            .signers
            .devices
            .iter()
            .find(|device| device.id == d_id)
            .ok_or(SignerRefusal::NotMember)?;
        if let Some(refusal) = self.refusal(device) {
            return Err(refusal);
        }
        if self.selected.insert(d_id) {
            self.changed.add(&());
        }
        Ok(())
    }

    #[frb(sync)]
    pub fn deselect(&mut self, d_id: DeviceId) {
        if self.selected.remove(&d_id) {
            self.changed.add(&());
        }
    }
}

/// The threshold-th largest of each share's best device capacity. Zero when fewer than
/// `threshold` shares have a device with nonces.
fn signable_input_cap(
    capacities: impl IntoIterator<Item = (ShareIndex, u32)>,
    threshold: usize,
) -> u32 {
    let mut best_by_share = BTreeMap::<ShareIndex, u32>::new();
    for (share_index, nonces) in capacities {
        let best = best_by_share.entry(share_index).or_default();
        *best = (*best).max(nonces);
    }
    let mut capacities = best_by_share.into_values().collect::<Vec<_>>();
    capacities.sort_unstable_by(|a, b| b.cmp(a));
    threshold
        .checked_sub(1)
        .and_then(|i| capacities.get(i))
        .copied()
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use frostsnap_core::schnorr_fun::fun::prelude::*;

    use super::*;

    const A: DeviceId = DeviceId([1; 33]);
    const B: DeviceId = DeviceId([2; 33]);
    const C: DeviceId = DeviceId([3; 33]);

    fn share(index: u32) -> ShareIndex {
        Scalar::<Public, Zero>::from(index).non_zero().unwrap()
    }

    fn two_of(devices: [(DeviceId, u32, u32); 3]) -> SignerSelection {
        SignerSelection::new(Signers {
            threshold: 2,
            devices: devices
                .into_iter()
                .map(|(id, share_index, nonces)| SignerDevice {
                    id,
                    name: None,
                    share_index: share(share_index),
                    nonces,
                })
                .collect(),
        })
    }

    fn row(selection: &SignerSelection, id: DeviceId) -> SignerRow {
        let rows = selection.rows();
        rows.into_iter().find(|row| row.id == id).unwrap()
    }

    #[test]
    fn only_one_device_per_share_can_be_selected() {
        let mut selection = two_of([(A, 1, 1), (B, 1, 1), (C, 2, 1)]);
        selection.select(A).unwrap();
        assert_eq!(
            selection.select(B),
            Err(SignerRefusal::ShareAlreadySelected { share_index: 1 })
        );
        assert_eq!(
            row(&selection, B).refusal,
            Some(SignerRefusal::ShareAlreadySelected { share_index: 1 })
        );
        assert_eq!(selection.remaining(), 1);
        selection.select(C).unwrap();
        assert_eq!(selection.remaining(), 0);
    }

    #[test]
    fn a_plan_with_more_inputs_than_a_device_has_nonces_deselects_it() {
        let mut selection = two_of([(A, 1, 2), (B, 2, 1), (C, 3, 5)]);
        selection.select(A).unwrap();
        selection.select(C).unwrap();

        selection.require_nonces(3);

        let too_few = SignerRefusal::TooFewNonces {
            available: 2,
            needed: 3,
        };
        assert!(!row(&selection, A).selected);
        assert_eq!(row(&selection, A).refusal, Some(too_few));
        assert_eq!(selection.select(A), Err(too_few));
        assert!(row(&selection, C).selected);
        assert_eq!(selection.remaining(), 1);
    }

    #[test]
    fn the_cap_is_what_threshold_distinct_shares_can_all_sign() {
        let selection = two_of([(A, 1, 30), (B, 2, 12), (C, 3, 20)]);
        assert_eq!(selection.max_signable_inputs(), 20);
    }

    #[test]
    fn fewer_than_threshold_shares_with_nonces_can_sign_nothing() {
        let selection = two_of([(A, 1, 30), (B, 2, 0), (C, 3, 0)]);
        assert_eq!(selection.max_signable_inputs(), 0);
    }

    #[test]
    fn two_devices_on_one_share_count_as_one_share() {
        let selection = two_of([(A, 1, 30), (B, 1, 30), (C, 2, 5)]);
        assert_eq!(selection.max_signable_inputs(), 5);
    }
}
