//! Live integration test: the lobby + protocol keygen flow over a nostr
//! MockRelay, driven by a single `Run` that holds every participant's
//! coordinator + devices. Each participant runs an independent `LobbyClient`;
//! when the lobby resolves the keygen, the test spins up a per-participant
//! `ProtocolClient` and routes FROST messages through its handle.

use frostsnap_coordinator::Sink;
use frostsnap_core::coordinator::remote_keygen::RemoteKeygenMessage;
use frostsnap_core::coordinator::BroadcastPayload;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::schnorr_fun::fun::{KeyPair, Scalar};
use frostsnap_core::test::Run;
use frostsnap_nostr::{
    channel::{ChannelSecret, LobbyInvite},
    keygen::{
        CancelReason, DeviceKind, DeviceRegistration, LobbyChannelMetadata, LobbyClient,
        LobbyEvent, LobbyHandle, LobbyState, ParticipantStatus, ProtocolClient, ProtocolHandle,
        SelectedCoordinator,
    },
    EventId, NostrIdentity, Nsec, PublicKey, ToBech32,
};
use nostr_relay_builder::prelude::*;
use nostr_sdk::{Client, Keys};
use rand_chacha::{rand_core::SeedableRng, ChaCha20Rng};
use std::collections::BTreeSet;
use tokio::sync::mpsc;

#[derive(Clone, Debug)]
enum TestEvent {
    Lobby(LobbyEvent),
    Keygen(RemoteKeygenMessage),
}

#[derive(Clone)]
struct TaggedLobbySink {
    index: usize,
    tx: mpsc::Sender<(usize, TestEvent)>,
}

impl Sink<LobbyEvent> for TaggedLobbySink {
    fn send(&self, event: LobbyEvent) {
        let _ = self.tx.try_send((self.index, TestEvent::Lobby(event)));
    }
}

#[derive(Clone)]
struct TaggedKeygenSink {
    index: usize,
    tx: mpsc::Sender<(usize, TestEvent)>,
}

impl Sink<RemoteKeygenMessage> for TaggedKeygenSink {
    fn send(&self, msg: RemoteKeygenMessage) {
        let _ = self.tx.try_send((self.index, TestEvent::Keygen(msg)));
    }
}

struct NostrSide {
    client: Client,
    nostr_keys: Keys,
    lobby_handle: LobbyHandle,
    protocol_handle: Option<ProtocolHandle>,
}

#[tokio::test]
async fn two_coordinators_one_device_each() {
    run_keygen_test(&[1, 1], &[0, 1], 2, 42).await;
}

#[tokio::test]
async fn three_coordinators_one_with_two_devices() {
    run_keygen_test(&[1, 1, 2], &[0, 1, 2], 2, 123).await;
}

#[tokio::test]
async fn three_coordinators_two_selected_private_protocol() {
    run_keygen_test(&[1, 1, 1], &[0, 1], 2, 999).await;
}

/// Wrap raw nostr `Keys` in a `NostrIdentity` for `run()` — tests
/// derive protocol scalars from these exact keys, so we can't just
/// `Nsec::generate()` a fresh identity.
fn identity_from_keys(keys: &Keys, name: &str) -> NostrIdentity {
    NostrIdentity::Generated {
        nsec: Nsec(keys.secret_key().to_bech32().expect("valid key")),
        name: name.to_string(),
        created_at: 1_700_000_000,
    }
}

/// The invite a host built from `secret` and its own key.
fn lobby_invite(secret: &ChannelSecret, host: &Keys) -> LobbyInvite {
    LobbyInvite {
        secret: secret.clone(),
        host: host.public_key().into(),
    }
}

fn test_device_id(i: usize) -> frostsnap_core::DeviceId {
    let scalar = Scalar::from(core::num::NonZeroU32::new(i as u32 + 1).expect("non-zero"));
    frostsnap_core::DeviceId::new(KeyPair::new(scalar).public_key())
}

