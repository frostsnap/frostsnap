//! Live integration test: coordinators run a threshold signing round over a
//! nostr MockRelay using the flat-CRDT + settling-timer protocol. Keygen +
//! nonce replenishment happen in-memory via `Run`; only the signing exchange
//! (Request → flat Offers → TimerExpired → RoundConfirmed → Partials)
//! travels through nostr. After the partials land we combine them off-band
//! and verify the final Schnorr signature.

use frostsnap_coordinator::Sink;
use frostsnap_core::coordinator::signing::{
    ParticipantSignatureShares, RemoteSignRandomness, RemoteSignSessionId,
};
use frostsnap_core::coordinator::{
    remote_signing, CoordinatorToUserKeyGenMessage, CoordinatorToUserMessage,
    CoordinatorToUserSigningMessage,
};
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::schnorr_fun::Schnorr;
use frostsnap_core::test::{Env, Run, TEST_ENCRYPTION_KEY};
use frostsnap_core::{SignSessionId, WireSignTask};
use frostsnap_nostr::channel::{ChannelInitData, ChannelKeys, ChannelSecret};
use frostsnap_nostr::channel_runner::{
    ChannelMessageDraft, ChannelRunner, ChannelRunnerEvent, ChannelRunnerHandle,
};
use frostsnap_nostr::signing::{
    ChannelClient, ChannelEvent, ChannelParticipant, ConfirmedSubsetEntry, SigningEvent,
};
use frostsnap_nostr::EventId;
use frostsnap_nostr::{NostrIdentity, Nsec, ToBech32};
use nostr_relay_builder::prelude::*;
use nostr_sdk::prelude::{MemoryDatabase, MemoryDatabaseOptions};
use nostr_sdk::{
    Alphabet, Client, Event, EventBuilder, Filter, Keys, Kind, SingleLetterTag, Timestamp,
};
use rand_chacha::{rand_core::SeedableRng, ChaCha20Rng};
use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;
use tokio::sync::mpsc;

const TEST_SETTLING_WINDOW: Duration = Duration::from_millis(400);

#[derive(Clone)]
struct TaggedSink {
    index: usize,
    tx: mpsc::Sender<(usize, ChannelEvent)>,
}

impl Sink<ChannelEvent> for TaggedSink {
    fn send(&self, event: ChannelEvent) {
        let _ = self.tx.try_send((self.index, event));
    }
}

#[derive(Default)]
struct SigningEnv {
    shares: BTreeMap<(usize, SignSessionId), Vec<ParticipantSignatureShares>>,
}

impl Env for SigningEnv {
    fn user_react_to_coordinator(
        &mut self,
        run: &mut Run,
        ci: usize,
        message: CoordinatorToUserMessage,
        rng: &mut impl rand_chacha::rand_core::RngCore,
    ) {
        match message {
            CoordinatorToUserMessage::KeyGen {
                keygen_id,
                inner:
                    CoordinatorToUserKeyGenMessage::KeyGenAck {
                        all_acks_received: true,
                        ..
                    },
            } => {
                let sends = run.participants[ci]
                    .coordinator
                    .finalize_keygen(keygen_id, TEST_ENCRYPTION_KEY, rng)
                    .unwrap();
                run.extend_from_coordinator(ci, sends);
            }
            CoordinatorToUserMessage::Signing(CoordinatorToUserSigningMessage::GotShare {
                session_id,
                shares,
                ..
            }) => {
                self.shares
                    .entry((ci, session_id))
                    .or_default()
                    .push(shares);
            }
            _ => {}
        }
    }
}

struct NostrSide {
    keys: Keys,
    handle: frostsnap_nostr::ChannelHandle,
}

#[tokio::test]
async fn two_coordinators_sign_over_nostr() {
    run_signing_test(&[1, 1], 2, 42).await;
}

#[tokio::test]
async fn three_coordinators_threshold_two_sign_over_nostr() {
    run_signing_test(&[1, 1, 1], 2, 1234).await;
}

