//! FFI surface for the remote recovery lobby. Thin wrapper around
//! `frostsnap_nostr::recovery::RecoveryLobbyClient` exposing a Dart-subscribable
//! state stream and async lifecycle methods.

use crate::api::broadcast::BehaviorBroadcast;
use anyhow::{anyhow, Result};
use flutter_rust_bridge::frb;
use frostsnap_coordinator::Sink;
use frostsnap_core::coordinator::restoration::RecoveringAccessStructure;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::message::HeldShare2;
use frostsnap_core::schnorr_fun::frost::{ShareImage, SharedKey};
use frostsnap_core::{AccessStructureRef, DeviceId, SymmetricKey};
use frostsnap_nostr::keygen::{DeviceKind, ThirdPartySigner};
pub use frostsnap_nostr::recovery::{
    FinishedRecovery, ObservedShare, PendingFinish, RecoveredKey, RecoveryCancelReason,
    RecoveryChannelMetadata, RecoveryLobbyClient, RecoveryLobbyEvent, RecoveryLobbyHandle,
    RecoveryLobbySnapshot, RecoveryLobbyState, RecoveryParticipantInfo, SharePost,
};
use frostsnap_nostr::{Client, EventId, PublicKey};
use frostsnapp_macros::broadcast_handle;
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

/// Why the save check waits while one of our share posts is still in flight.
const POST_IN_FLIGHT: &str = "A key share is still being posted, so saving waits for the post.";

#[frb(non_opaque)]
#[derive(Clone, Debug)]
pub enum RecoveryAwaitOutcome {
    Finished(FinishedRecovery),
    Cancelled,
    Closed,
}