async fn run_keygen_test(
    device_counts: &[usize],
    selected_participants: &[usize],
    threshold: u16,
    seed: u64,
) {
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::seed_from_u64(seed);
    let relay = MockRelay::run().await.expect("failed to start relay");
    let relay_url = relay.url().await;
    let channel_secret = ChannelSecret::random(&mut rng);
    let n_coordinators = device_counts.len();
    let selected_participants: BTreeSet<usize> = selected_participants.iter().copied().collect();

    let mut run = Run::generate_remote(device_counts, &mut rng).with_manual_broadcast_routing();

    // Override each participant's coordinator keypair with a nostr-derived one
    // so nostr_pubkey_to_device_id produces the matching coordinator ID.
    let mut nostr_keys_by_index: Vec<Keys> = Vec::with_capacity(n_coordinators);
    for p in run.participants.iter_mut() {
        let nostr_keys = Keys::generate();
        let scalar = Scalar::from_bytes(nostr_keys.secret_key().secret_bytes())
            .expect("nostr secret key is a valid scalar")
            .non_zero()
            .expect("nostr secret key is non-zero");
        p.keypair = KeyPair::new_xonly(scalar).into();
        nostr_keys_by_index.push(nostr_keys);
    }

    // Start a LobbyClient per participant.
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, TestEvent)>(256);
    let mut nostr_sides: Vec<NostrSide> = Vec::with_capacity(n_coordinators);
    for (i, nostr_keys) in nostr_keys_by_index.iter().enumerate() {
        let client = Client::builder().build();
        client.add_relay(&relay_url).await.unwrap();
        client.connect().await;

        let lobby_client = LobbyClient::new(lobby_invite(&channel_secret, &nostr_keys_by_index[0]));
        let init_event = if i == 0 {
            let meta = LobbyChannelMetadata {
                key_name: "test-key".into(),
                purpose: KeyPurpose::Test,
            };
            Some(
                lobby_client
                    .build_creation_event(nostr_keys, &meta)
                    .await
                    .unwrap(),
            )
        } else {
            None
        };

        let sink = TaggedLobbySink {
            index: i,
            tx: event_tx.clone(),
        };

        let lobby_handle = lobby_client
            .run(
                client.clone(),
                identity_from_keys(nostr_keys, &format!("coord-{i}")),
                init_event,
                sink,
            )
            .await
            .unwrap();
        nostr_sides.push(NostrSide {
            client,
            nostr_keys: nostr_keys.clone(),
            lobby_handle,
            protocol_handle: None,
        });
    }

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // Register devices.
    let mut register_event_ids = Vec::new();
    for (i, side) in nostr_sides.iter().enumerate() {
        let regs: Vec<DeviceRegistration> = run.participants[i]
            .devices
            .keys()
            .enumerate()
            .map(|(j, id)| DeviceRegistration {
                device_id: *id,
                name: format!("device-{i}-{j}"),
                kind: DeviceKind::Frostsnap,
                third_party: None,
            })
            .collect();
        let outcome = side
            .lobby_handle
            .register_devices(&side.nostr_keys, regs)
            .await
            .unwrap();
        register_event_ids.push(outcome.inner_event_id);
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // Start keygen (initiator = participant 0). Wallet name + purpose
    // were baked into the creation event; threshold lives only in
    // StartKeygen now.
    let selected_coordinators: Vec<SelectedCoordinator> = selected_participants
        .iter()
        .map(|&i| SelectedCoordinator {
            register_event_id: register_event_ids[i],
            pubkey: nostr_sides[i].nostr_keys.public_key().into(),
        })
        .collect();
    nostr_sides[0]
        .lobby_handle
        .start_keygen(
            &nostr_sides[0].nostr_keys,
            &selected_coordinators,
            threshold,
        )
        .await
        .unwrap();

    // Main test loop: drive the event pump until no events arrive for a while.
    let mut keygen_event_id: Option<EventId> = None;
    let mut keygen_messages_seen = vec![0usize; n_coordinators];

    loop {
        match tokio::time::timeout(std::time::Duration::from_secs(5), event_rx.recv()).await {
            Ok(Some((
                i,
                TestEvent::Lobby(LobbyEvent::KeygenResolved {
                    resolved,
                    channel_keys,
                }),
            ))) => {
                if nostr_sides[i].protocol_handle.is_some() {
                    continue;
                }
                keygen_event_id = Some(resolved.keygen_event_id);

                let protocol_sink = TaggedKeygenSink {
                    index: i,
                    tx: event_tx.clone(),
                };
                let protocol_handle = ProtocolClient::run(
                    nostr_sides[i].client.clone(),
                    channel_keys,
                    resolved.keygen_event_id,
                    resolved.allowed_senders(),
                    protocol_sink,
                )
                .await
                .unwrap();
                nostr_sides[i].protocol_handle = Some(protocol_handle);

                let coordinator_ids = resolved.coordinator_ids();
                let begin = resolved.to_begin_keygen();
                let p = &mut run.participants[i];
                let local_devices = p.devices.keys().copied().collect();
                let keypair = p.keypair;
                let sends = p
                    .coordinator
                    .begin_remote_keygen(begin, &coordinator_ids, &local_devices, keypair, &mut rng)
                    .unwrap();
                run.extend_from_coordinator(i, sends);
                pump(&nostr_sides, &mut run, &mut rng).await;
            }
            Ok(Some((_, TestEvent::Lobby(LobbyEvent::LobbyChanged(_))))) => continue,
            Ok(Some((_, TestEvent::Lobby(LobbyEvent::Cancelled { .. })))) => continue,
            Ok(Some((_, TestEvent::Lobby(LobbyEvent::AllAcked)))) => continue,
            Ok(Some((i, TestEvent::Keygen(message)))) => {
                keygen_messages_seen[i] += 1;
                let eid = keygen_event_id.expect("keygen started before KeygenMessage arrived");
                run.inject_keygen_message(i, eid.into(), message).unwrap();
                pump(&nostr_sides, &mut run, &mut rng).await;
            }
            Ok(None) => break,
            Err(_) => break, // no events for 5s — protocol should be done
        }
    }

    // Verify agreement.
    let participants_with_keys: Vec<_> = run
        .participants
        .iter()
        .enumerate()
        .filter_map(|(i, p)| p.coordinator.iter_keys().next().map(|key| (i, key)))
        .collect();
    assert_eq!(
        participants_with_keys.len(),
        selected_participants.len(),
        "only selected coordinators should have the key"
    );
    for (i, _) in &participants_with_keys {
        assert!(
            selected_participants.contains(i),
            "excluded coordinator {i} should not have the key",
        );
    }
    for (i, seen) in keygen_messages_seen.iter().enumerate().take(n_coordinators) {
        if !selected_participants.contains(&i) {
            assert_eq!(
                *seen, 0,
                "excluded coordinator {i} should not receive private keygen messages",
            );
        }
    }
    for (_, key) in participants_with_keys.iter().skip(1) {
        assert_eq!(
            participants_with_keys[0].1.complete_key.master_appkey, key.complete_key.master_appkey,
            "selected coordinators should agree on master_appkey",
        );
    }
    tracing::info!("keygen completed successfully!");
}

