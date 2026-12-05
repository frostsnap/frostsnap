//! FFI surface for the remote keygen lobby. Thin wrapper around
//! `frostsnap_nostr::keygen::LobbyClient` exposing a Dart-subscribable state
//! stream and async lifecycle methods.

use crate::api::broadcast::BehaviorBroadcast;
use anyhow::{anyhow, Result};
use flutter_rust_bridge::frb;
use frostsnap_coordinator::Sink;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::DeviceId;
use frostsnap_nostr::channel::ChannelKeys;
pub use frostsnap_nostr::keygen::CancelReason;
pub use frostsnap_nostr::keygen::{
    DeviceKind, DeviceRegistration, LobbySnapshot, LobbyState, ParticipantInfo, ParticipantStatus,
    ResolvedKeygen, SelectedCoordinator, SelectedParticipant, ThirdPartySigner,
};
use frostsnap_nostr::keygen::{LobbyEvent, LobbyHandle};
use frostsnap_nostr::{Client, EventId, Keys, PublicKey};
use frostsnapp_macros::broadcast_handle;
use std::sync::{Arc, Mutex};
use tokio::sync::Notify;

#[frb(mirror(DeviceKind), non_opaque)]
pub enum _DeviceKind {
    Frostsnap,
    AppKey,
}

#[frb(mirror(DeviceRegistration), non_opaque)]
pub struct _DeviceRegistration {
    pub device_id: DeviceId,
    pub name: String,
    pub kind: DeviceKind,
    pub third_party: Option<ThirdPartySigner>,
}

#[frb(mirror(ThirdPartySigner), non_opaque)]
pub struct _ThirdPartySigner {
    pub manufacturer: String,
    pub model: String,
}

#[frb(mirror(ParticipantStatus), non_opaque)]
pub enum _ParticipantStatus {
    Joining,
    Ready,
}

#[frb(mirror(ParticipantInfo), non_opaque)]
pub struct _ParticipantInfo {
    pub pubkey: PublicKey,
    pub status: ParticipantStatus,
    pub devices: Vec<DeviceRegistration>,
    pub register_event_id: Option<EventId>,
}

#[frb(mirror(SelectedParticipant), non_opaque)]
pub struct _SelectedParticipant {
    pub pubkey: PublicKey,
    pub devices: Vec<DeviceRegistration>,
}

/// Opaque mirror of `frostsnap_nostr::keygen::ResolvedKeygen` so `&self` calls
/// borrow the handle instead of moving/disposing opaque inner fields.
#[frb(mirror(ResolvedKeygen), opaque)]
pub struct _ResolvedKeygen {}

#[frb(external)]
impl ResolvedKeygen {
    #[frb(sync)]
    pub fn includes(&self, _pubkey: &PublicKey) -> bool {}

    #[frb(sync)]
    pub fn all_acked(&self) -> bool {}
}

pub trait ResolvedKeygenExt {
    #[frb(sync, getter)]
    fn keygen_event_id(&self) -> EventId;

    #[frb(sync, getter)]
    fn threshold(&self) -> u16;

    #[frb(sync, getter)]
    fn participants(&self) -> Vec<SelectedParticipant>;

    #[frb(sync, getter)]
    fn acked(&self) -> Vec<PublicKey>;
}

impl ResolvedKeygenExt for ResolvedKeygen {
    #[frb(sync, getter)]
    fn keygen_event_id(&self) -> EventId {
        self.keygen_event_id
    }

    #[frb(sync, getter)]
    fn threshold(&self) -> u16 {
        self.threshold
    }

    #[frb(sync, getter)]
    fn participants(&self) -> Vec<SelectedParticipant> {
        self.participants.clone()
    }

    #[frb(sync, getter)]
    fn acked(&self) -> Vec<PublicKey> {
        self.acked.clone()
    }
}

#[frb(
    mirror(LobbyState),
    non_opaque,
    dart_code = "
  bool allReady() =>
      participants.isNotEmpty &&
      participants.values.every((p) => p.status == ParticipantStatus.ready);

  int totalDeviceCount() => participants.values
      .fold(0, (sum, p) => sum + p.devices.length);
"
)]
pub struct _LobbyState {
    pub initiator: Option<PublicKey>,
    pub key_name: Option<String>,
    pub purpose: Option<KeyPurpose>,
    pub participants: std::collections::HashMap<PublicKey, ParticipantInfo>,
    pub keygen: Option<ResolvedKeygen>,
    pub cancelled: bool,
}

#[frb(mirror(SelectedCoordinator), non_opaque)]
pub struct _SelectedCoordinator {
    pub register_event_id: EventId,
    pub pubkey: PublicKey,
}

#[frb(
    mirror(LobbySnapshot),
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
pub struct _LobbySnapshot {
    pub state: LobbyState,
    pub members: Vec<crate::api::nostr::GroupMember>,
}

