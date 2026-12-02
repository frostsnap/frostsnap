//! FFI surface for the remote recovery lobby. Thin wrapper around
//! `frostsnap_nostr::recovery::RecoveryLobbyClient` exposing a Dart-subscribable
//! state stream and async lifecycle methods.

use crate::api::broadcast::BehaviorBroadcast;
use anyhow::{anyhow, Result};
use flutter_rust_bridge::frb;
use frostsnap_coordinator::Sink;
use frostsnap_core::coordinator::restoration::RecoveringAccessStructure;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::schnorr_fun::frost::ShareImage;
use frostsnap_core::{AccessStructureRef, DeviceId, SymmetricKey};
use frostsnap_nostr::keygen::{DeviceKind, ThirdPartySigner};
pub use frostsnap_nostr::recovery::{
    FinishedRecovery, ObservedShare, PendingFinish, RecoveredKey, RecoveryChannelMetadata,
    RecoveryLobbyClient, RecoveryLobbyEvent, RecoveryLobbyHandle, RecoveryLobbySnapshot,
    RecoveryLobbyState, RecoveryParticipantInfo, SharePost,
};
use frostsnap_nostr::{Client, EventId, PublicKey};
use frostsnapp_macros::broadcast_handle;
use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[frb(non_opaque)]
#[derive(Clone, Debug)]
pub enum RecoveryAwaitOutcome {
    Finished(FinishedRecovery),
    Cancelled,
    Closed,
}

#[frb(ignore)]
pub(crate) struct FinishedSlotInner {
    pub finished: FinishedRecovery,
    pub ras: RecoveringAccessStructure,
    pub key_name: String,
    pub purpose: KeyPurpose,
}

#[frb(mirror(SharePost), non_opaque)]
pub struct _SharePost {
    pub device_id: DeviceId,
    pub device_name: String,
    pub device_kind: DeviceKind,
    pub share_image: ShareImage,
    pub needs_consolidation: bool,
    pub third_party: Option<ThirdPartySigner>,
}

#[frb(mirror(ObservedShare), non_opaque)]
pub struct _ObservedShare {
    pub event_id: EventId,
    pub author: PublicKey,
    pub post: SharePost,
}

#[frb(mirror(RecoveryParticipantInfo), non_opaque)]
pub struct _RecoveryParticipantInfo {
    pub pubkey: PublicKey,
    pub joined_at_secs: u64,
    pub posted_shares: Vec<EventId>,
    pub left: bool,
}

#[frb(mirror(RecoveryChannelMetadata), non_opaque)]
pub struct _RecoveryChannelMetadata {
    pub key_name: String,
    pub purpose: KeyPurpose,
    pub threshold_hint: Option<u16>,
}

#[frb(mirror(RecoveredKey), non_opaque)]
pub struct _RecoveredKey {
    pub access_structure_ref: AccessStructureRef,
    pub winning_share_refs: Vec<EventId>,
}

#[frb(mirror(FinishedRecovery), non_opaque)]
pub struct _FinishedRecovery {
    pub access_structure_ref: AccessStructureRef,
    pub share_refs: Vec<EventId>,
}

#[frb(mirror(RecoveryLobbyState), non_opaque)]
pub struct _RecoveryLobbyState {
    pub metadata: RecoveryChannelMetadata,
    pub leader: PublicKey,
    pub participants: HashMap<PublicKey, RecoveryParticipantInfo>,
    pub shares: Vec<ObservedShare>,
    pub current_recovery: Option<RecoveredKey>,
    pub finished: Option<FinishedRecovery>,
    pub cancelled: bool,
    pub too_many_shares: bool,
    pub pending_finish: Option<PendingFinish>,
}

#[frb(mirror(PendingFinish), non_opaque)]
pub struct _PendingFinish {
    pub missing: u32,
    pub total: u32,
    pub gave_up: bool,
}

#[frb(
    mirror(RecoveryLobbySnapshot),
    non_opaque,
    dart_code = "
  NostrProfile? profileOf(PublicKey pubkey) {
    for (final m in members) {
      if (m.pubkey == pubkey) return m.profile;
    }
    return null;
  }
"
)]
pub struct _RecoveryLobbySnapshot {
    pub state: RecoveryLobbyState,
    pub members: Vec<crate::api::nostr::GroupMember>,
}

#[frb(ignore)]
pub(crate) struct RecoveryBridge {
    pub broadcast: Arc<Mutex<Option<BehaviorBroadcast<RecoveryLobbySnapshot>>>>,
    pub finished_slot: Arc<Mutex<Option<FinishedSlotInner>>>,
    pub verification_failed: Arc<Mutex<bool>>,
    pub cancelled: Arc<AtomicBool>,
    pub cancelled_pre_state: Arc<Mutex<bool>>,
    pub ready: Arc<Notify>,
    pub state_changed: Arc<Notify>,
}

