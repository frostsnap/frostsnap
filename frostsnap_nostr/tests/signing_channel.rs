//! Integration tests exercise `ChannelClient`, `ChannelHandle`, configurable settling timers,
//! sender and payload validation, and wallet transaction correlation over `MockRelay`.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use bitcoin::hashes::Hash;
use bitcoin::{Amount, OutPoint, ScriptBuf, Sequence, Transaction as BtcTx, TxIn, TxOut, Witness};
use frostsnap_coordinator::bitcoin::wallet::{ConfirmationTime, Transaction as WalletTx};
use frostsnap_coordinator::Sink;
use frostsnap_core::bitcoin_transaction::{LocalSpk, TransactionTemplate};
use frostsnap_core::coordinator::signing::{ParticipantSignatureShares, RemoteSignSessionId};
use frostsnap_core::coordinator::{
    CoordinatorToUserKeyGenMessage, CoordinatorToUserMessage, KeyContext,
};
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::schnorr_fun::frost::ShareIndex;
use frostsnap_core::schnorr_fun::fun::{marker::Zero, Scalar};
use frostsnap_core::test::{Env, Run, TEST_ENCRYPTION_KEY};
use frostsnap_core::tweak::{AppTweak, BitcoinBip32Path, NormalIndex};
use frostsnap_core::{AccessStructureRef, WireSignTask};
use frostsnap_nostr::channel::{ChannelInitData, ChannelKeys, ParticipantShares};
use frostsnap_nostr::channel_runner::NostrProfile;
use frostsnap_nostr::signing::{
    ChannelClient, ChannelEvent, ConnectionState, ObservationKind, SigningEvent,
};
use frostsnap_nostr::{ChannelHandle, EventId, NostrIdentity, Nsec, PublicKey, ToBech32};
use nostr_relay_builder::prelude::*;
use nostr_sdk::nips::nip44::v2::{self, ConversationKey};
use nostr_sdk::{
    Alphabet, Client, Event, EventBuilder, Filter, Keys, Kind, SingleLetterTag, Tag, TagKind,
};
use rand_chacha::{rand_core::SeedableRng, ChaCha20Rng};
use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::mpsc;

const EVENT_TIMEOUT: Duration = Duration::from_secs(10);
const KIND_SIGNING: Kind = Kind::Custom(9001);
const KIND_RECEIVE_ADDRESS: Kind = Kind::Custom(7800);

#[derive(Clone)]
struct IndexedChannelSink {
    index: usize,
    tx: mpsc::UnboundedSender<(usize, ChannelEvent)>,
}

impl Sink<ChannelEvent> for IndexedChannelSink {
    fn send(&self, event: ChannelEvent) {
        let _ = self.tx.send((self.index, event));
    }
}

struct KeygenFinalizeEnv;

impl Env for KeygenFinalizeEnv {
    fn user_react_to_coordinator(
        &mut self,
        run: &mut Run,
        ci: usize,
        message: CoordinatorToUserMessage,
        rng: &mut impl rand_chacha::rand_core::RngCore,
    ) {
        if let CoordinatorToUserMessage::KeyGen {
            keygen_id,
            inner:
                CoordinatorToUserKeyGenMessage::KeyGenAck {
                    all_acks_received: true,
                    ..
                },
        } = message
        {
            let sends = run.participants[ci]
                .coordinator
                .finalize_keygen(keygen_id, TEST_ENCRYPTION_KEY, rng)
                .unwrap();
            run.extend_from_coordinator(ci, sends);
        }
    }
}