async fn await_outcome(
    closed: &AtomicBool,
    cancelled: &AtomicBool,
    finished_slot: &Mutex<Option<FinishedSlotInner>>,
    state_changed: &Notify,
) -> RecoveryAwaitOutcome {
    loop {
        let notified = state_changed.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();

        if closed.load(Ordering::SeqCst) {
            return RecoveryAwaitOutcome::Closed;
        }
        if cancelled.load(Ordering::SeqCst) {
            return RecoveryAwaitOutcome::Cancelled;
        }
        if let Some(slot) = finished_slot.lock().unwrap().as_ref() {
            return RecoveryAwaitOutcome::Finished(slot.finished.clone());
        }
        notified.await;
    }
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

#[frb(mirror(RecoveryCancelReason))]
pub enum _RecoveryCancelReason {
    LeaderCancelled,
    MalformedMetadata,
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
    /// True when the leader's latest Finish didn't verify, and false again once the lobby
    /// finishes. A failed Finish isn't the end, since a late share or a new Finish can still
    /// finish it. The page hears it on its own stream, so it never depends on the order of this
    /// and the state that comes just before it.
    pub finish_failed: BehaviorBroadcast<bool>,
    pub cancelled: Arc<AtomicBool>,
    pub cancel_reason: Arc<Mutex<Option<RecoveryCancelReason>>>,
    pub cancelled_pre_state: Arc<Mutex<bool>>,
    pub ready: Arc<Notify>,
    pub state_changed: Arc<Notify>,
}

impl RecoveryBridge {
    pub fn new() -> Self {
        Self {
            broadcast: Arc::new(Mutex::new(None)),
            finished_slot: Arc::new(Mutex::new(None)),
            finish_failed: BehaviorBroadcast::seeded(false),
            cancelled: Arc::new(AtomicBool::new(false)),
            cancel_reason: Arc::new(Mutex::new(None)),
            cancelled_pre_state: Arc::new(Mutex::new(false)),
            ready: Arc::new(Notify::new()),
            state_changed: Arc::new(Notify::new()),
        }
    }

    pub fn sink(&self) -> RecoveryBridgeSink {
        RecoveryBridgeSink {
            broadcast: self.broadcast.clone(),
            finished_slot: self.finished_slot.clone(),
            finish_failed: self.finish_failed.clone(),
            cancelled: self.cancelled.clone(),
            cancel_reason: self.cancel_reason.clone(),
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
    finish_failed: BehaviorBroadcast<bool>,
    cancelled: Arc<AtomicBool>,
    cancel_reason: Arc<Mutex<Option<RecoveryCancelReason>>>,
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
                self.finish_failed.add(&false);
                self.state_changed.notify_waiters();
            }
            RecoveryLobbyEvent::FinishVerificationFailed => {
                self.finish_failed.add(&true);
                self.state_changed.notify_waiters();
            }
            RecoveryLobbyEvent::Cancelled { reason } => {
                *self.cancel_reason.lock().unwrap() = Some(reason);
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

broadcast_handle! { pub struct FinishFailedBcast(pub BehaviorBroadcast<bool>); }

#[frb(opaque)]
pub struct RemoteRecoveryLobbyHandle {
    inner: RecoveryLobbyHandle,
    invite_link: String,
    state_broadcast: BehaviorBroadcast<RecoveryLobbySnapshot>,
    #[allow(dead_code)]
    client: Client,
    finished_slot: Arc<Mutex<Option<FinishedSlotInner>>>,
    finish_failed: BehaviorBroadcast<bool>,
    cancelled: Arc<AtomicBool>,
    cancel_reason: Arc<Mutex<Option<RecoveryCancelReason>>>,
    closed: Arc<AtomicBool>,
    state_changed: Arc<Notify>,
    /// Shares this app posted to this lobby during this session, keyed by the post's event id.
    /// Only these count as ours when saving, so an old post of ours replayed into a new lobby
    /// can't make us save a wallet we never chose to recover.
    posted: Mutex<HashMap<EventId, LocalShareBinding>>,
    /// Share posts that haven't come back from the relays yet.
    posts_in_flight: std::sync::atomic::AtomicUsize,
}

/// What the device that held a posted share says about the wallet the share belongs to. Every
/// field is `None` for a share loaded from a physical backup.
#[frb(ignore)]
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct LocalShareBinding {
    pub access_structure_ref: Option<AccessStructureRef>,
    pub threshold: Option<u16>,
    pub purpose: Option<KeyPurpose>,
}

impl From<&HeldShare2> for LocalShareBinding {
    fn from(held: &HeldShare2) -> Self {
        Self {
            access_structure_ref: held.access_structure_ref,
            threshold: held.threshold,
            purpose: held.purpose,
        }
    }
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
            finish_failed: bridge.finish_failed.clone(),
            cancelled: bridge.cancelled.clone(),
            cancel_reason: bridge.cancel_reason.clone(),
            closed: Arc::new(AtomicBool::new(false)),
            state_changed: bridge.state_changed.clone(),
            posted: Mutex::new(HashMap::new()),
            posts_in_flight: std::sync::atomic::AtomicUsize::new(0),
        }
    }

    #[frb(sync)]
    pub fn invite_link(&self) -> String {
        self.invite_link.clone()
    }

    /// Why the lobby stopped, once it has. A lobby with a state can only stop because the
    /// leader cancelled it, since bad metadata stops the lobby before it has one.
    #[frb(sync)]
    pub fn cancel_reason(&self) -> Option<RecoveryCancelReason> {
        self.cancel_reason.lock().unwrap().clone()
    }

    #[frb(sync)]
    pub fn my_pubkey(&self) -> PublicKey {
        let keys = self.inner.runner_handle().signing_keys();
        keys.public_key().into()
    }

    /// Who owns which share of the recovered wallet. This counts every posted share that fits
    /// the recovered key, not only the ones the leader used, so members whose shares weren't
    /// needed for the recovery are still listed as owners.
    #[frb(sync)]
    pub fn channel_participants(&self) -> Vec<frostsnap_nostr::ChannelParticipant> {
        let slot = self.finished_slot.lock().unwrap();
        let (Some(slot), Some(snapshot)) = (slot.as_ref(), self.state_broadcast.latest()) else {
            return Vec::new();
        };
        match slot.ras.shared_key.as_ref() {
            Some(root_shared_key) => share_owners(root_shared_key, &snapshot.state.shares),
            None => Vec::new(),
        }
    }

    #[frb(sync)]
    pub fn sub_state(&self) -> RecoveryLobbyStateBcast {
        RecoveryLobbyStateBcast::new(self.state_broadcast.clone())
    }

    pub async fn announce_presence(&self) -> Result<()> {
        let outcome = self.inner.announce_presence().await?;
        require_relay_success(&outcome, "announce_presence")
    }

    /// Posts a local share. `held_share` is what the device said about the share when it already
    /// held one, and is `None` for a share loaded from a physical backup.
    pub async fn post_share(
        &self,
        post: SharePost,
        held_share: Option<HeldShare2>,
    ) -> Result<EventId> {
        let binding = match &held_share {
            Some(held) => {
                anyhow::ensure!(
                    held.share_image == post.share_image,
                    "The share being posted isn't the one the device holds."
                );
                LocalShareBinding::from(held)
            }
            None => LocalShareBinding::default(),
        };
        // While the post is in flight, the save check can't tell yet whether it counts, so it
        // waits instead of refusing. A leader who finishes meanwhile can't block the save.
        self.posts_in_flight.fetch_add(1, Ordering::SeqCst);
        let published = self.inner.post_share(post).await.and_then(|outcome| {
            require_relay_success(&outcome, "post_share")?;
            Ok(outcome.inner_event_id)
        });
        if let Ok(event_id) = &published {
            self.posted.lock().unwrap().insert(*event_id, binding);
        }
        self.posts_in_flight.fetch_sub(1, Ordering::SeqCst);
        published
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

    /// Waits until the lobby finishes, is cancelled or is closed. A Finish that fails to verify
    /// doesn't end the wait. [`Self::sub_finish_failed`] reports it instead.
    pub async fn await_finished(&self) -> RecoveryAwaitOutcome {
        await_outcome(
            &self.closed,
            &self.cancelled,
            &self.finished_slot,
            &self.state_changed,
        )
        .await
    }

    /// Whether the leader's latest Finish failed to verify, as a stream of its own. A later
    /// Finish, or a late share for a held one, can still finish the lobby.
    #[frb(sync)]
    pub fn sub_finish_failed(&self) -> FinishFailedBcast {
        FinishFailedBcast::new(self.finish_failed.clone())
    }

    /// The shares of ours the recovered wallet would be saved with. Fails with the reason when
    /// the wallet must not be saved, so the app can show it before the user is asked to save.
    #[frb(sync)]
    pub fn shares_to_save(&self) -> Result<Vec<SharePost>> {
        let (local_ras, _) = self.verified_recovery()?;
        let latest = self
            .state_broadcast
            .latest()
            .ok_or_else(|| anyhow!("no recovery lobby snapshot available"))?;
        let images: BTreeSet<ShareImage> = local_ras
            .held_shares
            .iter()
            .map(|share| share.held_share.share_image)
            .collect();
        let posted = self.posted.lock().unwrap();
        Ok(latest
            .state
            .shares
            .iter()
            .filter(|obs| {
                posted.contains_key(&obs.event_id) && images.contains(&obs.post.share_image)
            })
            .map(|obs| obs.post.clone())
            .collect())
    }

    fn verified_recovery(&self) -> Result<(RecoveringAccessStructure, BTreeSet<DeviceId>)> {
        if self.posts_in_flight.load(Ordering::SeqCst) > 0 {
            return Err(anyhow!("{POST_IN_FLIGHT}"));
        }
        let slot = self.finished_slot.lock().unwrap();
        let slot = slot
            .as_ref()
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
        let posted = self.posted.lock().unwrap();
        verified_local_recovery(
            &slot.ras,
            slot.purpose,
            &latest.state.shares,
            &OurPosts {
                me,
                posted: &posted,
            },
        )
    }

    /// Saves the recovered wallet. Runs on a worker thread rather than the async runtime
    /// because consolidating a device waits for the user to confirm on the device.
    pub fn persist_recovered(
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
        let (local_ras, my_local_devices) = self.verified_recovery()?;

        let mut rng = rand::thread_rng();
        coord
            .call_finalize_remote_recovery(
                &local_ras,
                slot.key_name.clone(),
                slot.purpose,
                &my_local_devices,
                encryption_key,
                &mut rng,
            )
            .map_err(|e| anyhow!("finalize_remote_recovery: {e}"))
    }
}

/// Our side of the lobby: who we are and what we posted during this session.
#[frb(ignore)]
pub(crate) struct OurPosts<'a> {
    pub me: PublicKey,
    pub posted: &'a HashMap<EventId, LocalShareBinding>,
}

/// Decides which of our shares the recovered wallet is saved with, and refuses to save it when
/// it can't be ours.
///
/// Only shares we posted to this lobby during this session count, newest first per device, and
/// only if their image lies on the recovered key. A peer's post never counts, so a peer can
/// neither claim one of our devices nor stop us from saving by claiming its id first. A member
/// whose share the leader didn't use still gets its own devices saved.
///
/// A device that already held its share knows which wallet the share belongs to. If that
/// wallet, its threshold or its purpose differs from what was recovered, the recovered key was
/// built to pass through our share without being our wallet, so nothing is saved. A share from a
/// physical backup carries no such facts, which is why the user also compares the check code.
pub(crate) fn verified_local_recovery(
    slot_ras: &RecoveringAccessStructure,
    purpose: KeyPurpose,
    shares: &[ObservedShare],
    ours: &OurPosts<'_>,
) -> Result<(RecoveringAccessStructure, BTreeSet<DeviceId>)> {
    let root_shared_key = slot_ras
        .shared_key
        .as_ref()
        .ok_or_else(|| anyhow!("recovered access structure is missing its shared key"))?;
    let recovered_ref = AccessStructureRef::from_root_shared_key(root_shared_key);

    let mut my_local_devices = BTreeSet::new();
    let mut my_verified_shares = Vec::new();
    let mut seen_devices = BTreeSet::new();

    for obs in shares.iter().rev() {
        if obs.author != ours.me {
            continue;
        }
        let Some(binding) = ours.posted.get(&obs.event_id) else {
            continue;
        };
        // Only a device's newest post counts, even when that post doesn't fit. An older
        // backup the device was loaded with before must not count in its place.
        if !seen_devices.insert(obs.post.device_id) {
            continue;
        }
        if root_shared_key.share_image(obs.post.share_image.index) != obs.post.share_image {
            continue;
        }
        check_binding(binding, recovered_ref, root_shared_key.threshold(), purpose).map_err(
            |reason| {
                anyhow!(
                    "The recovered wallet can't be saved because {} {reason}.",
                    obs.post.device_name
                )
            },
        )?;
        my_local_devices.insert(obs.post.device_id);
        my_verified_shares.push(obs.post.to_recover_share());
    }

    if my_verified_shares.is_empty() {
        return Err(anyhow!(
            "The recovered wallet can't be saved because none of the key shares you posted in this session fit the wallet."
        ));
    }

    let local_ras = RecoveringAccessStructure {
        starting_threshold: slot_ras.starting_threshold,
        held_shares: my_verified_shares,
        shared_key: Some(root_shared_key.clone()),
    };
    Ok((local_ras, my_local_devices))
}

fn check_binding(
    binding: &LocalShareBinding,
    recovered_ref: AccessStructureRef,
    recovered_threshold: usize,
    recovered_purpose: KeyPurpose,
) -> core::result::Result<(), &'static str> {
    if binding
        .access_structure_ref
        .is_some_and(|held| held != recovered_ref)
    {
        return Err("holds a share of a different wallet");
    }
    if binding
        .threshold
        .is_some_and(|held| usize::from(held) != recovered_threshold)
    {
        return Err("holds a share with a different threshold");
    }
    if binding
        .purpose
        .is_some_and(|held| held != recovered_purpose)
    {
        return Err("holds a share for a different network");
    }
    Ok(())
}

/// Every member whose posted shares lie on `root_shared_key`, with the indices of those shares.
/// Share images are public, so anyone in the lobby can repost someone else's. A share more than
/// one member posted is left out, since this lobby can't tell which of them owns the share.
fn share_owners(
    root_shared_key: &SharedKey,
    shares: &[ObservedShare],
) -> Vec<frostsnap_nostr::ChannelParticipant> {
    let mut by_author: BTreeMap<PublicKey, BTreeSet<u32>> = BTreeMap::new();
    for obs in shares {
        let image = obs.post.share_image;
        if root_shared_key.share_image(image.index) != image {
            continue;
        }
        if let Ok(index) = u32::try_from(image.index) {
            by_author.entry(obs.author).or_default().insert(index);
        }
    }
    let owners = by_author
        .into_iter()
        .map(|(pubkey, indices)| (pubkey, indices.into_iter().collect()))
        .collect();
    crate::nostr_settings_state::without_contested_shares(&owners)
        .into_iter()
        .map(
            |(pubkey, share_indices)| frostsnap_nostr::ChannelParticipant {
                pubkey,
                share_indices,
            },
        )
        .collect()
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

    /// The leader can follow a failed Finish with one that works, so the wait goes on, and the
    /// failure clears once the lobby finishes.
    #[test]
    fn await_finished_survives_a_failed_finish() {
        let bridge = RecoveryBridge::new();
        let sink = bridge.sink();
        let closed = AtomicBool::new(false);
        sink.send(RecoveryLobbyEvent::FinishVerificationFailed);
        assert_eq!(bridge.finish_failed.latest(), Some(true));

        let finished = FinishedRecovery {
            access_structure_ref: AccessStructureRef {
                key_id: frostsnap_core::KeyId([1; 32]),
                access_structure_id: frostsnap_core::AccessStructureId([2; 32]),
            },
            share_refs: vec![eid(1)],
        };
        let late_sink = sink.clone();
        let late_finished = finished.clone();
        let finisher = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(50));
            late_sink.send(RecoveryLobbyEvent::Finished(
                late_finished,
                ras_with_key(test_shared_key(3, 5)),
                "wallet".into(),
                PURPOSE,
            ));
        });
        let outcome = futures::executor::block_on(await_outcome(
            &closed,
            &bridge.cancelled,
            &bridge.finished_slot,
            &bridge.state_changed,
        ));
        finisher.join().unwrap();

        assert!(
            matches!(outcome, RecoveryAwaitOutcome::Finished(f) if f.share_refs == finished.share_refs)
        );
        assert_eq!(bridge.finish_failed.latest(), Some(false));
    }
    use frostsnap_core::schnorr_fun::frost::ShareIndex;
    use frostsnap_core::schnorr_fun::fun::{g, marker::*, Scalar, G};

    const PURPOSE: KeyPurpose = KeyPurpose::Test;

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

    /// Every event in `events` counts as posted by us this session, from a physical backup.
    fn posted(events: &[u8]) -> HashMap<EventId, LocalShareBinding> {
        events
            .iter()
            .map(|e| (eid(*e), LocalShareBinding::default()))
            .collect()
    }

    fn verify(
        ras: &RecoveringAccessStructure,
        shares: &[ObservedShare],
        me: PublicKey,
        posted: &HashMap<EventId, LocalShareBinding>,
    ) -> Result<(RecoveringAccessStructure, BTreeSet<DeviceId>)> {
        verified_local_recovery(ras, PURPOSE, shares, &OurPosts { me, posted })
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
        assert!(verify(&ras, &shares, me, &posted(&[])).is_err());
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
        assert!(verify(&ras, &shares, me, &posted(&[3])).is_err());
    }

    #[test]
    fn persist_verification_binds_local_ras_ignoring_peer_device_id_spoof() {
        let key = test_shared_key(5, 7);
        let me = pk(1);
        let attacker = pk(2);
        // Attacker posts a share claiming `did(3)` with share #1 first, then
        // `me` posts the genuine local device `did(3)` with share #2.
        let attacker_obs = obs(1, attacker, did(3), key.share_image(share_idx(1)));
        let my_obs = obs(2, me, did(3), key.share_image(share_idx(2)));
        let slot_ras = RecoveringAccessStructure {
            starting_threshold: Some(2),
            held_shares: vec![attacker_obs.post.to_recover_share()],
            shared_key: Some(key.clone()),
        };
        let shares = vec![attacker_obs, my_obs];

        let (local_ras, devices) = verify(&slot_ras, &shares, me, &posted(&[2])).unwrap();
        assert_eq!(devices, BTreeSet::from([did(3)]));
        let local_map = local_ras.compatible_device_to_share_index().unwrap();
        assert_eq!(local_map.len(), 1);
        assert_eq!(local_map.get(&did(3)), Some(&share_idx(2)));
    }

    #[test]
    fn persist_verification_includes_third_cosigner_device_and_consolidation() {
        let key = test_shared_key(5, 7);
        let peer1 = pk(1);
        let peer2 = pk(2);
        let me = pk(3);

        let peer1_obs = obs(1, peer1, did(1), key.share_image(share_idx(1)));
        let peer2_obs = obs(2, peer2, did(2), key.share_image(share_idx(2)));
        let my_obs = obs(3, me, did(3), key.share_image(share_idx(3)));
        // 2-of-3 recovery finished using only peer1 + peer2 in `slot_ras.held_shares`.
        let slot_ras = RecoveringAccessStructure {
            starting_threshold: Some(2),
            held_shares: vec![
                peer1_obs.post.to_recover_share(),
                peer2_obs.post.to_recover_share(),
            ],
            shared_key: Some(key.clone()),
        };
        let shares = vec![peer1_obs, peer2_obs, my_obs];

        let (local_ras, devices) = verify(&slot_ras, &shares, me, &posted(&[3])).unwrap();
        assert_eq!(devices, BTreeSet::from([did(3)]));
        let local_map = local_ras.compatible_device_to_share_index().unwrap();
        assert_eq!(local_map.len(), 1);
        assert_eq!(local_map.get(&did(3)), Some(&share_idx(3)));
        assert_eq!(
            local_ras.needs_to_consolidate().collect::<BTreeSet<_>>(),
            BTreeSet::from([did(3)])
        );

        let owners = share_owners(&key, &shares);
        let owner_of = |p: PublicKey| {
            owners
                .iter()
                .find(|o| o.pubkey == p)
                .map(|o| o.share_indices.clone())
        };
        assert_eq!(
            owner_of(me),
            Some(vec![3]),
            "an unused share is still owned"
        );
        assert_eq!(owner_of(peer1), Some(vec![1]));
        assert_eq!(owner_of(peer2), Some(vec![2]));
    }

    #[test]
    fn persist_verification_accepts_matching_local_share() {
        let key = test_shared_key(5, 7);
        let ras = ras_with_key(key.clone());
        let me = pk(1);
        let peer = pk(2);
        let shares = vec![
            obs(1, me, did(1), key.share_image(share_idx(1))),
            obs(2, peer, did(2), key.share_image(share_idx(2))),
        ];
        let (local_ras, verified) = verify(&ras, &shares, me, &posted(&[1])).unwrap();
        assert_eq!(verified, BTreeSet::from([did(1)]));
        let local_map = local_ras.compatible_device_to_share_index().unwrap();
        assert_eq!(local_map.len(), 1);
        assert_eq!(local_map.get(&did(1)), Some(&share_idx(1)));
    }

    /// An old post of ours, replayed by someone into a new lobby, isn't ours to save with.
    #[test]
    fn persist_verification_ignores_our_posts_from_another_session() {
        let key = test_shared_key(5, 7);
        let ras = ras_with_key(key.clone());
        let me = pk(1);
        let peer = pk(2);
        let shares = vec![
            obs(1, me, did(1), key.share_image(share_idx(1))),
            obs(2, peer, did(2), key.share_image(share_idx(2))),
        ];
        assert!(verify(&ras, &shares, me, &posted(&[])).is_err());
    }

    /// A key built to pass through our share's image is refused when the device holding that
    /// share knows it belongs to a different wallet.
    #[test]
    fn persist_verification_rejects_a_key_built_around_our_share() {
        let real_key = test_shared_key(5, 7);
        let rogue_key = {
            // Any second point gives a line through our share at index 1.
            let ours = real_key.share_image(share_idx(1));
            let other = test_shared_key(23, 29).share_image(share_idx(2));
            frostsnap_core::schnorr_fun::frost::SharedKey::from_share_images([ours, other])
                .non_zero()
                .unwrap()
        };
        assert_eq!(
            rogue_key.share_image(share_idx(1)),
            real_key.share_image(share_idx(1))
        );
        let me = pk(1);
        let attacker = pk(2);
        let shares = vec![
            obs(1, me, did(1), real_key.share_image(share_idx(1))),
            obs(2, attacker, did(2), rogue_key.share_image(share_idx(2))),
        ];
        let device_knows = LocalShareBinding {
            access_structure_ref: Some(AccessStructureRef::from_root_shared_key(&real_key)),
            threshold: Some(2),
            purpose: Some(PURPOSE),
        };
        let posted = HashMap::from([(eid(1), device_knows.clone())]);

        assert!(verify(&ras_with_key(rogue_key), &shares, me, &posted).is_err());
        assert!(verify(&ras_with_key(real_key), &shares, me, &posted).is_ok());
    }

    #[test]
    fn persist_verification_rejects_a_different_threshold_or_purpose() {
        let key = test_shared_key(5, 7);
        let me = pk(1);
        let shares = vec![obs(1, me, did(1), key.share_image(share_idx(1)))];
        let with = |binding: LocalShareBinding| HashMap::from([(eid(1), binding)]);

        let three_of_n = LocalShareBinding {
            threshold: Some(3),
            ..Default::default()
        };
        assert!(verify(&ras_with_key(key.clone()), &shares, me, &with(three_of_n)).is_err());

        let other_purpose = LocalShareBinding {
            purpose: Some(KeyPurpose::Nostr),
            ..Default::default()
        };
        assert!(verify(&ras_with_key(key), &shares, me, &with(other_purpose)).is_err());
    }

    /// When we post twice for one device, the newer post is the one that counts.
    #[test]
    fn persist_verification_keeps_the_newest_post_per_device() {
        let key = test_shared_key(5, 7);
        let me = pk(1);
        let shares = vec![
            obs(1, me, did(1), key.share_image(share_idx(1))),
            obs(2, me, did(1), key.share_image(share_idx(2))),
        ];
        let (local_ras, _) = verify(&ras_with_key(key), &shares, me, &posted(&[1, 2])).unwrap();
        let local_map = local_ras.compatible_device_to_share_index().unwrap();
        assert_eq!(local_map.get(&did(1)), Some(&share_idx(2)));
    }

    /// Someone who reposts another member's public share image must not become its owner, and
    /// the member who posted the share first isn't trusted with it either.
    #[test]
    fn a_copied_share_image_owns_nothing() {
        let key = test_shared_key(5, 7);
        let alice = pk(1);
        let bob = pk(2);
        let mallory = pk(0);
        let shares = vec![
            obs(1, alice, did(1), key.share_image(share_idx(1))),
            obs(2, bob, did(2), key.share_image(share_idx(2))),
            obs(3, mallory, did(3), key.share_image(share_idx(1))),
        ];
        let owners = share_owners(&key, &shares);
        assert_eq!(owners.len(), 1);
        assert_eq!(owners[0].pubkey, bob);
        assert_eq!(owners[0].share_indices, vec![2]);
    }

    /// A device that was loaded with one backup and then another counts only with the newer
    /// post, even when the older one is the one that fits.
    #[test]
    fn persist_verification_ignores_an_older_post_when_the_newer_one_does_not_fit() {
        let key = test_shared_key(5, 7);
        let other = test_shared_key(9, 11);
        let me = pk(1);
        let shares = vec![
            obs(1, me, did(1), key.share_image(share_idx(1))),
            obs(2, me, did(1), other.share_image(share_idx(2))),
        ];
        assert!(verify(&ras_with_key(key), &shares, me, &posted(&[1, 2])).is_err());
    }
}