/// The host's NIP-28 ChannelCreation event is the canonical "I'm in
/// the lobby" signal — no separate Presence is published. This test
/// asserts that the host appears in `participants` purely from the
/// ChannelCreation pathway, AND that the invariant
/// "initiator set ⇒ participants non-empty" never breaks across the
/// stream of `LobbyChanged` events.
#[tokio::test]
async fn host_sees_self_on_open() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::seed_from_u64(99);
    let relay = MockRelay::run().await.expect("failed to start relay");
    let relay_url = relay.url().await;
    let channel_secret = ChannelSecret::random(&mut rng);

    let nostr_keys = Keys::generate();
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, TestEvent)>(256);

    let client = Client::builder().build();
    client.add_relay(&relay_url).await.unwrap();
    client.connect().await;

    let lobby_client = LobbyClient::new(lobby_invite(&channel_secret, &nostr_keys));
    let meta = LobbyChannelMetadata {
        key_name: "test-key".into(),
        purpose: KeyPurpose::Test,
    };
    let init_event = lobby_client
        .build_creation_event(&nostr_keys, &meta)
        .await
        .unwrap();
    let sink = TaggedLobbySink {
        index: 0,
        tx: event_tx.clone(),
    };

    let _handle = lobby_client
        .run(
            client,
            identity_from_keys(&nostr_keys, "host"),
            Some(init_event),
            sink,
        )
        .await
        .unwrap();

    let me: PublicKey = nostr_keys.public_key().into();
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    let mut seen = false;
    while !seen {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some((_, TestEvent::Lobby(LobbyEvent::LobbyChanged(snapshot))))) => {
                let state = snapshot.state;
                // Invariant: initiator set ⇒ participants non-empty.
                if let Some(initiator) = state.initiator {
                    assert!(
                        !state.participants.is_empty(),
                        "every state with `initiator` set must have a non-empty participants map",
                    );
                    assert!(
                        state.participants.contains_key(&initiator),
                        "the initiator must be present in participants",
                    );
                }
                if state.participants.contains_key(&me) {
                    seen = true;
                }
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    assert!(seen, "host should see themselves in participants");
}

/// Full lobby lifecycle: presence on join → register moves to Ready →
/// participant leave → host cancel.
#[tokio::test]
async fn lobby_full_lifecycle() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::seed_from_u64(7);
    let relay = MockRelay::run().await.expect("failed to start relay");
    let relay_url = relay.url().await;
    let channel_secret = ChannelSecret::random(&mut rng);
    let n = 2;

    let nostr_keys: Vec<Keys> = (0..n).map(|_| Keys::generate()).collect();
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, TestEvent)>(256);

    let mut clients: Vec<Client> = Vec::with_capacity(n);
    let mut lobby_handles: Vec<LobbyHandle> = Vec::with_capacity(n);
    for (i, keys) in nostr_keys.iter().enumerate() {
        let client = Client::builder().build();
        client.add_relay(&relay_url).await.unwrap();
        client.connect().await;

        let lobby_client = LobbyClient::new(lobby_invite(&channel_secret, &nostr_keys[0]));
        let init_event = if i == 0 {
            let meta = LobbyChannelMetadata {
                key_name: "test-key".into(),
                purpose: frostsnap_core::device::KeyPurpose::Test,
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
        let sink = TaggedLobbySink {
            index: i,
            tx: event_tx.clone(),
        };
        let handle = lobby_client
            .run(
                client.clone(),
                identity_from_keys(keys, &format!("p-{i}")),
                init_event,
                sink,
            )
            .await
            .unwrap();
        clients.push(client);
        lobby_handles.push(handle);
    }

    // Presence lands after `run()` returns — wait for everyone to see everyone.
    let states = collect_lobby_states(&mut event_rx, n, std::time::Duration::from_secs(3), |ss| {
        ss.iter()
            .all(|s| s.as_ref().is_some_and(|s| s.participants.len() == n))
    })
    .await;
    for (i, s) in states.iter().enumerate() {
        let s = s.as_ref().unwrap();
        for p in s.participants.values() {
            assert_eq!(
                p.status,
                ParticipantStatus::Joining,
                "before register, participant {i} should see everyone as Joining",
            );
        }
    }

    // Both participants mark themselves Ready.
    for (i, handle) in lobby_handles.iter().enumerate() {
        let regs = vec![DeviceRegistration {
            device_id: test_device_id(i),
            name: format!("device-{i}"),
            kind: DeviceKind::Frostsnap,
            third_party: None,
        }];
        handle.register_devices(&nostr_keys[i], regs).await.unwrap();
    }

    let states = collect_lobby_states(&mut event_rx, n, std::time::Duration::from_secs(3), |ss| {
        ss.iter().all(|s| s.as_ref().is_some_and(|s| s.all_ready()))
    })
    .await;
    for s in &states {
        let s = s.as_ref().unwrap();
        assert!(s.all_ready(), "everyone should be Ready");
        assert_eq!(s.key_name.as_deref(), Some("test-key"));
    }

    // Participant 1 leaves — initiator should see them removed.
    lobby_handles[1].leave(&nostr_keys[1]).await.unwrap();
    let states = collect_lobby_states(&mut event_rx, n, std::time::Duration::from_secs(3), |ss| {
        ss[0].as_ref().is_some_and(|s| s.participants.len() == 1)
    })
    .await;
    let host_view = states[0].as_ref().unwrap();
    assert_eq!(host_view.participants.len(), 1);
    assert!(host_view
        .participants
        .contains_key(&PublicKey::from(nostr_keys[0].public_key())));

    // Initiator cancels.
    lobby_handles[0].cancel_lobby(&nostr_keys[0]).await.unwrap();
    let mut saw_cancelled = vec![false; n];
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while !saw_cancelled.iter().all(|seen| *seen) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some((
                i,
                TestEvent::Lobby(LobbyEvent::Cancelled {
                    reason: CancelReason::HostCancelled,
                }),
            ))) => saw_cancelled[i] = true,
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    assert!(
        saw_cancelled.iter().all(|seen| *seen),
        "all participants should see Cancelled: {saw_cancelled:?}",
    );
}

