//! Wire-format vectors pin the bincode and JSON encodings of every public wire type in `frostsnap_nostr`.
//!
//! To regenerate a vector after an intentional wire format change, replace the expected constant
//! with an empty string, run `cargo test -p frostsnap_nostr --test wire_vectors`, and copy the
//! `actual` value from the assertion failure output back into the test.

use base64::{engine::general_purpose::STANDARD as BASE64, Engine};
use frostsnap_core::coordinator::remote_keygen::RemoteKeygenPayload;
use frostsnap_core::device::KeyPurpose;
use frostsnap_core::message::keygen::VRF_CERT_SCHEME_ID;
use frostsnap_core::schnorr_fun::frost::chilldkg::certpedpop::{
    self, vrf_cert, AuxContributor, Contributor, Party, ShareReceiver,
};
use frostsnap_core::schnorr_fun::frost::{ShareImage, ShareIndex, SharedKey};
use frostsnap_core::schnorr_fun::fun::{KeyPair, Point, Scalar};
use frostsnap_core::test::TEST_FINGERPRINT;
use frostsnap_core::{DeviceId, SessionHash};
use frostsnap_nostr::channel::{
    ChannelInitData, ChannelKeys, ChannelSecret, LobbyInvite, ParticipantShares, WalletInvite,
};
use frostsnap_nostr::channel_runner::{decode_bincode, ChannelMessageDraft, NostrProfile};
use frostsnap_nostr::keygen::{
    DeviceKind, DeviceRegistration, KeygenLobbyMessage, KeygenProtocolMessage,
    LobbyChannelMetadata, SubchannelInvite, KIND_FROSTSNAP_KEYGEN_LOBBY,
    KIND_FROSTSNAP_KEYGEN_PROTOCOL,
};
use frostsnap_nostr::recovery::{
    RecoveryChannelMetadata, RecoveryLobbyMessage, SharePost, KIND_FROSTSNAP_RECOVERY_LOBBY,
};
use frostsnap_nostr::{EventId, PublicKey};
use nostr_sdk::{Keys, Kind};
use rand_chacha::{rand_core::SeedableRng, ChaCha20Rng};
use sha2::Sha256;

const WIRE_BINCODE_CONFIG: bincode::config::Configuration<
    bincode::config::LittleEndian,
    bincode::config::Varint,
    bincode::config::Limit<{ 1 << 20 }>,
> = bincode::config::standard().with_limit::<{ 1 << 20 }>();

fn fixed_scalar(byte: u8) -> Scalar {
    let mut bytes = [0u8; 32];
    bytes[31] = byte;
    Scalar::from_bytes(bytes).unwrap().non_zero().unwrap()
}

fn fixed_point(byte: u8) -> Point {
    KeyPair::new(fixed_scalar(byte)).public_key()
}

fn share_index(n: u32) -> ShareIndex {
    ShareIndex::from(core::num::NonZeroU32::new(n).unwrap())
}

fn fixed_shared_key() -> SharedKey {
    let poly = vec![fixed_point(42).mark_zero(), fixed_point(7).mark_zero()];
    SharedKey::from_poly(poly).non_zero().unwrap()
}

#[derive(Default)]
struct VectorChecker {
    failures: Vec<String>,
}

impl VectorChecker {
    fn check_bincode<T>(&mut self, name: &str, value: &T, expected_hex: &str)
    where
        T: bincode::Encode + bincode::Decode<()>,
    {
        let encoded = bincode::encode_to_vec(value, WIRE_BINCODE_CONFIG).unwrap();
        let actual_hex = hex::encode(&encoded);
        if actual_hex != expected_hex {
            self.failures.push(format!(
                "{name}:\n  expected: {expected_hex}\n  actual:   {actual_hex}"
            ));
            return;
        }

        let expected_bytes = hex::decode(expected_hex).unwrap();
        let (decoded, consumed): (T, usize) =
            bincode::decode_from_slice(&expected_bytes, WIRE_BINCODE_CONFIG).unwrap();
        assert_eq!(
            consumed,
            expected_bytes.len(),
            "trailing bytes remained when decoding {name}",
        );

        let reencoded = bincode::encode_to_vec(&decoded, WIRE_BINCODE_CONFIG).unwrap();
        assert_eq!(
            reencoded, expected_bytes,
            "re-encoding decoded {name} changed the wire bytes",
        );
    }

