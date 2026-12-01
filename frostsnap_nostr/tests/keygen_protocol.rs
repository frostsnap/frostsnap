//! Integration tests exercise `LobbyClient`, `LobbyHandle`, and `ProtocolClient` over `MockRelay`.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use frostsnap_coordinator::Sink;
use frostsnap_core::coordinator::remote_keygen::{RemoteKeygenMessage, RemoteKeygenPayload};
use frostsnap_core::coordinator::BroadcastPayload;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::schnorr_fun::frost::ShareIndex;
use frostsnap_core::schnorr_fun::fun::{KeyPair, Scalar};
use frostsnap_core::test::{Env, Run, TEST_ENCRYPTION_KEY};
use frostsnap_core::{DeviceId, SessionHash};
use frostsnap_nostr::channel::{ChannelKeys, ChannelSecret, LobbyInvite};
use frostsnap_nostr::channel_runner::{ChannelMessageDraft, ChannelRunner, NostrProfile};
use frostsnap_nostr::keygen::{
    nostr_pubkey_to_device_id, CancelReason, DeviceKind, DeviceRegistration, KeygenProtocolMessage,
    LobbyChannelMetadata, LobbyClient, LobbyEvent, LobbyHandle, LobbyState, ParticipantStatus,
    ProtocolClient, ProtocolHandle, ResolvedKeygen, SelectedCoordinator,
    KIND_FROSTSNAP_KEYGEN_PROTOCOL,
};
use frostsnap_nostr::{EventId, NostrIdentity, Nsec, PublicKey, ToBech32};
use nostr_relay_builder::prelude::*;
use nostr_sdk::nips::nip44::v2::{self, ConversationKey};
use nostr_sdk::{
    Alphabet, Client, Event, EventBuilder, Filter, Keys, Kind, SingleLetterTag, Tag, TagKind,
};
use rand_chacha::{rand_core::SeedableRng, ChaCha20Rng};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio::sync::mpsc;

const EVENT_TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
enum PeerEvent {
    Lobby(LobbyEvent),
    Protocol(RemoteKeygenMessage),
}

#[derive(Clone)]
struct IndexedLobbySink {
    index: usize,
    tx: mpsc::Sender<(usize, PeerEvent)>,
}

impl Sink<LobbyEvent> for IndexedLobbySink {
    fn send(&self, event: LobbyEvent) {
        let _ = self.tx.try_send((self.index, PeerEvent::Lobby(event)));
    }
}

#[derive(Clone)]
struct IndexedProtocolSink {
    index: usize,
    tx: mpsc::Sender<(usize, PeerEvent)>,
}

impl Sink<RemoteKeygenMessage> for IndexedProtocolSink {
    fn send(&self, msg: RemoteKeygenMessage) {
        let _ = self.tx.try_send((self.index, PeerEvent::Protocol(msg)));
    }
}

struct DefaultTestEnv;
impl Env for DefaultTestEnv {}

struct LobbyPeer {
    client: Client,
    keys: Keys,
    handle: LobbyHandle,
    protocol: Option<ProtocolHandle>,
}

fn identity_from_keys(keys: &Keys, name: &str) -> NostrIdentity {
    NostrIdentity::Generated {
        nsec: Nsec(keys.secret_key().to_bech32().expect("valid secret key")),
        name: name.to_string(),
        created_at: 1_700_000_000,
    }
}

fn imported_identity(keys: &Keys) -> NostrIdentity {
    NostrIdentity::Imported {
        nsec: Nsec(keys.secret_key().to_bech32().expect("valid secret key")),
        cached_profile: NostrProfile::default(),
    }
}

async fn connect_client(relay_url: &str) -> Client {
    let client = Client::builder().build();
    client.add_relay(relay_url).await.unwrap();
    client.connect().await;
    client
}

/// A device id that is a real point (`seed`·G), so lobby validation accepts it.
fn test_device_id(seed: u32) -> DeviceId {
    let scalar = Scalar::from(core::num::NonZeroU32::new(seed).expect("seed is non-zero"));
    DeviceId::new(KeyPair::new(scalar).public_key())
}

/// Waits for the next whole second. Lobby events carry `created_at` in whole seconds, so a
/// Register sent after this wait is newer than every Register sent before it.
async fn wait_for_next_second() {
    let start = nostr_sdk::Timestamp::now();
    while nostr_sdk::Timestamp::now() <= start {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

fn bind_run_keypairs_to_nostr(run: &mut Run) -> Vec<Keys> {
    let mut keys_list = Vec::with_capacity(run.participants.len());
    for participant in run.participants.iter_mut() {
        let nostr_keys = Keys::generate();
        let scalar = Scalar::from_bytes(nostr_keys.secret_key().secret_bytes())
            .expect("nostr secret key is a valid scalar")
            .non_zero()
            .expect("nostr secret key is non-zero");
        participant.keypair = KeyPair::new_xonly(scalar).into();
        keys_list.push(nostr_keys);
    }
    keys_list
}

async fn start_lobby_peers(
    relay_url: &str,
    channel_secret: &ChannelSecret,
    keys_list: &[Keys],
    key_name: &str,
) -> (Vec<LobbyPeer>, mpsc::Receiver<(usize, PeerEvent)>) {
    let (event_tx, event_rx) = mpsc::channel::<(usize, PeerEvent)>(512);
    let mut peers = Vec::with_capacity(keys_list.len());

    for (i, keys) in keys_list.iter().enumerate() {
        let client = connect_client(relay_url).await;
        // The first peer hosts the lobby.
        let lobby_client = LobbyClient::new(LobbyInvite {
            secret: channel_secret.clone(),
            host: keys_list[0].public_key().into(),
        });
        let init_event = if i == 0 {
            let meta = LobbyChannelMetadata {
                key_name: key_name.to_string(),
                purpose: KeyPurpose::Test,
            };
            Some(
                lobby_client
                    .build_creation_event(keys, &meta)
                    .await
                    .unwrap(),
            )
        } else {
            None
        };
        let sink = IndexedLobbySink {
            index: i,
            tx: event_tx.clone(),
        };
        let handle = lobby_client
            .run(
                client.clone(),
                identity_from_keys(keys, &format!("coord-{i}")),
                init_event,
                sink,
            )
            .await
            .unwrap();
        peers.push(LobbyPeer {
            client,
            keys: keys.clone(),
            handle,
            protocol: None,
        });
    }

    (peers, event_rx)
}

async fn wait_for_lobby_states<F>(
    event_rx: &mut mpsc::Receiver<(usize, PeerEvent)>,
    total_peers: usize,
    predicate: F,
) -> Vec<Option<LobbyState>>
where
    F: Fn(&[Option<LobbyState>]) -> bool,
{
    let mut latest: Vec<Option<LobbyState>> = vec![None; total_peers];
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !predicate(&latest) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for LobbyState predicate"
        );
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some((i, PeerEvent::Lobby(LobbyEvent::LobbyChanged(snapshot))))) => {
                latest[i] = Some(snapshot.state);
            }
            Ok(Some((i, PeerEvent::Lobby(LobbyEvent::KeygenResolved { .. })))) => {
                panic!("unexpected KeygenResolved from peer {i} while waiting for LobbyState");
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("event stream closed before LobbyState predicate succeeded"),
            Err(_) => panic!("timed out waiting for LobbyState predicate"),
        }
    }
    latest
}

