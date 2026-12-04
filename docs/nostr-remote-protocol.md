# Frostsnap Nostr Remote Protocol

This document describes how Frostsnap coordinators run threshold key generation, signing and wallet
recovery over Nostr relays. Each participant runs their own coordinator app with their own hardware
signers over USB, and the coordinators exchange protocol messages through encrypted Nostr channels.

The Rust types this document names are the authority. If this document and the code disagree, the
code is right and this document has a bug.

The companion wire-vector suite (`frostsnap_nostr/tests/wire_vectors.rs` and
`frostsnap_nostr/src/signing/events.rs` in PR #707) pins the message bytes in section 7, and
`frostsnap_nostr/src/channel.rs` pins `channel_id` and `shared_secret` in section 1. Nothing pins the
other values and layouts in this document. They include section 1's `channel_secret`, the NIP-44
size limits, and the sign task, DKG and `GroupSignReq` layouts in sections 4 and 5.

Paths are relative to the workspace crates. `nostr::` means `frostsnap_nostr` and `core::` means
`frostsnap_core`. The encodings follow the dependency versions in `Cargo.lock`, which are
`bincode 2.0.1`, `nostr 0.44.8`, `nostr-sdk 0.44.1`, `nostr-relay-pool 0.44.3`, `schnorr_fun 0.13.0`,
`secp256kfun 0.12.1`, `vrf_fun 0.12.1`, `bitcoin 0.32.8` and `rand_chacha 0.3.1`.

The key words MUST, MUST NOT, SHOULD and MAY are used as described in RFC 2119.

> **Draft status.** This document describes the protocol as implemented on `pr509-stack`
> (`7100ee45`). Parts marked provisional, such as signing subset selection and the open items in
> section 10, will change before the wire format is frozen. Where the `nostr-phase0-fixes` branch
> changes the behavior, one sentence at that place says how.

## 1. Channels

Every coordination session lives in an encrypted Nostr channel derived from a 16-byte
`nostr::ChannelSecret`.

### Derivation

Channel derivation uses one tagged SHA-256 helper, `nostr::channel::prefix_hash`.

```text
prefix_hash(prefix, data) = SHA-256(u8(len(prefix)) || prefix_utf8 || data)
```

`len(prefix)` is one unsigned byte. The UTF-8 bytes of `prefix` follow it, and then `data`.

The source of the 16-byte `ChannelSecret` depends on the channel type.

- A keygen lobby, a keygen protocol subchannel and a recovery lobby each use 16 fresh random bytes
  from a CSPRNG (`ChannelSecret::random`).
- A wallet signing channel derives its secret from the wallet's 32-byte `core::AccessStructureId`
  (`ChannelSecret::from_access_structure_id`).

  ```text
  channel_secret = prefix_hash("NOSTR_CHANNEL_SECRET/6", access_structure_id)[0..16]
  ```

  > **Provisional tag.** Tests pin the `"NOSTR_CHANNEL_SECRET/6"` domain tag today, and changing the
  > tag after release cuts existing wallets off from their channel history. Maintainers should
  > decide whether to rename the `/6` suffix before shipping.

`core::AccessStructureId::from_root_shared_key` hashes the wallet's application polynomial. The
application polynomial is the root polynomial with only its constant term moved to the application
key `m/0` (`docs/key-derivation-design.md`).

```text
I                   = HMAC-SHA512(key = [0x00; 32], data = ser33(root_poly[0]) || u32_be(0))
app_poly            = [root_poly[0] + (int_be(I[0..32]) mod n)·G, root_poly[1], …, root_poly[t-1]]
access_structure_id = SHA-256(u8(19) || "ACCESS_STRUCTURE_ID" || ser33(app_poly[0]) || … || ser33(app_poly[t-1]))
```

`ser33` is the 33-byte compressed SEC1 encoding, and the coefficient list has no length prefix.

From any 16-byte `ChannelSecret`, `nostr::ChannelKeys::from_channel_secret` derives two 32-byte
values.

```text
channel_id    = prefix_hash("NOSTR_CHANNEL_ID",            channel_secret)
shared_secret = prefix_hash("NOSTR_CHANNEL_SHARED_SECRET", channel_secret)
```

- `channel_id` (`nostr::channel::NostrChannelId`) is the public tag value that relays index under
  `h`, written as 64 lowercase hex characters.
- `shared_secret` is the symmetric 32-byte key that encrypts and authenticates every outer event in
  the channel.

A keygen or recovery lobby binds its host into its keys. `ChannelKeys::for_lobby` derives both
values from the 16-byte channel secret followed by the host's 32-byte pubkey.

```text
channel_id    = prefix_hash("NOSTR_LOBBY_CHANNEL_ID/1",    channel_secret || host_pubkey)
shared_secret = prefix_hash("NOSTR_LOBBY_SHARED_SECRET/1", channel_secret || host_pubkey)
```

`host_pubkey` is the 32-byte x-only key from the invite link. A wallet signing channel and a keygen
protocol subchannel keep `from_channel_secret`. Changing the host's key in a link lands a joiner in
a different, empty channel. On `7100ee45`, lobbies use `from_channel_secret`, and
`nostr-phase0-fixes` adds `for_lobby`.

#### Vector

`frostsnap_nostr/src/channel.rs` (`channel_keys_from_access_structure_id_are_pinned`) pins
`channel_id` and `shared_secret` for `AccessStructureId([0x42; 32])`. No test pins the intermediate
`channel_secret`, so its row is for reference only.

| Value | Hex |
| ----- | --- |
| `access_structure_id` | `4242424242424242424242424242424242424242424242424242424242424242` |
| `channel_secret` | `84d58cf23317d632fe913e68b7a00efa` |
| `channel_id` | `1313de94eb60f7f5b4958b5d213217e3f385d6a7763921ec58248b47559a4af2` |
| `shared_secret` | `ecd65643e33beb64b70f3d8560dbd517ee90a861c560c3400752a6bc2f9f2fc1` |

#### Lobby vector

`frostsnap_nostr/src/channel.rs` (`lobby_channel_keys_are_pinned`) pins `channel_id` and
`shared_secret` for two channel secrets, both with the host key 1·G.
`lobby_channel_keys_and_invite_links_are_pinned` in PR #707 pins the same values.

| Value | Hex |
| ----- | --- |
| `host_pubkey` (x-only 1·G) | `79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798` |
| `channel_secret` | `5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c` |
| `channel_id` | `02e0d3ec50a8d6bb31fba6d2dfd4100c9172109c71d698c4c8699feed2f638f1` |
| `shared_secret` | `179fce87464370ca0714a787e5ce7d35660413b8d20fdd7a1f4b15cf505f1102` |
| `channel_secret` | `42424242424242424242424242424242` |
| `channel_id` | `14f9dae107979d309859cb1e698c130f37c96d433db40f6a9a3dce2eac48fac9` |
| `shared_secret` | `69577eaf99853243799afe24d585c3a7c8f02a751cae92eb1931e2e6ed0345e3` |

### Invites

A `ChannelSecret` travels out of band as a URI. The scheme selects the UI flow, and the second
segment says whom to trust.

| Flow | URI | Builder and parser (`nostr::channel`) |
| ---- | --- | ------------------------------------- |
| Wallet signing channel | `frostsnap://channel/<32-hex secret>/<64-hex creation event id>` | `WalletInvite::link` and `parse_frostsnap_link` |
| Keygen lobby | `frostsnap://keygen/<32-hex secret>/<64-hex host pubkey>` | `LobbyInvite::keygen_link` and `parse_keygen_link` |
| Recovery lobby | `frostsnap://recovery/<32-hex secret>/<64-hex leader pubkey>` | `LobbyInvite::recovery_link` and `parse_recovery_link` |

Emitters write lowercase hex. Parsers require the exact lowercase prefix, 32 hex characters, one
`/`, 64 hex characters and no trailing text. Hex is case-insensitive. A lobby pubkey MUST decode to
a valid x-only secp256k1 point. A wallet link's second segment is the inner ID of the kind-40
creation event that the sender's client accepted. Parsers MUST reject a link that carries only the
secret, because accepting one would let anyone strip the second segment. Keygen, wallet and
recovery links are 116, 117 and 118 bytes, which fit QR version 6 in byte mode at error-correction
level L. On `7100ee45`, each link carries only the secret, and `nostr-phase0-fixes` adds the second
segment.

## 2. Outer events

Every message on the wire is a standard NIP-01 Nostr event that wraps an encrypted inner event
(`frostsnap_nostr/src/channel_runner.rs`, `send_prepared_message` and `decrypt_inner_event`).

| Field | Value |
| ----- | ----- |
| `kind` | `4` (`Kind::Custom(4)`) |
| `pubkey` and `sig` | A fresh random throwaway secp256k1 keypair for each outer event (`Keys::generate()`) |
| `created_at` | The current Unix time in seconds |
| `tags` | `["h", "<channel_id_hex>"]`, plus an optional NIP-40 `["expiration", "<unix_secs>"]` |
| `content` | Standard Base64 (RFC 4648 with `+`, `/` and `=` padding) of the raw NIP-44 v2 payload |

### Subscriptions

Clients subscribe to and sync a channel with this NIP-01 filter.

```json
{ "kinds": [4], "#h": ["<64-char-lowercase-hex-channel_id>"] }
```

### Expiration

Short-lived channels put an `["expiration", "<unix_secs>"]` tag on every outer event, computed as
`Timestamp::now() + ttl`.

| Channel | Constant | TTL |
| ------- | -------- | --- |
| Wallet signing channel | none | No `expiration` tag |
| Keygen lobby | `nostr::keygen::KEYGEN_MESSAGE_TTL` | 24 hours (`86,400` s) |
| Keygen protocol subchannel | `nostr::keygen::KEYGEN_MESSAGE_TTL` | 24 hours (`86,400` s) |
| Recovery lobby | `nostr::recovery::RECOVERY_MESSAGE_TTL` | 30 days (`2,592,000` s) |

Expiration is advisory, and nothing authenticates the tag.

- Relays MAY ignore the tag and keep expired events.
- `nostr-relay-pool 0.44.3` drops expired events as they arrive from a relay. The runner's replay
  from its local database doesn't check `expiration`, so whether an expired event replays from the
  cache depends on the database.
- The tag sits outside the encrypted payload. A relay, or anyone who sees the `h` tag, can copy an
  outer event's `content` into a new outer event with a later expiration or none, and receivers
  accept the copy. So the TTL guarantees neither deletion nor freshness.

### Encryption

The outer `content` encrypts the UTF-8 JSON bytes of the signed inner event with NIP-44 v2
(`nostr_sdk::nips::nip44::v2::encrypt_to_bytes`). It differs from standard peer-to-peer NIP-44 in
one deliberate way.

- The 32-byte NIP-44 conversation key is `channel_keys.shared_secret`, passed directly to
  `ConversationKey::new(shared_secret)`. There's no secp256k1 ECDH step and no
  `HKDF-extract("nip44-v2", …)` step, so every holder of the channel secret shares the same
  conversation key.
- Each message is then encrypted as standard NIP-44 v2. The sender samples a random 32-byte `nonce`,
  derives 76 bytes of message keys with `HKDF-expand(shared_secret, nonce, 76)` (a 32-byte ChaCha20
  key, a 12-byte ChaCha20 nonce and a 32-byte HMAC-SHA256 key), pads the plaintext with its 2-byte
  big-endian length prefix and NIP-44 chunked zero padding, encrypts with ChaCha20, and computes
  `mac = HMAC-SHA256(hmac_key, nonce || ciphertext)`.
- The raw payload before Base64 encoding is
  `0x02 || nonce[32] || ciphertext[2 + padded_len] || mac[32]`.
- A sender MUST put version byte `0x02` first. The MAC doesn't cover the version byte, so receivers
  MUST reject any other value. `nostr 0.44.8`'s `v2::decrypt_to_bytes`, which `decrypt_inner_event`
  calls directly, skips byte 0, so `7100ee45` accepts any version byte.
- A sender's plaintext MUST be 1 to 65,408 bytes long. `nostr 0.44.8` sets
  `MAX_SUPPORTED_PLAINTEXT_SIZE = 65_536 - 128` because it implements only NIP-44's original 2-byte
  length prefix, while upstream NIP-44 also specifies an extended 6-byte prefix for up to
  `2^32 - 1` bytes. Its decoder accepts any 2-byte length up to 65,535 whose padding and payload
  size check out, so 65,408 bytes is the sending limit and 65,535 bytes the receiving limit. Binary
  app payloads are Base64-encoded inside the inner JSON event, so a bincode app payload has room for
  about 48 KiB under `nostr 0.44.8`.
- Receivers MUST enforce the encoded length bound before Base64 decoding, which is at most 87,472
  Base64 characters for `MAX_PAYLOAD_SIZE = 65,603`. They MUST reject empty `content`, invalid
  Base64, payloads shorter than 99 bytes or longer than 65,603 bytes, a failed HMAC-SHA256 check,
  invalid padding and non-UTF-8 plaintext. On `7100ee45`, `decrypt_inner_event` runs an unbounded
  `BASE64.decode` before NIP-44 checks `MAX_PAYLOAD_SIZE`. The live receive path also logs
  `tracing::warn!(event_id, error = %e)` when decryption or parsing fails, and a
  `serde_json::from_str(&decrypted)` error can echo fragments of the decrypted string before the
  inner signature is checked. `nostr-phase0-fixes` checks the Base64 length first and logs only the
  JSON error's category.

## 3. Inner events

Decrypting an outer event yields the UTF-8 JSON of a complete, signed NIP-01 Nostr event
(`nostr_sdk::Event`).

### Verification

- A receiver MUST parse the JSON as a NIP-01 event and check both its event `id` (SHA-256 of the
  canonical `[0, pubkey, created_at, kind, tags, content]` array) and its BIP-340 Schnorr signature
  (`inner_event.verify()`) before acting on the event. It drops invalid inner events.
- `inner.pubkey` is the sender's long-term Nostr identity (`nostr::NostrIdentity`). The one
  exception is a signing channel's creation event (kind `40`), which a throwaway keypair signs
  (`ChannelInitData::to_channel_creation_event`). When `ChannelRunner::signing_channel()` is set, the
  runner leaves that throwaway author out of `ChannelState.members`.
- Protocol cross-references always use inner event IDs and never outer throwaway event IDs. Tags
  reference events with plain NIP-10 `e` tags, `["e", "<64-char-lowercase-hex-inner-id>"]`, with no
  relay hint or marker. `extract_e_tag` takes the first valid `e` tag, and `extract_e_tags` takes
  all valid `e` tags in tag order. `nostr-phase0-fixes` makes `extract_e_tag` read only the first
  `e` tag and drop the reference when that tag is invalid.

### Kinds

| Kind | Constant | Content | `e` tags | Channels |
| ---- | -------- | ------- | -------- | -------- |
| `0` | `Kind::Metadata` | NIP-01 metadata JSON (`nostr_sdk::Metadata`) | None | All user channels |
| `40` | `Kind::ChannelCreation` | Base64(bincode) channel init or metadata | None | Signing channel, keygen lobby, recovery lobby |
| `42` | `Kind::ChannelMessage` | Plain UTF-8 text | 0, or 1 for `reply_to` | Signing channel (lobbies ignore kind `42`) |
| `7800` | `KIND_FROSTSNAP_RECEIVE_ADDRESS` | Base64(bincode `ReceiveAddressPayload`) | None | Signing channel |
| `9001` | `KIND_FROSTSNAP_SIGNING` | Base64(bincode `SigningMessage`) | 0 for `Request`, 1 for `Offer`, `Partial` and `Cancel` | Signing channel |
| `9002` | `KIND_FROSTSNAP_KEYGEN_LOBBY` and `KIND_FROSTSNAP_KEYGEN_PROTOCOL` | Base64(bincode `KeygenLobbyMessage` or `KeygenProtocolMessage`) | Set per message (section 4) | Keygen lobby and keygen subchannel |
| `9003` | `KIND_FROSTSNAP_RECOVERY_LOBBY` | Base64(bincode `RecoveryLobbyMessage`) | None | Recovery lobby |

Emitters MUST send exactly the `e` tags in this table. Receivers on `7100ee45` read the first valid
`e` tag where they expect a single tag and ignore the rest.

### Encoding

All binary inner-event payloads (kinds `40`, `7800`, `9001`, `9002` and `9003`) are encoded with
`nostr::channel_runner::BINCODE_CONFIG` and wrapped in standard Base64.

- `BINCODE_CONFIG` is the bincode 2 standard config with a limit of `1 << 20` bytes
  (`with_limit::<{ 1 << 20 }>`). It's little-endian with variable-length integers. An unsigned
  integer up to 250 takes 1 byte, and a larger value takes a marker byte (`251`, `252` or `253`)
  followed by a 2-, 4- or 8-byte little-endian `u16`, `u32` or `u64`. Signed integers (`i32`, `i64`)
  are zigzag-encoded first (`(n << 1) ^ (n >> (bits - 1))`) and then written as unsigned varints.
- The limit counts bytes read and, for bincode's own `Decode` impls, the memory a collection claims
  before the decoder fills the collection. Inside fields marked `#[bincode(with_serde)]`, strings
  and serde byte buffers still go through bincode's own decoder and count, while the memory of
  sequences and maps goes uncounted. `WireSignTask::Nostr` and parts of `TransactionTemplate` decode
  through serde, so the limit doesn't cap their heap use at 1 MiB. A `WireSignTask::Nostr` whose
  45,000 empty tags fit in about 45 KB decodes under `BINCODE_CONFIG` and allocates about 2 MiB,
  while the same shape through bincode's own `Vec` decoder fails with `LimitExceeded`.
- Each enum variant starts with its 0-based variant index as a varint (`0x00`, `0x01`, …). `Vec<T>`
  and `String` start with their element or UTF-8 byte count as a varint. `Option<T>` is `0x00` for
  `None` and `0x01` followed by `T` for `Some(T)`. `bool` is `0x00` for `false` and `0x01` for
  `true`. `BTreeSet<T>` is a count followed by the elements in ascending order.
- Fixed-size arrays and primitives carry no length prefix.

| Type | Encoding |
| ---- | -------- |
| `nostr::PublicKey` | 32 raw bytes, an x-only secp256k1 key. JSON uses a 64-character lowercase hex string. |
| `nostr::EventId`, `WireEventId` | 32 raw bytes. |
| `core::DeviceId` | 33 raw bytes, a compressed SEC1 secp256k1 point. A coordinator's ID is `0x02 \|\| xonly_pubkey`. |
| `ShareIndex` | A 32-byte big-endian non-zero secp256k1 scalar. Index `#0`, which threshold-1 backup cards use, has no encoding. |
| `Point` that may be zero (`SharedKey` coefficients after the first, `ShareImage.image`) | 33 bytes, compressed SEC1 (`0x02` or `0x03` followed by `x`), or 33 zero bytes for the point at infinity. |
| `SharedKey` | A varint coefficient count (the threshold) followed by that many 33-byte points. The count MUST be at least 1, and the first coefficient MUST NOT be zero. |
| `ShareImage` | A 32-byte non-zero `ShareIndex` followed by a 33-byte point. |
| `binonce::Nonce` (`ParticipantBinonces`) | 66 bytes, two non-zero 33-byte compressed points `[R_1, R_2]`. |
| `binonce::Nonce<Zero>` (`GroupSignReq.agg_nonces`) | 66 bytes, two 33-byte points that may be zero. |
| `SignatureShare` | A 32-byte big-endian scalar that may be zero. |
| `RemoteSignRandomness`, `SessionHash` | 32 raw bytes. |
| `core::device::KeyPurpose` | `0x00` is `Test`. `0x01 <net>` is `Bitcoin(bitcoin::Network)`, where `<net>` is `0x00` Bitcoin, `0x01` Testnet, `0x02` Testnet4, `0x03` Signet or `0x04` Regtest. `0x02` is `Nostr`. |
| `nostr::keygen::DeviceKind` | `0x00` is `Frostsnap` and `0x01` is `AppKey`. |
| `nostr::keygen::ThirdPartySigner` | `manufacturer: String` followed by `model: String`. Each field MUST be 1 to 32 bytes of printable ASCII (`0x20` to `0x7e`) with no space at either end. |

`decode_bincode` calls `bincode::decode_from_slice` and ignores any bytes after a valid value.
On `7100ee45`, encoders MUST NOT emit trailing bytes. `nostr-phase0-fixes` defines extensions,
which a sender writes after a message's own bytes for fields that older members don't know. A
member that doesn't know an extension decodes the message as before and skips the extension.
Encoders MUST NOT emit trailing bytes other than an extension this spec defines. A receiver that
can't decode an extension MUST ignore the extension and still process the message.

### Profiles

`nostr::NostrIdentity` has two modes (`frostsnap_nostr/src/identity.rs`).

- **`Imported { nsec, cached_profile }`.** The user brought an existing Nostr key whose public
  kind-0 profile already lives on public relays. The client MUST NOT publish an encrypted kind-0
  event inside any channel. Peers fetch its public kind-0 metadata from relays, checking their local
  database first, with a 5-second timeout.
- **`Generated { nsec, name, created_at }`.** The app generated the key, and the key has no public
  kind-0 profile. Once the runner's first local database replay finishes, the client compares the
  runner's folded profile for the local pubkey with the desired profile. If the two differ, it
  publishes an encrypted kind-0 inner event whose `content` is
  `serde_json::to_string(&nostr_sdk::Metadata)`. That JSON carries `name` and every other profile
  field that isn't `None`. The author comes from `inner.pubkey`, and the JSON has no `pubkey` field.
  `in_channel_profile` and `publish_profile` don't use `Generated.created_at` today, and
  `publish_profile` stamps the inner event with the current time.

In `ChannelRunner` (`process_inner_event` and the runner's `profile_rx` branch), an in-channel kind-0
event always wins over a profile fetched from public relays. Among several in-channel kind-0 events
from the same author, the one with the strictly greater `inner.created_at` wins, and equal or older
timestamps are ignored. A fetched public profile is written only when the author has no in-channel
profile.

`nostr::NostrProfile` has an optional `pubkey` field for app-side storage, such as
`NostrIdentity::Imported::cached_profile`. Kind-0 inner events serialize `nostr_sdk::Metadata`,
which has no `pubkey` field, and take the author from `inner.pubkey`.

### Creation

Every channel passes kind-40 (`Kind::ChannelCreation`) inner events through a creation check, and
the runner ignores an event that fails the check. A keygen or recovery lobby accepts only a kind-40
whose `inner.pubkey` equals the host or leader pubkey in the invite link. A signing channel applies
the rules in section 5. `ChannelRunner` latches the first accepted kind-40 it processes into
`ChannelState.creation_event`. Replay and relay lookups run oldest first, so after a complete read
the oldest accepted event wins. A member whose read was incomplete, or who gets a creation event
live, keeps the first one it processes, so two members can keep different accepted events.
`nostr-phase0-fixes` breaks a same-second tie the same way in the replay and in the creation lookup,
taking the higher outer event ID first. Later accepted kind-40 events don't replace the first,
though each one still emits `ChannelRunnerEvent::CreationEventReceived`. On `7100ee45`, the runner
has no creation check and latches the first kind-40 from any author, and `nostr-phase0-fixes` adds
the checks.

## 4. Keygen

Remote key generation runs in two channels. Participants meet in a keygen lobby, register devices
and agree on the participant set. The selected coordinators then run the `certpedpop` DKG in a
private keygen protocol subchannel. Both channels set NIP-40 `expiration` to 24 hours
(`KEYGEN_MESSAGE_TTL`).

### Lobby

1. The host generates a random 16-byte `ChannelSecret`, shares
   `frostsnap://keygen/<secret hex>/<host pubkey hex>`, derives the lobby keys with
   `ChannelKeys::for_lobby`, and builds a kind-40 `ChannelCreation` event, signed by the host, that
   carries `LobbyChannelMetadata`.

   ```rust
   pub struct LobbyChannelMetadata {
       pub key_name: String,
       pub purpose: KeyPurpose,
   }
   ```

   Joiners accept only a creation event signed by the host in the link. When it arrives, the lobby
   sets `lobby.initiator = Some(creation.pubkey)`, fills in `key_name` and `purpose`, and adds the
   host to `lobby.participants` with status `Joining`.
2. Joiners open the lobby without an `init_event` and immediately dispatch
   `KeygenLobbyMessage::Presence`, so peers add them as `Joining`. `nostr-phase0-fixes` holds every
   keygen and recovery lobby send until `ChannelRunnerEvent::ReplayComplete` and gives each member's
   lobby messages strictly rising `created_at` values, so a new handle's first message sorts after
   the messages an earlier handle sent. On that branch, `leave` first stops the automatic
   `Presence` or waits for it to go out, so a joiner who leaves at once stays gone.

### Messages (kind `9002`)

```rust
pub enum KeygenLobbyMessage {
    Presence,                                                // 0x00, no e-tags
    Register { devices: Vec<DeviceRegistration> },           // 0x01, no e-tags
    StartKeygen { invites: Vec<SubchannelInvite>, threshold: u16 }, // 0x02, e-tags = Register IDs
    Leave,                                                   // 0x03, no e-tags
    CancelLobby,                                             // 0x04, no e-tags
    AckKeygen,                                               // 0x05, e-tag = StartKeygen ID
}

pub struct DeviceRegistration {
    pub device_id: DeviceId,  // 33 bytes
    pub name: String,
    pub kind: DeviceKind,     // 0x00 Frostsnap | 0x01 AppKey
    // nostr-phase0-fixes: a third-party signer travels in the Register extension.
}

pub struct SubchannelInvite {
    pub recipient: DeviceId,  // 0x02 || recipient_xonly_pubkey (33 bytes)
    pub ciphertext: Vec<u8>,  // raw NIP-44 v2 bytes (99 bytes for a 16-byte secret)
}
```

- **`Presence` (`0x00`).** The lobby adds an unknown sender to `participants` as `Joining`. A
  `Ready` participant stays `Ready`. `nostr-phase0-fixes` counts a `Presence` or `Register` only
  when it's newer than the author's latest `Leave`, and a `Leave` in the same second wins, so an
  older `Leave` that arrives late doesn't remove a member who came back.
- **`Register` (`0x01`).** The lobby sets the sender's `devices`, `register_event_id` and status
  `Ready`, and the new `Register` replaces any earlier one from that author. Each `device_id` MUST
  be a valid compressed secp256k1 point, distinct within the registration and distinct from the
  sender's own coordinator ID (`0x02 || author_xonly_pubkey`). When a `Register` arrives before any
  keygen has resolved, the lobby retries the earliest held `StartKeygen` that references the
  `Register`, ordered by `(created_at, event_id)`. Receivers MUST consider only starts from
  `lobby.initiator` for this retry. On `7100ee45`, `Register` doesn't validate points, duplicates or
  coordinator-ID collisions (F8), and the retry doesn't filter on the author (F7).
  `nostr-phase0-fixes` adds the device checks, retries only the initiator's starts, and keeps the
  `Register` with the newest `created_at`, taking the lower event ID when two share a second.
  - **Extension.** On `nostr-phase0-fixes`, a `Register` can carry each device's third-party signer
    after the message, as a `Vec<Option<ThirdPartySigner>>` with one entry per device, in the order
    of `devices`. A sender writes the extension only when a device is a signer from another
    manufacturer, so a `Register` without one keeps its old bytes. Such a device keeps `kind` set to
    `Frostsnap`, since older members know only `Frostsnap` and `AppKey`, and the device isn't an app
    key. A receiver ignores an extension that doesn't decode or doesn't have one entry per device,
    and drops an entry whose fields break the `ThirdPartySigner` rules. A signer is shown to people
    and nothing else. Receivers MUST NOT decide what a device may do from the signer. A receiver
    reads the extension wherever it reads a `Register`, including a `Register` it fetches for a
    `StartKeygen`.
- **`StartKeygen` (`0x02`).**
  - The host selects an ordered list of coordinators (`Vec<SelectedCoordinator>`), generates a
    fresh random 16-byte `protocol_secret`, and encrypts the secret separately for each selected
    coordinator with standard NIP-44 v2 ECDH.

    ```text
    shared_x         = x-coordinate of host_secret_key · lift_x(recipient_pubkey)   (32 bytes, unhashed)
    conversation_key = HKDF-extract(salt = "nip44-v2", ikm = shared_x)              (ConversationKey::derive)
    ciphertext       = nip44::v2::encrypt_to_bytes(&conversation_key, &protocol_secret.0)
    ```

    `SubchannelInvite.ciphertext` holds the raw 99-byte NIP-44 v2 payload
    (`0x02 || nonce[32] || ciphertext[34] || mac[32]`). The payload isn't Base64, because it
    travels inside bincode.
  - The `StartKeygen` inner event carries one `e` tag per selected coordinator, in order, and each
    tag names that coordinator's `Register` inner event ID.
  - **Device order.** Concatenating each referenced `Register`'s `devices` in `e`-tag order gives
    `devices_in_order()`. Positional 1-based share indices (`1, 2, …, n`) follow this exact order.
    Every coordinator MUST agree on this list, or the DKG won't converge.
  - **Receiver checks.** A receiver MUST apply these checks in `process_event`
    (`frostsnap_nostr/src/keygen/lobby.rs`).
    1. The lobby MUST NOT be cancelled. `7100ee45` doesn't check `lobby.cancelled` before a start.
    2. The author MUST equal `lobby.initiator`, and the lobby ignores starts from anyone else. A
       start that arrives before the creation event has no known initiator, so the lobby ignores
       the start, and the creation event doesn't trigger a retry. Only a later `Register` that the
       start references triggers a retry. `nostr-phase0-fixes` retries held starts from the
       initiator when the creation event arrives. It also ignores a host's `StartKeygen` or
       `CancelLobby` whose inner `created_at` isn't newer than the creation event's, since the
       host's clock stamps its own lobby messages after its creation event, so a message that old
       comes from another lobby with the same host.
    3. The first resolved `StartKeygen` wins on each client, and the lobby ignores later starts. If
       an initiator retries with a different participant set and the `Register`s arrive in
       different orders on different clients, peers can latch different starts, enter different DKG
       subchannels and stall the round. `nostr-phase0-fixes` makes a host handle reuse its own
       earlier `StartKeygen` from the replay and refuse a start with another selection or
       threshold. Members on that branch cancel the lobby with `CancelReason::HostEquivocated`
       when the host signed two different `StartKeygen` events, valid or not, in any delivery
       order.
    4. `lobby.key_name` and `lobby.purpose` MUST already be known from the creation event.
    5. At least one `e` tag MUST be present. Receivers SHOULD bound the `e`-tag count, for example
       to 64. `nostr-phase0-fixes` requires 1 to 64 valid `e` tags.
    6. The receiver looks up each referenced `Register` ID in `events_by_id` and fetches missing
       events from relays. If a referenced event is still missing, processing stops, and the
       `StartKeygen` stays in `events_by_id` until the missing `Register` arrives and triggers a
       retry. Every referenced event MUST decode as a `Register` from a distinct author. The union
       of all coordinator IDs (`0x02 || pk`) and selected `DeviceId`s MUST contain only valid
       compressed secp256k1 points, with no duplicates or collisions. On `7100ee45`, `StartKeygen`
       runs a separate 5-second whole-channel `fetch_events` for each missing `e` tag, in
       sequence. It skips referenced events that aren't valid `Register`s with a warning and keeps
       going. It doesn't require distinct authors, so a repeated `e` tag duplicates the
       `SelectedParticipant`, `coordinator_ids` and `devices_in_order` entries, and it doesn't
       reject duplicate, invalid or colliding `DeviceId`s (F8). `nostr-phase0-fixes` fetches all
       missing events of a start in one lookup and rejects starts that fail these checks. A held
       start whose lookup came back incomplete looks again after 5 seconds, and then after waits
       that double, four times in all.
    7. `threshold` MUST satisfy `1 <= threshold <= total_selected_devices`.
  - **Keygen ID.** `core::KeygenId` is the first 16 bytes of the `StartKeygen`'s 32-byte inner
    `EventId` (`frostsnap_nostr/src/lib.rs`, `From<EventId> for KeygenId`). Honest starts won't
    collide. An author who grinds their own events can collide a 16-byte prefix with about 2^64
    work, so `KeygenId` isn't globally unique across channels.
  - **Invite decryption.** A receiver MUST check `resolved.includes(&local_pubkey)` before it
    decrypts an invite or emits `LobbyEvent::KeygenResolved`. Each selected receiver looks in
    `invites` for the entry whose `recipient` equals `0x02 || local_xonly_pubkey`, derives the ECDH
    `ConversationKey` with the `StartKeygen` author's pubkey, decrypts `ciphertext`, checks that the
    plaintext is 16 bytes and derives the subchannel's `ChannelKeys`. Excluded members still fill in
    `lobby.keygen`, so their UI can show that the round started without them, but they MUST NOT emit
    `KeygenResolved`. On `7100ee45`, `KeygenResolved` depends only on finding an invite that
    decrypts and skips the `resolved.includes(&local_pubkey)` check. An initiator who leaves a
    victim's `Register` out of the `e` tags but still includes an invite for the victim makes
    `KeygenResolved` fire and `begin_remote_keygen` fail or panic. `nostr-phase0-fixes` adds the
    `includes` check.
  - **Leave order.** On `7100ee45`, a `Leave` that arrives before the `StartKeygen` that selects its
    author doesn't cancel the round. Resolving the start registers the author again from its
    `Register`, while members who saw the start first cancel when the `Leave` arrives.
    `nostr-phase0-fixes` cancels on resolution when a selected participant has a `Leave` from the
    same second as its referenced `Register` or later, and it ignores any `Leave` older than the
    author's `Register`.
- **`AckKeygen` (`0x05`).** The ack carries one `e` tag naming the `StartKeygen`'s inner `EventId`.
  The host's `StartKeygen` counts as the host's own ack. The lobby ignores acks from authors who
  weren't selected and acks whose first `e` tag doesn't match. When the `StartKeygen` resolves, the
  lobby counts the acks already in `events_by_id`. Once every selected participant has acked, the
  lobby emits `LobbyEvent::AllAcked`. On `7100ee45`, a start that resolves with every ack already
  present emits `AllAcked` only on a selected member with an invite, while a later `AckKeygen` that
  completes the set emits `AllAcked` on every member, excluded members included.
  `nostr-phase0-fixes` emits `AllAcked` only after `KeygenResolved` succeeded locally.
- **`Leave` (`0x03`).** The lobby removes the author from `lobby.participants`. If the `StartKeygen`
  has already resolved and the author is in `resolved.participants`, the lobby sets
  `lobby.cancelled = true` and emits `LobbyEvent::Cancelled`.
- **`CancelLobby` (`0x04`).** Only the initiator can cancel, and the lobby ignores a `CancelLobby`
  from anyone else. Cancelling is terminal. The lobby sets `lobby.cancelled = true` and emits
  `LobbyEvent::Cancelled`, and from then on it MUST ignore every lobby message. On
  `nostr-phase0-fixes`, `LobbyEvent::Cancelled { reason }` says why, with `HostCancelled`,
  `SelectedMemberLeft` or `HostEquivocated`. On `7100ee45`,
  `process_event` doesn't check `lobby.cancelled`, so a cancelled lobby still processes `Presence`,
  `Register`, `StartKeygen`, `AckKeygen` and `Leave`, and each further `CancelLobby` from the
  initiator emits `Cancelled` again. `nostr-phase0-fixes` ignores every message once the lobby is
  cancelled.

### Subchannel (kind `9002`)

Selected coordinators open a `ProtocolClient` on the private subchannel derived from
`protocol_secret`. The subchannel uses `KEYGEN_MESSAGE_TTL` (24 hours) and publishes no kind-40
creation event and no kind-0 profile.

Every message on the subchannel has inner kind `9002`, MUST carry an `e` tag naming
`keygen_event_id` (the `StartKeygen`'s inner `EventId`), and carries a bincode and Base64
`KeygenProtocolMessage` payload.

```rust
pub struct KeygenProtocolMessage {
    pub from: DeviceId,
    pub payload: core::coordinator::remote_keygen::RemoteKeygenPayload,
}

pub enum RemoteKeygenPayload {
    Input(certpedpop::KeygenInput),           // 0x00
    Certification(vrf_cert::CertVrfProof),    // 0x01
    Ack(core::SessionHash),                   // 0x02 (32 raw bytes)
}
```

The DKG payloads use the `schnorr_fun 0.13.0` and `vrf_fun 0.12.1` encodings.

```text
KeygenInput  = com:              Vec<Point>   // the contributor's t commitments, 33 bytes each
               pop:              [u8; 64]     // proof-of-possession signature on com[0]
               encrypted_shares: Vec<Scalar>  // one 32-byte scalar per receiver, in share-index order
               encryption_nonce: Point        // 33 bytes
CertVrfProof = gamma:            Point        // 33 bytes
               challenge:        [u8; 32]
               response:         Scalar       // 32 bytes, may be zero
```

The 198-byte `Input` and 131-byte `Certification` vectors in PR #707 have one commitment and one
receiver. The transcript rules for aggregation, the proof of possession, share encryption and the
VRF certificate come from `certpedpop` in `schnorr_fun 0.13.0`, and this document doesn't restate
those rules.

**Filter.** `ProtocolClient::run` (`frostsnap_nostr/src/keygen/protocol.rs`) MUST drop a message
unless all three conditions hold.

1. Its `e` tag matches `keygen_event_id`. `ProtocolHandle::send_keygen_payload` sends the tag, and
   `7100ee45` doesn't check the tag on receipt. `nostr-phase0-fixes` checks the tag.
2. `inner_event.pubkey` is in `resolved.allowed_senders()`.
3. `msg.from` is that coordinator's own ID (`0x02 || inner_event.pubkey`) or one of the `DeviceId`s
   that coordinator registered in the `StartKeygen`.

**Rounds.** Each selected coordinator joins `schnorr_fun::frost::chilldkg::certpedpop` as an
`AuxContributor` with its Nostr x-only keypair (`KeyPair::new_xonly`, public key `0x02 || pk`).
`KeyPair::new_xonly` negates the secret scalar when `nsec·G` has an odd y, so the coordinator's
proofs verify against `0x02 || xonly_pubkey`. Each registered device joins as a `ShareReceiver` in
`devices_in_order()` order (`frostsnap_core/src/coordinator/remote_keygen.rs`).

1. **Inputs (`WaitingForInputs`).** Each coordinator calls `begin_remote_keygen`, sends
   `Keygen::Begin` to its local USB devices, broadcasts its own `Input` (`0x00`), and relays each
   local device's `KeyGenResponse` as an `Input`. The coordinator ignores duplicate inputs from the
   same party.
2. **Certificates (`WaitingForCertificates`).** When all `n_coordinators + n_devices` inputs have
   arrived, each coordinator aggregates them with `Fingerprint::FROST_V0` (`bits_per_coeff: 18`,
   `max_bits_total: 36`, tag `"frost-v0"`) and computes its VRF certificate with
   `VrfCertScheme<Sha256>("cert-vrf-v0")`. It sends `Keygen::CertifyPlease` to its local devices,
   broadcasts its own `Certification` (`0x01`), and relays its local devices'
   `DeviceKeygen::Certify`.
3. **Acks (`WaitingForAcks`).** When all VRF proofs verify, each coordinator derives the 32-byte
   `SessionHash`
   (`certified_keygen.vrf_security_check(Sha256::default().ds("frost-dkg-security-check"))`), sends
   `Keygen::Check` to its local devices, shows `session_hash` to the user, and relays each local
   device's `KeyGenAck` as `Ack(SessionHash)` (`0x02`). In this phase, an ack with a mismatched
   `SessionHash` or an unknown `from` aborts with an error.
4. **Finalize (`NeedsFinalize`).** Once every device in `devices_in_order` has acked,
   `finalize_remote_keygen` persists the root shared key through `mutate_new_key`, with only
   `local_devices` in its `device_to_share_index` map, and tells the local devices to finalize. A
   watch-only coordinator with no local devices moves to `NeedsFinalize` straight after the
   certificates. It never checks other members' acks and never emits `KeyGenAck`, so
   `frostsnap_coordinator`'s `all_acks` stays `false`, and the coordinator can persist a key that
   remote devices haven't acked. `nostr-phase0-fixes` drops those acks instead of buffering them,
   and a watch-only coordinator still doesn't check other members' acks.

**Buffering.** A coordinator buffers a message meant for a later phase and replays the buffer after
the phase changes. `7100ee45` gets the buffer wrong in four ways.

- `apply_keygen_message` stops draining the buffer at a phase change and drops the rest, so an
  early `Ack` queued behind the `Certification` that completes the phase is lost and the round
  stalls.
- If a buffered message fails on replay, the `?` returns the error after the phase has changed and
  discards that call's outgoing messages, including `Keygen::CertifyPlease` or `Keygen::Check`. The
  round then stalls for good.
- Messages for an earlier phase land in the buffer too, since every `Certification` or `Ack` that
  doesn't fit the current phase gets buffered.
- The buffer has no size bound.

`nostr-phase0-fixes` keeps the rest of the buffer, skips buffered messages that fail, and buffers a
bounded number of later-phase messages from known parties only.

## 5. Signing

A wallet's signing channel is long-lived, derives from the wallet's `AccessStructureId`
(section 1), and sets no NIP-40 expiration tag. It carries the channel's creation metadata, group
chat, receive-address shares and threshold signing rounds.

### Creation (kind `40`)

```rust
pub struct ChannelInitData {
    pub key_name: String,
    pub purpose: KeyPurpose,
    pub root_shared_key: SharedKey,
    pub participants: Vec<ParticipantShares>,
}

pub struct ParticipantShares {
    pub pubkey: PublicKey,
    pub share_indices: Vec<ShareIndex>,
}
```

`ChannelInitData::to_channel_creation_event` encodes `ChannelInitData` as Base64(bincode) in a
kind-40 inner event that a fresh throwaway keypair signs (`Keys::generate()`). `ChannelClient` marks
its runner with `.signing_channel()` so the throwaway author doesn't join `members`. A receiver MUST
decode `ChannelInitData`. It MUST check that
`init_data.access_structure_id() == key_context.access_structure_id()` and
`init_data.purpose == key_context.purpose`. It MUST check that every `ShareIndex` fits in
`1..=u32::MAX`, and that no `ShareIndex` and no pubkey appears twice.

A member that publishes its own init data accepts only a creation event that gives the same share
indices to the same pubkeys. Display fields such as `key_name` may differ, so two creators of one
wallet keep the same oldest event. A creator refuses to publish init data that names a share index
or a pubkey twice, since every member would ignore that event. Any other member also requires that
the event assigns every share index in the member's saved owner list to the same pubkey, and it
ignores an event that gives one of those indices to another pubkey. The event may name indices that
the owner list lacks. An ignored event never emits `ChannelEvent::ChannelState`, and the member
keeps its owner list. A client that joins from a `frostsnap://channel/` link passes the inner ID the
link pins to `ChannelClient::with_creation_event_id` and accepts only that creation event.

`ChannelEvent::ChannelState { creation_event_id, participants }` carries the inner ID of the
accepted event, so a member can build an invite link.

On `7100ee45`, `ChannelClient` checks none of these rules, `ChannelState` carries only
`participants`, and `ChannelParticipant::from` panics on an index of `2^32` or more through
`u32::try_from(*si).expect(…)` (F2). `nostr-phase0-fixes` adds the checks and `creation_event_id`,
and it holds up to 256 signing events until the creation event arrives, so the signing tree checks
every offer against the creation event's share owners.

### Chat (kind `42`)

Inner kind `42` (`Kind::ChannelMessage`) carries plain UTF-8 text in `content`, with no bincode or
Base64, and an optional single `e` tag for `reply_to`. `ChannelHandle::send_message` emits an
optimistic local `ChannelEvent::ChatMessage { pending: true }`, publishes through
`publish_prepared`, and emits `MessageSent` or `MessageSendFailed` once the relay acks settle.

### Messages (kind `9001`)

Every signing protocol message goes through `ChannelRunnerHandle::dispatch`, which applies the
message locally only after at least one relay accepts the event.

```rust
pub(crate) enum SigningMessage {
    Request {                                             // 0x00, no e-tags
        sign_task: core::WireSignTask,
        message: String,
        randomness: core::coordinator::RemoteSignRandomness,
    },
    Offer {                                               // 0x01, e-tag = request_id
        binonces: Vec<core::coordinator::ParticipantBinonces>,
    },
    Partial {                                             // 0x02, e-tag = request_id
        offer_subset: Vec<WireEventId>,
        signature_shares: core::coordinator::ParticipantSignatureShares,
    },
    Cancel,                                               // 0x03, e-tag = request_id
}

pub struct ParticipantBinonces {
    pub share_index: ShareIndex,
    pub binonces: Vec<binonce::Nonce>,   // length == n_signatures
}

pub struct ParticipantSignatureShares {
    pub share_index: ShareIndex,
    pub signature_shares: Vec<SignatureShare>,  // length == n_signatures
}

pub struct RemoteSignRandomness(pub [u8; 32]);
```

#### 1. Request (`0x00`)

Any channel member may publish a `Request`, with no `e` tags.

- `sign_task` is a `core::WireSignTask`.
  - `0x00` `Test { message: String }` works with any `KeyPurpose`. It signs under the x-only key of
    `m/0/1`, the application key's child at `AppTweakKind::TestMessage = 1`, with no further tweak.
    The signed message is `"frostsnap-test"` zero-padded to 33 bytes followed by the UTF-8 bytes of
    `message`.
  - `0x01` `Nostr { event: Box<core::nostr::UnsignedEvent> }` requires `KeyPurpose::Nostr`. Its
    `UnsignedEvent` is encoded through serde (`#[bincode(with_serde)]`) with the layout below. On
    `7100ee45`, `WireSignTask::check` checks only the purpose. It signs the wire `event.hash_bytes`
    without checking that
    `SHA-256([0, pubkey, created_at, kind, tags, content]) == hash_bytes == hex(id)` or that
    `pubkey` equals the derived x-only key. Stock firmware answers Nostr tasks with `Standby` today
    (section 10).
  - `0x02` `BitcoinTransaction(TransactionTemplate<Unscoped>)` requires `KeyPurpose::Bitcoin(_)`.
    Its layout and checks follow below.
- `message` is a human-readable note shown in chat.
- `randomness` is 32 random bytes from `OsRng`, and the requester MUST draw them fresh for each
  request. Coordinators share `randomness` in the channel and MUST NEVER send it to hardware
  devices. It blinds the final nonce against someone who only sees the signature, as long as the
  requester and the signer's own coordinator are honest (section 9).

**Nostr task.** `UnsignedEvent` encodes its fields in this order.

```text
id:         String            // varint length + UTF-8, the hex event id
pubkey:     [u8; 32]          // x-only, no length prefix
created_at: i64               // zigzag varint
kind:       u64               // varint
tags:       Vec<Vec<String>>
content:    String
hash_bytes: Vec<u8>           // varint length + bytes, the 32-byte event hash that gets signed
```

**Bitcoin task.** `TransactionTemplate<Unscoped>` encodes `scope` as zero bytes and then these
fields.

```text
version:   i32 (serde)        // zigzag varint, so version 2 is 0x04
lock_time: u32 (serde)        // the consensus value as a varint
inputs:    Vec<Input>
outputs:   Vec<Output>

Input            = outpoint: 0x20 || txid[32] || vout varint   // serde, txid in internal byte order
                   value:    u64 varint                         // satoshis
                   owner:    SpkOwner
                   sequence: u32 varint (serde)
Output           = value: u64 varint, owner: SpkOwner
SpkOwner         = 0x00 Foreign(script: varint length || bytes)                 // serde ScriptBuf
                 | 0x01 Local { master_appkey: [u8; 65], bip32_path: BitcoinBip32Path }
BitcoinBip32Path = account kind (0x00 Segwitv1), account index varint,
                   keychain (0x00 External | 0x01 Internal), address index varint
```

The txid's internal byte order is the reverse of the hex that block explorers show.
`master_appkey` is the application key's 33-byte compressed point followed by its 32-byte chain
code, and decoding rejects an invalid point. Both path indices are `NormalIndex` values, so decoding
rejects an index of `2^31` or more.

**Checks.** `WireSignTask::check(master_appkey, purpose)` (`frostsnap_core/src/sign_task.rs`) first
turns every `Local` owner whose `master_appkey` isn't the wallet's into a `Foreign` owner. It refuses
a Bitcoin task when an owned output uses an account other than `BitcoinAccount::default()` or an
address index of 200,000 or more (`OUTPUT_INDEX_LIMIT`), when no input is owned, or when the inputs
add up to less than the outputs. The task's sign items are the BIP-341 key-path sighashes
(`TapSighashType::Default`) of the owned inputs only, and each sighash covers every input's prevout.

Every receiver runs `sign_task.check(master_appkey, purpose)` before it records the request
(`frostsnap_nostr/src/signing/tree.rs`, `SigningEventTree::ingest_wire`). An invalid task emits
`SigningEvent::Rejected` and isn't stored. A valid request records
`n_signatures = checked.sign_items().len()`, drains any `Offer`, `Partial` or `Cancel` events that
arrived early and wait under `request_id`, and, for a Bitcoin transaction, records
`txid -> request_event_id` for the transaction timeline, keeping the first writer.

#### 2. Offer (`0x01`)

A coordinator that wants to sign reserves nonces for each local device that takes part, through
`FrostCoordinator::offer_to_sign(remote_sign_session_id, access_structure_ref, sign_task, device_id)`.

- `RemoteSignSessionId([u8; 32])` is a local reservation key that the coordinator persists in
  `Mutation::RemoteSigning` and never sends over Nostr. #509's app uses the `Request`'s inner event
  ID as this key. `RemoteSignSessionId::from_binonces` gives another choice, the SHA-256 of
  `&[Nonce]` encoded with `bincode::config::standard()`.
- `offer_to_sign` picks a nonce stream that no active local signing session and no `Open` or
  `Used` remote session holds (`all_used_nonce_streams`), reserves `n_signatures` binonces, and
  persists a `RemoteSignSession` with status `Open`.
- Calling `offer_to_sign` again for the same `(remote_sign_session_id, device_id)` with the same
  `access_structure_ref` and `sign_task` returns the same binonces. A mismatch returns
  `StartSignError::ConflictingRemoteSignSession`.

The coordinator publishes one `Offer` with one `ParticipantBinonces` per offered local device and
one `e` tag naming the `Request`'s inner event ID.

**Validation** (`SigningEventTree::ingest_wire`)

1. If `request_id` hasn't landed, the tree stashes the `Offer` in `pending[request_id]`.
2. If the round is already `confirmed` or `cancelled`, the tree emits `SigningEvent::Rejected`.
3. `binonces` MUST NOT be empty, and every entry MUST have `entry.binonces.len() == n_signatures`.
4. No `share_index` may repeat within the offer.
5. No `share_index` may belong to another pubkey in the tree's owner list. The list comes from
   `ChannelClient::with_share_owners` and the accepted creation event. `7100ee45` keeps no owner
   list (F6b), and `nostr-phase0-fixes` adds the check.
6. No `share_index` may collide with a `share_index` that an earlier offer for this `request_id`
   already claimed, and the earlier offer keeps the index.
7. Each accepted offer goes into `state.offers`, starts or resets the request's settling timer,
   emits `SigningEvent::Offer`, and drains any `Partial` events stashed while they waited for this
   offer ID.

#### 3. Subset selection (provisional)

> **Provisional.** Per-client settling timers can split when two clients see different offers as
> their timers expire. Maintainers plan to replace timer-based selection with a subset event that
> the requester publishes, and to release unpicked nonce streams automatically.

`7100ee45` selects the subset with a timer (`frostsnap_nostr/src/signing/mod.rs`).

- Every accepted `Offer` starts or resets a per-request settling timer of
  `DEFAULT_SETTLING_WINDOW`, which is 4,000 ms.
- When the timer expires with no new offer (`SigningEventTree::timer_expired`), the tree counts the
  offered shares across all accepted offers, and one offer can carry several devices.
  - If `observed_shares < threshold`, the tree leaves the round open, emits
    `SigningEvent::RoundPending` with the offer IDs seen so far and keeps collecting.
  - If `observed_shares >= threshold`, the tree sorts the accepted offers by
    `(inner.created_at, inner.id)`, comparing the 32-byte `EventId` byte by byte, and takes whole
    offers in that order while `selected_shares < threshold` (`select_signing_subset`). Offers are
    taken whole, so a multi-device offer can push `selected_shares` above `threshold`. The tree
    then sets `confirmed = true`, derives `session_id` and emits `SigningEvent::RoundConfirmed`.

#### Blinding

All coordinators derive the same blinded aggregate nonces and the same `SignSessionId` from
`(sign_task, access_structure_id, selected_binonces, randomness)`, and the order of the offers
doesn't change the result (`frostsnap_core/src/coordinator/signing.rs`,
`RemoteSignRandomness::rng_for` and `GroupSignReq::from_binonces`).

1. Sort `selected_binonces` by `share_index`, ascending.
2. Encode the sorted slice (`&[&ParticipantBinonces]`) with `bincode::config::standard()`.
3. For each sign item index `i` in `0..n_signatures`, derive a blinding scalar and add its point to
   the first component of the aggregate nonce.

   ```text
   seed          = SHA-256("frostsnap/remote-sign-randomness" || randomness[32] || u32_be(i) || bincode_sorted_binonces)
   stream        = ChaCha20 keystream (RFC 8439 block function) with key = seed, block counter 0
                   and an all-zero nonce, as rand_chacha 0.3.1's ChaCha20Rng::from_seed produces
   blinding      = int_be(stream[0..32]) mod n                     (Scalar::random)
   agg_nonces[i] = [ΣR_1 + blinding·G, ΣR_2]                       (Binonce::aggregate_and_add)
   ```

   `SignSessionProgress::new` passes the same rng to `Frost::randomized_coordinator_sign_session`,
   which draws the same `blinding`.
4. Build `GroupSignReq { parties, agg_nonces, sign_task, access_structure_id }` and encode the
   fields in that order. `parties` is a `BTreeSet<ShareIndex>`, `agg_nonces` is a
   `Vec<Nonce<Zero>>`, `sign_task` is the `WireSignTask`, and `access_structure_id` is 32 raw
   bytes. `parties` is a set, point addition commutes and `rng_for` sorts by `share_index`, so
   `GroupSignReq` and `SignSessionId` depend only on the set of participant binonces and not on the
   order of `offer_subset`.
5. The session ID is the SHA-256 of that encoding.

   ```text
   SignSessionId = SHA-256(bincode::encode_to_vec(&group_sign_req, bincode::config::standard()))
   ```

Signing and verification use `schnorr_fun 0.13.0` FROST (`frost::new_without_nonce_generation`),
which follows the paper "Practical Schnorr Threshold Signatures Without the Algebraic Group Model".
The crate's docs say it isn't compatible with other FROST implementations such as secp256k1-zkp, and
RFC 9591 FROST is a different scheme. A second implementation has to reproduce its binding
coefficient and nonce negation from that crate. No test pins a `GroupSignReq` or `SignSessionId`
vector.

#### 4. Partial (`0x02`)

For each local device in the confirmed subset, the coordinator calls
`FrostCoordinator::sign_with_nonce_reservation(remote_sign_session_id, device_id, all_binonces, randomness, encryption_key)`.

- From `Open` to `Used`, the call builds the blinded `SignSessionProgress` vector. It stages
  `RemoteSigningMutation::UseRemoteSignSession`, which pins `sign_session_id`, plus a
  `SigningMutation::ConsumeNonces` covering `[index, index + n_signatures)`. Apps MUST persist both
  mutations atomically before they send `RequestDeviceSign` over USB. `ConsumeNonces` isn't tied to
  `key_id`, so the nonce consumption survives key deletion. On `7100ee45`,
  `sign_with_nonce_reservation` stages `UseRemoteSignSession` before `ConsumeNonces`, and
  `frostsnap_coordinator/src/frostsnap_persist.rs` writes each staged mutation in its own
  autocommit SQLite `INSERT`. A crash between the two rows can therefore persist `Used` without
  `ConsumeNonces`. The crash comes before the request leaves for the device, so a retry of the same
  session still works. The missing `ConsumeNonces` leaves the coordinator's record of the stream
  behind the device instead, so a later offer from that stream can name nonces the device has
  already used, and the device refuses that sign request (`NoncesUnavailable::IndexUsed`). Wrapping
  `persist_update` in a SQLite transaction makes the write atomic. `nostr-phase0-fixes` stages
  `ConsumeNonces` first and writes each staged batch in one SQLite transaction. A log that an older
  build wrote can still hold `Used` with no `ConsumeNonces`, so on that branch applying
  `UseRemoteSignSession` also spends the reservation's nonces, and replaying such a log can't offer
  them again.
- A retry while the session is `Used` is allowed only if the recomputed `SignSessionId` equals the
  pinned `sign_session_id`, and a different subset gets `NoSuchRemoteSignSession`.
- When the device returns its `DeviceSigning::SignatureShare`, core verifies every share against
  the stored `ActiveSignSession`, moves the session from `Used` to `Completed` (which frees the nonce
  stream for later sessions), records any `replenish_nonces` that came with the shares, and emits
  `GotShare`.

The coordinator publishes one `Partial` per device, with one `e` tag naming `request_id`.

- `offer_subset` is a `Vec<WireEventId>` holding the inner event IDs of the `Offer` events whose
  binonces went into this device's signing session.
- `signature_shares` is `ParticipantSignatureShares { share_index, signature_shares }`.

**Validation** (`SigningEventTree::ingest_wire`)

- The tree stashes the `Partial` under `request_id` if the `Request` hasn't landed.
- It rejects an empty `offer_subset` and repeated IDs in `offer_subset`.
- If a referenced offer ID is missing from `state.offers`, it stashes the `Partial` under the first
  missing offer ID until that offer lands.
- It rejects a `Partial` unless an offer in `offer_subset` comes from the partial's author and
  carries `signature_shares.share_index`, which also covers indices the owner list lacks.
  `7100ee45` skips this check, and `nostr-phase0-fixes` adds the check.
- It resolves the binonces from `offer_subset`, derives `session_id` through
  `GroupSignReq::from_binonces` and emits `SigningEvent::Partial`. The tree doesn't check
  `state.confirmed` or `state.cancelled` for partials, doesn't check that the resolved binonces
  reach the threshold, and doesn't verify signature shares. Combiners call
  `core::coordinator::remote_signing::verify_signature_shares` or `combine_signatures` to verify the
  shares.

#### 5. Combine

Any participant that holds `ParticipantSignatureShares` for every share index in the selected offers
calls `combine_signatures(sign_task, key_context, all_binonces, randomness, all_shares)`
(`frostsnap_core/src/coordinator/remote_signing.rs`). The function builds the signing sessions
first. It then checks that the share-index set matches `all_binonces` exactly with no repeats, that
`len >= threshold` and that `signature_shares.len() == n_signatures`, verifies every share against
its tweaked verification share, combines the shares, and asserts that every resulting 64-byte
BIP-340 Schnorr signature verifies.

On `7100ee45`, `verify_signature_shares` and `combine_signatures` both build the signing sessions
before they check the threshold. Building the sessions panics inside `schnorr_fun` when
`all_binonces` holds fewer entries than the threshold, so a combiner that passes the binonces of a
short `offer_subset` straight to these functions panics and never gets `NotEnoughShares`.
`nostr-phase0-fixes` makes `combine_signatures` return an error and `verify_signature_shares` return
`false` for those binonces.

#### Cancel (`0x03`)

`SigningMessage::Cancel` has one `e` tag naming `request_id` and no fields after the `0x03`
discriminant.

- The tree stashes the cancel if `request_id` hasn't landed.
- Its author MUST equal `request.author`, and a cancel from any other member emits
  `SigningEvent::Rejected`.
- If the request is still collecting (`!confirmed && !cancelled`), the tree sets `cancelled = true`
  and stops the settling timer. The tree emits `SigningEvent::Cancel` even when the round was
  already confirmed, so local signers can abort.
- `FrostCoordinator::cancel_remote_sign_session` removes the request's reservations. Removing an
  `Open` reservation frees its nonce stream without consuming the nonces, so the next offer from
  that stream repeats the same binonces (`cancel_remote_sign_session_reuses_nonces` in
  `frostsnap_core/tests/remote_signing.rs`). Section 9 explains what a requester can gain from this
  reuse.

### Receive addresses (kind `7800`)

```rust
pub struct ReceiveAddressPayload {
    pub derivation_index: u32,
    pub memo: String,
}
```

A member shares a receive address by publishing kind `7800`, with no `e` tags, carrying only the
external-keychain derivation index of the default Bitcoin account (`m/0/0/0/0/0/<index>`) and a
memo. A valid BIP32 normal external index MUST satisfy `derivation_index < 2^31`
(`core::tweak::NormalIndex`, `0..=0x7fff_ffff`), because BDK descriptors can't watch hardened
indices. On `7100ee45`, `derivation_index` decodes as an unchecked `u32`. Receivers derive the
scriptPubKey and Bech32m address locally from their wallet descriptor, so a peer can't substitute
an address of its own choosing. Like chat, `send_receive_address` emits an optimistic
`ChannelEvent::ReceiveAddress { pending: true }`, publishes through `publish_prepared`, and reports
`MessageSent` or `ReceiveAddressSendFailed`. On `7100ee45`, `activity.address_announcements`
changes optimistically before the publish succeeds and isn't rolled back on failure.
`nostr-phase0-fixes` records the announcement only after a relay accepts the event.

### Timeline

`ChannelHandle::notify_tx_observed` (`frostsnap_nostr/src/signing/mod.rs`,
`handle_notify_tx_observed`) links local wallet transactions to channel history locally, with no
wire traffic.

- The first time the handle sees a `txid`, it resolves two links once and never patches them later.
  1. `address_reveal_event` comes from the outputs in `tx.inner.output` that belong to this wallet
     on `Keychain::External`, so change on the internal keychain doesn't count. The handle sorts
     their derivation indices and picks the first index recorded in `address_announcements`.
  2. `signing_start_event` comes from looking up `txid` in `signing_starts_by_txid`.
- The handle emits `ChannelEvent::TxObservation` at most once for `ObservationKind::Mempool`
  (`timestamp = first_seen`) and at most once for `ObservationKind::Confirmed`. A confirmed
  observation uses `timestamp = max(confirmation_time, first_seen + 1)` when `first_seen` is known,
  so confirmed cards never sort before mempool cards. On `7100ee45`, `entry.first_seen` can move
  earlier across calls after `Mempool` has been emitted. `nostr-phase0-fixes` keeps `first_seen`
  from moving earlier.

## 6. Recovery

Remote recovery lets participants rebuild a wallet's `SharedKey` polynomial from public share
images, taken from devices or physical backups, without sending any secret share over Nostr.
`SharePost.share_image` uses a non-zero `ShareIndex`, so the `#0` shares on threshold-1 backup cards
(`frost_backup/src/share_backup.rs`, which `frostsnap_core/src/device/restoration.rs` also declines)
can't be posted. A 1-of-n wallet can still come back from device shares at non-zero indices, either
with `threshold_hint: Some(1)` or from two posts with no hint. Every outer event in a recovery lobby
sets NIP-40 `expiration` to 30 days (`RECOVERY_MESSAGE_TTL`).

### Lobby

1. The leader generates a random 16-byte `ChannelSecret`, shares
   `frostsnap://recovery/<secret hex>/<leader pubkey hex>`, derives the lobby keys with
   `ChannelKeys::for_lobby`, and publishes a kind-40 `ChannelCreation` event, signed by the leader,
   that carries `RecoveryChannelMetadata`.

   ```rust
   pub struct RecoveryChannelMetadata {
       pub key_name: String,
       pub purpose: KeyPurpose,
       pub threshold_hint: Option<u16>,
   }
   ```

2. Joiners hold incoming kind-`9003` events in `pre_gate_buffer` until the kind-40 creation event
   arrives (`frostsnap_nostr/src/recovery/lobby.rs`, `RecoveryLobbyClient::run`). Unlike a keygen
   lobby, `RecoveryLobbyClient::run` doesn't publish `Presence` by itself, and joiners call
   `RecoveryLobbyHandle::announce_presence` explicitly. The runner's member and profile blocks wait
   outside the gate, so profiles go out with the first snapshot. `nostr-phase0-fixes` holds at most
   256 events there, and when the buffer is full, a leader's event takes the place of the oldest
   event from anyone else, because the runner never delivers an inner event twice.
3. On `CreationEventReceived` for a creation event signed by the leader in the link, the lobby
   decodes `RecoveryChannelMetadata`, sets `leader` to `creation.pubkey`, adds the leader to
   `participants`, and drains `pre_gate_buffer`. If the leader's `RecoveryChannelMetadata` fails to
   decode, the task emits `RecoveryLobbyEvent::Cancelled` and exits, and on `nostr-phase0-fixes` the
   event carries `RecoveryCancelReason::MalformedMetadata`. A creation event from any
   other author never reaches the lobby. On `7100ee45`, the lobby drains the buffer in arrival
   order, and `nostr-phase0-fixes` sorts the buffer so that buffered shares come before any
   buffered `Finish` that references those shares.

### Messages (kind `9003`)

No recovery lobby message uses `e` tags, and `Finish` carries the event IDs it references in its
bincode body.

```rust
pub enum RecoveryLobbyMessage {
    Presence,                            // 0x00
    Share(SharePost),                    // 0x01
    Finish { share_refs: Vec<EventId> }, // 0x02
    Leave,                               // 0x03
    CancelLobby,                         // 0x04
}

pub struct SharePost {
    pub device_id: DeviceId,
    pub device_name: String,
    pub device_kind: DeviceKind,
    pub share_image: ShareImage,         // 32-byte ShareIndex + 33-byte Point
    pub needs_consolidation: bool,
    // nostr-phase0-fixes: a third-party signer travels in the Share extension.
}
```

- **`Presence` (`0x00`).** The lobby adds or updates the author in `participants` and clears
  `left`, because a returning member is present again. `nostr-phase0-fixes` marks a member left
  when their latest `Leave` is at least as new as their latest `Presence` or `Share`, by
  `created_at`, so `left` comes out the same in any delivery order.
- **`Share` (`0x01`).** `post.share_image.index` MUST fit in `1..=u32::MAX`, and receivers MUST drop
  out-of-range indices on arrival (F3). On `7100ee45`, nothing checks the index until
  `channel_participants()` calls `.expect(…)`. `nostr-phase0-fixes` drops those shares on arrival.
  The lobby adds or updates the author, appends `ObservedShare { event_id, author, post }`, and
  reruns fuzzy recovery over all observed shares with `RecoveringAccessStructure::new`.
  - `SharePost::to_recover_share` sets `access_structure_ref`, `threshold`, `key_name` and `purpose`
    on `HeldShare2` to `None`, so remote peers can't inject trusted metadata.
  - `RecoveringAccessStructure::new` adds the posts one at a time in arrival order. Each
    `add_share` runs `frost_backup::recovery::find_valid_subset` over every post so far, with
    `Fingerprint::FROST_V0` (`bits_per_coeff: 18`, `max_bits_total: 36`, tag `"frost-v0"`) and
    `effective_threshold()`. That threshold is the threshold of the key found so far, or
    `threshold_hint` while no key has been found. An early match therefore fixes the threshold for
    every later search, and the result depends on arrival order (section 10, F4).
  - `find_valid_subset` tries subset sizes from smallest to largest, which means `2..=n_indices`
    without a threshold and only the given size when a threshold is known. It takes indices in
    ascending order and posts at the same index in arrival order. A candidate replaces the current
    best only if it checks more fingerprint bits, and the search stops early at 36 bits. With a
    known threshold, the search skips a candidate whose polynomial has a different length. With no
    match and no threshold, it falls back to a lone `#0` image as a 1-of-1 key, which a `SharePost`
    can't carry.
  - When a key is found, `recompute_current_recovery` collects every posted share whose
    `share_image` equals `shared_key.share_image(index)` into `winning_share_refs` and emits
    `RecoveryLobbyEvent::RecoveryAvailable`.
  - `nostr-phase0-fixes` keeps only the newest share per member and device in the pool, at most 32
    per member and 64 in total. It runs fuzzy recovery once over the whole pool on a blocking
    thread, first trying every share at once and then searching subsets within a work cap. Every
    honest pool of up to 64 shares recovers at any threshold, and a search that runs out of work
    keeps a key that carries every fingerprint bit its threshold can hold. When the pool turns a
    share away or a search runs out of work, it sets `RecoveryLobbyState::too_many_shares`. Anyone
    with the link can cause that by posting shares, so the remedy is a new lobby whose link goes
    only to the group. The lobby also remembers up to 256 `Share` events by event ID apart from the
    pool. Once that memory is full, the lobby keeps a share the held `Finish` names with that
    `Finish` and drops the share along with the `Finish`. A `Finish` resolves against those
    remembered shares and the pool, so it can name a share that a newer share from the same device
    replaced.
  - **Extension.** On `nostr-phase0-fixes`, a `Share` can carry the device's third-party signer
    after the message, as one `ThirdPartySigner`. A sender writes the extension only when the
    device is a signer from another manufacturer, so other shares keep their old bytes. As with
    `Register`, such a device keeps `device_kind` set to `Frostsnap`. A receiver ignores an
    extension that doesn't decode and drops a signer whose fields break the `ThirdPartySigner`
    rules. The signer is only shown to people.
- **`Finish` (`0x02`).** Only the leader can finish, and the lobby ignores a `Finish` from anyone
  else. `nostr-phase0-fixes` also ignores a leader's `Finish` or `CancelLobby` no newer than the
  lobby's creation event, which comes from another lobby with the same leader. `Finish` is terminal
  and latches once, and the lobby MUST ignore every `Finish` once `state.finished` or
  `state.cancelled` is set. On `7100ee45`, `process_event` doesn't check `state.cancelled` on
  `Finish`. It keeps processing `Presence`, `Share` (rerunning fuzzy recovery) and `Leave` after
  both `cancelled` and `finished`, and it still accepts `CancelLobby` after `finished`.
  `nostr-phase0-fixes` ignores every message once the lobby is cancelled or finished.
  - If `share_refs` is empty, has more than `MAX_FINISH_REFS` (64) entries, repeats an ID, or has
    fewer entries than `threshold_hint`, the lobby emits
    `RecoveryLobbyEvent::FinishVerificationFailed` at once and doesn't hold the `Finish`.
  - When every `ref_id` names a `Share` the lobby has seen, fuzzy recovery
    (`frost_backup::recovery::find_valid_subset_within`) over only those shares, with
    `threshold_hint` and the fingerprint, MUST find a key within its work cap. Otherwise the lobby
    emits `FinishVerificationFailed` and doesn't latch.
  - This check only shows that some subset of the referenced shares recovers a key. The lobby
    stores `share_refs` as sent, including refs to shares that don't fit the recovered key.
    Receivers SHOULD keep only the refs whose share fits the key (F3).
  - If `share_refs` names a `Share` that the lobby hasn't seen, the lobby holds the `Finish`. It
    holds one at most and replaces it only with a newer one by `(created_at, id)`. It records each
    referenced `Share` as it arrives from replay, the subscription or a lookup, whether or not the
    share pool keeps that share. Once the runner sends `ChannelRunnerEvent::ReplayComplete`
    (section 8), the lobby looks up the missing inner event IDs across the channel's history on
    relays (`FINISH_LOOKUP_TIMEOUT`, 5 seconds). The lookup takes only the `Share` messages it
    finds, and a newer `Finish` stops the older one's lookup. If a referenced share is still missing
    `FINISH_SHARE_GRACE` (3 seconds) after the lookup ends, the lobby sets `pending_finish.gave_up`
    and emits `FinishVerificationFailed` once. It keeps holding the `Finish`, so a late share still
    finishes the lobby. `FinishVerificationFailed` is never terminal, and the leader can publish a
    new `Finish`. `CancelLobby` from the leader drops a held `Finish`.
    `RecoveryLobbyState::pending_finish` reports `missing`, `total` and `gave_up` for the held
    `Finish`. Every `FinishVerificationFailed` comes right after a `StateChanged` that carries the
    current `pending_finish`.
  - When a `Finish` resolves, the lobby adds the referenced shares to `state.shares` and to their
    authors' `posted_shares` before it latches `state.finished`.
  - On `7100ee45`, the lobby runs none of the `share_refs` checks above, fails a `Finish` at once
    when it names a share the lobby hasn't seen, and verifies with
    `RecoveringAccessStructure::new`, which has no work cap. `nostr-phase0-fixes` adds the
    `share_refs` checks, the work cap and the held `Finish`, and it verifies a `Finish` on a
    blocking thread.
  - On success, the lobby latches `state.finished` and emits
    `RecoveryLobbyEvent::Finished(finished, ras, key_name, purpose)`.
  - Each app persists the recovered wallet with `FrostCoordinator::finalize_remote_recovery` and
    passes `my_local_devices(&state, my_pubkey)`, the `DeviceId`s from `SharePost`s that
    `my_pubkey` wrote. Only those local devices go into `device_to_share_index` and get queued for
    consolidation (`RestorationMutation::DeviceNeedsConsolidation`).
  - `RecoveryLobbyState::channel_participants()` groups the share indices of every share in
    `finished.share_refs` by `ObservedShare.author`, so the recovered wallet can fill in
    `ChannelInitData.participants` when it opens its signing channel. It doesn't check that each
    share fits the recovered key, so an incompatible share in a `Finish` still puts its author and
    index in the map, and an index above `u32::MAX` panics the call on `7100ee45`.
    `nostr-phase0-fixes` skips out-of-range indices and still maps incompatible shares. It also
    leaves out a share index that two members posted, because every member ignores init data that
    names an index twice.
- **`Leave` (`0x03`).** The lobby sets `participant.left = true`, and a later `Presence` or `Share`
  clears the flag.
- **`CancelLobby` (`0x04`).** Only the leader can cancel. Cancelling is terminal. The lobby latches
  `state.cancelled = true` and emits `RecoveryLobbyEvent::Cancelled`, which carries
  `RecoveryCancelReason::LeaderCancelled` on `nostr-phase0-fixes`, and once the lobby is
  cancelled or finished it MUST ignore every later lobby message (`Presence`, `Share`, `Finish`,
  `Leave` and `CancelLobby`).

## 7. Vectors

The companion test suite (`frostsnap_nostr/tests/wire_vectors.rs` and
`frostsnap_nostr/src/signing/events.rs` in PR #707) checks every vector below for a byte-exact round
trip. It encodes, matches the hex, decodes while consuming every byte, and encodes again to match.

### Examples

This is `KeygenLobbyMessage::StartKeygen` with two invites (`recipient = [0x04; 33]` with ciphertext
`deadbeef`, and `recipient = [0x05; 33]` with ciphertext `cafe`) and `threshold = 2`.

```text
02                 KeygenLobbyMessage::StartKeygen (variant 2)
02                 invites.len = 2
0404…04 (33 B)     invites[0].recipient
04                 invites[0].ciphertext.len = 4
de ad be ef        invites[0].ciphertext
0505…05 (33 B)     invites[1].recipient
02                 invites[1].ciphertext.len = 2
ca fe              invites[1].ciphertext
02                 threshold = 2 (varint u16)
```

This is `SigningMessage::Request` with `WireSignTask::Test { message: "approve payment" }`,
`message: "please sign"` and `randomness = [0x5a; 32]`.

```text
00                 SigningMessage::Request (variant 0)
00                 WireSignTask::Test (variant 0)
0f 617070726f7665207061796d656e74   "approve payment" (15 bytes)
0b 706c65617365207369676e           "please sign" (11 bytes)
5a5a…5a (32 B)     randomness
```

This is `ReceiveAddressPayload { derivation_index: 7, memo: "invoice-42" }`.

```text
07                 derivation_index = 7 (varint u32)
0a 696e766f6963652d3432             "invoice-42" (10 bytes)
```

These are the keygen, wallet and recovery invite links (section 1) for secret `[0x5c; 16]`, with
host 1·G in the lobby links and creation event ID `[0x31; 32]` in the wallet link. They're 116, 117
and 118 bytes long, and `lobby_channel_keys_and_invite_links_are_pinned` in
`frostsnap_nostr/tests/wire_vectors.rs` pins each link and its length.

```text
frostsnap://keygen/5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c/79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798
frostsnap://channel/5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c/3131313131313131313131313131313131313131313131313131313131313131
frostsnap://recovery/5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c5c/79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798
```

### Catalog

Test fixtures use `fixed_scalar(k)` (`[0; 31] || [k]`), `fixed_point(k) = k * G` and
`fixed_shared_key() = [fixed_point(42), fixed_point(7)]`.

| Type and variant | Kind | Pinned hex (before Base64) |
| ---------------- | ---- | -------------------------- |
| `PublicKey([0x11; 32])` | none | `1111111111111111111111111111111111111111111111111111111111111111` |
| `EventId([0x22; 32])` | none | `2222222222222222222222222222222222222222222222222222222222222222` |
| `WireEventId([0x41; 32])` | none | `4141414141414141414141414141414141414141414141414141414141414141` |
| `ParticipantShares` (`[0x11;32]`, indices `[1, 3]`) | none | `11111111111111111111111111111111111111111111111111111111111111110200000000000000000000000000000000000000000000000000000000000000010000000000000000000000000000000000000000000000000000000000000003` |
| `ChannelInitData` (`"vault"`, `Bitcoin`, `fixed_shared_key`, 2 participants) | `40` | `057661756c7401000202fe8d1eb1bcb3432b1db5833ff5f2226d9cb5e65cee430558c18ed3a3c86ce1af025cbdf0646e5db4eaa398f365f2ea7a0e3d419b7e0330e39ce92bddedcac4f9bc02111111111111111111111111111111111111111111111111111111111111111102000000000000000000000000000000000000000000000000000000000000000100000000000000000000000000000000000000000000000000000000000000032222222222222222222222222222222222222222222222222222222222222222010000000000000000000000000000000000000000000000000000000000000002` |
| `LobbyChannelMetadata` (`"test-wallet"`, `Test`) | `40` | `0b746573742d77616c6c657400` |
| `LobbyChannelMetadata` (`"nostr-key"`, `Nostr`) | `40` | `096e6f7374722d6b657902` |
| `RecoveryChannelMetadata` (`"recover-me"`, `Test`, `None`) | `40` | `0a7265636f7665722d6d650000` |
| `RecoveryChannelMetadata` (`"vault"`, `Signet`, `Some(2)`) | `40` | `057661756c7401030102` |
| `DeviceKind::Frostsnap` and `AppKey` | none | `00` and `01` |
| `DeviceRegistration` (`[0x02;33]`, `"alpha"`, `Frostsnap`) | none | `02020202020202020202020202020202020202020202020202020202020202020205616c70686100` |
| `KeygenLobbyMessage::Presence` | `9002` | `00` |
| `KeygenLobbyMessage::Register` (`alpha` and `beta`) | `9002` | `010202020202020202020202020202020202020202020202020202020202020202020205616c70686100030303030303030303030303030303030303030303030303030303030303030303046265746101` |
| `KeygenLobbyMessage::StartKeygen` (2 invites, `threshold: 2`) | `9002` | `020204040404040404040404040404040404040404040404040404040404040404040404deadbeef05050505050505050505050505050505050505050505050505050505050505050502cafe02` |
| `KeygenLobbyMessage::Leave`, `CancelLobby` and `AckKeygen` | `9002` | `03`, `04` and `05` |
| `KeygenProtocolMessage(Ack)` (`from = 22*G`, `SessionHash([0xCC;32])`) | `9002` | `03421f5fc9a21065445c96fdb91c0c1e2f2431741c72713b4b99ddcb316f31e9fc02cccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccccc` |
| `SigningMessage::Request` (`Test("approve payment")`, `"please sign"`, `[0x5a;32]`) | `9001` | `00000f617070726f7665207061796d656e740b706c65617365207369676e5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a` |
| `SigningMessage::Offer` (`index: 1`, `[10*G, 11*G]`) | `9001` | `010100000000000000000000000000000000000000000000000000000000000000010103a0434d9e47f3c86235477c7b1ae6ae5d3442d49b1943c2b752a68e2a47e247c703774ae7f858a9411e5ef4246b70c65aac5649980be5c17891bbec17895da008cb` |
| `SigningMessage::Partial` (`subset: [[0x41;32],[0x42;32]]`, `index: 1`, `share: 15`) | `9001` | `020241414141414141414141414141414141414141414141414141414141414141414242424242424242424242424242424242424242424242424242424242424242000000000000000000000000000000000000000000000000000000000000000101000000000000000000000000000000000000000000000000000000000000000f` |
| `SigningMessage::Cancel` | `9001` | `03` |
| `ReceiveAddressPayload` (`index: 7`, `"invoice-42"`) | `7800` | `070a696e766f6963652d3432` |
| `RecoveryLobbyMessage::Presence`, `Leave` and `CancelLobby` | `9003` | `00`, `03` and `04` |
| `RecoveryLobbyMessage::Share` (`[0x06;33]`, `"backup-one"`, `Frostsnap`, `(1, 42*G)`, `true`) | `9003` | `010606060606060606060606060606060606060606060606060606060606060606060a6261636b75702d6f6e6500000000000000000000000000000000000000000000000000000000000000000102fe8d1eb1bcb3432b1db5833ff5f2226d9cb5e65cee430558c18ed3a3c86ce1af01` |
| `RecoveryLobbyMessage::Finish` (`[[0x31;32], [0x32;32]]`) | `9003` | `020231313131313131313131313131313131313131313131313131313131313131313232323232323232323232323232323232323232323232323232323232323232` |

`frostsnap_nostr/tests/wire_vectors.rs` in PR #707 also holds the full
`KeygenProtocolMessage(Input)` and `KeygenProtocolMessage(Certification)` vectors (198 and 131
bytes) and the `NostrProfile` JSON vectors.

## 8. Relays

### Startup

`frostsnap_nostr` takes a `nostr_sdk::Client` that the caller configures, and it doesn't manage a
relay list. `ChannelRunner::run` lives in `frostsnap_nostr/src/channel_runner.rs`.

1. **Init check.** If `with_init_event` was supplied, the runner calls `fetch_init_event_with_key`
   (`client.fetch_events`, 10-second timeout). `nostr_sdk`'s `Events` set iterates newest first, so
   on `7100ee45` the call returns the newest kind-40 event that decrypts, while the database replay
   runs oldest first. If no event turns up, the runner wraps and publishes `init_event`. On
   `7100ee45`, with `nostr_sdk`'s default `MemoryDatabase`, which tracks IDs without keeping events
   (`events: false`), this fetch marks the relay's existing events as `Saved` without keeping their
   bodies, so the later subscription drops those events undelivered. `nostr-phase0-fixes`
   subscribes first and replays what it fetched in order. On that branch, a creation lookup that
   comes back incomplete with no creation event makes `fetch_init_event` return an error instead of
   `None`. A creator in that case doesn't publish its creation event. It looks again after 2
   seconds, doubling the wait up to 60 seconds, and publishes once a lookup shows that the channel
   has no creation event, or after six lookups that couldn't tell. Publishing then is safe, because
   the event carries the creator's own init data and members keep the oldest creation event they
   accept, so a second copy leaves every member with the same channel state. A creation publish
   that no relay accepted is tried again the same way.
2. **Replay.** The runner queries `client.database().query(filter)` for cached outer events.
   `nostr-phase0-fixes` reads the database page by page instead, the same way it reads each relay in
   step 4. When that read is cut short and holds no creation event, the runner looks for one in the
   database by itself.
3. **Subscription.** The runner opens `client.notifications()` first and then calls
   `client.subscribe(filter, None)`. When the live notification queue overflows,
   `nostr-phase0-fixes` reads the history from the relays again, and an overflow during that read
   runs it once more.
4. **Sync.** The runner spawns `client.sync(filter, &SyncOptions::default())` (NIP-77
   negentropy). When the sync finishes, it queries the local database again, oldest first, and
   processes every outer event ID that isn't in `seen_ids`, which catches events that a lagging
   broadcast receiver missed and events that the sync found. `nostr-phase0-fixes` replaces the sync
   with a paged read. It reads each relay page by page, 500 events a page, newest first, with its
   own cursor for each relay. It keeps only outer events that decrypt under the channel key, at most
   10,000 events and 32 MiB per read. A read counts as complete only when it stayed within those
   limits, at least one relay read in full, and every other relay read in full or couldn't be
   reached. A relay reads in full when it showed its oldest event and the walk could show that it
   read every second in full. When a page sits wholly in one second and brings nothing new, the
   relay may have cut that second short, so the walk checks the second. A longer page from the same
   relay settles it, and so does a probe for one event more than the walk saw, or a NIP-45 `COUNT`
   for that second. A relay that doesn't connect within 2 seconds, or closes the query with an
   `auth-required:`, `restricted:` or `blocked:` prefix, counts as unreachable. A timeout, a failed
   relay, no relay at all, an event newer than the page asked for or outside the filter, more than
   200 pages, or a second the walk can't check makes the read incomplete.
5. **Order.** The runner task processes `startup_init_event` and then `published_init_event`, when
   they exist, and then the cached `stored_events` oldest first (`.rev()`). It signals
   `replayed_tx`, which triggers the `Generated` identity's publish-after-fold check, and then enters
   its live `select!` loop. `nostr-phase0-fixes` sends `ChannelRunnerEvent::ReplayComplete` once it
   has delivered the local database and a complete read of the relays. When a read is incomplete,
   it reads again after 1, 2 and 4 seconds, and after the fourth read it sends `ReplayComplete` with
   what it has.

### Publishing

- `ChannelRunner` keeps two in-memory sets per runner, `seen_ids` for outer event IDs and
  `seen_inner_ids` for inner event IDs. The live path adds an outer ID to `seen_ids` before it
  decrypts the event and checks the MAC, so anyone who can publish to the relay can grow the set
  without the channel secret.
- **`dispatch`.** The runner sends the outer event with `client.send_event` (10-second ack timeout
  per relay). The send succeeds when at least one relay accepts the event
  (`!output.success.is_empty()`). On success, the runner adds the outer ID to `seen_ids`, applies
  the inner event locally through the same `process_inner_event_once` path that incoming events
  take, and waits for the consumer's `ack` oneshot. When no relay accepts the event, or the send
  fails, it returns `Err` without applying the event locally, and it MUST purge the dead outer event
  ID from the local `NostrDatabase`. On `7100ee45`, `nostr-relay-pool 0.44.3` saves the outer event
  to `client.database()` before it sends the event to relays. Skipping the local apply still leaves
  the failed outer event in a database that stores events, such as `NostrLMDB`, where the query
  after sync or a channel restart replays the event locally. `nostr-phase0-fixes` purges a rejected
  event from the database for both `dispatch` and `publish`. Nothing republishes a rejected or
  missed event to those relays automatically.
- **`publish`.** Chat and receive-address shares use `publish`, since they emit optimistic
  `pending: true` UI state first. The runner sends the outer event and adds its outer ID to
  `seen_ids` without applying the event locally. `publish` leaves a rejected event in the database,
  like `dispatch`. On `7100ee45`, `publish` doesn't add the inner ID to `seen_inner_ids`, so a peer
  that wraps a sent inner event in a fresh outer event can make the sender process the inner event
  again. `nostr-phase0-fixes` records the inner ID once a relay accepts the event.
- **Teardown.** `ChannelRunnerHandle::shutdown()`, or dropping the last handle clone, signals the
  runner's watch channel. The runner then calls `client.unsubscribe(&channel_sub_id)` and exits the
  task.

### Persistence

| State | Storage | Lifetime |
| ----- | ------- | -------- |
| Remote signing sessions (`RemoteSignSession`) | `FrostCoordinator` mutation log (`Mutation::RemoteSigning`) | They're persisted and tied to `key_id`, so `DeleteKey` prunes the sessions. |
| Nonce consumption and replenishment (`ConsumeNonces`, `NewNonces`) | `FrostCoordinator` mutation log (`Mutation::Signing`) | They're persisted and not tied to `key_id`, so nonce consumption survives key deletion. Apps MUST flush `ConsumeNonces` and `UseRemoteSignSession` atomically before the USB send (section 5). |
| Remote keygen (`remote_keygen::State`) | Memory on `FrostCoordinator` | The state is ephemeral, and `clear_tmp_data` wipes the state. An app restart during a keygen loses the round, and only the finalized key persists through `mutate_new_key`. |
| Remote recovery | Core keeps no state. Channel events live in the Nostr database and on relays. | Each start rebuilds the fold from the Nostr replay. The finalized key and `DeviceNeedsConsolidation` persist through `finalize_remote_recovery`. |
| Channel events and the signing tree | Outer events in the caller's `NostrDatabase` (such as `NostrLMDB`), with `SigningEventTree`, `ActivityState` and `seen_*` in memory | `SigningEventTree`, `seen_*`, `address_announcements` and `signing_starts_by_txid` rebuild from the Nostr database replay and relay sync. `ActivityState.observed_txs` comes only from local wallet notifications and isn't rebuilt from the Nostr replay. |
| `NostrIdentity` | The app's settings store outside `frostsnap_nostr` | The secret key MUST NOT be stored in plaintext. Apps MUST seal it with an AEAD under a key held by the platform key store and MUST NOT store it in `fs_app_global_settings` (section 9). Clearing the identity MUST delete the sealed key and MUST wipe the local Nostr event database. The identity validates on load (`Nsec::parse`). |

## 9. Security

### Visibility

| Observer | Visible | Hidden |
| -------- | ------- | ------ |
| **Untrusted relay** (no `ChannelSecret`) | A fresh throwaway outer pubkey per event, the `h` tag (`channel_id_hex`), outer kind `4`, `created_at` and arrival timing, the NIP-44 padded ciphertext length, the optional NIP-40 `expiration` (which tells 24-hour keygen, 30-day recovery and non-expiring signing channels apart), client IP and session metadata unless the client uses Tor or a proxy, and external public kind-0 fetches (`fetch_metadata(author_pubkey)` on a local cache miss for every newly seen member). | Inner event kinds, inner signatures, chat text, `WireSignTask`s and Bitcoin transactions, the wallet's `AccessStructureId`, XPUB and addresses, device IDs and participant roles. A relay can't forge inner events past the Base64 and NIP-44 HMAC-SHA256 checks (`decrypt_inner_event`), though it can rewrap existing ciphertext in a new outer event (section 2). |
| **Channel secret holder** (a member, an invitee, a leaked link, or anyone who learns the `AccessStructureId`) | Every inner event, including chat text, `WireSignTask`s with full Bitcoin inputs, outputs and amounts, receive-address indices and memos, member Nostr pubkeys and profiles, `ChannelInitData` (including `root_shared_key`, hence the full wallet XPUB and on-chain history), `RemoteSignRandomness`, devices' raw binonces and unblinded signature shares, registered `DeviceId`s, and in recovery lobbies every posted `ShareImage`, which together rebuild the polynomial and so the signing channel's `AccessStructureId`. A holder can also write to every inner decoder, and the 1 MiB bincode limit doesn't bound sequences inside serde-decoded fields (section 3). | Hardware device secret shares, device secret nonces, and for lobby members who weren't selected, the private DKG subchannel traffic that NIP-44 ECDH protects. |
| **Hardware device** (USB) | `Keygen::Begin` (including every selected coordinator's public Nostr key `0x02 \|\| xonly_pubkey` in `coordinator_public_keys`), `agg_input`, VRF certificates and `SessionHash`, and `RequestSign` (blinded `agg_nonces`, the `WireSignTask`, `GroupSignReq.access_structure_id`, which is the exact input that derives the signing channel's permanent `ChannelSecret`, plus `rootkey`, `coord_share_decryption_contrib` and the device's own `CoordNonceStreamState`). | `RemoteSignRandomness`, coordinator `nsec`s, profiles, chat and relay traffic. Firmware never gets `RemoteSignRandomness`, so firmware can't cancel the coordinator's blinding. |

### Privacy

- **External profile fetches (F13c).** On first sight of every member pubkey in a channel, except
  the throwaway signing-channel creation author, `spawn_profile_fetch` checks the local database
  (`get_cached_profile`) and on a miss queries public relays with `fetch_metadata`. The query always
  goes out for `Generated` identities, which public kind-0 caches don't hold, and for any
  `Imported` identity that isn't cached. Public relays that see those queries can link the client's
  IP and session to the group's Nostr identities and see which pubkeys belong to the same wallet.
- **`Imported` and `Generated` identities.** An `Imported` identity ties the wallet group to the
  user's public Nostr `npub` for every holder of the `ChannelSecret`, and it depends on public relay
  kind-0 lookups. A `Generated` identity keeps the wallet apart from an existing public Nostr
  identity, and a fresh identity per channel avoids linking wallets, as long as external kind-0
  fetches don't leak to relays.
- **Permanent signing-channel secret (F10).** A signing channel's `ChannelSecret` is a fixed
  function of `AccessStructureId`, and its outer events never expire. Anyone who ever learns the
  `AccessStructureId`, including a compromised hardware signer that receives
  `GroupSignReq.access_structure_id` during signing, has permanent read and write access to the
  channel, with no key rotation or member eviction. Remote recovery widens that exposure. Once
  threshold share images are posted, anyone with the recovery link can rebuild the root polynomial
  and derive the signing channel's `ChannelSecret` while the 30-day recovery posts stay available.
- **Relay and network metadata.** Public relays see which clients subscribe to the same `h` tag,
  when they publish, and the padded message sizes. A large `TransactionTemplate` or `KeygenInput`
  lands in a larger NIP-44 padding bucket than a chat message. Custom or private relays and Tor or
  proxy transport reduce IP and traffic correlation.
- **Logging.** Implementations MUST NOT log `ChannelSecret`, `shared_secret`, `nsec` keys,
  decrypted inner-event plaintexts, `WireSignTask` contents or `root_shared_key` bytes. Apps MUST
  NOT store an `nsec` in `fs_app_global_settings`, because `frostsnap_coordinator/src/settings.rs`
  logs every `(key, value)` row in `DEBUG` and `WARN` spans. On `7100ee45`, `Nsec` and
  `NostrIdentity` derive `Debug` and print the `nsec`, and `ChannelSecret` and `ChannelKeys` derive
  `Debug` and print the channel secret and the shared key. `channel_runner.rs` also logs
  `tracing::warn!` errors from `serde_json::from_str(&decrypted)`, which can echo decrypted string
  fragments before the inner signature is checked, and several warning and debug logs include member
  pubkeys, claimed `DeviceId`s and inner event IDs. `nostr-phase0-fixes` redacts `Nsec` in `Debug`
  output and logs only the JSON error's category, while `ChannelSecret` and `ChannelKeys` still
  print their bytes.

### Guarantees

1. **Single-use nonces.** `offer_to_sign` reserves a stream that no other session uses
   (`all_used_nonce_streams`). `sign_with_nonce_reservation` moves a reservation from `Open` to
   `Used`, pins its `SignSessionId`, and stages an untied `ConsumeNonces` mutation next to
   `UseRemoteSignSession`, and apps MUST flush both atomically before the USB send (see the
   `7100ee45` caveat in section 5). `nostr-phase0-fixes` also spends a `Used` reservation's nonces
   when it applies `UseRemoteSignSession`, which covers logs that older builds wrote. A retry of a
   `Used` reservation against a different subset is refused. Hardware devices also destroy nonces as
   they sign (`frostsnap_core/src/device_nonces.rs`), so two coordinators that disagree on a subset
   lose liveness, and they never lose secret shares.
2. **Dark Skippy.** `RemoteSignRandomness` blinds the final nonce against an observer who only sees
   the signature on chain. Signers commit their binonces in `OpenNonceStreams` before
   `Request.randomness` exists. An honest coordinator never sends `randomness` or other members'
   raw binonces to its signer and sends only the blinded `agg_nonces`, and `rng_for` hashes
   `(randomness, item_index, sorted_binonces)`. So signer firmware acting alone can't steer the
   on-chain nonce, as long as the signer's own coordinator is honest and the requester draws fresh,
   secret `randomness` for each request. The guarantee doesn't extend to channel members, because
   the blinding hides nothing from members.
   - Every member sees each device's raw binonces in `Offer` and its unblinded signature shares in
     `Partial`. Firmware that colludes with any member, the requester included, can leak its share
     through those nonces without touching the chain.
   - A requester can steer the final nonce. Cancelling a request frees the `Open` reservations
     without consuming their nonces, so the next offer from each freed stream repeats the same
     binonces (section 5). A requester who has seen those binonces can grind the next request's
     `randomness` offline before publishing the request.
   - A member that offers can wait for `Request.randomness` and the other offers and then grind its
     own binonces with a modified signer. That biases the final nonce, though it leaks at most the
     colluding signer's own share, which its host already controls, and never an honest
     participant's share.
3. **Share and signature checks.** A coordinator verifies signature shares before caching them
   (`recv_remote_signature_share`) and again before combining (`combine_signatures`), and
   `combine_signatures` also verifies every final BIP-340 Schnorr signature.
4. **Abort-secure DKG.** Every coordinator and device certifies the identical aggregate keygen
   input with VRF proofs (`certpedpop`), so tampering aborts the keygen and can't produce a skewed
   key. Before finalizing, each person compares the `SessionHash` on their devices with their app,
   and people in different places SHOULD also compare the hash with each other out of band. Only
   that comparison shows that a hijacked host didn't split them into separate keygens.
5. **Private DKG subchannel.** Each keygen round gets a fresh random 16-byte subchannel secret,
   encrypted for each selected coordinator with NIP-44 ECDH, so lobby members who weren't selected
   can't read the DKG traffic.
6. **Input guards.** Inner events are checked by ID and signature. Bincode decoding has a 1 MiB
   limit, which doesn't count sequences and maps inside serde-decoded fields (section 3). Bitcoin and
   test sign tasks pass `WireSignTask::check` before anyone accepts them, and section 10 covers the
   missing `WireSignTask::Nostr` hash check. Receive-address shares carry only a derivation index,
   so peers can't inject foreign addresses.

## 10. Open questions

Hardening against malicious channel members isn't complete. Before the wire format is frozen and
remote signing ships to users, maintainers need to settle these protocol decisions along with the
remaining findings about malicious peers (`F1` to `F13`).

### 1. Domain tag

`ChannelSecret::from_access_structure_id` derives the wallet signing channel from
`"NOSTR_CHANNEL_SECRET/6"`. Changing the tag after release cuts existing wallets off from their
channel history, so maintainers must either freeze `/6` or pick a cleaner domain tag before
shipping.

### 2. Subset selection (F6a)

- **Settling-timer split.** Each client runs its own 4-second settling timer and picks its own
  subset by `(created_at, event_id)`. Two clients that see different offers at expiry pick
  incompatible subsets and stall the round. An explicit `ConfirmSubset` message from the requester
  would remove split rounds.
- **Unpicked nonce streams (F6a).** An `Open` reservation whose offer isn't picked never frees its
  nonce stream today. The app keeps four streams per device, so four unpicked rounds use up a
  device's signing capacity until someone cancels the reservations manually. Together with F6b, a
  malicious peer can drain a victim's streams by racing back-dated offers that claim other members'
  indices. Unpicked `Open` reservations need automatic release once a round confirms, and a `Used`
  reservation must never be released.
- **Cancelled reservations.** Cancelling frees `Open` reservations without consuming their nonces,
  so the next request gets the same binonces again. A requester can then grind its `randomness`
  against binonces it has already seen (section 9). Maintainers need to decide whether a cancel
  should consume the reserved nonces.

### 3. Authentication (F1, F2, F6b, F9, F10)

- **F1. Unauthenticated host and leader.** `nostr-phase0-fixes` resolves this finding. Invite links
  pin the host's or leader's pubkey, lobby keys derive from it, and lobbies ignore creation events
  from any other author (sections 1 and 3).
- **F2 and F6b. Unauthenticated `ChannelInitData` and share indices.** Members check the signing
  channel's creation event against their saved owner lists, and invitees pin its inner ID
  (section 5). `SigningEventTree` refuses an offer that names a share the owner list gives to
  someone else, and a partial whose author made no offer in its `offer_subset` for that share.
  Signing events wait for the creation event, so the owner list is complete before the tree takes an
  offer. A share index that the owner list lacks stays open to any member. On `7100ee45`, the first
  creation event seen wins, and nothing checks who owns a share index. A peer there can spoof
  `ChannelInitData`, panic `ChannelClient` with a `ShareIndex` of `2^32` or more, or claim honest
  members' indices in back-dated offers to stall signing and lock their nonce streams.
  `nostr-phase0-fixes` adds the range, `ChannelInitData`, owner-list and ownership checks. A member
  with no saved owner list and no pinned link still can't tell a forged roster from the real one,
  and closing the open indices needs a roster that every member can authenticate.
- **F9. Cross-channel replay.** Inner events carry no signed tag that binds them to a channel. A
  peer present in two lobbies with the same host can replay a signed `StartKeygen` and its
  `Register`s from an earlier channel into a new lobby. A fix is to require a signed inner
  `["h", "<channel_id_hex>"]` tag on every inner event and drop mismatches on receipt.
  `nostr-phase0-fixes` ignores a host's or leader's control messages no newer than the lobby's
  creation event, which stops replays from older lobbies but not from a lobby that's still open.
- **F10. Permanent signing secret.** Maintainers need to decide whether a signing channel that
  derives from `AccessStructureId` and can't be rotated is acceptable, given its exposure through
  recovery and through signing requests to devices (section 9), or whether signing channels should
  use an independent secret that can be rotated.

### 4. Recovery (F3, F4, F5)

- **F3. Unbound `DeviceId`s, forged share images and unchecked `Finish` refs.** Posted share images
  reveal the polynomial in the exponent, so any lobby member can compute valid share images at other
  indices. A member can post one under another member's `DeviceId`, which overwrites that member's
  persisted `device_to_share_index` entry, or at an index of `2^32` or more, which panics
  `RecoveryLobbyState::channel_participants` on `7100ee45`. A leader's `Finish` can also reference
  shares that don't fit the recovered key, and their authors and indices still enter
  `channel_participants()`. A fix is to range-check share indices on arrival, bind each `DeviceId`
  to its first author, build local device maps only from the local author's own posts, and keep only
  the `Finish` refs whose share fits the recovered key.
- **F4. Wallet swap.** This is the highest-impact finding. `Fingerprint::FROST_V0` checks 0 bits
  for `t = 1`, 18 bits for `t = 2` and 36 bits for `t >= 3`, and `find_valid_subset` returns its
  best match even below 36 bits. `RecoveringAccessStructure::new` adds posts one at a time and fixes
  the threshold at the first key it finds (section 6), so the first posts decide which wallet the
  lobby offers.
  - Without a `threshold_hint`, two posts with the same point at two different indices interpolate
    to a constant polynomial, which passes with 0 bits and needs no grinding. The threshold then
    stays at 1, and every later search only looks at single images, so the real wallet never
    appears. If the leader finishes on those two posts, members persist a 1-of-n wallet whose key
    the attacker chose.
  - With `threshold_hint: Some(1)`, a single image of the attacker's choosing passes the same way.
  - A member who posts first can fix the threshold at 2 with a key ground to 18 bits, so the lobby
    never searches for a real threshold-3 wallet posted later. With a hint of 3, the same attack
    needs a key ground to 36 bits.
  - The attacker's key can also go through an honest member's share image. That member's device
    fits the key, so a check that a local share fits passes, while spending needs the attacker's
    share and holds later deposits hostage.

  A fix needs an authenticated reference to the original wallet. Members SHOULD refuse to persist
  unless the recovered key matches an `AccessStructureRef` from a trusted source, such as a local
  device that still holds its share with that metadata. A local share that fits the key is a partial
  check only, because the hostage key passes the check. A check code that members compare out of
  band shows that they recovered the same key, and it can't show that the key belongs to the
  original wallet. The search itself should run once over all posts, or take the threshold from the
  hint alone. `nostr-phase0-fixes` runs one search over the whole pool, so the first posts no longer
  fix the threshold, and the check against an authenticated wallet reference stays open.
- **F5. Fuzzy-recovery CPU cost.** Every `Share` calls `RecoveringAccessStructure::new`, which
  calls `add_share` and so `try_fuzzy_recovery` once per share. That makes `O(n)` fuzzy searches per
  `Share` and `O(k^2)` across `k` shares, all run synchronously on the async task. Without a
  `threshold_hint`, each search goes through subset sizes `2..=n_indices`, and even with a hint,
  duplicate posts at each index multiply the combinations. A fix is to cap posts per author and per
  index, run fuzzy recovery once per post off the async executor with a hard search budget, and
  decide whether remote lobbies should require `threshold_hint`. `nostr-phase0-fixes` caps the
  pool at 32 shares per member and 64 in all, and it runs one bounded search at a time on a
  blocking thread, for the pool and for a `Finish`.

### 5. Transport (F11, F13)

- **Outer kind `4` (F13a).** Some relays restrict reading kind-4 (NIP-04) events by `p` tag or
  require NIP-42 authentication. Maintainers need to decide whether to move outer events to a
  regular custom kind before release. An ephemeral kind won't work without a new history model,
  because the creation lookup at startup and the background sync need stored history. They also need
  to decide whether the keygen protocol subchannel should get its own inner kind instead of sharing
  `9002`. Inner kinds `9001` to `9003` overlap the NIP-29 moderation kinds, which is harmless while
  they stay encrypted.
- **NIP-44 size ceiling (F13b).** `nostr 0.44.8` sends at most 65,408 bytes of NIP-44 plaintext and
  accepts up to 65,535 bytes, because it implements only NIP-44's original 2-byte length prefix.
  That leaves about 48 KiB for bincode payloads after Base64 and the inner JSON. A multi-input
  Bitcoin `TransactionTemplate` or a large DKG transcript can go over this limit unless clients
  adopt NIP-44's extended 6-byte length prefix (up to `2^32 - 1` bytes), split payloads into chunks,
  or adopt a larger framing.
- **NIP-44 version byte.** Receivers need to check that a payload's first byte is `0x02`, a check
  that `7100ee45` skips (section 2).
- **Profile fetches and linkability (F13c).** Maintainers need to decide how to stop `ChannelRunner`
  from sending public kind-0 queries to relays on a cache miss for channel members, especially
  `Generated` identities, and whether to default to a `Generated` identity per channel plus custom
  or private relays and Tor or proxy support.
- **Message order.** On `7100ee45`, a `StartKeygen` that arrives before the keygen lobby's creation
  event stays ignored unless a `Register` it references arrives afterwards (section 4). Relays
  needn't return stored events oldest first, so a member catching up can get the start before the
  creation event. `nostr-phase0-fixes` retries the held start. It also holds a recovery `Finish`
  that arrives before its shares and retries it when they arrive (section 6).
- **Unbounded memory (F11).** Bounds are needed on `seen_ids` (which grows before the MAC check),
  `seen_inner_ids`, `ChannelState.members`, keygen's `events_by_id` and `participants`, the DKG's
  `RemoteKeygenState.buffered`, signing's `SigningEventTree.requests`, per-request `offers` and
  `pending` stash and `ActivityState` maps, recovery's `pre_gate_buffer`, `participants`, `shares`
  and `posted_shares`, concurrent external profile fetches, `StartKeygen`'s `e`-tag count and relay
  fetches, and the outer content length before Base64 decoding (at most 87,472 bytes for
  `MAX_PAYLOAD_SIZE = 65,603`). Serde-decoded fields in sign tasks need their own collection
  limits, because the bincode limit doesn't count sequences inside serde fields (section 3).
  `nostr-phase0-fixes` bounds the outer content length, history reads, `StartKeygen` `e` tags and
  fetches, the DKG buffer, recovery's `pre_gate_buffer`, share pool and remembered shares, and the
  signing events held before the creation event, and the rest of this list is still open.

### 6. Interoperability

- **Other signers (OpenFROST and Signer Protocol v1).** On `7100ee45`, `DeviceKind` allows only
  `Frostsnap` and `AppKey`, which hides each device's manufacturer and model from remote
  coordinators, so lobbies can't show manufacturer diversity or warn when one manufacturer holds
  `threshold` or more shares. `nostr-phase0-fixes` carries a third-party signer's manufacturer and
  model, with Signer Protocol v1's 32-byte ASCII bounds, in an extension after `Register` and
  `Share` (sections 4 and 6), so lobbies can show them, though nothing warns about one manufacturer
  yet. Maintainers could also accept vendor-neutral `frost://` invite URIs next to `frostsnap://`
  before freezing the wire format.
- **`WireSignTask::Nostr` hash check (Phase 1 blocker).** Before `KeyPurpose::Nostr` signing is
  turned on (stock firmware answers with `Standby` today), `WireSignTask::check` MUST verify the
  canonical NIP-01 hash
  `SHA-256([0, pubkey, created_at, kind, tags, content]) == event.hash_bytes == hex(event.id)` and
  `event.pubkey == derived_xonly_key`, instead of trusting the wire `hash_bytes`.
- **Pinned vectors.** No test pins a `WireSignTask::BitcoinTransaction` or `WireSignTask::Nostr`
  payload, a DKG transcript beyond the single-receiver vectors, or a `GroupSignReq` and its
  `SignSessionId`. A second implementation also has to reproduce `schnorr_fun 0.13.0`'s FROST and
  `certpedpop` rules from the crate source. Vectors for these types and an end-to-end signing vector
  should land before the format is frozen.

### Hardening

These findings don't change the wire schema, and they're tracked as library fixes.

- **F7.** Filter held `StartKeygen` retries by `lobby.initiator` before `min_by_key` in
  `frostsnap_nostr/src/keygen/lobby.rs`. `nostr-phase0-fixes` adds the filter.
- **F8.** Validate compressed secp256k1 points, reject duplicate `DeviceId`s and repeated authors,
  reject coordinator-ID collisions (`0x02 || xonly_pk`), and gate `KeygenResolved` on
  `resolved.includes(&local_pubkey)` in `frostsnap_nostr/src/keygen/lobby.rs` and
  `frostsnap_core/src/coordinator/remote_keygen.rs` (`begin_remote_keygen`), returning errors instead
  of panicking. `nostr-phase0-fixes` adds these checks.
- **F12.** In `GroupSignReq::from_binonces` (`frostsnap_core/src/coordinator/signing.rs`), check
  that there's at least one participant, that every nonce count is non-zero and equal to the first
  participant's, and that share indices are unique. In `build_sign_sessions`
  (`frostsnap_core/src/coordinator/remote_signing.rs`), also check each count against the task's
  `n_signatures` and the participant count against the wallet threshold, which avoids
  `schnorr_fun`'s panic in `randomized_coordinator_sign_session` when `nonces.len() < threshold`.
  `nostr-phase0-fixes` adds these checks.
- **DKG buffer, failed sends and `ConsumeNonces` order.** Keep the unprocessed tail of
  `RemoteKeygenState.buffered` across phase changes, skip buffered messages that fail, and bound the
  buffer in `apply_keygen_message` (`frostsnap_core/src/coordinator/remote_keygen.rs`). Delete dead
  outer event IDs from `client.database()` when `send_prepared_message` gets no relay acks. Stage
  `ConsumeNonces` before `UseRemoteSignSession`, and wrap `persist_update` in a SQLite transaction in
  `frostsnap_coordinator/src/frostsnap_persist.rs`. `nostr-phase0-fixes` makes every change here.
- **Secret `Debug` output.** Give `Nsec`, `NostrIdentity`, `ChannelSecret` and `ChannelKeys`
  `Debug` impls that redact their secrets. `nostr-phase0-fixes` redacts `Nsec`, which covers
  `NostrIdentity`.