    async fn check_inner_event<T>(&mut self, name: &str, kind: Kind, value: &T, expected_hex: &str)
    where
        T: bincode::Encode + bincode::Decode<()>,
    {
        let prior_failures = self.failures.len();
        self.check_bincode(name, value, expected_hex);
        if self.failures.len() > prior_failures {
            return;
        }

        // Confirm `ChannelMessageDraft::app` and `decode_bincode` agree on the base64 wire payload.
        let expected_bytes = hex::decode(expected_hex).unwrap();
        let expected_b64 = BASE64.encode(&expected_bytes);
        let keys = Keys::generate();
        let draft = ChannelMessageDraft::app(kind, value, vec![]).unwrap();
        let prepared = draft.prepare(&keys).await.unwrap();
        assert_eq!(prepared.kind, kind);
        assert_eq!(prepared.content, expected_b64);

        let decoded: T = decode_bincode(&prepared).unwrap();
        let reencoded = bincode::encode_to_vec(&decoded, WIRE_BINCODE_CONFIG).unwrap();
        assert_eq!(BASE64.encode(reencoded), expected_b64);
    }

    fn finish(self) {
        assert!(
            self.failures.is_empty(),
            "wire vectors drifted:\n{}",
            self.failures.join("\n"),
        );
    }
}

#[test]
fn public_key_and_event_id_wire_encodings_are_pinned() {
    let mut checker = VectorChecker::default();
    let pubkey = PublicKey([0x11; 32]);
    checker.check_bincode(
        "PublicKey",
        &pubkey,
        "1111111111111111111111111111111111111111111111111111111111111111",
    );

    let pubkey_json = serde_json::to_string(&pubkey).unwrap();
    assert_eq!(
        pubkey_json,
        "\"1111111111111111111111111111111111111111111111111111111111111111\""
    );
    assert_eq!(
        serde_json::from_str::<PublicKey>(&pubkey_json).unwrap(),
        pubkey
    );

    let event_id = EventId([0x22; 32]);
    checker.check_bincode(
        "EventId",
        &event_id,
        "2222222222222222222222222222222222222222222222222222222222222222",
    );
    checker.finish();
}

#[test]
fn channel_init_data_and_participant_shares_wire_encodings_are_pinned() {
    let mut checker = VectorChecker::default();
    let participants = vec![
        ParticipantShares {
            pubkey: PublicKey([0x11; 32]),
            share_indices: vec![share_index(1), share_index(3)],
        },
        ParticipantShares {
            pubkey: PublicKey([0x22; 32]),
            share_indices: vec![share_index(2)],
        },
    ];
    checker.check_bincode(
        "ParticipantShares",
        &participants[0],
        "11111111111111111111111111111111111111111111111111111111111111110200000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000003",
    );

    let init_data = ChannelInitData {
        key_name: "vault".to_string(),
        purpose: KeyPurpose::Bitcoin(bitcoin::Network::Bitcoin),
        root_shared_key: fixed_shared_key(),
        participants,
    };
    let expected_hex = "057661756c7401000202fe8d1eb1bcb3432b1db5833ff5f2226d9cb5e65cee430558c18ed3a3c86ce1af025cbdf0646e5db4eaa398f365f2ea7a0e3d419b7e0330e39ce92bddedcac4f9bc02111111111111111111111111111111111111111111111111111111111111111102000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000032222222222222222222222222222222222222222222222222222222222222222010000000000000000000000000000000000000000000000000000000000000002";
    checker.check_bincode("ChannelInitData", &init_data, expected_hex);
    checker.finish();

    // Confirm `ChannelInitData::to_channel_creation_event` emits the same base64 payload.
    let creation_event = init_data.to_channel_creation_event().unwrap();
    assert_eq!(creation_event.kind, Kind::ChannelCreation);
    let raw_bytes = BASE64.decode(&creation_event.content).unwrap();
    assert_eq!(hex::encode(&raw_bytes), expected_hex);
    let decoded: ChannelInitData = decode_bincode(&creation_event).unwrap();
    assert_eq!(decoded.key_name, init_data.key_name);
    assert_eq!(decoded.purpose, init_data.purpose);
    assert_eq!(decoded.participants, init_data.participants);
}

