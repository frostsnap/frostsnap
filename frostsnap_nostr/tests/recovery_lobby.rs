//! Integration tests exercise `RecoveryLobbyClient`, `RecoveryLobbyHandle`, frostsnap URI link
//! parsing, `ParticipantShares`, `EventId` to `KeygenId` conversion, and `NostrIdentity` validation.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use frostsnap_coordinator::Sink;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::schnorr_fun::frost::{ShareImage, ShareIndex};
use frostsnap_core::schnorr_fun::fun::{KeyPair, Scalar};
use frostsnap_core::test::{
    RunSingleCoordinator as Run, TestEnv, TEST_ENCRYPTION_KEY, TEST_FINGERPRINT,
};
use frostsnap_core::{AccessStructureRef, DeviceId, KeygenId};
use frostsnap_nostr::channel::{
    parse_frostsnap_link, parse_keygen_link, parse_recovery_link, ChannelKeys, ChannelSecret,
    InviteLinkError, LobbyInvite, ParticipantShares, ParticipantSharesError, WalletInvite,
};
use frostsnap_nostr::channel_runner::{ChannelMessageDraft, NostrProfile};
use frostsnap_nostr::keygen::DeviceKind;
use frostsnap_nostr::recovery::{
    PendingFinish, RecoveryChannelMetadata, RecoveryLobbyClient, RecoveryLobbyEvent,
    RecoveryLobbyMessage, RecoveryLobbyState, SharePost, KIND_FROSTSNAP_RECOVERY_LOBBY,
};
use frostsnap_nostr::{EventId, NostrIdentity, Nsec, PublicKey, ToBech32};
use nostr_relay_builder::prelude::*;
use nostr_sdk::nips::nip44::v2::{self, ConversationKey};
use nostr_sdk::prelude::{MemoryDatabase, MemoryDatabaseOptions};
use nostr_sdk::{
    Alphabet, Client, Event, EventBuilder, Filter, Keys, Kind, SingleLetterTag, Tag, TagKind,
};
use rand_chacha::{rand_core::SeedableRng, ChaCha20Rng};
use std::collections::BTreeSet;
use std::time::Duration;
use tokio::sync::mpsc;

const EVENT_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Clone)]
struct IndexedRecoverySink {
    index: usize,
    tx: mpsc::UnboundedSender<(usize, RecoveryLobbyEvent)>,
}

impl Sink<RecoveryLobbyEvent> for IndexedRecoverySink {
    fn send(&self, event: RecoveryLobbyEvent) {
        let _ = self.tx.send((self.index, event));
    }
}

fn imported_identity(keys: &Keys) -> NostrIdentity {
    NostrIdentity::Imported {
        nsec: Nsec(keys.secret_key().to_bech32().expect("valid secret key")),
        cached_profile: NostrProfile::default(),
    }
}

async fn connect_client(relay_url: &str) -> Client {
    let client = Client::builder()
        .database(MemoryDatabase::with_opts(MemoryDatabaseOptions {
            events: true,
            max_events: None,
        }))
        .build();
    client.add_relay(relay_url).await.unwrap();
    client.connect().await;
    client
}

fn build_recoverable_shares(
    n_shares: usize,
    threshold: u16,
    seed: [u8; 32],
) -> (AccessStructureRef, Vec<(DeviceId, ShareImage)>) {
    let mut rng = ChaCha20Rng::from_seed(seed);
    let mut env = TestEnv::default();
    let mut run = Run::start_after_keygen_and_nonces(
        n_shares,
        threshold,
        &mut env,
        &mut rng,
        2,
        KeyPurpose::Test,
    );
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
    let mut shares: Vec<_> = env
        .backups
        .iter()
        .map(|(dev, (_name, backup))| (*dev, backup.share_image().non_zero().unwrap()))
        .collect();
    shares.sort_by_key(|(_, img)| img.index);
    (asref, shares)
}

/// Build a real secp256k1 point (`seed`·G) so lobby validation accepts the device id.
fn test_device_id(seed: u32) -> DeviceId {
    let scalar = Scalar::from(core::num::NonZeroU32::new(seed).expect("seed is non-zero"));
    DeviceId::new(KeyPair::new(scalar).public_key())
}

fn sample_share_post(index: u32, scalar_byte: u8, name: &str) -> SharePost {
    let mut bytes = [0u8; 32];
    bytes[31] = scalar_byte;
    let scalar = Scalar::from_bytes(bytes).unwrap().non_zero().unwrap();
    let pubkey = KeyPair::new(scalar).public_key();
    SharePost {
        device_id: DeviceId::new(pubkey),
        device_name: name.to_string(),
        device_kind: DeviceKind::Frostsnap,
        share_image: ShareImage {
            index: ShareIndex::from(core::num::NonZeroU32::new(index).unwrap()),
            image: pubkey.mark_zero(),
        },
        needs_consolidation: true,
        third_party: None,
    }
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

async fn wait_for_recovery_states<F>(
    rx: &mut mpsc::UnboundedReceiver<(usize, RecoveryLobbyEvent)>,
    n: usize,
    label: &str,
    predicate: F,
) -> Vec<Option<RecoveryLobbyState>>
where
    F: Fn(&[Option<RecoveryLobbyState>]) -> bool,
{
    let mut latest = vec![None; n];
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !predicate(&latest) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {label}"))
            .expect("recovery event stream closed");
        match event {
            RecoveryLobbyEvent::StateChanged(snapshot) => {
                if idx < n {
                    latest[idx] = Some(snapshot.state);
                }
            }
            RecoveryLobbyEvent::RecoveryAvailable(..) => {}
            RecoveryLobbyEvent::Finished(..) => {
                panic!("unexpected RecoveryLobbyEvent::Finished on peer {idx} while waiting for {label}");
            }
            RecoveryLobbyEvent::FinishVerificationFailed => {
                panic!(
                    "unexpected RecoveryLobbyEvent::FinishVerificationFailed on peer {idx} while waiting for {label}"
                );
            }
            RecoveryLobbyEvent::Cancelled { .. } => {
                panic!(
                    "unexpected RecoveryLobbyEvent::Cancelled on peer {idx} while waiting for {label}"
                );
            }
        }
    }
    latest
}

