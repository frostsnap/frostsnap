//! Live integration test for the recovery lobby: 3 participants over
//! nostr, each posting a `SharePost` derived from a fixture ShareBackup,
//! leader publishing `Finish`, and the recovery converging on the
//! same `AccessStructureRef` the original keygen produced.

use frostsnap_coordinator::Sink;
use frostsnap_core::coordinator::restoration::RecoveringAccessStructure;
use frostsnap_core::coordinator::FrostCoordinator;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::test::{
    RunSingleCoordinator as Run, TestEnv, TEST_ENCRYPTION_KEY, TEST_FINGERPRINT,
};
use frostsnap_core::DeviceId;
use frostsnap_nostr::keygen::DeviceKind;
use frostsnap_nostr::recovery::{
    RecoveryChannelMetadata, RecoveryLobbyClient, RecoveryLobbyEvent, RecoveryLobbyHandle,
    RecoveryLobbyState, SharePost,
};
use frostsnap_nostr::{
    channel::{ChannelSecret, LobbyInvite},
    EventId, NostrIdentity, Nsec, PublicKey,
};
use nostr_relay_builder::prelude::*;
use nostr_sdk::Client;
use rand_chacha::{rand_core::SeedableRng, ChaCha20Rng};
use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc;

#[derive(Clone)]
struct TaggedSink {
    index: usize,
    tx: mpsc::Sender<(usize, RecoveryLobbyEvent)>,
}

impl Sink<RecoveryLobbyEvent> for TaggedSink {
    fn send(&self, event: RecoveryLobbyEvent) {
        let _ = self.tx.try_send((self.index, event));
    }
}

struct Participant {
    #[allow(dead_code)]
    client: Client,
    identity: NostrIdentity,
    handle: RecoveryLobbyHandle,
}

/// Participant 0 leads every lobby here, so each invite names its key.
fn lobby_invite(
    secret: &ChannelSecret,
    identity: &NostrIdentity,
    participants: &[Participant],
) -> LobbyInvite {
    let leader = participants.first().map_or(identity, |p| &p.identity);
    LobbyInvite {
        secret: secret.clone(),
        host: leader.public_key().unwrap(),
    }
}

