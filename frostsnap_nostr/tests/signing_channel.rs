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
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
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

fn wrap_inner_event_with_h_tag(
    encryption_keys: &ChannelKeys,
    h_tag_hex: &str,
    inner_event: &Event,
) -> Event {
    let inner_json = serde_json::to_string(inner_event).unwrap();
    let conversation_key = ConversationKey::new(encryption_keys.shared_secret);
    let encrypted = v2::encrypt_to_bytes(&conversation_key, inner_json.as_bytes()).unwrap();
    let throwaway = Keys::generate();
    EventBuilder::new(Kind::Custom(4), BASE64.encode(encrypted))
        .tag(Tag::custom(
            TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
            vec![h_tag_hex.to_string()],
        ))
        .build(throwaway.public_key())
        .sign_with_keys(&throwaway)
        .unwrap()
}

fn wrap_inner_event(channel_keys: &ChannelKeys, inner_event: &Event) -> Event {
    wrap_inner_event_with_h_tag(channel_keys, &channel_keys.channel_id_hex(), inner_event)
}

fn try_decrypt_outer_event(outer_event: &Event, channel_keys: &ChannelKeys) -> Option<Event> {
    let payload = BASE64.decode(&outer_event.content).ok()?;
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let plaintext = v2::decrypt_to_bytes(&conversation_key, &payload).ok()?;
    let inner: Event = serde_json::from_slice(&plaintext).ok()?;
    inner.verify().ok()?;
    Some(inner)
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
        match event {
            ChannelEvent::Signing { event, pending } => {
                assert!(!pending, "dispatched signing events are never pending");
                assert!(
                    predicate(idx, &event),
                    "unexpected SigningEvent on peer {idx} while waiting for {label}: {event:?}",
                );
                assert!(
                    seen.insert(idx),
                    "peer {idx} emitted duplicate {label}: {event:?}",
                );
            }
            ChannelEvent::Error {
                event_id,
                author,
                reason,
                ..
            } => {
                panic!(
                    "unexpected ChannelEvent::Error on peer {idx} while waiting for {label}: event_id={event_id}, author={author}, reason={reason}",
                );
            }
            ChannelEvent::MessageSendFailed { message_id, reason } => {
                panic!(
                    "unexpected MessageSendFailed on peer {idx} while waiting for {label}: message_id={message_id}, reason={reason}",
                );
            }
            ChannelEvent::ReceiveAddressSendFailed { message_id, reason } => {
                panic!(
                    "unexpected ReceiveAddressSendFailed on peer {idx} while waiting for {label}: message_id={message_id}, reason={reason}",
                );
            }
            ChannelEvent::ConnectionState(..)
            | ChannelEvent::GroupMetadata { .. }
            | ChannelEvent::ChannelState { .. }
            | ChannelEvent::ChatMessage { .. }
            | ChannelEvent::MessageSent { .. }
            | ChannelEvent::ReceiveAddress { .. }
            | ChannelEvent::TxObservation { .. } => {}
        }
    }
}

