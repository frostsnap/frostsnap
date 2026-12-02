//! `Coordinator::start_remote_keygen` and `RemoteKeygenSessionHandle` driving
//! an interactive remote keygen ceremony between local USB devices and remote
//! Nostr participants.

use crate::api::broadcast::BehaviorBroadcast;
use crate::api::coordinator::Coordinator;
use crate::coordinator::{FfiCoordinator, RemoteBroadcastRegistration};
use anyhow::{anyhow, Result};
use flutter_rust_bridge::frb;
use frostsnap_coordinator::frostsnap_comms::{
    CoordinatorSendBody, CoordinatorSendMessage, Destination,
};
pub use frostsnap_coordinator::keygen::KeyGenState;
use frostsnap_coordinator::remote_keygen::RemoteKeyGen;
use frostsnap_coordinator::{Sink, UiProtocol};
use frostsnap_core::coordinator::remote_keygen::{RemoteKeygenMessage, RemoteKeygenPayload};
use frostsnap_core::coordinator::{BroadcastPayload, CoordinatorSend};
use frostsnap_core::schnorr_fun::frost::ShareIndex;
use frostsnap_core::schnorr_fun::fun::{KeyPair, Scalar};
use frostsnap_core::{AccessStructureRef, DeviceId, KeygenId, SymmetricKey};
use frostsnap_nostr::keygen::{ProtocolClient, SelectedParticipant};
use frostsnap_nostr::{ChannelParticipant, Keys};
use frostsnapp_macros::broadcast_handle;
use std::collections::{BTreeMap, BTreeSet};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use tracing::{event, Level};

use super::remote_keygen::KeygenStartArgs;

#[derive(Clone)]
struct MpscKeygenSink(mpsc::UnboundedSender<RemoteKeygenMessage>);

impl Sink<RemoteKeygenMessage> for MpscKeygenSink {
    fn send(&self, msg: RemoteKeygenMessage) {
        let _ = self.0.send(msg);
    }
}

#[frb(non_opaque)]
pub struct RemoteKeygenResult {
    pub access_structure_ref: AccessStructureRef,
    pub participants: Vec<ChannelParticipant>,
}

broadcast_handle! { pub struct KeyGenStateBcast(pub BehaviorBroadcast<KeyGenState>); }

#[frb(opaque)]
pub struct RemoteKeygenSessionHandle {
    keygen_id: KeygenId,
    state_broadcast: BehaviorBroadcast<KeyGenState>,
    command_tx: mpsc::UnboundedSender<SessionCommand>,
    cancel: CancellationToken,
}

enum SessionCommand {
    ConfirmMatch {
        encryption_key: SymmetricKey,
        reply: oneshot::Sender<Result<RemoteKeygenResult>>,
    },
}

impl RemoteKeygenSessionHandle {
    #[frb(sync)]
    pub fn keygen_id(&self) -> KeygenId {
        self.keygen_id
    }

    #[frb(sync)]
    pub fn sub_state(&self) -> KeyGenStateBcast {
        KeyGenStateBcast::new(self.state_broadcast.clone())
    }

    pub async fn confirm_match(&self, encryption_key: SymmetricKey) -> Result<RemoteKeygenResult> {
        let (reply, rx) = oneshot::channel();
        self.command_tx
            .send(SessionCommand::ConfirmMatch {
                encryption_key,
                reply,
            })
            .map_err(|_| anyhow!("remote keygen session has shut down"))?;
        rx.await
            .map_err(|_| anyhow!("remote keygen session shut down before reply"))?
    }

    #[frb(sync)]
    pub fn cancel(&self) {
        self.cancel.cancel();
    }
}

impl Drop for RemoteKeygenSessionHandle {
    fn drop(&mut self) {
        self.cancel.cancel();
    }
}

struct RemoteKeygenSession {
    coord: FfiCoordinator,
    keygen_id: KeygenId,
    keys: Keys,
    local_devices: BTreeSet<DeviceId>,
    participants: Vec<SelectedParticipant>,
    state_broadcast: BehaviorBroadcast<KeyGenState>,
}