#[frb(ignore)]
#[derive(Clone)]
pub(crate) struct SessionInit {
    pub resolved: ResolvedKeygen,
    pub channel_keys: ChannelKeys,
}

#[frb(mirror(CancelReason))]
pub enum _CancelReason {
    HostCancelled,
    SelectedMemberLeft,
    HostEquivocated,
}

#[derive(Clone)]
struct LobbyBridgeSink {
    broadcast: BehaviorBroadcast<LobbySnapshot>,
    session_init: Arc<Mutex<Option<SessionInit>>>,
    cancel_reason: Arc<Mutex<Option<CancelReason>>>,
    state_changed: Arc<Notify>,
}

impl Sink<LobbyEvent> for LobbyBridgeSink {
    fn send(&self, event: LobbyEvent) {
        match event {
            LobbyEvent::LobbyChanged(state) => {
                self.broadcast.add(&state);
                self.state_changed.notify_waiters();
            }
            LobbyEvent::KeygenResolved {
                resolved,
                channel_keys,
            } => {
                *self.session_init.lock().unwrap() = Some(SessionInit {
                    resolved,
                    channel_keys,
                });
                self.state_changed.notify_waiters();
            }
            LobbyEvent::AllAcked => {
                self.state_changed.notify_waiters();
            }
            LobbyEvent::Cancelled { reason } => {
                // The reason is in place before the cancelled state goes out, so the page that
                // reacts to that state can read it.
                *self.cancel_reason.lock().unwrap() = Some(reason);
                if let Some(mut snapshot) = self.broadcast.latest() {
                    if !snapshot.state.cancelled {
                        snapshot.state.cancelled = true;
                        self.broadcast.add(&snapshot);
                    }
                }
                self.state_changed.notify_waiters();
            }
        }
    }
}

/// Opaque handoff from keygen lobby to `Coordinator::start_remote_keygen`.
#[frb(opaque)]
pub struct KeygenStartArgs {
    pub(crate) keys: Keys,
    pub(crate) resolved: ResolvedKeygen,
    pub(crate) channel_keys: ChannelKeys,
    pub(crate) client: Client,
}

broadcast_handle! { pub struct LobbyStateBcast(pub BehaviorBroadcast<LobbySnapshot>); }

#[frb(opaque)]
pub struct RemoteLobbyHandle {
    handle: LobbyHandle,
    keys: Keys,
    invite_link: String,
    state_broadcast: BehaviorBroadcast<LobbySnapshot>,
    client: Client,
    session_init: Arc<Mutex<Option<SessionInit>>>,
    cancel_reason: Arc<Mutex<Option<CancelReason>>>,
    closed: Arc<std::sync::atomic::AtomicBool>,
    state_changed: Arc<Notify>,
}

async fn await_host(
    broadcast: &BehaviorBroadcast<LobbySnapshot>,
    state_changed: &Notify,
    timeout: std::time::Duration,
) -> bool {
    let host_or_cancel = async {
        loop {
            let notified = state_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            if broadcast
                .latest()
                .is_some_and(|s| s.state.initiator.is_some() || s.state.cancelled)
            {
                return;
            }
            notified.await;
        }
    };
    tokio::time::timeout(timeout, host_or_cancel).await.is_ok()
}

#[frb(ignore)]
pub(crate) struct LobbyBridge {
    pub broadcast: BehaviorBroadcast<LobbySnapshot>,
    pub session_init: Arc<Mutex<Option<SessionInit>>>,
    pub cancel_reason: Arc<Mutex<Option<CancelReason>>>,
    pub state_changed: Arc<Notify>,
}

impl RemoteLobbyHandle {
    pub(crate) fn new(
        handle: LobbyHandle,
        keys: Keys,
        invite_link: String,
        client: Client,
        bridge: LobbyBridge,
    ) -> Self {
        Self {
            handle,
            keys,
            invite_link,
            state_broadcast: bridge.broadcast,
            client,
            session_init: bridge.session_init,
            cancel_reason: bridge.cancel_reason,
            closed: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            state_changed: bridge.state_changed,
        }
    }

    pub(crate) fn build_bridge() -> (LobbyBridge, impl Sink<LobbyEvent> + Clone) {
        let broadcast = BehaviorBroadcast::seeded(LobbySnapshot::default());
        let session_init: Arc<Mutex<Option<SessionInit>>> = Default::default();
        let cancel_reason: Arc<Mutex<Option<CancelReason>>> = Default::default();
        let state_changed: Arc<Notify> = Arc::new(Notify::new());
        let sink = LobbyBridgeSink {
            broadcast: broadcast.clone(),
            session_init: session_init.clone(),
            cancel_reason: cancel_reason.clone(),
            state_changed: state_changed.clone(),
        };
        (
            LobbyBridge {
                broadcast,
                session_init,
                cancel_reason,
                state_changed,
            },
            sink,
        )
    }