async fn wait_for_keygen_resolved(
    event_rx: &mut mpsc::Receiver<(usize, PeerEvent)>,
    selected_indices: &[usize],
    observer_indices: &[usize],
) -> (
    BTreeMap<usize, (ResolvedKeygen, ChannelKeys)>,
    BTreeMap<usize, LobbyState>,
) {
    let expected_selected: BTreeSet<usize> = selected_indices.iter().copied().collect();
    let expected_observers: BTreeSet<usize> = observer_indices.iter().copied().collect();
    let mut resolved_map = BTreeMap::new();
    let mut observed_keygen_states = BTreeMap::new();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while resolved_map.len() < expected_selected.len()
        || observed_keygen_states.len() < expected_observers.len()
    {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for KeygenResolved");
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some((
                i,
                PeerEvent::Lobby(LobbyEvent::KeygenResolved {
                    resolved,
                    channel_keys,
                }),
            ))) => {
                assert!(
                    expected_selected.contains(&i),
                    "unselected peer {i} must not receive KeygenResolved",
                );
                resolved_map.insert(i, (resolved, channel_keys));
            }
            Ok(Some((i, PeerEvent::Lobby(LobbyEvent::LobbyChanged(snapshot))))) => {
                if expected_observers.contains(&i) && snapshot.state.keygen.is_some() {
                    observed_keygen_states.insert(i, snapshot.state);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("event stream closed while waiting for KeygenResolved"),
            Err(_) => panic!("timed out waiting for KeygenResolved"),
        }
    }
    (resolved_map, observed_keygen_states)
}

async fn wait_for_all_acked(
    event_rx: &mut mpsc::Receiver<(usize, PeerEvent)>,
    expected_indices: &[usize],
) -> BTreeMap<usize, LobbyState> {
    let expected: BTreeSet<usize> = expected_indices.iter().copied().collect();
    let mut acked_peers = BTreeSet::new();
    let mut latest_states = BTreeMap::new();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while acked_peers.len() < expected.len() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for AllAcked");
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some((i, PeerEvent::Lobby(LobbyEvent::AllAcked)))) => {
                if expected.contains(&i) {
                    acked_peers.insert(i);
                }
            }
            Ok(Some((i, PeerEvent::Lobby(LobbyEvent::LobbyChanged(snapshot))))) => {
                latest_states.insert(i, snapshot.state);
            }
            Ok(Some((i, PeerEvent::Lobby(LobbyEvent::KeygenResolved { .. })))) => {
                panic!("unexpected KeygenResolved from peer {i} while waiting for AllAcked");
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("event stream closed while waiting for AllAcked"),
            Err(_) => panic!("timed out waiting for AllAcked"),
        }
    }
    latest_states
}

async fn wait_for_cancelled(
    event_rx: &mut mpsc::Receiver<(usize, PeerEvent)>,
    expected_indices: &[usize],
    expected_reason: CancelReason,
) {
    let expected: BTreeSet<usize> = expected_indices.iter().copied().collect();
    let mut cancelled = BTreeSet::new();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while cancelled.len() < expected.len() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for Cancelled");
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some((i, PeerEvent::Lobby(LobbyEvent::Cancelled { reason })))) => {
                assert_eq!(
                    reason, expected_reason,
                    "peer {i} cancelled for another reason"
                );
                if expected.contains(&i) {
                    cancelled.insert(i);
                }
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("event stream closed while waiting for Cancelled"),
            Err(_) => panic!("timed out waiting for Cancelled"),
        }
    }
}

async fn pump_dkg(peers: &[LobbyPeer], run: &mut Run, rng: &mut ChaCha20Rng) {
    loop {
        let outbound: Vec<_> = run.drain_outbound_broadcasts().into_iter().collect();
        let queue_empty = run.message_queue.is_empty();
        if outbound.is_empty() && queue_empty {
            return;
        }
        for msg in outbound {
            let peer = &peers[msg.coordinator_index];
            let BroadcastPayload::RemoteKeygen(payload) = msg.payload;
            let protocol = peer
                .protocol
                .as_ref()
                .expect("ProtocolHandle must exist before sending DKG broadcasts");
            protocol
                .send_keygen_payload(&peer.keys, msg.from, payload)
                .await
                .unwrap();
        }
        run.run_until_finished(&mut DefaultTestEnv, rng).unwrap();
    }
}