impl RemoteKeygenSession {
    fn drain_outgoing(
        &self,
        outbound_tx: &mpsc::UnboundedSender<(DeviceId, RemoteKeygenPayload)>,
        outgoing: Vec<CoordinatorSend>,
    ) {
        // Broadcasts go first, so an ack is queued for the other members before the UI hears
        // of the ack and lets the user confirm.
        for m in crate::coordinator::broadcasts_first(outgoing) {
            match m {
                CoordinatorSend::ToDevice {
                    message,
                    destinations,
                } => {
                    self.coord.usb_sender.send(CoordinatorSendMessage {
                        target_destinations: Destination::from(destinations),
                        message_body: CoordinatorSendBody::Core(message),
                    });
                }
                CoordinatorSend::ToUser(m) => {
                    self.coord
                        .ui_stack
                        .lock()
                        .unwrap()
                        .process_to_user_message(m);
                }
                CoordinatorSend::Broadcast {
                    from,
                    payload: BroadcastPayload::RemoteKeygen(payload),
                    ..
                } => {
                    let _ = outbound_tx.send((from, payload));
                }
            }
        }
    }

    /// Saves the key. Nothing after the save can fail, so an `Err` always means the key wasn't
    /// saved.
    fn finalize(&self, encryption_key: SymmetricKey) -> Result<RemoteKeygenResult> {
        let (access_structure_ref, device_to_share_index) = self
            .coord
            .finalize_remote_keygen_with_side_effects(self.keygen_id, encryption_key)?;

        Ok(RemoteKeygenResult {
            access_structure_ref,
            participants: share_owners(&self.participants, &device_to_share_index),
        })
    }

    fn cleanup(&self, finalized: bool) {
        // When cancel_protocol already took the slot, it also cancelled our devices. Cancelling
        // them again now could hit the next protocol they run.
        let still_ours = {
            let mut slot = self.coord.active_remote_broadcast.lock().unwrap();
            let ours = matches!(&*slot, Some(reg) if reg.keygen_id == self.keygen_id);
            if ours {
                *slot = None;
            }
            ours
        };
        if !finalized && still_ours {
            self.coord
                .coordinator
                .lock()
                .unwrap()
                .MUTATE_NO_PERSIST()
                .cancel_remote_keygen(self.keygen_id);

            for d in &self.local_devices {
                self.coord.usb_sender.send_cancel(*d);
            }

            let mut ui_stack = self.coord.ui_stack.lock().unwrap();
            if let Some(kg) = ui_stack.get_mut::<RemoteKeyGen>() {
                if kg.keygen_id() == self.keygen_id {
                    kg.cancel();
                }
            }
        }
    }
}

/// The app's single remote keygen slot. The USB loop routes every remote broadcast through it and
/// the UI stack holds one `RemoteKeyGen`, so a second ceremony would steal the first one's
/// messages. Claiming fails while another ceremony holds the slot, and a claim that isn't kept
/// is released when it drops, so a start that fails part way frees the slot again.
struct ActiveSlot {
    slot: std::sync::Arc<std::sync::Mutex<Option<RemoteBroadcastRegistration>>>,
    keygen_id: KeygenId,
    kept: bool,
}

impl ActiveSlot {
    fn claim(coord: &FfiCoordinator, registration: RemoteBroadcastRegistration) -> Result<Self> {
        let keygen_id = registration.keygen_id;
        let mut slot = coord.active_remote_broadcast.lock().unwrap();
        if slot.is_some() {
            return Err(anyhow!(
                "Another key generation is already running on this device."
            ));
        }
        *slot = Some(registration);
        Ok(Self {
            slot: coord.active_remote_broadcast.clone(),
            keygen_id,
            kept: false,
        })
    }

    fn keep(mut self) {
        self.kept = true;
    }
}

impl Drop for ActiveSlot {
    fn drop(&mut self) {
        if self.kept {
            return;
        }
        let mut slot = self.slot.lock().unwrap();
        if matches!(&*slot, Some(reg) if reg.keygen_id == self.keygen_id) {
            *slot = None;
        }
    }
}