/// End-to-end: leader + 2 joiners each post a `SharePost` built from
/// a fixture share, leader publishes `Finish(winning_refs)`, non-
/// leaders observe `Finished` with an access_structure_ref matching
/// the original keygen.
#[tokio::test]
async fn three_participant_recovery_convergence() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::from_seed([7u8; 32]);
    let mut env = TestEnv::default();

    // --- Step 1: build fixture backups from a real keygen.
    // 3-of-3 keygen so we don't need to worry about which subset to
    // pick — every share is required for reconstruction.
    let mut run = Run::start_after_keygen_and_nonces(3, 3, &mut env, &mut rng, 2, KeyPurpose::Test);
    let asref = run
        .coordinator
        .iter_keys()
        .next()
        .unwrap()
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    for &device_id in &run.device_set() {
        let msgs = run
            .coordinator
            .request_device_display_backup(device_id, asref, TEST_ENCRYPTION_KEY)
            .unwrap();
        run.extend(msgs);
    }
    run.run_until_finished(&mut env, &mut rng).unwrap();
    let mut fixture_backups: Vec<_> = env
        .backups
        .iter()
        .map(|(dev, (_name, backup))| (*dev, backup.clone()))
        .collect();
    fixture_backups.sort_by_key(|(_, b)| b.share_image().index);

    // --- Step 2: nostr wiring. Mock relay + 3 participants.
    let relay = MockRelay::run().await.expect("failed to start mock relay");
    let relay_url = relay.url().await;
    let channel_secret = ChannelSecret::random(&mut rng);
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, RecoveryLobbyEvent)>(256);

    let mut participants: Vec<Participant> = Vec::with_capacity(3);
    for i in 0..3 {
        let client = Client::builder().build();
        client.add_relay(&relay_url).await.unwrap();
        client.connect().await;

        let identity = NostrIdentity::Generated {
            nsec: Nsec::generate(),
            name: format!("participant-{i}"),
            created_at: 1_700_000_000 + i as u64,
        };

        let lobby_client =
            RecoveryLobbyClient::new(lobby_invite(&channel_secret, &identity, &participants))
                .with_fingerprint(TEST_FINGERPRINT);
        let (lobby_client, init_event) = if i == 0 {
            let meta = RecoveryChannelMetadata {
                key_name: "recovery-test".into(),
                purpose: KeyPurpose::Test,
                threshold_hint: Some(3),
            };
            let with_meta = lobby_client.with_metadata(meta);
            let init = with_meta.build_creation_event(&identity).await.unwrap();
            (with_meta, Some(init))
        } else {
            (lobby_client, None)
        };
        let sink = TaggedSink {
            index: i,
            tx: event_tx.clone(),
        };
        let handle = lobby_client
            .run(client.clone(), identity.clone(), init_event, sink)
            .await
            .unwrap();
        participants.push(Participant {
            client,
            identity,
            handle,
        });
    }

    // Let the ChannelCreation propagate.
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // --- Step 3: each participant posts a SharePost.
    let mut share_event_ids: Vec<EventId> = Vec::with_capacity(3);
    for (i, participant) in participants.iter().enumerate() {
        let (device_id, backup) = &fixture_backups[i];
        let post = SharePost {
            device_id: *device_id,
            device_name: format!("device-{i}"),
            device_kind: DeviceKind::Frostsnap,
            share_image: backup.share_image().non_zero().unwrap(),
            needs_consolidation: true,
            third_party: None,
        };
        let outcome = participant.handle.post_share(post).await.unwrap();
        share_event_ids.push(outcome.inner_event_id);
    }
    // Let all Shares fold on every participant.
    tokio::time::sleep(std::time::Duration::from_secs(2)).await;

    // --- Step 4: leader observes RecoveryAvailable → publishes Finish.
    // Track each participant's latest member block (rides every
    // StateChanged snapshot) for the Step-7 profile regression.
    let mut latest_members: Vec<Vec<frostsnap_nostr::GroupMember>> = vec![Vec::new(); 3];
    let mut latest_state: Vec<Option<RecoveryLobbyState>> = vec![None; 3];
    let winning: Arc<Mutex<Option<Vec<EventId>>>> = Default::default();
    let winning_clone = winning.clone();

    // Drain events until leader sees RecoveryAvailable, capture its
    // winning refs, then Finish.
    let recovery_deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < recovery_deadline {
        let Ok(Some((idx, ev))) =
            tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await
        else {
            continue;
        };
        if let RecoveryLobbyEvent::StateChanged(snapshot) = &ev {
            latest_members[idx] = snapshot.members.clone();
            latest_state[idx] = Some(snapshot.state.clone());
        }
        if idx == 0 {
            if let RecoveryLobbyEvent::RecoveryAvailable(recovered) = ev {
                *winning_clone.lock().unwrap() = Some(recovered.winning_share_refs);
                break;
            }
        }
    }
    let winning = winning.lock().unwrap().clone();
    let winning = winning.expect("leader must see RecoveryAvailable within 10s");
    assert!(!winning.is_empty(), "winning share_refs must be non-empty");
    participants[0]
        .handle
        .finish(winning.clone())
        .await
        .unwrap();

    // --- Step 5: wait for Finished on all participants — capture
    // the transport-carried bundle (RAS + key_name + purpose) so we
    // can drive a fresh coordinator through finalize_remote_recovery
    // (the same path RemoteRecoveryLobbyHandle::persist_recovered
    // takes at the FFI layer).
    #[derive(Clone)]
    struct FinishedBundle {
        finished: frostsnap_nostr::recovery::FinishedRecovery,
        ras: RecoveringAccessStructure,
        key_name: String,
        purpose: KeyPurpose,
        device_id: DeviceId,
    }
    let mut bundles: Vec<(usize, FinishedBundle)> = Vec::new();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline && bundles.len() < 3 {
        match tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await {
            Ok(Some((idx, RecoveryLobbyEvent::Finished(finished, ras, key_name, purpose)))) => {
                let (device_id, _) = &fixture_backups[idx];
                bundles.push((
                    idx,
                    FinishedBundle {
                        finished,
                        ras,
                        key_name,
                        purpose,
                        device_id: *device_id,
                    },
                ));
            }
            Ok(Some((idx, RecoveryLobbyEvent::StateChanged(snapshot)))) => {
                latest_members[idx] = snapshot.members;
                latest_state[idx] = Some(snapshot.state);
            }
            Ok(Some(_)) => {}
            _ => {}
        }
    }
    assert_eq!(
        bundles.len(),
        3,
        "all 3 participants should observe Finished"
    );

    // Every participant's finished fold yields the same channel-
    // creation share assignment (pubkey -> winning share indices) —
    // the metadata a recovered wallet stamps on its coordination
    // channel if it has to (re)create it.
    let mut expected_assignment: Vec<(PublicKey, Vec<u32>)> = (0..3)
        .map(|i| {
            let pubkey = participants[i].identity.public_key().unwrap();
            let index =
                u32::try_from(fixture_backups[i].1.share_image().index).expect("index fits u32");
            (pubkey, vec![index])
        })
        .collect();
    expected_assignment.sort_by_key(|(pubkey, _)| *pubkey);
    for (i, state) in latest_state.iter().enumerate() {
        let state = state
            .as_ref()
            .expect("participant captured a finished snapshot");
        assert!(state.finished.is_some(), "participant {i} state finished");
        let got: Vec<_> = state
            .channel_participants()
            .into_iter()
            .map(|p| (p.pubkey, p.share_indices))
            .collect();
        assert_eq!(got, expected_assignment, "participant {i} assignment");
    }
    for (_, b) in &bundles {
        assert_eq!(
            b.finished.access_structure_ref, asref,
            "recovered access_structure_ref must match original keygen",
        );
    }

    // --- Step 6: each participant drives a fresh FrostCoordinator
    // through finalize_remote_recovery, using the transport-carried
    // bundle. This is what persist_recovered does at the FRB layer
    // (bypassing the FfiCoordinator harness since that's an FFI-only
    // concern; the semantic under test is that the RAS + metadata
    // reach a caller that can finalize with them).
    for (idx, b) in &bundles {
        let mut fresh_coord = FrostCoordinator::new();
        let my_local: BTreeSet<DeviceId> = [b.device_id].into_iter().collect();
        let recovered_asref = fresh_coord
            .finalize_remote_recovery(
                &b.ras,
                b.key_name.clone(),
                b.purpose,
                &my_local,
                TEST_ENCRYPTION_KEY,
                &mut rng,
            )
            .expect("finalize succeeds on fresh coordinator");
        assert_eq!(
            recovered_asref, asref,
            "fresh coordinator {idx} recovered a different access_structure_ref",
        );
        // The just-recovered access structure must be visible on the
        // fresh coordinator — proves the mutation landed.
        assert!(
            fresh_coord.get_access_structure(recovered_asref).is_some(),
            "fresh coordinator {idx} missing access structure after finalize",
        );
    }
    // --- Step 7 (regression): every participant's member surface
    // carries BOTH the leader's profile and its own — the walkthrough
    // bug (joiners rendering pubkeys because pre-creation profile
    // events were dropped by the lobby's metadata gate) is
    // structurally impossible under the block pattern: the member
    // block rides every snapshot and the stash has no gate.
    let has_name = |members: &[frostsnap_nostr::GroupMember], name: &str| {
        members
            .iter()
            .any(|m| m.profile.as_ref().and_then(|p| p.name.as_deref()) == Some(name))
    };
    let names_settled = |latest: &[Vec<frostsnap_nostr::GroupMember>]| {
        (0..3).all(|i| {
            has_name(&latest[i], "participant-0")
                && has_name(&latest[i], &format!("participant-{i}"))
        })
    };
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    while std::time::Instant::now() < deadline && !names_settled(&latest_members) {
        match tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await {
            Ok(Some((idx, RecoveryLobbyEvent::StateChanged(snapshot)))) => {
                latest_members[idx] = snapshot.members;
            }
            Ok(Some(_)) => {}
            _ => {}
        }
    }
    for (i, members) in latest_members.iter().enumerate() {
        assert!(
            has_name(members, "participant-0"),
            "participant {i} never saw the leader's profile in its member block",
        );
        assert!(
            has_name(members, &format!("participant-{i}")),
            "participant {i} never saw its OWN profile in its member block",
        );
    }

    // Sanity: identity of each participant is not empty (touches the
    // NostrIdentity field so it's clearly load-bearing).
    for p in &participants {
        assert!(p.identity.public_key().is_ok());
    }
    tracing::info!("recovery lobby converged + persisted across 3 participants!");
}