struct SigningPeer {
    keys: Keys,
    pubkey: PublicKey,
    handle: ChannelHandle,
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

fn build_wallet_fixture(
    device_counts: &[usize],
    threshold: u16,
    purpose: KeyPurpose,
    seed: u64,
) -> (Run, KeyContext, ChannelInitData, AccessStructureRef) {
    let mut rng = ChaCha20Rng::seed_from_u64(seed);
    let mut env = KeygenFinalizeEnv;
    let mut run = Run::start_after_remote_keygen(
        device_counts,
        threshold,
        "signing-channel-key",
        purpose,
        &mut env,
        &mut rng,
    );
    run.replenish_all_nonces(4, &mut env, &mut rng);

    let key_data = run.participants[0]
        .coordinator
        .iter_keys()
        .next()
        .expect("remote keygen produced a key")
        .clone();
    let access_structure_ref = key_data
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    let root_shared_key = key_data
        .complete_key
        .root_shared_key(
            access_structure_ref.access_structure_id,
            TEST_ENCRYPTION_KEY,
        )
        .unwrap();

    let participant_devices: Vec<_> = run
        .participants
        .iter()
        .map(|p| {
            let secret_bytes = p.keypair.secret_key().to_bytes();
            let keys = Keys::new(nostr_sdk::SecretKey::from_slice(&secret_bytes).unwrap());
            let pubkey: PublicKey = keys.public_key().into();
            let devices: Vec<_> = p.devices.keys().copied().collect();
            (pubkey, devices)
        })
        .collect();
    let devices_in_order: Vec<_> = run
        .participants
        .iter()
        .flat_map(|p| p.devices.keys().copied())
        .collect();
    let participants =
        ParticipantShares::from_device_lists(&participant_devices, &devices_in_order).unwrap();

    let init_data = ChannelInitData {
        key_name: key_data.key_name,
        purpose,
        root_shared_key,
        participants,
    };
    let key_context = init_data.key_context();
    (run, key_context, init_data, access_structure_ref)
}

async fn spawn_signing_peers(
    run: &Run,
    relay_url: &str,
    key_context: &KeyContext,
    init_data: &ChannelInitData,
    settling_window: Duration,
) -> (
    Vec<SigningPeer>,
    mpsc::UnboundedReceiver<(usize, ChannelEvent)>,
) {
    let n = run.participants.len();
    let (event_tx, mut event_rx) = mpsc::unbounded_channel();
    let mut peers = Vec::with_capacity(n);

    for (i, participant) in run.participants.iter().enumerate() {
        let secret_bytes = participant.keypair.secret_key().to_bytes();
        let keys = Keys::new(nostr_sdk::SecretKey::from_slice(&secret_bytes).unwrap());
        let pubkey: PublicKey = keys.public_key().into();
        let client = connect_client(relay_url).await;
        let init = if i == 0 {
            Some(init_data.clone())
        } else {
            None
        };
        let channel_client =
            ChannelClient::new(key_context.clone(), init).with_settling_window(settling_window);
        let sink = IndexedChannelSink {
            index: i,
            tx: event_tx.clone(),
        };
        let handle = channel_client
            .run(client, sink, imported_identity(&keys))
            .await
            .unwrap();
        peers.push(SigningPeer {
            keys,
            pubkey,
            handle,
        });
    }

    // Wait for every peer to report Connected and decode ChannelState from the creation event.
    let mut saw_connecting = vec![false; n];
    let mut saw_connected = vec![false; n];
    let mut saw_channel_state = vec![false; n];
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !(saw_connecting.iter().all(|v| *v)
        && saw_connected.iter().all(|v| *v)
        && saw_channel_state.iter().all(|v| *v))
    {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, event_rx.recv())
            .await
            .expect("timed out waiting for signing peers to initialize")
            .expect("channel event stream closed");
        match event {
            ChannelEvent::ConnectionState(ConnectionState::Connecting) => {
                saw_connecting[idx] = true;
            }
            ChannelEvent::ConnectionState(ConnectionState::Connected) => {
                saw_connected[idx] = true;
            }
            ChannelEvent::ChannelState { participants, .. } => {
                assert_eq!(participants.len(), n);
                for (pos, p) in participants.iter().enumerate() {
                    assert_eq!(p.share_indices, vec![(pos as u32) + 1]);
                }
                saw_channel_state[idx] = true;
            }
            _ => {}
        }
    }

    // Send one warmup chat from peer 0 so every peer's live subscription is active on MockRelay.
    let warmup_id = peers[0]
        .handle
        .send_message("signing-warmup".into(), None, &peers[0].keys)
        .await
        .unwrap();
    let mut warmup_seen = BTreeSet::new();
    let mut sender_ack = false;
    while warmup_seen.len() < n || !sender_ack {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, event_rx.recv())
            .await
            .expect("timed out waiting for signing warmup chat")
            .expect("channel event stream closed");
        match event {
            ChannelEvent::ChatMessage {
                message_id,
                pending,
                ..
            } if message_id == warmup_id => {
                assert_eq!(pending, idx == 0);
                warmup_seen.insert(idx);
            }
            ChannelEvent::MessageSent { message_id } if idx == 0 && message_id == warmup_id => {
                sender_ack = true;
            }
            _ => {}
        }
    }

    (peers, event_rx)
}

fn wrap_inner_event(channel_keys: &ChannelKeys, inner_event: &Event) -> Event {
    let inner_json = serde_json::to_string(inner_event).unwrap();
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let encrypted = v2::encrypt_to_bytes(&conversation_key, inner_json.as_bytes()).unwrap();
    let throwaway = Keys::generate();
    EventBuilder::new(Kind::Custom(4), BASE64.encode(encrypted))
        .tag(Tag::custom(
            TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
            vec![channel_keys.channel_id_hex()],
        ))
        .build(throwaway.public_key())
        .sign_with_keys(&throwaway)
        .unwrap()
}

fn decrypt_outer_event(outer_event: &Event, channel_keys: &ChannelKeys) -> Event {
    let payload = BASE64.decode(&outer_event.content).unwrap();
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let plaintext = v2::decrypt_to_bytes(&conversation_key, &payload).unwrap();
    let inner: Event = serde_json::from_slice(&plaintext).unwrap();
    inner.verify().unwrap();
    inner
}

async fn wait_for_signing_event_all<F>(
    rx: &mut mpsc::UnboundedReceiver<(usize, ChannelEvent)>,
    n: usize,
    label: &str,
    mut predicate: F,
) where
    F: FnMut(usize, &SigningEvent) -> bool,
{
    let mut seen = BTreeSet::new();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while seen.len() < n {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
            .expect("channel event stream closed");
        if let ChannelEvent::Signing { event, pending } = event {
            assert!(!pending, "dispatched signing events are never pending");
            if predicate(idx, &event) {
                seen.insert(idx);
            }
        }
    }
}

