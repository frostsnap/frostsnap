#![allow(unused)]
use crate::api;
use crate::api::backup_run::{BackupDevice, BackupRun};
use crate::api::coordinator::KeyState;
use crate::api::device_list::DeviceListUpdate;
use crate::device_list::DeviceList;
use crate::frb_generated::StreamSink;
use anyhow::{anyhow, Result};
use frostsnap_coordinator::backup_run::BackupState;
use frostsnap_coordinator::check_backup::{CheckBackupProtocol, CheckBackupState};
use frostsnap_coordinator::enter_physical_backup::{EnterPhysicalBackup, EnterPhysicalBackupState};
use frostsnap_coordinator::erase_device::{EraseDevice, EraseDeviceState};
use frostsnap_coordinator::firmware_upgrade::{
    FirmwareUpgradeConfirmState, FirmwareUpgradeProtocol,
};
use frostsnap_coordinator::frostsnap_comms::{
    CoordinatorSendBody, CoordinatorSendMessage, Destination, Sha256Digest,
};
use frostsnap_coordinator::frostsnap_persist::DeviceNames;
use frostsnap_coordinator::genuine_check::GenuineCheck;
use frostsnap_coordinator::nonce_replenish::{
    NonceReplenishProtocol, NonceReplenishState, StopPreparing,
};
use frostsnap_coordinator::nonce_topup::{self, NonceTopups};
use frostsnap_coordinator::persist::{Persist, Persisted, TakeStaged};
use frostsnap_coordinator::signing::SigningState;
use frostsnap_coordinator::verify_address::{VerifyAddressProtocol, VerifyAddressProtocolState};
use frostsnap_coordinator::wait_for_single_device::{
    WaitForSingleDevice, WaitForSingleDeviceState,
};
use frostsnap_coordinator::{
    AppMessageBody, DeviceChange, DeviceMode, FirmwareVersion, Sink, UiProtocol, UiStack,
    UsbSender, UsbSerialManager, ValidatedFirmwareBin, WaitForToUserMessage,
};
use frostsnap_core::coordinator::restoration::{
    PhysicalBackupPhase, RecoverShare, RestorationState, ToUserRestoration,
};
use frostsnap_core::coordinator::{
    BeginKeygen, CoordAccessStructure, CoordFrostKey, CoordinatorSend, CoordinatorToUserMessage,
    FrostCoordinator,
};
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::schnorr_fun::fun::{marker::EvenY, Point};
use frostsnap_core::{
    message, schnorr_fun::frost::ShareIndex, AccessStructureRef, DeviceId, KeyId, KeygenId,
    RestorationId, SignSessionId, SymmetricKey, WireSignTask,
};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ops::DerefMut;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::Duration;
use tracing::{event, Level};

/// Lock order: when holding more than one of these at once, take them in this order:
///
/// `coordinator` → `db` → `ui_stack` → `nonce_topups` → `device_list`
///
/// The worker thread in [`FfiCoordinator::start`] holds them in that order on every
/// poll, so taking them in any other order from an API call can deadlock it (#652).
/// `backup_state` goes before `db` and is never taken while holding `coordinator`.
/// `key_event_stream` goes after `coordinator` (and `db` if held), as in `emit_key_state` (#660).
pub struct FfiCoordinator {
    usb_manager: Mutex<Option<UsbSerialManager>>,
    key_event_stream: Arc<Mutex<Option<Box<dyn Sink<KeyState>>>>>,
    signing_session_signals: Arc<Mutex<HashMap<KeyId, Signal>>>,
    thread_handle: Mutex<Option<JoinHandle<()>>>,
    ui_stack: Arc<Mutex<UiStack>>,
    pub(crate) usb_sender: UsbSender,
    firmware_bin: Option<ValidatedFirmwareBin>,
    firmware_upgrade_progress: Arc<Mutex<Option<Box<dyn Sink<f32>>>>>,
    device_list: Arc<Mutex<DeviceList>>,
    device_list_stream: Arc<Mutex<Option<Box<dyn Sink<DeviceListUpdate>>>>>,
    pub(crate) nonce_topups: Arc<Mutex<NonceTopups>>,
    // // persisted things
    pub(crate) db: Arc<Mutex<rusqlite::Connection>>,
    device_names: Arc<Mutex<Persisted<DeviceNames>>>,
    /// `None` in a build with no factory key.
    genuine_check: Option<Arc<Mutex<Persisted<GenuineCheck>>>>,
    pub(crate) coordinator: Arc<Mutex<Persisted<FrostCoordinator>>>,
    // backup management
    pub(crate) backup_state: Arc<Mutex<Persisted<BackupState>>>,
    pub(crate) backup_run_streams: Arc<Mutex<BTreeMap<KeyId, StreamSink<BackupRun>>>>,
}

type Signal = Box<dyn Sink<()>>;

pub(crate) struct SignerDevice {
    pub id: DeviceId,
    pub name: Option<String>,
    pub share_index: ShareIndex,
    /// How many nonces it can sign with, once topped up if it has to be.
    pub nonces: u32,
}

pub(crate) struct Signers {
    pub threshold: u16,
    pub devices: Vec<SignerDevice>,
}

impl FfiCoordinator {
    pub fn new(
        db: Arc<Mutex<rusqlite::Connection>>,
        usb_manager: UsbSerialManager,
        genuine_cert_key: Option<Point<EvenY>>,
    ) -> anyhow::Result<Self> {
        let mut db_ = db.lock().unwrap();

        event!(Level::DEBUG, "loading core coordinator");
        let coordinator = Persisted::<FrostCoordinator>::new(&mut db_, ())?;
        event!(Level::DEBUG, "loading device names");
        let device_names = Persisted::<DeviceNames>::new(&mut db_, ())?;
        let genuine_check = match genuine_cert_key {
            Some(factory_key) => {
                event!(Level::DEBUG, "loading genuine certificates");
                let check = Persisted::<GenuineCheck>::new(&mut db_, factory_key)?;
                Some(Arc::new(Mutex::new(check)))
            }
            None => None,
        };
        event!(Level::DEBUG, "loading backup state");
        let backup_state = Persisted::<BackupState>::new(&mut db_, ())?;

        let usb_sender = usb_manager.usb_sender();
        let firmware_bin = usb_manager.upgrade_bin();

        let usb_manager = Mutex::new(Some(usb_manager));
        drop(db_);

        Ok(Self {
            usb_manager,
            thread_handle: Default::default(),
            key_event_stream: Default::default(),
            signing_session_signals: Default::default(),
            ui_stack: Default::default(),
            firmware_upgrade_progress: Default::default(),
            device_list: Default::default(),
            device_list_stream: Default::default(),
            nonce_topups: Default::default(),
            usb_sender,
            firmware_bin,
            db,
            coordinator: Arc::new(Mutex::new(coordinator)),
            device_names: Arc::new(Mutex::new(device_names)),
            genuine_check,
            backup_state: Arc::new(Mutex::new(backup_state)),
            backup_run_streams: Default::default(),
        })
    }