impl RecoveryBridge {
    pub fn new() -> Self {
        Self {
            broadcast: Arc::new(Mutex::new(None)),
            finished_slot: Arc::new(Mutex::new(None)),
            verification_failed: Arc::new(Mutex::new(false)),
            cancelled: Arc::new(AtomicBool::new(false)),
            cancelled_pre_state: Arc::new(Mutex::new(false)),
            ready: Arc::new(Notify::new()),
            state_changed: Arc::new(Notify::new()),
        }
    }

    pub fn sink(&self) -> RecoveryBridgeSink {
        RecoveryBridgeSink {
            broadcast: self.broadcast.clone(),
            finished_slot: self.finished_slot.clone(),
            verification_failed: self.verification_failed.clone(),
            cancelled: self.cancelled.clone(),
            cancelled_pre_state: self.cancelled_pre_state.clone(),
            ready: self.ready.clone(),
            state_changed: self.state_changed.clone(),
        }
    }
}

#[derive(Clone)]
pub(crate) struct RecoveryBridgeSink {
    broadcast: Arc<Mutex<Option<BehaviorBroadcast<RecoveryLobbySnapshot>>>>,
    finished_slot: Arc<Mutex<Option<FinishedSlotInner>>>,
    verification_failed: Arc<Mutex<bool>>,
    cancelled: Arc<AtomicBool>,
    cancelled_pre_state: Arc<Mutex<bool>>,
    ready: Arc<Notify>,
    state_changed: Arc<Notify>,
}

impl Sink<RecoveryLobbyEvent> for RecoveryBridgeSink {
    fn send(&self, event: RecoveryLobbyEvent) {
        match event {
            RecoveryLobbyEvent::StateChanged(state) => {
                if state.state.cancelled {
                    self.cancelled.store(true, Ordering::SeqCst);
                }
                let mut slot = self.broadcast.lock().unwrap();
                match slot.as_ref() {
                    Some(bcast) => {
                        bcast.add(&state);
                    }
                    None => {
                        *slot = Some(BehaviorBroadcast::seeded(state));
                        drop(slot);
                        self.ready.notify_waiters();
                    }
                }
                self.state_changed.notify_waiters();
            }
            RecoveryLobbyEvent::RecoveryAvailable(_) => {
                self.state_changed.notify_waiters();
            }
            RecoveryLobbyEvent::Finished(finished, ras, key_name, purpose) => {
                *self.finished_slot.lock().unwrap() = Some(FinishedSlotInner {
                    finished,
                    ras,
                    key_name,
                    purpose,
                });
                self.state_changed.notify_waiters();
            }
            RecoveryLobbyEvent::FinishVerificationFailed => {
                *self.verification_failed.lock().unwrap() = true;
                self.state_changed.notify_waiters();
            }
            RecoveryLobbyEvent::Cancelled { .. } => {
                self.cancelled.store(true, Ordering::SeqCst);
                let bcast_present = self.broadcast.lock().unwrap().is_some();
                if !bcast_present {
                    *self.cancelled_pre_state.lock().unwrap() = true;
                    self.ready.notify_waiters();
                }
                self.state_changed.notify_waiters();
            }
        }
    }
}

broadcast_handle! { pub struct RecoveryLobbyStateBcast(pub BehaviorBroadcast<RecoveryLobbySnapshot>); }

#[frb(opaque)]
pub struct RemoteRecoveryLobbyHandle {
    inner: RecoveryLobbyHandle,
    invite_link: String,
    state_broadcast: BehaviorBroadcast<RecoveryLobbySnapshot>,
    #[allow(dead_code)]
    client: Client,
    finished_slot: Arc<Mutex<Option<FinishedSlotInner>>>,
    verification_failed: Arc<Mutex<bool>>,
    cancelled: Arc<AtomicBool>,
    closed: Arc<AtomicBool>,
    state_changed: Arc<Notify>,
}

impl RemoteRecoveryLobbyHandle {
    #[frb(ignore)]
    pub(crate) fn from_bridge(
        inner: RecoveryLobbyHandle,
        invite_link: String,
        client: Client,
        broadcast: BehaviorBroadcast<RecoveryLobbySnapshot>,
        bridge: &RecoveryBridge,
    ) -> Self {
        Self {
            inner,
            invite_link,
            state_broadcast: broadcast,
            client,
            finished_slot: bridge.finished_slot.clone(),
            verification_failed: bridge.verification_failed.clone(),
            cancelled: bridge.cancelled.clone(),
            closed: Arc::new(AtomicBool::new(false)),
            state_changed: bridge.state_changed.clone(),
        }
    }

    #[frb(sync)]
    pub fn invite_link(&self) -> String {
        self.invite_link.clone()
    }