/// A leader who publishes `Finish` with a subset that can't reconstruct
/// the key triggers `FinishVerificationFailed`. The subset is two shares
/// under a threshold of three, so it fails whatever the shares are. Wrong
/// shares wouldn't do: the test fingerprint has so few bits that they
/// sometimes pass.
#[tokio::test]
async fn finish_that_cannot_reconstruct_fails_verification() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::from_seed([13u8; 32]);
    let mut env = TestEnv::default();

    let mut run = Run::start_after_keygen_and_nonces(3, 3, &mut env, &mut rng, 2, KeyPurpose::Test);
    let asref = run
        .coordinator
        .iter_keys()
        .next()
        .unwrap()
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    for &device_id in &run.device_set() {
        let msgs = run
            .coordinator
            .request_device_display_backup(device_id, asref, TEST_ENCRYPTION_KEY)
            .unwrap();
        run.extend(msgs);
    }
    run.run_until_finished(&mut env, &mut rng).unwrap();
    let mut fixture_backups: Vec<_> = env
        .backups
        .iter()
        .map(|(dev, (_name, backup))| (*dev, backup.clone()))
        .collect();
    fixture_backups.sort_by_key(|(_, b)| b.share_image().index);

    let relay = MockRelay::run().await.expect("mock relay");
    let relay_url = relay.url().await;
    let channel_secret = ChannelSecret::random(&mut rng);
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, RecoveryLobbyEvent)>(256);

    let mut participants: Vec<Participant> = Vec::with_capacity(2);
    for i in 0..2 {
        let client = Client::builder().build();
        client.add_relay(&relay_url).await.unwrap();
        client.connect().await;
        let identity = NostrIdentity::Generated {
            nsec: Nsec::generate(),
            name: format!("p-{i}"),
            created_at: 1_700_000_000 + i as u64,
        };
        let lobby_client =
            RecoveryLobbyClient::new(lobby_invite(&channel_secret, &identity, &participants))
                .with_fingerprint(TEST_FINGERPRINT);
        let (lobby_client, init_event) = if i == 0 {
            let meta = RecoveryChannelMetadata {
                key_name: "bogus-test".into(),
                purpose: KeyPurpose::Test,
                threshold_hint: Some(3),
            };
            let with_meta = lobby_client.with_metadata(meta);
            let init = with_meta.build_creation_event(&identity).await.unwrap();
            (with_meta, Some(init))
        } else {
            (lobby_client, None)
        };
        let sink = TaggedSink {
            index: i,
            tx: event_tx.clone(),
        };
        let handle = lobby_client
            .run(client.clone(), identity.clone(), init_event, sink)
            .await
            .unwrap();
        participants.push(Participant {
            client,
            identity,
            handle,
        });
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // Both post their legitimate share, then the leader finishes on just those two.
    let mut share_event_ids = Vec::new();
    for i in 0..2 {
        let (device_id, backup) = &fixture_backups[i];
        let post = SharePost {
            device_id: *device_id,
            device_name: format!("d-{i}"),
            device_kind: DeviceKind::Frostsnap,
            share_image: backup.share_image().non_zero().unwrap(),
            needs_consolidation: true,
            third_party: None,
        };
        let outcome = participants[i].handle.post_share(post).await.unwrap();
        share_event_ids.push(outcome.inner_event_id);
    }

    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    participants[0]
        .handle
        .finish(share_event_ids.clone())
        .await
        .unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut saw_verification_failed = false;
    while std::time::Instant::now() < deadline {
        match tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await {
            Ok(Some((_, RecoveryLobbyEvent::FinishVerificationFailed))) => {
                saw_verification_failed = true;
                break;
            }
            Ok(Some((_, RecoveryLobbyEvent::Finished(..)))) => {
                panic!("bogus finish must not verify");
            }
            _ => {}
        }
    }
    assert!(
        saw_verification_failed,
        "expected FinishVerificationFailed within 10s",
    );
}