fn decrypt_outer_event(outer: &Event, channel_keys: &ChannelKeys) -> Event {
    let payload = BASE64.decode(&outer.content).unwrap();
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let plaintext = v2::decrypt_to_bytes(&conversation_key, &payload).unwrap();
    let json = String::from_utf8(plaintext).unwrap();
    let inner: Event = serde_json::from_str(&json).unwrap();
    inner.verify().unwrap();
    inner
}

#[tokio::test]
async fn two_of_three_lobby_and_dkg_converges_on_shared_key() {
    let mut rng = ChaCha20Rng::seed_from_u64(203);
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let channel_secret = ChannelSecret::random(&mut rng);

    let mut run = Run::generate_remote(&[1, 1, 1], &mut rng).with_manual_broadcast_routing();
    let nostr_keys = bind_run_keypairs_to_nostr(&mut run);
    let host_pk: PublicKey = nostr_keys[0].public_key().into();
    let joiner1_pk: PublicKey = nostr_keys[1].public_key().into();
    let joiner2_pk: PublicKey = nostr_keys[2].public_key().into();

    let (mut peers, mut lobby_rx) =
        start_lobby_peers(&relay_url, &channel_secret, &nostr_keys, "family-vault").await;

    // Wait for Presence from both joiners and ChannelCreation from the host to fold on all three peers.
    let joined_states = wait_for_lobby_states(&mut lobby_rx, 3, |states| {
        states.iter().all(|s| {
            s.as_ref().is_some_and(|st| {
                st.initiator == Some(host_pk)
                    && st.key_name.as_deref() == Some("family-vault")
                    && st.purpose == Some(KeyPurpose::Test)
                    && st.participants.len() == 3
            })
        })
    })
    .await;
    for state in &joined_states {
        let state = state.as_ref().unwrap();
        for participant in state.participants.values() {
            assert_eq!(participant.status, ParticipantStatus::Joining);
        }
    }

    // Register each coordinator's hardware device and wait for every peer to see Ready status.
    let mut register_ids = Vec::with_capacity(3);
    let mut expected_devices = Vec::with_capacity(3);
    for (i, peer) in peers.iter().enumerate() {
        let device_id = *run.participants[i].devices.keys().next().unwrap();
        expected_devices.push(device_id);
        let outcome = peer
            .handle
            .register_devices(
                &peer.keys,
                vec![DeviceRegistration {
                    device_id,
                    name: format!("device-{i}"),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            )
            .await
            .unwrap();
        register_ids.push(outcome.inner_event_id);
    }

    let ready_states = wait_for_lobby_states(&mut lobby_rx, 3, |states| {
        states.iter().all(|s| {
            s.as_ref()
                .is_some_and(|st| st.participants.len() == 3 && st.all_ready())
        })
    })
    .await;
    for state in &ready_states {
        assert_eq!(state.as_ref().unwrap().total_device_count(), 3);
    }

    // The host publishes StartKeygen with threshold 2 and per-recipient NIP-44 subchannel invites.
    let selected: Vec<SelectedCoordinator> = (0..3)
        .map(|i| SelectedCoordinator {
            register_event_id: register_ids[i],
            pubkey: nostr_keys[i].public_key().into(),
        })
        .collect();
    let start_outcome = peers[0]
        .handle
        .start_keygen(&peers[0].keys, &selected, 2)
        .await
        .unwrap();

    let (resolved_map, _) = wait_for_keygen_resolved(&mut lobby_rx, &[0, 1, 2], &[0, 1, 2]).await;
    let (host_resolved, host_subchannel_keys) = &resolved_map[&0];
    assert_eq!(host_resolved.keygen_event_id, start_outcome.inner_event_id);
    assert_eq!(host_resolved.threshold, 2);
    assert_eq!(host_resolved.key_name, "family-vault");
    assert_eq!(host_resolved.purpose, KeyPurpose::Test);
    assert_eq!(host_resolved.devices_in_order(), expected_devices);
    assert_eq!(host_resolved.acked, vec![host_pk]);
    assert!(!host_resolved.all_acked());

    for idx in 1..3 {
        let (resolved, subchannel_keys) = &resolved_map[&idx];
        assert_eq!(resolved.keygen_event_id, host_resolved.keygen_event_id);
        assert_eq!(resolved.threshold, 2);
        assert_eq!(resolved.devices_in_order(), expected_devices);
        assert_eq!(
            subchannel_keys, host_subchannel_keys,
            "per-recipient subchannel invites must decrypt to the same ChannelKeys",
        );
    }

    // Joiner 1 acknowledges first and the round stays unconfirmed until joiner 2 acknowledges.
    peers[1]
        .handle
        .ack_keygen(&peers[1].keys, host_resolved.keygen_event_id)
        .await
        .unwrap();
    let partial_ack_states = wait_for_lobby_states(&mut lobby_rx, 3, |states| {
        states.iter().all(|s| {
            s.as_ref().is_some_and(|st| {
                st.keygen
                    .as_ref()
                    .is_some_and(|kg| kg.acked.contains(&joiner1_pk))
            })
        })
    })
    .await;
    for state in &partial_ack_states {
        let kg = state.as_ref().unwrap().keygen.as_ref().unwrap();
        assert!(!kg.all_acked());
        assert_eq!(kg.acked.len(), 2);
    }

    // Joiner 2 acknowledges and all three peers receive AllAcked.
    peers[2]
        .handle
        .ack_keygen(&peers[2].keys, host_resolved.keygen_event_id)
        .await
        .unwrap();
    let acked_states = wait_for_all_acked(&mut lobby_rx, &[0, 1, 2]).await;
    for state in acked_states.values() {
        let kg = state.keygen.as_ref().unwrap();
        assert!(kg.all_acked());
        assert!(kg.acked.contains(&host_pk));
        assert!(kg.acked.contains(&joiner1_pk));
        assert!(kg.acked.contains(&joiner2_pk));
    }

    // Start the DKG subchannel for every selected coordinator after AllAcked.
    let (proto_tx, mut proto_rx) = mpsc::channel::<(usize, PeerEvent)>(512);
    for (i, peer) in peers.iter_mut().enumerate() {
        let (resolved, subchannel_keys) = &resolved_map[&i];
        let protocol_handle = ProtocolClient::run(
            peer.client.clone(),
            subchannel_keys.clone(),
            resolved.keygen_event_id,
            resolved.allowed_senders(),
            IndexedProtocolSink {
                index: i,
                tx: proto_tx.clone(),
            },
        )
        .await
        .unwrap();
        peer.protocol = Some(protocol_handle);
    }

    // Begin remote keygen on every coordinator and drive broadcasts through the subchannel.
    for i in 0..3 {
        let (resolved, _) = &resolved_map[&i];
        let coordinator_ids = resolved.coordinator_ids();
        let begin = resolved.to_begin_keygen();
        let participant = &mut run.participants[i];
        let local_devices = participant.devices.keys().copied().collect();
        let keypair = participant.keypair;
        let sends = participant
            .coordinator
            .begin_remote_keygen(begin, &coordinator_ids, &local_devices, keypair, &mut rng)
            .unwrap();
        run.extend_from_coordinator(i, sends);
    }
    pump_dkg(&peers, &mut run, &mut rng).await;

    let keygen_id = host_resolved.to_keygen_id();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !run
        .participants
        .iter()
        .all(|p| p.coordinator.iter_keys().next().is_some())
    {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for 2-of-3 DKG");
        match tokio::time::timeout(remaining, proto_rx.recv()).await {
            Ok(Some((i, PeerEvent::Protocol(message)))) => {
                run.inject_keygen_message(i, keygen_id, message).unwrap();
                pump_dkg(&peers, &mut run, &mut rng).await;
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("protocol event stream closed before DKG finished"),
            Err(_) => panic!("timed out waiting for 2-of-3 DKG"),
        }
    }

    // Verify all three coordinators finished with identical key material and positional share indices.
    let finished_keys: Vec<_> = run
        .participants
        .iter()
        .map(|p| {
            p.coordinator
                .iter_keys()
                .next()
                .expect("every coordinator must hold the finished key")
                .clone()
        })
        .collect();

    let first_key = &finished_keys[0];
    let first_as = first_key.access_structures().next().unwrap();
    let first_root_shared = first_key
        .complete_key
        .root_shared_key(
            first_as.access_structure_ref().access_structure_id,
            TEST_ENCRYPTION_KEY,
        )
        .unwrap();
    assert_eq!(first_as.threshold(), 2);

    for (i, key) in finished_keys.iter().enumerate() {
        assert_eq!(key.key_name, "family-vault");
        assert_eq!(key.purpose, KeyPurpose::Test);
        assert_eq!(
            key.complete_key.master_appkey,
            first_key.complete_key.master_appkey
        );
        let access_structure = key.access_structures().next().unwrap();
        assert_eq!(
            access_structure.access_structure_ref(),
            first_as.access_structure_ref()
        );
        assert_eq!(access_structure.threshold(), 2);

        let root_shared = key
            .complete_key
            .root_shared_key(
                access_structure.access_structure_ref().access_structure_id,
                TEST_ENCRYPTION_KEY,
            )
            .unwrap();
        assert_eq!(root_shared, first_root_shared);

        let expected_index = ShareIndex::from(core::num::NonZeroU32::new((i as u32) + 1).unwrap());
        let share_map = access_structure.device_to_share_indicies();
        assert_eq!(share_map.len(), 1);
        assert_eq!(share_map.get(&expected_devices[i]), Some(&expected_index));
    }
}

#[tokio::test]
async fn leave_before_start_removes_member_and_leave_after_start_cancels_only_when_selected() {
    let mut rng = ChaCha20Rng::seed_from_u64(301);
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();

    // Sending Leave before StartKeygen removes the departing member without cancelling the lobby.
    let secret_pre = ChannelSecret::random(&mut rng);
    let keys_pre: Vec<Keys> = (0..3).map(|_| Keys::generate()).collect();
    let (peers_pre, mut rx_pre) =
        start_lobby_peers(&relay_url, &secret_pre, &keys_pre, "leave-pre").await;

    wait_for_lobby_states(&mut rx_pre, 3, |states| {
        states
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.participants.len() == 3))
    })
    .await;

    let mut reg_ids_pre = Vec::with_capacity(3);
    for (i, peer) in peers_pre.iter().enumerate() {
        let outcome = peer
            .handle
            .register_devices(
                &peer.keys,
                vec![DeviceRegistration {
                    device_id: test_device_id(i as u32 + 1),
                    name: format!("pre-dev-{i}"),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            )
            .await
            .unwrap();
        reg_ids_pre.push(outcome.inner_event_id);
    }
    wait_for_lobby_states(&mut rx_pre, 3, |states| {
        states
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.all_ready()))
    })
    .await;

    peers_pre[2].handle.leave(&peers_pre[2].keys).await.unwrap();
    let after_leave = wait_for_lobby_states(&mut rx_pre, 3, |states| {
        states[..2].iter().all(|s| {
            s.as_ref().is_some_and(|st| {
                st.participants.len() == 2
                    && !st
                        .participants
                        .contains_key(&PublicKey::from(keys_pre[2].public_key()))
            })
        })
    })
    .await;
    for state in &after_leave[..2] {
        assert!(!state.as_ref().unwrap().cancelled);
    }

    // The remaining two peers can still resolve StartKeygen after peer 2 left.
    let remaining_selected = vec![
        SelectedCoordinator {
            register_event_id: reg_ids_pre[0],
            pubkey: keys_pre[0].public_key().into(),
        },
        SelectedCoordinator {
            register_event_id: reg_ids_pre[1],
            pubkey: keys_pre[1].public_key().into(),
        },
    ];
    peers_pre[0]
        .handle
        .start_keygen(&peers_pre[0].keys, &remaining_selected, 2)
        .await
        .unwrap();
    let (resolved_pre, observed_pre) =
        wait_for_keygen_resolved(&mut rx_pre, &[0, 1], &[0, 1, 2]).await;
    assert_eq!(resolved_pre.len(), 2);
    assert!(observed_pre[&2].keygen.is_some());

    // After StartKeygen, an unselected member leaving does not cancel the round, while a selected member leaving does.
    let secret_post = ChannelSecret::random(&mut rng);
    let keys_post: Vec<Keys> = (0..3).map(|_| Keys::generate()).collect();
    let (peers_post, mut rx_post) =
        start_lobby_peers(&relay_url, &secret_post, &keys_post, "leave-post").await;

    wait_for_lobby_states(&mut rx_post, 3, |states| {
        states
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.participants.len() == 3))
    })
    .await;

    let mut reg_ids_post = Vec::with_capacity(3);
    for (i, peer) in peers_post.iter().enumerate() {
        let outcome = peer
            .handle
            .register_devices(
                &peer.keys,
                vec![DeviceRegistration {
                    device_id: test_device_id(i as u32 + 10),
                    name: format!("post-dev-{i}"),
                    kind: DeviceKind::AppKey,
                    third_party: None,
                }],
            )
            .await
            .unwrap();
        reg_ids_post.push(outcome.inner_event_id);
    }
    wait_for_lobby_states(&mut rx_post, 3, |states| {
        states
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.all_ready()))
    })
    .await;

    let selected_pair = vec![
        SelectedCoordinator {
            register_event_id: reg_ids_post[0],
            pubkey: keys_post[0].public_key().into(),
        },
        SelectedCoordinator {
            register_event_id: reg_ids_post[1],
            pubkey: keys_post[1].public_key().into(),
        },
    ];
    let start_post = peers_post[0]
        .handle
        .start_keygen(&peers_post[0].keys, &selected_pair, 2)
        .await
        .unwrap();
    let (_, observed_post) = wait_for_keygen_resolved(&mut rx_post, &[0, 1], &[0, 1, 2]).await;
    let peer2_post_keygen = observed_post[&2]
        .keygen
        .as_ref()
        .expect("excluded peer 2 must observe public keygen state");
    assert!(!peer2_post_keygen.includes(&PublicKey::from(keys_post[2].public_key())));

    // Peer 2 was not selected, so peer 2 leaving only removes peer 2 from participants.
    peers_post[2]
        .handle
        .leave(&peers_post[2].keys)
        .await
        .unwrap();
    let post_unselected_leave = wait_for_lobby_states(&mut rx_post, 3, |states| {
        states[..2]
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.participants.len() == 2))
    })
    .await;
    for state in &post_unselected_leave[..2] {
        assert!(!state.as_ref().unwrap().cancelled);
    }

    // Selected peers still reach AllAcked after the unselected peer left.
    peers_post[1]
        .handle
        .ack_keygen(&peers_post[1].keys, start_post.inner_event_id)
        .await
        .unwrap();
    wait_for_all_acked(&mut rx_post, &[0, 1]).await;

    // Selected peer 1 leaving cancels the round for every remaining peer.
    peers_post[1]
        .handle
        .leave(&peers_post[1].keys)
        .await
        .unwrap();
    wait_for_cancelled(&mut rx_post, &[0, 1], CancelReason::SelectedMemberLeft).await;
}