/// Which member owns which share, from the members the keygen selected and the share index each
/// of their devices got. A device without a share index is left out rather than failing, since
/// the key is already saved by the time this runs.
fn share_owners(
    participants: &[SelectedParticipant],
    device_to_share_index: &BTreeMap<DeviceId, ShareIndex>,
) -> Vec<ChannelParticipant> {
    participants
        .iter()
        .map(|p| ChannelParticipant {
            pubkey: p.pubkey,
            share_indices: p
                .devices
                .iter()
                .filter_map(|d| {
                    let index = device_to_share_index.get(&d.device_id)?;
                    u32::try_from(*index).ok()
                })
                .collect(),
        })
        .collect()
}

impl Coordinator {
    pub async fn start_remote_keygen(
        &self,
        args: KeygenStartArgs,
    ) -> Result<RemoteKeygenSessionHandle> {
        let KeygenStartArgs {
            keys,
            resolved,
            channel_keys,
            client,
        } = args;
        let keygen_id = resolved.to_keygen_id();

        let my_pubkey = keys.public_key().into();
        let local_devices: BTreeSet<DeviceId> = resolved
            .participants
            .iter()
            .find(|p| p.pubkey == my_pubkey)
            .ok_or_else(|| anyhow!("self not in resolved.participants"))?
            .devices
            .iter()
            .map(|d| d.device_id)
            .collect();

        let (inbound_tx, inbound_rx) = mpsc::unbounded_channel();
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let (command_tx, command_rx) = mpsc::unbounded_channel::<SessionCommand>();
        let cancel = CancellationToken::new();

        let scalar = Scalar::from_bytes(keys.secret_key().secret_bytes())
            .ok_or_else(|| anyhow!("nostr secret key not a valid scalar"))?
            .non_zero()
            .ok_or_else(|| anyhow!("nostr secret key is zero"))?;
        let keypair = KeyPair::new_xonly(scalar).into();
        let coordinator_ids = resolved.coordinator_ids();

        let slot = ActiveSlot::claim(
            &self.0,
            RemoteBroadcastRegistration {
                keygen_id,
                tx: outbound_tx.clone(),
                cancel: cancel.clone(),
            },
        )?;

        let protocol_handle = ProtocolClient::run(
            client,
            channel_keys,
            resolved.keygen_event_id,
            resolved.allowed_senders(),
            MpscKeygenSink(inbound_tx),
        )
        .await?;

        let state_broadcast = BehaviorBroadcast::seeded(KeyGenState::default());
        let on_local_disconnect = {
            let cancel = cancel.clone();
            move || cancel.cancel()
        };
        let currently_connected = self
            .0
            .device_list_state()
            .devices
            .into_iter()
            .map(|device| device.id)
            .collect();
        let ui_proto = RemoteKeyGen::new(
            ForwardingSink::new(state_broadcast.clone()),
            keygen_id,
            resolved.threshold,
            resolved.devices_in_order(),
            local_devices.clone(),
            currently_connected,
            on_local_disconnect,
        );

        let initial: Vec<CoordinatorSend> = {
            let mut coord = self.0.coordinator.lock().unwrap();
            coord
                .MUTATE_NO_PERSIST()
                .begin_remote_keygen(
                    resolved.to_begin_keygen(),
                    &coordinator_ids,
                    &local_devices,
                    keypair,
                    &mut rand::thread_rng(),
                )?
                .into_iter()
                .collect()
        };

        slot.keep();

        ui_proto.emit_state();
        self.0.start_protocol(ui_proto);

        let ctx = RemoteKeygenSession {
            coord: self.0.clone(),
            keygen_id,
            keys: keys.clone(),
            local_devices,
            participants: resolved.participants.clone(),
            state_broadcast: state_broadcast.clone(),
        };
        ctx.drain_outgoing(&outbound_tx, initial);

        let cancel_for_task = cancel.clone();
        tokio::spawn(run_session(
            ctx,
            protocol_handle,
            inbound_rx,
            outbound_rx,
            outbound_tx,
            command_rx,
            cancel_for_task,
        ));

        Ok(RemoteKeygenSessionHandle {
            keygen_id,
            state_broadcast,
            command_tx,
            cancel,
        })
    }
}

