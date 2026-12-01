#![allow(unused)]
use crate::api::device_list as api;
use frostsnap_coordinator::{
    frostsnap_core::{AccessStructureRef, DeviceId},
    genuine_check::GenuineStatus,
    DeviceChange,
};
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone, Default)]
pub struct DeviceList {
    devices: Vec<DeviceId>,
    connected: HashMap<DeviceId, api::ConnectedDevice>,
    state_counter: u32,
    outbox: Vec<api::DeviceListChange>,
    /// An unlisted device came, went or changed. It has no index to report as a change, but
    /// `unlisted` subscribers still need the new state.
    unlisted_changed: bool,
}

impl DeviceList {
    pub fn update_ready(&self) -> bool {
        !self.outbox.is_empty() || self.unlisted_changed
    }

    // Order devices by connection order, with any new devices appended
    pub fn sort_as_connected(
        &self,
        devices: HashSet<DeviceId>,
    ) -> impl Iterator<Item = DeviceId> + '_ {
        let ordered_devices: Vec<_> = self
            .devices
            .iter()
            .filter(|id| devices.contains(id))
            .copied()
            .collect();

        let remaining_devices: Vec<_> = devices
            .into_iter()
            .filter(|id| !self.devices.contains(id))
            .collect();

        ordered_devices.into_iter().chain(remaining_devices)
    }

    pub fn devices(&self) -> Vec<api::ConnectedDevice> {
        self.devices
            .iter()
            .cloned()
            .map(|id| self.connected.get(&id).cloned().expect("invariant"))
            .collect()
    }

    pub fn device_at_index(&self, index: usize) -> Option<api::ConnectedDevice> {
        self.devices
            .get(index)
            .map(|id| self.connected.get(id).cloned().expect("invariant"))
    }

    pub fn take_update(&mut self) -> api::DeviceListUpdate {
        let changes = core::mem::take(&mut self.outbox);
        let unlisted_changed = core::mem::take(&mut self.unlisted_changed);
        let update = api::DeviceListUpdate {
            changes,
            state: self.state(),
        };

        if !update.changes.is_empty() || unlisted_changed {
            self.state_counter += 1;
        }

        update
    }

    /// Read-only snapshot of the current state. Unlike `take_update`, this
    /// does not drain the outbox — use it when you only need the current
    /// device set and don't want to steal pending changes from subscribers.
    pub fn state(&self) -> api::DeviceListState {
        api::DeviceListState {
            devices: self.devices(),
            unlisted: self
                .connected
                .values()
                .filter(|device| self.index_of(device.id).is_none())
                .cloned()
                .collect(),
            state_id: self.state_counter,
        }
    }

    pub fn consume_manager_event(&mut self, change: DeviceChange) {
        match change {
            DeviceChange::Connected {
                id,
                firmware,
                latest_firmware,
            } => {
                self.connected.insert(
                    id,
                    api::ConnectedDevice {
                        genuine: api::GenuineStatus::Unverified {
                            firmware_supports_check: frostsnap_coordinator::firmware::features(
                                &firmware,
                            )
                            .genuine_check,
                        },
                        firmware,
                        latest_firmware,
                        name: None,
                        id,
                        recovery_mode: api::RecoveryMode::Off,
                    },
                );
                self.unlisted_changed = true;
            }
            DeviceChange::NameChange { id, name } => {
                if let Some(index) = self.index_of(id) {
                    let connected = self.connected.get_mut(&id).expect("invariant");
                    connected.name = Some(name);
                    self.outbox.push(api::DeviceListChange {
                        kind: api::DeviceListChangeKind::Named,
                        index: index as u32,
                        device: connected.clone(),
                    });
                }
            }
            DeviceChange::NeedsName { id } => {
                self.append(id);
            }
            DeviceChange::Registered { id, name } => {
                let index = self.index_of(id);
                let connected = self
                    .connected
                    .get_mut(&id)
                    .expect("registered means connected already emitted");
                match index {
                    Some(index) => {
                        if connected.name.is_some() {
                            assert_eq!(
                                connected.name,
                                Some(name.clone()),
                                "we should have got a renamed event if they were different"
                            );
                        } else {
                            // The device had no name and now it's been named
                            connected.name = Some(name);
                            self.outbox.push(api::DeviceListChange {
                                kind: api::DeviceListChangeKind::Named,
                                index: index as u32,
                                device: connected.clone(),
                            });
                        }
                    }
                    None => {
                        connected.name = Some(name);
                        self.append(id);
                    }
                }
            }
            DeviceChange::Disconnected { id } => {
                let device = self.connected.remove(&id);
                match self.index_of(id) {
                    Some(index) => {
                        self.devices.remove(index);
                        self.outbox.push(api::DeviceListChange {
                            kind: api::DeviceListChangeKind::Removed,
                            index: index as u32,
                            device: device.expect("invariant"),
                        })
                    }
                    None => self.unlisted_changed |= device.is_some(),
                }
            }
            DeviceChange::AppMessage(_) => { /* not relevant */ }
            DeviceChange::GenuineCheck { .. } => {}
        }
    }

    /// The genuine check's latest status for `id`. Ignored unless `id` is connected.
    pub fn set_genuine(&mut self, id: DeviceId, status: GenuineStatus) {
        let Some(device) = self.connected.get_mut(&id) else {
            return;
        };
        device.genuine = api::GenuineStatus::from_coordinator(status);
        let device = device.clone();
        match self.index_of(id) {
            Some(index) => self.outbox.push(api::DeviceListChange {
                kind: api::DeviceListChangeKind::Refreshed,
                index: index as u32,
                device,
            }),
            None => self.unlisted_changed = true,
        }
    }

    pub fn get_device(&self, id: DeviceId) -> Option<api::ConnectedDevice> {
        self.connected.get(&id).cloned()
    }

    fn index_of(&self, id: DeviceId) -> Option<usize> {
        self.devices
            .iter()
            .enumerate()
            .find(|(_, device_id)| **device_id == id)
            .map(|(i, _)| i)
    }

    fn append(&mut self, id: DeviceId) {
        if self.index_of(id).is_none() {
            self.devices.push(id);
            self.outbox.push(api::DeviceListChange {
                kind: api::DeviceListChangeKind::Added,
                index: (self.devices.len() - 1) as u32,
                device: self.get_device(id).expect("invariant"),
            });
        }
    }

    pub fn set_recovery_mode(&mut self, id: DeviceId, recovery_mode: api::RecoveryMode) {
        if let Some(connected_device) = self.connected.get_mut(&id) {
            // Compares the whole value, not just on/off, so a device already in recovery that
            // gains consolidations still emits. Comparing only the flag dropped that update.
            if connected_device.recovery_mode != recovery_mode {
                connected_device.recovery_mode = recovery_mode;
                let connected_device = connected_device.clone();
                self.outbox.push(api::DeviceListChange {
                    kind: api::DeviceListChangeKind::RecoveryMode,
                    index: self.index_of(id).expect("invariant") as u32,
                    device: connected_device,
                })
            }
        }
    }
}