#[tokio::test]
async fn round_stays_pending_with_insufficient_offers() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::seed_from_u64(9);
    let mut env = SigningEnv::default();
    let mut run = Run::start_after_remote_keygen(
        &[1, 1],
        2,
        "abort key",
        KeyPurpose::Test,
        &mut env,
        &mut rng,
    );
    run.replenish_all_nonces(2, &mut env, &mut rng);

    let (key_context, init_data, _key_data) = extract_key_artifacts(&run);
    let (relay_url, _relay) = start_relay().await;
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, ChannelEvent)>(512);
    let sides = spawn_sides(&run, 2, &relay_url, &key_context, &init_data, event_tx).await;
    settle_subscriptions().await;

    let sign_task = WireSignTask::Test {
        message: "aborted sign".into(),
    };
    let request_id = sides[0]
        .handle
        .send_sign_request(&sides[0].keys, sign_task.clone(), "please".into())
        .await
        .unwrap();
    wait_for_request(&mut event_rx, 2, request_id).await;

    // Only one side offers — short of the threshold.
    let ar = extract_ar(&run);
    let device_id = *run.participants[0].devices.keys().next().unwrap();
    let offer = run.participants[0]
        .coordinator
        .offer_to_sign(
            RemoteSignSessionId::new([0u8; 32]),
            ar,
            sign_task.clone(),
            device_id,
        )
        .unwrap();
    sides[0]
        .handle
        .send_sign_offer(&sides[0].keys, request_id, vec![offer.participant_binonces])
        .await
        .unwrap();

    let pendings = wait_for_round_pending(&mut event_rx, 2, request_id).await;
    for pending in &pendings {
        assert_eq!(pending.observed.len(), 1);
        assert_eq!(pending.threshold, 2);
    }
}

#[tokio::test]
async fn only_participants_request_and_offer_their_own_shares() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::seed_from_u64(11);
    let mut env = SigningEnv::default();
    let mut run = Run::start_after_remote_keygen(
        &[1, 1],
        2,
        "outsider key",
        KeyPurpose::Test,
        &mut env,
        &mut rng,
    );
    run.replenish_all_nonces(2, &mut env, &mut rng);

    let (key_context, init_data, _key_data) = extract_key_artifacts(&run);
    let (relay_url, _relay) = start_relay().await;
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, ChannelEvent)>(512);

    // Can derive the channel key, as any past member or device holder can, but isn't a participant.
    let outsider_keys = Keys::generate();
    let outsider_client = Client::builder().build();
    outsider_client.add_relay(&relay_url).await.unwrap();
    outsider_client.connect().await;
    let outsider = ChannelClient::new(
        key_context.clone(),
        init_data
            .participants
            .iter()
            .map(ChannelParticipant::from)
            .collect(),
        None,
    )
    .with_settling_window(TEST_SETTLING_WINDOW)
    .run(
        outsider_client,
        TaggedSink {
            index: 2,
            tx: event_tx.clone(),
        },
        identity_from_keys(&outsider_keys, "outsider"),
    )
    .await
    .unwrap();
    let sides = spawn_sides(&run, 2, &relay_url, &key_context, &init_data, event_tx).await;
    settle_subscriptions().await;

    let sign_task = WireSignTask::Test {
        message: "outsider sign".into(),
    };
    let request_id = sides[0]
        .handle
        .send_sign_request(&sides[0].keys, sign_task.clone(), "please".into())
        .await
        .unwrap();
    wait_for_request(&mut event_rx, 2, request_id).await;
    let outsider_request = outsider
        .send_sign_request(&outsider_keys, sign_task.clone(), "trust me".into())
        .await
        .unwrap();

    let device_id = *run.participants[0].devices.keys().next().unwrap();
    let ar = extract_ar(&run);
    let offer = run.participants[0]
        .coordinator
        .offer_to_sign(
            RemoteSignSessionId::new([0u8; 32]),
            ar,
            sign_task.clone(),
            device_id,
        )
        .unwrap();
    let outsider_offer = outsider
        .send_sign_offer(
            &outsider_keys,
            request_id,
            vec![offer.participant_binonces.clone()],
        )
        .await
        .unwrap();
    let wrong_share_offer = sides[1]
        .handle
        .send_sign_offer(&sides[1].keys, request_id, vec![offer.participant_binonces])
        .await
        .unwrap();

    let forged = [outsider_request, outsider_offer, wrong_share_offer];
    let mut rejected: BTreeSet<(usize, EventId)> = BTreeSet::new();
    while rejected.len() < 2 * forged.len() {
        let (i, event) = tokio::time::timeout(Duration::from_secs(10), event_rx.recv())
            .await
            .expect("timeout waiting for the forged events to be rejected")
            .expect("event channel closed");
        if i == 2 {
            continue;
        }
        match event {
            ChannelEvent::Error { event_id, .. } if forged.contains(&event_id) => {
                rejected.insert((i, event_id));
            }
            ChannelEvent::Signing {
                event: SigningEvent::Request { event_id, .. } | SigningEvent::Offer { event_id, .. },
                ..
            } => assert!(
                !forged.contains(&event_id),
                "participant {i} accepted forged event {event_id:?}"
            ),
            _ => {}
        }
    }
}