#[tokio::test]
async fn keygen_lobby_wire_encodings_are_pinned() {
    let mut checker = VectorChecker::default();
    let meta_test = LobbyChannelMetadata {
        key_name: "test-wallet".to_string(),
        purpose: KeyPurpose::Test,
    };
    let expected_meta_test_hex = "0b746573742d77616c6c657400";
    checker.check_bincode(
        "LobbyChannelMetadata(Test)",
        &meta_test,
        expected_meta_test_hex,
    );

    let meta_nostr = LobbyChannelMetadata {
        key_name: "nostr-key".to_string(),
        purpose: KeyPurpose::Nostr,
    };
    let expected_meta_nostr_hex = "096e6f7374722d6b657902";
    checker.check_bincode(
        "LobbyChannelMetadata(Nostr)",
        &meta_nostr,
        expected_meta_nostr_hex,
    );

    checker.check_bincode("DeviceKind::Frostsnap", &DeviceKind::Frostsnap, "00");
    checker.check_bincode("DeviceKind::AppKey", &DeviceKind::AppKey, "01");

    let devices = vec![
        DeviceRegistration {
            device_id: DeviceId([0x02; 33]),
            name: "alpha".to_string(),
            kind: DeviceKind::Frostsnap,
            third_party: None,
        },
        DeviceRegistration {
            device_id: DeviceId([0x03; 33]),
            name: "beta".to_string(),
            kind: DeviceKind::AppKey,
            third_party: None,
        },
    ];
    checker.check_bincode(
        "DeviceRegistration",
        &devices[0],
        "02020202020202020202020202020202020202020202020202020202020202020205616c70686100",
    );

    let invites = vec![
        SubchannelInvite {
            recipient: DeviceId([0x04; 33]),
            ciphertext: vec![0xDE, 0xAD, 0xBE, 0xEF],
        },
        SubchannelInvite {
            recipient: DeviceId([0x05; 33]),
            ciphertext: vec![0xCA, 0xFE],
        },
    ];
    checker.check_bincode(
        "SubchannelInvite",
        &invites[0],
        "04040404040404040404040404040404040404040404040404040404040404040404deadbeef",
    );

    checker
        .check_inner_event(
            "KeygenLobbyMessage::Presence",
            KIND_FROSTSNAP_KEYGEN_LOBBY,
            &KeygenLobbyMessage::Presence,
            "00",
        )
        .await;
    checker
        .check_inner_event(
            "KeygenLobbyMessage::Register",
            KIND_FROSTSNAP_KEYGEN_LOBBY,
            &KeygenLobbyMessage::Register { devices },
            "010202020202020202020202020202020202020202020202020202020202020202020205616c70686100030303030303030303030303030303030303030303030303030303030303030303046265746101",
        )
        .await;
    checker
        .check_inner_event(
            "KeygenLobbyMessage::StartKeygen",
            KIND_FROSTSNAP_KEYGEN_LOBBY,
            &KeygenLobbyMessage::StartKeygen {
                invites,
                threshold: 2,
            },
            "020204040404040404040404040404040404040404040404040404040404040404040404deadbeef05050505050505050505050505050505050505050505050505050505050505050502cafe02",
        )
        .await;
    checker
        .check_inner_event(
            "KeygenLobbyMessage::Leave",
            KIND_FROSTSNAP_KEYGEN_LOBBY,
            &KeygenLobbyMessage::Leave,
            "03",
        )
        .await;
    checker
        .check_inner_event(
            "KeygenLobbyMessage::CancelLobby",
            KIND_FROSTSNAP_KEYGEN_LOBBY,
            &KeygenLobbyMessage::CancelLobby,
            "04",
        )
        .await;
    checker
        .check_inner_event(
            "KeygenLobbyMessage::AckKeygen",
            KIND_FROSTSNAP_KEYGEN_LOBBY,
            &KeygenLobbyMessage::AckKeygen,
            "05",
        )
        .await;
    checker.finish();

    for (meta, expected_hex) in [
        (&meta_test, expected_meta_test_hex),
        (&meta_nostr, expected_meta_nostr_hex),
    ] {
        let encoded_meta = meta.encode_content().unwrap();
        assert_eq!(
            hex::encode(BASE64.decode(&encoded_meta).unwrap()),
            expected_hex
        );
        let decoded_meta = LobbyChannelMetadata::decode_content(&encoded_meta).unwrap();
        assert_eq!(decoded_meta.key_name, meta.key_name);
        assert_eq!(decoded_meta.purpose, meta.purpose);
    }
}