/// Spin up an n-participant lobby on a fresh MockRelay and register everyone's
/// devices. Returns the relay handle (held to keep it alive), per-participant
/// clients, lobby handles + nostr keys, the event receiver, and the host's
/// selection of every participant.
async fn setup_registered_lobby(
    n: usize,
    seed: u64,
) -> (
    MockRelay,
    Vec<Client>,
    Vec<LobbyHandle>,
    Vec<Keys>,
    mpsc::Receiver<(usize, TestEvent)>,
    Vec<SelectedCoordinator>,
) {
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::seed_from_u64(seed);
    let relay = MockRelay::run().await.expect("failed to start relay");
    let relay_url = relay.url().await;
    let channel_secret = ChannelSecret::random(&mut rng);

    let nostr_keys: Vec<Keys> = (0..n).map(|_| Keys::generate()).collect();
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, TestEvent)>(256);

    let mut clients: Vec<Client> = Vec::with_capacity(n);
    let mut lobby_handles: Vec<LobbyHandle> = Vec::with_capacity(n);
    for (i, keys) in nostr_keys.iter().enumerate() {
        let client = Client::builder().build();
        client.add_relay(&relay_url).await.unwrap();
        client.connect().await;

        let lobby_client = LobbyClient::new(lobby_invite(&channel_secret, &nostr_keys[0]));
        let init_event = if i == 0 {
            let meta = LobbyChannelMetadata {
                key_name: "test-key".into(),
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
        let sink = TaggedLobbySink {
            index: i,
            tx: event_tx.clone(),
        };
        let handle = lobby_client
            .run(
                client.clone(),
                identity_from_keys(keys, &format!("p-{i}")),
                init_event,
                sink,
            )
            .await
            .unwrap();
        clients.push(client);
        lobby_handles.push(handle);
    }

    // Wait for everyone to see everyone in Joining state.
    collect_lobby_states(&mut event_rx, n, std::time::Duration::from_secs(3), |ss| {
        ss.iter()
            .all(|s| s.as_ref().is_some_and(|s| s.participants.len() == n))
    })
    .await;

    // Register everyone.
    let mut register_event_ids = Vec::with_capacity(n);
    for (i, handle) in lobby_handles.iter().enumerate() {
        let regs = vec![DeviceRegistration {
            device_id: test_device_id(i),
            name: format!("device-{i}"),
            kind: DeviceKind::Frostsnap,
            third_party: None,
        }];
        let outcome = handle.register_devices(&nostr_keys[i], regs).await.unwrap();
        register_event_ids.push(outcome.inner_event_id);
    }
    collect_lobby_states(&mut event_rx, n, std::time::Duration::from_secs(3), |ss| {
        ss.iter().all(|s| s.as_ref().is_some_and(|s| s.all_ready()))
    })
    .await;

    let selected: Vec<SelectedCoordinator> = (0..n)
        .map(|i| SelectedCoordinator {
            register_event_id: register_event_ids[i],
            pubkey: nostr_keys[i].public_key().into(),
        })
        .collect();
    (
        relay,
        clients,
        lobby_handles,
        nostr_keys,
        event_rx,
        selected,
    )
}

/// [`setup_registered_lobby`], then the host (index 0) publishes StartKeygen
/// with all participants selected. Returns the StartKeygen event id (resolved
/// from the host's `KeygenResolved`) in place of the selection.
async fn setup_post_start_keygen(
    n: usize,
    seed: u64,
) -> (
    MockRelay,
    Vec<Client>,
    Vec<LobbyHandle>,
    Vec<Keys>,
    mpsc::Receiver<(usize, TestEvent)>,
    EventId,
) {
    let (relay, clients, lobby_handles, nostr_keys, mut event_rx, selected) =
        setup_registered_lobby(n, seed).await;
    lobby_handles[0]
        .start_keygen(&nostr_keys[0], &selected, n.min(2) as u16)
        .await
        .unwrap();

    // Wait for *every* selected participant's `KeygenResolved` before
    // returning, so each test starts from a lobby where everyone has
    // resolved the same keygen.
    let start_event_id = wait_for_keygen_resolved_all(&mut event_rx, n).await;

    (
        relay,
        clients,
        lobby_handles,
        nostr_keys,
        event_rx,
        start_event_id,
    )
}

/// Drain `event_rx` until a `KeygenResolved` has arrived for every
/// participant index in `0..n`. Returns the resolved `keygen_event_id`
/// (which every participant must agree on). Panics on timeout.
async fn wait_for_keygen_resolved_all(
    event_rx: &mut mpsc::Receiver<(usize, TestEvent)>,
    n: usize,
) -> EventId {
    let mut seen: Vec<bool> = vec![false; n];
    let mut event_id: Option<EventId> = None;
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while !seen.iter().all(|s| *s) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(!remaining.is_zero(), "timeout waiting for KeygenResolved");
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some((i, TestEvent::Lobby(LobbyEvent::KeygenResolved { resolved, .. })))) => {
                seen[i] = true;
                event_id = Some(resolved.keygen_event_id);
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => panic!("event stream closed while waiting for KeygenResolved"),
        }
    }
    event_id.expect("at least one KeygenResolved should have arrived")
}

#[tokio::test]
async fn ack_round_completes() {
    let n = 2;
    let (_relay, _clients, lobby_handles, nostr_keys, mut event_rx, start_event_id) =
        setup_post_start_keygen(n, 11).await;

    // Joiner publishes AckKeygen referencing the StartKeygen. The host
    // is implicitly acked from publishing, so this should round out the
    // selected set and fire AllAcked for everyone.
    lobby_handles[1]
        .ack_keygen(&nostr_keys[1], start_event_id)
        .await
        .unwrap();

    // Capture both AllAcked events and the latest LobbyChanged
    // snapshots so we can also assert on `state.acked` /
    // `state.all_acked()`.
    let mut saw_all_acked = vec![false; n];
    let mut latest_states: Vec<Option<LobbyState>> = vec![None; n];
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while !saw_all_acked.iter().all(|seen| *seen) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some((i, TestEvent::Lobby(LobbyEvent::AllAcked)))) => saw_all_acked[i] = true,
            Ok(Some((i, TestEvent::Lobby(LobbyEvent::LobbyChanged(snapshot))))) => {
                latest_states[i] = Some(snapshot.state);
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    assert!(
        saw_all_acked.iter().all(|seen| *seen),
        "both sides should see AllAcked: {saw_all_acked:?}",
    );
    for (i, s) in latest_states.iter().enumerate() {
        let Some(s) = s.as_ref() else { continue };
        let resolved = s.keygen.as_ref().expect("keygen should be resolved by now");
        assert!(
            resolved.all_acked(),
            "participant {i}'s resolved.all_acked() should be true",
        );
        assert!(
            resolved
                .acked
                .contains(&PublicKey::from(nostr_keys[0].public_key())),
            "participant {i} should see the host (initiator) as acked",
        );
        assert!(
            resolved
                .acked
                .contains(&PublicKey::from(nostr_keys[1].public_key())),
            "participant {i} should see the joiner as acked",
        );
    }
}