#[tokio::test]
async fn deterministic_subset_regardless_of_send_order() {
    // 3 participants, threshold 2. Offers published in various orders; every
    // participant's RoundConfirmed must carry the same subset + session_id.
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::seed_from_u64(99);
    let mut env = SigningEnv::default();
    let mut run = Run::start_after_remote_keygen(
        &[1, 1, 1],
        2,
        "det key",
        KeyPurpose::Test,
        &mut env,
        &mut rng,
    );
    run.replenish_all_nonces(2, &mut env, &mut rng);

    let (key_context, init_data, _key_data) = extract_key_artifacts(&run);
    let (relay_url, _relay) = start_relay().await;
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, ChannelEvent)>(512);
    let sides = spawn_sides(&run, 3, &relay_url, &key_context, &init_data, event_tx).await;
    settle_subscriptions().await;

    let sign_task = WireSignTask::Test {
        message: "det sign".into(),
    };
    let request_id = sides[0]
        .handle
        .send_sign_request(&sides[0].keys, sign_task.clone(), "please".into())
        .await
        .unwrap();
    wait_for_request(&mut event_rx, 3, request_id).await;

    let nonce_reservation_id = RemoteSignSessionId::new([7u8; 32]);
    let ar = extract_ar(&run);

    // Publish offers in reverse-participant order (2, 1, 0). The selector
    // sorts by (timestamp, event_id), so the final subset is independent of
    // publish order.
    for i in [2usize, 1, 0] {
        let device_id = *run.participants[i].devices.keys().next().unwrap();
        let offer = run.participants[i]
            .coordinator
            .offer_to_sign(nonce_reservation_id, ar, sign_task.clone(), device_id)
            .unwrap();
        sides[i]
            .handle
            .send_sign_offer(&sides[i].keys, request_id, vec![offer.participant_binonces])
            .await
            .unwrap();
        // Tiny stagger so event timestamps can differ in the second resolution.
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let confirmations = wait_for_round_confirmed(&mut event_rx, 3, request_id).await;
    let first_session_id = confirmations[0].session_id;
    let first_subset_ids: Vec<EventId> =
        confirmations[0].subset.iter().map(|e| e.event_id).collect();
    for c in &confirmations[1..] {
        assert_eq!(c.session_id, first_session_id, "session_id disagreement");
        let subset_ids: Vec<EventId> = c.subset.iter().map(|e| e.event_id).collect();
        assert_eq!(subset_ids, first_subset_ids, "subset disagreement");
    }
    assert_eq!(first_subset_ids.len(), 2);

    // Deterministic order property: the selector sorts ascending by
    // (timestamp, event_id), so each subsequent entry should compare ≥ the
    // previous one.
    for pair in confirmations[0].subset.windows(2) {
        assert!(
            (pair[0].timestamp, pair[0].event_id) <= (pair[1].timestamp, pair[1].event_id),
            "subset not in deterministic order",
        );
    }
}