/// Regression: a lobby created with "I don't know the threshold"
/// (`threshold_hint: None`) must still recover — the hint has to
/// reach `find_valid_subset` as `None` (threshold-inference mode),
/// not be collapsed to a pinned threshold of 0, which can never
/// reconstruct. Covers both call sites: the fold's
/// `recompute_current_recovery` (RecoveryAvailable) and the
/// leader's Finish verification.
#[tokio::test]
async fn recovery_completes_without_threshold_hint() {
    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::from_seed([29u8; 32]);
    let mut env = TestEnv::default();

    let mut run = Run::start_after_keygen_and_nonces(3, 3, &mut env, &mut rng, 2, KeyPurpose::Test);
    let asref = run
        .coordinator
        .iter_keys()
        .next()
        .unwrap()
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    for &device_id in &run.device_set() {
        let msgs = run
            .coordinator
            .request_device_display_backup(device_id, asref, TEST_ENCRYPTION_KEY)
            .unwrap();
        run.extend(msgs);
    }
    run.run_until_finished(&mut env, &mut rng).unwrap();
    let mut fixture_backups: Vec<_> = env
        .backups
        .iter()
        .map(|(dev, (_name, backup))| (*dev, backup.clone()))
        .collect();
    fixture_backups.sort_by_key(|(_, b)| b.share_image().index);

    let relay = MockRelay::run().await.expect("mock relay");
    let relay_url = relay.url().await;
    let channel_secret = ChannelSecret::random(&mut rng);
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, RecoveryLobbyEvent)>(256);

    let mut participants: Vec<Participant> = Vec::with_capacity(2);
    for i in 0..2 {
        let client = Client::builder().build();
        client.add_relay(&relay_url).await.unwrap();
        client.connect().await;
        let identity = NostrIdentity::Generated {
            nsec: Nsec::generate(),
            name: format!("p-{i}"),
            created_at: 1_700_000_000 + i as u64,
        };
        let lobby_client =
            RecoveryLobbyClient::new(lobby_invite(&channel_secret, &identity, &participants))
                .with_fingerprint(TEST_FINGERPRINT);
        let (lobby_client, init_event) = if i == 0 {
            let meta = RecoveryChannelMetadata {
                key_name: "no-hint-test".into(),
                purpose: KeyPurpose::Test,
                threshold_hint: None,
            };
            let with_meta = lobby_client.with_metadata(meta);
            let init = with_meta.build_creation_event(&identity).await.unwrap();
            (with_meta, Some(init))
        } else {
            (lobby_client, None)
        };
        let sink = TaggedSink {
            index: i,
            tx: event_tx.clone(),
        };
        let handle = lobby_client
            .run(client.clone(), identity.clone(), init_event, sink)
            .await
            .unwrap();
        participants.push(Participant {
            client,
            identity,
            handle,
        });
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // Leader posts two shares, joiner posts the third — all real.
    for (i, poster) in [0usize, 0, 1].into_iter().enumerate() {
        let (device_id, backup) = &fixture_backups[i];
        let post = SharePost {
            device_id: *device_id,
            device_name: format!("d-{i}"),
            device_kind: DeviceKind::Frostsnap,
            share_image: backup.share_image().non_zero().unwrap(),
            needs_consolidation: true,
            third_party: None,
        };
        participants[poster].handle.post_share(post).await.unwrap();
    }

    // The leader's fold must surface RecoveryAvailable via threshold
    // inference alone.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut winning_refs: Option<Vec<EventId>> = None;
    while std::time::Instant::now() < deadline && winning_refs.is_none() {
        if let Ok(Some((0, RecoveryLobbyEvent::RecoveryAvailable(recovered)))) =
            tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await
        {
            // With two shares posted a wrong line can pass the test fingerprint's two bits,
            // so wait for the recovery that uses all three.
            if recovered.winning_share_refs.len() == 3 {
                assert_eq!(recovered.access_structure_ref, asref);
                winning_refs = Some(recovered.winning_share_refs);
            }
        }
    }
    let winning_refs = winning_refs
        .expect("RecoveryAvailable must fire without a threshold hint (fuzzy inference)");

    // Finish verification (the second call site) must also infer.
    participants[0].handle.finish(winning_refs).await.unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut finished_count = 0;
    while std::time::Instant::now() < deadline && finished_count < 2 {
        match tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await {
            Ok(Some((_, RecoveryLobbyEvent::Finished(done, ..)))) => {
                assert_eq!(done.access_structure_ref, asref);
                finished_count += 1;
            }
            Ok(Some((_, RecoveryLobbyEvent::FinishVerificationFailed))) => {
                panic!("legitimate no-hint finish must verify");
            }
            _ => {}
        }
    }
    assert_eq!(
        finished_count, 2,
        "both participants must see Finished within 10s"
    );
}