#[tokio::test]
async fn leave_after_start_aborts() {
    let n = 2;
    let (_relay, _clients, lobby_handles, nostr_keys, mut event_rx, _start_event_id) =
        setup_post_start_keygen(n, 13).await;

    // Joiner publishes Leave — they're in the selected set, so this
    // tears the round down for everyone via `LobbyEvent::Cancelled`.
    lobby_handles[1].leave(&nostr_keys[1]).await.unwrap();

    let mut saw_cancelled = vec![false; n];
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    while !saw_cancelled.iter().all(|seen| *seen) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            break;
        }
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some((
                i,
                TestEvent::Lobby(LobbyEvent::Cancelled {
                    reason: CancelReason::SelectedMemberLeft,
                }),
            ))) => saw_cancelled[i] = true,
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }
    assert!(
        saw_cancelled.iter().all(|seen| *seen),
        "every party should see Cancelled after a selected joiner leaves: {saw_cancelled:?}",
    );
}

#[tokio::test]
async fn ack_with_wrong_etag_ignored() {
    let n = 2;
    let (_relay, _clients, lobby_handles, nostr_keys, mut event_rx, _start_event_id) =
        setup_post_start_keygen(n, 17).await;

    // Joiner sends an AckKeygen referencing a bogus event id (not the
    // StartKeygen we just published). It must be silently dropped —
    // `acked` doesn't grow, no `AllAcked` fires.
    let bogus = EventId::ZERO;
    lobby_handles[1]
        .ack_keygen(&nostr_keys[1], bogus)
        .await
        .unwrap();

    // Drain a short window of events. Assert no AllAcked. The joiner's
    // own `acked` set should still only contain the host.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
    let mut latest_states: Vec<Option<LobbyState>> = vec![None; n];
    while tokio::time::Instant::now() < deadline {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some((i, TestEvent::Lobby(LobbyEvent::LobbyChanged(snapshot))))) => {
                latest_states[i] = Some(snapshot.state);
            }
            Ok(Some((_, TestEvent::Lobby(LobbyEvent::AllAcked)))) => {
                panic!("AllAcked fired despite bogus e-tag")
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => break,
        }
    }

    for (i, s) in latest_states.iter().enumerate() {
        let Some(s) = s.as_ref() else { continue };
        let resolved = s.keygen.as_ref().expect("keygen should be resolved by now");
        assert_eq!(
            resolved.acked.len(),
            1,
            "participant {i}'s acked set should only contain the host after a bogus ack",
        );
        assert!(
            resolved
                .acked
                .contains(&PublicKey::from(nostr_keys[0].public_key())),
            "participant {i}'s acked set should contain the host",
        );
    }
}

#[tokio::test]
async fn start_with_unmeetable_threshold_ignored() {
    let n = 2;
    // A host signs one start per lobby, so each threshold gets its own lobby.
    for (seed, threshold) in [(19, 0), (20, n as u16 + 1)] {
        let (_relay, _clients, lobby_handles, nostr_keys, mut event_rx, selected) =
            setup_registered_lobby(n, seed).await;
        lobby_handles[0]
            .start_keygen(&nostr_keys[0], &selected, threshold)
            .await
            .unwrap();

        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(2);
        while tokio::time::Instant::now() < deadline {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            match tokio::time::timeout(remaining, event_rx.recv()).await {
                Ok(Some((i, TestEvent::Lobby(LobbyEvent::LobbyChanged(snapshot))))) => {
                    assert!(
                        snapshot.state.keygen.is_none(),
                        "participant {i} resolved a keygen whose threshold can't be met",
                    );
                }
                Ok(Some((_, TestEvent::Lobby(LobbyEvent::KeygenResolved { .. })))) => {
                    panic!("KeygenResolved fired for a threshold that can't be met")
                }
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => break,
            }
        }
    }
}

async fn collect_lobby_states<F>(
    event_rx: &mut mpsc::Receiver<(usize, TestEvent)>,
    n: usize,
    timeout: std::time::Duration,
    predicate: F,
) -> Vec<Option<LobbyState>>
where
    F: Fn(&[Option<LobbyState>]) -> bool,
{
    let mut latest: Vec<Option<LobbyState>> = vec![None; n];
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if predicate(&latest) {
            return latest;
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return latest;
        }
        match tokio::time::timeout(remaining, event_rx.recv()).await {
            Ok(Some((i, TestEvent::Lobby(LobbyEvent::LobbyChanged(snapshot))))) => {
                latest[i] = Some(snapshot.state);
            }
            Ok(Some(_)) => continue,
            Ok(None) | Err(_) => return latest,
        }
    }
}

/// Drain any outbound broadcasts produced by the coordinators (send them over
/// the protocol subchannel), then drive the default `Env` until the in-memory
/// queue is empty.
async fn pump(nostr_sides: &[NostrSide], run: &mut Run, rng: &mut ChaCha20Rng) {
    use frostsnap_core::test::Env;
    struct DefaultEnv;
    impl Env for DefaultEnv {}

    loop {
        let outbound: Vec<_> = run.drain_outbound_broadcasts().into_iter().collect();
        let queue_empty = run.message_queue.is_empty();
        if outbound.is_empty() && queue_empty {
            return;
        }
        for ob in outbound {
            let side = &nostr_sides[ob.coordinator_index];
            let BroadcastPayload::RemoteKeygen(payload) = ob.payload;
            let protocol = side
                .protocol_handle
                .as_ref()
                .expect("protocol channel must be started before broadcasting keygen messages");
            protocol
                .send_keygen_payload(&side.nostr_keys, ob.from, payload)
                .await
                .unwrap();
        }
        run.run_until_finished(&mut DefaultEnv, rng).unwrap();
    }
}