/// The app's database stores every channel event, so reopening a busy
/// channel replays more events than the runner's event queue holds.
#[tokio::test(flavor = "multi_thread")]
async fn startup_replay_of_many_cached_events_does_not_hang() {
    const N_MSGS: usize = 70;
    // MockRelay's rate limit would reject this many notes.
    let relay = LocalRelay::new(RelayBuilder::default().rate_limit(RateLimit {
        max_reqs: 500,
        notes_per_minute: 100_000,
    }));
    relay.run().await.unwrap();
    let url = relay.url().await;
    let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([7u8; 16]));

    let publisher = Client::builder().build();
    publisher.add_relay(&url).await.unwrap();
    publisher.connect().await;
    let (handle, mut rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(identity_from_keys(&Keys::generate(), "publisher"))
        .unwrap()
        .run(publisher)
        .await
        .unwrap();
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    for i in 0..N_MSGS {
        let outcome = handle
            .publish_signed(ChannelMessageDraft::text(format!("m{i}"), vec![]))
            .await
            .unwrap();
        assert!(outcome.any_relay_success(), "{:?}", outcome.relay_failed);
    }

    let reader = Client::builder()
        .database(MemoryDatabase::with_opts(MemoryDatabaseOptions {
            events: true,
            max_events: None,
        }))
        .build();
    reader.add_relay(&url).await.unwrap();
    reader.connect().await;
    // Fill the local database the way an earlier session would have.
    let filter = Filter::new()
        .custom_tag(
            SingleLetterTag::lowercase(Alphabet::H),
            channel_keys.channel_id_hex(),
        )
        .kind(Kind::Custom(4));
    reader
        .fetch_events(filter.clone(), Duration::from_secs(5))
        .await
        .unwrap();
    assert!(reader.database().query(filter).await.unwrap().len() >= N_MSGS);

    let (_handle, mut rx) = tokio::time::timeout(
        Duration::from_secs(10),
        ChannelRunner::new(channel_keys)
            .with_identity(identity_from_keys(&Keys::generate(), "reader"))
            .unwrap()
            .run(reader),
    )
    .await
    .expect("run() hung replaying cached events")
    .unwrap();
    let mut chats = BTreeSet::new();
    while chats.len() < N_MSGS {
        let event = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timeout waiting for replayed chat")
            .expect("event channel closed");
        if let ChannelRunnerEvent::ChatMessage { message_id, .. } = event {
            chats.insert(message_id);
        }
    }
}

/// A sign request's dispatch waits for the channel task to apply it,
/// while the same task may be publishing a chat through the runner.
#[tokio::test(flavor = "multi_thread")]
async fn chat_during_sign_request_does_not_deadlock() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::seed_from_u64(5);
    let mut env = SigningEnv::default();
    let run = Run::start_after_remote_keygen(
        &[1, 1],
        2,
        "chat key",
        KeyPurpose::Test,
        &mut env,
        &mut rng,
    );
    let (key_context, init_data, _key_data) = extract_key_artifacts(&run);
    let (relay_url, _relay) = start_relay().await;
    let (event_tx, _event_rx) = mpsc::channel::<(usize, ChannelEvent)>(512);
    let sides = spawn_sides(&run, 1, &relay_url, &key_context, &init_data, event_tx).await;
    settle_subscriptions().await;
    let side = &sides[0];

    for trial in 0..10 {
        let handle = side.handle.clone();
        let keys = side.keys.clone();
        let request = tokio::spawn(async move {
            let sign_task = WireSignTask::Test {
                message: format!("trial {trial}"),
            };
            handle
                .send_sign_request(&keys, sign_task, "please".into())
                .await
        });
        side.handle
            .send_message(format!("chat {trial}"), None, &side.keys)
            .await
            .unwrap();
        tokio::time::timeout(Duration::from_secs(15), request)
            .await
            .unwrap_or_else(|_| panic!("sign request {trial} deadlocked behind a chat"))
            .unwrap()
            .unwrap();
    }
}