    pub fn inner(&self) -> impl DerefMut<Target = Persisted<FrostCoordinator>> + '_ {
        self.coordinator.lock().unwrap()
    }

    pub fn start(&self) -> anyhow::Result<()> {
        assert!(
            self.thread_handle.lock().unwrap().is_none(),
            "can't start coordinator thread again"
        );

        let mut usb_manager = self
            .usb_manager
            .lock()
            .unwrap()
            .take()
            .expect("can only start once");
        let coordinator_loop = self.coordinator.clone();
        let ui_stack = self.ui_stack.clone();
        let db_loop = self.db.clone();
        let device_names = self.device_names.clone();
        let usb_sender = self.usb_sender.clone();
        let firmware_upgrade_progress = self.firmware_upgrade_progress.clone();
        let device_list = self.device_list.clone();
        let device_list_stream = self.device_list_stream.clone();
        let genuine_check = self.genuine_check.clone();
        let nonce_topups = self.nonce_topups.clone();

        let handle = std::thread::spawn(move || {
            loop {
                // to give time for the other threads to get a lock
                std::thread::sleep(Duration::from_millis(100));

                // check for firmware upgrade mode before locking anything else
                let mut firmware_upgrade_progress_loop = firmware_upgrade_progress.lock().unwrap();
                if let Some(firmware_upgrade_pogress) = &mut *firmware_upgrade_progress_loop {
                    // We're in a firmware upgrade.
                    // Do the firmware upgrade and then carry on as usual
                    let mut error = Ok(());
                    match usb_manager.run_firmware_upgrade() {
                        Ok(progress_iter) => {
                            for progress in progress_iter {
                                match progress {
                                    Ok(progress) => {
                                        firmware_upgrade_pogress.send(progress);
                                    }
                                    Err(e) => {
                                        error = Err(e);
                                        break;
                                    }
                                }
                            }
                        }
                        Err(e) => {
                            error = Err(e);
                        }
                    }

                    *firmware_upgrade_progress_loop = None;
                    match error {
                        Ok(_) => {
                            event!(Level::INFO, "firmware upgrade completed")
                        }
                        Err(e) => {
                            event!(
                                Level::ERROR,
                                error = e.to_string(),
                                "firmware upgrade error'd out"
                            );
                        }
                    }
                }

                // NOTE: Never hold locks on anything over poll_ports because poll ports makes
                // blocking calls up to flutter. If flutter is blocked on something else we'll
                // be deadlocked.
                let device_changes = usb_manager.poll_ports();
                let mut coordinator = coordinator_loop.lock().unwrap();
                let mut coordinator_outbox = VecDeque::default();
                let mut messages_from_devices = vec![];
                let mut db = db_loop.lock().unwrap();
                let mut ui_stack = ui_stack.lock().unwrap();
                let mut nonce_topups = nonce_topups.lock().unwrap();
                let mut genuine = genuine_check.as_ref().map(|g| g.lock().unwrap());

                // process new messages from devices
                {
                    let mut device_list = device_list.lock().unwrap();
                    for change in device_changes {
                        device_list.consume_manager_event(change.clone());
                        match change {
                            DeviceChange::Connected {
                                id,
                                firmware_digest,
                                ..
                            } => {
                                if let Some(g) = &mut genuine {
                                    if let Some(request) = g.MUTATE_NO_PERSIST().connected(
                                        id,
                                        FirmwareVersion::new(firmware_digest),
                                        &mut rand::thread_rng(),
                                    ) {
                                        usb_sender
                                            .send(CoordinatorSendMessage::to(id, request.into()));
                                    }
                                }
                            }
                            DeviceChange::Registered { id, port, .. } => {
                                let pending = coordinator.pending_physical_consolidations(id);
                                if !pending.is_empty() {
                                    device_list.set_recovery_mode(
                                        id,
                                        api::device_list::RecoveryMode::On { pending },
                                    );
                                }

                                ui_stack.connected(
                                    id,
                                    device_list
                                        .get_device(id)
                                        .expect("it was just registered")
                                        .device_mode(),
                                );

                                if let Some(connected_device) = device_list.get_device(id) {
                                    let current = connected_device.firmware_is_current();
                                    let features = connected_device.firmware.features();
                                    nonce_topups.connected(id, current, features, port);
                                }
                            }
                            DeviceChange::Disconnected { id } => {
                                ui_stack.disconnected(id);
                                nonce_topups.disconnected(id);
                                if let Some(g) = &mut genuine {
                                    g.MUTATE_NO_PERSIST().disconnected(id);
                                }
                            }
                            DeviceChange::NameChange { id, name } => {
                                let mut device_names = device_names.lock().unwrap();
                                // TODO: Detect name change and prompt user to accept
                                let result = device_names.staged_mutate(&mut *db, |names| {
                                    names.insert(id, name.clone());
                                    Ok(())
                                });

                                match result {
                                    Err(e) => {
                                        event!(
                                            Level::ERROR,
                                            id = id.to_string(),
                                            name = name,
                                            error = e.to_string(),
                                            "failed to persist device name change"
                                        );
                                    }
                                    Ok(_) => {
                                        usb_manager.accept_device_name(id, name.clone());
                                    }
                                }
                            }
                            DeviceChange::AppMessage(message) => {
                                messages_from_devices.push(message.clone());
                            }
                            DeviceChange::NeedsName { id } => {
                                ui_stack.connected(id, DeviceMode::Blank);
                            }
                            DeviceChange::GenuineCheck { from, message } => {
                                if let Some(g) = &mut genuine {
                                    let result = g.mutate2(&mut *db, |check, update| {
                                        match check.recv(
                                            from,
                                            message,
                                            update,
                                            &mut rand::thread_rng(),
                                        ) {
                                            Ok(Some(request)) => {
                                                usb_sender.send(CoordinatorSendMessage::to(
                                                    from,
                                                    request.into(),
                                                ));
                                            }
                                            Ok(None) => {}
                                            Err(error) => event!(
                                                Level::WARN,
                                                device = from.to_string(),
                                                error = error.to_string(),
                                                "ignoring a genuine check response that did not verify"
                                            ),
                                        }
                                        Ok(())
                                    });
                                    if let Err(e) = result {
                                        event!(
                                            Level::ERROR,
                                            device = from.to_string(),
                                            error = e.to_string(),
                                            "failed to persist the genuine check"
                                        );
                                    }
                                }
                            }
                        }
                    }

                    if let Some(g) = &mut genuine {
                        for (id, status) in g.MUTATE_NO_PERSIST().take_events() {
                            device_list.set_genuine(id, status);
                        }
                    }

                    if device_list.update_ready() {
                        if let Some(device_list_stream) = &*device_list_stream.lock().unwrap() {
                            device_list_stream.send(device_list.take_update());
                        }
                    }
                };

                for app_message in messages_from_devices {
                    match app_message.body {
                        AppMessageBody::Core(core_message) => {
                            let core_message = *core_message;
                            if !accept_device_message(
                                &mut nonce_topups,
                                app_message.from,
                                &app_message.port,
                                &core_message,
                            ) {
                                continue;
                            }
                            let result = coordinator.staged_mutate(&mut *db, |coordinator| {
                                match coordinator
                                    .recv_device_message(app_message.from, core_message)
                                {
                                    Ok(messages) => {
                                        coordinator_outbox.extend(messages);
                                    }
                                    Err(e) => {
                                        event!(
                                            Level::ERROR,
                                            from = app_message.from.to_string(),
                                            "Failed to process message: {}",
                                            e
                                        );
                                    }
                                }

                                Ok(())
                            });

                            if let Err(e) = result {
                                event!(
                                    Level::ERROR,
                                    error = e.to_string(),
                                    "failed to persist changes from device message"
                                );
                            }
                        }
                        AppMessageBody::Misc(comms_misc) => {
                            ui_stack.process_comms_message(app_message.from, comms_misc);
                        }
                    }
                }

                // Answers to nonce top-ups are the top-ups' business, not the UI's.
                coordinator_outbox.retain(|send| {
                    !matches!(
                        send,
                        CoordinatorSend::ToUser(CoordinatorToUserMessage::ReplenishedNonces { .. })
                    )
                });
                coordinator_outbox.extend(nonce_topups.poll(
                    &coordinator,
                    &mut ui_stack,
                    std::time::Instant::now(),
                    &mut rand::thread_rng(),
                ));

                drop(nonce_topups);
                drop(genuine);
                drop(coordinator);
                drop(db);

                while let Some(message) = coordinator_outbox.pop_front() {
                    match message {
                        CoordinatorSend::ToDevice {
                            message,
                            destinations,
                        } => {
                            let send_message = CoordinatorSendMessage {
                                target_destinations: Destination::from(destinations),
                                message_body: CoordinatorSendBody::Core(message),
                            };

                            usb_sender.send(send_message);
                        }
                        CoordinatorSend::ToUser(msg) => {
                            ui_stack.process_to_user_message(msg);
                        }
                    }
                }

                // poll the ui protocol first before locking anything else because of the potential
                // for dead locks with callbacks activated on stream items trying to lock things.
                for message in ui_stack.poll() {
                    usb_sender.send(message);
                }

                if ui_stack.clean_finished() {
                    // the UI stack ahs told us we need to cancel all since one of the protocols
                    // completed with an abort.
                    usb_sender.send_cancel_all();
                }
            }
        });

        *self.thread_handle.lock().unwrap() = Some(handle);
        Ok(())
    }

    pub fn sub_key_events(&self, stream: impl Sink<api::coordinator::KeyState>) {
        // `coordinator` before `key_event_stream`, as every sender takes them (#660). Senders
        // also hold `coordinator` while they send, so no update can land between reading this
        // state and installing the stream: the subscriber always ends with the latest state.
        let coordinator = self.coordinator.lock().unwrap();
        let mut key_event_stream = self.key_event_stream.lock().unwrap();
        stream.send(key_state(&coordinator));
        key_event_stream.replace(Box::new(stream));
    }

    pub fn update_name_preview(&self, id: DeviceId, name: &str) -> anyhow::Result<()> {
        let device_name: frostsnap_coordinator::frostsnap_comms::DeviceName = name.try_into()?;
        self.usb_sender.update_name_preview(id, device_name);
        Ok(())
    }

    pub fn send_cancel(&self, id: DeviceId) {
        self.usb_sender.send_cancel(id)
    }

    pub fn set_usb_enabled(&self, enabled: bool) {
        self.usb_sender.set_usb_enabled(enabled);
    }

    pub fn usb_enabled(&self) -> bool {
        self.usb_sender.usb_enabled()
    }

    pub fn generate_new_key(
        &self,
        devices: Vec<DeviceId>,
        threshold: u16,
        key_name: String,
        purpose: KeyPurpose,
        sink: impl Sink<frostsnap_coordinator::keygen::KeyGenState>,
    ) -> anyhow::Result<()> {
        let device_list = self.device_list.lock().unwrap();
        let devices = devices.into_iter().collect();
        // sort them as connected so we get #1 assigned to the first one etc
        let devices = device_list.sort_as_connected(devices).collect();
        let currently_connected = device_list.devices().into_iter().map(|device| device.id);
        drop(device_list);

        let begin_keygen = BeginKeygen::new(
            devices,
            threshold,
            key_name,
            purpose,
            &mut rand::thread_rng(),
        );

        let ui_protocol = frostsnap_coordinator::keygen::KeyGen::new(
            sink,
            self.coordinator.lock().unwrap().MUTATE_NO_PERSIST(),
            currently_connected.into_iter().collect(),
            begin_keygen,
            &mut rand::thread_rng(),
        );

        ui_protocol.emit_state();
        self.start_protocol(ui_protocol);

        Ok(())
    }

    pub fn frost_keys(&self) -> Vec<CoordFrostKey> {
        self.coordinator
            .lock()
            .unwrap()
            .iter_keys()
            .cloned()
            .collect()
    }

    pub fn nonces_available(&self, id: DeviceId) -> u32 {
        nonce_topup::best_stream(&self.coordinator.lock().unwrap(), id)
    }

    pub(crate) fn signers(&self, access_structure: &CoordAccessStructure) -> Signers {
        let mut shares: Vec<_> = access_structure.iter_shares().collect();
        shares.sort_by_key(|&(_, share_index)| share_index);
        // A device short of nonces tops up before it signs, so the cap on inputs counts what it
        // will have then. Coin selection and the signer list agree with preparing that way.
        let nonces: Vec<_> = {
            let coordinator = self.coordinator.lock().unwrap();
            let rng = &mut rand::thread_rng();
            shares
                .iter()
                .map(|&(id, _)| nonce_topup::nonces_after_top_up(&coordinator, id, rng))
                .collect()
        };
        let device_names = self.device_names.lock().unwrap();
        Signers {
            threshold: access_structure.threshold(),
            devices: shares
                .into_iter()
                .zip(nonces)
                .map(|((id, share_index), nonces)| SignerDevice {
                    id,
                    name: device_names.get(id),
                    share_index,
                    nonces,
                })
                .collect(),
        }
    }

    /// Tops up whichever of `devices` can't yet sign something that takes `nonces`, behind
    /// "Preparing signature…". Returns what stops that, or `None` when every device can sign now.
    pub fn prepare_devices(
        &self,
        devices: BTreeSet<DeviceId>,
        nonces: u32,
        sink: impl Sink<NonceReplenishState>,
    ) -> Option<StopPreparing> {
        let coordinator = self.coordinator.lock().unwrap();
        // The worker tells protocols about devices coming and going while it holds `ui_stack`, so
        // holding it from reading the device list to pushing preparing leaves no gap for a device
        // to come or go unseen.
        let mut ui_stack = self.ui_stack.lock().unwrap();
        let nonce_topups = self.nonce_topups.lock().unwrap();
        let device_list = self.device_list.lock().unwrap();
        let plugged_in: BTreeMap<_, _> = device_list
            .devices()
            .into_iter()
            .map(|device| (device.id, device.device_mode()))
            .collect();
        // A device plugged in without a name isn't asked to sign, so preparing says why.
        let waiting: BTreeSet<_> = devices
            .into_iter()
            .filter(|id| {
                plugged_in.get(id) == Some(&DeviceMode::Blank)
                    || !nonce_topups.ready_to_sign(&coordinator, *id, nonces)
            })
            .collect();
        if waiting.is_empty() {
            return None;
        }
        let mut ui_protocol = NonceReplenishProtocol::new(waiting, nonces, sink);
        for (&id, &mode) in &plugged_in {
            ui_protocol.connected(id, mode);
        }
        ui_protocol.emit_state();
        let stop = ui_protocol.stopper();
        ui_stack.push(ui_protocol);
        Some(stop)
    }

    /// Wraps a signing session's state sink so every update also pokes the key's signing
    /// signal, which is how wallet screens learn their list of sessions changed.
    pub(crate) fn with_signing_signal(
        &self,
        key_id: KeyId,
        sink: impl Sink<SigningState>,
    ) -> impl Sink<SigningState> {
        let signals = self.signing_session_signals.clone();
        sink.inspect(move |_| {
            if let Some(signal_sink) = signals.lock().unwrap().get(&key_id) {
                signal_sink.send(());
            }
        })
    }

    pub fn begin_upgrade_firmware(
        &self,
        sink: impl Sink<FirmwareUpgradeConfirmState>,
    ) -> anyhow::Result<()> {
        let firmware_bin = self.firmware_bin.ok_or(anyhow!(
            "App wasn't compiled with BUNDLE_FIRMWARE so it can't do firmware upgrades"
        ))?;

        let ui_protocol = {
            let device_list = self.device_list.lock().unwrap();

            let devices: HashMap<DeviceId, FirmwareVersion> = device_list
                .devices()
                .into_iter()
                .map(|device| (device.id, device.firmware))
                .collect();

            let need_upgrade = device_list
                .devices()
                .into_iter()
                .filter(|device| device.needs_firmware_upgrade())
                .map(|device| device.id)
                .collect();

            let ui_protocol =
                FirmwareUpgradeProtocol::new(devices, need_upgrade, firmware_bin, sink);
            ui_protocol.emit_state();
            ui_protocol
        };
        self.start_protocol(ui_protocol);

        Ok(())
    }

    pub fn upgrade_firmware_digest(&self) -> Option<Sha256Digest> {
        self.firmware_bin.map(|firmware_bin| firmware_bin.digest())
    }

    pub fn upgrade_firmware_version_name(&self) -> Option<String> {
        self.firmware_bin
            .map(|firmware_bin| firmware_bin.firmware_version().version_name())
    }

    pub(crate) fn start_protocol<P: UiProtocol + Send + 'static>(&self, mut protocol: P) {
        for device in self.device_list.lock().unwrap().devices() {
            protocol.connected(device.id, device.device_mode());
        }

        let mut stack = self.ui_stack.lock().unwrap();
        stack.push(protocol);
    }

    pub fn cancel_protocol(&self) {
        // HACK: cancel_protocol only tears down the UI-side protocol wrapper.
        // For keygen we also need to clear FrostCoordinator::pending_keygens,
        // otherwise an in-flight device response (Certify/Ack) arriving after
        // cancel will cause the core to emit a follow-up keygen message that
        // races the wire Cancel and panics the device. The proper fix is to
        // replace cancel_protocol with per-protocol handles that own their
        // own cancel logic; until then we introspect the stack here.
        let mut coordinator = self.coordinator.lock().unwrap();
        let mut ui_stack = self.ui_stack.lock().unwrap();
        let keygen_id = ui_stack
            .get_mut::<frostsnap_coordinator::keygen::KeyGen>()
            .map(|k| k.keygen_id());
        if ui_stack.cancel_all() {
            if let Some(keygen_id) = keygen_id {
                coordinator.MUTATE_NO_PERSIST().cancel_keygen(keygen_id);
            }
            drop(ui_stack);
            drop(coordinator);
            self.usb_sender.send_cancel_all();
        }
    }

    pub fn enter_firmware_upgrade_mode(&self, sink: impl Sink<f32>) -> Result<()> {
        match &mut *self.firmware_upgrade_progress.lock().unwrap() {
            Some(_) => {
                event!(
                    Level::ERROR,
                    "tried to enter firmware upgrade mode while we were already in an upgrade"
                );
                return Err(anyhow!(
                    "trierd to enter firmware upgrade mode while already in an upgrade"
                ));
            }
            progress => *progress = Some(Box::new(sink)),
        }
        Ok(())
    }

    pub fn get_device_name(&self, id: DeviceId) -> Option<String> {
        self.device_names.lock().unwrap().get(id)
    }

    pub fn get_device_case_color(&self, id: DeviceId) -> Option<api::device_list::CaseColor> {
        let genuine_check = self.genuine_check.as_ref()?.lock().unwrap();
        Some(genuine_check.certificate(id)?.case_color())
    }

    pub fn genuine_check_enabled(&self) -> bool {
        self.genuine_check.is_some()
    }

    /// Persist a user-typed device name into the coord's local `device_names` store without
    /// waiting for the device's `SetName` round-trip. Stores verbatim — name hygiene (trim,
    /// charset, length) is the Dart input layer's responsibility; the keygen and recovery
    /// `TextField`s enforce it via `maxLength: DeviceName.maxLength()` and `nameInputFormatter`,
    /// and the Dart-side commit paths trim before submitting. The device's eventual `SetName`
    /// remains the durable source of truth.
    fn commit_device_name_locally(&self, db: &mut rusqlite::Connection, id: DeviceId, name: &str) {
        let mut device_names = self.device_names.lock().unwrap();
        if let Err(e) = device_names.staged_mutate(db, |names| {
            names.insert(id, name.to_string());
            Ok(())
        }) {
            event!(
                Level::ERROR,
                id = id.to_string(),
                name = name,
                error = e.to_string(),
                "failed to persist device name locally"
            );
        }
    }

    pub fn finalize_keygen(
        &self,
        keygen_id: KeygenId,
        symmetric_key: SymmetricKey,
        device_names: Vec<crate::api::keygen::DeviceNameCommit>,
    ) -> Result<AccessStructureRef> {
        let access_structure_ref = {
            let mut coordinator = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            let mut ui_stack = self.ui_stack.lock().unwrap();
            let keygen = ui_stack
                .get_mut::<frostsnap_coordinator::keygen::KeyGen>()
                .ok_or(anyhow!("somehow UI was not in KeyGen state"))?;

            let participant_set: BTreeSet<DeviceId> = keygen.devices().iter().copied().collect();

            let finalized_keygen = coordinator.staged_mutate(&mut db, |coordinator| {
                Ok(coordinator.finalize_keygen(
                    keygen_id,
                    symmetric_key,
                    &mut rand::thread_rng(),
                )?)
            })?;
            let access_structure_ref = finalized_keygen.access_structure_ref;

            self.usb_sender.send_from_core(finalized_keygen);

            for commit in device_names {
                if !participant_set.contains(&commit.id) {
                    event!(
                        Level::DEBUG,
                        id = commit.id.to_string(),
                        "ignoring device name commit for non-participant"
                    );
                    continue;
                }
                self.commit_device_name_locally(&mut db, commit.id, &commit.name);
            }

            keygen.keygen_finalized(access_structure_ref);
            access_structure_ref
        };

        self.emit_key_state();

        // Start backup run for newly created wallet
        {
            let coordinator = self.coordinator.lock().unwrap();
            let access_structure = coordinator
                .get_access_structure(access_structure_ref)
                .expect("access structure must exist after keygen");
            let share_indices: Vec<u32> = access_structure
                .iter_shares()
                .map(|(_, share_index)| {
                    u32::try_from(share_index).expect("share index should fit in u32")
                })
                .collect();
            drop(coordinator);

            let mut backup_state = self.backup_state.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            backup_state.mutate2(&mut *db, |state, mutations| {
                state.start_run(access_structure_ref, share_indices, mutations);
                Ok(())
            })?;
        }

        // Emit backup stream
        let _ = self.backup_stream_emit(access_structure_ref.key_id);

        Ok(access_structure_ref)
    }

    pub fn get_access_structure(&self, as_ref: AccessStructureRef) -> Option<CoordAccessStructure> {
        self.coordinator
            .lock()
            .unwrap()
            .get_access_structure(as_ref)
    }

    pub fn get_frost_key(&self, key_id: KeyId) -> Option<CoordFrostKey> {
        self.coordinator
            .lock()
            .unwrap()
            .get_frost_key(key_id)
            .cloned()
    }

    pub fn verify_address(
        &self,
        key_id: KeyId,
        address_index: u32,
        stream: impl Sink<VerifyAddressProtocolState>,
    ) -> anyhow::Result<()> {
        let coordinator = self.coordinator.lock().unwrap();

        let address_index = frostsnap_core::tweak::NormalIndex::new(address_index)
            .ok_or_else(|| anyhow!("address index {address_index} is not a normal bip32 child"))?;

        let verify_address_messages = coordinator.verify_address(key_id, address_index)?;

        let ui_protocol = VerifyAddressProtocol::new(verify_address_messages.clone(), stream);

        ui_protocol.emit_state();
        self.start_protocol(ui_protocol);

        Ok(())
    }

    pub fn key_state(&self) -> api::coordinator::KeyState {
        key_state(&self.coordinator.lock().unwrap())
    }

    pub fn wait_for_single_device(&self, sink: impl Sink<WaitForSingleDeviceState>) {
        let mut ui_protocol = WaitForSingleDevice::new(sink);
        ui_protocol.emit_state();
        self.start_protocol(ui_protocol);
    }

    pub fn start_restoring_wallet(
        &self,
        name: String,
        threshold: Option<u16>,
        key_purpose: KeyPurpose,
    ) -> Result<RestorationId> {
        let restoration_id = {
            let mut coordinator = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            coordinator.staged_mutate(&mut *db, |coordinator| {
                let restoration_id = RestorationId::new(&mut rand::thread_rng());
                coordinator.start_restoring_key(name, threshold, key_purpose, restoration_id);
                Ok(restoration_id)
            })?
        };

        self.emit_key_state();

        Ok(restoration_id)
    }

    pub fn start_restoring_wallet_from_device_share(
        &self,
        recover_share: &RecoverShare,
    ) -> Result<RestorationId> {
        let restoration_id = {
            let mut coordinator = self.coordinator.lock().unwrap();

            if let Some(access_structure_ref) = recover_share.held_share.access_structure_ref {
                if coordinator
                    .get_access_structure(access_structure_ref)
                    .is_some()
                {
                    return Err(anyhow!("we already know about this access structure"));
                }
            }
            let mut db = self.db.lock().unwrap();
            coordinator.staged_mutate(&mut *db, |coordinator| {
                let restoration_id = RestorationId::new(&mut rand::thread_rng());
                coordinator.start_restoring_key_from_recover_share(recover_share, restoration_id);
                Ok(restoration_id)
            })?
        };

        self.emit_key_state();

        Ok(restoration_id)
    }

    pub fn continue_restoring_wallet_from_device_share(
        &self,
        restoration_id: RestorationId,
        recover_share: &RecoverShare,
        encryption_key: SymmetricKey,
    ) -> Result<()> {
        {
            let mut coordinator = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();

            coordinator.staged_mutate(&mut *db, |coordinator| {
                coordinator.add_recovery_share_to_restoration(
                    restoration_id,
                    recover_share,
                    encryption_key,
                )?;
                Ok(())
            })?;
        }

        self.emit_key_state();
        Ok(())
    }

    pub fn recover_share(
        &self,
        access_structure_ref: AccessStructureRef,
        recover_share: &RecoverShare,
        encryption_key: SymmetricKey,
    ) -> Result<()> {
        let held_by = recover_share.held_by;
        {
            let mut coordinator = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            coordinator.staged_mutate(&mut *db, |coordinator| {
                coordinator.recover_share(access_structure_ref, recover_share, encryption_key)?;
                Ok(())
            })?;
        }

        self.exit_recovery_mode(held_by, access_structure_ref, encryption_key);

        self.emit_key_state();

        Ok(())
    }

    pub fn get_restoration_state(&self, restoration_id: RestorationId) -> Option<RestorationState> {
        self.coordinator
            .lock()
            .unwrap()
            .get_restoration_state(restoration_id)
    }

    pub fn finish_restoring(
        &self,
        restoration_id: RestorationId,
        encryption_key: SymmetricKey,
    ) -> Result<AccessStructureRef> {
        let (assid, needs_consolidation) = {
            let mut coordinator = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            let restoration_state = coordinator
                .get_restoration_state(restoration_id)
                .ok_or(anyhow!("can't finish restoration that doesn't exist"))?;
            let needs_consolidation: Vec<_> = restoration_state.needs_to_consolidate().collect();
            let assid = coordinator.staged_mutate(&mut *db, |coordinator| {
                Ok(coordinator.finish_restoring(
                    restoration_id,
                    encryption_key,
                    &mut rand::thread_rng(),
                )?)
            })?;

            (assid, needs_consolidation)
        };

        for device_id in needs_consolidation {
            // NOTE: This will only work for the devices that are plugged in otherwise it's a noop
            self.exit_recovery_mode(device_id, assid, encryption_key);
        }

        self.emit_key_state();

        Ok(assid)
    }

    pub fn delete_key(&self, key_id: KeyId) -> Result<()> {
        {
            let mut coordinator = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            coordinator.staged_mutate(&mut *db, |coordinator| {
                coordinator.delete_key(key_id);
                Ok(())
            })?;
        }
        {
            // Clean up backup runs for deleted key. backup_state goes before db, as in
            // `mark_backup_complete` and `finalize_keygen`.
            let mut backup_state = self.backup_state.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            backup_state.mutate2(&mut *db, |state, mutations| {
                state.clear_backup_run(key_id, mutations);
                Ok(())
            })?;
        }

        self.emit_key_state();

        Ok(())
    }

    pub fn delete_share(
        &self,
        access_structure_ref: AccessStructureRef,
        device_id: DeviceId,
    ) -> Result<()> {
        {
            let mut coordinator = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            coordinator.staged_mutate(&mut *db, |coordinator| {
                coordinator
                    .delete_share(access_structure_ref, device_id)
                    .map_err(|e| anyhow::anyhow!("{}", e))?;
                Ok(())
            })?;
        }
        self.emit_key_state();
        Ok(())
    }

    pub fn sub_device_events(&self, new_stream: impl Sink<api::device_list::DeviceListUpdate>) {
        let mut device_list = self.device_list.lock().unwrap();
        let mut device_list_stream = self.device_list_stream.lock().unwrap();
        new_stream.send(device_list.take_update());
        device_list_stream.replace(Box::new(new_stream));
    }

    pub fn device_at_index(&self, index: usize) -> Option<api::device_list::ConnectedDevice> {
        self.device_list.lock().unwrap().device_at_index(index)
    }

    pub fn device_list_state(&self) -> api::device_list::DeviceListState {
        self.device_list.lock().unwrap().state()
    }

    pub fn get_connected_device(&self, id: DeviceId) -> Option<api::device_list::ConnectedDevice> {
        self.device_list.lock().unwrap().get_device(id)
    }

    pub fn erase_device(&self, id: DeviceId, sink: impl Sink<EraseDeviceState>) {
        let ui_protocol = EraseDevice::new(id, sink);
        self.start_protocol(ui_protocol);
    }

    pub fn erase_all_devices(&self) {
        self.usb_sender.erase_all()
    }

    pub fn cancel_sign_session(&self, ssid: SignSessionId) -> anyhow::Result<()> {
        let session = {
            event!(
                Level::INFO,
                ssid = ssid.to_string(),
                "canceling sign session"
            );
            let mut coord = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            let session = coord.active_signing_sessions_by_ssid().get(&ssid).cloned();
            coord.staged_mutate(&mut *db, |coordinator| {
                coordinator.cancel_sign_session(ssid);
                Ok(())
            })?;
            session
        };
        if let Some(session) = session {
            let key_id = session.key_id;
            self.emit_signing_signal(key_id);
        }
        Ok(())
    }

    pub fn forget_finished_sign_session(&self, ssid: SignSessionId) -> anyhow::Result<()> {
        let deleted_session = {
            event!(
                Level::INFO,
                ssid = ssid.to_string(),
                "forgetting finished sign session"
            );
            let mut coord = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            coord.staged_mutate(&mut *db, |coordinator| {
                Ok(coordinator.forget_finished_sign_session(ssid))
            })?
        };

        if let Some(session) = deleted_session {
            self.emit_signing_signal(session.key_id);
        }

        Ok(())
    }
    pub fn cancel_restoration(&self, restoration_id: RestorationId) -> anyhow::Result<()> {
        let mut coordinator = self.coordinator.lock().unwrap();
        let mut db = self.db.lock().unwrap();

        coordinator.staged_mutate(&mut *db, |coordinator| {
            coordinator.cancel_restoration(restoration_id);
            Ok(())
        })?;

        if let Some(stream) = &*self.key_event_stream.lock().unwrap() {
            stream.send(key_state(&coordinator));
        }

        Ok(())
    }

    pub fn sub_signing_session_signals(&self, key_id: KeyId, new_stream: impl Sink<()>) {
        // Emit an initial signal immediately so that subscribers (especially BehaviorSubjects on
        // the Dart side) get an initial value. This is important for UI state that needs to show
        // the correct state immediately on app restart (e.g., the "Continue" button when there
        // are unbroadcasted transactions).
        //
        // NOTE: This signal stream design is a bit annoying because we should really just have a
        // stream of signing sessions rather than a signal stream that causes consumers to
        // recompute state.
        new_stream.send(());
        let mut signal_streams = self.signing_session_signals.lock().unwrap();
        signal_streams.insert(key_id, Box::new(new_stream));
    }

    pub fn emit_signing_signal(&self, key_id: KeyId) {
        let signal_streams = self.signing_session_signals.lock().unwrap();
        if let Some(stream) = signal_streams.get(&key_id) {
            stream.send(())
        }
    }

    pub fn tell_device_to_enter_physical_backup(
        &self,
        device_id: DeviceId,
        sink: impl Sink<EnterPhysicalBackupState>,
    ) -> Result<()> {
        let device_list = self.device_list.clone();
        let coordinator = self.coordinator.clone();
        let key_event_stream = self.key_event_stream.clone();
        let sink = sink.inspect(move |state| {
            if state.saved {
                // When/if the physical backup has been saved on the device this means the device
                // has entered recovery mode. We need to set recovery mode so that the device can be
                // brought out of recovery mode when the time comes.
                device_list.lock().unwrap().set_recovery_mode(
                    device_id,
                    api::device_list::RecoveryMode::On { pending: vec![] },
                );

                let coordinator = coordinator.lock().unwrap();
                // We need to update the recovering key's state the ui gets updated
                let state = key_state(&coordinator);
                if let Some(key_event_stream) = &*key_event_stream.lock().unwrap() {
                    key_event_stream.send(state);
                }
            }
        });
        let proto = EnterPhysicalBackup::new(sink, device_id);
        self.start_protocol(proto);
        Ok(())
    }

    pub fn tell_device_to_check_backup(
        &self,
        device_id: DeviceId,
        access_structure_ref: AccessStructureRef,
        share_index: ShareIndex,
        encryption_key: SymmetricKey,
        sink: impl Sink<CheckBackupState>,
    ) -> Result<()> {
        let firmware = self
            .device_list
            .lock()
            .unwrap()
            .devices()
            .into_iter()
            .find(|d| d.id == device_id)
            .map(|d| d.firmware)
            .ok_or_else(|| anyhow!("device not connected"))?;

        let proto = CheckBackupProtocol::new(
            self.coordinator.lock().unwrap().MUTATE_NO_PERSIST(),
            device_id,
            access_structure_ref,
            share_index,
            encryption_key,
            firmware,
            sink,
        )?;
        self.start_protocol(proto);
        Ok(())
    }

    // XXX: Cannot be called during another UI protocol
    pub fn tell_device_to_save_physical_backup(
        &self,
        phase: PhysicalBackupPhase,
        restoration_id: RestorationId,
        device_name: String,
    ) {
        {
            let mut coord = self.coordinator.lock().unwrap();
            let messages = coord
                .MUTATE_NO_PERSIST()
                .tell_device_to_save_physical_backup(phase, restoration_id);
            self.usb_sender.send_from_core(messages);
        }

        {
            let mut db = self.db.lock().unwrap();
            self.commit_device_name_locally(&mut db, phase.from, &device_name);
        }

        // hook into to user messages to see when it is successfully saved
        let success = self.block_for_to_user_message([phase.from], move |to_user| {
            if let &CoordinatorToUserMessage::Restoration(
                ToUserRestoration::PhysicalBackupSaved {
                    device_id,
                    restoration_id: rid,
                    share_index,
                },
            ) = &to_user
            {
                return device_id == phase.from
                    && rid == restoration_id
                    && share_index == phase.backup.share_image.index;
            }
            false
        });
        if success {
            self.device_list.lock().unwrap().set_recovery_mode(
                phase.from,
                api::device_list::RecoveryMode::On { pending: vec![] },
            );

            self.emit_key_state();
        }
    }

    /// This is for telling a device that a physical backup it just entered is ready to be used
    /// right away. It never enters recovery mode.
    // XXX: Cannot be called during another UI protocol
    pub fn tell_device_to_consolidate_physical_backup(
        &self,
        access_structure_ref: AccessStructureRef,
        phase: PhysicalBackupPhase,
        encryption_key: SymmetricKey,
        device_name: String,
    ) -> Result<()> {
        let msgs = {
            let mut coordinator = self.coordinator.lock().unwrap();
            coordinator
                .MUTATE_NO_PERSIST()
                .tell_device_to_consolidate_physical_backup(
                    phase,
                    access_structure_ref,
                    encryption_key,
                )?
        };

        self.usb_sender.send_from_core(msgs);

        {
            let mut db = self.db.lock().unwrap();
            self.commit_device_name_locally(&mut db, phase.from, &device_name);
        }

        // hook into to user messages to see when it is successfully consolidated
        let success = self.block_for_to_user_message([phase.from], move |to_user| {
            if let &CoordinatorToUserMessage::Restoration(
                ToUserRestoration::FinishedConsolidation {
                    device_id,
                    access_structure_ref: assid,
                    share_index,
                },
            ) = &to_user
            {
                return device_id == phase.from
                    && assid == access_structure_ref
                    && share_index == phase.backup.share_image.index;
            }
            false
        });

        if success {
            self.emit_key_state();
        }

        Ok(())
    }

    fn block_for_to_user_message(
        &self,
        devices: impl IntoIterator<Item = DeviceId>,
        f: impl FnMut(CoordinatorToUserMessage) -> bool + Send + 'static,
    ) -> bool {
        let (proto, waiter) = WaitForToUserMessage::new(devices, f);
        self.start_protocol(proto);

        waiter.recv().expect("unreachable")
    }

    /// i.e. do a consolidation
    pub fn exit_recovery_mode(
        &self,
        device_id: DeviceId,
        access_structure_ref: AccessStructureRef,
        encryption_key: SymmetricKey,
    ) {
        let device = match self.device_list.lock().unwrap().get_device(device_id) {
            Some(device) => device,
            None => return,
        };

        let msg = {
            let coord = self.coordinator.lock().unwrap();
            match coord.consolidate_pending_physical_backups(
                device_id,
                access_structure_ref,
                encryption_key,
            ) {
                Ok(Some(msg)) => msg,
                // Nothing pending for this wallet on this device; there is no exit to wait for.
                Ok(None) => return,
                Err(e) => {
                    event!(
                        Level::ERROR,
                        id = device_id.to_string(),
                        name = device.name,
                        error = e.to_string(),
                        "unable to consolidate backups to take device out of recovery mode"
                    );
                    return;
                }
            }
        };

        self.usb_sender.send_from_core([msg]);

        event!(
            Level::INFO,
            id = device_id.to_string(),
            name = device.name,
            "asking device to exit recovery mode"
        );

        // Wait for every share of THIS wallet to finish. Matching device + ref (not
        // device alone) keeps a concurrent per-ref exit from satisfying this waiter.
        let success = self.block_for_to_user_message([device_id], move |to_user| {
            matches!(
                to_user,
                CoordinatorToUserMessage::Restoration(ToUserRestoration::FinishedConsolidation {
                    device_id: got,
                    access_structure_ref: got_ref,
                    ..
                }) if got == device_id && got_ref == access_structure_ref
            )
        });

        if !success {
            event!(
                Level::ERROR,
                id = device_id.to_string(),
                name = device.name,
                "device failed to exit recovery mode"
            );
            return;
        }

        event!(
            Level::INFO,
            id = device_id.to_string(),
            name = device.name,
            "device exited recovery mode"
        );

        // Recovery mode is device-level: clear it only once no wallet still has
        // pending consolidations, so a device with several stays in recovery until
        // the last one finishes rather than going Ready after the first.
        let remaining = self
            .coordinator
            .lock()
            .unwrap()
            .pending_physical_consolidations(device_id);
        if remaining.is_empty() {
            self.device_list
                .lock()
                .unwrap()
                .set_recovery_mode(device_id, api::device_list::RecoveryMode::Off);

            self.ui_stack
                .lock()
                .unwrap()
                .connected(device_id, DeviceMode::Ready);
        }
    }

    pub fn delete_restoration_share(
        &self,
        restoration_id: RestorationId,
        device_id: DeviceId,
    ) -> Result<()> {
        {
            let mut coord = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            coord.staged_mutate(&mut *db, |coord| {
                coord.delete_restoration_share(restoration_id, device_id);
                Ok(())
            })?;
        }
        self.emit_key_state();
        Ok(())
    }

    pub fn emit_key_state(&self) {
        let coord = self.coordinator.lock().unwrap();
        let state = key_state(&coord);
        if let Some(key_event_stream) = &*self.key_event_stream.lock().unwrap() {
            key_event_stream.send(state);
        }
    }

    // Backup management methods
    pub(crate) fn build_backup_run(&self, key_id: KeyId) -> BackupRun {
        let backup_state = self.backup_state.lock().unwrap();
        let coordinator = self.coordinator.lock().unwrap();

        let frost_key = match coordinator.get_frost_key(key_id) {
            Some(key) => key,
            None => return BackupRun::default(),
        };

        let access_structure = frost_key
            .complete_key
            .access_structures
            .values()
            .next()
            .expect("access structure must exist");

        let backup_complete_states = backup_state.get_backup_run(key_id);

        let devices = access_structure
            .share_index_to_devices()
            .into_iter()
            .flat_map(|(share_index, device_ids)| {
                let share_index_short =
                    u32::try_from(share_index).expect("share index should fit in u32");
                let complete = backup_complete_states.get(&share_index_short).copied();
                device_ids.into_iter().map(move |device_id| BackupDevice {
                    device_id,
                    share_index: share_index_short,
                    complete,
                })
            })
            .collect();

        BackupRun { devices }
    }

    pub(crate) fn backup_stream_emit(&self, key_id: KeyId) -> Result<()> {
        let backup_run = self.build_backup_run(key_id);
        self.backup_run_streams
            .lock()
            .unwrap()
            .get(&key_id)
            .ok_or(anyhow!("no backup stream found for key: {}", key_id))?
            .add(backup_run)
            .unwrap();
        Ok(())
    }
}

