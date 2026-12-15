//! Main event loop for the device

use crate::partitions::PartitionExt;
use crate::{
    erase,
    flash::{Mutation, MutationLog},
    io::SerialInterface,
    ota,
    resources::Resources,
    ui::{self, UiEvent, UserInteraction},
    DownstreamConnectionState, Duration, Instant, UpstreamConnection, UpstreamConnectionState,
};
use alloc::{boxed::Box, collections::VecDeque, string::ToString, vec::Vec};
use frostsnap_comms::genuine_certificate::DsSignature;
use frostsnap_comms::genuine_check::{self, AttestationSignature, AttestedDevice, DsSignedMessage};
use frostsnap_comms::{
    CommsMisc, CoordinatorSendBody, CoordinatorUpgradeMessage, DeviceName, DeviceSendBody,
    ReceiveSerial, Sha256Digest, Upstream, MAGIC_BYTES_PERIOD,
};
use frostsnap_core::{
    device::{DeviceToUserMessage, FrostSigner},
    device_nonces::NonceJobBatch,
    message::{self, DeviceSend},
    DeviceId,
};
use frostsnap_core::{Gist, Kind};
use frostsnap_embedded::NonceAbSlot;
use rand_core::RngCore;

use crate::crypto::{AttestError, AttestPoll, EspCrypto};
use crate::frosty_ui::FrostyUi;
use crate::ota::OtaPartitions;
use crate::partitions::EspFlashPartition;
use esp_hal::gpio::Input;
use frostsnap_comms::Downstream;
use rand_chacha::ChaCha20Rng;

type EspSerial<'a, D> = SerialInterface<'a, D>;
type EspMutationLog<'a> = MutationLog<'a, esp_storage::FlashStorage<'static>>;
type EspSigner<'a> = FrostSigner<NonceAbSlot<'a, esp_storage::FlashStorage<'static>>>;

/// Max consecutive magic-bytes frames tolerated after we've replied to the
/// coord but before it ack's. Absorbs the coord's `awaiting_magic` retry loop,
/// which may queue several frames before reading our reply (in-flight noise).
/// At the 100 ms coord cadence this is ~1 s before we give up and re-handshake.
const MAGIC_BYTES_RESET_THRESHOLD: u32 = 9;

/// How long a confirmed erase lets a USB host take its confirmation before it wipes the rest
/// regardless, so a host that has stopped reading can't hold the shares in flash. On UART,
/// upstream to another device, the baud rate bounds that write instead. After the wipe the device
/// waits on the host as long as it takes, and once it has waited this long it shows that it can be
/// unplugged.
const ERASE_UPSTREAM_TIMEOUT: Duration = Duration::from_millis(1_000);

struct DeviceLoop<'a> {
    // Borrowed from Resources
    rng: &'a mut ChaCha20Rng,
    crypto: &'a mut EspCrypto<'a>,
    ota_partitions: &'a mut OtaPartitions<'a>,
    ui: &'a mut FrostyUi<'a>,
    upstream_serial: &'a mut EspSerial<'a, Upstream>,
    downstream_serial: &'a mut EspSerial<'a, Downstream>,
    downstream_detect: &'a mut Input<'a>,

    // Owned values created during init
    full_nvs: EspFlashPartition<'a>,
    mutation_log: EspMutationLog<'a>,
    signer: EspSigner<'a>,
    name: Option<DeviceName>,
    device_id: DeviceId,
    active_firmware_digest: Sha256Digest,
    upstream_connection: UpstreamConnection,

    // Mutable loop state
    soft_reset: bool,
    downstream_connection_state: DownstreamConnectionState,
    outbox: VecDeque<DeviceSend>,
    ui_events: VecDeque<UiEvent>,
    nonce_task_batch: Option<NonceJobBatch>,
    inbox: Vec<CoordinatorSendBody>,
    next_write_magic_bytes_downstream: Instant,
    magic_bytes_timeout_counter: u32,
    upgrade: Option<ota::FirmwareUpgradeMode<'a>>,
    pending_device_name: Option<DeviceName>,
}