/// The signing channel's creation event is signed by a throwaway key, so
/// its author is nobody in the channel.
#[tokio::test]
async fn signing_channel_creation_author_is_not_a_member() {
    let mut rng = ChaCha20Rng::seed_from_u64(6);
    let mut env = SigningEnv::default();
    let run = Run::start_after_remote_keygen(
        &[1, 1],
        2,
        "member key",
        KeyPurpose::Test,
        &mut env,
        &mut rng,
    );
    let (key_context, init_data, _key_data) = extract_key_artifacts(&run);
    let (relay_url, _relay) = start_relay().await;
    let (event_tx, _event_rx) = mpsc::channel::<(usize, ChannelEvent)>(512);
    let sides = spawn_sides(&run, 2, &relay_url, &key_context, &init_data, event_tx).await;

    for side in &sides {
        let runner = &side.handle.runner_handle;
        let creation = wait_for_creation_event(runner, |_| true).await;
        let members: Vec<_> = runner.group_members().iter().map(|m| m.pubkey).collect();
        assert!(!members.contains(&creation.pubkey.into()));
    }
}

/// Anyone holding the channel secret can post a creation event, so peers
/// must skip ones for another access structure and pick the same one of
/// the rest regardless of arrival order.
#[tokio::test]
async fn signing_channel_agrees_on_earliest_matching_creation_event() {
    let mut rng = ChaCha20Rng::seed_from_u64(8);
    let mut env = SigningEnv::default();
    let run = Run::start_after_remote_keygen(
        &[1, 1],
        2,
        "creation key",
        KeyPurpose::Test,
        &mut env,
        &mut rng,
    );
    let (key_context, init_data, _key_data) = extract_key_artifacts(&run);
    let (relay_url, _relay) = start_relay().await;

    let client = Client::builder().build();
    client.add_relay(&relay_url).await.unwrap();
    client.connect().await;
    let (forger, mut rx) = ChannelRunner::new(ChannelKeys::from_access_structure_id(
        &key_context.access_structure_id(),
    ))
    .with_ephemeral_signing_keys(Keys::generate())
    .run(client)
    .await
    .unwrap();
    tokio::spawn(async move { while rx.recv().await.is_some() {} });
    let throwaway = Keys::generate();
    let creation_at = |content: String, created_at: u64| {
        EventBuilder::new(Kind::ChannelCreation, content)
            .custom_created_at(Timestamp::from_secs(created_at))
            .build(throwaway.public_key())
            .sign_with_keys(&throwaway)
            .unwrap()
    };

    // Oldest of all, but not init data for this access structure.
    forger
        .publish_prepared(creation_at("not init data".into(), 1_000))
        .await
        .unwrap();
    let (event_tx, _event_rx) = mpsc::channel::<(usize, ChannelEvent)>(512);
    let sides = spawn_sides(&run, 2, &relay_url, &key_context, &init_data, event_tx).await;
    // Both sides already hold side 0's creation event when this lands.
    for side in &sides {
        wait_for_creation_event(&side.handle.runner_handle, |_| true).await;
    }
    let init_content = init_data.to_channel_creation_event().unwrap().content;
    let earliest = creation_at(init_content, 2_000);
    forger.publish_prepared(earliest.clone()).await.unwrap();

    for side in &sides {
        wait_for_creation_event(&side.handle.runner_handle, |e| e.id == earliest.id).await;
    }
}