/// Whether to pass a device's message, which came in on `port`, to the coordinator. A nonce
/// answer goes through only if it answers the request the device is working on (see
/// [`NonceTopups::accept_answer`]).
fn accept_device_message(
    nonce_topups: &mut NonceTopups,
    from: DeviceId,
    port: &str,
    message: &message::DeviceToCoordinatorMessage,
) -> bool {
    let message::DeviceToCoordinatorMessage::Signing(signing) = message else {
        return true;
    };
    let Some((request_id, segments)) = signing.as_nonce_response() else {
        return true;
    };
    let accepted = nonce_topups.accept_answer(from, port, request_id, segments);
    if !accepted {
        event!(
            Level::WARN,
            from = from.to_string(),
            request_id = ?request_id,
            "ignoring a nonce answer to no request the device is working on"
        );
    }
    accepted
}

fn key_state(coordinator: &FrostCoordinator) -> api::coordinator::KeyState {
    let keys = coordinator
        .iter_keys()
        .cloned()
        .map(api::coordinator::FrostKey)
        .collect();

    let restoring = coordinator.restoring().collect();

    api::coordinator::KeyState { keys, restoring }
}

#[cfg(test)]
mod test {
    use super::*;
    use frostsnap_coordinator::firmware::FirmwareFeatures;
    use frostsnap_coordinator::DesktopSerial;
    use frostsnap_core::coordinator::CoordinatorToUserKeyGenMessage;
    use frostsnap_core::device::{DevicePrf, DeviceToUserMessage, FrostSigner, NONCE_BATCH_SIZE};
    use frostsnap_core::message::signing::DeviceSigning;
    use frostsnap_core::message::{
        CoordinatorToDeviceMessage, DeviceSend, DeviceToCoordinatorMessage,
    };
    use frostsnap_core::schnorr_fun::frost::Fingerprint;