impl<'a> DeviceLoop<'a> {
    /// Box in here rather than the caller so LLVM can construct directly into the heap
    /// allocation and avoid putting the struct on the caller's stack.
    #[inline(never)]
    fn new(resources: &'a mut Resources<'a>) -> Box<Self> {
        let Resources {
            ref mut rng,
            ref mut crypto,
            ref mut nvs,
            ota: ref mut ota_partitions,
            ref mut ui,
            ref mut upstream_serial,
            ref mut downstream_serial,
            ref mut downstream_detect,
        } = resources;
        let ui = &mut **ui;

        let full_nvs = *nvs;

        let header_sectors = nvs.split_off_front(crate::flash::HEADER_SECTORS);
        let header_flash = crate::flash::FlashHeader::new(header_sectors);
        let header = match header_flash.read_header() {
            Some(h) => h,
            None => {
                if !nvs.is_empty().expect("checking NVS is empty") {
                    erase::erase_nvs(&full_nvs, ui, || {});
                    // A coordinator may still hold the port open from before a reboot that kept
                    // USB up, and a parent device may still think the link is up, either waiting
                    // on a device that comes back silent. Tell them without waiting on a reader:
                    // nothing may be reading, as on a charger. One scanning for magic bytes skips
                    // the byte.
                    upstream_serial.send_reset_signal_before_reset();
                    esp_hal::system::software_reset();
                }
                header_flash.init(rng)
            }
        };
        let device_keypair = header.device_keypair(&mut crypto.force_normal_mode().fixed_entropy());

        let share_partition = nvs.split_off_front(2);

        // Keep some space reserved for other potential uses in the future, 8 AB slots
        let _reserved = nvs.split_off_front(8 * 2);

        let nonce_slots = {
            let mut n_nonce_sectors = nvs.n_sectors().div_ceil(2);
            n_nonce_sectors = (n_nonce_sectors.div_ceil(2) * 2).max(16);
            NonceAbSlot::load_slots(nvs.split_off_front(n_nonce_sectors))
        };

        let mut mutation_log = MutationLog::new(share_partition, *nvs);
        let mut signer = FrostSigner::new(device_keypair, nonce_slots);

        let mut name: Option<DeviceName> = None;
        for change in mutation_log.seek_iter() {
            match change {
                Ok(change) => match change {
                    Mutation::Core(mutation) => {
                        signer.apply_mutation(mutation);
                    }
                    Mutation::Name(name_update) => {
                        let device_name = frostsnap_comms::DeviceName::truncate(name_update);
                        name = Some(device_name);
                    }
                },
                Err(e) => {
                    panic!("failed to read event: {e}");
                }
            }
        }

        let active_partition = ota_partitions.active_partition();
        let (firmware_size, _firmware_and_signature_block_size) =
            active_partition.firmware_size().unwrap();
        let active_firmware_digest = crypto
            .force_normal_mode()
            .digest(&active_partition, Some(firmware_size));

        let device_id = signer.device_id();

        let workflow = match (name.as_ref(), signer.held_shares().next()) {
            (Some(device_name), Some(held_share)) => ui::Workflow::Standby {
                device_name: device_name.clone(),
                held_share,
            },
            _ => ui::Workflow::None,
        };
        ui.set_default_workflow(workflow);
        ui.go_to_default();

        let upstream_connection = UpstreamConnection::new(device_id);
        ui.set_upstream_connection_state(upstream_connection.state);
        ui.clear_busy_task();

        Box::new(Self {
            rng,
            crypto,
            ota_partitions,
            ui,
            upstream_serial,
            downstream_serial,
            downstream_detect,
            full_nvs,
            mutation_log,
            signer,
            name,
            device_id,
            active_firmware_digest,
            upstream_connection,
            soft_reset: true,
            downstream_connection_state: DownstreamConnectionState::Disconnected,
            outbox: VecDeque::new(),
            ui_events: VecDeque::new(),
            nonce_task_batch: None,
            inbox: vec![],
            next_write_magic_bytes_downstream: Instant::EPOCH,
            magic_bytes_timeout_counter: 0,
            upgrade: None,
            pending_device_name: None,
        })
    }

    fn update_default_workflow(
        name: &Option<DeviceName>,
        signer: &EspSigner<'a>,
        ui: &mut FrostyUi<'a>,
    ) {
        let workflow = match (name.as_ref(), signer.held_shares().next()) {
            (Some(device_name), Some(held_share)) => ui::Workflow::Standby {
                device_name: device_name.clone(),
                held_share,
            },
            _ => ui::Workflow::None,
        };
        ui.set_default_workflow(workflow);
    }

    fn save_pending_device_name(
        pending_device_name: &mut Option<DeviceName>,
        name: &mut Option<DeviceName>,
        mutation_log: &mut EspMutationLog<'a>,
        upstream_connection: &mut UpstreamConnection,
    ) -> bool {
        let Some(new_name) = pending_device_name.take() else {
            return false;
        };
        *name = Some(new_name.clone());
        mutation_log
            .push(Mutation::Name(new_name.to_string()))
            .expect("flash write fail");
        upstream_connection.send_to_coordinator([DeviceSendBody::SetName { name: new_name }]);
        true
    }