async fn run_signing_test(device_counts: &[usize], threshold: u16, seed: u64) {
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::seed_from_u64(seed);
    let mut env = SigningEnv::default();
    let mut run = Run::start_after_remote_keygen(
        device_counts,
        threshold,
        "nostr sign key",
        KeyPurpose::Test,
        &mut env,
        &mut rng,
    );
    run.replenish_all_nonces(2, &mut env, &mut rng);

    let n = run.participants.len();
    let t = threshold as usize;

    let (key_context, init_data, key_data) = extract_key_artifacts(&run);
    let access_structure_ref = extract_ar(&run);
    let (relay_url, _relay) = start_relay().await;
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, ChannelEvent)>(512);
    let sides = spawn_sides(&run, n, &relay_url, &key_context, &init_data, event_tx).await;
    settle_subscriptions().await;

    let sign_task = WireSignTask::Test {
        message: "nostr remote signing test".into(),
    };
    let request_id = sides[0]
        .handle
        .send_sign_request(&sides[0].keys, sign_task.clone(), "sign please".into())
        .await
        .unwrap();
    wait_for_request(&mut event_rx, n, request_id).await;

    // All `t` eligible participants publish offers — the settling window
    // accumulates them into a flat set under the Request. Publishes are
    // fast relative to the settling window, so sequential iteration
    // produces the same observable behaviour as concurrent publishing.
    let nonce_reservation_id = RemoteSignSessionId::new([0u8; 32]);
    let mut offered_pairs: Vec<(usize, _)> = Vec::with_capacity(t);
    for (i, participant) in run.participants.iter_mut().enumerate().take(t) {
        let device_id = *participant.devices.keys().next().unwrap();
        let offer = participant
            .coordinator
            .offer_to_sign(
                nonce_reservation_id,
                access_structure_ref,
                sign_task.clone(),
                device_id,
            )
            .unwrap();
        offered_pairs.push((i, offer.participant_binonces.clone()));
        sides[i]
            .handle
            .send_sign_offer(&sides[i].keys, request_id, vec![offer.participant_binonces])
            .await
            .unwrap();
    }

    // Wait for every participant's RoundConfirmed. The settling timer drives
    // the tree from collecting to confirmed once the stream goes quiet.
    let confirmations = wait_for_round_confirmed(&mut event_rx, n, request_id).await;
    let confirmed = &confirmations[0];
    for c in &confirmations[1..] {
        assert_eq!(c.session_id, confirmed.session_id);
    }
    let session_id = confirmed.session_id;
    let binonces_for_signing: Vec<_> = confirmed
        .subset
        .iter()
        .flat_map(|e| e.binonces.iter().cloned())
        .collect();
    let subset_authors: BTreeSet<_> = confirmed.subset.iter().map(|e| e.author).collect();
    assert_eq!(confirmed.subset.len(), t);

    // Each included participant signs with the confirmed binonce set.
    for (i, _) in &offered_pairs {
        assert!(
            subset_authors.contains(&frostsnap_nostr::PublicKey::from(
                sides[*i].keys.public_key()
            )),
            "coordinator {i} was expected to be included in the subset",
        );
        let device_id = *run.participants[*i].devices.keys().next().unwrap();
        let sign_req = run.participants[*i]
            .coordinator
            .sign_with_nonce_reservation(
                nonce_reservation_id,
                device_id,
                &binonces_for_signing,
                &confirmed.randomness,
                TEST_ENCRYPTION_KEY,
            )
            .unwrap();
        run.extend_from_coordinator(*i, sign_req);
    }
    run.run_until_finished(&mut env, &mut rng).unwrap();

    assert_eq!(
        env.shares.len(),
        t,
        "each signing coordinator should have emitted one GotShare"
    );

    let offer_subset_ids: Vec<EventId> = confirmed.subset.iter().map(|e| e.event_id).collect();
    let mut all_shares: Vec<ParticipantSignatureShares> = Vec::with_capacity(t);
    for (i, _) in &offered_pairs {
        let shares = env.shares[&(*i, session_id)][0].clone();
        sides[*i]
            .handle
            .send_sign_partial(
                &sides[*i].keys,
                request_id,
                offer_subset_ids.clone(),
                shares.clone(),
            )
            .await
            .unwrap();
        all_shares.push(shares);
    }
    wait_for_partials(&mut event_rx, n, t, request_id).await;

    let all_shares_refs: Vec<_> = all_shares.iter().collect();
    let signatures = remote_signing::combine_signatures(
        confirmed.sign_task.clone(),
        &key_context,
        &binonces_for_signing,
        &confirmed.randomness,
        &all_shares_refs,
    )
    .unwrap();

    let schnorr = Schnorr::<sha2::Sha256>::verify_only();
    let checked_task = confirmed
        .sign_task
        .clone()
        .check(key_data.complete_key.master_appkey, KeyPurpose::Test)
        .unwrap();
    let decoded: Vec<_> = signatures
        .iter()
        .map(|s| (*s).into_decoded().unwrap())
        .collect();
    assert!(
        checked_task.verify_final_signatures(&schnorr, &decoded),
        "combined signatures should verify",
    );
    tracing::info!("nostr remote signing completed successfully");
}