#[tokio::test]
async fn non_leader_and_outsider_controls_are_ignored_while_leader_cancel_aborts_recovery() {
    let (expected_asref, recoverable_shares) = build_recoverable_shares(2, 2, [42u8; 32]);

    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let leader_keys = Keys::generate();
    let joiner_keys = Keys::generate();
    let invite = LobbyInvite {
        secret: ChannelSecret([0xA7; 16]),
        host: leader_keys.public_key().into(),
    };
    let channel_keys = invite.channel_keys();
    let outsider_keys = Keys::generate();
    let joiner_pk: PublicKey = joiner_keys.public_key().into();
    let outsider_pk: PublicKey = outsider_keys.public_key().into();
    let leader_id = imported_identity(&leader_keys);
    let joiner_id = imported_identity(&joiner_keys);

    let (event_tx, mut rx) = mpsc::unbounded_channel();
    let meta = RecoveryChannelMetadata {
        key_name: "family-recovery".into(),
        purpose: KeyPurpose::Test,
        threshold_hint: Some(2),
    };
    let leader_client_builder = RecoveryLobbyClient::new(invite.clone())
        .with_fingerprint(TEST_FINGERPRINT)
        .with_metadata(meta);
    let init_event = leader_client_builder
        .build_creation_event(&leader_id)
        .await
        .unwrap();

    let leader_handle = leader_client_builder
        .run(
            connect_client(&relay_url).await,
            leader_id,
            Some(init_event),
            IndexedRecoverySink {
                index: 0,
                tx: event_tx.clone(),
            },
        )
        .await
        .unwrap();
    let joiner_handle = RecoveryLobbyClient::new(invite)
        .with_fingerprint(TEST_FINGERPRINT)
        .run(
            connect_client(&relay_url).await,
            joiner_id,
            None,
            IndexedRecoverySink {
                index: 1,
                tx: event_tx,
            },
        )
        .await
        .unwrap();

    joiner_handle.announce_presence().await.unwrap();
    let initial_states = wait_for_recovery_states(&mut rx, 2, "initial presence", |states| {
        states
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.participants.len() == 2))
    })
    .await;
    for st in &initial_states {
        assert_eq!(
            st.as_ref().unwrap().leader,
            PublicKey::from(leader_keys.public_key())
        );
    }

    // Both participants post real shares from a 2-of-2 keygen so Finish with these share_refs
    // reconstructs the key if the leader authorization check is missing.
    let share0_outcome = leader_handle
        .post_share(SharePost {
            device_id: recoverable_shares[0].0,
            device_name: "leader-dev".into(),
            device_kind: DeviceKind::Frostsnap,
            share_image: recoverable_shares[0].1,
            needs_consolidation: true,
            third_party: None,
        })
        .await
        .unwrap();
    let share1_outcome = joiner_handle
        .post_share(SharePost {
            device_id: recoverable_shares[1].0,
            device_name: "joiner-dev".into(),
            device_kind: DeviceKind::Frostsnap,
            share_image: recoverable_shares[1].1,
            needs_consolidation: true,
            third_party: None,
        })
        .await
        .unwrap();
    let expected_share_refs: BTreeSet<EventId> =
        [share0_outcome.inner_event_id, share1_outcome.inner_event_id]
            .into_iter()
            .collect();

    let mut available_peers = BTreeSet::new();
    let mut winning_refs = None;
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while available_peers.len() < 2 {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for RecoveryAvailable on both peers")
            .expect("recovery event stream closed");
        match event {
            RecoveryLobbyEvent::RecoveryAvailable(recovered) => {
                assert_eq!(recovered.access_structure_ref, expected_asref);
                let got_refs: BTreeSet<EventId> =
                    recovered.winning_share_refs.iter().copied().collect();
                assert_eq!(got_refs, expected_share_refs);
                winning_refs = Some(recovered.winning_share_refs);
                available_peers.insert(idx);
            }
            RecoveryLobbyEvent::StateChanged(..) => {}
            other => {
                panic!(
                    "unexpected event on peer {idx} while waiting for RecoveryAvailable: {other:?}"
                );
            }
        }
    }
    let winning_refs = winning_refs.expect("recoverable winning share references");

    // Joiner and outsider each send CancelLobby, Finish with valid recoverable share references,
    // and Finish with an unknown share reference. All six must be ignored without emitting
    // Finished, FinishVerificationFailed, or Cancelled.
    joiner_handle.cancel_lobby().await.unwrap();
    joiner_handle.finish(winning_refs.clone()).await.unwrap();
    joiner_handle
        .finish(vec![EventId([0x99; 32])])
        .await
        .unwrap();

    let raw_sender = connect_client(&relay_url).await;
    for msg in [
        RecoveryLobbyMessage::CancelLobby,
        RecoveryLobbyMessage::Finish {
            share_refs: winning_refs,
        },
        RecoveryLobbyMessage::Finish {
            share_refs: vec![EventId([0x88; 32])],
        },
        // Outsider Presence travels over the same relay stream strictly after the unauthorized controls.
        RecoveryLobbyMessage::Presence,
    ] {
        let inner = ChannelMessageDraft::app(KIND_FROSTSNAP_RECOVERY_LOBBY, &msg, vec![])
            .unwrap()
            .prepare(&outsider_keys)
            .await
            .unwrap();
        raw_sender
            .send_event(&wrap_inner_event(&channel_keys, &inner))
            .await
            .unwrap();
    }

    // Joiner Leave orders behind Joiner's unauthorized messages on Leader's subscription.
    joiner_handle.leave().await.unwrap();

    let after_unauthorized =
        wait_for_recovery_states(&mut rx, 2, "barriers after unauthorized controls", |ss| {
            ss.iter().all(|s| {
                s.as_ref().is_some_and(|st| {
                    st.participants.contains_key(&outsider_pk)
                        && st.participants.get(&joiner_pk).is_some_and(|p| p.left)
                })
            })
        })
        .await;
    for st in &after_unauthorized {
        let st = st.as_ref().unwrap();
        assert!(!st.cancelled, "non-leader CancelLobby must be ignored");
        assert!(st.finished.is_none(), "non-leader Finish must be ignored");
    }

    // Leader publishing Finish with unknown share event ids triggers FinishVerificationFailed on
    // both peers, once each has held the Finish and looked for the shares.
    leader_handle
        .finish(vec![EventId([0x77; 32]), EventId([0x78; 32])])
        .await
        .unwrap();
    let mut held_peers = [false, false];
    let mut failed_peers = [false, false];
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !failed_peers.iter().all(|v| *v) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for FinishVerificationFailed")
            .expect("recovery event stream closed");
        match event {
            RecoveryLobbyEvent::StateChanged(snapshot)
                if snapshot
                    .state
                    .pending_finish
                    .as_ref()
                    .is_some_and(|pending| pending.missing == 2) =>
            {
                held_peers[idx] = true;
            }
            RecoveryLobbyEvent::FinishVerificationFailed => {
                assert!(
                    held_peers[idx],
                    "peer {idx} failed before it held the Finish"
                );
                failed_peers[idx] = true;
            }
            RecoveryLobbyEvent::Finished(..) => {
                panic!("Finish referencing an unknown share must not verify");
            }
            RecoveryLobbyEvent::Cancelled { .. } => {
                panic!("Finish referencing an unknown share must not cancel the lobby");
            }
            _ => {}
        }
    }

    // Leader publishing CancelLobby aborts the lobby for both participants.
    leader_handle.cancel_lobby().await.unwrap();
    let mut cancelled_peers = [false, false];
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !cancelled_peers.iter().all(|v| *v) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for RecoveryLobbyEvent::Cancelled")
            .expect("recovery event stream closed");
        match event {
            RecoveryLobbyEvent::Cancelled {
                reason: frostsnap_nostr::recovery::RecoveryCancelReason::LeaderCancelled,
            } => cancelled_peers[idx] = true,
            RecoveryLobbyEvent::Finished(..) | RecoveryLobbyEvent::FinishVerificationFailed => {
                panic!(
                    "unexpected finish outcome during leader CancelLobby on peer {idx}: {event:?}"
                );
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn recovery_lobby_buffers_pre_creation_events_deduplicates_replays_and_tracks_rejoin() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();

    let leader_keys = Keys::generate();
    let joiner_keys = Keys::generate();
    let other_leader_keys = Keys::generate();
    let lobby_invite = LobbyInvite {
        secret: ChannelSecret([0xB1; 16]),
        host: leader_keys.public_key().into(),
    };
    let other_invite = LobbyInvite {
        secret: ChannelSecret([0xB2; 16]),
        host: other_leader_keys.public_key().into(),
    };
    let lobby_keys = lobby_invite.channel_keys();
    let joiner_pk: PublicKey = joiner_keys.public_key().into();

    let (event_tx, mut rx) = mpsc::unbounded_channel();
    let shared_joiner_client = connect_client(&relay_url).await;

    // Start the joiner before any ChannelCreation exists on the relay so events hit pre_gate_buffer.
    let joiner_handle = RecoveryLobbyClient::new(lobby_invite.clone())
        .with_fingerprint(TEST_FINGERPRINT)
        .run(
            shared_joiner_client.clone(),
            imported_identity(&joiner_keys),
            None,
            IndexedRecoverySink {
                index: 1,
                tx: event_tx.clone(),
            },
        )
        .await
        .unwrap();

    // Start a second lobby on the same Client and publish a share there to verify channel isolation.
    let other_leader_id = imported_identity(&other_leader_keys);
    let other_builder = RecoveryLobbyClient::new(other_invite)
        .with_fingerprint(TEST_FINGERPRINT)
        .with_metadata(RecoveryChannelMetadata {
            key_name: "other-lobby".into(),
            purpose: KeyPurpose::Test,
            threshold_hint: Some(2),
        });
    let other_init = other_builder
        .build_creation_event(&other_leader_id)
        .await
        .unwrap();
    let other_handle = other_builder
        .run(
            shared_joiner_client,
            other_leader_id,
            Some(other_init),
            IndexedRecoverySink {
                index: 2,
                tx: event_tx.clone(),
            },
        )
        .await
        .unwrap();
    other_handle
        .post_share(sample_share_post(9, 9, "wrong-channel-device"))
        .await
        .unwrap();

    // Joiner posts Presence and Share before leader publishes ChannelCreation, then a re-wrapped copy is injected.
    joiner_handle.announce_presence().await.unwrap();
    let first_share = joiner_handle
        .post_share(sample_share_post(1, 4, "joiner-first"))
        .await
        .unwrap();

    let raw_client = connect_client(&relay_url).await;
    let outers = raw_client
        .fetch_events(
            Filter::new()
                .custom_tag(
                    SingleLetterTag::lowercase(Alphabet::H),
                    lobby_keys.channel_id_hex(),
                )
                .kind(Kind::Custom(4)),
            Duration::from_secs(5),
        )
        .await
        .unwrap();
    let inner_share = outers
        .iter()
        .map(|outer| decrypt_outer_event(outer, &lobby_keys))
        .find(|inner| EventId::from(inner.id) == first_share.inner_event_id)
        .expect("joiner's first share must be on MockRelay");
    raw_client
        .send_event(&wrap_inner_event(&lobby_keys, &inner_share))
        .await
        .unwrap();

    // The leader publishes ChannelCreation and releases the joiner's pre-gate buffer.
    let leader_id = imported_identity(&leader_keys);
    let leader_builder = RecoveryLobbyClient::new(lobby_invite)
        .with_fingerprint(TEST_FINGERPRINT)
        .with_metadata(RecoveryChannelMetadata {
            key_name: "delayed-leader".into(),
            purpose: KeyPurpose::Test,
            threshold_hint: Some(2),
        });
    let init_event = leader_builder
        .build_creation_event(&leader_id)
        .await
        .unwrap();
    let _leader_handle = leader_builder
        .run(
            connect_client(&relay_url).await,
            leader_id,
            Some(init_event),
            IndexedRecoverySink {
                index: 0,
                tx: event_tx,
            },
        )
        .await
        .unwrap();

    let unlocked = wait_for_recovery_states(&mut rx, 2, "pre-gate drain", |ss| {
        ss.iter()
            .all(|s| s.as_ref().is_some_and(|st| st.shares.len() == 1))
    })
    .await;
    for st in &unlocked {
        let st = st.as_ref().unwrap();
        assert_eq!(st.metadata.key_name, "delayed-leader");
        assert_eq!(st.shares.len(), 1, "replayed share must be deduplicated");
        assert_eq!(st.shares[0].post.device_name, "joiner-first");
        assert!(
            st.shares
                .iter()
                .all(|obs| obs.post.device_name != "wrong-channel-device"),
            "other lobby's share leaked across channels",
        );
    }

    // Joiner leaves (marking left = true) and then posts a second share (clearing left back to false).
    joiner_handle.leave().await.unwrap();
    wait_for_recovery_states(&mut rx, 2, "joiner leave", |ss| {
        ss.iter().all(|s| {
            s.as_ref().is_some_and(|st| {
                st.participants
                    .get(&joiner_pk)
                    .is_some_and(|info| info.left)
            })
        })
    })
    .await;

    joiner_handle
        .post_share(sample_share_post(2, 5, "joiner-returned"))
        .await
        .unwrap();
    let rejoined = wait_for_recovery_states(&mut rx, 2, "joiner return", |ss| {
        ss.iter().all(|s| {
            s.as_ref().is_some_and(|st| {
                st.shares.len() == 2
                    && st
                        .participants
                        .get(&joiner_pk)
                        .is_some_and(|info| !info.left && info.posted_shares.len() == 2)
            })
        })
    })
    .await;
    for st in &rejoined {
        assert_eq!(st.as_ref().unwrap().shares.len(), 2);
    }
}

#[tokio::test]
async fn malformed_recovery_creation_metadata_cancels_lobby() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let leader_keys = Keys::generate();
    let (event_tx, mut rx) = mpsc::unbounded_channel();

    // A channel whose creation event carries malformed RecoveryChannelMetadata emits Cancelled immediately.
    let corrupt_invite = LobbyInvite {
        secret: ChannelSecret([0xB3; 16]),
        host: leader_keys.public_key().into(),
    };
    let bad_init = EventBuilder::new(Kind::ChannelCreation, "!!!corrupt-metadata!!!")
        .build(leader_keys.public_key())
        .sign_with_keys(&leader_keys)
        .unwrap();
    let _corrupt_handle = RecoveryLobbyClient::new(corrupt_invite)
        .run(
            connect_client(&relay_url).await,
            imported_identity(&leader_keys),
            Some(bad_init),
            IndexedRecoverySink {
                index: 0,
                tx: event_tx,
            },
        )
        .await
        .unwrap();

    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (_idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for corrupt metadata Cancelled")
            .expect("recovery event stream closed");
        if matches!(
            event,
            RecoveryLobbyEvent::Cancelled {
                reason: frostsnap_nostr::recovery::RecoveryCancelReason::MalformedMetadata
            }
        ) {
            break;
        }
    }
}