/// One member floods the lobby with junk shares. The lobby keeps a few of them, fuzzy
/// recovery stays quick, and the honest members still recover and finish.
#[tokio::test]
async fn junk_share_flood_stays_quick_and_honest_recovery_completes() {
    use frostsnap_core::schnorr_fun::frost::{ShareImage, ShareIndex};
    use frostsnap_core::schnorr_fun::fun::{g, marker::*, Scalar, G};

    let _ = tracing_subscriber::fmt::try_init();
    let mut rng = ChaCha20Rng::from_seed([31u8; 32]);
    let mut env = TestEnv::default();
    let mut run = Run::start_after_keygen_and_nonces(3, 3, &mut env, &mut rng, 2, KeyPurpose::Test);
    let asref = run
        .coordinator
        .iter_keys()
        .next()
        .unwrap()
        .access_structures()
        .next()
        .unwrap()
        .access_structure_ref();
    for &device_id in &run.device_set() {
        let msgs = run
            .coordinator
            .request_device_display_backup(device_id, asref, TEST_ENCRYPTION_KEY)
            .unwrap();
        run.extend(msgs);
    }
    run.run_until_finished(&mut env, &mut rng).unwrap();
    let mut backups: Vec<_> = env
        .backups
        .iter()
        .map(|(dev, (_name, backup))| (*dev, backup.clone()))
        .collect();
    backups.sort_by_key(|(_, b)| b.share_image().index);

    // A relay that doesn't rate-limit, so the flood reaches the lobby.
    let relay = LocalRelay::new(RelayBuilder::default().rate_limit(RateLimit {
        max_reqs: 500,
        notes_per_minute: u32::MAX,
    }));
    relay.run().await.expect("local relay");
    let relay_url = relay.url().await;
    let channel_secret = ChannelSecret::random(&mut rng);
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, RecoveryLobbyEvent)>(4096);
    // Two honest members, then three flooders with their own identities.
    const MEMBERS: usize = 5;
    let mut participants: Vec<Participant> = Vec::with_capacity(MEMBERS);
    for i in 0..MEMBERS {
        let client = Client::builder().build();
        client.add_relay(&relay_url).await.unwrap();
        client.connect().await;
        let identity = NostrIdentity::Generated {
            nsec: Nsec::generate(),
            name: format!("p-{i}"),
            created_at: 1_700_000_000 + i as u64,
        };
        let lobby_client =
            RecoveryLobbyClient::new(lobby_invite(&channel_secret, &identity, &participants))
                .with_fingerprint(TEST_FINGERPRINT);
        let (lobby_client, init_event) = if i == 0 {
            let with_meta = lobby_client.with_metadata(RecoveryChannelMetadata {
                key_name: "flood-test".into(),
                purpose: KeyPurpose::Test,
                // The test fingerprint can't vouch for a 3-of-3 key in full, so a search tries
                // every subset. The hint keeps that within the search's work.
                threshold_hint: Some(3),
            });
            let init = with_meta.build_creation_event(&identity).await.unwrap();
            (with_meta, Some(init))
        } else {
            (lobby_client, None)
        };
        let sink = TaggedSink {
            index: i,
            tx: event_tx.clone(),
        };
        let handle = lobby_client
            .run(client.clone(), identity.clone(), init_event, sink)
            .await
            .unwrap();
        participants.push(Participant {
            client,
            identity,
            handle,
        });
    }
    tokio::time::sleep(std::time::Duration::from_secs(1)).await;

    // Members 2, 3 and 4 flood junk shares at indices no honest share uses.
    let flood_started = std::time::Instant::now();
    for i in 0..30u32 {
        let flooder = 2 + (i as usize % 3);
        let secret = Scalar::<Secret, NonZero>::random(&mut rng);
        let device = Scalar::<Secret, NonZero>::random(&mut rng);
        let post = SharePost {
            device_id: DeviceId::new(g!(device * G).normalize()),
            device_name: format!("junk-{i}"),
            device_kind: DeviceKind::Frostsnap,
            share_image: ShareImage {
                index: ShareIndex::from(core::num::NonZeroU32::new(1_000 + i).unwrap()),
                image: g!(secret * G).normalize().mark_zero(),
            },
            needs_consolidation: false,
            third_party: None,
        };
        participants[flooder].handle.post_share(post).await.unwrap();
    }
    assert!(
        flood_started.elapsed() < std::time::Duration::from_secs(30),
        "the flood took {:?}",
        flood_started.elapsed()
    );

    // The leader posts two honest shares and the joiner posts the third.
    for (i, poster) in [0usize, 0, 1].into_iter().enumerate() {
        let (device_id, backup) = &backups[i];
        let post = SharePost {
            device_id: *device_id,
            device_name: format!("d-{i}"),
            device_kind: DeviceKind::Frostsnap,
            share_image: backup.share_image().non_zero().unwrap(),
            needs_consolidation: true,
            third_party: None,
        };
        participants[poster].handle.post_share(post).await.unwrap();
    }

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    let mut winning_refs: Option<Vec<EventId>> = None;
    let mut leader_state: Option<RecoveryLobbyState> = None;
    while std::time::Instant::now() < deadline && winning_refs.is_none() {
        match tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await {
            Ok(Some((0, RecoveryLobbyEvent::RecoveryAvailable(recovered))))
                if recovered.access_structure_ref == asref
                    && recovered.winning_share_refs.len() == 3 =>
            {
                winning_refs = Some(recovered.winning_share_refs);
            }
            Ok(Some((0, RecoveryLobbyEvent::StateChanged(snapshot)))) => {
                leader_state = Some(snapshot.state);
            }
            _ => {}
        }
    }
    let winning_refs = winning_refs.expect("the honest shares must still recover the key");
    let leader_state = leader_state.expect("the leader saw the lobby");
    assert!(!leader_state.too_many_shares);
    assert_eq!(leader_state.shares.len(), 33, "the pool keeps every share");

    participants[0].handle.finish(winning_refs).await.unwrap();
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut finished = false;
    while std::time::Instant::now() < deadline && !finished {
        if let Ok(Some((0, RecoveryLobbyEvent::Finished(done, ..)))) =
            tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await
        {
            assert_eq!(done.access_structure_ref, asref);
            finished = true;
        }
    }
    assert!(finished, "the leader must finish the recovery");
}