#[tokio::test]
async fn host_cancel_aborts_lobby_and_non_initiator_controls_are_ignored() {
    let mut rng = ChaCha20Rng::seed_from_u64(401);
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();

    // Non-initiator CancelLobby, StartKeygen, and unselected AckKeygen messages are ignored.
    let secret = ChannelSecret::random(&mut rng);
    let keys: Vec<Keys> = (0..3).map(|_| Keys::generate()).collect();
    let (peers, mut rx) = start_lobby_peers(&relay_url, &secret, &keys, "auth-checks").await;

    wait_for_lobby_states(&mut rx, 3, |states| {
        states
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.participants.len() == 3))
    })
    .await;

    let mut reg_ids = Vec::with_capacity(3);
    for (i, peer) in peers.iter().enumerate() {
        let outcome = peer
            .handle
            .register_devices(
                &peer.keys,
                vec![DeviceRegistration {
                    device_id: test_device_id(i as u32 + 20),
                    name: format!("auth-dev-{i}"),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            )
            .await
            .unwrap();
        reg_ids.push(outcome.inner_event_id);
    }
    wait_for_lobby_states(&mut rx, 3, |states| {
        states
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.all_ready()))
    })
    .await;

    // Joiner 1 attempts CancelLobby and StartKeygen, and both must be ignored.
    peers[1].handle.cancel_lobby(&peers[1].keys).await.unwrap();
    let bogus_selected = vec![
        SelectedCoordinator {
            register_event_id: reg_ids[0],
            pubkey: keys[0].public_key().into(),
        },
        SelectedCoordinator {
            register_event_id: reg_ids[1],
            pubkey: keys[1].public_key().into(),
        },
    ];
    peers[1]
        .handle
        .start_keygen(&peers[1].keys, &bogus_selected, 2)
        .await
        .unwrap();

    // Peer 1 re-registers with a replacement device id so every peer emits a fresh snapshot
    // after the ignored messages and `StartKeygen` can select the updated registration.
    wait_for_next_second().await;
    let replacement_device_id = test_device_id(31);
    let updated_reg = peers[1]
        .handle
        .register_devices(
            &peers[1].keys,
            vec![DeviceRegistration {
                device_id: replacement_device_id,
                name: "updated-after-ignored".to_string(),
                kind: DeviceKind::Frostsnap,
                third_party: None,
            }],
        )
        .await
        .unwrap();
    assert_ne!(updated_reg.inner_event_id, reg_ids[1]);

    let states = wait_for_lobby_states(&mut rx, 3, |ss| {
        ss.iter().all(|s| {
            s.as_ref().is_some_and(|st| {
                st.participants
                    .get(&PublicKey::from(keys[1].public_key()))
                    .is_some_and(|info| {
                        info.devices.first().is_some_and(|d| {
                            d.device_id == replacement_device_id
                                && d.name == "updated-after-ignored"
                        })
                    })
            })
        })
    })
    .await;
    for state in &states {
        let state = state.as_ref().unwrap();
        assert!(!state.cancelled);
        assert!(state.keygen.is_none());
    }

    // The host starts keygen selecting peer 0 and peer 1's updated registration. Excluded peer 2
    // observes the public keygen state without receiving `KeygenResolved`, and its `AckKeygen` is ignored.
    let updated_selected = vec![
        SelectedCoordinator {
            register_event_id: reg_ids[0],
            pubkey: keys[0].public_key().into(),
        },
        SelectedCoordinator {
            register_event_id: updated_reg.inner_event_id,
            pubkey: keys[1].public_key().into(),
        },
    ];
    let start_outcome = peers[0]
        .handle
        .start_keygen(&peers[0].keys, &updated_selected, 2)
        .await
        .unwrap();
    let (resolved_map, observed_states) =
        wait_for_keygen_resolved(&mut rx, &[0, 1], &[0, 1, 2]).await;

    let expected_devices = vec![test_device_id(20), replacement_device_id];
    let peer2_pk: PublicKey = keys[2].public_key().into();
    for idx in [0usize, 1] {
        let (resolved, _) = &resolved_map[&idx];
        assert_eq!(resolved.devices_in_order(), expected_devices);
        assert_eq!(
            resolved.participants[1].devices[0].name,
            "updated-after-ignored"
        );
    }
    let peer2_keygen = observed_states[&2]
        .keygen
        .as_ref()
        .expect("excluded peer 2 must observe public keygen state");
    assert_eq!(peer2_keygen.devices_in_order(), expected_devices);
    assert!(!peer2_keygen.includes(&peer2_pk));

    peers[2]
        .handle
        .ack_keygen(&peers[2].keys, start_outcome.inner_event_id)
        .await
        .unwrap();
    peers[1]
        .handle
        .ack_keygen(&peers[1].keys, start_outcome.inner_event_id)
        .await
        .unwrap();
    let acked_states = wait_for_all_acked(&mut rx, &[0, 1]).await;
    for state in acked_states.values() {
        let resolved = state.keygen.as_ref().unwrap();
        assert!(resolved.all_acked());
        assert_eq!(resolved.acked.len(), 2);
        assert!(!resolved.acked.contains(&peer2_pk));
    }

    // The host sending CancelLobby before StartKeygen cancels the lobby for every participant.
    let cancel_secret = ChannelSecret::random(&mut rng);
    let cancel_keys: Vec<Keys> = (0..3).map(|_| Keys::generate()).collect();
    let (cancel_peers, mut cancel_rx) =
        start_lobby_peers(&relay_url, &cancel_secret, &cancel_keys, "host-cancel").await;

    wait_for_lobby_states(&mut cancel_rx, 3, |ss| {
        ss.iter()
            .all(|s| s.as_ref().is_some_and(|st| st.participants.len() == 3))
    })
    .await;

    cancel_peers[0]
        .handle
        .cancel_lobby(&cancel_peers[0].keys)
        .await
        .unwrap();
    wait_for_cancelled(&mut cancel_rx, &[0, 1, 2], CancelReason::HostCancelled).await;
}