#[test]
fn frostsnap_invite_links_round_trip_and_reject_malformed_inputs() {
    let secret = ChannelSecret([0x5C; 16]);
    let host = Keys::generate().public_key();
    let invite = LobbyInvite {
        secret: secret.clone(),
        host: host.into(),
    };
    let wallet = WalletInvite {
        secret,
        creation_event_id: EventId([0x31; 32]),
    };

    // Wallet channel, keygen lobby, and recovery lobby links each round-trip only under their own scheme.
    let channel_link = wallet.link();
    let keygen_link = invite.keygen_link();
    let recovery_link = RecoveryLobbyClient::new(invite.clone()).invite_link();
    assert_eq!(recovery_link, invite.recovery_link());

    assert_eq!(parse_frostsnap_link(&channel_link).unwrap(), wallet);
    assert_eq!(parse_keygen_link(&keygen_link).unwrap(), invite);
    assert_eq!(parse_recovery_link(&recovery_link).unwrap(), invite);

    // Cross-scheme links, malformed hex, and wrong secret lengths fail parsing.
    assert!(parse_keygen_link(&channel_link).is_err());
    assert!(parse_recovery_link(&keygen_link).is_err());
    assert!(parse_frostsnap_link(&recovery_link).is_err());
    assert!(parse_keygen_link("frostsnap://keygen/not-hex-at-all!!").is_err());
    let host_hex = host.to_hex();
    assert!(parse_keygen_link(&format!(
        "frostsnap://keygen/{}/{host_hex}",
        "aa".repeat(15)
    ))
    .is_err());
    assert!(parse_recovery_link(&format!(
        "frostsnap://recovery/{}/{host_hex}",
        "bb".repeat(17)
    ))
    .is_err());

    // A link with the secret alone, a host that isn't a point, or anything after the second
    // segment fails too.
    assert_eq!(
        parse_keygen_link(&format!("frostsnap://keygen/{}", "aa".repeat(16))),
        Err(InviteLinkError::Legacy)
    );
    assert_eq!(
        parse_frostsnap_link(&format!("frostsnap://channel/{}", "aa".repeat(16))),
        Err(InviteLinkError::Legacy)
    );
    assert_eq!(
        parse_keygen_link(&format!(
            "frostsnap://keygen/{}/{}",
            "aa".repeat(16),
            "11".repeat(32)
        )),
        Err(InviteLinkError::NotAPoint)
    );
    assert!(parse_keygen_link(&format!("{keygen_link}/x")).is_err());
}