/// A member who leaves and posts again within one second is back, on every member.
#[tokio::test]
async fn quick_leave_and_return_marks_the_member_back() {
    use frostsnap_core::schnorr_fun::frost::{ShareImage, ShareIndex};
    use frostsnap_core::schnorr_fun::fun::{g, marker::*, Scalar, G};

    let mut rng = ChaCha20Rng::from_seed([37u8; 32]);
    let relay = MockRelay::run().await.expect("mock relay");
    let relay_url = relay.url().await;
    let channel_secret = ChannelSecret::random(&mut rng);
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, RecoveryLobbyEvent)>(256);
    let mut participants: Vec<Participant> = Vec::with_capacity(2);
    for i in 0..2 {
        let client = Client::builder().build();
        client.add_relay(&relay_url).await.unwrap();
        client.connect().await;
        let identity = NostrIdentity::Generated {
            nsec: Nsec::generate(),
            name: format!("p-{i}"),
            created_at: 1_700_000_000 + i as u64,
        };
        let lobby_client =
            RecoveryLobbyClient::new(lobby_invite(&channel_secret, &identity, &participants))
                .with_fingerprint(TEST_FINGERPRINT);
        let (lobby_client, init_event) = if i == 0 {
            let with_meta = lobby_client.with_metadata(RecoveryChannelMetadata {
                key_name: "return-test".into(),
                purpose: KeyPurpose::Test,
                threshold_hint: None,
            });
            let init = with_meta.build_creation_event(&identity).await.unwrap();
            (with_meta, Some(init))
        } else {
            (lobby_client, None)
        };
        let handle = lobby_client
            .run(
                client.clone(),
                identity.clone(),
                init_event,
                TaggedSink {
                    index: i,
                    tx: event_tx.clone(),
                },
            )
            .await
            .unwrap();
        participants.push(Participant {
            client,
            identity,
            handle,
        });
    }
    let joiner: PublicKey = participants[1].identity.public_key().unwrap();
    let share = |seed: u32| {
        let secret = Scalar::<Secret, NonZero>::from(core::num::NonZeroU32::new(seed).unwrap());
        SharePost {
            device_id: DeviceId::new(g!(secret * G).normalize()),
            device_name: format!("d-{seed}"),
            device_kind: DeviceKind::Frostsnap,
            share_image: ShareImage {
                index: ShareIndex::from(core::num::NonZeroU32::new(seed).unwrap()),
                image: g!(secret * G).normalize().mark_zero(),
            },
            needs_consolidation: false,
            third_party: None,
        }
    };
    participants[1].handle.post_share(share(1)).await.unwrap();
    participants[1].handle.leave().await.unwrap();
    participants[1].handle.post_share(share(2)).await.unwrap();

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let mut back = false;
    while std::time::Instant::now() < deadline && !back {
        if let Ok(Some((0, RecoveryLobbyEvent::StateChanged(snapshot)))) =
            tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await
        {
            back = snapshot
                .state
                .participants
                .get(&joiner)
                .is_some_and(|info| !info.left && info.posted_shares.len() == 2);
        }
    }
    assert!(
        back,
        "the leader must see the joiner back after the second share"
    );
}

