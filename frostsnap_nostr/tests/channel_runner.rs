//! Integration tests exercise `ChannelRunner` and `ChannelRunnerHandle` over `MockRelay`.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use bincode::error::DecodeError;
use frostsnap_nostr::channel::{ChannelKeys, ChannelSecret};
use frostsnap_nostr::channel_runner::{
    decode_bincode, ChannelInfraEvent, ChannelMessageDraft, ChannelRunner, ChannelRunnerEvent,
    ChannelRunnerHandle, MembersChange, NostrProfile,
};
use frostsnap_nostr::{EventId, NostrIdentity, Nsec, PublicKey, ToBech32};
use nostr_relay_builder::prelude::*;
use nostr_sdk::nips::nip44::v2::{self, ConversationKey};
use nostr_sdk::prelude::{
    Backend, DatabaseError, DatabaseEventStatus, Events, MemoryDatabase, MemoryDatabaseOptions,
    NostrDatabase, RelayPoolNotification, SaveEventStatus,
};
use nostr_sdk::{
    Alphabet, Client, Event, EventBuilder, Filter, Keys, Kind, Metadata, SingleLetterTag, Tag,
    TagKind, Timestamp,
};
use std::collections::HashSet;
use std::net::SocketAddr;
use std::time::Duration;
use tokio::sync::mpsc;

const EVENT_TIMEOUT: Duration = Duration::from_secs(10);
const TEST_APP_KIND: Kind = Kind::Custom(9001);

#[derive(Debug, Clone, PartialEq, Eq, bincode::Encode, bincode::Decode)]
struct SampleAppPayload {
    sequence: u32,
    label: String,
}

#[derive(Debug)]
struct RejectAllPolicy;

impl WritePolicy for RejectAllPolicy {
    fn admit_event<'a>(
        &'a self,
        _event: &'a Event,
        _addr: &'a SocketAddr,
    ) -> BoxedFuture<'a, PolicyResult> {
        Box::pin(async { PolicyResult::Reject("blocked: relay policy rejects writes".to_string()) })
    }
}

/// `NoDedupDatabase` never reports an event id as seen so multi-relay tests forward duplicate
/// outer notifications into `ChannelRunner` instead of filtering them inside `nostr_sdk`.
#[derive(Debug)]
struct NoDedupDatabase;

impl NostrDatabase for NoDedupDatabase {
    fn backend(&self) -> Backend {
        Backend::Memory
    }

    fn save_event<'a>(
        &'a self,
        _event: &'a Event,
    ) -> BoxedFuture<'a, Result<SaveEventStatus, DatabaseError>> {
        Box::pin(async { Ok(SaveEventStatus::Success) })
    }

    fn check_id<'a>(
        &'a self,
        _event_id: &'a nostr_sdk::EventId,
    ) -> BoxedFuture<'a, Result<DatabaseEventStatus, DatabaseError>> {
        Box::pin(async { Ok(DatabaseEventStatus::NotExistent) })
    }

    fn event_by_id<'a>(
        &'a self,
        _event_id: &'a nostr_sdk::EventId,
    ) -> BoxedFuture<'a, Result<Option<Event>, DatabaseError>> {
        Box::pin(async { Ok(None) })
    }

    fn count(&self, _filter: Filter) -> BoxedFuture<'_, Result<usize, DatabaseError>> {
        Box::pin(async { Ok(0) })
    }

    fn query(&self, filter: Filter) -> BoxedFuture<'_, Result<Events, DatabaseError>> {
        Box::pin(async move { Ok(Events::new(&filter)) })
    }

    fn delete(&self, _filter: Filter) -> BoxedFuture<'_, Result<(), DatabaseError>> {
        Box::pin(async { Ok(()) })
    }

    fn wipe(&self) -> BoxedFuture<'_, Result<(), DatabaseError>> {
        Box::pin(async { Ok(()) })
    }
}

fn generated_identity(keys: &Keys, name: &str) -> NostrIdentity {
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

async fn connect_memory_client(relay_url: &str) -> Client {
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

fn channel_outer_filter(channel_keys: &ChannelKeys) -> Filter {
    Filter::new()
        .custom_tag(
            SingleLetterTag::lowercase(Alphabet::H),
            channel_keys.channel_id_hex(),
        )
        .kind(Kind::Custom(4))
}

fn encrypt_inner_event_raw(inner_json: &str, shared_secret: [u8; 32]) -> String {
    let conversation_key = ConversationKey::new(shared_secret);
    let encrypted = v2::encrypt_to_bytes(&conversation_key, inner_json.as_bytes()).unwrap();
    BASE64.encode(encrypted)
}

fn wrap_outer_event(
    channel_id_hex: &str,
    encrypted_content: String,
    created_at: Option<Timestamp>,
) -> Event {
    let throwaway = Keys::generate();
    let mut builder = EventBuilder::new(Kind::Custom(4), encrypted_content).tag(Tag::custom(
        TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H)),
        vec![channel_id_hex.to_string()],
    ));
    if let Some(ts) = created_at {
        builder = builder.custom_created_at(ts);
    }
    builder
        .build(throwaway.public_key())
        .sign_with_keys(&throwaway)
        .unwrap()
}

fn wrap_signed_inner_event(
    channel_keys: &ChannelKeys,
    inner_event: &Event,
    created_at: Option<Timestamp>,
) -> Event {
    let inner_json = serde_json::to_string(inner_event).unwrap();
    let content = encrypt_inner_event_raw(&inner_json, channel_keys.shared_secret);
    wrap_outer_event(&channel_keys.channel_id_hex(), content, created_at)
}

fn decrypt_outer_event_manually(outer_event: &Event, channel_keys: &ChannelKeys) -> Event {
    let payload = BASE64.decode(&outer_event.content).unwrap();
    let conversation_key = ConversationKey::new(channel_keys.shared_secret);
    let plaintext = v2::decrypt_to_bytes(&conversation_key, &payload).unwrap();
    let json = String::from_utf8(plaintext).unwrap();
    let inner: Event = serde_json::from_str(&json).unwrap();
    inner.verify().unwrap();
    inner
}

async fn next_event(rx: &mut mpsc::Receiver<ChannelRunnerEvent>) -> ChannelRunnerEvent {
    tokio::time::timeout(EVENT_TIMEOUT, rx.recv())
        .await
        .expect("timed out waiting for ChannelRunnerEvent")
        .expect("ChannelRunnerEvent stream closed")
}

async fn wait_for_creation_event_received(rx: &mut mpsc::Receiver<ChannelRunnerEvent>) {
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for CreationEventReceived"
        );
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for CreationEventReceived")
            .expect("ChannelRunnerEvent stream closed");
        if matches!(event, ChannelRunnerEvent::CreationEventReceived) {
            return;
        }
    }
}

async fn wait_for_chat(
    rx: &mut mpsc::Receiver<ChannelRunnerEvent>,
    expected_content: &str,
) -> (EventId, PublicKey, Option<EventId>) {
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for chat message {expected_content:?}"
        );
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for chat message")
            .expect("ChannelRunnerEvent stream closed");
        if let ChannelRunnerEvent::ChatMessage {
            message_id,
            author,
            content,
            reply_to,
            ..
        } = event
        {
            if content == expected_content {
                return (message_id, author, reply_to);
            }
        }
    }
}