#[test]
fn participant_shares_map_positional_indices_and_reject_unknown_devices() {
    let dev1 = test_device_id(1);
    let dev2 = test_device_id(2);
    let dev3 = test_device_id(3);
    let unknown_dev = test_device_id(0xFF);
    let pk_a = PublicKey([0xAA; 32]);
    let pk_b = PublicKey([0xBB; 32]);

    // ParticipantShares::from_device_lists maps 1-based positional indices and rejects unlisted devices.
    let shares = ParticipantShares::from_device_lists(
        &[(pk_a, vec![dev3, dev1]), (pk_b, vec![dev2])],
        &[dev1, dev2, dev3],
    )
    .unwrap();
    assert_eq!(
        shares[0].share_indices,
        vec![
            ShareIndex::from(core::num::NonZeroU32::new(3).unwrap()),
            ShareIndex::from(core::num::NonZeroU32::new(1).unwrap()),
        ]
    );
    assert_eq!(
        shares[1].share_indices,
        vec![ShareIndex::from(core::num::NonZeroU32::new(2).unwrap())]
    );
    let err = ParticipantShares::from_device_lists(&[(pk_a, vec![unknown_dev])], &[dev1])
        .expect_err("unlisted device must fail");
    assert!(matches!(
        err,
        ParticipantSharesError::UnknownDevice { device_id } if device_id == unknown_dev
    ));
}