#[tokio::test]
async fn quick_reregister_and_rejoin_keep_the_order_the_user_chose() {
    let n = 2;
    let (_relay, _clients, lobby_handles, nostr_keys, mut event_rx, selected) =
        setup_registered_lobby(n, 17).await;
    let joiner_pk: PublicKey = nostr_keys[1].public_key().into();
    let register = |name: &str, seed: usize| {
        vec![DeviceRegistration {
            device_id: test_device_id(seed),
            name: name.into(),
            kind: DeviceKind::Frostsnap,
            third_party: None,
        }]
    };
    let shows_register = |register_id: EventId| {
        move |states: &[Option<LobbyState>]| {
            states.iter().all(|s| {
                s.as_ref().is_some_and(|st| {
                    st.participants
                        .get(&joiner_pk)
                        .is_some_and(|p| p.register_event_id == Some(register_id))
                })
            })
        }
    };

    // Re-registering several times within one second keeps the last Register on every member.
    let mut last = None;
    for (k, name) in ["r1", "r2", "r3"].into_iter().enumerate() {
        let outcome = lobby_handles[1]
            .register_devices(&nostr_keys[1], register(name, 10 + k))
            .await
            .unwrap();
        last = Some(outcome.inner_event_id);
    }
    let last = last.unwrap();
    let states = collect_lobby_states(
        &mut event_rx,
        n,
        std::time::Duration::from_secs(3),
        shows_register(last),
    )
    .await;
    assert!(
        shows_register(last)(&states),
        "every member must keep the joiner's last Register"
    );

    // Leaving and rejoining right away keeps the joiner in a round that selects the rejoin.
    lobby_handles[1].leave(&nostr_keys[1]).await.unwrap();
    let rejoin = lobby_handles[1]
        .register_devices(&nostr_keys[1], register("r4", 20))
        .await
        .unwrap()
        .inner_event_id;
    let states = collect_lobby_states(
        &mut event_rx,
        n,
        std::time::Duration::from_secs(3),
        shows_register(rejoin),
    )
    .await;
    assert!(
        shows_register(rejoin)(&states),
        "every member must show the joiner back after a rejoin"
    );
    let selection = vec![
        SelectedCoordinator {
            register_event_id: selected[0].register_event_id,
            pubkey: selected[0].pubkey,
        },
        SelectedCoordinator {
            register_event_id: rejoin,
            pubkey: joiner_pk,
        },
    ];
    lobby_handles[0]
        .start_keygen(&nostr_keys[0], &selection, 2)
        .await
        .unwrap();
    wait_for_keygen_resolved_all(&mut event_rx, n).await;
}

#[tokio::test]
async fn retried_start_keygen_republishes_the_same_event() {
    let n = 2;
    let (_relay, _clients, lobby_handles, nostr_keys, mut event_rx, selected) =
        setup_registered_lobby(n, 19).await;
    let first = lobby_handles[0]
        .start_keygen(&nostr_keys[0], &selected, 2)
        .await
        .unwrap();
    // The host retries, as it would after a relay stored the start without confirming.
    let retry = lobby_handles[0]
        .start_keygen(&nostr_keys[0], &selected, 2)
        .await
        .unwrap();
    assert_eq!(retry.inner_event_id, first.inner_event_id);
    assert_eq!(
        wait_for_keygen_resolved_all(&mut event_rx, n).await,
        first.inner_event_id
    );
}

#[tokio::test]
async fn a_new_handle_after_a_burst_still_registers_last() {
    let n = 2;
    let seed = 23;
    let (relay, _clients, mut lobby_handles, nostr_keys, mut event_rx, _selected) =
        setup_registered_lobby(n, seed).await;
    let joiner_pk: PublicKey = nostr_keys[1].public_key().into();
    let register = |name: &str, device: usize| {
        vec![DeviceRegistration {
            device_id: test_device_id(device),
            name: name.into(),
            kind: DeviceKind::Frostsnap,
            third_party: None,
        }]
    };
    let shows_register = |register_id: EventId| {
        move |states: &[Option<LobbyState>]| {
            states.iter().all(|s| {
                s.as_ref().is_some_and(|st| {
                    st.participants
                        .get(&joiner_pk)
                        .is_some_and(|p| p.register_event_id == Some(register_id))
                })
            })
        }
    };

    // A burst stamps the joiner's messages seconds ahead of the wall clock.
    let mut last = None;
    for k in 0..3 {
        let outcome = lobby_handles[1]
            .register_devices(&nostr_keys[1], register("burst", 30 + k))
            .await
            .unwrap();
        last = Some(outcome.inner_event_id);
    }
    let last = last.unwrap();
    collect_lobby_states(
        &mut event_rx,
        n,
        std::time::Duration::from_secs(3),
        shows_register(last),
    )
    .await;
    drop(lobby_handles.remove(1));

    // The joiner opens the lobby again with a new handle and a new client.
    let channel_secret = ChannelSecret::random(&mut ChaCha20Rng::seed_from_u64(seed));
    let client = Client::builder().build();
    client.add_relay(relay.url().await).await.unwrap();
    client.connect().await;
    let (tx, mut rx) = mpsc::channel::<(usize, TestEvent)>(256);
    let handle = LobbyClient::new(lobby_invite(&channel_secret, &nostr_keys[0]))
        .run(
            client,
            identity_from_keys(&nostr_keys[1], "p-1-again"),
            None,
            TaggedLobbySink { index: 0, tx },
        )
        .await
        .unwrap();
    // The new handle sends at once. Its clock waits for the replay of the burst.
    let _ = &mut rx;
    let newest = handle
        .register_devices(&nostr_keys[1], register("after-restart", 40))
        .await
        .unwrap()
        .inner_event_id;
    let host_shows_newest = |states: &[Option<LobbyState>]| shows_register(newest)(&states[..1]);
    let host_state = collect_lobby_states(
        &mut event_rx,
        n,
        std::time::Duration::from_secs(3),
        host_shows_newest,
    )
    .await;
    assert!(
        host_shows_newest(&host_state),
        "the host must keep the Register the new handle sent"
    );
}

