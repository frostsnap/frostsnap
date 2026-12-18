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
    CoordinatorSendBody, CoordinatorSendMessage, Destination, DeviceName, Sha256Digest,
};
use frostsnap_coordinator::frostsnap_persist::DeviceNames;
use frostsnap_coordinator::genuine_check::GenuineCheck;
use frostsnap_coordinator::nonce_replenish::NonceReplenishState;
use frostsnap_coordinator::persist::{Persist, Persisted, TakeStaged};
use frostsnap_coordinator::signing::SigningState;
use frostsnap_coordinator::verify_address::{VerifyAddressProtocol, VerifyAddressProtocolState};
use frostsnap_coordinator::wait_for_single_device::{
    WaitForSingleDevice, WaitForSingleDeviceState,
};
use frostsnap_coordinator::{
    AppMessageBody, DeviceChange, DeviceMode, FirmwareVersion, Sink, UiProtocol, UiStack,
    UsbSender, UsbSerialManager, ValidatedFirmwareBin, WaitForToUserMessage, Waiter,
};
use frostsnap_core::coordinator::restoration::{
    PendingConsolidation, PhysicalBackupPhase, RecoverShare, RestorationState, ToUserRestoration,
};
use frostsnap_core::coordinator::{
    BeginKeygen, CoordAccessStructure, CoordFrostKey, CoordinatorSend, CoordinatorToUserMessage,
    FrostCoordinator, NonceReplenishRequest,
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
const N_NONCE_STREAMS: usize = 4;

/// Lock order: when holding more than one of these at once, take them in this order:
///
/// `coordinator` → `db` → `ui_stack` → `device_list`
///
/// The worker thread in [`FfiCoordinator::start`] holds them in that order on every
/// poll, so taking them in any other order from an API call can deadlock it (#652).
/// `backup_state` goes before `db` and is never taken while holding `coordinator`.
/// `key_event_stream` goes after `coordinator` (and `db` if held), as in `emit_key_state` (#660).
/// A UI protocol's sink can run while any of these locks is held. The worker takes `coordinator`,
/// `db` and `ui_stack` together, and holds `device_list` as well around `connected` and
/// `disconnected`. It lets go of `coordinator` and `db` before it hands the protocols the messages
/// meant for the user and polls them. Some API calls hold `coordinator`, `device_list` or both
/// while they start a protocol. So a sink must never take `coordinator`, `db` or `ui_stack`. It
/// may take `device_list` only for a state sent from `process_to_user_message`, where the worker
/// holds `ui_stack` alone.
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
    pub nonces: u32,
}

pub(crate) struct Signers {
    pub threshold: u16,
    pub devices: Vec<SignerDevice>,
}