    fn new_ffi_coordinator() -> FfiCoordinator {
        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        // The worker is never started, so no ports are ever polled.
        let usb_manager = UsbSerialManager::new(Box::new(DesktopSerial));
        FfiCoordinator::new(db, usb_manager, None).unwrap()
    }

    fn ffi_coordinator() -> Arc<FfiCoordinator> {
        Arc::new(new_ffi_coordinator())
    }

    /// Runs `call` on another thread while this thread holds `coordinator`, as the worker does
    /// on every poll before it takes `db` and `ui_stack`. `call` must wait for `coordinator`
    /// without holding either of those, or the worker would deadlock with it (#652).
    fn assert_takes_coordinator_first(
        ffi: &Arc<FfiCoordinator>,
        call: impl FnOnce(&FfiCoordinator) + Send + 'static,
    ) {
        let coordinator = ffi.coordinator.lock().unwrap();
        let handle = std::thread::spawn({
            let ffi = ffi.clone();
            move || call(&ffi)
        });
        // Give `call` time to take whatever it takes before blocking on `coordinator`.
        std::thread::sleep(Duration::from_millis(200));

        let db_free = ffi.db.try_lock().is_ok();
        let ui_stack_free = ffi.ui_stack.try_lock().is_ok();
        let key_event_stream_free = ffi.key_event_stream.try_lock().is_ok();
        let nonce_topups_free = ffi.nonce_topups.try_lock().is_ok();
        drop(coordinator);
        // `call` may fail or panic once it gets `coordinator`: the ids are made up. Only the
        // locks it held while waiting matter here.
        let _ = handle.join();

        assert!(db_free, "held db while waiting for coordinator");
        assert!(ui_stack_free, "held ui_stack while waiting for coordinator");
        assert!(
            key_event_stream_free,
            "held key_event_stream while waiting for coordinator"
        );
        assert!(
            nonce_topups_free,
            "held nonce_topups while waiting for coordinator"
        );
    }

