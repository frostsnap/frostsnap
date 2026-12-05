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
use frostsnap_coordinator::nonce_replenish::NonceReplenishState;
use frostsnap_coordinator::persist::{Persist, Persisted, TakeStaged};
use frostsnap_coordinator::remote_keygen::RemoteKeyGen;
use frostsnap_coordinator::signing::SigningState;
use frostsnap_coordinator::verify_address::{VerifyAddressProtocol, VerifyAddressProtocolState};
use frostsnap_coordinator::wait_for_single_device::{
    WaitForSingleDevice, WaitForSingleDeviceState,
};
use frostsnap_coordinator::{
    AppMessageBody, DeviceChange, DeviceMode, FirmwareVersion, Sink, UiProtocol, UiStack,
    UsbSender, UsbSerialManager, ValidatedFirmwareBin, WaitForToUserMessage,
};
use frostsnap_core::coordinator::remote_keygen::RemoteKeygenPayload;
use frostsnap_core::coordinator::restoration::{
    PhysicalBackupPhase, RecoverShare, RestorationState, ToUserRestoration,
};
use frostsnap_core::coordinator::{
    BeginKeygen, BroadcastPayload, CoordAccessStructure, CoordFrostKey, CoordinatorSend,
    CoordinatorToUserMessage, FrostCoordinator, NonceReplenishRequest, SendFinalizeKeygen,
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
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::{event, Level};
const N_NONCE_STREAMS: usize = 4;

/// Outbound routing slot for the active remote keygen ceremony so `CoordinatorSend::Broadcast`
/// outputs from the sync USB loop reach the async Nostr keygen task.
pub(crate) struct RemoteBroadcastRegistration {
    pub keygen_id: KeygenId,
    pub tx: mpsc::UnboundedSender<(DeviceId, RemoteKeygenPayload)>,
    pub cancel: CancellationToken,
}

/// What a step in progress shows when the coordinator couldn't save its changes.
const SAVE_FAILED_MESSAGE: &str = "Saving failed, so this step stopped. Start it again.";

/// Reorders core output so every remote broadcast comes before the rest, which keep their order.
/// Local sessions produce no broadcasts, so their output is unchanged.
pub(crate) fn broadcasts_first(
    sends: impl IntoIterator<Item = CoordinatorSend>,
) -> VecDeque<CoordinatorSend> {
    let (broadcasts, rest): (VecDeque<_>, VecDeque<_>) = sends
        .into_iter()
        .partition(|send| matches!(send, CoordinatorSend::Broadcast { .. }));
    broadcasts.into_iter().chain(rest).collect()
}

/// Lock order: when holding more than one of these at once, take them in this order:
///
/// `coordinator` → `db` → `ui_stack` → `device_list`
///
/// The worker thread in [`FfiCoordinator::start`] holds them in that order on every
/// poll, so taking them in any other order from an API call can deadlock it (#652).
/// `backup_state` goes before `db` and is never taken while holding `coordinator`.
/// `key_event_stream` goes after `coordinator` (and `db` if held), as in `emit_key_state` (#660).
/// `active_remote_broadcast` goes after `ui_stack`, as in the USB loop.
#[derive(Clone)]
pub struct FfiCoordinator {
    usb_manager: Arc<Mutex<Option<UsbSerialManager>>>,
    key_event_stream: Arc<Mutex<Option<Box<dyn Sink<KeyState>>>>>,
    signing_session_signals: Arc<Mutex<HashMap<KeyId, Signal>>>,
    thread_handle: Arc<Mutex<Option<JoinHandle<()>>>>,
    pub(crate) ui_stack: Arc<Mutex<UiStack>>,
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
    pub(crate) active_remote_broadcast: Arc<Mutex<Option<RemoteBroadcastRegistration>>>,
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

/// Why a firmware upgrade has to wait: a key generation or a signing session, local or
/// remote, is using the devices. An upgrade reboots every device, so it would break the
/// ceremony part way, and a remote ceremony carries on over Nostr without them. The app asks
/// before it starts an upgrade, and the worker asks again right before it flashes, since a
/// ceremony can start in between. Locks `ui_stack`, then `active_remote_broadcast`.
fn ceremony_blocking_upgrade(
    ui_stack: &Mutex<UiStack>,
    active_remote_broadcast: &Mutex<Option<RemoteBroadcastRegistration>>,
) -> Option<String> {
    let busy = {
        let mut ui_stack = ui_stack.lock().unwrap();
        ui_stack
            .get_mut::<frostsnap_coordinator::keygen::KeyGen>()
            .is_some()
            || ui_stack.get_mut::<RemoteKeyGen>().is_some()
            || ui_stack
                .get_mut::<frostsnap_coordinator::signing::SigningDispatcher>()
                .is_some()
            || active_remote_broadcast.lock().unwrap().is_some()
    };
    busy.then(|| {
        "A key generation or signing is using your devices. Finish or cancel the session before \
         you upgrade."
            .to_string()
    })
}

/// Names the type of `value`, such as a protocol built around a closure, so it can be found on
/// the UI stack later.
fn type_of<T>(_value: &T) -> std::marker::PhantomData<T> {
    std::marker::PhantomData
}

/// Cancels the protocol on the UI stack whose type [`type_of`] named.
fn cancel_protocol_of<T: UiProtocol>(
    ui_stack: &Mutex<UiStack>,
    _type: std::marker::PhantomData<T>,
) {
    if let Some(protocol) = ui_stack.lock().unwrap().get_mut::<T>() {
        protocol.cancel();
    }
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
        let mut coordinator = Persisted::<FrostCoordinator>::new(&mut db_, ())?;
        // No chat composer holds a send yet, so a draft proposal was left behind by an app that
        // stopped between building the send and sending its request. Its coins are free again.
        coordinator.staged_mutate(&mut db_, |coordinator| {
            coordinator.forget_draft_remote_proposals();
            Ok(())
        })?;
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

        let usb_manager = Arc::new(Mutex::new(Some(usb_manager)));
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
            active_remote_broadcast: Default::default(),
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
        let active_remote_broadcast = self.active_remote_broadcast.clone();

        let handle = std::thread::spawn(move || {
            loop {
                // to give time for the other threads to get a lock
                std::thread::sleep(Duration::from_millis(100));

                // check for firmware upgrade mode before locking anything else
                let mut firmware_upgrade_progress_loop = firmware_upgrade_progress.lock().unwrap();
                if let Some(firmware_upgrade_pogress) = &mut *firmware_upgrade_progress_loop {
                    // We're in a firmware upgrade.
                    // Do the firmware upgrade and then carry on as usual. A ceremony that started
                    // after the app asked for the upgrade wins: ending the progress short of done
                    // tells the app the upgrade failed, and no device reboots mid-ceremony.
                    if let Some(reason) =
                        ceremony_blocking_upgrade(&ui_stack, &active_remote_broadcast)
                    {
                        event!(Level::WARN, reason, "the upgrade waits for a ceremony");
                    } else {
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
                    *firmware_upgrade_progress_loop = None;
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
                                    // The next request goes out only once the check's state is
                                    // saved, so a device never answers a step the database lost.
                                    let result = g.mutate2(&mut *db, |check, update| {
                                        match check.recv(
                                            from,
                                            message,
                                            update,
                                            &mut rand::thread_rng(),
                                        ) {
                                            Ok(request) => Ok(request),
                                            Err(error) => {
                                                event!(
                                                    Level::WARN,
                                                    device = from.to_string(),
                                                    error = error.to_string(),
                                                    "ignoring a genuine check response that did not verify"
                                                );
                                                Ok(None)
                                            }
                                        }
                                    });
                                    match result {
                                        Ok(Some(request)) => {
                                            usb_sender.send(CoordinatorSendMessage::to(
                                                from,
                                                request.into(),
                                            ));
                                        }
                                        Ok(None) => {}
                                        Err(e) => {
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
                            // Replies go out only once the changes behind them are saved. A failed
                            // write rolls the coordinator back, and its replies would describe
                            // state the coordinator no longer has.
                            let result = coordinator.staged_mutate(&mut *db, |coordinator| {
                                let messages = coordinator
                                    .recv_device_message(app_message.from, core_message)
                                    .unwrap_or_else(|e| {
                                        event!(
                                            Level::ERROR,
                                            from = app_message.from.to_string(),
                                            "Failed to process message: {}",
                                            e
                                        );
                                        Vec::new()
                                    });
                                Ok(messages)
                            });

                            match result {
                                Ok(messages) => coordinator_outbox.extend(messages),
                                Err(e) => {
                                    event!(
                                        Level::ERROR,
                                        error = e.to_string(),
                                        "failed to persist changes from device message, so its replies were dropped"
                                    );
                                    // The coordinator went back to its saved state, so a keygen
                                    // or restoration in progress lost its place.
                                    if ui_stack.abort_all(SAVE_FAILED_MESSAGE) {
                                        usb_sender.send_cancel_all();
                                    }
                                }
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

                // Broadcasts go first. A remote keygen's ack reaches the UI as a `ToUser`, and the
                // user can confirm as soon as the UI hears of the last ack, so its broadcast must
                // already be queued for the session to publish before finalizing.
                let mut coordinator_outbox = broadcasts_first(coordinator_outbox);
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
                        CoordinatorSend::Broadcast {
                            channel,
                            from,
                            payload: BroadcastPayload::RemoteKeygen(payload),
                        } => {
                            if let Some(reg) = &*active_remote_broadcast.lock().unwrap() {
                                if reg.keygen_id == channel {
                                    let _ = reg.tx.send((from, payload));
                                } else {
                                    event!(
                                        Level::WARN,
                                        keygen_id = channel.to_string(),
                                        registered = reg.keygen_id.to_string(),
                                        "remote broadcast for non-active keygen, dropping"
                                    );
                                }
                            } else {
                                event!(
                                    Level::WARN,
                                    keygen_id = channel.to_string(),
                                    "remote broadcast with no active registration, dropping"
                                );
                            }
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

    fn ceremony_blocking_upgrade(&self) -> Option<String> {
        ceremony_blocking_upgrade(&self.ui_stack, &self.active_remote_broadcast)
    }

    pub fn begin_upgrade_firmware(
        &self,
        sink: impl Sink<FirmwareUpgradeConfirmState>,
    ) -> anyhow::Result<()> {
        if let Some(reason) = self.ceremony_blocking_upgrade() {
            sink.send(FirmwareUpgradeConfirmState {
                confirmations: vec![],
                devices: vec![],
                need_upgrade: vec![],
                abort: Some(reason),
                upgrade_ready_to_start: false,
            });
            return Ok(());
        }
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
        let remote_keygen_id = ui_stack.get_mut::<RemoteKeyGen>().map(|k| k.keygen_id());
        let send_cancel_to_all = ui_stack.cancel_all();
        if send_cancel_to_all {
            if let Some(keygen_id) = keygen_id {
                coordinator.MUTATE_NO_PERSIST().cancel_keygen(keygen_id);
            }
        }
        // A remote keygen's UI protocol going away isn't enough: its session task would keep
        // feeding relay messages into the core, which would keep prompting our devices.
        if let Some(remote_keygen_id) = remote_keygen_id {
            coordinator
                .MUTATE_NO_PERSIST()
                .cancel_remote_keygen(remote_keygen_id);
        }
        drop(ui_stack);
        drop(coordinator);
        if let Some(remote_keygen_id) = remote_keygen_id {
            self.cancel_remote_keygen_session(remote_keygen_id);
        }
        if send_cancel_to_all {
            self.usb_sender.send_cancel_all();
        }
    }

    /// Stops the session task of the remote keygen `keygen_id`, which releases its slot and
    /// cancels our devices when it exits.
    fn cancel_remote_keygen_session(&self, keygen_id: KeygenId) {
        let slot = self.active_remote_broadcast.lock().unwrap();
        if let Some(registration) = slot.as_ref().filter(|r| r.keygen_id == keygen_id) {
            registration.cancel.cancel();
        }
    }

    pub fn enter_firmware_upgrade_mode(&self, sink: impl Sink<f32>) -> Result<()> {
        // A ceremony that started after the devices confirmed the upgrade still wins. Dropping
        // the sink ends the progress short of done, which the app shows as a failed upgrade.
        if let Some(reason) = self.ceremony_blocking_upgrade() {
            event!(
                Level::WARN,
                reason,
                "refused to enter firmware upgrade mode"
            );
            return Ok(());
        }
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
            let participant_set: BTreeSet<DeviceId> = ui_stack
                .get_mut::<frostsnap_coordinator::keygen::KeyGen>()
                .ok_or(anyhow!("somehow UI was not in KeyGen state"))?
                .devices()
                .iter()
                .copied()
                .collect();

            let finalized = coordinator.staged_mutate(&mut db, |coordinator| {
                Ok(coordinator.finalize_keygen(
                    keygen_id,
                    symmetric_key,
                    &mut rand::thread_rng(),
                )?)
            });
            let finalized_keygen = match finalized {
                Ok(finalized_keygen) => finalized_keygen,
                Err(e) => {
                    // A failed write reloads the saved state, which has no keygen in progress,
                    // so the keygen on screen can't finish.
                    if !coordinator.has_pending_keygen(keygen_id)
                        && ui_stack.abort_all(SAVE_FAILED_MESSAGE)
                    {
                        self.usb_sender.send_cancel_all();
                    }
                    return Err(e);
                }
            };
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

            if let Some(keygen) = ui_stack.get_mut::<frostsnap_coordinator::keygen::KeyGen>() {
                keygen.keygen_finalized(access_structure_ref);
            }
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

    /// Has a device save the backup it was just given for a remote recovery lobby, and keeps the
    /// device's name, so the share it posts survives a cancel, a restart or an unplug before the
    /// lobby finishes. Fails when the device doesn't confirm the save.
    // XXX: Cannot be called during another UI protocol
    pub fn tell_device_to_save_physical_backup_for_remote(
        &self,
        phase: PhysicalBackupPhase,
        device_name: String,
    ) -> Result<()> {
        // The waiter goes on the stack before the save goes out, so a fast answer can't reach
        // the open backup entry first and leave the waiter with nothing to hear.
        let (waiter_protocol, waiter) = WaitForToUserMessage::new([phase.from], move |to_user| {
            matches!(
                &to_user,
                CoordinatorToUserMessage::Restoration(
                    ToUserRestoration::RemotePhysicalBackupSaved {
                        device_id,
                        share_index,
                    }
                ) if *device_id == phase.from && *share_index == phase.backup.share_image.index
            )
        });
        let waiter_type = type_of(&waiter_protocol);
        self.start_protocol(waiter_protocol);
        {
            // Checked once the waiter is on the stack, so an unplug either shows up here or
            // reaches the waiter. `coordinator` stays held from the check until the save is
            // queued, so the worker can't handle an unplug in between. A device unplugged after
            // it entered the backup lost the backup, and a save it can't carry out would make the
            // device fail. Locks `coordinator`, then `ui_stack`, then `device_list`.
            let mut coord = self.coordinator.lock().unwrap();
            let holds_backup = self
                .ui_stack
                .lock()
                .unwrap()
                .get_mut::<EnterPhysicalBackup>()
                .is_some_and(|entry| entry.holds_entered_backup(phase.from))
                && self
                    .device_list
                    .lock()
                    .unwrap()
                    .get_device(phase.from)
                    .is_some();
            if !holds_backup {
                drop(coord);
                cancel_protocol_of(&self.ui_stack, waiter_type);
                return Err(anyhow!(
                    "The device was unplugged, so it no longer holds the backup. Enter the backup again."
                ));
            }
            let messages = coord
                .MUTATE_NO_PERSIST()
                .tell_device_to_save_physical_backup_for_remote(phase);
            self.usb_sender.send_from_core(messages);
        }

        if !waiter.recv().expect("unreachable") {
            return Err(anyhow!(
                "The device didn't save the backup. Plug it in and try again."
            ));
        }
        {
            let mut db = self.db.lock().unwrap();
            self.commit_device_name_locally(&mut db, phase.from, &device_name);
        }
        if let Some(entry) = self
            .ui_stack
            .lock()
            .unwrap()
            .get_mut::<EnterPhysicalBackup>()
        {
            entry.backup_saved(phase.from);
        }
        self.device_list.lock().unwrap().set_recovery_mode(
            phase.from,
            api::device_list::RecoveryMode::On { pending: vec![] },
        );
        Ok(())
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

    /// Persist a remotely recovered wallet atomically, drive consolidation on any
    /// local devices that posted shares, and notify the UI.
    pub(crate) fn finalize_remote_recovery_from_transport(
        &self,
        ras: &frostsnap_core::coordinator::restoration::RecoveringAccessStructure,
        key_name: String,
        purpose: frostsnap_core::device::KeyPurpose,
        my_local_devices: &std::collections::BTreeSet<DeviceId>,
        encryption_key: SymmetricKey,
        rng: &mut impl frostsnap_core::schnorr_fun::fun::rand_core::RngCore,
    ) -> Result<AccessStructureRef> {
        let asr = {
            let mut coord = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            coord.staged_mutate(&mut *db, |coord| {
                Ok(coord.finalize_remote_recovery(
                    ras,
                    key_name.clone(),
                    purpose,
                    my_local_devices,
                    encryption_key,
                    rng,
                )?)
            })?
        };

        for device_id in my_local_devices.iter().copied() {
            self.exit_recovery_mode(device_id, asr, encryption_key);
        }

        self.emit_key_state();
        Ok(asr)
    }

    /// Finalize remote keygen, send USB finalize messages to local devices,
    /// emit key state, and perform best-effort backup run initialization.
    pub(crate) fn finalize_remote_keygen_with_side_effects(
        &self,
        keygen_id: KeygenId,
        encryption_key: SymmetricKey,
    ) -> Result<(AccessStructureRef, BTreeMap<DeviceId, ShareIndex>)> {
        let (asr, device_to_share_index) = {
            let mut coord = self.coordinator.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            let mut ui_stack = self.ui_stack.lock().unwrap();
            let kg = ui_stack
                .get_mut::<RemoteKeyGen>()
                .filter(|kg| kg.keygen_id() == keygen_id)
                .ok_or_else(|| anyhow!("This key generation is no longer running."))?;

            let finalized: SendFinalizeKeygen = coord.staged_mutate(&mut *db, |coord| {
                Ok(coord.finalize_remote_keygen(
                    keygen_id,
                    encryption_key,
                    &mut rand::thread_rng(),
                )?)
            })?;
            let asr = finalized.access_structure_ref;
            let d2si = finalized.device_to_share_index.clone();
            self.usb_sender.send_from_core(finalized);
            kg.keygen_finalized(asr);
            (asr, d2si)
        };

        self.emit_key_state();

        if let Err(e) = (|| -> Result<()> {
            let share_indices: Vec<u32> = {
                let coord = self.coordinator.lock().unwrap();
                let access_structure = coord
                    .get_access_structure(asr)
                    .ok_or_else(|| anyhow!("access structure missing after finalize"))?;
                access_structure
                    .iter_shares()
                    .map(|(_, si)| {
                        u32::try_from(si).map_err(|_| anyhow!("share index out of u32 range"))
                    })
                    .collect::<Result<Vec<_>>>()?
            };

            let mut backup_state = self.backup_state.lock().unwrap();
            let mut db = self.db.lock().unwrap();
            backup_state.mutate2(&mut *db, |state, mutations| {
                state.start_run(asr, share_indices, mutations);
                Ok(())
            })?;
            Ok(())
        })() {
            tracing::warn!(error = %e, "best-effort backup setup failed after remote finalize");
        }

        let backup_run = self.build_backup_run(asr.key_id);
        if let Some(stream) = self.backup_run_streams.lock().unwrap().get(&asr.key_id) {
            let _ = stream.add(backup_run);
        }

        Ok((asr, device_to_share_index))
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
pub(crate) mod test {
    use super::*;
    use frostsnap_coordinator::DesktopSerial;

    pub(crate) fn ffi_coordinator() -> Arc<FfiCoordinator> {
        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        // The worker is never started, so no ports are ever polled.
        let usb_manager = UsbSerialManager::new(Box::new(DesktopSerial));
        Arc::new(FfiCoordinator::new(db, usb_manager, None).unwrap())
    }

    /// An app killed between building a send and sending its request finds the send's draft
    /// proposal when it starts again, and lets go of the draft. A proposal whose request was about
    /// to go out keeps holding its coin, since the request may have reached a relay.
    #[test]
    fn startup_lets_go_of_draft_proposals_only() {
        use frostsnap_core::bitcoin_transaction::{LocalSpk, TransactionTemplate};
        use frostsnap_core::coordinator::remote_signing::RemoteSignSessionId;
        use frostsnap_core::schnorr_fun::fun::{g, G};
        use frostsnap_core::tweak::{BitcoinBip32Path, NormalIndex};

        let db = Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap()));
        let start = || {
            FfiCoordinator::new(
                db.clone(),
                UsbSerialManager::new(Box::new(DesktopSerial)),
                None,
            )
            .unwrap()
        };
        let master_appkey =
            frostsnap_core::MasterAppkey::derive_from_rootkey(g!(42 * G).normalize());
        let access_structure_ref = AccessStructureRef {
            key_id: KeyId([3; 32]),
            access_structure_id: frostsnap_core::AccessStructureId([4; 32]),
        };
        let send = |input: u32| {
            let mut template = TransactionTemplate::new();
            template.push_imaginary_owned_input(
                LocalSpk {
                    master_appkey,
                    bip32_path: BitcoinBip32Path::external(NormalIndex::new(input).unwrap()),
                },
                bitcoin::Amount::from_sat(100_000),
            );
            let coin = template.inputs()[0].outpoint();
            let id =
                RemoteSignSessionId::new(bitcoin::hashes::Hash::to_byte_array(template.txid()));
            (id, coin, WireSignTask::BitcoinTransaction(template))
        };
        let (draft, _, draft_task) = send(0);
        let (sent, sent_coin, sent_task) = send(1);

        let ffi = start();
        {
            let mut coordinator = ffi.coordinator.lock().unwrap();
            let mut db = ffi.db.lock().unwrap();
            coordinator
                .staged_mutate(&mut *db, |coordinator| {
                    coordinator.propose_remote_sign(draft, access_structure_ref, draft_task);
                    coordinator.propose_remote_sign(sent, access_structure_ref, sent_task);
                    coordinator.start_publishing_remote_proposal(sent);
                    Ok(())
                })
                .unwrap();
        }
        assert_eq!(
            ffi.coordinator
                .lock()
                .unwrap()
                .reserved_remote_outpoints()
                .len(),
            2
        );
        drop(ffi);

        for _ in 0..2 {
            let restarted = start();
            assert_eq!(
                restarted
                    .coordinator
                    .lock()
                    .unwrap()
                    .reserved_remote_outpoints(),
                [sent_coin].into()
            );
        }
    }

    /// Runs `call` on another thread while this thread holds `coordinator`, as the worker does
    /// on every poll before it takes `db` and `ui_stack`. `call` must wait for `coordinator`
    /// without holding either of those, or the worker would deadlock with it (#652).
    /// How long a test lets a call run before it checks what the call holds. Far longer than any
    /// call works before it blocks, so a call that hasn't blocked by then never will.
    const BLOCKED_FOR: Duration = Duration::from_millis(300);

    /// Waits [`BLOCKED_FOR`] and then requires the call on `handle` to still be running. That is
    /// the evidence it is waiting on the lock the test holds. A call that finished, or never got
    /// that far, fails the test instead of passing it.
    fn wait_until_blocked<T>(handle: &std::thread::JoinHandle<T>) {
        std::thread::sleep(BLOCKED_FOR);
        assert!(
            !handle.is_finished(),
            "the call finished without waiting on the lock the test holds"
        );
    }

    fn assert_takes_coordinator_first(
        ffi: &Arc<FfiCoordinator>,
        call: impl FnOnce(&FfiCoordinator) + Send + 'static,
    ) {
        let started = Arc::new(std::sync::Barrier::new(2));
        let coordinator = ffi.coordinator.lock().unwrap();
        let handle = std::thread::spawn({
            let ffi = ffi.clone();
            let started = started.clone();
            move || {
                started.wait();
                call(&ffi);
            }
        });
        started.wait();
        wait_until_blocked(&handle);
        // Only what the call holds while it waits matters. It may take and release other locks
        // before it reaches `coordinator`.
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
        let mut handle = crate::api::signing::SigningSessionHandle::install(
            &ffi, dispatcher, commands, state, None,
        );

        assert_takes_coordinator_first(&ffi, move |_| {
            let _ = handle.request_device_sign(device_id, SymmetricKey([3; 32]));
        });
    }

    #[test]
    fn remote_request_device_sign_takes_coordinator_first() {
        let ffi = ffi_coordinator();
        let key_id = KeyId([1; 32]);
        let session_id = SignSessionId([2; SignSessionId::LEN]);
        let device_id = DeviceId([2; 33]);
        let state = crate::api::broadcast::BehaviorBroadcast::empty();
        let (dispatcher, commands) = frostsnap_coordinator::signing::SigningDispatcher::new_remote(
            [device_id].into(),
            key_id,
            session_id,
            Default::default(),
            Box::new(state.clone()),
        );
        let mut handle = crate::api::signing::SigningSessionHandle::install_remote_for_test(
            &ffi,
            dispatcher,
            commands,
            state,
            frostsnap_core::coordinator::signing::RemoteSignSessionId([9; 32]),
            frostsnap_core::coordinator::signing::RemoteSignRandomness([8; 32]),
        );

        assert_takes_coordinator_first(&ffi, move |_| {
            let _ = handle.request_device_sign(device_id, SymmetricKey([3; 32]));
        });
    }

    #[test]
    fn api_calls_take_coordinator_before_db() {
        let ssid = SignSessionId([2; SignSessionId::LEN]);
        let remote_id = frostsnap_core::coordinator::signing::RemoteSignSessionId([7; 32]);
        let restoration_id = RestorationId([4; 16]);
        let as_ref = AccessStructureRef {
            key_id: KeyId([1; 32]),
            access_structure_id: frostsnap_core::AccessStructureId([2; 32]),
        };
        let device_id = DeviceId([2; 33]);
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
            (
                "reserve_nonces",
                Box::new(move |ffi| {
                    let coord = crate::api::coordinator::Coordinator(ffi.clone());
                    let task = WireSignTask::Test {
                        message: "test".into(),
                    };
                    drop(coord.reserve_nonces(remote_id, as_ref, &task, device_id));
                }),
            ),
            (
                "cancel_remote_sign_session",
                Box::new(move |ffi| {
                    let coord = crate::api::coordinator::Coordinator(ffi.clone());
                    drop(coord.cancel_remote_sign_session(remote_id));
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

    fn seed_remote_sign_reservation(
        ffi: &FfiCoordinator,
        remote_id: frostsnap_core::coordinator::signing::RemoteSignSessionId,
        as_ref: AccessStructureRef,
        device_id: DeviceId,
    ) -> frostsnap_core::coordinator::ParticipantBinonces {
        use frostsnap_core::coordinator::remote_signing::{
            RemoteSignSession, RemoteSignStatus, RemoteSigningMutation,
        };
        use frostsnap_core::nonce_stream::{CoordNonceStreamState, NonceStreamId};
        use frostsnap_core::schnorr_fun::binonce::Nonce;
        use frostsnap_core::schnorr_fun::frost::ShareIndex;
        use frostsnap_core::schnorr_fun::fun::Point;

        let nonce = Nonce([Point::generator(), Point::generator()]);
        let session = RemoteSignSession {
            access_structure_ref: as_ref,
            sign_task: WireSignTask::Test {
                message: "lock-order-test".into(),
            },
            binonces: vec![nonce],
            nonce_state: CoordNonceStreamState {
                stream_id: NonceStreamId([5; 16]),
                index: 0,
                remaining: 1,
            },
            status: RemoteSignStatus::Open,
        };
        let mut coordinator = ffi.coordinator.lock().unwrap();
        let mut db = ffi.db.lock().unwrap();
        coordinator
            .staged_mutate(&mut *db, |c| {
                let applied =
                    c.apply_mutation(frostsnap_core::coordinator::Mutation::RemoteSigning(
                        RemoteSigningMutation::NewRemoteSignSession {
                            id: remote_id,
                            device_id,
                            session,
                        },
                    ));
                assert!(applied.is_some());
                Ok(())
            })
            .unwrap();
        frostsnap_core::coordinator::ParticipantBinonces {
            share_index: ShareIndex::from(core::num::NonZeroU32::new(1).unwrap()),
            binonces: vec![nonce],
        }
    }

    #[test]
    fn sub_remote_sign_session_takes_coordinator_then_drops_before_ui_stack() {
        let remote_id = frostsnap_core::coordinator::signing::RemoteSignSessionId([7; 32]);
        let as_ref = AccessStructureRef {
            key_id: KeyId([1; 32]),
            access_structure_id: frostsnap_core::AccessStructureId([2; 32]),
        };
        let device_id = DeviceId([2; 33]);
        let randomness = frostsnap_core::coordinator::signing::RemoteSignRandomness([8; 32]);

        // 1) Must not hold `db`, `ui_stack`, or `key_event_stream` while waiting for `coordinator`,
        //    and must succeed end-to-end through `SigningSessionHandle::install`.
        let ffi = ffi_coordinator();
        let binonce = seed_remote_sign_reservation(&ffi, remote_id, as_ref, device_id);
        let succeeded = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let succeeded_inner = succeeded.clone();
        assert_takes_coordinator_first(&ffi, move |ffi| {
            let coord = crate::api::coordinator::Coordinator(ffi.clone());
            let res = coord.sub_remote_sign_session(
                remote_id,
                vec![crate::frb_generated::RustAutoOpaque::new(binonce)],
                randomness,
                vec![device_id],
                vec![],
            );
            succeeded_inner.store(res.is_ok(), std::sync::atomic::Ordering::SeqCst);
        });
        assert!(
            succeeded.load(std::sync::atomic::Ordering::SeqCst),
            "sub_remote_sign_session must reach SigningSessionHandle::install with a real reservation"
        );

        // 2) Must drop `coordinator` before `SigningSessionHandle::install` locks `ui_stack`.
        let ffi = ffi_coordinator();
        let binonce = seed_remote_sign_reservation(&ffi, remote_id, as_ref, device_id);
        let started = Arc::new(std::sync::Barrier::new(2));
        let ui_stack = ffi.ui_stack.lock().unwrap();
        let handle = std::thread::spawn({
            let ffi = ffi.clone();
            let started = started.clone();
            move || {
                started.wait();
                let coord = crate::api::coordinator::Coordinator((*ffi).clone());
                coord
                    .sub_remote_sign_session(
                        remote_id,
                        vec![crate::frb_generated::RustAutoOpaque::new(binonce)],
                        randomness,
                        vec![device_id],
                        vec![],
                    )
                    .is_ok()
            }
        });
        started.wait();
        wait_until_blocked(&handle);
        let coordinator_free = ffi.coordinator.try_lock().is_ok();
        drop(ui_stack);
        assert!(
            coordinator_free,
            "sub_remote_sign_session held coordinator while waiting on ui_stack"
        );
        assert!(handle.join().unwrap());
    }

    fn register_remote_keygen(ffi: &FfiCoordinator, keygen_id: KeygenId) -> CancellationToken {
        let cancel = CancellationToken::new();
        let (tx, _rx) = mpsc::unbounded_channel();
        *ffi.active_remote_broadcast.lock().unwrap() = Some(RemoteBroadcastRegistration {
            keygen_id,
            tx,
            cancel: cancel.clone(),
        });
        cancel
    }

    fn remote_keygen_ui(keygen_id: KeygenId) -> RemoteKeyGen {
        RemoteKeyGen::new(
            (),
            keygen_id,
            2,
            vec![],
            Default::default(),
            Default::default(),
            || {},
        )
    }

    /// Starts a firmware upgrade and returns the states it sent, or the error it returned.
    fn begin_upgrade(ffi: &FfiCoordinator) -> Result<Vec<FirmwareUpgradeConfirmState>, String> {
        let states = Arc::new(Mutex::new(Vec::new()));
        let seen = states.clone();
        ffi.begin_upgrade_firmware(().inspect(move |state: &FirmwareUpgradeConfirmState| {
            seen.lock().unwrap().push(state.clone())
        }))
        .map_err(|e| e.to_string())?;
        let states = states.lock().unwrap().clone();
        Ok(states)
    }

    fn assert_upgrade_waits(ffi: &FfiCoordinator) {
        let states = begin_upgrade(ffi).expect("the refusal comes as a state");
        let abort = states.last().and_then(|state| state.abort.clone());
        assert!(
            abort.is_some_and(|reason| reason.contains("Finish or cancel the session")),
            "the upgrade says what it waits for"
        );
        assert!(ffi
            .ui_stack
            .lock()
            .unwrap()
            .get_mut::<FirmwareUpgradeProtocol>()
            .is_none());

        ffi.enter_firmware_upgrade_mode(()).unwrap();
        assert!(
            ffi.firmware_upgrade_progress.lock().unwrap().is_none(),
            "the USB loop never starts flashing"
        );
    }

    #[test]
    fn a_firmware_upgrade_waits_for_a_remote_keygen() {
        let ffi = ffi_coordinator();
        let _session = register_remote_keygen(&ffi, KeygenId([1; 16]));
        assert_upgrade_waits(&ffi);
    }

    #[test]
    fn a_firmware_upgrade_waits_for_a_signing_session() {
        let ffi = ffi_coordinator();
        let state = crate::api::broadcast::BehaviorBroadcast::empty();
        let (dispatcher, _commands) = frostsnap_coordinator::signing::SigningDispatcher::new_remote(
            [DeviceId([2; 33])].into(),
            KeyId([1; 32]),
            SignSessionId([2; SignSessionId::LEN]),
            Default::default(),
            Box::new(state),
        );
        ffi.start_protocol(dispatcher);
        assert_upgrade_waits(&ffi);
    }

    #[test]
    fn a_firmware_upgrade_goes_ahead_with_no_ceremony_running() {
        let ffi = ffi_coordinator();
        // The test build carries no firmware, so getting as far as that check is the evidence.
        let error = begin_upgrade(&ffi).unwrap_err();
        assert!(error.contains("BUNDLE_FIRMWARE"), "{error}");

        ffi.enter_firmware_upgrade_mode(()).unwrap();
        assert!(ffi.firmware_upgrade_progress.lock().unwrap().is_some());
    }

    #[test]
    fn cancel_protocol_stops_the_remote_keygen_session() {
        let ffi = ffi_coordinator();
        let keygen_id = KeygenId([1; 16]);
        let cancel = register_remote_keygen(&ffi, keygen_id);
        ffi.start_protocol(remote_keygen_ui(keygen_id));

        ffi.cancel_protocol();

        assert!(
            cancel.is_cancelled(),
            "the session task must be told to stop"
        );
        assert!(ffi
            .ui_stack
            .lock()
            .unwrap()
            .get_mut::<RemoteKeyGen>()
            .is_none());
    }

    /// A local keygen cancels exactly as before, and a remote session that isn't on screen
    /// keeps running.
    #[test]
    fn cancel_protocol_still_cancels_a_local_keygen() {
        use frostsnap_core::schnorr_fun::fun::{g, marker::*, Scalar, G};
        let ffi = ffi_coordinator();
        let remote = register_remote_keygen(&ffi, KeygenId([9; 16]));
        let devices: Vec<DeviceId> = (1..=2u32)
            .map(|i| {
                let s = Scalar::<Secret, NonZero>::from(core::num::NonZeroU32::new(i).unwrap());
                DeviceId::new(g!(s * G).normalize())
            })
            .collect();
        let begin = BeginKeygen::new_with_id(
            devices.clone(),
            2,
            "local".into(),
            KeyPurpose::Test,
            KeygenId([1; 16]),
        );
        let local = {
            let mut coordinator = ffi.coordinator.lock().unwrap();
            frostsnap_coordinator::keygen::KeyGen::new(
                (),
                coordinator.MUTATE_NO_PERSIST(),
                devices.iter().copied().collect(),
                begin,
                &mut rand::thread_rng(),
            )
        };
        ffi.start_protocol(local);

        ffi.cancel_protocol();

        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        assert!(ui_stack
            .get_mut::<frostsnap_coordinator::keygen::KeyGen>()
            .is_none());
        assert!(!remote.is_cancelled());
    }

    #[test]
    fn cancel_protocol_leaves_remote_sessions_alone_when_none_is_on_screen() {
        let ffi = ffi_coordinator();
        let cancel = register_remote_keygen(&ffi, KeygenId([1; 16]));

        ffi.cancel_protocol();

        assert!(!cancel.is_cancelled());
    }

    #[test]
    fn finalize_refuses_a_different_ceremonys_keygen() {
        let ffi = ffi_coordinator();
        let on_screen = KeygenId([1; 16]);
        ffi.start_protocol(remote_keygen_ui(on_screen));

        let result =
            ffi.finalize_remote_keygen_with_side_effects(KeygenId([2; 16]), SymmetricKey([3; 32]));

        assert!(result.is_err());
        let mut ui_stack = ffi.ui_stack.lock().unwrap();
        let kg = ui_stack.get_mut::<RemoteKeyGen>().unwrap();
        assert!(
            !kg.is_finalized(),
            "the other ceremony must not be marked finished"
        );
    }

    /// A reservation the confirmed round can never use is released, and only for that device.
    #[test]
    fn a_reservation_the_round_refused_frees_its_device() {
        use crate::api::signing::release_unusable_reservation;
        use frostsnap_core::coordinator::StartSignError;
        let ffi = ffi_coordinator();
        let id = frostsnap_core::coordinator::signing::RemoteSignSessionId([7; 32]);
        let as_ref = AccessStructureRef {
            key_id: KeyId([1; 32]),
            access_structure_id: frostsnap_core::AccessStructureId([2; 32]),
        };
        let refused = DeviceId([2; 33]);
        let other = DeviceId([3; 33]);
        seed_remote_sign_reservation(&ffi, id, as_ref, refused);
        seed_remote_sign_reservation(&ffi, id, as_ref, other);

        let mut coordinator = ffi.coordinator.lock().unwrap();
        let coordinator = coordinator.MUTATE_NO_PERSIST();
        release_unusable_reservation(
            coordinator,
            id,
            refused,
            &StartSignError::ReservationNotInSession,
        );
        release_unusable_reservation(
            coordinator,
            id,
            other,
            &StartSignError::NoSuchRemoteSignSession,
        );

        assert!(coordinator.get_remote_sign_session(id, refused).is_none());
        assert!(
            coordinator.get_remote_sign_session(id, other).is_some(),
            "other errors leave the reservation alone"
        );
    }

    /// Output without broadcasts keeps its order, so local sessions see no change.
    #[test]
    fn broadcasts_go_first_and_everything_else_keeps_its_order() {
        use frostsnap_core::coordinator::{
            CoordinatorToUserKeyGenMessage, CoordinatorToUserMessage,
        };
        let ack = |seed: u8| {
            CoordinatorSend::ToUser(CoordinatorToUserMessage::KeyGen {
                keygen_id: KeygenId([seed; 16]),
                inner: CoordinatorToUserKeyGenMessage::KeyGenAck {
                    from: DeviceId([seed; 33]),
                    all_acks_received: false,
                },
            })
        };
        let order = |sends: VecDeque<CoordinatorSend>| -> Vec<u8> {
            sends
                .into_iter()
                .map(|send| match send {
                    CoordinatorSend::ToUser(CoordinatorToUserMessage::KeyGen {
                        keygen_id, ..
                    }) => keygen_id.0[0],
                    CoordinatorSend::Broadcast { channel, .. } => 100 + channel.0[0],
                    _ => 0,
                })
                .collect()
        };
        assert_eq!(
            order(broadcasts_first([ack(1), ack(2), ack(3)])),
            vec![1, 2, 3]
        );

        let broadcast = CoordinatorSend::Broadcast {
            channel: KeygenId([4; 16]),
            from: DeviceId([4; 33]),
            payload: BroadcastPayload::RemoteKeygen(RemoteKeygenPayload::Ack(
                frostsnap_core::SessionHash([0; 32]),
            )),
        };
        assert_eq!(
            order(broadcasts_first([ack(1), broadcast, ack(2)])),
            vec![104, 1, 2]
        );
    }
}