async fn wait_for_profile_name(
    rx: &mut mpsc::Receiver<ChannelRunnerEvent>,
    handle: &ChannelRunnerHandle,
    target: PublicKey,
    expected_name: &str,
) {
    if handle
        .member_profile(&target)
        .and_then(|p| p.name)
        .as_deref()
        == Some(expected_name)
    {
        return;
    }
    let deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            !remaining.is_zero(),
            "timed out waiting for profile name {expected_name:?}"
        );
        let event = tokio::time::timeout(remaining, rx.recv())
            .await
            .expect("timed out waiting for profile update")
            .expect("ChannelRunnerEvent stream closed");
        if let ChannelRunnerEvent::Channel(ChannelInfraEvent::Members {
            change: MembersChange::ProfileUpdated(pk),
            ..
        }) = event
        {
            if pk == target
                && handle
                    .member_profile(&target)
                    .and_then(|p| p.name)
                    .as_deref()
                    == Some(expected_name)
            {
                return;
            }
        }
    }
}

#[tokio::test]
async fn create_and_join_channel_delivers_init_event() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x11; 16]));

    let host_keys = Keys::generate();
    let joiner_keys = Keys::generate();
    let late_keys = Keys::generate();

    let host_client = connect_client(&relay_url).await;
    let probe_runner = ChannelRunner::new(channel_keys.clone());
    assert!(
        probe_runner
            .fetch_init_event(&host_client)
            .await
            .unwrap()
            .is_none(),
        "empty channel must return no init event",
    );

    let init_event = EventBuilder::new(Kind::ChannelCreation, "host-channel-metadata")
        .build(host_keys.public_key())
        .sign_with_keys(&host_keys)
        .unwrap();

    let (host_handle, mut host_rx) = ChannelRunner::new(channel_keys.clone())
        .with_init_event(init_event.clone())
        .with_identity(imported_identity(&host_keys))
        .unwrap()
        .run(host_client.clone())
        .await
        .unwrap();

    wait_for_creation_event_received(&mut host_rx).await;
    assert_eq!(host_handle.creation_event().as_ref(), Some(&init_event));

    let fetched = ChannelRunner::new(channel_keys.clone())
        .fetch_init_event(&host_client)
        .await
        .unwrap();
    assert_eq!(fetched.as_ref(), Some(&init_event));

    // A joiner without an init event receives the existing creation event from the relay.
    let joiner_client = connect_client(&relay_url).await;
    let (joiner_handle, mut joiner_rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(imported_identity(&joiner_keys))
        .unwrap()
        .run(joiner_client)
        .await
        .unwrap();

    wait_for_creation_event_received(&mut joiner_rx).await;
    assert_eq!(joiner_handle.creation_event().as_ref(), Some(&init_event));

    // A late `ChannelRunner` configured with its own init event reuses the existing creation event instead of publishing a duplicate.
    let second_init = EventBuilder::new(Kind::ChannelCreation, "duplicate-init")
        .build(late_keys.public_key())
        .sign_with_keys(&late_keys)
        .unwrap();
    let late_client = connect_client(&relay_url).await;
    let (late_handle, mut late_rx) = ChannelRunner::new(channel_keys.clone())
        .with_init_event(second_init)
        .with_identity(imported_identity(&late_keys))
        .unwrap()
        .run(late_client)
        .await
        .unwrap();

    wait_for_creation_event_received(&mut late_rx).await;
    assert_eq!(late_handle.creation_event().as_ref(), Some(&init_event));

    let raw_client = connect_client(&relay_url).await;
    let outer_events = raw_client
        .fetch_events(channel_outer_filter(&channel_keys), Duration::from_secs(5))
        .await
        .unwrap();
    let creation_count = outer_events
        .iter()
        .map(|outer| decrypt_outer_event_manually(outer, &channel_keys))
        .filter(|inner| inner.kind == Kind::ChannelCreation)
        .count();
    assert_eq!(creation_count, 1);
}

#[tokio::test]
async fn creation_event_keeps_first_seen_and_respects_signing_channel_flag() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();

    // Regular channels keep the first creation event they process and add its author as a member.
    let lobby_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x12; 16]));
    let host_keys = Keys::generate();
    let peer_keys = Keys::generate();
    let first_creation = EventBuilder::new(Kind::ChannelCreation, "first-creation")
        .build(host_keys.public_key())
        .sign_with_keys(&host_keys)
        .unwrap();

    let host_client = connect_client(&relay_url).await;
    let (host_handle, mut host_rx) = ChannelRunner::new(lobby_keys.clone())
        .with_init_event(first_creation.clone())
        .with_identity(imported_identity(&host_keys))
        .unwrap()
        .run(host_client)
        .await
        .unwrap();
    wait_for_creation_event_received(&mut host_rx).await;

    let second_creation = EventBuilder::new(Kind::ChannelCreation, "second-creation")
        .build(peer_keys.public_key())
        .sign_with_keys(&peer_keys)
        .unwrap();
    let injector = connect_client(&relay_url).await;
    injector
        .send_event(&wrap_signed_inner_event(
            &lobby_keys,
            &second_creation,
            None,
        ))
        .await
        .unwrap();
    wait_for_creation_event_received(&mut host_rx).await;

    assert_eq!(host_handle.creation_event().as_ref(), Some(&first_creation));
    let lobby_members: HashSet<PublicKey> = host_handle
        .group_members()
        .into_iter()
        .map(|m| m.pubkey)
        .collect();
    assert!(lobby_members.contains(&PublicKey::from(host_keys.public_key())));

    // Signing channels ignore the throwaway creation author when building the member set.
    let signing_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x13; 16]));
    let throwaway = Keys::generate();
    let member_keys = Keys::generate();
    let signing_creation = EventBuilder::new(Kind::ChannelCreation, "signing-init")
        .build(throwaway.public_key())
        .sign_with_keys(&throwaway)
        .unwrap();

    let member_client = connect_client(&relay_url).await;
    let (member_handle, mut member_rx) = ChannelRunner::new(signing_keys.clone())
        .signing_channel()
        .with_init_event(signing_creation.clone())
        .with_identity(imported_identity(&member_keys))
        .unwrap()
        .run(member_client)
        .await
        .unwrap();
    wait_for_creation_event_received(&mut member_rx).await;

    assert_eq!(
        member_handle.creation_event().as_ref(),
        Some(&signing_creation)
    );
    let signing_members: HashSet<PublicKey> = member_handle
        .group_members()
        .into_iter()
        .map(|m| m.pubkey)
        .collect();
    assert!(!signing_members.contains(&PublicKey::from(throwaway.public_key())));
}