#[tokio::test]
async fn settling_timer_resets_on_each_offer_and_confirms_after_quiet_window() {
    const SETTLING_WINDOW: Duration = Duration::from_millis(240);
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let (mut run, key_context, init_data, access_structure_ref) =
        build_wallet_fixture(&[1, 1, 1], 2, KeyPurpose::Test, 701);

    let (peers, mut rx) =
        spawn_signing_peers(&run, &relay_url, &key_context, &init_data, SETTLING_WINDOW).await;

    let sign_task = WireSignTask::Test {
        message: "timer-reset-check".into(),
    };
    let request_id = peers[0]
        .handle
        .send_sign_request(&peers[0].keys, sign_task.clone(), "approve".into())
        .await
        .unwrap();
    wait_for_signing_event_all(
        &mut rx,
        3,
        "Request",
        |_, ev| matches!(ev, SigningEvent::Request { event_id, .. } if *event_id == request_id),
    )
    .await;

    let reservation_id = RemoteSignSessionId::new([0x11; 32]);

    // Peer 0 publishes one offer, which is short of threshold two, so the timer emits RoundPending.
    let dev0 = *run.participants[0].devices.keys().next().unwrap();
    let offer0 = run.participants[0]
        .coordinator
        .offer_to_sign(
            reservation_id,
            access_structure_ref,
            sign_task.clone(),
            dev0,
        )
        .unwrap();
    let offer0_id = peers[0]
        .handle
        .send_sign_offer(
            &peers[0].keys,
            request_id,
            vec![offer0.participant_binonces],
        )
        .await
        .unwrap();
    wait_for_signing_event_all(
        &mut rx,
        3,
        "Offer 0",
        |_, ev| matches!(ev, SigningEvent::Offer { event_id, .. } if *event_id == offer0_id),
    )
    .await;

    wait_for_signing_event_all(&mut rx, 3, "RoundPending", |_, ev| match ev {
        SigningEvent::RoundPending {
            request_id: rid,
            observed,
            threshold,
            ..
        } if *rid == request_id => {
            assert_eq!(observed, &vec![offer0_id]);
            assert_eq!(*threshold, 2);
            true
        }
        _ => false,
    })
    .await;

    // Peer 1 publishes a second offer, reaching threshold two and arming a 240 ms settling window.
    let dev1 = *run.participants[1].devices.keys().next().unwrap();
    let offer1 = run.participants[1]
        .coordinator
        .offer_to_sign(
            reservation_id,
            access_structure_ref,
            sign_task.clone(),
            dev1,
        )
        .unwrap();
    let offer1_sent_at = tokio::time::Instant::now();
    let offer1_id = peers[1]
        .handle
        .send_sign_offer(
            &peers[1].keys,
            request_id,
            vec![offer1.participant_binonces],
        )
        .await
        .unwrap();
    wait_for_signing_event_all(
        &mut rx,
        3,
        "Offer 1",
        |_, ev| matches!(ev, SigningEvent::Offer { event_id, .. } if *event_id == offer1_id),
    )
    .await;

    // Observe half of the settling window and verify RoundConfirmed has not fired early.
    let midpoint = offer1_sent_at + Duration::from_millis(130);
    while tokio::time::Instant::now() < midpoint {
        match tokio::time::timeout_at(midpoint, rx.recv()).await {
            Ok(Some((
                idx,
                ChannelEvent::Signing {
                    event:
                        SigningEvent::RoundConfirmed {
                            request_id: rid, ..
                        },
                    ..
                },
            ))) if rid == request_id => {
                panic!("peer {idx} confirmed the round before Offer 1's settling window elapsed");
            }
            Ok(Some(_)) => {}
            Ok(None) => panic!("channel event stream closed"),
            Err(_) => break,
        }
    }

    // Peer 2 publishes a third offer at the midpoint, resetting the 240 ms window on every peer.
    let dev2 = *run.participants[2].devices.keys().next().unwrap();
    let offer2 = run.participants[2]
        .coordinator
        .offer_to_sign(
            reservation_id,
            access_structure_ref,
            sign_task.clone(),
            dev2,
        )
        .unwrap();
    let offer2_id = peers[2]
        .handle
        .send_sign_offer(
            &peers[2].keys,
            request_id,
            vec![offer2.participant_binonces],
        )
        .await
        .unwrap();
    wait_for_signing_event_all(
        &mut rx,
        3,
        "Offer 2",
        |_, ev| matches!(ev, SigningEvent::Offer { event_id, .. } if *event_id == offer2_id),
    )
    .await;

    let mut confirmed_by_peer = BTreeMap::new();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while confirmed_by_peer.len() < 3 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for RoundConfirmed")
            .expect("channel event stream closed");
        if let ChannelEvent::Signing {
            event:
                SigningEvent::RoundConfirmed {
                    request_id: rid,
                    subset,
                    session_id,
                    ..
                },
            ..
        } = event
        {
            if rid == request_id {
                assert!(
                    tokio::time::Instant::now() >= offer1_sent_at + Duration::from_millis(320),
                    "Offer 2 must reset the settling timer past Offer 1's original 240 ms deadline"
                );
                let ids: Vec<EventId> = subset.iter().map(|entry| entry.event_id).collect();
                confirmed_by_peer.insert(idx, (session_id, ids));
            }
        }
    }

    let expected = &confirmed_by_peer[&0];
    assert_eq!(expected.1.len(), 2);
    for peer_idx in 1..3 {
        assert_eq!(&confirmed_by_peer[&peer_idx], expected);
    }
}