#[tokio::test]
async fn keygen_protocol_wire_encodings_are_pinned() {
    let mut checker = VectorChecker::default();
    let mut rng = ChaCha20Rng::from_seed([0xA5; 32]);
    let schnorr = frostsnap_core::schnorr_fun::new_with_deterministic_nonces::<Sha256>();

    let aux_keypair = KeyPair::new(fixed_scalar(11));
    let receiver_keypair = KeyPair::new(fixed_scalar(22));
    let aux_keys = [aux_keypair.public_key()];
    let receiver_keys = [receiver_keypair.public_key()];

    let (aux_contributor, aux_input) = Contributor::<AuxContributor>::gen_keygen_input(
        &schnorr,
        1,
        &aux_keys,
        &receiver_keys,
        0,
        &mut rng,
    )
    .unwrap();
    let (_receiver_contributor, receiver_input) = Contributor::<ShareReceiver>::gen_keygen_input(
        &schnorr,
        1,
        &aux_keys,
        &receiver_keys,
        0,
        &mut rng,
    )
    .unwrap();

    let mut aggregator = certpedpop::Coordinator::new(1, 1, 1);
    aggregator
        .add_input(&schnorr, Party::AuxContributor(0), aux_input.clone())
        .unwrap();
    aggregator
        .add_input(&schnorr, Party::Receiver(0), receiver_input)
        .unwrap();
    let agg_input = aggregator
        .finish_with_fingerprint::<Sha256>(TEST_FINGERPRINT)
        .unwrap();

    let cert_scheme = vrf_cert::VrfCertScheme::<Sha256>::new(VRF_CERT_SCHEME_ID);
    let (_verified, vrf_cert) = aux_contributor
        .verify_agg_input(&schnorr, &cert_scheme, agg_input, &aux_keypair)
        .unwrap();

    let from_aux = DeviceId(aux_keypair.public_key().to_bytes());
    let from_receiver = DeviceId(receiver_keypair.public_key().to_bytes());

    let input_msg = KeygenProtocolMessage {
        from: from_aux,
        payload: RemoteKeygenPayload::Input(aux_input),
    };
    let cert_msg = KeygenProtocolMessage {
        from: from_aux,
        payload: RemoteKeygenPayload::Certification(vrf_cert),
    };
    let ack_msg = KeygenProtocolMessage {
        from: from_receiver,
        payload: RemoteKeygenPayload::Ack(SessionHash([0xCC; 32])),
    };

    checker
        .check_inner_event(
            "KeygenProtocolMessage(Input)",
            KIND_FROSTSNAP_KEYGEN_PROTOCOL,
            &input_msg,
            "03774ae7f858a9411e5ef4246b70c65aac5649980be5c17891bbec17895da008cb000102acb26e3731c3d2c76393fc4c0c91465c34481c9d2d30eaaffaedaba4641d31af4097f152c5b1b566f919c02b4ed2a77243475b73234cc2530032803eaf96122ca990a2f1059731de5ba74043c3a35293ee5d16ebae6e44b3ba210037800868910140c449bcf70b2061d7257113059450cbd8d7fc363aa1e0b36846ecebf3b52c0202f8ed6924dd0500fff550b1c09834fbdea549e01dda23e4ed8ed59d26824eef24",
        )
        .await;
    checker
        .check_inner_event(
            "KeygenProtocolMessage(Certification)",
            KIND_FROSTSNAP_KEYGEN_PROTOCOL,
            &cert_msg,
            "03774ae7f858a9411e5ef4246b70c65aac5649980be5c17891bbec17895da008cb0102b0aa8b1fd95b6d2297a15c93ced6931b0892928a217e8ef8ec403d338fcb319bc558e1914a2a362e7c1c46980c369866312e0726426fce2ac6faae28346fef82a0d84a45917f0ccadd16a15c29da05f0ed90529897c670f56cc45988b3cee7c2",
        )
        .await;
    checker
        .check_inner_event(
            "KeygenProtocolMessage(Ack)",
            KIND_FROSTSNAP_KEYGEN_PROTOCOL,
            &ack_msg,
            "03421f5fc9a21065445c96fdb91c0c1e2f2431741c72713b4b99ddcb316f31e9fc02cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc",
        )
        .await;
    checker.finish();
}