    #[inline(never)]
    fn poll(&mut self) {
        if self.soft_reset {
            self.soft_reset = false;
            self.magic_bytes_timeout_counter = 0;
            self.signer.clear_tmp_data();
            self.downstream_connection_state = DownstreamConnectionState::Disconnected;
            self.upstream_connection
                .set_state(UpstreamConnectionState::PowerOn, self.ui);
            self.next_write_magic_bytes_downstream = Instant::EPOCH;
            Self::update_default_workflow(&self.name, &self.signer, self.ui);
            self.ui.go_to_default();
            self.upgrade = None;
            self.pending_device_name = None;
            self.outbox.clear();
            self.nonce_task_batch = None;
            self.crypto.force_normal_mode();
            self.inbox.clear();
            self.ui_events.clear();
        }

        let is_usb_connected_downstream = !self.downstream_detect.is_high();

        // === DOWNSTREAM connection management
        match (
            is_usb_connected_downstream,
            self.downstream_connection_state,
        ) {
            (true, DownstreamConnectionState::Disconnected) => {
                self.downstream_connection_state = DownstreamConnectionState::Connected;
                self.ui
                    .set_downstream_connection_state(self.downstream_connection_state);
            }
            (true, DownstreamConnectionState::Connected) => {
                let now = Instant::now();
                if now > self.next_write_magic_bytes_downstream {
                    self.next_write_magic_bytes_downstream =
                        now + Duration::from_millis(MAGIC_BYTES_PERIOD);
                    self.downstream_serial
                        .write_magic_bytes()
                        .expect("couldn't write magic bytes downstream");
                }
                if self.downstream_serial.find_and_remove_magic_bytes() {
                    self.downstream_connection_state = DownstreamConnectionState::Established;
                    self.ui
                        .set_downstream_connection_state(self.downstream_connection_state);
                    self.upstream_connection
                        .send_debug("Device read magic bytes from another device!");
                }
            }
            (
                false,
                state @ DownstreamConnectionState::Established
                | state @ DownstreamConnectionState::Connected,
            ) => {
                self.downstream_connection_state = DownstreamConnectionState::Disconnected;
                self.ui
                    .set_downstream_connection_state(self.downstream_connection_state);
                if state == DownstreamConnectionState::Established {
                    self.upstream_connection
                        .send_to_coordinator([DeviceSendBody::DisconnectDownstream]);
                }
            }
            _ => { /* nothing to do */ }
        }

        if self.downstream_connection_state == DownstreamConnectionState::Established {
            while let Some(device_send) = self.downstream_serial.receive() {
                match device_send {
                    Ok(device_send) => {
                        match device_send {
                            ReceiveSerial::MagicBytes(_) => {
                                self.upstream_connection
                                    .send_debug("downstream device sent unexpected magic bytes");
                                self.upstream_connection
                                    .send_to_coordinator([DeviceSendBody::DisconnectDownstream]);
                                self.downstream_connection_state =
                                    DownstreamConnectionState::Disconnected;
                            }
                            ReceiveSerial::Message(message) => {
                                self.upstream_connection.forward_to_coordinator(message);
                            }
                            ReceiveSerial::Conch => { /* deprecated */ }
                            ReceiveSerial::Reset => {
                                self.upstream_connection
                                    .send_to_coordinator([DeviceSendBody::DisconnectDownstream]);
                                self.downstream_connection_state =
                                    DownstreamConnectionState::Disconnected;
                                break;
                            }
                            _ => { /* unused */ }
                        };
                    }
                    Err(e) => {
                        self.upstream_connection
                            .send_debug(format!("Failed to decode on downstream port: {e}"));
                        self.upstream_connection
                            .send_to_coordinator([DeviceSendBody::DisconnectDownstream]);
                        self.downstream_connection_state = DownstreamConnectionState::Disconnected;
                        break;
                    }
                };
            }
        }

        // === UPSTREAM connection management
        match self.upstream_connection.get_state() {
            UpstreamConnectionState::PowerOn => {
                if self.upstream_serial.find_and_remove_magic_bytes() {
                    self.upstream_serial
                        .write_magic_bytes()
                        .expect("failed to write magic bytes");
                    log_and_redraw!(self.ui, "upstream got magic bytes");

                    self.upstream_connection
                        .send_announcement(DeviceSendBody::Announce {
                            firmware_digest: self.active_firmware_digest,
                        });
                    self.upstream_connection
                        .send_to_coordinator([match &self.name {
                            Some(name) => DeviceSendBody::SetName { name: name.clone() },
                            None => DeviceSendBody::NeedName,
                        }]);

                    self.upstream_connection
                        .set_state(UpstreamConnectionState::Established, self.ui);
                }
            }
            _ => {
                let mut last_message_was_magic_bytes = false;
                while let Some(received_message) = self.upstream_serial.receive() {
                    match received_message {
                        Ok(received_message) => {
                            let received_message: ReceiveSerial<Upstream> = received_message;
                            last_message_was_magic_bytes =
                                matches!(received_message, ReceiveSerial::MagicBytes(_));
                            match received_message {
                                ReceiveSerial::Message(mut message) => {
                                    let for_me: bool = message
                                        .target_destinations
                                        .remove_from_recipients(self.device_id);

                                    if self.downstream_connection_state
                                        == DownstreamConnectionState::Established
                                        && message.target_destinations.should_forward()
                                    {
                                        self.downstream_serial
                                            .send(message.clone())
                                            .expect("sending downstream");
                                    }

                                    if for_me {
                                        log_and_redraw!(
                                            self.ui,
                                            "RECV: {}",
                                            message.message_body.gist()
                                        );

                                        match message.message_body.decode() {
                                            Some(CoordinatorSendBody::Upgrade(
                                                CoordinatorUpgradeMessage::EnterUpgradeMode,
                                            )) => {
                                                if let Some(mut upgrade) = self.upgrade.take() {
                                                    let upstream_io =
                                                        self.upstream_serial.inner_mut();
                                                    let outcome = upgrade.enter_upgrade_mode(
                                                        upstream_io,
                                                        if self.downstream_connection_state
                                                            == DownstreamConnectionState::Established
                                                        {
                                                            Some(
                                                                self.downstream_serial.inner_mut(),
                                                            )
                                                        } else {
                                                            None
                                                        },
                                                        self.ui,
                                                        &mut self.crypto.force_normal_mode(),
                                                    );
                                                    match outcome {
                                                        ota::UpgradeOutcome::Committed => {
                                                            reset(self.upstream_serial)
                                                        }
                                                        // Any refusal parks here until power
                                                        // cycle. The active slot is unchanged
                                                        // and the screen says why and how to
                                                        // recover; resuming the loop instead
                                                        // would leave the coordinator and the
                                                        // chain in a half-finished upgrade
                                                        // conversation.
                                                        ota::UpgradeOutcome::Rejected => loop {
                                                            self.ui.poll();
                                                        },
                                                    }
                                                } else {
                                                    panic!("upgrade cannot start because we were not warned about it")
                                                }
                                            }
                                            Some(decoded) => {
                                                self.inbox.push(decoded);
                                            }
                                            _ => { /* unable to decode so ignore */ }
                                        }
                                    }
                                }
                                ReceiveSerial::Conch => {}
                                ReceiveSerial::Reset => { /* upstream doesn't send this */ }
                                _ => { /* unused */ }
                            }
                        }
                        Err(e) => {
                            // The stream is out of frame, for example because a coordinator died
                            // mid-write, or went away and left us established before a stray
                            // byte arrived. The soft reset takes us back to `PowerOn`, whose scan
                            // for magic bytes resyncs: the same recovery a new coordinator's magic
                            // bytes already trigger. What decoded cleanly before this still
                            // applies.
                            //
                            // Only our incoming stream is out of frame, so we tell the peer, best
                            // effort: a coordinator disconnects and reopens the port, and a parent
                            // device marks its downstream disconnected and re-handshakes. Neither
                            // would send us magic bytes again otherwise. A new coordinator still
                            // awaiting magic bytes skips the byte while it scans. Nothing else
                            // goes upstream this poll.
                            log!("upstream read fail, resetting: {e}");
                            self.upstream_serial.send_reset_signal_nb();
                            self.soft_reset = true;
                            break;
                        }
                    };
                }

                let is_upstream_established = matches!(
                    self.upstream_connection.get_state(),
                    UpstreamConnectionState::EstablishedAndCoordAck
                );

                if last_message_was_magic_bytes {
                    if is_upstream_established {
                        self.soft_reset = true;
                    } else if self.magic_bytes_timeout_counter > MAGIC_BYTES_RESET_THRESHOLD {
                        // Coord is still in `awaiting_magic` long after we
                        // replied — it didn't see our Announce. Reset so we
                        // re-handshake on the next magic bytes. See
                        // `MAGIC_BYTES_RESET_THRESHOLD` for the in-flight-noise
                        // margin rationale.
                        self.upstream_connection
                            .set_state(UpstreamConnectionState::PowerOn, self.ui);
                        self.magic_bytes_timeout_counter = 0;
                    } else {
                        self.magic_bytes_timeout_counter += 1;
                    }
                }

                // A pending reset abandons the upgrade, so don't move it along: a finished
                // prepare would tell the coordinator to send firmware we won't take.
                if self.upstream_session_live() {
                    if let Some(upgrade_) = &mut self.upgrade {
                        let message = upgrade_.poll(self.ui);
                        self.upstream_connection.send_to_coordinator(message);
                    }
                }
            }
        }

        if self.upstream_session_live() {
            if let Some(message) = self.upstream_connection.dequeue_message() {
                self.upstream_serial
                    .send(message)
                    .expect("failed to send message upstream");
            }
        }

        match self.ui.poll() {
            // Act on a confirmed erase the moment the UI reports it. The rest of this iteration can
            // run a `Cancel`, which clears `ui_events`, and the user's confirmation must outlive it.
            Some(UiEvent::EraseDataConfirm) => self.erase(),
            ui_event => self.ui_events.extend(ui_event),
        }

        if let AttestPoll::Done(outcome) = self.crypto.poll() {
            self.send_factory_attestation(outcome);
        }
        // A pending reset abandons an attestation in flight anyway, so take the crypto back now:
        // the messages that decoded cleanly before the reset must still be applied.
        let mut crypto = if self.soft_reset {
            self.crypto.force_normal_mode()
        } else {
            let Some(crypto) = self.crypto.try_normal_mode() else {
                return;
            };
            crypto
        };

        // Process inbox messages
        // Answered at the end of the iteration: a factory attestation starts the DS, which must not
        // run while the HMAC is still to be used below.
        let mut genuine_check = None;
        for message_body in self.inbox.drain(..) {
            match &message_body {
                CoordinatorSendBody::Cancel => {
                    self.signer.clear_tmp_data();
                    self.ui.go_to_default();
                    self.ui_events.clear();
                    self.pending_device_name = None;
                    self.upgrade = None;
                }
                CoordinatorSendBody::AnnounceAck => {
                    self.upstream_connection
                        .set_state(UpstreamConnectionState::EstablishedAndCoordAck, self.ui);
                }
                CoordinatorSendBody::Naming(naming) => match naming {
                    frostsnap_comms::NameCommand::Preview(preview_name) => {
                        self.pending_device_name = Some(preview_name.clone());
                        self.ui.set_workflow(ui::Workflow::NamingDevice {
                            new_name: preview_name.clone(),
                        });
                    }
                    // Retired rename command, kept only to reserve its wire slot.
                    frostsnap_comms::NameCommand::_Prompt(_) => {}
                },
                CoordinatorSendBody::Core(core_message) => {
                    if matches!(
                        core_message,
                        message::CoordinatorToDeviceMessage::Signing(
                            message::signing::CoordinatorSigning::OpenNonceStreams { .. }
                        )
                    ) {
                        self.ui.set_busy_task(ui::BusyTask::GeneratingNonces);
                    } else {
                        self.ui.clear_busy_task();
                    }
                    log_and_redraw!(self.ui, "process: {}", core_message.kind());
                    self.outbox.extend(
                        self.signer
                            .recv_coordinator_message(core_message.clone(), self.rng)
                            .expect("failed to process coordinator message"),
                    );
                    log_and_redraw!(self.ui, "done");
                }
                CoordinatorSendBody::Upgrade(upgrade_message) => match upgrade_message {
                    CoordinatorUpgradeMessage::PrepareUpgrade {
                        size,
                        firmware_digest,
                    } => {
                        let upgrade_ = self.ota_partitions.start_upgrade(
                            *size,
                            *firmware_digest,
                            self.active_firmware_digest,
                        );
                        self.upgrade = Some(upgrade_);
                    }
                    CoordinatorUpgradeMessage::PrepareUpgrade2 {
                        size,
                        firmware_digest,
                    } => {
                        let upgrade_ = self.ota_partitions.start_upgrade(
                            *size,
                            *firmware_digest,
                            self.active_firmware_digest,
                        );
                        self.upgrade = Some(upgrade_);
                    }
                    CoordinatorUpgradeMessage::EnterUpgradeMode => {}
                },
                CoordinatorSendBody::DataErase => self
                    .ui
                    .set_workflow(ui::Workflow::prompt(ui::Prompt::EraseDevice)),
                CoordinatorSendBody::_LegacyChallenge(_) => {}
                CoordinatorSendBody::GenuineCheck(message) => {
                    genuine_check = Some(message.clone());
                }
            }
        }

        // Apply any staged mutations
        {
            let staged_mutations = self.signer.staged_mutations();
            if !staged_mutations.is_empty() {
                let start = Instant::now();
                self.mutation_log
                    .append(staged_mutations.drain(..).map(Mutation::Core))
                    .expect("writing core mutations failed");
                self.upstream_connection.send_debug(format!(
                    "core mutations took {}ms",
                    start.elapsed().as_millis()
                ));
            }
        }

        // Poll nonce job batch
        if let Some(batch) = self.nonce_task_batch.as_mut() {
            log_and_redraw!(self.ui, "nonce batch start");
            if batch.do_work(&mut crypto.share_encryption()) {
                log_and_redraw!(self.ui, "nonce batch finish");
                let completed_batch = self.nonce_task_batch.take().unwrap();
                let segments = completed_batch.into_segments();
                self.outbox.push_back(DeviceSend::ToCoordinator(Box::new(
                    message::DeviceToCoordinatorMessage::Signing(
                        message::signing::DeviceSigning::NonceResponse { segments },
                    ),
                )));
            }
            log_and_redraw!(self.ui, "nonce batch done");
        }

        // Handle message outbox to send
        while let Some(send) = self.outbox.pop_front() {
            match send {
                DeviceSend::ToCoordinator(boxed) => {
                    self.upstream_connection
                        .send_to_coordinator([DeviceSendBody::Core(*boxed)]);
                }
                DeviceSend::ToUser(boxed) => {
                    match *boxed {
                        DeviceToUserMessage::FinalizeKeyGen { key_name: _ } => {
                            assert!(
                                Self::save_pending_device_name(
                                    &mut self.pending_device_name,
                                    &mut self.name,
                                    &mut self.mutation_log,
                                    &mut self.upstream_connection,
                                ),
                                "must have named device before starting keygen"
                            );
                            self.ui.clear_busy_task();
                            Self::update_default_workflow(&self.name, &self.signer, self.ui);
                            self.ui.go_to_default();
                        }
                        DeviceToUserMessage::CheckKeyGen { phase } => {
                            assert!(
                                self.signer.held_shares().next().is_none(),
                                "This device already holds a key and has room for only one"
                            );
                            self.ui
                                .set_workflow(ui::Workflow::prompt(ui::Prompt::KeyGen { phase }));
                        }
                        DeviceToUserMessage::VerifyAddress {
                            key_id,
                            address,
                            bip32_path,
                        } => {
                            assert!(
                                sole_held_share_is(&self.signer, |held| held
                                    .access_structure_ref
                                    .is_some_and(|held| held.key_id == key_id)),
                                "This device doesn't hold a share of key {key_id}"
                            );
                            let rand_seed = self.rng.next_u32();
                            self.ui.set_workflow(ui::Workflow::DisplayAddress {
                                address,
                                bip32_path,
                                rand_seed,
                            })
                        }
                        DeviceToUserMessage::SignatureRequest { phase } => {
                            let access_structure_ref = phase.access_structure_ref();
                            assert!(
                                sole_held_share_is(&self.signer, |held| {
                                    held.access_structure_ref == Some(access_structure_ref)
                                }),
                                "This device doesn't hold a share for this signing request"
                            );
                            let rand_seed = self.rng.next_u32();
                            self.ui
                                .set_workflow(ui::Workflow::prompt(ui::Prompt::Signing {
                                    phase,
                                    rand_seed,
                                }));
                        }
                        DeviceToUserMessage::Restoration(to_user_restoration) => {
                            use frostsnap_core::device::restoration::ToUserRestoration::*;
                            match *to_user_restoration {
                                DisplayBackup {
                                    key_name,
                                    access_structure_ref,
                                    phase,
                                } => {
                                    assert!(
                                        sole_held_share_is(&self.signer, |held| {
                                            held.access_structure_ref == Some(access_structure_ref)
                                        }),
                                        "This device doesn't hold the share to display"
                                    );
                                    let backup = phase
                                        .decrypt_to_backup(&mut crypto.share_encryption())
                                        .expect("state changed while displaying backup");
                                    self.ui.set_workflow(ui::Workflow::DisplayBackup {
                                        key_name: key_name.to_string(),
                                        backup,
                                        access_structure_ref,
                                    });
                                }
                                EnterBackup { phase } => {
                                    self.ui.set_workflow(ui::Workflow::EnteringBackup(phase));
                                }
                                BackupSaved { .. } => {
                                    assert!(
                                        Self::save_pending_device_name(
                                            &mut self.pending_device_name,
                                            &mut self.name,
                                            &mut self.mutation_log,
                                            &mut self.upstream_connection,
                                        ),
                                        "must have named device before loading backup"
                                    );
                                    Self::update_default_workflow(
                                        &self.name,
                                        &self.signer,
                                        self.ui,
                                    );
                                    self.ui.go_to_default();
                                }
                                CheckBackup {
                                    key_name,
                                    access_structure_ref,
                                    phase,
                                } => {
                                    assert!(
                                        sole_held_share_is(&self.signer, |held| {
                                            held.access_structure_ref == Some(access_structure_ref)
                                        }),
                                        "This device doesn't hold the share to check"
                                    );
                                    let backup = phase
                                        .decrypt_to_backup(&mut crypto.share_encryption())
                                        .expect("state changed while checking backup");
                                    let rand_seed = self.rng.next_u32();
                                    self.ui.set_workflow(ui::Workflow::CheckBackup {
                                        key_name: key_name.to_string(),
                                        backup,
                                        access_structure_ref,
                                        rand_seed,
                                    });
                                }
                                ConsolidateBackup(phase) => {
                                    let share_image =
                                        phase.complete_share.secret_share.share_image();
                                    // A backup entered but not saved isn't held yet.
                                    assert!(
                                        self.signer.held_shares().next().is_none()
                                            || sole_held_share_is(&self.signer, |held| {
                                                held.share_image == share_image
                                            }),
                                        "This device holds a different share than the one to consolidate"
                                    );
                                    // Auto-confirm: the user can't meaningfully verify this
                                    self.outbox.extend(self.signer.finish_consolidation(
                                        &mut crypto.share_encryption(),
                                        phase,
                                        self.rng,
                                    ));

                                    Self::save_pending_device_name(
                                        &mut self.pending_device_name,
                                        &mut self.name,
                                        &mut self.mutation_log,
                                        &mut self.upstream_connection,
                                    );
                                    Self::update_default_workflow(
                                        &self.name,
                                        &self.signer,
                                        self.ui,
                                    );
                                    self.ui.go_to_default();
                                }
                            }
                        }
                        DeviceToUserMessage::NonceJobs(batch) => {
                            self.nonce_task_batch = Some(batch);
                        }
                    };
                }
            }
        }

        // Handle UI events
        while let Some(ui_event) = self.ui_events.pop_front() {
            match ui_event {
                UiEvent::KeyGenConfirm { phase } => {
                    self.outbox.extend(
                        self.signer
                            .keygen_ack(*phase, &mut crypto.share_encryption(), self.rng)
                            .expect("state changed while confirming keygen"),
                    );
                    self.ui.clear_busy_task();
                }
                UiEvent::SigningConfirm { phase } => {
                    self.ui.set_busy_task(ui::BusyTask::Signing);
                    self.outbox.extend(
                        self.signer
                            .sign_ack(*phase, &mut crypto.share_encryption())
                            .expect("state changed while acking sign"),
                    );
                }
                UiEvent::BackupRecorded => {
                    self.upstream_connection
                        .send_to_coordinator([DeviceSendBody::Misc(CommsMisc::BackupRecorded)]);
                }
                UiEvent::BackupChecked {
                    access_structure_ref,
                    share_index,
                } => {
                    self.upstream_connection
                        .send_to_coordinator([DeviceSendBody::Misc(CommsMisc::BackupChecked {
                            access_structure_ref,
                            share_index,
                        })]);
                }
                UiEvent::UpgradeConfirm => {
                    if let Some(upgrade) = self.upgrade.as_mut() {
                        upgrade.upgrade_confirm();
                    }
                }
                UiEvent::EnteredShareBackup {
                    phase,
                    share_backup,
                } => {
                    self.outbox.extend(
                        self.signer
                            .tell_coordinator_about_backup_load_result(phase, share_backup),
                    );
                    self.ui.go_to_default();
                }
                // Acted on where the UI is polled, so it never reaches this queue.
                UiEvent::EraseDataConfirm => {}
            }
        }

        if let Some(message) = genuine_check {
            self.genuine_check(&message);
        }
    }