/// Opens the lobby again as `keys`, with a new client and a new handle.
async fn reopen(
    relay: &MockRelay,
    seed: u64,
    host: &Keys,
    keys: &Keys,
    name: &str,
) -> (LobbyHandle, mpsc::Receiver<(usize, TestEvent)>) {
    let channel_secret = ChannelSecret::random(&mut ChaCha20Rng::seed_from_u64(seed));
    let client = Client::builder().build();
    client.add_relay(relay.url().await).await.unwrap();
    client.connect().await;
    let (tx, rx) = mpsc::channel::<(usize, TestEvent)>(256);
    let handle = LobbyClient::new(lobby_invite(&channel_secret, host))
        .run(
            client,
            identity_from_keys(keys, name),
            None,
            TaggedLobbySink { index: 0, tx },
        )
        .await
        .unwrap();
    (handle, rx)
}

#[tokio::test]
async fn a_member_who_reopens_after_a_burst_and_a_leave_shows_again() {
    let n = 2;
    let seed = 29;
    let (relay, _clients, mut lobby_handles, nostr_keys, mut event_rx, _selected) =
        setup_registered_lobby(n, seed).await;
    let joiner_pk: PublicKey = nostr_keys[1].public_key().into();
    // A burst and a Leave stamp the joiner's messages seconds ahead of the wall clock.
    for k in 0..3 {
        let devices = vec![DeviceRegistration {
            device_id: test_device_id(50 + k),
            name: "burst".into(),
            kind: DeviceKind::Frostsnap,
            third_party: None,
        }];
        lobby_handles[1]
            .register_devices(&nostr_keys[1], devices)
            .await
            .unwrap();
    }
    lobby_handles[1].leave(&nostr_keys[1]).await.unwrap();
    let host_lacks_joiner = |states: &[Option<LobbyState>]| {
        states[0]
            .as_ref()
            .is_some_and(|st| !st.participants.contains_key(&joiner_pk))
    };
    let left = collect_lobby_states(
        &mut event_rx,
        n,
        std::time::Duration::from_secs(3),
        host_lacks_joiner,
    )
    .await;
    assert!(host_lacks_joiner(&left));
    drop(lobby_handles.remove(1));

    // The new handle's automatic Presence must sort after the Leave.
    let (_handle, _rx) = reopen(&relay, seed, &nostr_keys[0], &nostr_keys[1], "back").await;
    let host_shows_joiner = |states: &[Option<LobbyState>]| {
        states[0]
            .as_ref()
            .is_some_and(|st| st.participants.contains_key(&joiner_pk))
    };
    let back = collect_lobby_states(
        &mut event_rx,
        n,
        std::time::Duration::from_secs(5),
        host_shows_joiner,
    )
    .await;
    assert!(
        host_shows_joiner(&back),
        "the host must see the joiner again"
    );
}

#[tokio::test]
async fn a_new_host_handle_sends_the_start_an_earlier_handle_sent() {
    let seed = 31;
    let (relay, _clients, mut lobby_handles, nostr_keys, mut event_rx, selected) =
        setup_registered_lobby(2, seed).await;
    let first = lobby_handles[0]
        .start_keygen(&nostr_keys[0], &selected, 2)
        .await
        .unwrap();
    drop(lobby_handles.remove(0));

    // The host opens the lobby again and retries, as after a restart.
    let (host, _rx) = reopen(&relay, seed, &nostr_keys[0], &nostr_keys[0], "host").await;
    let retry = host
        .start_keygen(&nostr_keys[0], &selected, 2)
        .await
        .unwrap();
    assert_eq!(retry.inner_event_id, first.inner_event_id);
    assert!(
        host.start_keygen(&nostr_keys[0], &selected, 1)
            .await
            .is_err(),
        "a start with another threshold would split the members"
    );
    let joiner_resolved = tokio::time::timeout(std::time::Duration::from_secs(5), async {
        loop {
            if let Some((1, TestEvent::Lobby(LobbyEvent::KeygenResolved { resolved, .. }))) =
                event_rx.recv().await
            {
                break resolved.keygen_event_id;
            }
        }
    })
    .await
    .expect("the joiner resolves the keygen");
    assert_eq!(joiner_resolved, first.inner_event_id);
}

#[tokio::test]
async fn a_joiner_who_leaves_or_drops_at_once_stays_gone() {
    let relay = MockRelay::run().await.expect("failed to start relay");
    let relay_url = relay.url().await;
    let connect = || async {
        let client = Client::builder().build();
        client.add_relay(&relay_url).await.unwrap();
        client.connect().await;
        client
    };
    let host = Keys::generate();
    let invite = lobby_invite(&ChannelSecret([0x65; 16]), &host);
    let creation = LobbyClient::new(invite.clone())
        .build_creation_event(
            &host,
            &LobbyChannelMetadata {
                key_name: "gone".into(),
                purpose: KeyPurpose::Test,
            },
        )
        .await
        .unwrap();
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, TestEvent)>(256);
    let _host = LobbyClient::new(invite.clone())
        .run(
            connect().await,
            identity_from_keys(&host, "host"),
            Some(creation),
            TaggedLobbySink {
                index: 0,
                tx: event_tx.clone(),
            },
        )
        .await
        .unwrap();

    // Each joiner leaves, or drops its handle, before its automatic Presence goes out.
    let mut gone = Vec::new();
    for i in 0..6 {
        let joiner = Keys::generate();
        let handle = LobbyClient::new(invite.clone())
            .run(
                connect().await,
                identity_from_keys(&joiner, &format!("j-{i}")),
                None,
                TaggedLobbySink {
                    index: 1,
                    tx: event_tx.clone(),
                },
            )
            .await
            .unwrap();
        if i % 2 == 0 {
            handle.leave(&joiner).await.unwrap();
        }
        drop(handle);
        gone.push(PublicKey::from(joiner.public_key()));
    }
    let states = collect_lobby_states(&mut event_rx, 2, std::time::Duration::from_secs(4), |_| {
        false
    })
    .await;
    let host_state = states[0].as_ref().expect("the host saw the lobby");
    for joiner in &gone {
        assert!(
            !host_state.participants.contains_key(joiner),
            "a departed joiner came back"
        );
    }
}

