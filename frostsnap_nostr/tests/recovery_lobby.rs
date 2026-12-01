//! Integration tests exercise `RecoveryLobbyClient`, `RecoveryLobbyHandle`, frostsnap URI link
//! parsing, `ParticipantShares`, `EventId` to `KeygenId` conversion, and `NostrIdentity` validation.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use frostsnap_coordinator::Sink;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::schnorr_fun::frost::{ShareImage, ShareIndex};
use frostsnap_core::schnorr_fun::fun::{KeyPair, Scalar};
use frostsnap_core::test::TEST_FINGERPRINT;
use frostsnap_core::{DeviceId, KeygenId};
use frostsnap_nostr::channel::{
    parse_frostsnap_link, parse_keygen_link, parse_recovery_link, ChannelKeys, ChannelSecret,
    InviteLinkError, LobbyInvite, ParticipantShares, ParticipantSharesError, WalletInvite,
};
use frostsnap_nostr::channel_runner::{ChannelMessageDraft, NostrProfile};
use frostsnap_nostr::keygen::DeviceKind;
use frostsnap_nostr::recovery::{
    RecoveryChannelMetadata, RecoveryLobbyClient, RecoveryLobbyEvent, RecoveryLobbyMessage,
    RecoveryLobbyState, SharePost, KIND_FROSTSNAP_RECOVERY_LOBBY,
};
use frostsnap_nostr::{EventId, NostrIdentity, Nsec, PublicKey, ToBech32};
use nostr_relay_builder::prelude::*;
use nostr_sdk::nips::nip44::v2::{self, ConversationKey};
use nostr_sdk::prelude::{MemoryDatabase, MemoryDatabaseOptions};
use nostr_sdk::{
    Alphabet, Client, Event, EventBuilder, Filter, Keys, Kind, SingleLetterTag, Tag, TagKind,
};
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

fn sample_share_post(index: u32, scalar_byte: u8, name: &str) -> SharePost {
    let mut bytes = [0u8; 32];
    bytes[31] = scalar_byte;
    let scalar = Scalar::from_bytes(bytes).unwrap().non_zero().unwrap();
    let point = KeyPair::new(scalar).public_key().mark_zero();
    SharePost {
        device_id: DeviceId([scalar_byte; 33]),
        device_name: name.to_string(),
        device_kind: DeviceKind::Frostsnap,
        share_image: ShareImage {
            index: ShareIndex::from(core::num::NonZeroU32::new(index).unwrap()),
            image: point,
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
        if let RecoveryLobbyEvent::StateChanged(snapshot) = event {
            if idx < n {
                latest[idx] = Some(snapshot.state);
            }
        }
    }
    latest
}

#[tokio::test]
async fn non_leader_and_outsider_controls_are_ignored_while_leader_cancel_aborts_recovery() {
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

    // Joiner attempts non-leader CancelLobby and Finish, and an outsider injects both as well.
    joiner_handle.cancel_lobby().await.unwrap();
    joiner_handle
        .finish(vec![EventId([0x99; 32])])
        .await
        .unwrap();

    let raw_sender = connect_client(&relay_url).await;
    for msg in [
        RecoveryLobbyMessage::CancelLobby,
        RecoveryLobbyMessage::Finish {
            share_refs: vec![EventId([0x88; 32])],
        },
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

    // Joiner posts a sentinel share so both peers emit a snapshot after all four unauthorized messages.
    let share_outcome = joiner_handle
        .post_share(sample_share_post(1, 3, "joiner-dev"))
        .await
        .unwrap();
    let after_unauthorized = wait_for_recovery_states(
        &mut rx,
        2,
        "sentinel share after unauthorized controls",
        |ss| {
            ss.iter().all(|s| {
                s.as_ref().is_some_and(|st| {
                    st.shares
                        .iter()
                        .any(|obs| obs.event_id == share_outcome.inner_event_id)
                })
            })
        },
    )
    .await;
    for st in &after_unauthorized {
        let st = st.as_ref().unwrap();
        assert!(!st.cancelled, "non-leader CancelLobby must be ignored");
        assert!(st.finished.is_none(), "non-leader Finish must be ignored");
    }

    // Leader publishing Finish with an unknown share event id triggers FinishVerificationFailed on both peers.
    leader_handle
        .finish(vec![EventId([0x77; 32])])
        .await
        .unwrap();
    let mut failed_peers = [false, false];
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    while !failed_peers.iter().all(|v| *v) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for FinishVerificationFailed")
            .expect("recovery event stream closed");
        match event {
            RecoveryLobbyEvent::FinishVerificationFailed => failed_peers[idx] = true,
            RecoveryLobbyEvent::Finished(..) => {
                panic!("Finish referencing an unknown share must not verify");
            }
            _ => {}
        }
    }

    // Leader publishing CancelLobby aborts the lobby for both participants.
    leader_handle.cancel_lobby().await.unwrap();
    let mut cancelled_peers = [false, false];
    while !cancelled_peers.iter().all(|v| *v) {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for RecoveryLobbyEvent::Cancelled")
            .expect("recovery event stream closed");
        if matches!(
            event,
            RecoveryLobbyEvent::Cancelled {
                reason: frostsnap_nostr::recovery::RecoveryCancelReason::LeaderCancelled
            }
        ) {
            cancelled_peers[idx] = true;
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
    let other_keys = other_invite.channel_keys();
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
                tx: event_tx.clone(),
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
                index: 3,
                tx: event_tx,
            },
        )
        .await
        .unwrap();
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let (idx, event) = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for corrupt metadata Cancelled")
            .expect("recovery event stream closed");
        if idx == 3
            && matches!(
                event,
                RecoveryLobbyEvent::Cancelled {
                    reason: frostsnap_nostr::recovery::RecoveryCancelReason::MalformedMetadata
                }
            )
        {
            break;
        }
    }
    let _ = other_keys;
}

#[test]
fn frostsnap_links_participant_shares_and_identities_validate_inputs() {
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

    // ParticipantShares::from_device_lists maps 1-based positional indices and rejects unlisted devices.
    let dev1 = DeviceId([0x01; 33]);
    let dev2 = DeviceId([0x02; 33]);
    let dev3 = DeviceId([0x03; 33]);
    let unknown_dev = DeviceId([0xFF; 33]);
    let pk_a = PublicKey([0xAA; 32]);
    let pk_b = PublicKey([0xBB; 32]);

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

    // KeygenId::from(EventId) takes the exact first 16 bytes of the StartKeygen EventId.
    let mut raw_id = [0u8; 32];
    for (i, byte) in raw_id.iter_mut().enumerate() {
        *byte = i as u8;
    }
    let keygen_id = KeygenId::from(EventId(raw_id));
    assert_eq!(&keygen_id.0[..], &raw_id[..16]);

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