// ============================================================================
// Helpers
// ============================================================================

fn extract_key_artifacts(
    run: &Run,
) -> (
    frostsnap_core::coordinator::KeyContext,
    ChannelInitData,
    frostsnap_core::coordinator::CoordFrostKey,
) {
    let key_data = run.participants[0]
        .coordinator
        .iter_keys()
        .next()
        .expect("keygen produced a key")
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
        .expect("can decrypt rootkey with test encryption key");
    let participant_devices: Vec<_> = run
        .participants
        .iter()
        .map(|p| {
            let secret_bytes = p.keypair.secret_key().to_bytes();
            let keys = Keys::new(nostr_sdk::SecretKey::from_slice(&secret_bytes).unwrap());
            let pubkey: frostsnap_nostr::PublicKey = keys.public_key().into();
            let devices: Vec<_> = p.devices.keys().copied().collect();
            (pubkey, devices)
        })
        .collect();
    let devices_in_order: Vec<_> = run
        .participants
        .iter()
        .flat_map(|p| p.devices.keys().copied())
        .collect();
    let participants = frostsnap_nostr::channel::ParticipantShares::from_device_lists(
        &participant_devices,
        &devices_in_order,
    )
    .expect("all devices should be in devices_in_order");
    let init_data = ChannelInitData {
        key_name: key_data.key_name.clone(),
        purpose: KeyPurpose::Test,
        root_shared_key,
        participants,
    };
    let key_context = init_data.key_context();
    (key_context, init_data, key_data)
}

fn extract_ar(run: &Run) -> frostsnap_core::AccessStructureRef {
    run.participants[0]
        .coordinator
        .iter_keys()
        .next()
        .unwrap()
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref()
}

async fn start_relay() -> (String, MockRelay) {
    let relay = MockRelay::run().await.expect("failed to start relay");
    let url = relay.url().await;
    (url.to_string(), relay)
}

async fn settle_subscriptions() {
    tokio::time::sleep(Duration::from_millis(500)).await;
}