#[tokio::test]
async fn settling_timer_emits_pending_below_threshold_then_confirms_at_threshold() {
    const SETTLING_WINDOW: Duration = Duration::from_millis(50);
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let (mut run, key_context, init_data, access_structure_ref) =
        build_wallet_fixture(&[1, 1, 1], 2, KeyPurpose::Test, 700);

    let (peers, mut rx) =
        spawn_signing_peers(&run, &relay_url, &key_context, &init_data, SETTLING_WINDOW).await;

    let sign_task = WireSignTask::Test {
        message: "pending-then-confirm-check".into(),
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

    let reservation_id = RemoteSignSessionId::new([0x10; 32]);

    // Peer 0 publishes one offer, which is short of threshold two, so each peer emits Offer 0 and then RoundPending.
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

    let mut offer0_seen = BTreeSet::new();
    let mut pending_seen = BTreeSet::new();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while offer0_seen.len() < 3 || pending_seen.len() < 3 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for Offer 0 and RoundPending")
            .expect("channel event stream closed");
        match event {
            ChannelEvent::Signing { event, pending } => {
                assert!(!pending, "dispatched signing events are never pending");
                match event {
                    SigningEvent::Offer { event_id, .. } if event_id == offer0_id => {
                        assert!(
                            offer0_seen.insert(idx),
                            "peer {idx} emitted duplicate Offer 0"
                        );
                    }
                    SigningEvent::RoundPending {
                        request_id: rid,
                        observed,
                        threshold,
                        ..
                    } if rid == request_id => {
                        assert!(
                            offer0_seen.contains(&idx),
                            "peer {idx} emitted RoundPending before Offer 0"
                        );
                        assert_eq!(observed, vec![offer0_id]);
                        assert_eq!(threshold, 2);
                        assert!(
                            pending_seen.insert(idx),
                            "peer {idx} emitted duplicate RoundPending"
                        );
                    }
                    other => {
                        panic!("unexpected SigningEvent on peer {idx} before Offer 1: {other:?}")
                    }
                }
            }
            ChannelEvent::Error { reason, .. } => {
                panic!("unexpected ChannelEvent::Error on peer {idx}: {reason}");
            }
            _ => {}
        }
    }

    // RoundPending leaves the round open, so Peer 1's offer reaches threshold two and confirms the round.
    let dev1 = *run.participants[1].devices.keys().next().unwrap();
    let offer1 = run.participants[1]
        .coordinator
        .offer_to_sign(reservation_id, access_structure_ref, sign_task, dev1)
        .unwrap();
    let offer1_id = peers[1]
        .handle
        .send_sign_offer(
            &peers[1].keys,
            request_id,
            vec![offer1.participant_binonces],
        )
        .await
        .unwrap();

    let mut offer1_seen = BTreeSet::new();
    let mut confirmed_by_peer = BTreeMap::new();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while offer1_seen.len() < 3 || confirmed_by_peer.len() < 3 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for Offer 1 and RoundConfirmed")
            .expect("channel event stream closed");
        match event {
            ChannelEvent::Signing { event, pending } => {
                assert!(!pending, "dispatched signing events are never pending");
                match event {
                    SigningEvent::Offer { event_id, .. } if event_id == offer1_id => {
                        assert!(
                            offer1_seen.insert(idx),
                            "peer {idx} emitted duplicate Offer 1"
                        );
                    }
                    SigningEvent::RoundConfirmed {
                        request_id: rid,
                        subset,
                        session_id,
                        ..
                    } if rid == request_id => {
                        assert!(
                            offer1_seen.contains(&idx),
                            "peer {idx} emitted RoundConfirmed before Offer 1"
                        );
                        let ids: Vec<EventId> = subset.iter().map(|entry| entry.event_id).collect();
                        assert!(
                            confirmed_by_peer.insert(idx, (session_id, ids)).is_none(),
                            "peer {idx} emitted duplicate RoundConfirmed"
                        );
                    }
                    other => {
                        panic!(
                            "unexpected SigningEvent on peer {idx} during confirmation: {other:?}"
                        )
                    }
                }
            }
            ChannelEvent::Error { reason, .. } => {
                panic!("unexpected ChannelEvent::Error on peer {idx}: {reason}");
            }
            _ => {}
        }
    }

    let expected = &confirmed_by_peer[&0];
    assert_eq!(expected.1.len(), 2);
    assert!(expected.1.contains(&offer0_id));
    assert!(expected.1.contains(&offer1_id));
    for peer_idx in 1..3 {
        assert_eq!(&confirmed_by_peer[&peer_idx], expected);
    }
}