#[tokio::test]
async fn protocol_client_filters_non_member_and_impersonated_from_messages() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x51; 16]));
    let keygen_event_id = EventId([0x77; 32]);

    let alice_keys = Keys::generate();
    let bob_keys = Keys::generate();
    let outsider_keys = Keys::generate();

    let alice_pk: PublicKey = alice_keys.public_key().into();
    let bob_pk: PublicKey = bob_keys.public_key().into();
    let outsider_pk: PublicKey = outsider_keys.public_key().into();

    let alice_coord = nostr_pubkey_to_device_id(&alice_pk);
    let bob_coord = nostr_pubkey_to_device_id(&bob_pk);
    let outsider_coord = nostr_pubkey_to_device_id(&outsider_pk);
    let alice_dev = test_device_id(0xA1);
    let bob_dev = test_device_id(0xB2);

    let mut allowed_senders = BTreeMap::new();
    allowed_senders.insert(alice_pk, vec![alice_coord, alice_dev]);
    allowed_senders.insert(bob_pk, vec![bob_coord, bob_dev]);

    let (alice_tx, mut alice_rx) = mpsc::channel::<(usize, PeerEvent)>(64);
    let alice_handle = ProtocolClient::run(
        connect_client(&relay_url).await,
        channel_keys.clone(),
        keygen_event_id,
        allowed_senders.clone(),
        IndexedProtocolSink {
            index: 0,
            tx: alice_tx,
        },
    )
    .await
    .unwrap();

    // Start a second `ProtocolHandle` for Bob and a `ChannelRunner` for the outsider on the same subchannel.
    let (bob_tx, _bob_rx) = mpsc::channel::<(usize, PeerEvent)>(64);
    let bob_handle = ProtocolClient::run(
        connect_client(&relay_url).await,
        channel_keys.clone(),
        keygen_event_id,
        allowed_senders,
        IndexedProtocolSink {
            index: 1,
            tx: bob_tx,
        },
    )
    .await
    .unwrap();

    let (outsider_runner, mut outsider_rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(imported_identity(&outsider_keys))
        .unwrap()
        .run(connect_client(&relay_url).await)
        .await
        .unwrap();
    tokio::spawn(async move { while outsider_rx.recv().await.is_some() {} });

    // Send one warmup message from Bob so Alice's live relay subscription is active before injection.
    let warmup_hash = SessionHash([0x01; 32]);
    bob_handle
        .send_keygen_payload(&bob_keys, bob_coord, RemoteKeygenPayload::Ack(warmup_hash))
        .await
        .unwrap();
    let (_, PeerEvent::Protocol(warmup_msg)) = tokio::time::timeout(EVENT_TIMEOUT, alice_rx.recv())
        .await
        .expect("timed out waiting for warmup protocol message")
        .expect("protocol stream closed")
    else {
        panic!("expected RemoteKeygenMessage");
    };
    assert_eq!(warmup_msg.from, bob_coord);
    assert_eq!(warmup_msg.payload, RemoteKeygenPayload::Ack(warmup_hash));

    // The non-member outsider sends `KeygenProtocolMessage` events claiming Bob's device and its own coordinator id.
    for claimed_from in [bob_dev, outsider_coord] {
        let spoof_msg = KeygenProtocolMessage {
            from: claimed_from,
            payload: RemoteKeygenPayload::Ack(SessionHash([0xEE; 32])),
        };
        let draft = ChannelMessageDraft::app(
            KIND_FROSTSNAP_KEYGEN_PROTOCOL,
            &spoof_msg,
            vec![keygen_event_id],
        )
        .unwrap();
        outsider_runner
            .publish(&outsider_keys, draft)
            .await
            .unwrap();
    }

    // Bob sends `KeygenProtocolMessage` events claiming Alice's device and Alice's coordinator id.
    for impersonated in [alice_dev, alice_coord] {
        bob_handle
            .send_keygen_payload(
                &bob_keys,
                impersonated,
                RemoteKeygenPayload::Ack(SessionHash([0xDD; 32])),
            )
            .await
            .unwrap();
    }

    // Non-protocol inner kinds on the subchannel must be ignored by ProtocolClient.
    outsider_runner
        .publish(
            &bob_keys,
            ChannelMessageDraft::text("stray-chat-on-subchannel", vec![]),
        )
        .await
        .unwrap();
    outsider_runner
        .publish(
            &bob_keys,
            ChannelMessageDraft::app(Kind::Custom(9001), &42u32, vec![]).unwrap(),
        )
        .await
        .unwrap();

    // Corrupt bincode payloads with the protocol kind from an authorized member are dropped.
    let corrupt_bincode_inner = EventBuilder::new(
        KIND_FROSTSNAP_KEYGEN_PROTOCOL,
        BASE64.encode([0xFFu8, 0xFE, 0xFD, 0xFC]),
    )
    .tag(Tag::event(nostr_sdk::EventId::from(keygen_event_id)))
    .build(bob_keys.public_key())
    .sign_with_keys(&bob_keys)
    .unwrap();
    outsider_runner
        .publish_prepared(corrupt_bincode_inner)
        .await
        .unwrap();

    // Send a legitimate message from Bob's own device as the final sentinel.
    let valid_hash = SessionHash([0x99; 32]);
    let valid_outcome = bob_handle
        .send_keygen_payload(&bob_keys, bob_dev, RemoteKeygenPayload::Ack(valid_hash))
        .await
        .unwrap();
    assert!(valid_outcome.any_relay_success());

    // The next message delivered to Alice must be Bob's legitimate sentinel.
    let (_, PeerEvent::Protocol(next_msg)) = tokio::time::timeout(EVENT_TIMEOUT, alice_rx.recv())
        .await
        .expect("timed out waiting for Bob's valid protocol message")
        .expect("protocol stream closed")
    else {
        panic!("expected RemoteKeygenMessage");
    };
    assert_eq!(next_msg.from, bob_dev);
    assert_eq!(next_msg.payload, RemoteKeygenPayload::Ack(valid_hash));

    // Inspect the raw outer event on MockRelay for kind, e-tag, and NIP-40 expiration.
    let inspector = connect_client(&relay_url).await;
    let filter = Filter::new()
        .custom_tag(
            SingleLetterTag::lowercase(Alphabet::H),
            channel_keys.channel_id_hex(),
        )
        .kind(Kind::Custom(4));
    let outers = inspector
        .fetch_events(filter, Duration::from_secs(5))
        .await
        .unwrap();
    let matching = outers
        .iter()
        .find_map(|outer| {
            let inner = decrypt_outer_event(outer, &channel_keys);
            if EventId::from(inner.id) == valid_outcome.inner_event_id {
                Some((outer.clone(), inner))
            } else {
                None
            }
        })
        .expect("valid protocol message must exist on MockRelay");
    assert_eq!(matching.1.kind, KIND_FROSTSNAP_KEYGEN_PROTOCOL);
    let e_tag_hex = matching
        .1
        .tags
        .iter()
        .find(|tag| tag.kind() == TagKind::e())
        .and_then(|tag| tag.content());
    assert_eq!(e_tag_hex, Some(keygen_event_id.to_hex().as_str()));
    assert!(
        matching
            .0
            .tags
            .iter()
            .any(|tag| tag.kind() == TagKind::Expiration),
        "protocol subchannel events must carry a NIP-40 expiration tag",
    );

    // Keep Alice's handle alive until assertions finish.
    drop(alice_handle);
}