    #[frb(sync)]
    pub fn my_pubkey(&self) -> PublicKey {
        let keys = self.inner.runner_handle().signing_keys();
        keys.public_key().into()
    }

    #[frb(sync)]
    pub fn channel_participants(&self) -> Vec<frostsnap_nostr::ChannelParticipant> {
        self.state_broadcast
            .latest()
            .map(|snapshot| snapshot.state.channel_participants())
            .unwrap_or_default()
    }

    #[frb(sync)]
    pub fn sub_state(&self) -> RecoveryLobbyStateBcast {
        RecoveryLobbyStateBcast::new(self.state_broadcast.clone())
    }

    pub async fn announce_presence(&self) -> Result<()> {
        let outcome = self.inner.announce_presence().await?;
        require_relay_success(&outcome, "announce_presence")
    }

    pub async fn post_share(&self, post: SharePost) -> Result<EventId> {
        let outcome = self.inner.post_share(post).await?;
        require_relay_success(&outcome, "post_share")?;
        Ok(outcome.inner_event_id)
    }

    pub async fn finish(&self, share_refs: Vec<EventId>) -> Result<()> {
        let outcome = self.inner.finish(share_refs).await?;
        require_relay_success(&outcome, "finish")
    }

    pub async fn leave(&self) -> Result<()> {
        let outcome = self.inner.leave().await?;
        require_relay_success(&outcome, "leave")
    }

    pub async fn cancel(&self) -> Result<()> {
        let outcome = self.inner.cancel_lobby().await?;
        require_relay_success(&outcome, "cancel")
    }

    #[frb(sync)]
    pub fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.inner.runner_handle().shutdown();
        self.state_changed.notify_waiters();
    }

    pub async fn await_finished(&self) -> Result<RecoveryAwaitOutcome> {
        loop {
            let notified = self.state_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if self.closed.load(Ordering::SeqCst) {
                return Ok(RecoveryAwaitOutcome::Closed);
            }
            if self.cancelled.load(Ordering::SeqCst) {
                return Ok(RecoveryAwaitOutcome::Cancelled);
            }
            if *self.verification_failed.lock().unwrap() {
                return Err(anyhow!("finish verification failed"));
            }
            if let Some(slot) = self.finished_slot.lock().unwrap().as_ref() {
                return Ok(RecoveryAwaitOutcome::Finished(slot.finished.clone()));
            }
            notified.await;
        }
    }

    pub async fn persist_recovered(
        &self,
        coord: &crate::api::coordinator::Coordinator,
        encryption_key: SymmetricKey,
    ) -> Result<AccessStructureRef> {
        let slot = self
            .finished_slot
            .lock()
            .unwrap()
            .as_ref()
            .map(|s| FinishedSlotInner {
                finished: s.finished.clone(),
                ras: s.ras.clone(),
                key_name: s.key_name.clone(),
                purpose: s.purpose,
            })
            .ok_or_else(|| anyhow!("recovery not finished yet"))?;

        let me: PublicKey = self
            .inner
            .runner_handle()
            .signing_keys()
            .public_key()
            .into();
        let latest = self
            .state_broadcast
            .latest()
            .ok_or_else(|| anyhow!("no recovery lobby snapshot available"))?;
        let my_local_devices =
            verified_local_recovery_devices(&slot.ras, &latest.state.shares, me)?;

        let mut rng = rand::thread_rng();
        coord
            .call_finalize_remote_recovery(
                &slot.ras,
                slot.key_name.clone(),
                slot.purpose,
                &my_local_devices,
                encryption_key,
                &mut rng,
            )
            .map_err(|e| anyhow!("finalize_remote_recovery: {e}"))
    }
}

/// Fail-closed F4 wallet-swap & F3 first-owner `DeviceId` verification at the
/// app persistence boundary: only locally authored shares whose `DeviceId` was
/// first claimed by `me` and whose `ShareImage` cryptographically evaluates on
/// the recovered `SharedKey` qualify. Refuses persistence if none qualify.
pub(crate) fn verified_local_recovery_devices(
    ras: &RecoveringAccessStructure,
    shares: &[ObservedShare],
    me: PublicKey,
) -> Result<BTreeSet<DeviceId>> {
    let root_shared_key = ras
        .shared_key
        .as_ref()
        .ok_or_else(|| anyhow!("recovered access structure is missing its shared key"))?;

    let mut first_owner: HashMap<DeviceId, PublicKey> = HashMap::new();
    let mut verified_local_devices = BTreeSet::new();

    for obs in shares {
        let owner = *first_owner.entry(obs.post.device_id).or_insert(obs.author);
        if obs.author == me
            && owner == me
            && root_shared_key.share_image(obs.post.share_image.index) == obs.post.share_image
        {
            verified_local_devices.insert(obs.post.device_id);
        }
    }

    if verified_local_devices.is_empty() {
        return Err(anyhow!(
            "refusing to save recovered wallet: none of your local key shares match the recovered wallet"
        ));
    }
    Ok(verified_local_devices)
}