async fn run_session(
    ctx: RemoteKeygenSession,
    protocol_handle: frostsnap_nostr::keygen::ProtocolHandle,
    mut inbound_rx: mpsc::UnboundedReceiver<RemoteKeygenMessage>,
    mut outbound_rx: mpsc::UnboundedReceiver<(DeviceId, RemoteKeygenPayload)>,
    outbound_tx: mpsc::UnboundedSender<(DeviceId, RemoteKeygenPayload)>,
    mut command_rx: mpsc::UnboundedReceiver<SessionCommand>,
    cancel: CancellationToken,
) {
    let mut finalized = false;

    loop {
        tokio::select! {
            biased;

            _ = cancel.cancelled() => break,

            cmd = command_rx.recv() => match cmd {
                Some(SessionCommand::ConfirmMatch { encryption_key, reply }) => {
                    let result = confirm(
                        &ctx,
                        &mut outbound_rx,
                        |from, payload| {
                            send_payload_with_retry(&protocol_handle, &ctx.keys, from, payload, &cancel)
                        },
                        encryption_key,
                        &cancel,
                    )
                    .await;
                    finalized = result.is_ok();
                    let _ = reply.send(result);
                    break;
                }
                None => break,
            },

            Some(msg) = inbound_rx.recv() => {
                let outgoing: Vec<CoordinatorSend> = {
                    let mut coord = ctx.coord.coordinator.lock().unwrap();
                    match coord
                        .MUTATE_NO_PERSIST()
                        .apply_keygen_message(ctx.keygen_id, msg)
                    {
                        Ok(v) => v,
                        Err(e) => {
                            event!(Level::ERROR, error = %e, "apply_keygen_message failed");
                            Vec::new()
                        }
                    }
                };
                ctx.drain_outgoing(&outbound_tx, outgoing);
            }

            Some((from, payload)) = outbound_rx.recv() => {
                if let Err(e) = send_payload_with_retry(
                    &protocol_handle,
                    &ctx.keys,
                    from,
                    payload,
                    &cancel,
                )
                .await
                {
                    if !cancel.is_cancelled() {
                        abort_ceremony(&ctx, &e);
                    }
                    break;
                }
            }
        }
    }

    ctx.cleanup(finalized);
}

/// What the user sees when the wallet couldn't be saved at the end of a keygen.
const FINALIZE_FAILED: &str =
    "Saving the wallet failed, so this key generation can't finish. Start the key generation again.";

fn abort_ceremony(ctx: &RemoteKeygenSession, error: &anyhow::Error) {
    event!(Level::ERROR, %error, "send_keygen_payload failed after retries, aborting ceremony");
    set_aborted(
        ctx,
        format!("Failed to send key generation message to relays: {error}"),
    );
}

fn set_aborted(ctx: &RemoteKeygenSession, reason: String) {
    let mut aborted_state = ctx.state_broadcast.latest().unwrap_or_default();
    aborted_state.aborted = Some(reason);
    ctx.state_broadcast.add(&aborted_state);
}

/// Finishes the keygen when the user confirms. Our devices' last acks may still be queued, and
/// the other members can't finish without them, so they go out before the key is saved here.
///
/// The ceremony ends either way. When saving fails nothing is saved, and a failed write also
/// rolls the coordinator back, which drops this keygen's progress. The user is told to start
/// the key generation again.
async fn confirm<Send, Sent>(
    ctx: &RemoteKeygenSession,
    outbound_rx: &mut mpsc::UnboundedReceiver<(DeviceId, RemoteKeygenPayload)>,
    mut send: Send,
    encryption_key: SymmetricKey,
    cancel: &CancellationToken,
) -> Result<RemoteKeygenResult>
where
    Send: FnMut(DeviceId, RemoteKeygenPayload) -> Sent,
    Sent: std::future::Future<Output = Result<()>>,
{
    while let Ok((from, payload)) = outbound_rx.try_recv() {
        if let Err(e) = send(from, payload).await {
            if !cancel.is_cancelled() {
                abort_ceremony(ctx, &e);
            }
            return Err(e);
        }
    }
    ctx.finalize(encryption_key).inspect_err(|_| {
        set_aborted(ctx, FINALIZE_FAILED.into());
    })
}