    /// `emit_key_state` takes `coordinator` then `key_event_stream`, so subscribing must not
    /// hold `key_event_stream` while it waits for `coordinator` (#660).
    #[test]
    fn sub_key_events_takes_coordinator_first() {
        let ffi = ffi_coordinator();
        assert_takes_coordinator_first(&ffi, |ffi| ffi.sub_key_events(()));
    }

    /// A subscriber gets the current state straight away and every update after it.
    #[test]
    fn sub_key_events_delivers_current_and_later_states() {
        #[derive(Clone, Default)]
        struct Collect(Arc<Mutex<Vec<api::coordinator::KeyState>>>);
        impl Sink<api::coordinator::KeyState> for Collect {
            fn send(&self, state: api::coordinator::KeyState) {
                self.0.lock().unwrap().push(state);
            }
        }

        let ffi = ffi_coordinator();
        let states = Collect::default();
        ffi.sub_key_events(states.clone());
        assert_eq!(states.0.lock().unwrap().len(), 1);
        assert!(states.0.lock().unwrap()[0].restoring.is_empty());

        ffi.start_restoring_wallet("w".into(), Some(2), KeyPurpose::Test)
            .unwrap();
        let states = states.0.lock().unwrap();
        assert_eq!(states.len(), 2);
        assert_eq!(states[1].restoring.len(), 1);
    }