    /// Whether we may still talk to the upstream peer this poll. A pending reset ends the session
    /// before the next poll tears it down.
    fn upstream_session_live(&self) -> bool {
        !self.soft_reset && self.upstream_connection.get_state() != UpstreamConnectionState::PowerOn
    }

    /// Runs a confirmed erase to the end, then resets. It never goes back to the loop, where a
    /// `Cancel`, an upgrade, a host message that panics or a blocked upstream write could stop it
    /// with the shares still in flash.
    fn erase(&mut self) -> ! {
        // Only a session the coordinator has acknowledged takes the confirmation: until then
        // `dequeue_message` holds everything but the announcement.
        let acked = !self.soft_reset
            && self.upstream_connection.get_state()
                == UpstreamConnectionState::EstablishedAndCoordAck;
        let mut unsent = Vec::new();
        erase::erase_nvs(&self.full_nvs, self.ui, || {
            if acked {
                unsent = Self::send_erase_confirmation(
                    &mut self.upstream_connection,
                    self.upstream_serial,
                );
            }
        });
        self.finish_upstream(acked, &unsent);
        esp_hal::system::software_reset()
    }

    /// Sends `EraseConfirmed` behind whatever is already queued, but only until
    /// [`ERASE_UPSTREAM_TIMEOUT`], so the wipe never waits on the host. Returns what the deadline
    /// left unwritten of the frame it cut, if any.
    fn send_erase_confirmation(
        upstream_connection: &mut UpstreamConnection,
        upstream_serial: &mut EspSerial<'a, Upstream>,
    ) -> Vec<u8> {
        upstream_connection.send_to_coordinator([DeviceSendBody::Misc(CommsMisc::EraseConfirmed)]);
        let deadline = Instant::now() + ERASE_UPSTREAM_TIMEOUT;
        while let Some(message) = upstream_connection.dequeue_message() {
            let frame = EspSerial::<Upstream>::message_frame(message);
            let written = upstream_serial.write_before(&frame, deadline);
            if written < frame.len() {
                return frame[written..].to_vec();
            }
        }
        Vec::new()
    }