#[tokio::test]
async fn recovery_lobby_wire_encodings_are_pinned() {
    let mut checker = VectorChecker::default();
    let meta_none = RecoveryChannelMetadata {
        key_name: "recover-me".to_string(),
        purpose: KeyPurpose::Test,
        threshold_hint: None,
    };
    let expected_meta_none_hex = "0a7265636f7665722d6d650000";
    checker.check_bincode(
        "RecoveryChannelMetadata(None)",
        &meta_none,
        expected_meta_none_hex,
    );

    let meta_some = RecoveryChannelMetadata {
        key_name: "vault".to_string(),
        purpose: KeyPurpose::Bitcoin(bitcoin::Network::Signet),
        threshold_hint: Some(2),
    };
    let expected_meta_some_hex = "057661756c7401030102";
    checker.check_bincode(
        "RecoveryChannelMetadata(Some)",
        &meta_some,
        expected_meta_some_hex,
    );

    let share_post = SharePost {
        device_id: DeviceId([0x06; 33]),
        device_name: "backup-one".to_string(),
        device_kind: DeviceKind::Frostsnap,
        share_image: ShareImage {
            index: share_index(1),
            image: fixed_point(42).mark_zero(),
        },
        needs_consolidation: true,
        third_party: None,
    };
    checker.check_bincode(
        "SharePost",
        &share_post,
        "0606060606060606060606060606060606060606060606060606060606060606060a6261636b75702d6f6e6500000000000000000000000000000000000000000000000000000000000000000102fe8d1eb1bcb3432b1db5833ff5f2226d9cb5e65cee430558c18ed3a3c86ce1af01",
    );

    checker
        .check_inner_event(
            "RecoveryLobbyMessage::Presence",
            KIND_FROSTSNAP_RECOVERY_LOBBY,
            &RecoveryLobbyMessage::Presence,
            "00",
        )
        .await;
    checker
        .check_inner_event(
            "RecoveryLobbyMessage::Share",
            KIND_FROSTSNAP_RECOVERY_LOBBY,
            &RecoveryLobbyMessage::Share(share_post),
            "010606060606060606060606060606060606060606060606060606060606060606060a6261636b75702d6f6e6500000000000000000000000000000000000000000000000000000000000000000102fe8d1eb1bcb3432b1db5833ff5f2226d9cb5e65cee430558c18ed3a3c86ce1af01",
        )
        .await;
    checker
        .check_inner_event(
            "RecoveryLobbyMessage::Finish",
            KIND_FROSTSNAP_RECOVERY_LOBBY,
            &RecoveryLobbyMessage::Finish {
                share_refs: vec![EventId([0x31; 32]), EventId([0x32; 32])],
            },
            "020231313131313131313131313131313131313131313131313131313131313131313232323232323232323232323232323232323232323232323232323232323232",
        )
        .await;
    checker
        .check_inner_event(
            "RecoveryLobbyMessage::Leave",
            KIND_FROSTSNAP_RECOVERY_LOBBY,
            &RecoveryLobbyMessage::Leave,
            "03",
        )
        .await;
    checker
        .check_inner_event(
            "RecoveryLobbyMessage::CancelLobby",
            KIND_FROSTSNAP_RECOVERY_LOBBY,
            &RecoveryLobbyMessage::CancelLobby,
            "04",
        )
        .await;
    checker.finish();

    for (meta, expected_hex) in [
        (&meta_none, expected_meta_none_hex),
        (&meta_some, expected_meta_some_hex),
    ] {
        let encoded_meta = meta.encode_content().unwrap();
        assert_eq!(
            hex::encode(BASE64.decode(&encoded_meta).unwrap()),
            expected_hex
        );
        let decoded_meta = RecoveryChannelMetadata::decode_content(&encoded_meta).unwrap();
        assert_eq!(decoded_meta.key_name, meta.key_name);
        assert_eq!(decoded_meta.purpose, meta.purpose);
        assert_eq!(decoded_meta.threshold_hint, meta.threshold_hint);
    }
}