fn require_relay_success(
    outcome: &frostsnap_nostr::channel_runner::SendOutcome,
    label: &str,
) -> Result<()> {
    if outcome.any_relay_success() {
        Ok(())
    } else {
        Err(anyhow!(
            "{label}: no relay accepted publish: {:?}",
            outcome.relay_failed
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::num::NonZeroU32;
    use frostsnap_core::schnorr_fun::frost::{ShareIndex, SharedKey};
    use frostsnap_core::schnorr_fun::fun::{g, marker::*, Scalar, G};

    fn test_shared_key(a0: u32, a1: u32) -> SharedKey {
        let s0 = Scalar::<Public, NonZero>::from(NonZeroU32::new(a0).unwrap());
        let s1 = Scalar::<Public, NonZero>::from(NonZeroU32::new(a1).unwrap());
        let c0 = g!(s0 * G).normalize().mark_zero();
        let c1 = g!(s1 * G).normalize().mark_zero();
        SharedKey::from_poly(vec![c0, c1]).non_zero().unwrap()
    }

    fn pk(byte: u8) -> PublicKey {
        PublicKey([byte; 32])
    }

    fn did(byte: u8) -> DeviceId {
        DeviceId([byte; 33])
    }

    fn eid(byte: u8) -> EventId {
        EventId([byte; 32])
    }

    fn share_idx(i: u32) -> ShareIndex {
        ShareIndex::from(NonZeroU32::new(i).unwrap())
    }

    fn obs(
        event_byte: u8,
        author: PublicKey,
        device_id: DeviceId,
        share_image: ShareImage,
    ) -> ObservedShare {
        ObservedShare {
            event_id: eid(event_byte),
            author,
            post: SharePost {
                device_id,
                device_name: "dev".into(),
                device_kind: DeviceKind::Frostsnap,
                share_image,
                needs_consolidation: true,
                third_party: None,
            },
        }
    }

    fn ras_with_key(shared_key: SharedKey) -> RecoveringAccessStructure {
        RecoveringAccessStructure {
            starting_threshold: Some(2),
            held_shares: vec![],
            shared_key: Some(shared_key),
        }
    }

    #[test]
    fn persist_verification_rejects_wallet_swap_without_local_share() {
        let attacker_key = test_shared_key(11, 13);
        let ras = ras_with_key(attacker_key.clone());
        let me = pk(1);
        let attacker = pk(2);
        let shares = vec![
            obs(1, attacker, did(1), attacker_key.share_image(share_idx(1))),
            obs(2, attacker, did(2), attacker_key.share_image(share_idx(2))),
        ];
        assert!(verified_local_recovery_devices(&ras, &shares, me).is_err());
    }

    #[test]
    fn persist_verification_rejects_mismatched_local_share_image() {
        let attacker_key = test_shared_key(11, 13);
        let victim_key = test_shared_key(7, 19);
        let ras = ras_with_key(attacker_key.clone());
        let me = pk(1);
        let attacker = pk(2);
        let shares = vec![
            obs(1, attacker, did(1), attacker_key.share_image(share_idx(1))),
            obs(2, attacker, did(2), attacker_key.share_image(share_idx(2))),
            obs(3, me, did(3), victim_key.share_image(share_idx(1))),
        ];
        assert!(verified_local_recovery_devices(&ras, &shares, me).is_err());
    }

    #[test]
    fn persist_verification_blocks_first_owner_device_id_spoofing() {
        let key = test_shared_key(5, 7);
        let ras = ras_with_key(key.clone());
        let me = pk(1);
        let attacker = pk(2);
        // Attacker posts a share claiming `did(3)` first, then victim posts with `did(3)`.
        let shares = vec![
            obs(1, attacker, did(3), key.share_image(share_idx(1))),
            obs(2, me, did(3), key.share_image(share_idx(2))),
        ];
        assert!(verified_local_recovery_devices(&ras, &shares, me).is_err());
    }

    #[test]
    fn persist_verification_accepts_first_owned_matching_local_share() {
        let key = test_shared_key(5, 7);
        let ras = ras_with_key(key.clone());
        let me = pk(1);
        let peer = pk(2);
        let shares = vec![
            obs(1, me, did(1), key.share_image(share_idx(1))),
            obs(2, peer, did(2), key.share_image(share_idx(2))),
        ];
        let verified = verified_local_recovery_devices(&ras, &shares, me).unwrap();
        assert_eq!(verified, BTreeSet::from([did(1)]));
    }
}