    #[test]
    fn request_device_sign_takes_coordinator_first() {
        let ffi = ffi_coordinator();
        let key_id = KeyId([1; 32]);
        let session_id = SignSessionId([2; SignSessionId::LEN]);
        let device_id = DeviceId([2; 33]);
        let state = crate::api::broadcast::BehaviorBroadcast::empty();
        let (dispatcher, commands) = frostsnap_coordinator::signing::SigningDispatcher::new(
            [device_id].into(),
            key_id,
            session_id,
            Box::new(state.clone()),
        );
        let mut handle =
            crate::api::signing::SigningSessionHandle::install(&ffi, dispatcher, commands, state);

        assert_takes_coordinator_first(&ffi, move |_| {
            let _ = handle.request_device_sign(device_id, SymmetricKey([3; 32]));
        });
    }

    /// A cheap keygen proof of work, as frostsnap_core's own tests use.
    const FINGERPRINT: Fingerprint = Fingerprint {
        bits_per_coeff: 2,
        max_bits_total: 6,
        tag: "test",
    };
    const WALLET_KEY: SymmetricKey = SymmetricKey([7; 32]);

    struct Prf;

    impl DevicePrf for Prf {
        fn prf(&mut self, message: &[&[u8]]) -> [u8; 32] {
            use sha2::Digest;
            let mut hash = sha2::Sha256::new();
            for part in message {
                hash.update(part);
            }
            hash.finalize().into()
        }
    }