#[cfg(test)]
mod test {
    use super::*;
    use frostsnap_coordinator::frostsnap_comms::{
        genuine_certificate::{CaseColor, CertificateBody, DsPublicKeyDer},
        Sha256Digest,
    };
    use frostsnap_coordinator::FirmwareVersion;

    const A: DeviceId = DeviceId([2; 33]);

    fn genuine() -> GenuineStatus {
        GenuineStatus::Genuine {
            certificate: Box::new(CertificateBody::Frontier {
                ds_public_key: DsPublicKeyDer(vec![]),
                case_color: CaseColor::Orange,
                revision: "2.7-1625".to_string(),
                serial: "220825002".to_string(),
                timestamp: 1971,
            }),
        }
    }

    fn connect(list: &mut DeviceList, name: &str) {
        list.consume_manager_event(DeviceChange::Connected {
            id: A,
            firmware: FirmwareVersion {
                digest: Sha256Digest([0xab; 32]),
                meta: None,
            },
            latest_firmware: None,
        });
        list.consume_manager_event(DeviceChange::Registered {
            id: A,
            name: name.to_string(),
        });
    }

    /// Each change as (kind, name, whether it shows the device genuine).
    fn changes(update: &api::DeviceListUpdate) -> Vec<(String, String, bool)> {
        update
            .changes
            .iter()
            .map(|change| {
                (
                    format!("{:?}", change.kind),
                    change.device.name.clone().unwrap_or_default(),
                    matches!(change.device.genuine, api::GenuineStatus::Genuine { .. }),
                )
            })
            .collect()
    }

    fn row(kind: &str, name: &str, genuine: bool) -> (String, String, bool) {
        (kind.to_string(), name.to_string(), genuine)
    }

    #[test]
    fn a_status_set_after_a_device_is_added_follows_it_as_a_refresh() {
        let mut list = DeviceList::default();
        connect(&mut list, "A");
        list.set_genuine(A, genuine());
        assert_eq!(
            changes(&list.take_update()),
            vec![row("Added", "A", false), row("Refreshed", "A", true)]
        );
        assert!(!list.update_ready());
    }

    #[test]
    fn a_device_that_leaves_and_returns_in_one_pass_keeps_each_connections_changes() {
        let mut list = DeviceList::default();
        connect(&mut list, "A");
        list.set_genuine(A, genuine());
        list.take_update();

        list.consume_manager_event(DeviceChange::NameChange {
            id: A,
            name: "renamed".to_string(),
        });
        list.consume_manager_event(DeviceChange::Disconnected { id: A });
        connect(&mut list, "B");
        assert_eq!(
            changes(&list.take_update()),
            vec![
                row("Named", "renamed", true),
                row("Removed", "renamed", true),
                row("Added", "B", false),
            ]
        );
    }

    #[test]
    fn a_device_that_never_registers_is_published_as_it_comes_changes_and_goes() {
        let mut list = DeviceList::default();
        list.consume_manager_event(DeviceChange::Connected {
            id: A,
            firmware: FirmwareVersion {
                digest: Sha256Digest([0xab; 32]),
                meta: None,
            },
            latest_firmware: None,
        });
        assert!(list.update_ready());
        let update = list.take_update();
        assert!(update.changes.is_empty());
        assert!(update.state.get_device(A).is_none());
        assert!(matches!(
            update.state.get_connected(A).map(|device| device.genuine),
            Some(api::GenuineStatus::Unverified { .. })
        ));

        list.set_genuine(A, genuine());
        assert!(matches!(
            list.take_update()
                .state
                .get_connected(A)
                .map(|device| device.genuine),
            Some(api::GenuineStatus::Genuine { .. })
        ));

        list.consume_manager_event(DeviceChange::Disconnected { id: A });
        assert!(list.update_ready());
        assert!(list.take_update().state.get_connected(A).is_none());
        assert!(!list.update_ready());
    }

    #[test]
    fn a_status_for_a_device_that_is_not_connected_is_dropped() {
        let mut list = DeviceList::default();
        list.set_genuine(A, genuine());
        connect(&mut list, "A");
        assert_eq!(changes(&list.take_update()), vec![row("Added", "A", false)]);
    }
}