async fn send_payload_with_retry(
    protocol_handle: &frostsnap_nostr::keygen::ProtocolHandle,
    keys: &Keys,
    from: DeviceId,
    payload: RemoteKeygenPayload,
    cancel: &CancellationToken,
) -> Result<()> {
    const BACKOFFS_MS: [u64; 3] = [250, 750, 1500];
    let mut last_err: Option<anyhow::Error> = None;
    for attempt in 0..=BACKOFFS_MS.len() {
        let send_fut = protocol_handle.send_keygen_payload(keys, from, payload.clone());
        let res = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(anyhow!("keygen cancelled")),
            r = send_fut => r,
        };
        match res {
            Ok(outcome) if outcome.any_relay_success() => return Ok(()),
            Ok(outcome) => {
                last_err = Some(anyhow!(
                    "no relay accepted keygen payload: {:?}",
                    outcome.relay_failed
                ));
            }
            Err(e) => {
                last_err = Some(e);
            }
        }
        if let Some(&delay_ms) = BACKOFFS_MS.get(attempt) {
            tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(anyhow!("keygen cancelled")),
                _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {}
            }
        }
    }
    Err(last_err.unwrap_or_else(|| anyhow!("send_keygen_payload failed")))
}

#[derive(Clone)]
struct ForwardingSink {
    inner: BehaviorBroadcast<KeyGenState>,
}

impl ForwardingSink {
    fn new(inner: BehaviorBroadcast<KeyGenState>) -> Self {
        Self { inner }
    }
}