    /// What `device` says to the coordinator in reply to `message`. Its user confirms keygen,
    /// and its nonce work finishes straight away.
    fn answer(
        device: &mut FrostSigner,
        message: CoordinatorToDeviceMessage,
    ) -> Vec<DeviceToCoordinatorMessage> {
        let rng = &mut rand::thread_rng();
        let mut sends: VecDeque<_> = device
            .recv_coordinator_message(message, rng)
            .unwrap()
            .into();
        let mut answers = vec![];
        while let Some(send) = sends.pop_front() {
            match send {
                DeviceSend::ToCoordinator(message) => answers.push(*message),
                DeviceSend::ToUser(message) => match *message {
                    DeviceToUserMessage::CheckKeyGen { phase } => {
                        sends.extend(device.keygen_ack(*phase, &mut Prf, rng).unwrap())
                    }
                    DeviceToUserMessage::NonceJobs(mut batch) => {
                        batch.run_until_finished(&mut Prf);
                        answers.push(batch.into_response().into());
                    }
                    _ => {}
                },
            }
        }
        answers
    }

    /// Plays `device` against `core` from `sends` until neither has anything left to say. The
    /// app finishes keygen once the device has confirmed it.
    fn exchange(
        core: &mut FrostCoordinator,
        device: &mut FrostSigner,
        sends: impl IntoIterator<Item = CoordinatorSend>,
    ) {
        let mut sends: VecDeque<_> = sends.into_iter().collect();
        while let Some(send) = sends.pop_front() {
            match send {
                CoordinatorSend::ToDevice { message, .. } => {
                    for answer in answer(device, message) {
                        let id = device.device_id();
                        sends.extend(core.recv_device_message(id, answer).unwrap());
                    }
                }
                CoordinatorSend::ToUser(CoordinatorToUserMessage::KeyGen {
                    keygen_id,
                    inner:
                        CoordinatorToUserKeyGenMessage::KeyGenAck {
                            all_acks_received: true,
                            ..
                        },
                }) => {
                    let finalize =
                        core.finalize_keygen(keygen_id, WALLET_KEY, &mut rand::thread_rng());
                    sends.extend(finalize.unwrap());
                }
                CoordinatorSend::ToUser(_) => {}
            }
        }
    }

    /// A 1-of-1 wallet on a device that has nonces to sign with
    fn ffi_with_wallet() -> (Arc<FfiCoordinator>, AccessStructureRef, DeviceId) {
        let rng = &mut rand::thread_rng();
        let mut device = FrostSigner::new_random(rng, 4);
        device.keygen_fingerprint = FINGERPRINT;
        let id = device.device_id();
        let ffi = ffi_coordinator();
        let mut coordinator = ffi.coordinator.lock().unwrap();
        let wallet = coordinator.staged_mutate(&mut *ffi.db.lock().unwrap(), |core| {
            core.keygen_fingerprint = FINGERPRINT;
            let begin = BeginKeygen::new(vec![id], 1, "wallet".into(), KeyPurpose::Test, rng);
            let sends = core.begin_keygen(begin, rng).unwrap();
            exchange(core, &mut device, sends);
            let nonces = core.maybe_request_nonce_replenishment(&[id].into(), 1, rng);
            exchange(core, &mut device, nonces);
            let mut wallets = core.iter_access_structures();
            Ok(wallets.next().unwrap().access_structure_ref())
        });
        drop(coordinator);
        (ffi, wallet.unwrap(), id)
    }

    /// Opens a signing session for `devices`, with every one of them plugged in.
    fn start_signing(
        ffi: &FfiCoordinator,
        wallet: AccessStructureRef,
        devices: BTreeSet<DeviceId>,
    ) -> crate::api::signing::SigningSessionHandle {
        use frostsnap_coordinator::signing::SigningDispatcher;
        let mut coordinator = ffi.coordinator.lock().unwrap();
        let session_id = coordinator
            .staged_mutate(&mut *ffi.db.lock().unwrap(), |core| {
                let task = WireSignTask::Test {
                    message: "hello".into(),
                };
                Ok(core.start_sign(wallet, task, &devices, &mut rand::thread_rng())?)
            })
            .unwrap();
        drop(coordinator);
        let state = crate::api::broadcast::BehaviorBroadcast::empty();
        let (mut signing, commands) = SigningDispatcher::new(
            devices.clone(),
            wallet.key_id,
            session_id,
            Box::new(state.clone()),
        );
        for id in devices {
            signing.connected(id, DeviceMode::Ready);
        }
        crate::api::signing::SigningSessionHandle::install(ffi, signing, commands, state)
    }

    /// Asks `id` for a nonce stream, as preparing a signature would, and leaves it answering.
    fn start_topping_up(ffi: &FfiCoordinator, id: DeviceId) {
        let coordinator = ffi.coordinator.lock().unwrap();
        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        let mut nonce_topups = ffi.nonce_topups.lock().unwrap();
        nonce_topups.connected(id, false, FirmwareFeatures::all(), "usb0".into());
        // More than a full stream, so even a device with one is asked for another.
        let nonces = NONCE_BATCH_SIZE + 1;
        ui_stack.push(NonceReplenishProtocol::new([id].into(), nonces, ()));
        let now = std::time::Instant::now();
        let sends = nonce_topups.poll(&coordinator, &mut ui_stack, now, &mut rand::thread_rng());
        assert_eq!(sends.len(), 1, "asked for nonces");
        let _ = ui_stack.cancel_all();
    }

    /// Whether the open signing session has sent its device a request
    fn sign_request_went_out(ffi: &FfiCoordinator) -> bool {
        use frostsnap_coordinator::signing::SigningDispatcher;
        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        let signing = ui_stack.get_mut::<SigningDispatcher>().unwrap();
        !signing.poll().is_empty()
    }

    /// A device still answering a nonce top-up isn't asked to sign yet: its answer could give
    /// back the nonces the request uses.
    #[test]
    fn request_device_sign_waits_for_a_device_topping_up() {
        let (ffi, wallet, device) = ffi_with_wallet();
        start_topping_up(&ffi, device);
        let mut handle = start_signing(&ffi, wallet, [device].into());

        handle.request_device_sign(device, WALLET_KEY).unwrap();
        assert!(!sign_request_went_out(&ffi));

        ffi.nonce_topups.lock().unwrap().disconnected(device);
        handle.request_device_sign(device, WALLET_KEY).unwrap();
        assert!(sign_request_went_out(&ffi), "asked once it's free");
    }

    /// A session that has left the core fails a request, whether or not the device is busy.
    #[test]
    fn request_device_sign_fails_once_the_session_ended_while_the_device_tops_up() {
        let (ffi, wallet, device) = ffi_with_wallet();
        start_topping_up(&ffi, device);
        let mut handle = start_signing(&ffi, wallet, [device].into());
        let session = handle.session_id();
        let mut coordinator = ffi.coordinator.lock().unwrap();
        let ended = coordinator.staged_mutate(&mut *ffi.db.lock().unwrap(), |core| {
            core.cancel_sign_session(session);
            Ok(())
        });
        ended.unwrap();
        drop(coordinator);

        let error = handle.request_device_sign(device, WALLET_KEY).unwrap_err();
        assert_eq!(error.to_string(), "this signing session has ended");
    }

    /// A device the session doesn't include fails a request, whether or not it's busy.
    #[test]
    fn request_device_sign_fails_for_a_device_outside_the_session_while_it_tops_up() {
        let (ffi, wallet, device) = ffi_with_wallet();
        let outsider = DeviceId([2; 33]);
        start_topping_up(&ffi, outsider);
        let mut handle = start_signing(&ffi, wallet, [device].into());

        let error = handle
            .request_device_sign(outsider, WALLET_KEY)
            .unwrap_err();
        assert_eq!(
            error.to_string(),
            "that device is not part of this signing session"
        );
    }

    /// The states preparing sends
    #[derive(Clone, Default)]
    struct States(Arc<Mutex<Vec<NonceReplenishState>>>);

    impl Sink<NonceReplenishState> for States {
        fn send(&self, state: NonceReplenishState) {
            self.0.lock().unwrap().push(state);
        }
    }

    impl States {
        fn last(&self) -> NonceReplenishState {
            self.0
                .lock()
                .unwrap()
                .last()
                .cloned()
                .expect("a state was sent")
        }
    }

    /// Plugs `id` into the app, with a name or without one.
    fn plug_in(ffi: &FfiCoordinator, id: DeviceId, name: Option<&str>) {
        let mut device_list = ffi.device_list.lock().unwrap();
        device_list.consume_manager_event(DeviceChange::Connected {
            id,
            firmware_digest: Sha256Digest([0; 32]),
            latest_firmware_digest: None,
        });
        device_list.consume_manager_event(match name {
            Some(name) => DeviceChange::Registered {
                id,
                name: name.into(),
                port: "usb0".into(),
            },
            None => DeviceChange::NeedsName { id },
        });
    }