fn best_nonce_stream(coordinator: &FrostCoordinator, id: DeviceId) -> u32 {
    coordinator
        .nonces_available(id)
        .values()
        .copied()
        .max()
        .unwrap_or(0)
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
                            DeviceChange::Registered { id, .. } => {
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
                                    // we only send some messages out if the device has up to date firmware
                                    if connected_device.firmware_is_up_to_date() {
                                        // coordinator_outbox.extend(
                                        //     coordinator.maybe_request_nonce_replenishment(
                                        //         &BTreeSet::from([id]),
                                        //         N_NONCE_STREAMS,
                                        //         &mut rand::thread_rng(),
                                        //     ),
                                        // );
                                    }
                                }
                            }
                            DeviceChange::Disconnected { id } => {
                                ui_stack.disconnected(id);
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
                // One batch, so a protocol's name preview and the request after it reach the
                // device together, with nothing another thread sends in between.
                usb_sender.send_batch(ui_stack.poll());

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
        devices: Vec<crate::api::keygen::DeviceNameCommit>,
        threshold: u16,
        key_name: String,
        purpose: KeyPurpose,
        sink: impl Sink<frostsnap_coordinator::keygen::KeyGenState>,
    ) -> anyhow::Result<()> {
        let mut device_names = BTreeMap::new();
        for device in devices {
            match DeviceName::try_from(device.name.as_str()) {
                Ok(name) => {
                    device_names.insert(device.id, name);
                }
                Err(e) => {
                    // An error returned here never reaches the Dart stream, so report it as an
                    // abort, which the page already handles.
                    sink.send(frostsnap_coordinator::keygen::KeyGenState {
                        threshold: threshold.into(),
                        aborted: Some(format!("invalid device name: {e}")),
                        ..Default::default()
                    });
                    return Ok(());
                }
            }
        }

        let device_list = self.device_list.lock().unwrap();
        // sort them as connected so we get #1 assigned to the first one etc
        let devices = device_list
            .sort_as_connected(device_names.keys().copied().collect())
            .collect();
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
            device_names,
            &mut rand::thread_rng(),
        );

        // Keygen that couldn't start has already said why, and has nothing on the devices for the
        // stack to clean up.
        if ui_protocol.is_complete().is_none() {
            ui_protocol.emit_state();
            self.start_protocol(ui_protocol);
        }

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
        best_nonce_stream(&self.coordinator.lock().unwrap(), id)
    }

    pub(crate) fn signers(&self, access_structure: &CoordAccessStructure) -> Signers {
        let mut shares: Vec<_> = access_structure.iter_shares().collect();
        shares.sort_by_key(|&(_, share_index)| share_index);
        let nonces: Vec<_> = {
            let coordinator = self.coordinator.lock().unwrap();
            shares
                .iter()
                .map(|&(id, _)| best_nonce_stream(&coordinator, id))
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

    pub fn nonce_replenish_request(&self, devices: BTreeSet<DeviceId>) -> NonceReplenishRequest {
        self.coordinator
            .lock()
            .unwrap()
            .MUTATE_NO_PERSIST()
            .maybe_request_nonce_replenishment(&devices, N_NONCE_STREAMS, &mut rand::thread_rng())
    }

    pub fn replenish_nonces(
        &self,
        nonce_request: NonceReplenishRequest,
        devices: BTreeSet<DeviceId>,
        sink: impl Sink<frostsnap_coordinator::nonce_replenish::NonceReplenishState>,
    ) -> anyhow::Result<()> {
        let ui_protocol = frostsnap_coordinator::nonce_replenish::NonceReplenishProtocol::new(
            devices,
            nonce_request,
            sink,
        );

        ui_protocol.emit_state();
        self.start_protocol(ui_protocol);

        Ok(())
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
            // Queued before the stack is free again, so a protocol started next, such as a
            // backup entry, queues its messages after this Cancel rather than ahead of it.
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

    /// Ends a keygen that won't be finalized, as after a No at the final check, and cancels it on
    /// its own devices. `cancel_protocol` would cancel every other protocol, and every device.
    /// Returns false when there was nothing to cancel, as for a keygen that finalized.
    pub fn cancel_keygen(&self, keygen_id: KeygenId) -> bool {
        let mut coordinator = self.coordinator.lock().unwrap();
        let mut ui_stack = self.ui_stack.lock().unwrap();
        // A keygen that aborted, say for an unplug during the final check, is off the stack and
        // has cancelled every device, but the coordinator still holds it.
        let pending = coordinator.MUTATE_NO_PERSIST().cancel_keygen(keygen_id);
        let Some(keygen) = ui_stack.find_mut(|keygen: &frostsnap_coordinator::keygen::KeyGen| {
            keygen.keygen_id() == keygen_id && keygen.is_complete().is_none()
        }) else {
            return pending;
        };
        keygen.abandon();
        // Queued while `ui_stack` is held, so a protocol started next sends after these.
        for &device in keygen.devices() {
            self.usb_sender.send_cancel(device);
        }
        true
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
        device_name: &str,
        sink: impl Sink<EnterPhysicalBackupState>,
    ) -> Result<()> {
        let device_name = match DeviceName::try_from(device_name) {
            Ok(device_name) => device_name,
            Err(e) => {
                // An error returned here never reaches the Dart stream, so report it as an abort,
                // which the restoration flow already handles.
                sink.send(EnterPhysicalBackupState {
                    device_id,
                    entered: None,
                    saved: false,
                    abort: Some(format!("invalid device name: {e}")),
                });
                return Ok(());
            }
        };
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

                // The recovering key's state changed, so the UI needs it. The worker calls this
                // sink while it holds `ui_stack`, and taking `coordinator` here would deadlock
                // with an API call that holds `coordinator` while it waits for `ui_stack`, like
                // `cancel_protocol`. So the state goes out from a thread of its own.
                let coordinator = coordinator.clone();
                let key_event_stream = key_event_stream.clone();
                std::thread::spawn(move || send_key_state(&coordinator, &key_event_stream));
            }
        });
        let proto = EnterPhysicalBackup::new(sink, device_id, device_name);
        self.start_protocol(proto);
        Ok(())
    }

    /// The user left a backup entry on `device_id` before saving it. Ends the entry and tells
    /// only that device, so other devices carry on. Returns whether an entry was going.
    pub fn leave_physical_backup_entry(&self, device_id: DeviceId) -> bool {
        let mut ui_stack = self.ui_stack.lock().unwrap();
        let mut left = false;
        while let Some(entry) = ui_stack.find_mut(|entry: &EnterPhysicalBackup| {
            entry.device_id() == device_id && entry.is_complete().is_none()
        }) {
            entry.leave();
            left = true;
        }
        if left {
            // Queued while `ui_stack` is held, so any protocol started next sends its own
            // requests after this Cancel.
            self.usb_sender.send_cancel(device_id);
        }
        left
    }

    /// A save or consolidation refused after its entry check ends the entry that holds its
    /// backup, as a leave would, since the flow that started the entry may be gone by the time
    /// the refusal reaches the app. Returns `error`.
    fn refuse_entered_backup(
        &self,
        ui_stack: &mut UiStack,
        phase: &PhysicalBackupPhase,
        error: anyhow::Error,
    ) -> anyhow::Error {
        if let Some(entry) = ui_stack.find_mut(|entry: &EnterPhysicalBackup| entry.holds(phase)) {
            entry.leave();
            // Queued while `ui_stack` is held, like a leave's own Cancel.
            self.usb_sender.send_cancel(phase.from);
        }
        error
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

    /// Returns whether the device confirmed the save. If it went first it may still have saved
    /// the backup, but nothing says so. Fails, having sent nothing, if the backup's entry ended
    /// or the restoration is gone.
    // XXX: Cannot be called during another UI protocol
    pub fn tell_device_to_save_physical_backup(
        &self,
        phase: PhysicalBackupPhase,
        restoration_id: RestorationId,
        device_name: String,
    ) -> Result<bool> {
        // hook into to user messages to see when it is successfully saved
        let confirms = move |to_user: CoordinatorToUserMessage| {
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
        };
        let confirmation = {
            let mut coord = self.coordinator.lock().unwrap();
            // Held until the save is queued, so the worker can't end the entry in between.
            let mut ui_stack = self.ui_stack.lock().unwrap();
            backup_still_entered(&mut ui_stack, &phase)?;
            let request: Vec<_> = coord
                .MUTATE_NO_PERSIST()
                .tell_device_to_save_physical_backup(phase, restoration_id)
                .into_iter()
                .collect();
            if request.is_empty() {
                // Nothing goes out, so the save is refused, not unconfirmed.
                return Err(self.refuse_entered_backup(
                    &mut ui_stack,
                    &phase,
                    anyhow!("the restoration this backup was going into no longer exists"),
                ));
            }
            self.send_with_waiter(&mut ui_stack, phase.from, request, confirms)
        };

        {
            let mut db = self.db.lock().unwrap();
            self.commit_device_name_locally(&mut db, phase.from, &device_name);
        }

        let success = confirmed(confirmation);
        if success {
            self.end_backup_entry(&phase);
            self.device_list.lock().unwrap().set_recovery_mode(
                phase.from,
                api::device_list::RecoveryMode::On { pending: vec![] },
            );
        } else {
            self.coordinator
                .lock()
                .unwrap()
                .MUTATE_NO_PERSIST()
                .stop_waiting_for_save(phase.from, phase.backup.share_image);
        }
        // Even unconfirmed: a confirmation taken before the waiting stopped still counted.
        self.emit_key_state();
        Ok(success)
    }

    /// This is for telling a device that a physical backup it just entered is ready to be used
    /// right away. It never enters recovery mode.
    ///
    /// Returns whether the device confirmed it, as [`Self::tell_device_to_save_physical_backup`].
    // XXX: Cannot be called during another UI protocol
    pub fn tell_device_to_consolidate_physical_backup(
        &self,
        access_structure_ref: AccessStructureRef,
        phase: PhysicalBackupPhase,
        encryption_key: SymmetricKey,
        device_name: String,
    ) -> Result<bool> {
        // hook into to user messages to see when it is successfully consolidated
        let confirms = move |to_user: CoordinatorToUserMessage| {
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
        };
        let confirmation = {
            let mut coordinator = self.coordinator.lock().unwrap();
            // Held until the consolidation is queued, so the worker can't end the entry in
            // between.
            let mut ui_stack = self.ui_stack.lock().unwrap();
            backup_still_entered(&mut ui_stack, &phase)?;
            let request = coordinator
                .MUTATE_NO_PERSIST()
                .tell_device_to_consolidate_physical_backup(
                    phase,
                    access_structure_ref,
                    encryption_key,
                )
                .map_err(|error| self.refuse_entered_backup(&mut ui_stack, &phase, error.into()))?;
            self.send_with_waiter(&mut ui_stack, phase.from, request, confirms)
        };

        {
            let mut db = self.db.lock().unwrap();
            self.commit_device_name_locally(&mut db, phase.from, &device_name);
        }

        let success = confirmed(confirmation);
        if success {
            self.end_backup_entry(&phase);
        } else {
            self.coordinator
                .lock()
                .unwrap()
                .MUTATE_NO_PERSIST()
                .stop_waiting_for_consolidation(PendingConsolidation {
                    device_id: phase.from,
                    access_structure_ref,
                    share_index: phase.backup.share_image.index,
                });
        }
        // Even unconfirmed: a confirmation taken before the waiting stopped still counted.
        self.emit_key_state();

        Ok(success)
    }

    /// The device saved or consolidated the backup it entered, so the entry is done. Left on the
    /// stack, it would abort when the device is unplugged.
    fn end_backup_entry(&self, phase: &PhysicalBackupPhase) {
        let mut ui_stack = self.ui_stack.lock().unwrap();
        let entry = ui_stack.find_mut(|entry: &EnterPhysicalBackup| {
            entry.enter_physical_id() == phase.backup.enter_physical_id
        });
        if let Some(entry) = entry {
            entry.finish();
        }
    }

    /// Sends `request` to `device_id` and waits for the message to the user that `confirms`.
    /// Returns false if the device isn't connected, or disconnects first.
    fn send_and_wait_for_confirmation(
        &self,
        device_id: DeviceId,
        request: impl IntoIterator<Item = CoordinatorSend>,
        confirms: impl FnMut(CoordinatorToUserMessage) -> bool + Send + 'static,
    ) -> bool {
        let confirmation = self.send_with_waiter(
            &mut self.ui_stack.lock().unwrap(),
            device_id,
            request,
            confirms,
        );
        confirmed(confirmation)
    }

    /// Puts a waiter for the message to the user that `confirms` on `ui_stack`, then queues
    /// `request` for `device_id`. Returns the waiter's answer to come, or `None`, having sent
    /// nothing, if the device isn't connected.
    ///
    /// The caller holds `ui_stack` throughout. The worker removes a device from the list and tells
    /// the UI protocols it went under that lock, so checking the list leaves no gap for a
    /// disconnect, and the waiter is listening before the device can answer.
    fn send_with_waiter(
        &self,
        ui_stack: &mut UiStack,
        device_id: DeviceId,
        request: impl IntoIterator<Item = CoordinatorSend>,
        confirms: impl FnMut(CoordinatorToUserMessage) -> bool + Send + 'static,
    ) -> Option<Waiter> {
        self.device_list.lock().unwrap().get_device(device_id)?;
        let (waiting, confirmation) = WaitForToUserMessage::new([device_id], confirms);
        ui_stack.push(waiting);
        self.usb_sender.send_from_core(request);
        Some(confirmation)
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

        event!(
            Level::INFO,
            id = device_id.to_string(),
            name = device.name,
            "asking device to exit recovery mode"
        );

        // Wait for every share of THIS wallet to finish. Matching device + ref (not
        // device alone) keeps a concurrent per-ref exit from satisfying this waiter.
        let success = self.send_and_wait_for_confirmation(device_id, [msg], move |to_user| {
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
        send_key_state(&self.coordinator, &self.key_event_stream);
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

/// Sends the current key state to the subscriber, if there is one. It holds `coordinator` while
/// it sends, so states reach the subscriber in the order they happened (#660).
fn send_key_state(
    coordinator: &Mutex<Persisted<FrostCoordinator>>,
    key_event_stream: &Mutex<Option<Box<dyn Sink<KeyState>>>>,
) {
    let coordinator = coordinator.lock().unwrap();
    let state = key_state(&coordinator);
    if let Some(key_event_stream) = &*key_event_stream.lock().unwrap() {
        key_event_stream.send(state);
    }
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

/// Waits for the answer from [`FfiCoordinator::send_with_waiter`]. False if nothing was sent, or
/// the device went before it confirmed.
fn confirmed(confirmation: Option<Waiter>) -> bool {
    confirmation.is_some_and(|confirmation| confirmation.recv().expect("unreachable"))
}

/// A save or consolidation asks the device for the backup it entered. An unplug or reconnect ends
/// the entry and drops the backup on the device, which would then panic at the request.
fn backup_still_entered(ui_stack: &mut UiStack, phase: &PhysicalBackupPhase) -> Result<()> {
    // Not just the topmost entry: one left for another device stays until the worker's next
    // poll.
    let entered = ui_stack
        .find_mut(|entry: &EnterPhysicalBackup| entry.holds(phase))
        .is_some();
    if !entered {
        return Err(anyhow!(
            "the device was unplugged or reconnected after the backup was entered, so it needs entering again"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod test {
    use super::*;
    use frostsnap_coordinator::DesktopSerial;
    use frostsnap_core::coordinator::KeyLocationState;
    use frostsnap_core::message::{DeviceRestoration, DeviceToCoordinatorMessage, HeldShare2};
    use frostsnap_core::schnorr_fun::frost::{ShareImage, SharedKey};
    use std::time::Instant;

    fn ffi_coordinator() -> Arc<FfiCoordinator> {
        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        // The worker is never started, so no ports are ever polled.
        let usb_manager = UsbSerialManager::new(Box::new(DesktopSerial));
        Arc::new(FfiCoordinator::new(db, usb_manager, None).unwrap())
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
    }

    /// `emit_key_state` takes `coordinator` then `key_event_stream`, so subscribing must not
    /// hold `key_event_stream` while it waits for `coordinator` (#660).
    #[test]
    fn sub_key_events_takes_coordinator_first() {
        let ffi = ffi_coordinator();
        assert_takes_coordinator_first(&ffi, |ffi| ffi.sub_key_events(()));
    }

    /// Every key state sent to it, in order.
    #[derive(Clone, Default)]
    struct KeyStates(Arc<Mutex<Vec<api::coordinator::KeyState>>>);
    impl Sink<api::coordinator::KeyState> for KeyStates {
        fn send(&self, state: api::coordinator::KeyState) {
            self.0.lock().unwrap().push(state);
        }
    }

    /// Whether `done` turns true within a couple of seconds.
    fn wait_for(done: impl Fn() -> bool) -> bool {
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while !done() {
            if std::time::Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// A subscriber gets the current state straight away and every update after it.
    #[test]
    fn sub_key_events_delivers_current_and_later_states() {
        let ffi = ffi_coordinator();
        let states = KeyStates::default();
        ffi.sub_key_events(states.clone());
        assert_eq!(states.0.lock().unwrap().len(), 1);
        assert!(states.0.lock().unwrap()[0].restoring.is_empty());

        ffi.start_restoring_wallet("w".into(), Some(2), KeyPurpose::Test)
            .unwrap();
        let states = states.0.lock().unwrap();
        assert_eq!(states.len(), 2);
        assert_eq!(states[1].restoring.len(), 1);
    }

    /// A Rust error from a stream call never reaches the Dart stream, so a name the device can't
    /// take comes back as an abort, and keygen doesn't start.
    #[test]
    fn generate_new_key_reports_an_invalid_name_as_an_abort() {
        #[derive(Clone, Default)]
        struct Collect(Arc<Mutex<Vec<frostsnap_coordinator::keygen::KeyGenState>>>);
        impl Sink<frostsnap_coordinator::keygen::KeyGenState> for Collect {
            fn send(&self, state: frostsnap_coordinator::keygen::KeyGenState) {
                self.0.lock().unwrap().push(state);
            }
        }

        let ffi = ffi_coordinator();
        let states = Collect::default();
        let too_long =
            "x".repeat(frostsnap_coordinator::frostsnap_comms::DEVICE_NAME_MAX_LENGTH + 1);
        let devices = vec![api::keygen::DeviceNameCommit {
            id: DeviceId([1; 33]),
            name: too_long,
        }];
        ffi.generate_new_key(devices, 1, "w".into(), KeyPurpose::Test, states.clone())
            .unwrap();

        let states = states.0.lock().unwrap();
        assert_eq!(states.len(), 1);
        assert!(states[0].aborted.is_some());
        assert!(ffi
            .ui_stack
            .lock()
            .unwrap()
            .get_mut::<frostsnap_coordinator::keygen::KeyGen>()
            .is_none());
    }

    /// A keygen that can't start, here because no device is connected, reports why once and
    /// leaves nothing on the stack, where cleaning it up later would cancel every device.
    #[test]
    fn generate_new_key_that_cannot_start_leaves_nothing_behind() {
        #[derive(Clone, Default)]
        struct Collect(Arc<Mutex<Vec<frostsnap_coordinator::keygen::KeyGenState>>>);
        impl Sink<frostsnap_coordinator::keygen::KeyGenState> for Collect {
            fn send(&self, state: frostsnap_coordinator::keygen::KeyGenState) {
                self.0.lock().unwrap().push(state);
            }
        }

        let ffi = ffi_coordinator();
        let states = Collect::default();
        let devices = vec![api::keygen::DeviceNameCommit {
            id: DeviceId::new(Point::random(&mut rand::thread_rng())),
            name: "Alpha".into(),
        }];
        ffi.generate_new_key(devices, 1, "w".into(), KeyPurpose::Test, states.clone())
            .unwrap();

        let states = states.0.lock().unwrap();
        assert_eq!(states.len(), 1);
        assert!(states[0].aborted.is_some());
        assert!(ffi
            .ui_stack
            .lock()
            .unwrap()
            .get_mut::<frostsnap_coordinator::keygen::KeyGen>()
            .is_none());
    }

    /// An unplug or reconnect ends a backup entry and drops the backup on the device, which a
    /// save or consolidation of its phase would then panic. Without the entry nothing is sent,
    /// and the call returns at once instead of waiting for a device that can't answer.
    #[test]
    fn saving_a_backup_whose_entry_ended_sends_nothing() {
        use frostsnap_core::schnorr_fun::{
            frost::ShareImage,
            fun::{marker::*, Scalar},
        };
        let mut rng = rand::thread_rng();
        let ffi = ffi_coordinator();
        let restoration_id = ffi
            .start_restoring_wallet("w".into(), Some(1), KeyPurpose::Test)
            .unwrap();
        let phase = PhysicalBackupPhase {
            backup: message::EnteredPhysicalBackup {
                enter_physical_id: frostsnap_core::EnterPhysicalId::new(&mut rng),
                share_image: ShareImage {
                    index: Scalar::<Secret, NonZero>::one().public(),
                    image: Point::random(&mut rng).mark_zero(),
                },
            },
            from: DeviceId::new(Point::random(&mut rng)),
        };

        let (done, result) = std::sync::mpsc::channel();
        let saver = ffi.clone();
        std::thread::spawn(move || {
            done.send(saver.tell_device_to_save_physical_backup(
                phase,
                restoration_id,
                "Alpha".into(),
            ))
            .unwrap()
        });
        let saved = result
            .recv_timeout(Duration::from_secs(5))
            .expect("the save waited for the device");
        assert!(saved.unwrap_err().to_string().contains("entering again"));
        // Had the save gone out, the coordinator would take the device's confirmation of it.
        let confirmation = message::DeviceToCoordinatorMessage::Restoration(
            message::DeviceRestoration::PhysicalSaved(phase.backup.share_image),
        );
        assert!(ffi
            .coordinator
            .lock()
            .unwrap()
            .MUTATE_NO_PERSIST()
            .recv_device_message(phase.from, confirmation)
            .is_err());

        let consolidated = ffi.tell_device_to_consolidate_physical_backup(
            AccessStructureRef {
                key_id: KeyId([1; 32]),
                access_structure_id: frostsnap_core::AccessStructureId([2; 32]),
            },
            phase,
            SymmetricKey([3; 32]),
            "Alpha".into(),
        );
        assert!(consolidated
            .unwrap_err()
            .to_string()
            .contains("entering again"));
    }

    /// The device's confirmation of a save goes to the save's own waiter, so the backup entry
    /// never sees it. Left on the stack, the entry would abort when the device is unplugged.
    #[test]
    fn a_confirmed_save_ends_the_backup_entry() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        let restoration_id = start_restoring(&ffi);
        plug_in(&ffi, DEVICE);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));

        let saving = save_physical_backup(&ffi, phase, restoration_id);
        device_says(&ffi, DEVICE, saved_message(phase));
        assert!(join_in_time(saving));

        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        assert!(matches!(
            ui_stack
                .get_mut::<EnterPhysicalBackup>()
                .unwrap()
                .is_complete(),
            Some(frostsnap_coordinator::Completion::Success)
        ));
        assert!(!ui_stack.clean_finished());
        assert!(ui_stack.get_mut::<EnterPhysicalBackup>().is_none());
    }

    /// As for a save: the consolidation's own waiter takes the device's confirmation, so the
    /// coordinator ends the entry.
    #[test]
    fn a_confirmed_consolidation_ends_the_backup_entry() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        let access_structure_ref = restore_from_physical_backups(&ffi, &key);
        plug_in(&ffi, DEVICE);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 3));

        let consolidating = consolidate_physical_backup(&ffi, access_structure_ref, phase);
        device_says(
            &ffi,
            DEVICE,
            consolidated_message(access_structure_ref, phase),
        );
        assert!(join_in_time(consolidating).unwrap());

        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        assert!(!ui_stack.clean_finished());
        assert!(ui_stack.get_mut::<EnterPhysicalBackup>().is_none());
    }

    /// Each device with a name, as keygen takes them.
    fn named(devices: &[DeviceId]) -> Vec<api::keygen::DeviceNameCommit> {
        devices
            .iter()
            .enumerate()
            .map(|(i, &id)| api::keygen::DeviceNameCommit {
                id,
                name: format!("Device {i}"),
            })
            .collect()
    }

    /// Declining a keygen ends only that keygen. `cancel_protocol` would also end every other
    /// protocol, here a backup entry on another device, and cancel every device.
    #[test]
    fn cancelling_a_keygen_leaves_other_protocols_alone() {
        let ffi = ffi_coordinator();
        let participants = [(); 2].map(|_| DeviceId::new(Point::random(&mut rand::thread_rng())));
        for id in participants {
            let mut device_list = ffi.device_list.lock().unwrap();
            device_list.consume_manager_event(DeviceChange::Connected {
                id,
                firmware_digest: frostsnap_coordinator::frostsnap_comms::Sha256Digest([0; 32]),
                latest_firmware_digest: None,
            });
            device_list.consume_manager_event(DeviceChange::NeedsName { id });
        }
        ffi.generate_new_key(named(&participants), 2, "w".into(), KeyPurpose::Test, ())
            .unwrap();
        let elsewhere = DeviceId([4; 33]);
        ffi.tell_device_to_enter_physical_backup(elsewhere, "Charlie", ())
            .unwrap();
        let keygen_id = ffi
            .ui_stack
            .lock()
            .unwrap()
            .get_mut::<frostsnap_coordinator::keygen::KeyGen>()
            .expect("keygen started")
            .keygen_id();

        assert!(ffi.cancel_keygen(keygen_id));
        assert!(!ffi.cancel_keygen(keygen_id), "nothing left to cancel");

        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        assert!(!ui_stack.clean_finished(), "no Cancel to every device");
        assert!(ui_stack
            .get_mut::<frostsnap_coordinator::keygen::KeyGen>()
            .is_none());
        assert!(ui_stack.get_mut::<EnterPhysicalBackup>().is_some());
    }

    /// A keygen that aborted while the final check was open, here because a device was
    /// unplugged, is gone from the stack but still pending in the coordinator. Cancelling it
    /// clears it there and says so, so the app shows the devices their names again.
    #[test]
    fn cancelling_an_aborted_keygen_clears_it_from_the_coordinator() {
        let ffi = ffi_coordinator();
        let participants = [(); 2].map(|_| DeviceId::new(Point::random(&mut rand::thread_rng())));
        for id in participants {
            let mut device_list = ffi.device_list.lock().unwrap();
            device_list.consume_manager_event(DeviceChange::Connected {
                id,
                firmware_digest: frostsnap_coordinator::frostsnap_comms::Sha256Digest([0; 32]),
                latest_firmware_digest: None,
            });
            device_list.consume_manager_event(DeviceChange::NeedsName { id });
        }
        ffi.generate_new_key(named(&participants), 2, "w".into(), KeyPurpose::Test, ())
            .unwrap();
        let keygen_id = {
            let mut ui_stack = ffi.ui_stack.lock().unwrap();
            let keygen_id = ui_stack
                .get_mut::<frostsnap_coordinator::keygen::KeyGen>()
                .expect("keygen started")
                .keygen_id();
            // As the worker unplugs a participant.
            ui_stack.disconnected(participants[0]);
            let _ = ui_stack.clean_finished();
            assert!(ui_stack
                .get_mut::<frostsnap_coordinator::keygen::KeyGen>()
                .is_none());
            keygen_id
        };

        assert!(ffi.cancel_keygen(keygen_id));
        assert!(!ffi.cancel_keygen(keygen_id), "nothing left to cancel");
    }

    /// The worker hands device messages to the UI protocols while it holds `ui_stack`, so a
    /// protocol's sink must never wait for `coordinator`. `cancel_protocol` holds `coordinator`
    /// while it waits for `ui_stack`, so the two would deadlock.
    #[test]
    fn a_saved_physical_backup_reaches_its_sink_without_coordinator() {
        let ffi = ffi_coordinator();
        let key_states = KeyStates::default();
        ffi.sub_key_events(key_states.clone());
        let device_id = DeviceId([2; 33]);
        ffi.tell_device_to_enter_physical_backup(device_id, "d", ())
            .unwrap();

        // Hold `coordinator` as `cancel_protocol` does, and deliver the save as the worker does.
        let coordinator = ffi.coordinator.lock().unwrap();
        let worker = std::thread::spawn({
            let ffi = ffi.clone();
            move || {
                ffi.ui_stack.lock().unwrap().process_to_user_message(
                    CoordinatorToUserMessage::Restoration(ToUserRestoration::PhysicalBackupSaved {
                        device_id,
                        restoration_id: RestorationId([4; 16]),
                        share_index: frostsnap_core::schnorr_fun::fun::s!(1).public(),
                    }),
                )
            }
        });
        let delivered = wait_for(|| worker.is_finished());
        drop(coordinator);
        worker.join().unwrap();
        assert!(
            delivered,
            "the sink waited for coordinator while holding ui_stack"
        );

        // The recovering key's new state still goes out once `coordinator` is free.
        assert!(wait_for(|| key_states.0.lock().unwrap().len() == 2));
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

    const DEVICE: DeviceId = DeviceId([2; 33]);

    /// Plugs in a blank device, as one about to have a backup entered on it.
    fn plug_in(ffi: &FfiCoordinator, id: DeviceId) {
        let mut device_list = ffi.device_list.lock().unwrap();
        device_list.consume_manager_event(DeviceChange::Connected {
            id,
            firmware_digest: Sha256Digest([0; 32]),
            latest_firmware_digest: None,
        });
        device_list.consume_manager_event(DeviceChange::NeedsName { id });
    }

    /// As the worker unplugs a device: the device list and the UI protocols both learn of it under
    /// one `ui_stack` lock, then the protocols are polled.
    fn unplug(ffi: &FfiCoordinator, id: DeviceId) {
        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        ffi.device_list
            .lock()
            .unwrap()
            .consume_manager_event(DeviceChange::Disconnected { id });
        ui_stack.disconnected(id);
        end_worker_poll(&mut ui_stack);
    }

    /// As the worker hands a message for the user to the UI protocols.
    fn tell_user(ffi: &FfiCoordinator, message: CoordinatorToUserMessage) {
        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        ui_stack.process_to_user_message(message);
        end_worker_poll(&mut ui_stack);
    }

    fn end_worker_poll(ui_stack: &mut UiStack) {
        ui_stack.poll();
        let _ = ui_stack.clean_finished();
    }

    fn spawn_call<T: Send + 'static>(
        ffi: &Arc<FfiCoordinator>,
        call: impl FnOnce(&FfiCoordinator) -> T + Send + 'static,
    ) -> std::thread::JoinHandle<T> {
        let ffi = ffi.clone();
        std::thread::spawn(move || call(&ffi))
    }

    fn join_in_time<T>(call: std::thread::JoinHandle<T>) -> T {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !call.is_finished() {
            assert!(Instant::now() < deadline, "still waiting for the device");
            std::thread::sleep(Duration::from_millis(10));
        }
        call.join().unwrap()
    }

    /// A request that, as it is sent, has `device` answer from a thread of its own, like a device
    /// answering at once. The answer reaches the UI protocols, as the worker's would, once the
    /// caller lets go of `ui_stack`. The request must go out while the caller holds `ui_stack`,
    /// the hold in which the waiter goes up, or the answer could come before anything listens.
    fn request_answered_by(
        ffi: &Arc<FfiCoordinator>,
        device: impl FnOnce() + Send + 'static,
    ) -> impl IntoIterator<Item = CoordinatorSend> + Send + 'static {
        let ffi = ffi.clone();
        let mut device = Some(device);
        std::iter::from_fn(move || {
            if let Some(device) = device.take() {
                assert!(
                    ffi.ui_stack.try_lock().is_err(),
                    "the request went out without ui_stack held"
                );
                std::thread::spawn(device);
            }
            None
        })
    }

    fn saved(device_id: DeviceId) -> CoordinatorToUserMessage {
        CoordinatorToUserMessage::Restoration(ToUserRestoration::PhysicalBackupSaved {
            device_id,
            restoration_id: RestorationId([4; 16]),
            share_index: ShareIndex::try_from(1u32).unwrap(),
        })
    }

    fn is_saved(message: CoordinatorToUserMessage) -> bool {
        matches!(
            message,
            CoordinatorToUserMessage::Restoration(ToUserRestoration::PhysicalBackupSaved { .. })
        )
    }

    #[test]
    fn a_confirmation_sent_straight_back_is_not_missed() {
        let ffi = ffi_coordinator();
        plug_in(&ffi, DEVICE);
        let request = request_answered_by(&ffi, {
            let ffi = ffi.clone();
            move || tell_user(&ffi, saved(DEVICE))
        });

        let confirmed = join_in_time(spawn_call(&ffi, move |ffi| {
            ffi.send_and_wait_for_confirmation(DEVICE, request, is_saved)
        }));

        assert!(confirmed);
    }

    #[test]
    fn a_disconnect_as_the_request_goes_out_is_not_missed() {
        let ffi = ffi_coordinator();
        plug_in(&ffi, DEVICE);
        let request = request_answered_by(&ffi, {
            let ffi = ffi.clone();
            move || unplug(&ffi, DEVICE)
        });

        let confirmed = join_in_time(spawn_call(&ffi, move |ffi| {
            ffi.send_and_wait_for_confirmation(DEVICE, request, is_saved)
        }));

        assert!(!confirmed);
    }

    #[test]
    fn a_device_already_gone_is_not_waited_for() {
        let ffi = ffi_coordinator();
        plug_in(&ffi, DEVICE);
        unplug(&ffi, DEVICE);

        let confirmed = join_in_time(spawn_call(&ffi, |ffi| {
            ffi.send_and_wait_for_confirmation(DEVICE, [], is_saved)
        }));

        assert!(!confirmed);
    }

    const WALLET_KEY: SymmetricKey = SymmetricKey([3; 32]);

    /// As the worker handles a message from a device: the core coordinator takes it, then the UI
    /// protocols get what it has for the user.
    fn device_says(ffi: &FfiCoordinator, from: DeviceId, message: DeviceToCoordinatorMessage) {
        let sends = {
            let mut coordinator = ffi.coordinator.lock().unwrap();
            let mut db = ffi.db.lock().unwrap();
            coordinator
                .staged_mutate(&mut *db, |coordinator| {
                    Ok(coordinator.recv_device_message(from, message).unwrap())
                })
                .unwrap()
        };
        for send in sends {
            if let CoordinatorSend::ToUser(message) = send {
                tell_user(ffi, message);
            }
        }
    }

    fn waiting_for_a_device(ffi: &FfiCoordinator) -> bool {
        format!("{:?}", *ffi.ui_stack.lock().unwrap()).contains("WaitForToUserMessage")
    }

    /// Waits until `call` is listening for its device, so the one event the test sends reaches it.
    fn spawn_waiting_call<T: Send + 'static>(
        ffi: &Arc<FfiCoordinator>,
        call: impl FnOnce(&FfiCoordinator) -> T + Send + 'static,
    ) -> std::thread::JoinHandle<T> {
        let call = spawn_call(ffi, call);
        let deadline = Instant::now() + Duration::from_secs(10);
        while !waiting_for_a_device(ffi) {
            assert!(
                !call.is_finished(),
                "returned without waiting for the device"
            );
            assert!(Instant::now() < deadline, "never started waiting");
            std::thread::sleep(Duration::from_millis(1));
        }
        call
    }

    impl KeyStates {
        fn latest_restoration(&self, restoration_id: RestorationId) -> RestorationState {
            let states = self.0.lock().unwrap();
            let latest = states.last().expect("no key state was sent");
            latest
                .restoring
                .iter()
                .find(|restoring| restoring.restoration_id == restoration_id)
                .cloned()
                .expect("restoration missing from the key state")
        }
    }

    fn physical_backup(from: DeviceId, share_image: ShareImage) -> PhysicalBackupPhase {
        PhysicalBackupPhase {
            backup: message::EnteredPhysicalBackup {
                enter_physical_id: frostsnap_core::EnterPhysicalId::new(&mut rand::thread_rng()),
                share_image,
            },
            from,
        }
    }

    /// Has `from` enter a backup of `share_image`, as the restoration flow does before it saves or
    /// consolidates the phase this returns. Without the entry, neither would go out.
    fn entered_backup(
        ffi: &FfiCoordinator,
        from: DeviceId,
        share_image: ShareImage,
    ) -> PhysicalBackupPhase {
        ffi.tell_device_to_enter_physical_backup(from, "d", ())
            .unwrap();
        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        let entry = ui_stack.get_mut::<EnterPhysicalBackup>().unwrap();
        let phase = PhysicalBackupPhase {
            backup: message::EnteredPhysicalBackup {
                enter_physical_id: entry.enter_physical_id(),
                share_image,
            },
            from,
        };
        ui_stack.process_to_user_message(CoordinatorToUserMessage::Restoration(
            ToUserRestoration::PhysicalBackupEntered(Box::new(phase)),
        ));
        phase
    }

    /// A 2-of-n key with the fingerprint restorations look for, so its backups restore it.
    fn backed_up_key(ffi: &FfiCoordinator) -> SharedKey {
        let mut rng = rand::thread_rng();
        let mut key =
            SharedKey::from_non_zero_poly(Point::random(&mut rng), [Point::random(&mut rng)]);
        let fingerprint = ffi.inner().keygen_fingerprint;
        key.grind_fingerprint::<frostsnap_core::sha2::Sha256>(fingerprint);
        key
    }

    fn share_image(key: &SharedKey, index: u32) -> ShareImage {
        key.share_image(ShareIndex::try_from(index).unwrap())
    }

    fn start_restoring(ffi: &FfiCoordinator) -> RestorationId {
        ffi.start_restoring_wallet("w".into(), Some(2), KeyPurpose::Test)
            .unwrap()
    }

    fn save_physical_backup(
        ffi: &Arc<FfiCoordinator>,
        phase: PhysicalBackupPhase,
        restoration_id: RestorationId,
    ) -> std::thread::JoinHandle<bool> {
        spawn_waiting_call(ffi, move |ffi| {
            ffi.tell_device_to_save_physical_backup(phase, restoration_id, "d".into())
                .expect("the backup's entry ended")
        })
    }

    fn saved_message(phase: PhysicalBackupPhase) -> DeviceToCoordinatorMessage {
        DeviceToCoordinatorMessage::Restoration(DeviceRestoration::PhysicalSaved(
            phase.backup.share_image,
        ))
    }

    /// A save `device` reported unconfirmed: it went before confirming.
    fn unconfirmed_save(
        ffi: &Arc<FfiCoordinator>,
        phase: PhysicalBackupPhase,
        restoration_id: RestorationId,
    ) {
        plug_in(ffi, phase.from);
        let saving = save_physical_backup(ffi, phase, restoration_id);
        unplug(ffi, phase.from);
        assert!(
            !join_in_time(saving),
            "reported a save the device never confirmed"
        );
    }

    #[test]
    fn save_physical_backup_is_confirmed_by_the_device() {
        let ffi = ffi_coordinator();
        let key_states = KeyStates::default();
        ffi.sub_key_events(key_states.clone());
        let key = backed_up_key(&ffi);
        let restoration_id = start_restoring(&ffi);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));
        plug_in(&ffi, DEVICE);

        let saving = save_physical_backup(&ffi, phase, restoration_id);
        device_says(&ffi, DEVICE, saved_message(phase));

        assert!(join_in_time(saving));
        assert!(key_states
            .latest_restoration(restoration_id)
            .access_structure
            .has_got_share(DEVICE, phase.backup.share_image));
    }

    /// The device may have saved the backup before it went, but nothing confirmed it, so the
    /// app must not say it was saved (#661).
    #[test]
    fn save_physical_backup_fails_if_device_disconnects_before_confirming() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        let restoration_id = start_restoring(&ffi);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));

        unconfirmed_save(&ffi, phase, restoration_id);

        let restoration = ffi.get_restoration_state(restoration_id).unwrap();
        assert!(!restoration
            .access_structure
            .has_got_share(DEVICE, phase.backup.share_image));
    }

    /// A device the save never reached is still blank, so the backup is entered on it again.
    #[test]
    fn after_an_unconfirmed_save_the_backup_can_be_entered_on_that_device_again() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        let restoration_id = start_restoring(&ffi);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));
        unconfirmed_save(&ffi, phase, restoration_id);

        let again = entered_backup(&ffi, DEVICE, phase.backup.share_image);
        let check = ffi
            .inner()
            .check_physical_backup_compatible_with_restoration(restoration_id, again, WALLET_KEY);
        assert!(check.is_ok(), "{check:?}");
        plug_in(&ffi, DEVICE);
        let saving = save_physical_backup(&ffi, again, restoration_id);
        device_says(&ffi, DEVICE, saved_message(again));
        assert!(join_in_time(saving));
    }

    /// A device that saved the backup before it went comes back holding the share, and joins the
    /// restoration with it, updating the key state like a confirmed save would.
    #[test]
    fn after_an_unconfirmed_save_a_device_that_did_save_joins_the_restoration() {
        let ffi = ffi_coordinator();
        let key_states = KeyStates::default();
        ffi.sub_key_events(key_states.clone());
        let key = backed_up_key(&ffi);
        let restoration_id = start_restoring(&ffi);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));
        unconfirmed_save(&ffi, phase, restoration_id);

        let held = held_after_save(phase);
        let check = ffi.inner().check_recover_share_compatible_with_restoration(
            restoration_id,
            &held,
            WALLET_KEY,
        );
        assert!(check.is_ok(), "{check:?}");
        ffi.continue_restoring_wallet_from_device_share(restoration_id, &held, WALLET_KEY)
            .unwrap();

        assert!(key_states
            .latest_restoration(restoration_id)
            .access_structure
            .has_got_share(DEVICE, phase.backup.share_image));
    }

    fn held_after_save(phase: PhysicalBackupPhase) -> RecoverShare {
        RecoverShare {
            held_by: phase.from,
            held_share: HeldShare2 {
                access_structure_ref: None,
                share_image: phase.backup.share_image,
                threshold: Some(2),
                key_name: Some("w".into()),
                purpose: Some(KeyPurpose::Test),
                needs_consolidation: true,
            },
        }
    }

    fn kept_for(ffi: &FfiCoordinator, share_image: ShareImage) -> Option<KeyLocationState> {
        ffi.inner()
            .find_share(share_image, None, WALLET_KEY)
            .map(|location| location.key_state)
    }

    /// Closing the warning instead of trying again leaves the share's device unexplained. A new
    /// restoration mustn't take the share, or the wallet's backups end up split between two
    /// restorations (#661 review).
    #[test]
    fn after_an_unconfirmed_save_no_other_restoration_can_take_the_share() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        let first = start_restoring(&ffi);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));
        unconfirmed_save(&ffi, phase, first);
        let second = start_restoring(&ffi);

        // What starting a restoration from the device's share is refused on.
        assert_eq!(
            kept_for(&ffi, phase.backup.share_image),
            Some(KeyLocationState::Restoring {
                restoration_id: first
            })
        );
        let elsewhere = physical_backup(DeviceId([5; 33]), phase.backup.share_image);
        let check = ffi
            .inner()
            .check_physical_backup_compatible_with_restoration(second, elsewhere, WALLET_KEY);
        assert!(check.is_err(), "{check:?}");
        ffi.continue_restoring_wallet_from_device_share(first, &held_after_save(phase), WALLET_KEY)
            .unwrap();
    }

    /// The call stops waiting only once it runs again after the device went, so a confirmation
    /// the worker takes in between still puts the share in the restoration, though the app has
    /// said it wasn't confirmed. The key state shows it, trying again finds the share already
    /// there, and nowhere else can take it.
    #[test]
    fn a_confirmation_taken_before_the_call_stops_waiting_still_counts() {
        let ffi = ffi_coordinator();
        let key_states = KeyStates::default();
        ffi.sub_key_events(key_states.clone());
        let key = backed_up_key(&ffi);
        let first = start_restoring(&ffi);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));
        plug_in(&ffi, DEVICE);
        let saving = save_physical_backup(&ffi, phase, first);
        {
            let mut coordinator = ffi.coordinator.lock().unwrap();
            unplug(&ffi, DEVICE);
            // The call is now waiting for `coordinator` to stop waiting for the save.
            coordinator
                .MUTATE_NO_PERSIST()
                .recv_device_message(DEVICE, saved_message(phase))
                .unwrap();
        }
        assert!(!join_in_time(saving));

        assert!(key_states
            .latest_restoration(first)
            .access_structure
            .has_got_share(DEVICE, phase.backup.share_image));
        let second = start_restoring(&ffi);
        let elsewhere = physical_backup(DeviceId([5; 33]), phase.backup.share_image);
        let check = ffi
            .inner()
            .check_physical_backup_compatible_with_restoration(second, elsewhere, WALLET_KEY);
        assert!(check.is_err(), "{check:?}");
    }

    /// As for a save: a consolidation the worker takes before the call stops waiting still adds
    /// the share to the wallet, and the key state shows it.
    #[test]
    fn a_consolidation_taken_before_the_call_stops_waiting_still_counts() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        let access_structure_ref = restore_from_physical_backups(&ffi, &key);
        let key_states = KeyStates::default();
        ffi.sub_key_events(key_states.clone());
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 3));
        plug_in(&ffi, DEVICE);
        let consolidating = consolidate_physical_backup(&ffi, access_structure_ref, phase);
        {
            let mut coordinator = ffi.coordinator.lock().unwrap();
            unplug(&ffi, DEVICE);
            coordinator
                .MUTATE_NO_PERSIST()
                .recv_device_message(DEVICE, consolidated_message(access_structure_ref, phase))
                .unwrap();
        }
        assert!(!join_in_time(consolidating).unwrap());

        let states = key_states.0.lock().unwrap();
        let latest = states.last().unwrap();
        assert!(latest.keys.iter().any(|key| key
            .0
            .access_structures()
            .any(|access_structure| access_structure.contains_device(DEVICE))));
    }

    #[test]
    fn cancelling_the_restoration_frees_a_share_it_kept() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        let first = start_restoring(&ffi);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));
        unconfirmed_save(&ffi, phase, first);

        ffi.cancel_restoration(first).unwrap();

        assert_eq!(kept_for(&ffi, phase.backup.share_image), None);
    }

    /// Nothing is sent for a restoration the coordinator doesn't have, so the save is refused
    /// rather than left unconfirmed, where the app would offer to try the restoration again.
    #[test]
    fn a_save_to_a_missing_restoration_is_refused() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        plug_in(&ffi, DEVICE);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));

        let saving = spawn_call(&ffi, move |ffi| {
            ffi.tell_device_to_save_physical_backup(phase, RestorationId([9; 16]), "d".into())
        });

        assert!(join_in_time(saving).is_err());
    }

    #[test]
    fn after_an_unconfirmed_save_another_device_can_take_the_backup() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        let restoration_id = start_restoring(&ffi);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));
        unconfirmed_save(&ffi, phase, restoration_id);

        let replacement = entered_backup(&ffi, DeviceId([5; 33]), phase.backup.share_image);
        let check = ffi
            .inner()
            .check_physical_backup_compatible_with_restoration(
                restoration_id,
                replacement,
                WALLET_KEY,
            );
        assert!(check.is_ok(), "{check:?}");
        plug_in(&ffi, replacement.from);
        let saving = save_physical_backup(&ffi, replacement, restoration_id);
        device_says(&ffi, replacement.from, saved_message(replacement));
        assert!(join_in_time(saving));
    }

    /// Restores `key` from two physical backups, so a third can be consolidated into it.
    fn restore_from_physical_backups(
        ffi: &Arc<FfiCoordinator>,
        key: &SharedKey,
    ) -> AccessStructureRef {
        let restoration_id = start_restoring(ffi);
        for index in [1, 2] {
            let phase = entered_backup(
                ffi,
                DeviceId([10 + index as u8; 33]),
                share_image(key, index),
            );
            plug_in(ffi, phase.from);
            let saving = save_physical_backup(ffi, phase, restoration_id);
            device_says(ffi, phase.from, saved_message(phase));
            assert!(join_in_time(saving));
            unplug(ffi, phase.from);
        }
        ffi.finish_restoring(restoration_id, WALLET_KEY).unwrap()
    }

    fn consolidate_physical_backup(
        ffi: &Arc<FfiCoordinator>,
        access_structure_ref: AccessStructureRef,
        phase: PhysicalBackupPhase,
    ) -> std::thread::JoinHandle<Result<bool>> {
        spawn_waiting_call(ffi, move |ffi| {
            ffi.tell_device_to_consolidate_physical_backup(
                access_structure_ref,
                phase,
                WALLET_KEY,
                "d".into(),
            )
        })
    }

    fn consolidated_message(
        access_structure_ref: AccessStructureRef,
        phase: PhysicalBackupPhase,
    ) -> DeviceToCoordinatorMessage {
        DeviceToCoordinatorMessage::Restoration(DeviceRestoration::FinishedConsolidation {
            access_structure_ref,
            share_index: phase.backup.share_image.index,
        })
    }

    #[test]
    fn consolidate_physical_backup_is_confirmed_by_the_device() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        let access_structure_ref = restore_from_physical_backups(&ffi, &key);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 3));
        plug_in(&ffi, DEVICE);

        let consolidating = consolidate_physical_backup(&ffi, access_structure_ref, phase);
        device_says(
            &ffi,
            DEVICE,
            consolidated_message(access_structure_ref, phase),
        );

        assert!(join_in_time(consolidating).unwrap());
        assert!(ffi.inner().knows_about_share(
            DEVICE,
            access_structure_ref,
            phase.backup.share_image.index
        ));
    }

    #[test]
    fn consolidate_physical_backup_fails_if_device_disconnects_before_confirming() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        let access_structure_ref = restore_from_physical_backups(&ffi, &key);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 3));
        plug_in(&ffi, DEVICE);

        let consolidating = consolidate_physical_backup(&ffi, access_structure_ref, phase);
        unplug(&ffi, DEVICE);

        assert!(
            !join_in_time(consolidating).unwrap(),
            "reported a consolidation the device never confirmed"
        );
        let late = consolidated_message(access_structure_ref, phase);
        assert!(ffi
            .inner()
            .MUTATE_NO_PERSIST()
            .recv_device_message(DEVICE, late)
            .is_err());
    }

    /// A device that consolidated the backup before it went comes back holding the share, and
    /// can be added to the wallet with it.
    #[test]
    fn after_an_unconfirmed_consolidation_a_device_that_did_it_can_be_added() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        let access_structure_ref = restore_from_physical_backups(&ffi, &key);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 3));
        plug_in(&ffi, DEVICE);
        let consolidating = consolidate_physical_backup(&ffi, access_structure_ref, phase);
        unplug(&ffi, DEVICE);
        assert!(!join_in_time(consolidating).unwrap());

        let held = RecoverShare {
            held_by: DEVICE,
            held_share: HeldShare2 {
                access_structure_ref: Some(access_structure_ref),
                share_image: phase.backup.share_image,
                threshold: Some(2),
                key_name: Some("w".into()),
                purpose: Some(KeyPurpose::Test),
                needs_consolidation: false,
            },
        };
        ffi.recover_share(access_structure_ref, &held, WALLET_KEY)
            .unwrap();

        assert!(ffi.inner().knows_about_share(
            DEVICE,
            access_structure_ref,
            phase.backup.share_image.index
        ));
    }

    /// A refusal that comes after the entry check, here for a restoration that's gone, ends the
    /// entry itself. The flow that started the entry may be gone by the time the refusal lands.
    #[test]
    fn a_save_refused_after_the_entry_check_ends_the_entry() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        plug_in(&ffi, DEVICE);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));

        let saved =
            ffi.tell_device_to_save_physical_backup(phase, RestorationId([9; 16]), "d".into());

        assert!(saved.is_err());
        assert!(
            !ffi.leave_physical_backup_entry(DEVICE),
            "the entry was still going"
        );
    }

    /// As for a save: a consolidation the core refuses, here for a wallet it doesn't have, ends
    /// the entry.
    #[test]
    fn a_consolidation_refused_after_the_entry_check_ends_the_entry() {
        let ffi = ffi_coordinator();
        let key = backed_up_key(&ffi);
        plug_in(&ffi, DEVICE);
        let phase = entered_backup(&ffi, DEVICE, share_image(&key, 1));

        let consolidated = ffi.tell_device_to_consolidate_physical_backup(
            AccessStructureRef {
                key_id: KeyId([1; 32]),
                access_structure_id: frostsnap_core::AccessStructureId([2; 32]),
            },
            phase,
            WALLET_KEY,
            "d".into(),
        );

        assert!(consolidated.is_err());
        assert!(
            !ffi.leave_physical_backup_entry(DEVICE),
            "the entry was still going"
        );
    }

    /// A left entry stays on the stack until the worker's next poll, and the check before a save
    /// must look past it to the entry that holds the backup.
    #[test]
    fn a_left_entry_on_top_doesnt_hide_the_entry_that_holds_the_backup() {
        use frostsnap_core::schnorr_fun::{
            frost::ShareImage,
            fun::{marker::*, Scalar},
        };
        let ffi = ffi_coordinator();
        let saving_device = DeviceId::new(Point::random(&mut rand::thread_rng()));
        ffi.tell_device_to_enter_physical_backup(saving_device, "Bravo", ())
            .unwrap();
        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        let phase = PhysicalBackupPhase {
            backup: message::EnteredPhysicalBackup {
                enter_physical_id: ui_stack
                    .get_mut::<EnterPhysicalBackup>()
                    .unwrap()
                    .enter_physical_id(),
                share_image: ShareImage {
                    index: Scalar::<Secret, NonZero>::one().public(),
                    image: Point::random(&mut rand::thread_rng()).mark_zero(),
                },
            },
            from: saving_device,
        };
        ui_stack.process_to_user_message(CoordinatorToUserMessage::Restoration(
            ToUserRestoration::PhysicalBackupEntered(Box::new(phase)),
        ));
        drop(ui_stack);

        let left_device = DeviceId([2; 33]);
        ffi.tell_device_to_enter_physical_backup(left_device, "Alpha", ())
            .unwrap();
        assert!(ffi.leave_physical_backup_entry(left_device));

        assert!(backup_still_entered(&mut ffi.ui_stack.lock().unwrap(), &phase).is_ok());
    }

    /// Leaving an entry before the save ends it, so a later unplug of its device finds nothing
    /// to abort, and it leaves every other protocol alone.
    #[test]
    fn leaving_a_backup_entry_ends_only_that_entry() {
        let ffi = ffi_coordinator();
        let left_device = DeviceId([2; 33]);
        let other_device = DeviceId([3; 33]);
        ffi.tell_device_to_enter_physical_backup(left_device, "Alpha", ())
            .unwrap();
        ffi.tell_device_to_enter_physical_backup(other_device, "Bravo", ())
            .unwrap();

        assert!(ffi.leave_physical_backup_entry(left_device));
        assert!(!ffi.leave_physical_backup_entry(left_device));

        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        assert!(!ui_stack.clean_finished(), "no Cancel to every device");
        assert!(ui_stack
            .find_mut(|entry: &EnterPhysicalBackup| entry.device_id() == left_device)
            .is_none());
        assert!(ui_stack
            .find_mut(|entry: &EnterPhysicalBackup| entry.device_id() == other_device)
            .is_some());
    }

    /// A Rust error from a stream call never reaches the Dart stream, so a name the device can't
    /// take comes back as an abort, which the restoration flow already handles.
    #[test]
    fn enter_physical_backup_reports_an_invalid_name_as_an_abort() {
        #[derive(Clone, Default)]
        struct Collect(Arc<Mutex<Vec<EnterPhysicalBackupState>>>);
        impl Sink<EnterPhysicalBackupState> for Collect {
            fn send(&self, state: EnterPhysicalBackupState) {
                self.0.lock().unwrap().push(state);
            }
        }

        let ffi = ffi_coordinator();
        let states = Collect::default();
        let too_long =
            "x".repeat(frostsnap_coordinator::frostsnap_comms::DEVICE_NAME_MAX_LENGTH + 1);
        ffi.tell_device_to_enter_physical_backup(DeviceId([1; 33]), &too_long, states.clone())
            .unwrap();

        let states = states.0.lock().unwrap();
        assert_eq!(states.len(), 1);
        assert!(states[0].abort.is_some());
        assert!(ffi
            .ui_stack
            .lock()
            .unwrap()
            .get_mut::<EnterPhysicalBackup>()
            .is_none());
    }
}