#[tokio::test]
async fn outer_events_match_nip44_wire_format_and_round_trip() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x22; 16]));
    let sender_keys = Keys::generate();
    let sender_client = connect_client(&relay_url).await;

    let (handle, mut rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(imported_identity(&sender_keys))
        .unwrap()
        .run(sender_client)
        .await
        .unwrap();

    let first_outcome = handle
        .publish_signed(ChannelMessageDraft::text("first-wire-check", vec![]))
        .await
        .unwrap();
    assert!(first_outcome.any_relay_success());
    let second_outcome = handle
        .publish_signed(ChannelMessageDraft::text("second-wire-check", vec![]))
        .await
        .unwrap();
    assert!(second_outcome.any_relay_success());

    let raw_client = connect_client(&relay_url).await;
    let outer_events = raw_client
        .fetch_events(channel_outer_filter(&channel_keys), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(outer_events.len(), 2);

    let mut outer_pubkeys = HashSet::new();
    let mut decrypted_contents = HashSet::new();
    for outer in outer_events.iter() {
        assert_eq!(outer.kind, Kind::Custom(4));
        assert!(outer.verify().is_ok());
        assert_ne!(
            outer.pubkey,
            sender_keys.public_key(),
            "outer event must be signed by a throwaway key",
        );
        outer_pubkeys.insert(outer.pubkey);

        let h_tag = outer
            .tags
            .iter()
            .find(|tag| {
                tag.kind() == TagKind::SingleLetter(SingleLetterTag::lowercase(Alphabet::H))
            })
            .and_then(|tag| tag.content());
        assert_eq!(h_tag, Some(channel_keys.channel_id_hex().as_str()));
        assert!(
            outer
                .tags
                .iter()
                .all(|tag| tag.kind() != TagKind::Expiration),
            "channel without expiration must not emit a NIP-40 expiration tag",
        );

        let inner = decrypt_outer_event_manually(outer, &channel_keys);
        assert_eq!(inner.kind, Kind::ChannelMessage);
        assert_eq!(inner.pubkey, sender_keys.public_key());
        decrypted_contents.insert(inner.content);
    }
    assert_eq!(
        outer_pubkeys.len(),
        2,
        "each outer event must use a fresh throwaway signing key",
    );
    assert!(decrypted_contents.contains("first-wire-check"));
    assert!(decrypted_contents.contains("second-wire-check"));

    // Encrypting an inner event by hand under the channel key must deliver through ChannelRunner.
    let peer_keys = Keys::generate();
    let hand_inner = EventBuilder::new(Kind::ChannelMessage, "manual-nip44-roundtrip")
        .build(peer_keys.public_key())
        .sign_with_keys(&peer_keys)
        .unwrap();
    let hand_outer = wrap_signed_inner_event(&channel_keys, &hand_inner, None);
    raw_client.send_event(&hand_outer).await.unwrap();

    let (msg_id, author, reply_to) = wait_for_chat(&mut rx, "manual-nip44-roundtrip").await;
    assert_eq!(msg_id, EventId::from(hand_inner.id));
    assert_eq!(author, PublicKey::from(peer_keys.public_key()));
    assert_eq!(reply_to, None);

    // Configuring message expiration adds a NIP-40 expiration tag to every outer event.
    let ttl = Duration::from_secs(3600);
    let expiring_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x23; 16]));
    let exp_client = connect_client(&relay_url).await;
    let (exp_handle, _exp_rx) = ChannelRunner::new(expiring_keys.clone())
        .with_message_expiration(ttl)
        .with_identity(imported_identity(&sender_keys))
        .unwrap()
        .run(exp_client)
        .await
        .unwrap();

    let before = Timestamp::now().as_secs();
    exp_handle
        .publish_signed(ChannelMessageDraft::text("expiring-message", vec![]))
        .await
        .unwrap();
    let after = Timestamp::now().as_secs();

    let exp_events = raw_client
        .fetch_events(channel_outer_filter(&expiring_keys), Duration::from_secs(5))
        .await
        .unwrap();
    assert_eq!(exp_events.len(), 1);
    let exp_outer = exp_events.iter().next().unwrap();
    let exp_value: u64 = exp_outer
        .tags
        .iter()
        .find(|tag| tag.kind() == TagKind::Expiration)
        .and_then(|tag| tag.content())
        .expect("expiring channel must attach an expiration tag")
        .parse()
        .unwrap();
    assert!(exp_value >= before + ttl.as_secs());
    assert!(exp_value <= after + ttl.as_secs());
}