#[tokio::test]
async fn non_requester_cancel_is_rejected_and_requester_cancel_stops_the_round() {
    const SETTLING_WINDOW: Duration = Duration::from_millis(80);
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let (mut run, key_context, init_data, access_structure_ref) =
        build_wallet_fixture(&[1, 1], 2, KeyPurpose::Test, 702);

    // Use an 80 ms settling window and verify a cancelled request's timer never fires.
    let (peers, mut rx) =
        spawn_signing_peers(&run, &relay_url, &key_context, &init_data, SETTLING_WINDOW).await;

    let sign_task = WireSignTask::Test {
        message: "cancel-auth-check".into(),
    };
    let request_id = peers[0]
        .handle
        .send_sign_request(&peers[0].keys, sign_task.clone(), "cancel me".into())
        .await
        .unwrap();
    wait_for_signing_event_all(
        &mut rx,
        2,
        "Request",
        |_, ev| matches!(ev, SigningEvent::Request { event_id, .. } if *event_id == request_id),
    )
    .await;

    // Peer 1 is a group member, not the requester, so Peer 1's Cancel is rejected on both peers.
    let member_cancel_id = peers[1]
        .handle
        .send_sign_cancel(&peers[1].keys, request_id)
        .await
        .unwrap();
    wait_for_signing_event_all(&mut rx, 2, "non-requester member Cancel", |_, ev| {
        matches!(
            ev,
            SigningEvent::Rejected { event_id, author, reason, .. }
                if *event_id == member_cancel_id
                    && *author == peers[1].pubkey
                    && reason.contains("non-request-author")
        )
    })
    .await;

    // An outsider holding the channel secret cannot cancel the request either.
    let outsider_keys = Keys::generate();
    let outsider_pk: PublicKey = outsider_keys.public_key().into();
    let outsider_cancel_id = peers[1]
        .handle
        .send_sign_cancel(&outsider_keys, request_id)
        .await
        .unwrap();
    wait_for_signing_event_all(&mut rx, 2, "outsider Cancel", |_, ev| {
        matches!(
            ev,
            SigningEvent::Rejected { event_id, author, reason, .. }
                if *event_id == outsider_cancel_id
                    && *author == outsider_pk
                    && reason.contains("non-request-author")
        )
    })
    .await;

    // Peer 0 offers (arming the settling timer) and then cancels as the legitimate requester.
    let dev0 = *run.participants[0].devices.keys().next().unwrap();
    let offer0 = run.participants[0]
        .coordinator
        .offer_to_sign(
            RemoteSignSessionId::new([0x22; 32]),
            access_structure_ref,
            sign_task.clone(),
            dev0,
        )
        .unwrap();
    let offer0_id = peers[0]
        .handle
        .send_sign_offer(
            &peers[0].keys,
            request_id,
            vec![offer0.participant_binonces],
        )
        .await
        .unwrap();
    wait_for_signing_event_all(
        &mut rx,
        2,
        "Offer 0",
        |_, ev| matches!(ev, SigningEvent::Offer { event_id, .. } if *event_id == offer0_id),
    )
    .await;

    let requester_cancel_id = peers[0]
        .handle
        .send_sign_cancel(&peers[0].keys, request_id)
        .await
        .unwrap();
    wait_for_signing_event_all(&mut rx, 2, "requester Cancel", |_, ev| {
        matches!(
            ev,
            SigningEvent::Cancel { event_id, author, request_id: rid, .. }
                if *event_id == requester_cancel_id
                    && *author == peers[0].pubkey
                    && *rid == request_id
        )
    })
    .await;

    // Start a second request with one offer and wait for its settling timer to fire RoundPending.
    // Because Request 2's timer was armed after Request 1's timer, Request 1's deadline has
    // already passed without needing any sleep call.
    let second_task = WireSignTask::Test {
        message: "timer-sentinel-after-cancel".into(),
    };
    let second_req_id = peers[0]
        .handle
        .send_sign_request(&peers[0].keys, second_task.clone(), "second".into())
        .await
        .unwrap();
    let second_offer = run.participants[0]
        .coordinator
        .offer_to_sign(
            RemoteSignSessionId::new([0x24; 32]),
            access_structure_ref,
            second_task,
            dev0,
        )
        .unwrap();
    peers[0]
        .handle
        .send_sign_offer(
            &peers[0].keys,
            second_req_id,
            vec![second_offer.participant_binonces],
        )
        .await
        .unwrap();

    let mut second_pending_seen = BTreeSet::new();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while second_pending_seen.len() < 2 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for second request RoundPending")
            .expect("channel event stream closed");
        if let ChannelEvent::Signing { event, .. } = event {
            match event {
                SigningEvent::RoundPending {
                    request_id: rid, ..
                } if rid == request_id => {
                    panic!("cancelled first request emitted RoundPending");
                }
                SigningEvent::RoundConfirmed {
                    request_id: rid, ..
                } if rid == request_id => {
                    panic!("cancelled first request emitted RoundConfirmed");
                }
                SigningEvent::RoundPending {
                    request_id: rid, ..
                } if rid == second_req_id => {
                    second_pending_seen.insert(idx);
                }
                _ => {}
            }
        }
    }

    // A late offer arriving on the cancelled first request is rejected.
    let dev1 = *run.participants[1].devices.keys().next().unwrap();
    let late_offer = run.participants[1]
        .coordinator
        .offer_to_sign(
            RemoteSignSessionId::new([0x23; 32]),
            access_structure_ref,
            sign_task,
            dev1,
        )
        .unwrap();
    let late_offer_id = peers[1]
        .handle
        .send_sign_offer(
            &peers[1].keys,
            request_id,
            vec![late_offer.participant_binonces],
        )
        .await
        .unwrap();
    wait_for_signing_event_all(&mut rx, 2, "late Offer after Cancel", |_, ev| {
        matches!(
            ev,
            SigningEvent::Rejected { event_id, reason, .. }
                if *event_id == late_offer_id && reason.contains("after round was decided")
        )
    })
    .await;
}