#[test]
fn keygen_id_uses_first_sixteen_bytes_of_event_id() {
    let mut raw_id = [0u8; 32];
    for (i, byte) in raw_id.iter_mut().enumerate() {
        *byte = i as u8;
    }
    let keygen_id = KeygenId::from(EventId(raw_id));
    assert_eq!(&keygen_id.0[..], &raw_id[..16]);
}

#[test]
fn nostr_identities_and_nsecs_round_trip_and_reject_invalid_keys() {
    // Nsec and NostrIdentity reject invalid bech32 and npub strings while round-tripping valid identities.
    assert!(Nsec::parse("not-a-bech32-key".into()).is_err());
    let keys = Keys::generate();
    let npub = keys.public_key().to_bech32().unwrap();
    assert!(
        Nsec::parse(npub.clone()).is_err(),
        "public npub string must not parse as a secret Nsec"
    );
    assert!(serde_json::from_str::<Nsec>(&format!("{npub:?}")).is_err());

    let generated = NostrIdentity::Generated {
        nsec: Nsec::generate(),
        name: "Alice".into(),
        created_at: 1_700_000_000,
    };
    let generated_pk = generated.public_key().unwrap();
    assert!(generated_pk.to_npub().starts_with("npub1"));
    let in_channel = generated.in_channel_profile().unwrap();
    assert_eq!(in_channel.pubkey, Some(generated_pk));
    assert_eq!(in_channel.name.as_deref(), Some("Alice"));

    let gen_json = serde_json::to_string(&generated).unwrap();
    assert_eq!(
        serde_json::from_str::<NostrIdentity>(&gen_json).unwrap(),
        generated
    );

    let imported = imported_identity(&keys);
    assert!(imported.in_channel_profile().is_none());
    let imp_json = serde_json::to_string(&imported).unwrap();
    assert_eq!(
        serde_json::from_str::<NostrIdentity>(&imp_json).unwrap(),
        imported
    );

    let tampered_json = gen_json.replace(
        generated
            .keys()
            .unwrap()
            .secret_key()
            .to_bech32()
            .unwrap()
            .as_str(),
        "nsec1invalid",
    );
    assert!(
        serde_json::from_str::<NostrIdentity>(&tampered_json).is_err(),
        "corrupt stored nsec must fail NostrIdentity deserialization"
    );
}