#[tokio::test]
async fn settling_timer_resets_on_each_offer_and_confirms_after_quiet_window() {
    // Use a generous window and a second reference request so timer-reset ordering relies on
    // sequential processing barriers rather than tight wall-clock sleeps.
    const SETTLING_WINDOW: Duration = Duration::from_secs(5);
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
        "target Request",
        |_, ev| matches!(ev, SigningEvent::Request { event_id, .. } if *event_id == request_id),
    )
    .await;

    let ref_task = WireSignTask::Test {
        message: "timer-reset-reference".into(),
    };
    let ref_request_id = peers[0]
        .handle
        .send_sign_request(&peers[0].keys, ref_task.clone(), "reference".into())
        .await
        .unwrap();
    wait_for_signing_event_all(
        &mut rx,
        3,
        "reference Request",
        |_, ev| matches!(ev, SigningEvent::Request { event_id, .. } if *event_id == ref_request_id),
    )
    .await;

    let reservation_id = RemoteSignSessionId::new([0x11; 32]);

    // Peer 0 and Peer 1 publish two offers on the target request, reaching threshold two and arming its timer.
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

    // Peer 0 arms the reference request strictly after every peer processed Offer 1, so its deadline lands later.
    let ref_offer = run.participants[0]
        .coordinator
        .offer_to_sign(
            RemoteSignSessionId::new([0x12; 32]),
            access_structure_ref,
            ref_task,
            dev0,
        )
        .unwrap();
    let ref_offer_id = peers[0]
        .handle
        .send_sign_offer(
            &peers[0].keys,
            ref_request_id,
            vec![ref_offer.participant_binonces],
        )
        .await
        .unwrap();
    wait_for_signing_event_all(
        &mut rx,
        3,
        "reference Offer",
        |_, ev| matches!(ev, SigningEvent::Offer { event_id, .. } if *event_id == ref_offer_id),
    )
    .await;

    // Peer 2 publishes Offer 2 strictly after every peer processed the reference offer, resetting the target timer past it.
    let dev2 = *run.participants[2].devices.keys().next().unwrap();
    let offer2 = run.participants[2]
        .coordinator
        .offer_to_sign(reservation_id, access_structure_ref, sign_task, dev2)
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

    // Because Offer 2 reset the target timer after the reference timer was armed, every peer must
    // emit RoundPending for the reference request before emitting RoundConfirmed for the target request.
    let mut ref_pending_seen = BTreeSet::new();
    let mut confirmed_by_peer = BTreeMap::new();
    let deadline = tokio::time::Instant::now() + SETTLING_WINDOW + EVENT_TIMEOUT;
    while ref_pending_seen.len() < 3 || confirmed_by_peer.len() < 3 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for reference RoundPending and reset RoundConfirmed")
            .expect("channel event stream closed");
        match event {
            ChannelEvent::Signing { event, pending } => {
                assert!(!pending, "dispatched signing events are never pending");
                match event {
                    SigningEvent::RoundPending {
                        request_id: rid,
                        observed,
                        threshold,
                        ..
                    } if rid == ref_request_id => {
                        assert_eq!(observed, vec![ref_offer_id]);
                        assert_eq!(threshold, 2);
                        assert!(
                            !confirmed_by_peer.contains_key(&idx),
                            "peer {idx} confirmed the target round before the reference timer expired"
                        );
                        assert!(
                            ref_pending_seen.insert(idx),
                            "peer {idx} emitted duplicate reference RoundPending"
                        );
                    }
                    SigningEvent::RoundConfirmed {
                        request_id: rid,
                        subset,
                        session_id,
                        ..
                    } if rid == request_id => {
                        assert!(
                            ref_pending_seen.contains(&idx),
                            "peer {idx} confirmed the target round before the reference timer expired, so Offer 2 did not reset the settling timer"
                        );
                        let ids: Vec<EventId> = subset.iter().map(|entry| entry.event_id).collect();
                        assert!(
                            confirmed_by_peer.insert(idx, (session_id, ids)).is_none(),
                            "peer {idx} emitted duplicate RoundConfirmed"
                        );
                    }
                    other => panic!("unexpected SigningEvent on peer {idx}: {other:?}"),
                }
            }
            ChannelEvent::Error { reason, .. } => {
                panic!("unexpected ChannelEvent::Error on peer {idx}: {reason}");
            }
            _ => {}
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
    const SETTLING_WINDOW: Duration = Duration::from_secs(5);
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let (mut run, key_context, init_data, access_structure_ref) =
        build_wallet_fixture(&[1, 1], 2, KeyPurpose::Test, 702);

    // Use a generous settling window and a later reference request so a cancelled timer never races Cancel.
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
    wait_for_signing_event_all(
        &mut rx,
        2,
        "second Request",
        |_, ev| matches!(ev, SigningEvent::Request { event_id, .. } if *event_id == second_req_id),
    )
    .await;

    let second_offer = run.participants[0]
        .coordinator
        .offer_to_sign(
            RemoteSignSessionId::new([0x24; 32]),
            access_structure_ref,
            second_task,
            dev0,
        )
        .unwrap();
    let second_offer_id = peers[0]
        .handle
        .send_sign_offer(
            &peers[0].keys,
            second_req_id,
            vec![second_offer.participant_binonces],
        )
        .await
        .unwrap();

    let mut second_offer_seen = BTreeSet::new();
    let mut second_pending_seen = BTreeSet::new();
    let deadline = tokio::time::Instant::now() + SETTLING_WINDOW + EVENT_TIMEOUT;
    while second_offer_seen.len() < 2 || second_pending_seen.len() < 2 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for second request RoundPending")
            .expect("channel event stream closed");
        match event {
            ChannelEvent::Signing { event, pending } => {
                assert!(!pending, "dispatched signing events are never pending");
                match event {
                    SigningEvent::Offer { event_id, .. } if event_id == second_offer_id => {
                        assert!(
                            second_offer_seen.insert(idx),
                            "peer {idx} emitted duplicate second Offer"
                        );
                    }
                    SigningEvent::RoundPending {
                        request_id: rid, ..
                    } if rid == second_req_id => {
                        assert!(
                            second_offer_seen.contains(&idx),
                            "peer {idx} emitted RoundPending before second Offer"
                        );
                        assert!(
                            second_pending_seen.insert(idx),
                            "peer {idx} emitted duplicate second RoundPending"
                        );
                    }
                    SigningEvent::RoundPending {
                        request_id: rid, ..
                    } if rid == request_id => {
                        panic!("cancelled first request emitted RoundPending on peer {idx}");
                    }
                    SigningEvent::RoundConfirmed {
                        request_id: rid, ..
                    } if rid == request_id => {
                        panic!("cancelled first request emitted RoundConfirmed on peer {idx}");
                    }
                    other => {
                        panic!(
                            "unexpected SigningEvent on peer {idx} after requester Cancel: {other:?}"
                        )
                    }
                }
            }
            ChannelEvent::Error { reason, .. } => {
                panic!("unexpected ChannelEvent::Error on peer {idx}: {reason}");
            }
            _ => {}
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
    let handle_b = ChannelClient::new(key_context_b.clone(), Some(init_b))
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

    let channel_keys_a =
        ChannelKeys::from_access_structure_id(&key_context_a.access_structure_id());
    let channel_keys_b =
        ChannelKeys::from_access_structure_id(&key_context_b.access_structure_id());
    let raw_sender = connect_client(&relay_url).await;

    // A request published on wallet B and an outer event on wallet A's h-tag encrypted under
    // wallet B's key must never reach wallet A. Follow both with a relay-delivered wallet A chat
    // barrier from raw_sender so wallet A's subscription drains both events before moving on.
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

    let wrong_key_inner = EventBuilder::new(Kind::ChannelMessage, "wrong-key-payload")
        .build(keys_a1.public_key())
        .sign_with_keys(&keys_a1)
        .unwrap();
    let wrong_key_outer = wrap_inner_event_with_h_tag(
        &channel_keys_b,
        &channel_keys_a.channel_id_hex(),
        &wrong_key_inner,
    );
    raw_sender.send_event(&wrong_key_outer).await.unwrap();

    let barrier_inner = EventBuilder::new(Kind::ChannelMessage, "wallet-a-isolation-barrier")
        .build(keys_a1.public_key())
        .sign_with_keys(&keys_a1)
        .unwrap();
    let barrier_id = EventId::from(barrier_inner.id);
    raw_sender
        .send_event(&wrap_inner_event(&channel_keys_a, &barrier_inner))
        .await
        .unwrap();

    let mut saw_b_request = false;
    let mut saw_a_barrier = false;
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !(saw_b_request && saw_a_barrier) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for wallet B request and wallet A isolation barrier")
            .expect("channel event stream closed");
        match (idx, event) {
            (
                1,
                ChannelEvent::Signing {
                    event: SigningEvent::Request { event_id, .. },
                    ..
                },
            ) if event_id == b_request_id => {
                saw_b_request = true;
            }
            (
                0,
                ChannelEvent::ChatMessage {
                    message_id,
                    content,
                    ..
                },
            ) if message_id == barrier_id => {
                assert_eq!(content, "wallet-a-isolation-barrier");
                saw_a_barrier = true;
            }
            (0, ChannelEvent::Signing { event, .. }) => {
                panic!(
                    "wallet A received unexpected signing event during isolation check: {event:?}"
                );
            }
            (0, ChannelEvent::Error { reason, .. }) => {
                panic!("wallet A emitted unexpected error during isolation check: {reason}");
            }
            (0, ChannelEvent::ChatMessage { content, .. }) => {
                panic!("wallet A decrypted unexpected chat during isolation check: {content}");
            }
            _ => {}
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
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for wrong-purpose rejection")
            .expect("channel event stream closed");
        if idx == 0 {
            match event {
                ChannelEvent::Signing { event, .. } => match event {
                    SigningEvent::Rejected {
                        event_id, reason, ..
                    } => {
                        assert_eq!(event_id, wrong_purpose_id);
                        assert!(reason.contains("sign task doesn't fit this key"));
                        break;
                    }
                    other => {
                        panic!("wallet A received unexpected signing event before wrong-purpose rejection: {other:?}");
                    }
                },
                ChannelEvent::Error { reason, .. } => {
                    panic!(
                        "wallet A emitted unexpected error before wrong-purpose rejection: {reason}"
                    );
                }
                _ => {}
            }
        }
    }

    // Inject malformed bincode payloads and missing e-tag signing variants onto wallet A's channel.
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
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while seen_errors.len() < expected_error_ids.len() {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for ChannelEvent::Error")
            .expect("channel event stream closed");
        if idx == 0 {
            match event {
                ChannelEvent::Error {
                    event_id, reason, ..
                } => {
                    assert!(
                        expected_error_ids.contains(&event_id),
                        "wallet A emitted unexpected ChannelEvent::Error: {event_id} ({reason})"
                    );
                    seen_errors.insert(event_id, reason);
                }
                ChannelEvent::Signing { event, .. } => {
                    panic!("wallet A received unexpected signing event while checking malformed inputs: {event:?}");
                }
                _ => {}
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
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !(saw_req && saw_offer) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for valid Request and Offer")
            .expect("channel event stream closed");
        if idx == 0 {
            match event {
                ChannelEvent::Signing { event, .. } => match event {
                    SigningEvent::Request { event_id, .. } if event_id == req_id => saw_req = true,
                    SigningEvent::Offer { event_id, .. } if event_id == offer_id => {
                        saw_offer = true;
                    }
                    other => {
                        panic!("wallet A received unexpected signing event while waiting for Request and Offer: {other:?}");
                    }
                },
                ChannelEvent::Error { reason, .. } => {
                    panic!(
                        "wallet A emitted unexpected error while waiting for Request and Offer: {reason}"
                    );
                }
                _ => {}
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
            .filter_map(|outer| try_decrypt_outer_event(outer, &channel_keys_a))
            .find(|inner| EventId::from(inner.id) == target_id)
            .expect("inner event must exist on MockRelay");
        raw_sender
            .send_event(&wrap_inner_event(&channel_keys_a, &inner))
            .await
            .unwrap();
    }

    // Send a wallet A chat barrier through raw_sender and wait for it before sending the colliding
    // Offer so wallet A processes both queued replays instead of breaking early on a biased command.
    let replay_barrier_inner = EventBuilder::new(Kind::ChannelMessage, "wallet-a-replay-barrier")
        .build(keys_a1.public_key())
        .sign_with_keys(&keys_a1)
        .unwrap();
    let replay_barrier_id = EventId::from(replay_barrier_inner.id);
    raw_sender
        .send_event(&wrap_inner_event(&channel_keys_a, &replay_barrier_inner))
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for wallet A replay barrier")
            .expect("channel event stream closed");
        if idx != 0 {
            continue;
        }
        match event {
            ChannelEvent::ChatMessage {
                message_id,
                content,
                ..
            } if message_id == replay_barrier_id => {
                assert_eq!(content, "wallet-a-replay-barrier");
                break;
            }
            ChannelEvent::ChatMessage { content, .. } => {
                panic!("wallet A decrypted unexpected chat during replay check: {content}");
            }
            ChannelEvent::Error { reason, .. } => {
                panic!("wallet A emitted unexpected error during replay check: {reason}");
            }
            ChannelEvent::Signing { event, .. } => match event {
                SigningEvent::Request { event_id, .. } if event_id == b_request_id => {
                    panic!("wallet B request leaked into wallet A");
                }
                SigningEvent::Request { event_id, .. } if event_id == req_id => {
                    panic!("replayed Request bypassed inner-event deduplication");
                }
                SigningEvent::Offer { event_id, .. } if event_id == offer_id => {
                    panic!("replayed Offer bypassed inner-event deduplication");
                }
                SigningEvent::RoundPending {
                    request_id: rid, ..
                } if rid == req_id => {}
                other => {
                    panic!(
                        "wallet A received unexpected signing event during replay check: {other:?}"
                    );
                }
            },
            _ => {}
        }
    }

    // Peer 1 now sends a distinct Offer claiming Peer 0's already-offered share index 1.
    let colliding_offer_id = handle_a
        .send_sign_offer(&keys_a1, req_id, vec![offer_a0.participant_binonces])
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for colliding-share rejection")
            .expect("channel event stream closed");
        if idx != 0 {
            continue;
        }
        match event {
            ChannelEvent::Signing { event, .. } => match event {
                SigningEvent::Request { event_id, .. } if event_id == b_request_id => {
                    panic!("wallet B request leaked into wallet A");
                }
                SigningEvent::Request { event_id, .. } if event_id == req_id => {
                    panic!("replayed Request bypassed inner-event deduplication");
                }
                SigningEvent::Offer { event_id, .. } if event_id == offer_id => {
                    panic!("replayed Offer bypassed inner-event deduplication");
                }
                SigningEvent::RoundPending {
                    request_id: rid, ..
                } if rid == req_id => {}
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
                other => {
                    panic!(
                        "wallet A received unexpected signing event during colliding-offer check: {other:?}"
                    );
                }
            },
            ChannelEvent::Error { reason, .. } => {
                panic!("wallet A emitted unexpected error during colliding-offer check: {reason}");
            }
            _ => {}
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
struct ObservedTxRecord {
    txid: String,
    kind: ObservationKind,
    timestamp: u64,
    address_reveal_event: Option<EventId>,
    signing_start_event: Option<EventId>,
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

async fn send_and_await_receive_address(
    peers: &[SigningPeer],
    rx: &mut mpsc::UnboundedReceiver<(usize, ChannelEvent)>,
    derivation_index: u32,
    memo: &str,
    observations_for_peer1: &mut Vec<ObservedTxRecord>,
) -> EventId {
    let announce_id = peers[0]
        .handle
        .send_receive_address(&peers[0].keys, derivation_index, memo.to_string())
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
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
                    derivation_index: got_idx,
                    memo: got_memo,
                    ..
                },
            ) if message_id == announce_id => {
                assert!(pending);
                assert_eq!(got_idx, derivation_index);
                assert_eq!(got_memo, memo);
                sender_pending = true;
            }
            (0, ChannelEvent::MessageSent { message_id }) if message_id == announce_id => {
                sender_sent = true;
            }
            (
                1,
                ChannelEvent::ReceiveAddress {
                    message_id,
                    pending,
                    derivation_index: got_idx,
                    memo: got_memo,
                    ..
                },
            ) if message_id == announce_id => {
                assert!(!pending);
                assert_eq!(got_idx, derivation_index);
                assert_eq!(got_memo, memo);
                peer_received = true;
            }
            (
                1,
                ChannelEvent::TxObservation {
                    txid,
                    kind,
                    timestamp,
                    address_reveal_event,
                    signing_start_event,
                },
            ) => {
                observations_for_peer1.push(ObservedTxRecord {
                    txid,
                    kind,
                    timestamp,
                    address_reveal_event,
                    signing_start_event,
                });
            }
            _ => {}
        }
    }
    announce_id
}

async fn drain_peer1_tx_observations(
    peer1: &SigningPeer,
    rx: &mut mpsc::UnboundedReceiver<(usize, ChannelEvent)>,
    observations: &mut Vec<ObservedTxRecord>,
) {
    // Queue a local chat command on the same cmd_tx FIFO so every preceding NotifyTxObserved
    // command has already emitted its TxObservation events before this barrier arrives.
    let barrier_id = peer1
        .handle
        .send_message("tx-observation-barrier".into(), None, &peer1.keys)
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for tx observation barrier")
            .expect("channel event stream closed");
        if idx != 1 {
            continue;
        }
        match event {
            ChannelEvent::TxObservation {
                txid,
                kind,
                timestamp,
                address_reveal_event,
                signing_start_event,
            } => {
                observations.push(ObservedTxRecord {
                    txid,
                    kind,
                    timestamp,
                    address_reveal_event,
                    signing_start_event,
                });
            }
            ChannelEvent::ChatMessage { message_id, .. } if message_id == barrier_id => {
                break;
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn receive_address_correlates_incoming_tx_deduplicates_notifies_and_clamps_confirmed_time() {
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
    let mut observations = Vec::new();

    // Peer 0 shares external derivation index 4 with a memo, emitting pending locally and non-pending to Peer 1.
    let announce_four_id =
        send_and_await_receive_address(&peers, &mut rx, 4, "invoice-four", &mut observations).await;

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

    drain_peer1_tx_observations(&peers[1], &mut rx, &mut observations).await;

    assert_eq!(
        observations,
        vec![
            ObservedTxRecord {
                txid: incoming_txid.clone(),
                kind: ObservationKind::Mempool,
                timestamp: 2_000,
                address_reveal_event: Some(announce_four_id),
                signing_start_event: None,
            },
            ObservedTxRecord {
                txid: incoming_txid,
                kind: ObservationKind::Confirmed,
                timestamp: 2_001,
                address_reveal_event: Some(announce_four_id),
                signing_start_event: None,
            },
        ]
    );
}

#[tokio::test]
async fn tx_observation_excludes_change_outputs_and_never_back_patches_late_announcements() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let (run, key_context, init_data, _ar) = build_wallet_fixture(
        &[1, 1],
        2,
        KeyPurpose::Bitcoin(bitcoin::Network::Bitcoin),
        706,
    );

    let (peers, mut rx) = spawn_signing_peers(
        &run,
        &relay_url,
        &key_context,
        &init_data,
        Duration::from_secs(4),
    )
    .await;
    let mut observations = Vec::new();

    // Announce external index 4 so a matching internal change index would correlate if keychain filtering failed.
    let _announce_four_id =
        send_and_await_receive_address(&peers, &mut rx, 4, "external-four", &mut observations)
            .await;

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

    drain_peer1_tx_observations(&peers[1], &mut rx, &mut observations).await;

    let _announce_nine_id =
        send_and_await_receive_address(&peers, &mut rx, 9, "late-announcement", &mut observations)
            .await;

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

    drain_peer1_tx_observations(&peers[1], &mut rx, &mut observations).await;

    assert_eq!(
        observations,
        vec![
            ObservedTxRecord {
                txid: change_txid,
                kind: ObservationKind::Mempool,
                timestamp: 3_000,
                address_reveal_event: None,
                signing_start_event: None,
            },
            ObservedTxRecord {
                txid: unannounced_txid.clone(),
                kind: ObservationKind::Mempool,
                timestamp: 4_000,
                address_reveal_event: None,
                signing_start_event: None,
            },
            ObservedTxRecord {
                txid: unannounced_txid,
                kind: ObservationKind::Confirmed,
                timestamp: 4_100,
                address_reveal_event: None,
                signing_start_event: None,
            },
        ]
    );
}

#[tokio::test]
async fn bitcoin_sign_request_correlates_observed_outgoing_transaction() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let (run, key_context, init_data, _ar) = build_wallet_fixture(
        &[1, 1],
        2,
        KeyPurpose::Bitcoin(bitcoin::Network::Bitcoin),
        707,
    );

    let (peers, mut rx) = spawn_signing_peers(
        &run,
        &relay_url,
        &key_context,
        &init_data,
        Duration::from_secs(4),
    )
    .await;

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
    wait_for_signing_event_all(
        &mut rx,
        2,
        "BitcoinTransaction Request",
        |_, ev| matches!(ev, SigningEvent::Request { event_id, .. } if *event_id == sign_request_id),
    )
    .await;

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

    let mut observations = Vec::new();
    drain_peer1_tx_observations(&peers[1], &mut rx, &mut observations).await;

    assert_eq!(
        observations,
        vec![ObservedTxRecord {
            txid: outgoing_txid,
            kind: ObservationKind::Mempool,
            timestamp: 5_000,
            address_reveal_event: None,
            signing_start_event: Some(sign_request_id),
        }]
    );
}

#[tokio::test]
async fn member_keeps_saved_owners_when_a_forged_creation_event_arrives() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let (_run, key_context, init_data, _asref) =
        build_wallet_fixture(&[1, 1], 2, KeyPurpose::Test, 71);
    let channel_keys = ChannelKeys::from_access_structure_id(&key_context.access_structure_id());

    // Mallory's creation event is a minute older and gives the second member's share to
    // Mallory.
    let mallory = Keys::generate();
    let mallory_pk: PublicKey = mallory.public_key().into();
    let mut forged = init_data.clone();
    forged.participants[1].pubkey = mallory_pk;
    let forged_inner = forged.to_channel_creation_event().unwrap();
    let inner_json = serde_json::to_string(&forged_inner).unwrap();
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let encrypted = v2::encrypt_to_bytes(&conversation_key, inner_json.as_bytes()).unwrap();
    let forged_outer = EventBuilder::new(Kind::Custom(4), BASE64.encode(encrypted))
        .custom_created_at(Timestamp::from_secs(Timestamp::now().as_secs() - 60))
        .tag(Tag::custom(
            TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
            vec![channel_keys.channel_id_hex()],
        ))
        .sign_with_keys(&Keys::generate())
        .unwrap();
    let attacker = connect_client(&relay_url).await;
    assert!(!attacker
        .send_event(&forged_outer)
        .await
        .unwrap()
        .success
        .is_empty());

    // The member saved the real owners from its keygen, and the creator publishes the real
    // creation event.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let _member = ChannelClient::new(key_context.clone(), None)
        .with_share_owners(init_data.participants.clone())
        .run(
            connect_client(&relay_url).await,
            IndexedChannelSink {
                index: 1,
                tx: tx.clone(),
            },
            imported_identity(&Keys::generate()),
        )
        .await
        .unwrap();
    let _creator = ChannelClient::new(key_context, Some(init_data.clone()))
        .run(
            connect_client(&relay_url).await,
            IndexedChannelSink { index: 0, tx },
            imported_identity(&Keys::generate()),
        )
        .await
        .unwrap();

    let real_owner = init_data.participants[1].pubkey;
    let participants = tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            if let Some((1, ChannelEvent::ChannelState { participants, .. })) = rx.recv().await {
                break participants;
            }
        }
    })
    .await
    .expect("the member saw the real creation event");
    assert!(participants.iter().any(|p| p.pubkey == real_owner));
    assert!(participants.iter().all(|p| p.pubkey != mallory_pk));
}