#[tokio::test]
async fn runner_delivers_chat_replies_and_app_events_while_filtering_publish_echo() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x33; 16]));

    let alice_keys = Keys::generate();
    let bob_keys = Keys::generate();
    let carol_keys = Keys::generate();

    let (alice_handle, mut alice_rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(imported_identity(&alice_keys))
        .unwrap()
        .run(connect_client(&relay_url).await)
        .await
        .unwrap();
    let (bob_handle, mut bob_rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(imported_identity(&bob_keys))
        .unwrap()
        .run(connect_client(&relay_url).await)
        .await
        .unwrap();
    let (carol_handle, mut carol_rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(imported_identity(&carol_keys))
        .unwrap()
        .run(connect_client(&relay_url).await)
        .await
        .unwrap();

    // Alice dispatches a chat message and all three members receive it.
    let alice_outcome = alice_handle
        .dispatch_signed(ChannelMessageDraft::text("hello from alice", vec![]))
        .await
        .unwrap();
    assert!(alice_outcome.any_relay_success());

    for rx in [&mut alice_rx, &mut bob_rx, &mut carol_rx] {
        let (msg_id, author, reply_to) = wait_for_chat(rx, "hello from alice").await;
        assert_eq!(msg_id, alice_outcome.inner_event_id);
        assert_eq!(author, PublicKey::from(alice_keys.public_key()));
        assert_eq!(reply_to, None);
    }

    // Bob replies to Alice and all three members see the reply_to event id.
    let bob_reply = bob_handle
        .dispatch_signed(ChannelMessageDraft::text(
            "reply from bob",
            vec![alice_outcome.inner_event_id],
        ))
        .await
        .unwrap();
    assert!(bob_reply.any_relay_success());

    for rx in [&mut alice_rx, &mut bob_rx, &mut carol_rx] {
        let (msg_id, author, reply_to) = wait_for_chat(rx, "reply from bob").await;
        assert_eq!(msg_id, bob_reply.inner_event_id);
        assert_eq!(author, PublicKey::from(bob_keys.public_key()));
        assert_eq!(reply_to, Some(alice_outcome.inner_event_id));
    }

    // Carol dispatches an `AppEvent` whose local delivery holds `dispatch_signed` open until the consumer sends `ack`.
    let expected_payload = SampleAppPayload {
        sequence: 7,
        label: "carol-app-payload".to_string(),
    };
    let app_draft = ChannelMessageDraft::app(
        TEST_APP_KIND,
        &expected_payload,
        vec![alice_outcome.inner_event_id],
    )
    .unwrap();
    let carol_handle_bg = carol_handle.clone();
    let mut dispatch_task =
        tokio::spawn(async move { carol_handle_bg.dispatch_signed(app_draft).await });

    let (carol_inner, carol_ack) = loop {
        if let ChannelRunnerEvent::AppEvent { inner_event, ack } = next_event(&mut carol_rx).await {
            break (inner_event, ack);
        }
    };
    let carol_ack = carol_ack.expect("local dispatch of AppEvent must carry an ack oneshot");
    assert_eq!(
        decode_bincode::<SampleAppPayload>(&carol_inner).unwrap(),
        expected_payload
    );
    // Holding the ack keeps dispatch pending until the consumer signals completion.
    tokio::task::yield_now().await;
    assert!(
        !dispatch_task.is_finished(),
        "dispatch must wait for the consumer ack before resolving",
    );
    carol_ack.send(()).unwrap();
    let app_outcome = tokio::time::timeout(EVENT_TIMEOUT, &mut dispatch_task)
        .await
        .expect("dispatch did not resolve after ack")
        .unwrap()
        .unwrap();
    assert_eq!(app_outcome.inner_event_id, EventId::from(carol_inner.id));
    assert!(app_outcome.any_relay_success());

    // Alice and Bob receive the AppEvent from the subscription with ack set to None.
    for rx in [&mut alice_rx, &mut bob_rx] {
        let (inner, ack) = loop {
            if let ChannelRunnerEvent::AppEvent { inner_event, ack } = next_event(rx).await {
                break (inner_event, ack);
            }
        };
        assert!(ack.is_none());
        assert_eq!(EventId::from(inner.id), app_outcome.inner_event_id);
        assert_eq!(
            PublicKey::from(inner.pubkey),
            carol_keys.public_key().into()
        );
        assert_eq!(
            decode_bincode::<SampleAppPayload>(&inner).unwrap(),
            expected_payload
        );
    }

    // Bob uses publish_signed so peers receive the event while Bob's own runner filters the echo.
    let pub_outcome = bob_handle
        .publish_signed(ChannelMessageDraft::text("published-no-local-echo", vec![]))
        .await
        .unwrap();
    assert!(pub_outcome.any_relay_success());

    for rx in [&mut alice_rx, &mut carol_rx] {
        let (msg_id, author, _) = wait_for_chat(rx, "published-no-local-echo").await;
        assert_eq!(msg_id, pub_outcome.inner_event_id);
        assert_eq!(author, PublicKey::from(bob_keys.public_key()));
    }

    // Alice dispatches a follow-up sentinel so Bob's stream proves the echo never arrived.
    alice_handle
        .dispatch_signed(ChannelMessageDraft::text("after-bob-publish", vec![]))
        .await
        .unwrap();
    loop {
        match next_event(&mut bob_rx).await {
            ChannelRunnerEvent::ChatMessage { content, .. }
                if content == "published-no-local-echo" =>
            {
                panic!("publish_signed echoed back into the sender's own runner");
            }
            ChannelRunnerEvent::ChatMessage { content, .. } if content == "after-bob-publish" => {
                break;
            }
            _ => {}
        }
    }
}

#[tokio::test]
async fn replay_order_emits_cached_events_oldest_first() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x44; 16]));
    let sender_keys = Keys::generate();
    let reader_keys = Keys::generate();

    let timestamps = [1_700_000_010u64, 1_700_000_020, 1_700_000_030];
    let labels = ["oldest", "middle", "newest"];
    let mut outers = Vec::new();
    for (ts, label) in timestamps.iter().zip(labels.iter()) {
        let inner = EventBuilder::new(Kind::ChannelMessage, *label)
            .custom_created_at(Timestamp::from_secs(*ts))
            .build(sender_keys.public_key())
            .sign_with_keys(&sender_keys)
            .unwrap();
        let outer = wrap_signed_inner_event(&channel_keys, &inner, Some(Timestamp::from_secs(*ts)));
        outers.push(outer);
    }

    // Store the cached events out of order in the local database and publish them on the relay.
    let reader_client = connect_memory_client(&relay_url).await;
    for idx in [1usize, 2, 0] {
        reader_client
            .database()
            .save_event(&outers[idx])
            .await
            .unwrap();
        reader_client.send_event(&outers[idx]).await.unwrap();
    }

    let (_handle, mut rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(imported_identity(&reader_keys))
        .unwrap()
        .run(reader_client)
        .await
        .unwrap();

    // Send a fourth live event so replay, subscription, and sync all complete before assertions.
    let live_inner = EventBuilder::new(Kind::ChannelMessage, "live-fourth")
        .custom_created_at(Timestamp::from_secs(1_700_000_040))
        .build(sender_keys.public_key())
        .sign_with_keys(&sender_keys)
        .unwrap();
    let live_outer = wrap_signed_inner_event(
        &channel_keys,
        &live_inner,
        Some(Timestamp::from_secs(1_700_000_040)),
    );
    let sender_client = connect_client(&relay_url).await;
    sender_client.send_event(&live_outer).await.unwrap();

    let mut received = Vec::new();
    while received.len() < 4 {
        if let ChannelRunnerEvent::ChatMessage { content, .. } = next_event(&mut rx).await {
            received.push(content);
        }
    }
    assert_eq!(received, vec!["oldest", "middle", "newest", "live-fourth"]);
}