impl Sink<KeyGenState> for ForwardingSink {
    fn send(&self, value: KeyGenState) {
        self.inner.add(&value);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::coordinator::test::ffi_coordinator;

    fn registration(keygen_id: KeygenId) -> RemoteBroadcastRegistration {
        let (tx, _rx) = mpsc::unbounded_channel();
        RemoteBroadcastRegistration {
            keygen_id,
            tx,
            cancel: CancellationToken::new(),
        }
    }

    #[test]
    fn a_second_keygen_cannot_take_the_slot() {
        let ffi = ffi_coordinator();
        let first = ActiveSlot::claim(&ffi, registration(KeygenId([1; 16]))).unwrap();
        first.keep();

        assert!(ActiveSlot::claim(&ffi, registration(KeygenId([2; 16]))).is_err());
        let slot = ffi.active_remote_broadcast.lock().unwrap();
        assert_eq!(slot.as_ref().unwrap().keygen_id, KeygenId([1; 16]));
    }

    #[test]
    fn a_failed_start_frees_the_slot() {
        let ffi = ffi_coordinator();
        drop(ActiveSlot::claim(&ffi, registration(KeygenId([1; 16]))).unwrap());

        assert!(ffi.active_remote_broadcast.lock().unwrap().is_none());
        ActiveSlot::claim(&ffi, registration(KeygenId([2; 16])))
            .unwrap()
            .keep();
    }

    /// Stands in for the keygen screen. When it hears of an ack, it records whether the ack's
    /// broadcast was already queued for the other members at that moment.
    struct AckProbe {
        outbound: std::sync::Arc<
            std::sync::Mutex<mpsc::UnboundedReceiver<(DeviceId, RemoteKeygenPayload)>>,
        >,
        queued_when_heard: std::sync::Arc<std::sync::Mutex<Option<bool>>>,
    }

    impl UiProtocol for AckProbe {
        fn is_complete(&self) -> Option<frostsnap_coordinator::Completion> {
            None
        }

        fn process_to_user_message(
            &mut self,
            message: frostsnap_core::coordinator::CoordinatorToUserMessage,
        ) -> bool {
            let queued = self.outbound.lock().unwrap().try_recv().is_ok();
            *self.queued_when_heard.lock().unwrap() = Some(queued);
            let _ = message;
            true
        }

        fn poll(&mut self) -> Vec<CoordinatorSendMessage> {
            vec![]
        }

        fn as_any(&self) -> &dyn std::any::Any {
            self
        }

        fn as_mut_any(&mut self) -> &mut dyn std::any::Any {
            self
        }
    }

    /// The core reports an ack to the UI before it asks for the ack's broadcast. If the UI heard
    /// first, the user could confirm while the ack wasn't queued yet, and the session would
    /// finish without ever publishing the ack.
    #[test]
    fn an_ack_is_queued_for_the_group_before_the_screen_hears_of_the_ack() {
        use frostsnap_core::coordinator::{
            CoordinatorToUserKeyGenMessage, CoordinatorToUserMessage,
        };
        let ffi = ffi_coordinator();
        let keygen_id = KeygenId([1; 16]);
        let device = DeviceId([2; 33]);
        let (outbound_tx, outbound_rx) = mpsc::unbounded_channel();
        let queued_when_heard = std::sync::Arc::new(std::sync::Mutex::new(None));
        ffi.start_protocol(AckProbe {
            outbound: std::sync::Arc::new(std::sync::Mutex::new(outbound_rx)),
            queued_when_heard: queued_when_heard.clone(),
        });
        let session = RemoteKeygenSession {
            coord: (*ffi).clone(),
            keygen_id,
            keys: Keys::generate(),
            local_devices: [device].into(),
            participants: vec![],
            state_broadcast: BehaviorBroadcast::seeded(KeyGenState::default()),
        };

        session.drain_outgoing(
            &outbound_tx,
            vec![
                CoordinatorSend::ToUser(CoordinatorToUserMessage::KeyGen {
                    keygen_id,
                    inner: CoordinatorToUserKeyGenMessage::KeyGenAck {
                        from: device,
                        all_acks_received: true,
                    },
                }),
                CoordinatorSend::Broadcast {
                    channel: keygen_id,
                    from: device,
                    payload: BroadcastPayload::RemoteKeygen(RemoteKeygenPayload::Ack(
                        frostsnap_core::SessionHash([3; 32]),
                    )),
                },
            ],
        );

        assert_eq!(*queued_when_heard.lock().unwrap(), Some(true));
    }

    /// Confirming sends every queued ack first. When saving then fails, no wallet exists and
    /// the ceremony ends with a message to start again.
    #[tokio::test]
    async fn confirming_sends_queued_acks_and_a_failed_save_leaves_no_wallet() {
        let ffi = ffi_coordinator();
        let keygen_id = KeygenId([1; 16]);
        let device = DeviceId([2; 33]);
        let session = RemoteKeygenSession {
            coord: (*ffi).clone(),
            keygen_id,
            keys: Keys::generate(),
            local_devices: [device].into(),
            participants: vec![],
            state_broadcast: BehaviorBroadcast::seeded(KeyGenState::default()),
        };
        let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel();
        outbound_tx
            .send((
                device,
                RemoteKeygenPayload::Ack(frostsnap_core::SessionHash([3; 32])),
            ))
            .unwrap();
        let mut sent = Vec::new();

        // No keygen is running, so saving fails like a failed write that rolled back.
        let result = confirm(
            &session,
            &mut outbound_rx,
            |from, _| {
                sent.push(from);
                async { Ok(()) }
            },
            SymmetricKey([4; 32]),
            &CancellationToken::new(),
        )
        .await;

        assert!(result.is_err());
        assert_eq!(sent, vec![device], "the queued ack went out first");
        assert_eq!(
            session.state_broadcast.latest().unwrap().aborted.as_deref(),
            Some(FINALIZE_FAILED)
        );
        assert!(ffi.coordinator.lock().unwrap().iter_keys().next().is_none());
    }
}