    /// Waits until the host's creation event names the lobby's host, or the lobby is cancelled.
    /// Returns false when neither happened within `timeout`.
    #[frb(ignore)]
    pub(crate) async fn await_host(&self, timeout: std::time::Duration) -> bool {
        await_host(&self.state_broadcast, &self.state_changed, timeout).await
    }

    #[frb(sync)]
    pub fn invite_link(&self) -> String {
        self.invite_link.clone()
    }

    #[frb(sync)]
    pub fn my_pubkey(&self) -> PublicKey {
        self.keys.public_key().into()
    }

    /// Why the lobby stopped, once it has.
    #[frb(sync)]
    pub fn cancel_reason(&self) -> Option<CancelReason> {
        self.cancel_reason.lock().unwrap().clone()
    }

    #[frb(sync)]
    pub fn sub_state(&self) -> LobbyStateBcast {
        LobbyStateBcast::new(self.state_broadcast.clone())
    }

    pub async fn announce_presence(&self) -> Result<()> {
        self.handle.announce_presence(&self.keys).await?;
        Ok(())
    }

    pub async fn mark_ready(&self, devices: Vec<DeviceRegistration>) -> Result<()> {
        let outcome = self.handle.register_devices(&self.keys, devices).await?;
        if !outcome.any_relay_success() {
            return Err(anyhow!(
                "no relay accepted the registration: {:?}",
                outcome.relay_failed
            ));
        }
        Ok(())
    }

    pub async fn leave(&self) -> Result<()> {
        self.handle.leave(&self.keys).await?;
        Ok(())
    }

    pub async fn cancel(&self) -> Result<()> {
        self.handle.cancel_lobby(&self.keys).await?;
        Ok(())
    }

    pub async fn ack_keygen(&self, start_keygen_event_id: EventId) -> Result<()> {
        let outcome = self
            .handle
            .ack_keygen(&self.keys, start_keygen_event_id)
            .await?;
        if !outcome.any_relay_success() {
            return Err(anyhow!(
                "no relay accepted AckKeygen: {:?}",
                outcome.relay_failed
            ));
        }
        Ok(())
    }

    pub async fn start_keygen(
        &self,
        threshold: u16,
        selected: Vec<SelectedCoordinator>,
    ) -> Result<()> {
        let outcome = self
            .handle
            .start_keygen(&self.keys, &selected, threshold)
            .await?;
        if !outcome.any_relay_success() {
            return Err(anyhow!(
                "no relay accepted StartKeygen: {:?}",
                outcome.relay_failed
            ));
        }
        Ok(())
    }

    #[frb(sync)]
    pub fn close(&self) {
        self.closed.store(true, std::sync::atomic::Ordering::SeqCst);
        self.handle.runner_handle().shutdown();
        self.state_changed.notify_waiters();
    }

    pub async fn await_keygen_ready(&self) -> Result<KeygenStartArgs> {
        let my_pubkey: PublicKey = self.keys.public_key().into();
        loop {
            let notified = self.state_changed.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();

            if self.closed.load(std::sync::atomic::Ordering::SeqCst) {
                return Err(anyhow!("lobby closed"));
            }
            if let Some(snapshot) = self.state_broadcast.latest() {
                let state = &snapshot.state;
                if state.cancelled {
                    return Err(anyhow!("lobby was cancelled"));
                }
                if let Some(resolved) = state.keygen.as_ref() {
                    if resolved.all_acked() && resolved.acked.contains(&my_pubkey) {
                        let init = self.session_init.lock().unwrap().clone().ok_or_else(|| {
                            anyhow!("AllAcked observed without KeygenResolved session_init")
                        })?;
                        return Ok(KeygenStartArgs {
                            keys: self.keys.clone(),
                            resolved: init.resolved,
                            channel_keys: init.channel_keys,
                            client: self.client.clone(),
                        });
                    }
                }
            }
            notified.await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap()
    }

    #[test]
    fn a_joiner_waits_for_the_host_and_gives_up_without_one() {
        let (bridge, sink) = RemoteLobbyHandle::build_bridge();
        let wait = Duration::from_millis(50);
        assert!(!runtime().block_on(await_host(&bridge.broadcast, &bridge.state_changed, wait)));

        let mut snapshot = LobbySnapshot::default();
        snapshot.state.initiator = Some(PublicKey([1; 32]));
        sink.send(LobbyEvent::LobbyChanged(snapshot));
        assert!(runtime().block_on(await_host(&bridge.broadcast, &bridge.state_changed, wait)));
    }

    #[test]
    fn a_cancel_before_the_host_ends_the_wait() {
        let (bridge, sink) = RemoteLobbyHandle::build_bridge();
        sink.send(LobbyEvent::Cancelled {
            reason: CancelReason::HostCancelled,
        });
        assert!(runtime().block_on(await_host(
            &bridge.broadcast,
            &bridge.state_changed,
            Duration::from_millis(50)
        )));
    }
}