#[tokio::test]
async fn dedup_drops_duplicate_outer_and_rewrapped_inner_events() {
    let relay_one = MockRelay::run().await.unwrap();
    let relay_two = MockRelay::run().await.unwrap();
    let relay_one_url = relay_one.url().await.to_string();
    let relay_two_url = relay_two.url().await.to_string();
    let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x55; 16]));
    let sender_keys = Keys::generate();
    let reader_keys = Keys::generate();

    // Connect one `Client` to both relays using `NoDedupDatabase` so both relays forward
    // duplicate outer notifications to `ChannelRunner`'s own `seen_ids` check.
    let live_client = Client::builder().database(NoDedupDatabase).build();
    live_client.add_relay(&relay_one_url).await.unwrap();
    live_client.add_relay(&relay_two_url).await.unwrap();
    live_client.connect().await;
    let mut raw_notifications = live_client.notifications();

    let (_live_handle, mut live_rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(imported_identity(&reader_keys))
        .unwrap()
        .run(live_client)
        .await
        .unwrap();

    let raw_sender_one = connect_client(&relay_one_url).await;
    let raw_sender_two = connect_client(&relay_two_url).await;

    // Wait for a warmup event from each relay so both live subscriptions are active before sending duplicates.
    let warmup_one = EventBuilder::new(Kind::ChannelMessage, "dedup-warmup-one")
        .custom_created_at(Timestamp::from_secs(1_700_000_098))
        .build(sender_keys.public_key())
        .sign_with_keys(&sender_keys)
        .unwrap();
    raw_sender_one
        .send_event(&wrap_signed_inner_event(
            &channel_keys,
            &warmup_one,
            Some(Timestamp::from_secs(1_700_000_098)),
        ))
        .await
        .unwrap();
    wait_for_chat(&mut live_rx, "dedup-warmup-one").await;

    let warmup_two = EventBuilder::new(Kind::ChannelMessage, "dedup-warmup-two")
        .custom_created_at(Timestamp::from_secs(1_700_000_099))
        .build(sender_keys.public_key())
        .sign_with_keys(&sender_keys)
        .unwrap();
    raw_sender_two
        .send_event(&wrap_signed_inner_event(
            &channel_keys,
            &warmup_two,
            Some(Timestamp::from_secs(1_700_000_099)),
        ))
        .await
        .unwrap();
    wait_for_chat(&mut live_rx, "dedup-warmup-two").await;

    // Wrap one signed inner event inside two distinct outer events with separate throwaway keys.
    let inner_once = EventBuilder::new(Kind::ChannelMessage, "deliver-once")
        .custom_created_at(Timestamp::from_secs(1_700_000_100))
        .build(sender_keys.public_key())
        .sign_with_keys(&sender_keys)
        .unwrap();
    let outer_one = wrap_signed_inner_event(
        &channel_keys,
        &inner_once,
        Some(Timestamp::from_secs(1_700_000_100)),
    );
    let outer_two = wrap_signed_inner_event(
        &channel_keys,
        &inner_once,
        Some(Timestamp::from_secs(1_700_000_101)),
    );
    assert_ne!(outer_one.id, outer_two.id);
    assert_ne!(outer_one.pubkey, outer_two.pubkey);

    let sentinel_one = EventBuilder::new(Kind::ChannelMessage, "dedup-sentinel-one")
        .custom_created_at(Timestamp::from_secs(1_700_000_102))
        .build(sender_keys.public_key())
        .sign_with_keys(&sender_keys)
        .unwrap();
    let sentinel_one_outer = wrap_signed_inner_event(
        &channel_keys,
        &sentinel_one,
        Some(Timestamp::from_secs(1_700_000_102)),
    );
    let sentinel_two = EventBuilder::new(Kind::ChannelMessage, "dedup-sentinel-two")
        .custom_created_at(Timestamp::from_secs(1_700_000_103))
        .build(sender_keys.public_key())
        .sign_with_keys(&sender_keys)
        .unwrap();
    let sentinel_two_outer = wrap_signed_inner_event(
        &channel_keys,
        &sentinel_two,
        Some(Timestamp::from_secs(1_700_000_103)),
    );

    // Send the identical outer event to both relays to exercise live `seen_ids` deduplication,
    // and send the re-wrapped outer event to relay one to exercise `seen_inner_ids` deduplication.
    raw_sender_one.send_event(&outer_one).await.unwrap();
    raw_sender_two.send_event(&outer_one).await.unwrap();
    raw_sender_one.send_event(&outer_two).await.unwrap();
    raw_sender_one
        .send_event(&sentinel_one_outer)
        .await
        .unwrap();
    raw_sender_two
        .send_event(&sentinel_two_outer)
        .await
        .unwrap();

    let mut live_chats = Vec::new();
    let mut saw_sentinel_one = false;
    let mut saw_sentinel_two = false;
    while !(saw_sentinel_one && saw_sentinel_two) {
        if let ChannelRunnerEvent::ChatMessage { content, .. } = next_event(&mut live_rx).await {
            if content == "dedup-sentinel-one" {
                saw_sentinel_one = true;
            }
            if content == "dedup-sentinel-two" {
                saw_sentinel_two = true;
            }
            live_chats.push(content);
        }
    }
    let live_deliver_once_count = live_chats
        .iter()
        .filter(|content| content.as_str() == "deliver-once")
        .count();
    assert_eq!(live_deliver_once_count, 1);

    // Confirm both relays delivered `outer_one` on the shared notification stream.
    let mut outer_one_relays = HashSet::new();
    while let Ok(notification) = raw_notifications.try_recv() {
        if let RelayPoolNotification::Event {
            relay_url, event, ..
        } = notification
        {
            if event.id == outer_one.id {
                outer_one_relays.insert(relay_url);
            }
        }
    }
    assert_eq!(
        outer_one_relays.len(),
        2,
        "both relays must deliver outer_one so ChannelRunner's seen_ids deduplicates it",
    );

    // A second `ChannelRunner` with `outer_one` in its local database suppresses `outer_two` during subscription backfill.
    let cached_client = connect_memory_client(&relay_one_url).await;
    cached_client
        .database()
        .save_event(&outer_one)
        .await
        .unwrap();
    let (_cached_handle, mut cached_rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(imported_identity(&Keys::generate()))
        .unwrap()
        .run(cached_client)
        .await
        .unwrap();

    // Collect until both endpoints around outer_one and outer_two arrive so backfill has processed them.
    let mut replay_chats = Vec::new();
    let mut saw_warmup = false;
    let mut saw_sentinel = false;
    while !(saw_warmup && saw_sentinel) {
        if let ChannelRunnerEvent::ChatMessage { content, .. } = next_event(&mut cached_rx).await {
            if content == "dedup-warmup-one" {
                saw_warmup = true;
            }
            if content == "dedup-sentinel-one" {
                saw_sentinel = true;
            }
            replay_chats.push(content);
        }
    }

    // Send one live tail event after backfill so any remaining duplicate delivery would appear before it.
    let tail_inner = EventBuilder::new(Kind::ChannelMessage, "dedup-tail")
        .custom_created_at(Timestamp::from_secs(1_700_000_104))
        .build(sender_keys.public_key())
        .sign_with_keys(&sender_keys)
        .unwrap();
    raw_sender_one
        .send_event(&wrap_signed_inner_event(
            &channel_keys,
            &tail_inner,
            Some(Timestamp::from_secs(1_700_000_104)),
        ))
        .await
        .unwrap();

    loop {
        if let ChannelRunnerEvent::ChatMessage { content, .. } = next_event(&mut cached_rx).await {
            let done = content == "dedup-tail";
            replay_chats.push(content);
            if done {
                break;
            }
        }
    }
    let deliver_once_count = replay_chats
        .iter()
        .filter(|content| content.as_str() == "deliver-once")
        .count();
    assert_eq!(deliver_once_count, 1);
    assert!(replay_chats.iter().any(|c| c == "dedup-sentinel-one"));
}

#[tokio::test]
async fn sender_and_channel_filters_drop_wrong_channel_wrong_key_and_forged_inner() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let channel_a = ChannelKeys::from_channel_secret(&ChannelSecret([0x61; 16]));
    let channel_b = ChannelKeys::from_channel_secret(&ChannelSecret([0x62; 16]));

    let shared_client = connect_client(&relay_url).await;
    let (handle_a, mut rx_a) = ChannelRunner::new(channel_a.clone())
        .with_identity(imported_identity(&Keys::generate()))
        .unwrap()
        .run(shared_client.clone())
        .await
        .unwrap();
    let (_handle_b, mut rx_b) = ChannelRunner::new(channel_b.clone())
        .with_identity(imported_identity(&Keys::generate()))
        .unwrap()
        .run(shared_client)
        .await
        .unwrap();

    let raw_sender = connect_client(&relay_url).await;

    // Wait for a warmup event on channel A so MockRelay delivers subsequent events in send order.
    let warmup_author = Keys::generate();
    let warmup_inner = EventBuilder::new(Kind::ChannelMessage, "channel-a-warmup")
        .build(warmup_author.public_key())
        .sign_with_keys(&warmup_author)
        .unwrap();
    raw_sender
        .send_event(&wrap_signed_inner_event(&channel_a, &warmup_inner, None))
        .await
        .unwrap();
    wait_for_chat(&mut rx_a, "channel-a-warmup").await;

    // An event on channel B must stay isolated from channel A even on a shared `Client`.
    let b_author = Keys::generate();
    let b_inner = EventBuilder::new(Kind::ChannelMessage, "only-for-channel-b")
        .build(b_author.public_key())
        .sign_with_keys(&b_author)
        .unwrap();
    raw_sender
        .send_event(&wrap_signed_inner_event(&channel_b, &b_inner, None))
        .await
        .unwrap();
    wait_for_chat(&mut rx_b, "only-for-channel-b").await;

    // An outer event tagged for channel A and encrypted under channel B's key must be dropped.
    let wrong_key_author = Keys::generate();
    let wrong_key_inner = EventBuilder::new(Kind::ChannelMessage, "wrong-key-payload")
        .build(wrong_key_author.public_key())
        .sign_with_keys(&wrong_key_author)
        .unwrap();
    let wrong_key_json = serde_json::to_string(&wrong_key_inner).unwrap();
    let wrong_key_outer = wrap_outer_event(
        &channel_a.channel_id_hex(),
        encrypt_inner_event_raw(&wrong_key_json, channel_b.shared_secret),
        None,
    );
    raw_sender.send_event(&wrong_key_outer).await.unwrap();

    // An outer event with tampered inner content fails inner id verification and is dropped.
    let forged_author = Keys::generate();
    let valid_inner = EventBuilder::new(Kind::ChannelMessage, "original-signed-text")
        .build(forged_author.public_key())
        .sign_with_keys(&forged_author)
        .unwrap();
    let mut tampered_value = serde_json::to_value(&valid_inner).unwrap();
    tampered_value["content"] = serde_json::Value::String("forged-content".to_string());
    let tampered_inner: Event = serde_json::from_value(tampered_value.clone()).unwrap();
    assert!(!tampered_inner.verify_id());
    let tampered_json = serde_json::to_string(&tampered_value).unwrap();
    let forged_outer = wrap_outer_event(
        &channel_a.channel_id_hex(),
        encrypt_inner_event_raw(&tampered_json, channel_a.shared_secret),
        None,
    );
    raw_sender.send_event(&forged_outer).await.unwrap();

    // An outer event with a valid inner id and a mismatched Schnorr signature fails signature verification and is dropped.
    let bad_sig_victim = Keys::generate();
    let bad_sig_attacker = Keys::generate();
    let mut unsigned_victim = EventBuilder::new(Kind::ChannelMessage, "forged-sig-content")
        .build(bad_sig_victim.public_key());
    unsigned_victim.ensure_id();
    let attacker_signed = EventBuilder::new(Kind::ChannelMessage, "attacker-signed")
        .build(bad_sig_attacker.public_key())
        .sign_with_keys(&bad_sig_attacker)
        .unwrap();
    let mut bad_sig_value = serde_json::to_value(&unsigned_victim).unwrap();
    bad_sig_value["sig"] = serde_json::Value::String(attacker_signed.sig.to_string());
    let bad_sig_inner: Event = serde_json::from_value(bad_sig_value.clone()).unwrap();
    assert!(
        bad_sig_inner.verify_id(),
        "forged signature inner event must pass verify_id before Schnorr signature verification",
    );
    assert!(!bad_sig_inner.verify_signature());
    let bad_sig_json = serde_json::to_string(&bad_sig_value).unwrap();
    let bad_sig_outer = wrap_outer_event(
        &channel_a.channel_id_hex(),
        encrypt_inner_event_raw(&bad_sig_json, channel_a.shared_secret),
        None,
    );
    raw_sender.send_event(&bad_sig_outer).await.unwrap();

    // Outer events with empty content or malformed base64 must be ignored without breaking `ChannelRunner`.
    let empty_outer = wrap_outer_event(&channel_a.channel_id_hex(), String::new(), None);
    let bad_b64_outer =
        wrap_outer_event(&channel_a.channel_id_hex(), "!!!not-base64!!!".into(), None);
    raw_sender.send_event(&empty_outer).await.unwrap();
    raw_sender.send_event(&bad_b64_outer).await.unwrap();

    // A valid sentinel on channel A must arrive as the sole chat message after the warmup.
    let honest_author = Keys::generate();
    let sentinel_inner = EventBuilder::new(Kind::ChannelMessage, "honest-channel-a-sentinel")
        .build(honest_author.public_key())
        .sign_with_keys(&honest_author)
        .unwrap();
    raw_sender
        .send_event(&wrap_signed_inner_event(&channel_a, &sentinel_inner, None))
        .await
        .unwrap();

    let mut seen_chats = Vec::new();
    loop {
        if let ChannelRunnerEvent::ChatMessage { content, .. } = next_event(&mut rx_a).await {
            seen_chats.push(content.clone());
            if content == "honest-channel-a-sentinel" {
                break;
            }
        }
    }
    assert_eq!(seen_chats, vec!["honest-channel-a-sentinel"]);

    let members: HashSet<PublicKey> = handle_a
        .group_members()
        .into_iter()
        .map(|m| m.pubkey)
        .collect();
    assert!(members.contains(&PublicKey::from(honest_author.public_key())));
    assert!(!members.contains(&PublicKey::from(b_author.public_key())));
    assert!(!members.contains(&PublicKey::from(wrong_key_author.public_key())));
    assert!(!members.contains(&PublicKey::from(forged_author.public_key())));
    assert!(!members.contains(&PublicKey::from(bad_sig_victim.public_key())));
    assert!(!members.contains(&PublicKey::from(bad_sig_attacker.public_key())));
}