async fn spawn_sides(
    run: &Run,
    n: usize,
    relay_url: &str,
    key_context: &frostsnap_core::coordinator::KeyContext,
    init_data: &ChannelInitData,
    event_tx: mpsc::Sender<(usize, ChannelEvent)>,
) -> Vec<NostrSide> {
    let mut sides = Vec::with_capacity(n);
    for i in 0..n {
        let secret_bytes = run.participants[i].keypair.secret_key().to_bytes();
        let keys = Keys::new(nostr_sdk::SecretKey::from_slice(&secret_bytes).unwrap());
        let client = Client::builder().build();
        client.add_relay(relay_url).await.unwrap();
        client.connect().await;

        let init = if i == 0 {
            Some(init_data.clone())
        } else {
            None
        };
        let participants = init_data
            .participants
            .iter()
            .map(ChannelParticipant::from)
            .collect();
        let channel_client = ChannelClient::new(key_context.clone(), participants, init)
            .with_settling_window(TEST_SETTLING_WINDOW);
        let sink = TaggedSink {
            index: i,
            tx: event_tx.clone(),
        };
        let identity = identity_from_keys(&keys, &format!("signer-{i}"));
        let handle = channel_client.run(client, sink, identity).await.unwrap();
        sides.push(NostrSide { keys, handle });
    }
    drop(event_tx);
    sides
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

async fn wait_for_creation_event(
    runner: &ChannelRunnerHandle,
    accept: impl Fn(&Event) -> bool,
) -> Event {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(creation) = runner.creation_event().filter(|e| accept(e)) {
                return creation;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .expect("timeout waiting for creation event")
}

async fn wait_for_request(
    rx: &mut mpsc::Receiver<(usize, ChannelEvent)>,
    n: usize,
    request_id: EventId,
) {
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    while seen.len() < n {
        let (i, event) = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timeout waiting for Request")
            .expect("event channel closed");
        if let ChannelEvent::Signing {
            event: SigningEvent::Request { event_id, .. },
            ..
        } = event
        {
            if event_id == request_id {
                seen.insert(i);
            }
        }
    }
}

struct ConfirmedView {
    session_id: SignSessionId,
    subset: Vec<ConfirmedSubsetEntry>,
    sign_task: WireSignTask,
    randomness: RemoteSignRandomness,
}

async fn wait_for_round_confirmed(
    rx: &mut mpsc::Receiver<(usize, ChannelEvent)>,
    n: usize,
    request_id: EventId,
) -> Vec<ConfirmedView> {
    let mut per_side: BTreeMap<usize, ConfirmedView> = BTreeMap::new();
    while per_side.len() < n {
        let (i, event) = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timeout waiting for RoundConfirmed")
            .expect("event channel closed");
        if let ChannelEvent::Signing {
            event:
                SigningEvent::RoundConfirmed {
                    request_id: rid,
                    subset,
                    session_id,
                    sign_task,
                    randomness,
                    ..
                },
            ..
        } = event
        {
            if rid == request_id {
                per_side.entry(i).or_insert(ConfirmedView {
                    session_id,
                    subset,
                    sign_task,
                    randomness,
                });
            }
        }
    }
    per_side.into_values().collect()
}

struct PendingView {
    observed: Vec<EventId>,
    threshold: usize,
}

async fn wait_for_round_pending(
    rx: &mut mpsc::Receiver<(usize, ChannelEvent)>,
    n: usize,
    request_id: EventId,
) -> Vec<PendingView> {
    let mut per_side: BTreeMap<usize, PendingView> = BTreeMap::new();
    while per_side.len() < n {
        let (i, event) = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timeout waiting for RoundPending")
            .expect("event channel closed");
        if let ChannelEvent::Signing {
            event:
                SigningEvent::RoundPending {
                    request_id: rid,
                    observed,
                    threshold,
                    ..
                },
            ..
        } = event
        {
            if rid == request_id {
                per_side.entry(i).or_insert(PendingView {
                    observed,
                    threshold,
                });
            }
        }
    }
    per_side.into_values().collect()
}

async fn wait_for_partials(
    rx: &mut mpsc::Receiver<(usize, ChannelEvent)>,
    n: usize,
    t: usize,
    request_id: EventId,
) {
    let target = n * t;
    let mut count = 0;
    while count < target {
        let (_i, event) = tokio::time::timeout(Duration::from_secs(10), rx.recv())
            .await
            .expect("timeout waiting for Partials")
            .expect("event channel closed");
        if let ChannelEvent::Signing {
            event: SigningEvent::Partial {
                request_id: rid, ..
            },
            ..
        } = event
        {
            if rid == request_id {
                count += 1;
            }
        }
    }
}