#[tokio::test]
async fn signing_channel_filters_wrong_channel_wrong_key_replays_and_malformed_events() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();

    let (mut run_a, key_context_a, init_a, ar_a) =
        build_wallet_fixture(&[1, 1], 2, KeyPurpose::Test, 703);
    let (_run_b, key_context_b, init_b, _ar_b) =
        build_wallet_fixture(&[1, 1], 2, KeyPurpose::Test, 704);

    // Run both wallets' ChannelClients on one shared nostr Client to check channel isolation.
    let shared_client = connect_client(&relay_url).await;
    let (event_tx, mut rx) = mpsc::unbounded_channel();

    let secret_a0 = run_a.participants[0].keypair.secret_key().to_bytes();
    let keys_a0 = Keys::new(nostr_sdk::SecretKey::from_slice(&secret_a0).unwrap());
    let secret_a1 = run_a.participants[1].keypair.secret_key().to_bytes();
    let keys_a1 = Keys::new(nostr_sdk::SecretKey::from_slice(&secret_a1).unwrap());
    let keys_b0 = Keys::generate();

    let handle_a = ChannelClient::new(key_context_a.clone(), Some(init_a))
        .run(
            shared_client.clone(),
            IndexedChannelSink {
                index: 0,
                tx: event_tx.clone(),
            },
            imported_identity(&keys_a0),
        )
        .await
        .unwrap();
    let handle_b = ChannelClient::new(key_context_b, Some(init_b))
        .run(
            shared_client,
            IndexedChannelSink {
                index: 1,
                tx: event_tx,
            },
            imported_identity(&keys_b0),
        )
        .await
        .unwrap();

    let mut ready = [false, false];
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !ready.iter().all(|v| *v) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for ChannelState")
            .expect("channel event stream closed");
        if matches!(event, ChannelEvent::ChannelState { .. }) {
            ready[idx] = true;
        }
    }

    // A request published on wallet B arrives on wallet B and never leaks into wallet A.
    let b_request_id = handle_b
        .send_sign_request(
            &keys_b0,
            WireSignTask::Test {
                message: "wallet-b-only".into(),
            },
            "only b".into(),
        )
        .await
        .unwrap();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for wallet B request")
            .expect("channel event stream closed");
        if let ChannelEvent::Signing {
            event: SigningEvent::Request { event_id, .. },
            ..
        } = event
        {
            assert_eq!(idx, 1, "wallet B request leaked into wallet A");
            if event_id == b_request_id {
                break;
            }
        }
    }

    // A BitcoinTransaction request sent to a KeyPurpose::Test channel is rejected by SigningEventTree.
    let wrong_purpose_id = handle_a
        .send_sign_request(
            &keys_a0,
            WireSignTask::BitcoinTransaction(TransactionTemplate::new()),
            "wrong purpose".into(),
        )
        .await
        .unwrap();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for wrong-purpose rejection")
            .expect("channel event stream closed");
        if idx == 0 {
            if let ChannelEvent::Signing {
                event:
                    SigningEvent::Rejected {
                        event_id, reason, ..
                    },
                ..
            } = event
            {
                assert_eq!(event_id, wrong_purpose_id);
                assert!(reason.contains("sign task doesn't fit this key"));
                break;
            }
        }
    }

    // Inject malformed bincode payloads and missing e-tag signing variants onto wallet A's channel.
    let channel_keys_a =
        ChannelKeys::from_access_structure_id(&key_context_a.access_structure_id());
    let raw_sender = connect_client(&relay_url).await;

    let bad_signing = EventBuilder::new(KIND_SIGNING, BASE64.encode([0xFF, 0xFF, 0xFF]))
        .build(keys_a1.public_key())
        .sign_with_keys(&keys_a1)
        .unwrap();
    let bad_receive = EventBuilder::new(KIND_RECEIVE_ADDRESS, BASE64.encode([0xFF]))
        .build(keys_a1.public_key())
        .sign_with_keys(&keys_a1)
        .unwrap();

    // Variant 1 is Offer(Vec<ParticipantBinonces>), variant 2 is Partial, variant 3 is Cancel.
    let offer_no_etag = EventBuilder::new(KIND_SIGNING, BASE64.encode([0x01, 0x00]))
        .build(keys_a1.public_key())
        .sign_with_keys(&keys_a1)
        .unwrap();
    let cancel_no_etag = EventBuilder::new(KIND_SIGNING, BASE64.encode([0x03]))
        .build(keys_a1.public_key())
        .sign_with_keys(&keys_a1)
        .unwrap();

    let dummy_partial_shares = ParticipantSignatureShares {
        share_index: ShareIndex::from(core::num::NonZeroU32::new(1).unwrap()),
        signature_shares: vec![Scalar::<_, Zero>::zero()],
    };
    let mut partial_bytes = vec![0x02, 0x00];
    partial_bytes.extend(
        bincode::encode_to_vec(&dummy_partial_shares, bincode::config::standard()).unwrap(),
    );
    let partial_no_etag = EventBuilder::new(KIND_SIGNING, BASE64.encode(partial_bytes))
        .build(keys_a1.public_key())
        .sign_with_keys(&keys_a1)
        .unwrap();

    let expected_error_ids: BTreeSet<EventId> = [
        &bad_signing,
        &bad_receive,
        &offer_no_etag,
        &cancel_no_etag,
        &partial_no_etag,
    ]
    .into_iter()
    .map(|ev| EventId::from(ev.id))
    .collect();

    for inner in [
        &bad_signing,
        &bad_receive,
        &offer_no_etag,
        &cancel_no_etag,
        &partial_no_etag,
    ] {
        raw_sender
            .send_event(&wrap_inner_event(&channel_keys_a, inner))
            .await
            .unwrap();
    }

    let mut seen_errors = BTreeMap::new();
    while seen_errors.len() < expected_error_ids.len() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for ChannelEvent::Error")
            .expect("channel event stream closed");
        if idx == 0 {
            if let ChannelEvent::Error {
                event_id, reason, ..
            } = event
            {
                if expected_error_ids.contains(&event_id) {
                    seen_errors.insert(event_id, reason);
                }
            }
        }
    }
    assert!(
        seen_errors[&EventId::from(bad_signing.id)].contains("failed to decode signing message")
    );
    assert!(seen_errors[&EventId::from(bad_receive.id)]
        .contains("failed to decode receive-address payload"));
    assert!(seen_errors[&EventId::from(offer_no_etag.id)].contains("signing offer missing e-tag"));
    assert!(seen_errors[&EventId::from(cancel_no_etag.id)].contains("signing cancel missing e-tag"));
    assert!(
        seen_errors[&EventId::from(partial_no_etag.id)].contains("signing partial missing e-tag")
    );

    // Publish a valid Request and Offer on wallet A, then inject re-wrapped replays and a colliding Offer.
    let valid_task = WireSignTask::Test {
        message: "replay-and-collision-check".into(),
    };
    let req_id = handle_a
        .send_sign_request(&keys_a0, valid_task.clone(), "sign".into())
        .await
        .unwrap();
    let dev_a0 = *run_a.participants[0].devices.keys().next().unwrap();
    let offer_a0 = run_a.participants[0]
        .coordinator
        .offer_to_sign(
            RemoteSignSessionId::new([0x31; 32]),
            ar_a,
            valid_task,
            dev_a0,
        )
        .unwrap();
    let offer_id = handle_a
        .send_sign_offer(
            &keys_a0,
            req_id,
            vec![offer_a0.participant_binonces.clone()],
        )
        .await
        .unwrap();

    let mut saw_req = false;
    let mut saw_offer = false;
    while !(saw_req && saw_offer) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for valid Request and Offer")
            .expect("channel event stream closed");
        if idx == 0 {
            if let ChannelEvent::Signing { event, .. } = event {
                match event {
                    SigningEvent::Request { event_id, .. } if event_id == req_id => saw_req = true,
                    SigningEvent::Offer { event_id, .. } if event_id == offer_id => {
                        saw_offer = true;
                    }
                    _ => {}
                }
            }
        }
    }

    // Fetch the signed inner Request and Offer from MockRelay and replay them in fresh outer wrappers.
    let outers = raw_sender
        .fetch_events(
            Filter::new()
                .custom_tag(
                    SingleLetterTag::lowercase(Alphabet::H),
                    channel_keys_a.channel_id_hex(),
                )
                .kind(Kind::Custom(4)),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    for target_id in [req_id, offer_id] {
        let inner = outers
            .iter()
            .map(|outer| decrypt_outer_event(outer, &channel_keys_a))
            .find(|inner| EventId::from(inner.id) == target_id)
            .expect("inner event must exist on MockRelay");
        raw_sender
            .send_event(&wrap_inner_event(&channel_keys_a, &inner))
            .await
            .unwrap();
    }

    // Peer 1 now sends a distinct Offer claiming Peer 0's already-offered share index 1.
    let colliding_offer_id = handle_a
        .send_sign_offer(&keys_a1, req_id, vec![offer_a0.participant_binonces])
        .await
        .unwrap();

    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for colliding-share rejection")
            .expect("channel event stream closed");
        if idx != 0 {
            continue;
        }
        if let ChannelEvent::Signing { event, .. } = event {
            match event {
                SigningEvent::Request { event_id, .. } if event_id == req_id => {
                    panic!("replayed Request bypassed inner-event deduplication");
                }
                SigningEvent::Offer { event_id, .. } if event_id == offer_id => {
                    panic!("replayed Offer bypassed inner-event deduplication");
                }
                SigningEvent::Rejected {
                    event_id, reason, ..
                } => {
                    assert_eq!(
                        event_id, colliding_offer_id,
                        "unexpected rejection before colliding offer: {reason}"
                    );
                    // The creation event gives share index 1 to Peer 0, so the ownership check
                    // refuses the offer first.
                    assert!(reason.contains("owned by another member"), "{reason}");
                    break;
                }
                _ => {}
            }
        }
    }
}