    /// Closing "Preparing signature…" drops its handle, which stops that preparation and nothing
    /// else. A cancel of the whole UI stack could land after the user had started something new,
    /// and stop that too.
    #[test]
    fn dropping_preparing_stops_only_it() {
        use frostsnap_coordinator::wait_for_single_device::WaitForSingleDevice;
        let coordinator = api::coordinator::Coordinator(new_ffi_coordinator());
        let preparing = coordinator.prepare_devices(vec![DeviceId([2; 33])], 1);
        let other = WaitForSingleDevice::new(());
        coordinator.0.ui_stack.lock().unwrap().push(other);

        drop(preparing.expect("the device has no nonces"));
        // What the worker does on its next pass
        let mut ui_stack = coordinator.0.ui_stack.lock().unwrap();
        let _ = ui_stack.clean_finished();
        assert!(ui_stack.get_mut::<NonceReplenishProtocol>().is_none());
        assert!(ui_stack.get_mut::<WaitForSingleDevice>().is_some());
    }

    /// The worker tells protocols about devices coming and going while it holds `ui_stack`. A
    /// device unplugged while preparing is being set up is asked to be plugged back in, not
    /// waited on as if it were still there.
    #[test]
    fn a_device_unplugged_as_preparing_starts_is_asked_for() {
        let ffi = ffi_coordinator();
        let id = DeviceId([2; 33]);
        plug_in(&ffi, id, Some("Alpha"));
        let states = States::default();
        // The worker is in the middle of a pass.
        let ui_stack = ffi.ui_stack.lock().unwrap();
        let preparing = std::thread::spawn({
            let (ffi, states) = (ffi.clone(), states.clone());
            move || ffi.prepare_devices([id].into(), 1, states).is_some()
        });
        std::thread::sleep(Duration::from_millis(200));
        // In that pass the device goes. Nothing is on the UI stack yet to be told.
        let gone = DeviceChange::Disconnected { id };
        ffi.device_list.lock().unwrap().consume_manager_event(gone);
        drop(ui_stack);

        assert!(preparing.join().unwrap());
        assert_eq!(states.last().unplugged, [id]);
        assert!(states.last().working.is_empty());
    }

    /// A device plugged in without a name isn't asked to sign, even with nonces to sign with, so
    /// "Preparing signature…" says why rather than signing waiting on it.
    #[test]
    fn a_device_without_a_name_is_prepared_even_with_nonces() {
        let (ffi, _wallet, device) = ffi_with_wallet();
        plug_in(&ffi, device, None);
        let states = States::default();

        assert!(ffi
            .prepare_devices([device].into(), 1, states.clone())
            .is_some());
        assert_eq!(states.last().unnamed, [device]);

        // The worker tells the top-ups about a named device it registers.
        let (ffi, _wallet, device) = ffi_with_wallet();
        plug_in(&ffi, device, Some("Alpha"));
        ffi.nonce_topups.lock().unwrap().connected(
            device,
            true,
            FirmwareFeatures::all(),
            "usb0".into(),
        );
        let states = States::default();
        assert!(
            ffi.prepare_devices([device].into(), 1, states.clone())
                .is_some(),
            "a named device is asked about the stream it will sign with first"
        );
        assert_eq!(states.last().working, [device]);
        assert!(states.last().unnamed.is_empty());

        let (ffi, _wallet, device) = ffi_with_wallet();
        let ready = ffi.prepare_devices([device].into(), 1, States::default());
        assert!(
            ready.is_none(),
            "a device that isn't plugged in signs straight away with the app's nonces"
        );
    }

    /// A device's answer to a request for `stream_id`, which echoes `request_id`
    fn nonce_answer(
        request_id: Option<u64>,
        stream_id: frostsnap_core::nonce_stream::NonceStreamId,
    ) -> DeviceToCoordinatorMessage {
        use frostsnap_core::schnorr_fun::binonce::NonceKeyPair;
        let nonce = NonceKeyPair::random(&mut rand::thread_rng()).public();
        let segment = frostsnap_core::nonce_stream::NonceStreamSegment {
            stream_id,
            nonces: [nonce].into(),
            index: 0,
        };
        DeviceSigning::nonce_response(request_id, vec![segment]).into()
    }

    /// Has the top-ups ask `device_id` for a stream, as preparing a signature would. Returns the
    /// request's id and the stream asked for.
    fn ask_for_nonces(
        nonce_topups: &mut NonceTopups,
        device_id: DeviceId,
    ) -> (Option<u64>, frostsnap_core::nonce_stream::NonceStreamId) {
        use frostsnap_core::message::signing::CoordinatorSigning;
        let mut ui_stack = UiStack::default();
        ui_stack.push(NonceReplenishProtocol::new([device_id].into(), 1, ()));
        let now = std::time::Instant::now();
        let sends = nonce_topups.poll(
            &FrostCoordinator::new(),
            &mut ui_stack,
            now,
            &mut rand::thread_rng(),
        );
        let [CoordinatorSend::ToDevice {
            message: CoordinatorToDeviceMessage::Signing(request),
            ..
        }] = &sends[..]
        else {
            panic!("asked for one stream");
        };
        match request {
            CoordinatorSigning::OpenNonceStreams(open) => (None, open.streams[0].stream_id),
            CoordinatorSigning::OpenNonceStreams2 {
                request_id,
                streams,
            } => (Some(*request_id), streams[0].stream_id),
            CoordinatorSigning::RequestSign(_) => panic!("not a nonce request"),
        }
    }

    /// Only an answer to the request a device is working on reaches the coordinator: a late one
    /// could rewind a stream that signing has used. Firmware from before request ids is asked
    /// without one, so the stream and port are all that tell its answers apart.
    #[test]
    fn only_awaited_nonce_answers_reach_the_coordinator() {
        let device_id = DeviceId([2; 33]);
        let old_firmware = FirmwareFeatures {
            nonce_request_ids: false,
            ..FirmwareFeatures::all()
        };
        let accept = |nonce_topups: &mut NonceTopups, port, stream_id| {
            let answer = nonce_answer(None, stream_id);
            accept_device_message(nonce_topups, device_id, port, &answer)
        };
        let other_stream = frostsnap_core::nonce_stream::NonceStreamId([9; 16]);
        let mut nonce_topups = NonceTopups::default();
        nonce_topups.connected(device_id, false, old_firmware, "usb0".into());
        assert!(!accept(&mut nonce_topups, "usb0", other_stream));

        let (request_id, asked) = ask_for_nonces(&mut nonce_topups, device_id);
        assert_eq!(request_id, None, "old firmware gets no id");
        assert!(!accept(&mut nonce_topups, "usb0", other_stream));
        assert!(!accept(&mut nonce_topups, "hub", asked), "another port");
        assert!(accept(&mut nonce_topups, "usb0", asked));
        assert!(!accept(&mut nonce_topups, "usb0", asked), "answered");
    }

    /// An answer that doesn't echo the id of the request the device is working on is old, even
    /// for the same stream on the same port.
    #[test]
    fn only_an_answer_with_the_requests_id_reaches_the_coordinator() {
        let device_id = DeviceId([2; 33]);
        let mut nonce_topups = NonceTopups::default();
        nonce_topups.connected(device_id, false, FirmwareFeatures::all(), "usb0".into());
        let (request_id, stream_id) = ask_for_nonces(&mut nonce_topups, device_id);
        let request_id = request_id.expect("current firmware gets an id");
        let accept = |nonce_topups: &mut NonceTopups, request_id| {
            let answer = nonce_answer(request_id, stream_id);
            accept_device_message(nonce_topups, device_id, "usb0", &answer)
        };

        assert!(!accept(&mut nonce_topups, None), "no id");
        let other_id = request_id.wrapping_add(1);
        assert!(!accept(&mut nonce_topups, Some(other_id)), "another id");
        assert!(accept(&mut nonce_topups, Some(request_id)));
    }

    #[test]
    fn api_calls_take_coordinator_before_db() {
        let ssid = SignSessionId([2; SignSessionId::LEN]);
        let restoration_id = RestorationId([4; 16]);
        type ApiCall = Box<dyn FnOnce(&FfiCoordinator) + Send>;
        let calls: Vec<(&str, ApiCall)> = vec![
            (
                "cancel_sign_session",
                Box::new(move |ffi| drop(ffi.cancel_sign_session(ssid))),
            ),
            (
                "forget_finished_sign_session",
                Box::new(move |ffi| drop(ffi.forget_finished_sign_session(ssid))),
            ),
            (
                "cancel_restoration",
                Box::new(move |ffi| drop(ffi.cancel_restoration(restoration_id))),
            ),
            (
                "delete_key",
                Box::new(|ffi| drop(ffi.delete_key(KeyId([1; 32])))),
            ),
            (
                "start_restoring_wallet",
                Box::new(|ffi| {
                    drop(ffi.start_restoring_wallet("w".into(), Some(2), KeyPurpose::Test))
                }),
            ),
        ];
        for (name, call) in calls {
            let ffi = ffi_coordinator();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                assert_takes_coordinator_first(&ffi, call)
            }));
            assert!(result.is_ok(), "{name} took db before coordinator");
        }
    }
}