#[tokio::test]
async fn in_channel_profiles_override_external_fetches_and_respect_identity_modes() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x77; 16]));

    let alice_keys = Keys::generate();
    let bob_keys = Keys::generate();
    let carol_keys = Keys::generate();
    let alice_pk: PublicKey = alice_keys.public_key().into();
    let bob_pk: PublicKey = bob_keys.public_key().into();
    let carol_pk: PublicKey = carol_keys.public_key().into();

    // Publish public NIP-01 kind-0 profiles for Alice, Bob, and Carol before joining the channel.
    let public_client = connect_client(&relay_url).await;
    for (keys, name) in [
        (&alice_keys, "Alice Public"),
        (&bob_keys, "Bob Public"),
        (&carol_keys, "Carol Public"),
    ] {
        let public_event = EventBuilder::metadata(&Metadata::new().name(name))
            .build(keys.public_key())
            .sign_with_keys(keys)
            .unwrap();
        public_client.send_event(&public_event).await.unwrap();
    }

    // Alice uses a Generated identity and Bob uses an Imported identity with event storage enabled
    // so the test can confirm Bob's external profile fetch for Alice completed on MockRelay.
    let (alice_handle, mut alice_rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(generated_identity(&alice_keys, "Alice Generated"))
        .unwrap()
        .run(connect_client(&relay_url).await)
        .await
        .unwrap();
    let bob_client = connect_memory_client(&relay_url).await;
    let (bob_handle, mut bob_rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(imported_identity(&bob_keys))
        .unwrap()
        .run(bob_client.clone())
        .await
        .unwrap();

    // Bob learns Alice's Generated profile from Alice's encrypted in-channel kind-0 event.
    wait_for_profile_name(&mut bob_rx, &bob_handle, alice_pk, "Alice Generated").await;

    // Carol speaks in the channel so Bob runs a second external fetch. Wait until Bob's local
    // database stores Alice's fetched public kind-0 and a chat sentinel drains profile updates.
    let carol_chat = EventBuilder::new(Kind::ChannelMessage, "carol joined")
        .build(carol_keys.public_key())
        .sign_with_keys(&carol_keys)
        .unwrap();
    public_client
        .send_event(&wrap_signed_inner_event(&channel_keys, &carol_chat, None))
        .await
        .unwrap();
    wait_for_profile_name(&mut bob_rx, &bob_handle, carol_pk, "Carol Public").await;

    let alice_public_filter = Filter::new()
        .author(alice_keys.public_key())
        .kind(Kind::Metadata)
        .limit(1);
    let fetch_deadline = tokio::time::Instant::now() + EVENT_TIMEOUT;
    loop {
        if !bob_client
            .database()
            .query(alice_public_filter.clone())
            .await
            .unwrap()
            .is_empty()
        {
            break;
        }
        assert!(
            tokio::time::Instant::now() < fetch_deadline,
            "timed out waiting for Bob's external kind-0 fetch for Alice to complete",
        );
        tokio::task::yield_now().await;
    }

    alice_handle
        .dispatch_signed(ChannelMessageDraft::text(
            "after-alice-public-fetch",
            vec![],
        ))
        .await
        .unwrap();
    wait_for_chat(&mut bob_rx, "after-alice-public-fetch").await;
    assert_eq!(
        bob_handle
            .member_profile(&alice_pk)
            .and_then(|p| p.name)
            .as_deref(),
        Some("Alice Generated"),
        "an external public kind-0 fetch must not overwrite an existing in-channel profile",
    );

    // Bob speaks in the channel so Alice discovers Bob and fetches Bob's public kind-0 profile.
    bob_handle
        .dispatch_signed(ChannelMessageDraft::text("bob joined", vec![]))
        .await
        .unwrap();
    wait_for_chat(&mut alice_rx, "bob joined").await;
    wait_for_profile_name(&mut alice_rx, &alice_handle, bob_pk, "Bob Public").await;

    // A `NostrIdentity::Imported` identity must not publish an encrypted kind-0 event inside the channel.
    let outer_events = public_client
        .fetch_events(channel_outer_filter(&channel_keys), Duration::from_secs(5))
        .await
        .unwrap();
    let bob_inchannel_metadata_count = outer_events
        .iter()
        .map(|outer| decrypt_outer_event_manually(outer, &channel_keys))
        .filter(|inner| inner.kind == Kind::Metadata && inner.pubkey == bob_keys.public_key())
        .count();
    assert_eq!(bob_inchannel_metadata_count, 0);

    // An in-channel kind-0 profile replaces the external profile.
    let bob_v2 = EventBuilder::metadata(&Metadata::new().name("Bob InChannel"))
        .custom_created_at(Timestamp::from_secs(1_700_000_200))
        .build(bob_keys.public_key())
        .sign_with_keys(&bob_keys)
        .unwrap();
    public_client
        .send_event(&wrap_signed_inner_event(&channel_keys, &bob_v2, None))
        .await
        .unwrap();
    wait_for_profile_name(&mut alice_rx, &alice_handle, bob_pk, "Bob InChannel").await;

    // An older in-channel kind-0 event must not overwrite a newer in-channel profile.
    let bob_v1_stale = EventBuilder::metadata(&Metadata::new().name("Bob Stale"))
        .custom_created_at(Timestamp::from_secs(1_700_000_100))
        .build(bob_keys.public_key())
        .sign_with_keys(&bob_keys)
        .unwrap();
    public_client
        .send_event(&wrap_signed_inner_event(&channel_keys, &bob_v1_stale, None))
        .await
        .unwrap();
    bob_handle
        .dispatch_signed(ChannelMessageDraft::text("after-stale-profile", vec![]))
        .await
        .unwrap();
    wait_for_chat(&mut alice_rx, "after-stale-profile").await;
    assert_eq!(
        alice_handle
            .member_profile(&bob_pk)
            .and_then(|p| p.name)
            .as_deref(),
        Some("Bob InChannel"),
    );

    // An equal-timestamp in-channel kind-0 event must not overwrite the current in-channel profile.
    let bob_v2_equal = EventBuilder::metadata(&Metadata::new().name("Bob Equal"))
        .custom_created_at(Timestamp::from_secs(1_700_000_200))
        .build(bob_keys.public_key())
        .sign_with_keys(&bob_keys)
        .unwrap();
    public_client
        .send_event(&wrap_signed_inner_event(&channel_keys, &bob_v2_equal, None))
        .await
        .unwrap();
    bob_handle
        .dispatch_signed(ChannelMessageDraft::text("after-equal-profile", vec![]))
        .await
        .unwrap();
    wait_for_chat(&mut alice_rx, "after-equal-profile").await;
    assert_eq!(
        alice_handle
            .member_profile(&bob_pk)
            .and_then(|p| p.name)
            .as_deref(),
        Some("Bob InChannel"),
    );

    // A newer in-channel kind-0 event replaces the older in-channel profile.
    let bob_v3 = EventBuilder::metadata(&Metadata::new().name("Bob Newer"))
        .custom_created_at(Timestamp::from_secs(1_700_000_300))
        .build(bob_keys.public_key())
        .sign_with_keys(&bob_keys)
        .unwrap();
    public_client
        .send_event(&wrap_signed_inner_event(&channel_keys, &bob_v3, None))
        .await
        .unwrap();
    wait_for_profile_name(&mut alice_rx, &alice_handle, bob_pk, "Bob Newer").await;
    wait_for_profile_name(&mut bob_rx, &bob_handle, bob_pk, "Bob Newer").await;

    // `publish_profile` returns `Ok(None)` when the profile matches the fold and `Ok(Some(_))` when it changes.
    let unchanged = bob_handle
        .publish_profile(
            NostrProfile {
                name: Some("Bob Newer".to_string()),
                ..Default::default()
            },
            &bob_keys,
        )
        .await
        .unwrap();
    assert_eq!(unchanged, None);

    let published_id = bob_handle
        .publish_profile(
            NostrProfile {
                name: Some("Bob Published".to_string()),
                ..Default::default()
            },
            &bob_keys,
        )
        .await
        .unwrap();
    assert!(published_id.is_some());
    assert_eq!(
        bob_handle
            .member_profile(&bob_pk)
            .and_then(|p| p.name)
            .as_deref(),
        Some("Bob Published"),
    );
    wait_for_profile_name(&mut alice_rx, &alice_handle, bob_pk, "Bob Published").await;

    let repeated = bob_handle
        .publish_profile(
            NostrProfile {
                name: Some("Bob Published".to_string()),
                ..Default::default()
            },
            &bob_keys,
        )
        .await
        .unwrap();
    assert_eq!(repeated, None);
}

#[tokio::test]
async fn dispatch_fails_without_local_apply_when_no_relay_accepts() {
    let relay = LocalRelay::new(RelayBuilder::default().write_policy(RejectAllPolicy));
    relay.run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x88; 16]));
    let keys = Keys::generate();

    let (handle, mut rx) = ChannelRunner::new(channel_keys)
        .with_identity(imported_identity(&keys))
        .unwrap()
        .run(connect_client(&relay_url).await)
        .await
        .unwrap();

    let err = handle
        .dispatch_signed(ChannelMessageDraft::text("must-not-apply", vec![]))
        .await
        .expect_err("dispatch must fail when every relay rejects the event");
    assert!(
        err.to_string().contains("no relay accepted"),
        "unexpected dispatch error: {err}",
    );
    // The runner says once that its start-up replay is done, and sends nothing else.
    while let Ok(event) = rx.try_recv() {
        assert!(
            matches!(event, ChannelRunnerEvent::ReplayComplete),
            "rejected dispatch must not emit a local ChannelRunnerEvent: {event:?}",
        );
    }

    handle.shutdown();
    assert!(
        tokio::time::timeout(EVENT_TIMEOUT, rx.recv())
            .await
            .expect("shutdown must close the event stream")
            .is_none(),
        "event stream must close after shutdown",
    );

    // Dropping every `ChannelRunnerHandle` clone without calling `shutdown` also closes the event stream.
    let (drop_handle, mut drop_rx) =
        ChannelRunner::new(ChannelKeys::from_channel_secret(&ChannelSecret([0x89; 16])))
            .with_identity(imported_identity(&Keys::generate()))
            .unwrap()
            .run(connect_client(&relay_url).await)
            .await
            .unwrap();
    let drop_clone = drop_handle.clone();
    drop(drop_handle);
    tokio::task::yield_now().await;
    let still_open = loop {
        match drop_rx.try_recv() {
            Ok(ChannelRunnerEvent::ReplayComplete) => {}
            other => break other,
        }
    };
    assert!(
        matches!(still_open, Err(mpsc::error::TryRecvError::Empty)),
        "runner must stay open while another handle clone remains",
    );
    drop(drop_clone);
    assert!(
        tokio::time::timeout(EVENT_TIMEOUT, drop_rx.recv())
            .await
            .expect("dropping the last handle clone must close the event stream")
            .is_none(),
        "event stream must close after dropping every handle clone",
    );
}