    /// Once the shares are gone, waiting on the upstream peer costs nothing but the reboot, so
    /// everything here waits as long as it takes. It finishes a frame the confirmation's deadline
    /// cut, sends what is still queued, the confirmation among it, and then the reset signal. USB
    /// stays enumerated through a software reset and the device comes back silent until it hears
    /// magic bytes, so without the signal the coordinator would wait on it forever. The signal goes
    /// out without a session too: a coordinator scanning for magic bytes skips it, and one still
    /// holding the port open from before reads it and reopens the port.
    fn finish_upstream(&mut self, acked: bool, unsent: &[u8]) {
        let started = Instant::now();
        let ui = &mut *self.ui;
        let mut showing_complete = false;
        let mut waiting = || {
            if !showing_complete && started.elapsed() >= ERASE_UPSTREAM_TIMEOUT {
                ui.set_workflow(ui::Workflow::EraseComplete);
                showing_complete = true;
            }
            if showing_complete {
                ui.poll();
            }
        };
        if acked {
            self.upstream_serial.write_all_waiting(unsent, &mut waiting);
            while let Some(message) = self.upstream_connection.dequeue_message() {
                let frame = EspSerial::<Upstream>::message_frame(message);
                self.upstream_serial.write_all_waiting(&frame, &mut waiting);
            }
        }
        self.upstream_serial.send_reset_signal_waiting(&mut waiting);
    }