#[test]
fn nostr_profile_json_wire_encodings_are_pinned() {
    let minimal = NostrProfile {
        name: Some("alice".to_string()),
        ..Default::default()
    };
    let minimal_json = serde_json::to_string(&minimal).unwrap();
    assert_eq!(minimal_json, r#"{"name":"alice"}"#);
    assert_eq!(
        serde_json::from_str::<NostrProfile>(&minimal_json).unwrap(),
        minimal
    );

    let populated = NostrProfile {
        pubkey: Some(PublicKey([0xAB; 32])),
        name: Some("alice".to_string()),
        display_name: Some("Alice".to_string()),
        about: Some("Signer".to_string()),
        picture: Some("https://example.invalid/a.png".to_string()),
        banner: Some("https://example.invalid/b.png".to_string()),
        nip05: Some("alice@example.invalid".to_string()),
        website: Some("https://example.invalid".to_string()),
    };
    let populated_json = serde_json::to_string(&populated).unwrap();
    assert_eq!(
        populated_json,
        concat!(
            r#"{"pubkey":"abababababababababababababababababababababababababababababababab","#,
            r#""name":"alice","display_name":"Alice","about":"Signer","#,
            r#""picture":"https://example.invalid/a.png","#,
            r#""banner":"https://example.invalid/b.png","#,
            r#""nip05":"alice@example.invalid","website":"https://example.invalid"}"#,
        ),
    );
    assert_eq!(
        serde_json::from_str::<NostrProfile>(&populated_json).unwrap(),
        populated
    );
}

/// Lobby keys bind the host into the channel id and the shared secret, and invite links carry
/// the host or the accepted creation event. Changing any of these bytes cuts members off from
/// lobbies and wallets that other versions made.
#[test]
fn lobby_channel_keys_and_invite_links_are_pinned() {
    const HOST_1G: &str = "79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798";
    let host = PublicKey(hex::decode(HOST_1G).unwrap().try_into().unwrap());
    for (secret, channel_id, shared_secret) in [
        (
            [0x5c; 16],
            "02e0d3ec50a8d6bb31fba6d2dfd4100c9172109c71d698c4c8699feed2f638f1",
            "179fce87464370ca0714a787e5ce7d35660413b8d20fdd7a1f4b15cf505f1102",
        ),
        (
            [0x42; 16],
            "14f9dae107979d309859cb1e698c130f37c96d433db40f6a9a3dce2eac48fac9",
            "69577eaf99853243799afe24d585c3a7c8f02a751cae92eb1931e2e6ed0345e3",
        ),
    ] {
        let keys = ChannelKeys::for_lobby(&ChannelSecret(secret), &host);
        assert_eq!(keys.channel_id_hex(), channel_id);
        assert_eq!(hex::encode(keys.shared_secret), shared_secret);
    }

    let secret_hex = "5c".repeat(16);
    let lobby = LobbyInvite {
        secret: ChannelSecret([0x5c; 16]),
        host,
    };
    let wallet = WalletInvite {
        secret: ChannelSecret([0x5c; 16]),
        creation_event_id: EventId([0x31; 32]),
    };
    assert_eq!(
        lobby.keygen_link(),
        format!("frostsnap://keygen/{secret_hex}/{HOST_1G}")
    );
    assert_eq!(
        wallet.link(),
        format!("frostsnap://channel/{secret_hex}/{}", "31".repeat(32))
    );
    assert_eq!(
        lobby.recovery_link(),
        format!("frostsnap://recovery/{secret_hex}/{HOST_1G}")
    );
    assert_eq!(
        [
            lobby.keygen_link().len(),
            wallet.link().len(),
            lobby.recovery_link().len()
        ],
        [116, 117, 118]
    );
}