/// Wraps `inner` for the lobby in an outer event dated `created_at`, signed by a fresh key.
fn outer_event_at(channel_keys: &ChannelKeys, inner: &Event, created_at: Timestamp) -> Event {
    let inner_json = serde_json::to_string(inner).unwrap();
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let encrypted = v2::encrypt_to_bytes(&conversation_key, inner_json.as_bytes()).unwrap();
    EventBuilder::new(Kind::Custom(4), BASE64.encode(encrypted))
        .custom_created_at(created_at)
        .tag(Tag::custom(
            TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
            vec![channel_keys.channel_id_hex()],
        ))
        .sign_with_keys(&Keys::generate())
        .unwrap()
}

async fn lobby_message(keys: &Keys, msg: &RecoveryLobbyMessage, at: Timestamp) -> Event {
    ChannelMessageDraft::app(KIND_FROSTSNAP_RECOVERY_LOBBY, msg, vec![])
        .unwrap()
        .created_at(at)
        .prepare(keys)
        .await
        .unwrap()
}

fn share_message(share: &(DeviceId, ShareImage), name: &str) -> RecoveryLobbyMessage {
    RecoveryLobbyMessage::Share(SharePost {
        device_id: share.0,
        device_name: name.into(),
        device_kind: DeviceKind::Frostsnap,
        share_image: share.1,
        needs_consolidation: false,
        third_party: None,
    })
}