#[tokio::test]
async fn a_member_who_reopens_after_a_burst_and_a_leave_shows_again() {
    let mut rng = ChaCha20Rng::from_seed([41u8; 32]);
    let relay = MockRelay::run().await.expect("mock relay");
    let relay_url = relay.url().await;
    let channel_secret = ChannelSecret::random(&mut rng);
    let (event_tx, mut event_rx) = mpsc::channel::<(usize, RecoveryLobbyEvent)>(256);
    let identities: Vec<NostrIdentity> = (0..2)
        .map(|i| NostrIdentity::Generated {
            nsec: Nsec::generate(),
            name: format!("p-{i}"),
            created_at: 1_700_000_000 + i as u64,
        })
        .collect();
    let leader = identities[0].public_key().unwrap();
    let invite = LobbyInvite {
        secret: channel_secret,
        host: leader,
    };
    let open = |index: usize| {
        let (invite, identity, tx) = (invite.clone(), identities[index].clone(), event_tx.clone());
        let relay_url = relay_url.clone();
        async move {
            let client = Client::builder().build();
            client.add_relay(&relay_url).await.unwrap();
            client.connect().await;
            let lobby_client = RecoveryLobbyClient::new(invite)
                .with_fingerprint(TEST_FINGERPRINT)
                .with_metadata(RecoveryChannelMetadata {
                    key_name: "reopen-test".into(),
                    purpose: KeyPurpose::Test,
                    threshold_hint: None,
                });
            let init = if index == 0 {
                Some(lobby_client.build_creation_event(&identity).await.unwrap())
            } else {
                None
            };
            lobby_client
                .run(client, identity, init, TaggedSink { index, tx })
                .await
                .unwrap()
        }
    };
    let _leader = open(0).await;
    let joiner_handle = open(1).await;
    let joiner = identities[1].public_key().unwrap();

    // A burst and a Leave stamp the joiner's messages seconds ahead of the wall clock.
    for _ in 0..3 {
        joiner_handle.announce_presence().await.unwrap();
    }
    joiner_handle.leave().await.unwrap();
    drop(joiner_handle);
    assert!(
        leader_sees(&mut event_rx, joiner, true).await,
        "the leader sees the joiner leave"
    );

    // The new handle's Presence must sort after the Leave.
    let reopened = open(1).await;
    reopened.announce_presence().await.unwrap();
    assert!(
        leader_sees(&mut event_rx, joiner, false).await,
        "the leader must see the joiner back"
    );
}

/// Waits until the leader's view shows `member` with `left` set as given.
async fn leader_sees(
    event_rx: &mut mpsc::Receiver<(usize, RecoveryLobbyEvent)>,
    member: PublicKey,
    left: bool,
) -> bool {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    while std::time::Instant::now() < deadline {
        if let Ok(Some((0, RecoveryLobbyEvent::StateChanged(snapshot)))) =
            tokio::time::timeout(std::time::Duration::from_millis(500), event_rx.recv()).await
        {
            let info = snapshot.state.participants.get(&member);
            if info.is_some_and(|info| info.left == left) {
                return true;
            }
        }
    }
    false
}