    fn genuine_check(&mut self, message: &genuine_check::CoordinatorMessage) {
        let Some(attested) = self.attested_device() else {
            return;
        };
        let attested_digest = attested.digest();
        match message.device_action(attested_digest) {
            genuine_check::DeviceAction::FactoryAttest(challenge) => {
                let signed = DsSignedMessage::GenuineAttestationV0 {
                    challenge,
                    attested,
                };
                if let Err(e) = self.crypto.start_attestation(&signed.digest()) {
                    log!("factory attestation failed to start: {e:?}");
                }
            }
            genuine_check::DeviceAction::IdentityAttest(challenge) => {
                let schnorr = frostsnap_core::schnorr_fun::new_with_deterministic_nonces::<
                    frostsnap_core::sha2::Sha256,
                >();
                let signature = genuine_check::sign_identity_attestation(
                    &schnorr,
                    self.signer.keypair(),
                    challenge,
                    attested_digest,
                );
                self.upstream_connection
                    .send_to_coordinator([DeviceSendBody::GenuineCheck(
                        genuine_check::DeviceMessage::IdentityAttestation { signature },
                    )]);
            }
        }
    }

    fn send_factory_attestation(&mut self, outcome: Result<Box<DsSignature>, AttestError>) {
        let signature = match outcome {
            Ok(signature) => signature,
            Err(e) => {
                log!("factory attestation failed: {e:?}");
                return;
            }
        };
        let Some(attested) = self.attested_device() else {
            return;
        };
        self.upstream_connection
            .send_to_coordinator([DeviceSendBody::GenuineCheck(
                genuine_check::DeviceMessage::FactoryAttestation {
                    attested: Box::new(attested),
                    signature: Box::new(AttestationSignature::Rsa3072(*signature)),
                },
            )]);
    }

    fn attested_device(&self) -> Option<AttestedDevice> {
        Some(AttestedDevice::V0 {
            device_id: self.device_id,
            certificate: self.crypto.certificate()?,
        })
    }
}

/// Main event loop for the device
pub fn run<'a>(resources: &'a mut Resources<'a>) -> ! {
    let mut device_loop = DeviceLoop::new(resources);
    loop {
        device_loop.poll();
    }
}

/// Two held shares means a backup was saved over a key's share slot and the old share survives
/// only in memory until reboot, so neither can be trusted to be the stored one.
fn sole_held_share_is(
    signer: &EspSigner<'_>,
    is_it: impl FnOnce(&message::HeldShare2) -> bool,
) -> bool {
    let mut held_shares = signer.held_shares();
    match (held_shares.next(), held_shares.next()) {
        (Some(held_share), None) => is_it(&held_share),
        _ => false,
    }
}

fn reset(upstream_serial: &mut SerialInterface<Upstream>) -> ! {
    let _ = upstream_serial.send_reset_signal();
    esp_hal::system::software_reset()
}