#[tokio::test]
async fn two_of_three_dkg_succeeds_despite_unauthorized_subchannel_noise() {
    let mut rng = ChaCha20Rng::seed_from_u64(505);
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let channel_secret = ChannelSecret::random(&mut rng);

    let mut run = Run::generate_remote(&[1, 1, 1], &mut rng).with_manual_broadcast_routing();
    let nostr_keys = bind_run_keypairs_to_nostr(&mut run);
    let (mut peers, mut lobby_rx) =
        start_lobby_peers(&relay_url, &channel_secret, &nostr_keys, "noisy-dkg").await;

    wait_for_lobby_states(&mut lobby_rx, 3, |states| {
        states
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.participants.len() == 3))
    })
    .await;

    let mut reg_ids = Vec::with_capacity(3);
    for (i, peer) in peers.iter().enumerate() {
        let device_id = *run.participants[i].devices.keys().next().unwrap();
        let outcome = peer
            .handle
            .register_devices(
                &peer.keys,
                vec![DeviceRegistration {
                    device_id,
                    name: format!("noisy-dev-{i}"),
                    kind: DeviceKind::Frostsnap,
                    third_party: None,
                }],
            )
            .await
            .unwrap();
        reg_ids.push(outcome.inner_event_id);
    }
    wait_for_lobby_states(&mut lobby_rx, 3, |states| {
        states
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.all_ready()))
    })
    .await;

    let selected: Vec<SelectedCoordinator> = (0..3)
        .map(|i| SelectedCoordinator {
            register_event_id: reg_ids[i],
            pubkey: nostr_keys[i].public_key().into(),
        })
        .collect();
    peers[0]
        .handle
        .start_keygen(&peers[0].keys, &selected, 2)
        .await
        .unwrap();
    let (resolved_map, _) = wait_for_keygen_resolved(&mut lobby_rx, &[0, 1, 2], &[0, 1, 2]).await;
    let (host_resolved, subchannel_keys) = &resolved_map[&0];

    for peer in &peers[1..] {
        peer.handle
            .ack_keygen(&peer.keys, host_resolved.keygen_event_id)
            .await
            .unwrap();
    }
    wait_for_all_acked(&mut lobby_rx, &[0, 1, 2]).await;

    let (proto_tx, mut proto_rx) = mpsc::channel::<(usize, PeerEvent)>(512);
    for (i, peer) in peers.iter_mut().enumerate() {
        let (resolved, keys) = &resolved_map[&i];
        peer.protocol = Some(
            ProtocolClient::run(
                peer.client.clone(),
                keys.clone(),
                resolved.keygen_event_id,
                resolved.allowed_senders(),
                IndexedProtocolSink {
                    index: i,
                    tx: proto_tx.clone(),
                },
            )
            .await
            .unwrap(),
        );
    }

    // An outsider with the subchannel secret injects bogus Ack messages claiming honest device ids.
    let outsider_keys = Keys::generate();
    let (outsider_runner, mut outsider_rx) = ChannelRunner::new(subchannel_keys.clone())
        .with_identity(imported_identity(&outsider_keys))
        .unwrap()
        .run(connect_client(&relay_url).await)
        .await
        .unwrap();
    tokio::spawn(async move { while outsider_rx.recv().await.is_some() {} });
    for device_id in host_resolved.devices_in_order() {
        let noise = KeygenProtocolMessage {
            from: device_id,
            payload: RemoteKeygenPayload::Ack(SessionHash([0xFF; 32])),
        };
        let draft = ChannelMessageDraft::app(
            KIND_FROSTSNAP_KEYGEN_PROTOCOL,
            &noise,
            vec![host_resolved.keygen_event_id],
        )
        .unwrap();
        outsider_runner
            .publish(&outsider_keys, draft)
            .await
            .unwrap();
    }

    // Peer 2 also injects bogus messages impersonating peer 0's device and coordinator ids so
    // both branches of `ProtocolClient`'s sender filter execute during the live DKG.
    let peer0_device = host_resolved.devices_in_order()[0];
    let peer0_coord = nostr_pubkey_to_device_id(&PublicKey::from(peers[0].keys.public_key()));
    for impersonated in [peer0_device, peer0_coord] {
        peers[2]
            .protocol
            .as_ref()
            .unwrap()
            .send_keygen_payload(
                &peers[2].keys,
                impersonated,
                RemoteKeygenPayload::Ack(SessionHash([0xEE; 32])),
            )
            .await
            .unwrap();
    }

    // Drive the honest 2-of-3 DKG to completion and verify every coordinator agrees on the key.
    for i in 0..3 {
        let (resolved, _) = &resolved_map[&i];
        let coordinator_ids = resolved.coordinator_ids();
        let begin = resolved.to_begin_keygen();
        let participant = &mut run.participants[i];
        let local_devices = participant.devices.keys().copied().collect();
        let keypair = participant.keypair;
        let sends = participant
            .coordinator
            .begin_remote_keygen(begin, &coordinator_ids, &local_devices, keypair, &mut rng)
            .unwrap();
        run.extend_from_coordinator(i, sends);
    }
    pump_dkg(&peers, &mut run, &mut rng).await;

    let keygen_id = host_resolved.to_keygen_id();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !run
        .participants
        .iter()
        .all(|p| p.coordinator.iter_keys().next().is_some())
    {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timed out waiting for noisy DKG");
        match tokio::time::timeout(remaining, proto_rx.recv()).await {
            Ok(Some((i, PeerEvent::Protocol(message)))) => {
                run.inject_keygen_message(i, keygen_id, message).unwrap();
                pump_dkg(&peers, &mut run, &mut rng).await;
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("protocol event stream closed before noisy DKG finished"),
            Err(_) => panic!("timed out waiting for noisy DKG"),
        }
    }

    let first_appkey = run.participants[0]
        .coordinator
        .iter_keys()
        .next()
        .unwrap()
        .complete_key
        .master_appkey;
    for p in &run.participants[1..] {
        let appkey = p
            .coordinator
            .iter_keys()
            .next()
            .unwrap()
            .complete_key
            .master_appkey;
        assert_eq!(appkey, first_appkey);
    }
}