fn synthetic_wallet_tx(
    fill_byte: u8,
    outputs: Vec<(ScriptBuf, Option<BitcoinBip32Path>)>,
    first_seen: Option<u64>,
    confirmation_time: Option<ConfirmationTime>,
) -> WalletTx {
    let mut is_mine = HashMap::new();
    let mut tx_outputs = Vec::with_capacity(outputs.len());
    for (spk, maybe_path) in outputs {
        if let Some(path) = maybe_path {
            is_mine.insert(spk.clone(), path);
        }
        tx_outputs.push(TxOut {
            value: Amount::from_sat(50_000),
            script_pubkey: spk,
        });
    }
    let inner = BtcTx {
        version: bitcoin::transaction::Version::TWO,
        lock_time: bitcoin::absolute::LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: bitcoin::Txid::from_byte_array([fill_byte; 32]),
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence::ENABLE_RBF_NO_LOCKTIME,
            witness: Witness::new(),
        }],
        output: tx_outputs,
    };
    let txid = inner.compute_txid();
    let confirmations = u32::from(confirmation_time.is_some());
    WalletTx {
        inner: Arc::new(inner),
        txid,
        confirmation_time,
        confirmations,
        first_seen,
        last_seen: first_seen,
        prevouts: HashMap::new(),
        is_mine,
    }
}