#[tokio::test]
async fn decode_bincode_enforces_one_mib_payload_limit() {
    const ONE_MIB: usize = 1 << 20;
    let keys = Keys::generate();

    // Decoding a Vec<u8> claims its usize length plus one byte per element under bincode's 1 MiB limit.
    let max_vec_len = ONE_MIB - std::mem::size_of::<usize>();
    let at_limit = vec![0xABu8; max_vec_len];
    let at_limit_inner = ChannelMessageDraft::app(TEST_APP_KIND, &at_limit, vec![])
        .unwrap()
        .prepare(&keys)
        .await
        .unwrap();
    let decoded: Vec<u8> = decode_bincode(&at_limit_inner).unwrap();
    assert_eq!(decoded.len(), max_vec_len);

    // One byte past the 1 MiB limit fails with DecodeError::LimitExceeded.
    let over_limit = vec![0xABu8; max_vec_len + 1];
    let over_limit_inner = ChannelMessageDraft::app(TEST_APP_KIND, &over_limit, vec![])
        .unwrap()
        .prepare(&keys)
        .await
        .unwrap();
    let over_err = decode_bincode::<Vec<u8>>(&over_limit_inner).unwrap_err();
    assert!(
        matches!(
            over_err.downcast_ref::<DecodeError>(),
            Some(DecodeError::LimitExceeded)
        ),
        "expected DecodeError::LimitExceeded, got {over_err:?}",
    );

    // A five-byte varint claiming more than 1 MiB passes NIP-44 over `MockRelay` and fails inside `decode_bincode`.
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x99; 16]));

    let (_handle, mut rx) = ChannelRunner::new(channel_keys.clone())
        .with_identity(imported_identity(&Keys::generate()))
        .unwrap()
        .run(connect_client(&relay_url).await)
        .await
        .unwrap();

    let claimed_len = ONE_MIB + 1;
    let forged_prefix = bincode::encode_to_vec(claimed_len, bincode::config::standard()).unwrap();
    let prefix_inner = EventBuilder::new(TEST_APP_KIND, BASE64.encode(&forged_prefix))
        .build(keys.public_key())
        .sign_with_keys(&keys)
        .unwrap();
    let raw_sender = connect_client(&relay_url).await;
    raw_sender
        .send_event(&wrap_signed_inner_event(&channel_keys, &prefix_inner, None))
        .await
        .unwrap();

    let delivered = loop {
        if let ChannelRunnerEvent::AppEvent { inner_event, .. } = next_event(&mut rx).await {
            break inner_event;
        }
    };
    assert_eq!(delivered.id, prefix_inner.id);
    let claimed_err = decode_bincode::<Vec<u8>>(&delivered).unwrap_err();
    assert!(
        matches!(
            claimed_err.downcast_ref::<DecodeError>(),
            Some(DecodeError::LimitExceeded)
        ),
        "expected DecodeError::LimitExceeded for oversized length claim, got {claimed_err:?}",
    );
}