/// Wraps `inner` for the lobby the way a member would, in an outer event dated `created_at`.
fn outer_event_at(
    channel_keys: &frostsnap_nostr::channel::ChannelKeys,
    inner: &nostr_sdk::Event,
    created_at: nostr_sdk::Timestamp,
) -> nostr_sdk::Event {
    use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
    use nostr_sdk::nips::nip44::v2::{self, ConversationKey};
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let json = serde_json::to_string(inner).unwrap();
    let encrypted = v2::encrypt_to_bytes(&conversation_key, json.as_bytes()).unwrap();
    nostr_sdk::EventBuilder::new(nostr_sdk::Kind::Custom(4), BASE64.encode(encrypted))
        .custom_created_at(created_at)
        .tag(nostr_sdk::Tag::custom(
            nostr_sdk::TagKind::SingleLetter(nostr_sdk::SingleLetterTag::lowercase(
                nostr_sdk::Alphabet::H,
            )),
            [channel_keys.channel_id_hex()],
        ))
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

#[tokio::test]
async fn backdated_non_host_creation_event_cannot_start_or_cancel() {
    use frostsnap_nostr::channel_runner::ChannelMessageDraft;
    use frostsnap_nostr::keygen::{KeygenLobbyMessage, KIND_FROSTSNAP_KEYGEN_LOBBY};

    let relay = MockRelay::run().await.expect("failed to start relay");
    let relay_url = relay.url().await;
    let connect = || async {
        let client = Client::builder().build();
        client.add_relay(&relay_url).await.unwrap();
        client.connect().await;
        client
    };
    let (host, joiner, attacker) = (Keys::generate(), Keys::generate(), Keys::generate());
    let invite = lobby_invite(&ChannelSecret([0x64; 16]), &host);
    let channel_keys = invite.channel_keys();
    let meta = LobbyChannelMetadata {
        key_name: "real".into(),
        purpose: KeyPurpose::Test,
    };

    // The attacker holds the link. It posts a creation event a minute older than anything the
    // host sends, then a StartKeygen and a CancelLobby.
    let now = nostr_sdk::Timestamp::now().as_secs();
    let forged_creation = LobbyClient::new(invite.clone())
        .build_creation_event(&attacker, &meta)
        .await
        .unwrap();
    let forged_start = ChannelMessageDraft::app(
        KIND_FROSTSNAP_KEYGEN_LOBBY,
        &KeygenLobbyMessage::StartKeygen {
            invites: vec![],
            threshold: 1,
        },
        vec![EventId([0x99; 32])],
    )
    .unwrap()
    .prepare(&attacker)
    .await
    .unwrap();
    let forged_cancel = ChannelMessageDraft::app(
        KIND_FROSTSNAP_KEYGEN_LOBBY,
        &KeygenLobbyMessage::CancelLobby,
        vec![],
    )
    .unwrap()
    .prepare(&attacker)
    .await
    .unwrap();
    let poster = connect().await;
    for (inner, ago) in [
        (&forged_creation, 60),
        (&forged_start, 59),
        (&forged_cancel, 58),
    ] {
        let outer = outer_event_at(
            &channel_keys,
            inner,
            nostr_sdk::Timestamp::from_secs(now - ago),
        );
        assert!(!poster.send_event(&outer).await.unwrap().success.is_empty());
    }

    // The host and a joiner open the lobby after the forgeries.
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, TestEvent)>(256);
    let host_client = LobbyClient::new(invite.clone());
    let creation = host_client
        .build_creation_event(&host, &meta)
        .await
        .unwrap();
    let mut handles = Vec::new();
    for (i, (keys, init)) in [(&host, Some(creation)), (&joiner, None)]
        .into_iter()
        .enumerate()
    {
        let handle = LobbyClient::new(invite.clone())
            .run(
                connect().await,
                identity_from_keys(keys, &format!("p-{i}")),
                init,
                TaggedLobbySink {
                    index: i,
                    tx: event_tx.clone(),
                },
            )
            .await
            .unwrap();
        handles.push(handle);
    }
    let host_pk: PublicKey = host.public_key().into();
    let mut selected = Vec::new();
    for (i, keys) in [&host, &joiner].into_iter().enumerate() {
        let devices = vec![DeviceRegistration {
            device_id: test_device_id(70 + i),
            name: format!("device-{i}"),
            kind: DeviceKind::Frostsnap,
            third_party: None,
        }];
        let outcome = handles[i].register_devices(keys, devices).await.unwrap();
        selected.push(SelectedCoordinator {
            register_event_id: outcome.inner_event_id,
            pubkey: keys.public_key().into(),
        });
    }
    // A creator whose first lookup comes back incomplete publishes its creation event a little
    // later, so the wait covers that.
    let ready = collect_lobby_states(&mut event_rx, 2, std::time::Duration::from_secs(15), |ss| {
        ss.iter().all(|s| {
            s.as_ref()
                .is_some_and(|s| s.all_ready() && s.initiator.is_some())
        })
    })
    .await;
    assert!(ready.iter().all(Option::is_some));
    for state in ready.iter().flatten() {
        assert_eq!(
            state.initiator,
            Some(host_pk),
            "the joiner keeps the real host"
        );
        assert!(!state.cancelled);
    }

    // The joiners finish the keygen the host starts.
    let start = handles[0].start_keygen(&host, &selected, 2).await.unwrap();
    assert_eq!(
        wait_for_keygen_resolved_all(&mut event_rx, 2).await,
        start.inner_event_id
    );
}