fn p2tr_spk_for_path(key_context: &KeyContext, path: BitcoinBip32Path) -> ScriptBuf {
    LocalSpk {
        master_appkey: key_context.master_appkey(),
        bip32_path: path,
    }
    .spk()
}

#[tokio::test]
async fn receive_address_and_tx_observation_correlate_chronologically_and_clamp_timestamps() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let (run, key_context, init_data, _ar) = build_wallet_fixture(
        &[1, 1],
        2,
        KeyPurpose::Bitcoin(bitcoin::Network::Bitcoin),
        705,
    );

    let (peers, mut rx) = spawn_signing_peers(
        &run,
        &relay_url,
        &key_context,
        &init_data,
        Duration::from_secs(4),
    )
    .await;
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;

    // Peer 0 shares external derivation index 4 with a memo, emitting pending locally and non-pending to Peer 1.
    let announce_four_id = peers[0]
        .handle
        .send_receive_address(&peers[0].keys, 4, "invoice-four".into())
        .await
        .unwrap();

    let mut sender_pending = false;
    let mut sender_sent = false;
    let mut peer_received = false;
    while !(sender_pending && sender_sent && peer_received) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for ReceiveAddress delivery")
            .expect("channel event stream closed");
        match (idx, event) {
            (
                0,
                ChannelEvent::ReceiveAddress {
                    message_id,
                    pending,
                    derivation_index,
                    memo,
                    ..
                },
            ) if message_id == announce_four_id => {
                assert!(pending);
                assert_eq!(derivation_index, 4);
                assert_eq!(memo, "invoice-four");
                sender_pending = true;
            }
            (0, ChannelEvent::MessageSent { message_id }) if message_id == announce_four_id => {
                sender_sent = true;
            }
            (
                1,
                ChannelEvent::ReceiveAddress {
                    message_id,
                    pending,
                    derivation_index,
                    memo,
                    ..
                },
            ) if message_id == announce_four_id => {
                assert!(!pending);
                assert_eq!(derivation_index, 4);
                assert_eq!(memo, "invoice-four");
                peer_received = true;
            }
            _ => {}
        }
    }

    // Observing a mempool payment to external index 4 links address_reveal_event and ignores duplicate notifies.
    let ext_four = BitcoinBip32Path::external(NormalIndex::new(4).unwrap());
    let mempool_tx = synthetic_wallet_tx(
        0xA1,
        vec![(p2tr_spk_for_path(&key_context, ext_four), Some(ext_four))],
        Some(2_000),
        None,
    );
    let incoming_txid = mempool_tx.txid.to_string();
    peers[1]
        .handle
        .notify_tx_observed(mempool_tx.clone())
        .await
        .unwrap();
    peers[1]
        .handle
        .notify_tx_observed(mempool_tx)
        .await
        .unwrap();

    // Confirming with a block time earlier than first_seen clamps Confirmed timestamp to first_seen + 1.
    let confirmed_tx = synthetic_wallet_tx(
        0xA1,
        vec![(p2tr_spk_for_path(&key_context, ext_four), Some(ext_four))],
        Some(2_000),
        Some(ConfirmationTime {
            height: 840_000,
            time: 1_950,
        }),
    );
    peers[1]
        .handle
        .notify_tx_observed(confirmed_tx.clone())
        .await
        .unwrap();
    peers[1]
        .handle
        .notify_tx_observed(confirmed_tx)
        .await
        .unwrap();

    // An internal change output at index 4 must not correlate with the external index 4 announcement.
    let int_four = BitcoinBip32Path::internal(NormalIndex::new(4).unwrap());
    let change_only_tx = synthetic_wallet_tx(
        0xB2,
        vec![(p2tr_spk_for_path(&key_context, int_four), Some(int_four))],
        Some(3_000),
        None,
    );
    let change_txid = change_only_tx.txid.to_string();
    peers[1]
        .handle
        .notify_tx_observed(change_only_tx)
        .await
        .unwrap();

    // Observing external index 9 before announcing index 9 leaves address_reveal_event empty and never back-patches.
    let ext_nine = BitcoinBip32Path::external(NormalIndex::new(9).unwrap());
    let unannounced_mempool = synthetic_wallet_tx(
        0xC3,
        vec![(p2tr_spk_for_path(&key_context, ext_nine), Some(ext_nine))],
        Some(4_000),
        None,
    );
    let unannounced_txid = unannounced_mempool.txid.to_string();
    peers[1]
        .handle
        .notify_tx_observed(unannounced_mempool)
        .await
        .unwrap();

    let mut observations = Vec::new();

    let announce_nine_id = peers[0]
        .handle
        .send_receive_address(&peers[0].keys, 9, "late-announcement".into())
        .await
        .unwrap();
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for Peer 1 to observe index 9 announcement")
            .expect("channel event stream closed");
        if idx == 1 {
            match event {
                ChannelEvent::TxObservation {
                    txid,
                    kind,
                    timestamp,
                    address_reveal_event,
                    signing_start_event,
                } => {
                    observations.push((
                        txid,
                        kind,
                        timestamp,
                        address_reveal_event,
                        signing_start_event,
                    ));
                }
                ChannelEvent::ReceiveAddress { message_id, .. }
                    if message_id == announce_nine_id =>
                {
                    break;
                }
                _ => {}
            }
        }
    }

    let unannounced_confirmed = synthetic_wallet_tx(
        0xC3,
        vec![(p2tr_spk_for_path(&key_context, ext_nine), Some(ext_nine))],
        Some(4_000),
        Some(ConfirmationTime {
            height: 840_001,
            time: 4_100,
        }),
    );
    peers[1]
        .handle
        .notify_tx_observed(unannounced_confirmed)
        .await
        .unwrap();

    // A BitcoinTransaction sign request records its txid so observing that outgoing tx attaches signing_start_event.
    let mut tx_template = TransactionTemplate::new();
    tx_template.push_imaginary_owned_input(
        LocalSpk {
            master_appkey: key_context.master_appkey(),
            bip32_path: BitcoinBip32Path::external(NormalIndex::ZERO),
        },
        Amount::from_sat(100_000),
    );
    let recipient_xonly =
        AppTweak::TestMessage.derive_xonly_key(&key_context.master_appkey().to_xpub());
    tx_template.push_foreign_output(TxOut {
        value: Amount::from_sat(90_000),
        script_pubkey: ScriptBuf::new_p2tr_tweaked(
            bitcoin::key::TweakedPublicKey::dangerous_assume_tweaked(recipient_xonly.into()),
        ),
    });
    let outgoing_btc_tx = tx_template.to_rust_bitcoin_tx();
    let outgoing_txid = outgoing_btc_tx.compute_txid().to_string();

    let sign_request_id = peers[0]
        .handle
        .send_sign_request(
            &peers[0].keys,
            WireSignTask::BitcoinTransaction(tx_template),
            "pay vendor".into(),
        )
        .await
        .unwrap();
    let mut req_seen = BTreeSet::new();
    while req_seen.len() < 2 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for BitcoinTransaction Request")
            .expect("channel event stream closed");
        match event {
            ChannelEvent::TxObservation {
                txid,
                kind,
                timestamp,
                address_reveal_event,
                signing_start_event,
            } if idx == 1 => {
                observations.push((
                    txid,
                    kind,
                    timestamp,
                    address_reveal_event,
                    signing_start_event,
                ));
            }
            ChannelEvent::Signing {
                event: SigningEvent::Request { event_id, .. },
                ..
            } if event_id == sign_request_id => {
                req_seen.insert(idx);
            }
            _ => {}
        }
    }

    let mut outgoing_is_mine = HashMap::new();
    let in_path = BitcoinBip32Path::external(NormalIndex::ZERO);
    outgoing_is_mine.insert(p2tr_spk_for_path(&key_context, in_path), in_path);
    let outgoing_wallet_tx = WalletTx {
        txid: outgoing_btc_tx.compute_txid(),
        inner: Arc::new(outgoing_btc_tx),
        confirmation_time: None,
        confirmations: 0,
        first_seen: Some(5_000),
        last_seen: Some(5_000),
        prevouts: HashMap::new(),
        is_mine: outgoing_is_mine,
    };
    peers[1]
        .handle
        .notify_tx_observed(outgoing_wallet_tx)
        .await
        .unwrap();

    while let Ok((idx, event)) = rx.try_recv() {
        if idx == 1 {
            if let ChannelEvent::TxObservation {
                txid,
                kind,
                timestamp,
                address_reveal_event,
                signing_start_event,
            } = event
            {
                observations.push((
                    txid,
                    kind,
                    timestamp,
                    address_reveal_event,
                    signing_start_event,
                ));
            }
        }
    }
    while !observations.iter().any(|(txid, ..)| txid == &outgoing_txid) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for outgoing TxObservation")
            .expect("channel event stream closed");
        if idx == 1 {
            if let ChannelEvent::TxObservation {
                txid,
                kind,
                timestamp,
                address_reveal_event,
                signing_start_event,
            } = event
            {
                observations.push((
                    txid,
                    kind,
                    timestamp,
                    address_reveal_event,
                    signing_start_event,
                ));
            }
        }
    }

    assert_eq!(
        observations,
        vec![
            (
                incoming_txid.clone(),
                ObservationKind::Mempool,
                2_000,
                Some(announce_four_id),
                None,
            ),
            (
                incoming_txid,
                ObservationKind::Confirmed,
                2_001,
                Some(announce_four_id),
                None,
            ),
            (change_txid, ObservationKind::Mempool, 3_000, None, None),
            (
                unannounced_txid.clone(),
                ObservationKind::Mempool,
                4_000,
                None,
                None,
            ),
            (
                unannounced_txid,
                ObservationKind::Confirmed,
                4_100,
                None,
                None,
            ),
            (
                outgoing_txid,
                ObservationKind::Mempool,
                5_000,
                None,
                Some(sign_request_id),
            ),
        ]
    );
}