/// Waits for peer `index` to finish on `expected` with no failure on the way, and returns every
/// pending Finish its state reported before then.
async fn wait_for_finished(
    rx: &mut mpsc::UnboundedReceiver<(usize, RecoveryLobbyEvent)>,
    index: usize,
    expected: AccessStructureRef,
) -> Vec<PendingFinish> {
    let mut pending = Vec::new();
    tokio::time::timeout(EVENT_TIMEOUT, async {
        loop {
            match rx.recv().await {
                Some((i, event)) if i == index => match event {
                    RecoveryLobbyEvent::StateChanged(snapshot) => {
                        pending.extend(snapshot.state.pending_finish);
                    }
                    RecoveryLobbyEvent::Finished(finished, ..) => {
                        assert_eq!(finished.access_structure_ref, expected);
                        break;
                    }
                    RecoveryLobbyEvent::FinishVerificationFailed => {
                        panic!("peer {index} failed to verify the Finish")
                    }
                    RecoveryLobbyEvent::Cancelled { .. } => panic!("peer {index} cancelled"),
                    _ => {}
                },
                Some(_) => {}
                None => panic!("recovery event stream closed"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("peer {index} never finished"));
    pending
}

fn recovery_metadata(name: &str) -> RecoveryChannelMetadata {
    RecoveryChannelMetadata {
        key_name: name.into(),
        purpose: KeyPurpose::Test,
        threshold_hint: Some(2),
    }
}

#[tokio::test]
async fn backdated_non_leader_creation_event_cannot_finish_or_cancel() {
    let (asref, shares) = build_recoverable_shares(2, 2, [43u8; 32]);
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let (leader, joiner, attacker) = (Keys::generate(), Keys::generate(), Keys::generate());
    let invite = LobbyInvite {
        secret: ChannelSecret([0xA9; 16]),
        host: leader.public_key().into(),
    };
    let channel_keys = invite.channel_keys();

    // The attacker holds the link. It posts a creation event a minute older than anything the
    // leader sends, then a CancelLobby and a Finish.
    let now = Timestamp::now().as_secs();
    let forged_creation = RecoveryLobbyClient::new(invite.clone())
        .with_metadata(recovery_metadata("forged"))
        .build_creation_event(&imported_identity(&attacker))
        .await
        .unwrap();
    let forged_cancel = lobby_message(
        &attacker,
        &RecoveryLobbyMessage::CancelLobby,
        Timestamp::from_secs(now - 59),
    )
    .await;
    let forged_finish = lobby_message(
        &attacker,
        &RecoveryLobbyMessage::Finish {
            share_refs: vec![EventId([0x99; 32]), EventId([0x98; 32])],
        },
        Timestamp::from_secs(now - 58),
    )
    .await;
    let poster = connect_client(&relay_url).await;
    for (inner, ago) in [
        (&forged_creation, 60),
        (&forged_cancel, 59),
        (&forged_finish, 58),
    ] {
        let outer = outer_event_at(&channel_keys, inner, Timestamp::from_secs(now - ago));
        assert!(!poster.send_event(&outer).await.unwrap().success.is_empty());
    }

    // The leader and a joiner open the lobby after the forgeries.
    let (tx, mut rx) = mpsc::unbounded_channel();
    let leader_builder = RecoveryLobbyClient::new(invite.clone())
        .with_fingerprint(TEST_FINGERPRINT)
        .with_metadata(recovery_metadata("real"));
    let creation = leader_builder
        .build_creation_event(&imported_identity(&leader))
        .await
        .unwrap();
    let leader_handle = leader_builder
        .run(
            connect_client(&relay_url).await,
            imported_identity(&leader),
            Some(creation),
            IndexedRecoverySink {
                index: 0,
                tx: tx.clone(),
            },
        )
        .await
        .unwrap();
    let joiner_handle = RecoveryLobbyClient::new(invite)
        .with_fingerprint(TEST_FINGERPRINT)
        .run(
            connect_client(&relay_url).await,
            imported_identity(&joiner),
            None,
            IndexedRecoverySink { index: 1, tx },
        )
        .await
        .unwrap();
    joiner_handle.announce_presence().await.unwrap();
    let states = wait_for_recovery_states(&mut rx, 2, "both members", |states| {
        states
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.participants.len() == 2))
    })
    .await;
    for state in states.iter().flatten() {
        assert_eq!(state.leader, PublicKey::from(leader.public_key()));
        assert!(!state.cancelled);
        assert_eq!(state.metadata.key_name, "real");
    }

    // The real leader still finishes the recovery.
    let s1 = leader_handle
        .post_share(match share_message(&shares[0], "leader-dev") {
            RecoveryLobbyMessage::Share(post) => post,
            _ => unreachable!(),
        })
        .await
        .unwrap();
    let s2 = joiner_handle
        .post_share(match share_message(&shares[1], "joiner-dev") {
            RecoveryLobbyMessage::Share(post) => post,
            _ => unreachable!(),
        })
        .await
        .unwrap();
    leader_handle
        .finish(vec![s1.inner_event_id, s2.inner_event_id])
        .await
        .unwrap();
    wait_for_finished(&mut rx, 1, asref).await;
}

#[tokio::test]
async fn restart_with_same_second_finish_before_shares_finishes() {
    let (asref, shares) = build_recoverable_shares(2, 2, [44u8; 32]);
    let (leader, joiner) = (Keys::generate(), Keys::generate());
    let invite = LobbyInvite {
        secret: ChannelSecret([0xAA; 16]),
        host: leader.public_key().into(),
    };
    let channel_keys = invite.channel_keys();
    // The lobby ignores a leader's Finish no newer than its creation event, which the leader
    // signs now.
    let start = Timestamp::now().as_secs();
    let at = |offset: u64| Timestamp::from_secs(start + offset);

    let creation = RecoveryLobbyClient::new(invite.clone())
        .with_metadata(recovery_metadata("restart"))
        .build_creation_event(&imported_identity(&leader))
        .await
        .unwrap();
    let share1 = lobby_message(&leader, &share_message(&shares[0], "d-1"), at(5)).await;
    let share2 = lobby_message(&joiner, &share_message(&shares[1], "d-2"), at(5)).await;
    let finish = lobby_message(
        &leader,
        &RecoveryLobbyMessage::Finish {
            share_refs: vec![share1.id.into(), share2.id.into()],
        },
        at(5),
    )
    .await;
    let share_outers = [
        outer_event_at(&channel_keys, &share1, at(5)),
        outer_event_at(&channel_keys, &share2, at(5)),
    ];
    // The replay takes events in one second highest id first, so the Finish comes before both
    // shares.
    let highest_share = share_outers.iter().map(|outer| outer.id).max().unwrap();
    let finish_outer = loop {
        let outer = outer_event_at(&channel_keys, &finish, at(5));
        if outer.id > highest_share {
            break outer;
        }
    };

    // The relay is empty, so everything comes from the database.
    let relay = MockRelay::run().await.unwrap();
    let client = connect_client(&relay.url().await.to_string()).await;
    let database = client.database();
    database
        .save_event(&outer_event_at(&channel_keys, &creation, at(0)))
        .await
        .unwrap();
    for outer in share_outers.iter().chain([&finish_outer]) {
        database.save_event(outer).await.unwrap();
    }

    let (tx, mut rx) = mpsc::unbounded_channel();
    let _joiner = RecoveryLobbyClient::new(invite)
        .with_fingerprint(TEST_FINGERPRINT)
        .run(
            client,
            imported_identity(&joiner),
            None,
            IndexedRecoverySink { index: 1, tx },
        )
        .await
        .unwrap();
    let pending = wait_for_finished(&mut rx, 1, asref).await;
    // The joiner held the Finish until both shares arrived.
    assert_eq!(pending.first().map(|p| p.missing), Some(2));
}

#[tokio::test]
async fn held_finish_fetches_a_share_the_subscription_missed() {
    let (asref, shares) = build_recoverable_shares(2, 2, [45u8; 32]);
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let (leader, joiner, bob) = (Keys::generate(), Keys::generate(), Keys::generate());
    let invite = LobbyInvite {
        secret: ChannelSecret([0xAB; 16]),
        host: leader.public_key().into(),
    };
    let channel_keys = invite.channel_keys();

    let (tx, mut rx) = mpsc::unbounded_channel();
    let leader_builder = RecoveryLobbyClient::new(invite.clone())
        .with_fingerprint(TEST_FINGERPRINT)
        .with_metadata(recovery_metadata("missed"));
    let creation = leader_builder
        .build_creation_event(&imported_identity(&leader))
        .await
        .unwrap();
    let leader_handle = leader_builder
        .run(
            connect_client(&relay_url).await,
            imported_identity(&leader),
            Some(creation),
            IndexedRecoverySink {
                index: 0,
                tx: tx.clone(),
            },
        )
        .await
        .unwrap();
    let joiner_client = connect_client(&relay_url).await;
    let _joiner = RecoveryLobbyClient::new(invite)
        .with_fingerprint(TEST_FINGERPRINT)
        .run(
            joiner_client.clone(),
            imported_identity(&joiner),
            None,
            IndexedRecoverySink { index: 1, tx },
        )
        .await
        .unwrap();
    // The joiner finishes its start-up replay first.
    tokio::time::sleep(Duration::from_secs(1)).await;

    let s1 = leader_handle
        .post_share(match share_message(&shares[0], "leader-dev") {
            RecoveryLobbyMessage::Share(post) => post,
            _ => unreachable!(),
        })
        .await
        .unwrap();
    // Bob's share reaches the relay, but the joiner's database already holds it, so the live
    // subscription never hands it to the lobby.
    let s2 = lobby_message(
        &bob,
        &share_message(&shares[1], "bob-dev"),
        Timestamp::now(),
    )
    .await;
    let s2_outer = outer_event_at(&channel_keys, &s2, Timestamp::now());
    joiner_client
        .database()
        .save_event(&s2_outer)
        .await
        .unwrap();
    let poster = connect_client(&relay_url).await;
    assert!(!poster
        .send_event(&s2_outer)
        .await
        .unwrap()
        .success
        .is_empty());

    leader_handle
        .finish(vec![s1.inner_event_id, s2.id.into()])
        .await
        .unwrap();
    let pending = wait_for_finished(&mut rx, 1, asref).await;
    // The joiner held the Finish for Bob's share and found it with a lookup.
    assert_eq!(pending.last().map(|p| p.missing), Some(1));
}

#[tokio::test]
async fn off_curve_device_id_share_is_ignored_and_honest_shares_finish() {
    let (asref, shares) = build_recoverable_shares(2, 2, [46u8; 32]);
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let (leader, joiner, attacker) = (Keys::generate(), Keys::generate(), Keys::generate());
    let invite = LobbyInvite {
        secret: ChannelSecret([0xAC; 16]),
        host: leader.public_key().into(),
    };
    let channel_keys = invite.channel_keys();

    let (tx, mut rx) = mpsc::unbounded_channel();
    let leader_builder = RecoveryLobbyClient::new(invite.clone())
        .with_fingerprint(TEST_FINGERPRINT)
        .with_metadata(recovery_metadata("off-curve"));
    let creation = leader_builder
        .build_creation_event(&imported_identity(&leader))
        .await
        .unwrap();
    let leader_handle = leader_builder
        .run(
            connect_client(&relay_url).await,
            imported_identity(&leader),
            Some(creation),
            IndexedRecoverySink {
                index: 0,
                tx: tx.clone(),
            },
        )
        .await
        .unwrap();
    let joiner_handle = RecoveryLobbyClient::new(invite)
        .with_fingerprint(TEST_FINGERPRINT)
        .run(
            connect_client(&relay_url).await,
            imported_identity(&joiner),
            None,
            IndexedRecoverySink { index: 1, tx },
        )
        .await
        .unwrap();

    // Wait until both peers have processed the creation event.
    joiner_handle.announce_presence().await.unwrap();
    wait_for_recovery_states(&mut rx, 2, "initial presence", |states| {
        states
            .iter()
            .all(|s| s.as_ref().is_some_and(|st| st.participants.len() == 2))
    })
    .await;

    // An attacker posts the second share's real image under a 0x02 device id whose x isn't on
    // secp256k1, since 5³ + 7 has no square root mod p.
    let mut off_curve = [0u8; 33];
    off_curve[0] = 0x02;
    off_curve[32] = 5;
    let bad_device_id = DeviceId(off_curve);
    assert!(bad_device_id.try_pubkey().is_none());

    let bad_share = lobby_message(
        &attacker,
        &RecoveryLobbyMessage::Share(SharePost {
            device_id: bad_device_id,
            device_name: "off-curve".into(),
            device_kind: DeviceKind::Frostsnap,
            share_image: shares[1].1,
            needs_consolidation: false,
            third_party: None,
        }),
        Timestamp::now(),
    )
    .await;
    let raw_sender = connect_client(&relay_url).await;
    assert!(!raw_sender
        .send_event(&wrap_inner_event(&channel_keys, &bad_share))
        .await
        .unwrap()
        .success
        .is_empty());

    // Send a Presence strictly after the bad Share so receiving that Presence proves both peers
    // already processed the bad Share.
    let barrier = lobby_message(&attacker, &RecoveryLobbyMessage::Presence, Timestamp::now()).await;
    assert!(!raw_sender
        .send_event(&wrap_inner_event(&channel_keys, &barrier))
        .await
        .unwrap()
        .success
        .is_empty());

    let attacker_pk: PublicKey = attacker.public_key().into();
    let after_bad = wait_for_recovery_states(&mut rx, 2, "attacker presence barrier", |states| {
        states.iter().all(|s| {
            s.as_ref()
                .is_some_and(|st| st.participants.contains_key(&attacker_pk))
        })
    })
    .await;
    for state in after_bad.iter().flatten() {
        assert!(
            state.shares.is_empty(),
            "off-curve device id Share must be ignored"
        );
    }

    // Honest peers still post their shares and finish the recovery.
    let s1 = leader_handle
        .post_share(match share_message(&shares[0], "leader-dev") {
            RecoveryLobbyMessage::Share(post) => post,
            _ => unreachable!(),
        })
        .await
        .unwrap();
    let s2 = joiner_handle
        .post_share(match share_message(&shares[1], "joiner-dev") {
            RecoveryLobbyMessage::Share(post) => post,
            _ => unreachable!(),
        })
        .await
        .unwrap();
    leader_handle
        .finish(vec![s1.inner_event_id, s2.inner_event_id])
        .await
        .unwrap();
    let mut finished_peers = [false, false];
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !finished_peers.iter().all(|v| *v) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for Finished on both peers")
            .expect("recovery event stream closed");
        match event {
            RecoveryLobbyEvent::Finished(finished, ..) => {
                assert_eq!(finished.access_structure_ref, asref);
                finished_peers[idx] = true;
            }
            RecoveryLobbyEvent::FinishVerificationFailed => {
                panic!("peer {idx} failed to verify the honest Finish");
            }
            RecoveryLobbyEvent::Cancelled { .. } => {
                panic!("peer {idx} cancelled unexpectedly");
            }
            _ => {}
        }
    }
}