#[tokio::test]
async fn fetch_init_event_with_a_pinned_id_ignores_an_older_forgery() {
    let relay = MockRelay::run().await.unwrap();
    let relay_url = relay.url().await.to_string();
    let poster = connect_client(&relay_url).await;
    let creation = |content: &str| {
        EventBuilder::new(Kind::ChannelCreation, content)
            .sign_with_keys(&Keys::generate())
            .unwrap()
    };
    let a_minute_ago = Timestamp::from_secs(Timestamp::now().as_secs() - 60);

    // The forgery is older, so a lookup for the oldest creation event would pick it.
    let channel_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x62; 16]));
    let real = creation("real");
    let forged = creation("forged");
    for (inner, at) in [(&forged, Some(a_minute_ago)), (&real, None)] {
        let outer = wrap_signed_inner_event(&channel_keys, inner, at);
        assert!(!poster.send_event(&outer).await.unwrap().success.is_empty());
    }
    let unpinned = ChannelRunner::new(channel_keys.clone())
        .with_creation_check(|_| true)
        .fetch_init_event(&connect_client(&relay_url).await)
        .await
        .unwrap();
    assert_eq!(unpinned.map(|event| event.id), Some(forged.id));
    let pinned = real.id;
    let found = ChannelRunner::new(channel_keys)
        .with_creation_check(move |event| event.id == pinned)
        .fetch_init_event(&connect_client(&relay_url).await)
        .await
        .unwrap();
    assert_eq!(found.map(|event| event.id), Some(real.id));

    // With only the forgery on the relay, the pinned lookup finds nothing.
    let lonely_keys = ChannelKeys::from_channel_secret(&ChannelSecret([0x63; 16]));
    let outer = wrap_signed_inner_event(&lonely_keys, &creation("forged"), Some(a_minute_ago));
    assert!(!poster.send_event(&outer).await.unwrap().success.is_empty());
    let found = ChannelRunner::new(lonely_keys)
        .with_creation_check(move |event| event.id == pinned)
        .fetch_init_event(&connect_client(&relay_url).await)
        .await
        .unwrap();
    assert!(found.is_none());
}
