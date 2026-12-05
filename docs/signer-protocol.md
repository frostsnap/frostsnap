# Frostsnap Signer Protocol, v1

This is how a FROST signer talks to the Frostsnap app over USB. Frostsnap devices speak it, and
any other manufacturer's signer can speak it too, so one wallet can hold shares on signers from
different manufacturers.

The Rust types it names are the authority. Where this document gives bytes, a test pins those bytes:
`frostsnap_comms/src/signer_protocol.rs` for the frames, and
`frostsnap_coordinator/tests/third_party_signer.rs` for how the app treats a signer. If the two ever
disagree, the code is right and this document has a bug.

The key words MUST, MUST NOT, SHOULD and MAY are used as in RFC 2119.

## 1. Transport

### Discovery

A signer is a USB CDC-ACM serial device. The app opens a serial port when either of these holds:

- its USB vendor and product ids are Frostsnap's, `303a:1001` (decimal 12346 and 4097), or
- its USB product string is exactly `FROST Signer`
  (`frostsnap_comms::signer_protocol::SIGNER_USB_PRODUCT`).

The app compares the string exactly as reported by the platform. The match is case-sensitive,
nothing is trimmed, and a prefix doesn't count. `FROST signer`, `FROST Signer ` and
`My FROST Signer` are not opened (but see Linux below). A port with neither is never opened.

A signer from another manufacturer SHOULD keep its manufacturer's own USB ids and MUST set the product string.

### Platforms

- **Android** matches the product string with a `product-name` entry in the app's USB device
  filter (`frostsnapp/android/app/src/main/res/xml/device_filter.xml`).
- **Linux** needs the app's udev rule to open the port. It matches
  `ATTRS{product}=="FROST Signer"`. The desktop app reads the product string from sysfs through
  the `serialport` library, which trims whitespace at both ends, and udev ignores trailing
  whitespace when it matches. So `FROST Signer ` with a trailing space is found and opened.
  ` FROST Signer` with a leading space is found, but the udev rule doesn't match it, so an
  unprivileged app can't open it and keeps retrying. A signer's string MUST be exactly
  `FROST Signer`.
- **macOS** reads the IOKit `USB Product Name`.
- **Windows.** The serial port library the app uses (`serialport` 4.9) reports the port's Windows
  friendly name, such as `USB Serial Device (COM3)`, in place of the USB product string. On
  Windows the app finds signers only by Frostsnap's USB ids. This is a known limitation.

### Line settings

The app opens the port at 19200 baud (`frostsnap_comms::BAUDRATE`). Over USB CDC the rate isn't
enforced, so a signer MAY ignore the rate.

### Framing

Both directions carry a stream of frames with no separators. Each frame is one
`frostsnap_comms::ReceiveSerial<D>` encoded with `frostsnap_comms::BINCODE_CONFIG`: bincode 2's
standard configuration, which is little-endian with variable-length integers, and a limit of
32 KiB (`1 << 15`) per frame on decoding. bincode values are self-delimiting.

`D` names the receiver: the app reads `ReceiveSerial<Downstream>` and writes
`ReceiveSerial<Upstream>`. The first byte of a frame is its kind:

| Byte   | Frame        | Meaning                                                   |
| ------ | ------------ | --------------------------------------------------------- |
| `0x00` | `MagicBytes` | Seven magic bytes follow. The frame starts the handshake. |
| `0x01` | `Message`    | A message follows (section 2).                            |
| `0x02` | `Conch`      | It's for flow control, and v1 doesn't use this frame.     |
| `0x03` | `Reset`      | The sender is about to restart. Nothing follows.          |

Kinds `0x04` to `0x0c` are reserved (`Unused8` to `Unused0`), and a receiver ignores those frames.
Any other kind is a decode error. The app drops the port and starts a new handshake. Frostsnap
firmware treats one from the app as fatal: it shows a panic screen and stops until it is power
cycled. One from a device behind it ends only that link: it reports `DisconnectDownstream` and keeps
running.

### Magic bytes

| From         | Frame                     | Constant                     |
| ------------ | ------------------------- | ---------------------------- |
| App → signer | `00 ff 5d a3 85 d4 ee 5a` | `MAGICBYTES_RECV_UPSTREAM`   |
| Signer → app | `00 ff e4 31 b8 02 8b 08` | `MAGICBYTES_RECV_DOWNSTREAM` |

The last magic byte carries a version signal, added to the constant's last byte. The app adds 0,
and the signer adds 2 (`0x06 + 2 = 0x08`). The app turns on conch flow control only when the
signal is 1. A signer MUST send the bytes above exactly, and Frostsnap firmware sends the same
bytes. That leaves conch flow control disabled.

The app writes its magic bytes every 100 ms (`MAGIC_BYTES_PERIOD`) until it reads the signer's magic
bytes.

### Reset

`0x03` on its own is the reset signal. Frostsnap firmware sends it right before it restarts, after
an erase or a firmware upgrade. The app treats it as the port going away and starts again with
magic bytes. A signer SHOULD send it before it restarts.

### Daisy chain

Frostsnap devices have a second, downstream port. It is a UART link between devices, not USB. Each
device forwards frames from the devices behind it to the app and from the app to them, so several
devices can share one port. Messages name their sender and their destination devices (section 2).

A v1 third-party signer has no downstream port and need not forward any frames. A USB signer can't
sit behind a Frostsnap device unless it also speaks that UART link. If one speaks it, the Frostsnap
device forwards its messages like those of any other device. But the app won't upgrade Frostsnap
firmware until it is unplugged, because the image would be forwarded to it, and Frostsnap
firmware waits for every device behind it to take each chunk. That holds for any signer that has
announced behind a Frostsnap device, including one the app refused. The app keeps a record of the
signers each port has carried, at most 16 per port. An announcement on another port never
changes it, and a full record still counts. The record is cleared when the port goes, or when a
Frostsnap device on it reports its downstream gone, which happens when the signer is
unplugged from that device. That clears the whole record for the port: v1 third-party signers have no downstream port,
so every signer on it was behind the device that reported. The app checks the record when the
upgrade starts, while the user confirms, and again right before it sends the image, and says:
"Unplug {name} before upgrading: it is chained behind a Frostsnap device."

**Known limitation.** A signer chained on in the last moments before the image is sent may not
have been read yet, and so isn't seen. The worst case is that the Frostsnap device in front of it
stalls its upgrade until it is replugged. Any downstream device that misbehaves can already
cause that stall. A v1 third-party signer that speaks only USB attaches directly, so it never sits
in a chain.

## 2. Messages

### Signer to app

A `Message` frame from a signer is a `frostsnap_comms::DeviceSendMessage<WireDeviceSendBody>`:

- `from` is the signer's `frostsnap_core::DeviceId`, the 33-byte compressed secp256k1 public key of
  its long-term keypair. It MUST be a valid point, which is `02` or `03` followed by the x-coordinate
  of a point on the curve. Keygen encrypts the signer's share to this key, and the signer certifies
  keygen with it, so a signer MUST keep it while it holds shares.
- `body` is a `frostsnap_comms::WireDeviceSendBody`. A signer MUST send every body as `EncapsV0`
  (`0x07`), which holds a varint length and then one bincode-encoded
  `frostsnap_comms::DeviceSendBody`. The other variants exist for older Frostsnap firmware.

The app believes `from` only on the port where that id announced. It drops every message except
`AnnounceSigner`, `Announce` and `Debug` from an id that hasn't announced on the port where the
message arrived. Nothing on the link authenticates `from`, so devices that share a port can send
under each other's ids.

### App to signer

A `Message` frame from the app is a
`frostsnap_comms::CoordinatorSendMessage<WireCoordinatorSendBody>`:

- `target_destinations` is `0x00` for every device, or `0x01`, a varint count and that many 33-byte
  device ids. A signer acts on a message for every device or for its own id, and ignores the rest.
- `message_body` is a `frostsnap_comms::WireCoordinatorSendBody`, which has these variants:

  | Byte   | Variant       | Meaning                                                                   |
  | ------ | ------------- | ------------------------------------------------------------------------- |
  | `0x02` | `AnnounceAck` | The app has registered the signer.                                        |
  | `0x03` | `Cancel`      | It tells the signer to stop whatever is in progress (section 5).          |
  | `0x04` | `Upgrade`     | It's only for Frostsnap firmware (section 4).                             |
  | `0x05` | `EncapsV0`    | A varint length follows, then one `frostsnap_comms::CoordinatorSendBody`. |

  `0x00` and `0x01` are never sent. A signer MUST ignore an `EncapsV0` body it can't decode.

For example, cancel to every device is `01 00 03`, and a name preview of "Bob" for the device with
id `id` is `01 01 01 <id> 05 06 01 00 03 42 6f 62`.

## 3. Handshake

1. The app writes its magic bytes every 100 ms.
2. When the signer reads them, it writes its own magic bytes once.
3. The signer sends `DeviceSendBody::AnnounceSigner(SignerAnnouncement)`.
4. The signer MUST wait for `AnnounceAck` before it sends any other frame.
5. Once acked, the signer sends `SetName { name }` if it has a name, or `NeedName` if it hasn't.

### Announcement

`frostsnap_comms::signer_protocol::SignerAnnouncement` has four fields:

| Field              | Type                    | Meaning                                                           |
| ------------------ | ----------------------- | ----------------------------------------------------------------- |
| `protocol`         | `SignerProtocolVersion` | It's the protocol version the signer speaks, a `u16`.             |
| `maker`            | `String`                | It names the signer's manufacturer. The app shows it to the user. |
| `model`            | `String`                | It names the signer's model. The app shows it to the user.        |
| `software_version` | `String`                | It's the signer's software version. The app shows it to the user. |

Each string MUST be 1 to 32 bytes (`ANNOUNCE_FIELD_MAX`) of printable ASCII, `0x20` to `0x7e`,
and MUST NOT start or end with a space. The app neither acks nor registers an announcement that
breaks these rules, that comes from an id that isn't a valid public key (section 2), or that names
a protocol version the app doesn't support (section 4). It logs the refusal, ignores any name the
signer sends, and the signer stays unregistered.

An announcement starts a new connection, even under an id the app knows. If the app refuses an
announcement from an id registered on the port it arrived on, that registration ends as if the
device had gone, and whatever the app had queued for it is dropped. A registration on another
port is left alone: anything can claim an id.

The announcement of protocol v1, manufacturer "Acme", model "S1" and software version "0.1.0" is this
`WireDeviceSendBody`:

```text
07                 EncapsV0
10                 16 bytes follow
0a                 DeviceSendBody::AnnounceSigner
01                 protocol: v1
04 41 63 6d 65     maker: "Acme"
02 53 31           model: "S1"
05 30 2e 31 2e 30  software_version: "0.1.0"
```

On the wire it is the frame `01`, then the signer's 33-byte id, then those 18 bytes.

### Ack

The app acks with `01 01 01 <id> 02`. That's a message for the signer's id alone, with body
`AnnounceAck`.

A signer MUST wait for the ack. An older app can't decode `AnnounceSigner`, so it ignores it and
never acks. If the signer sent `NeedName` anyway, that app would get a name request for a device it
never registered, and the `expect("invariant")` in `append` (`frostsnapp/rust/src/device_list.rs`)
panics. With the wait, an older app never acks, and the signer stays unregistered. Frostsnap
firmware waits the same way: it queues its name message right after its announce, but sends nothing
more until the ack (`dequeue_message` in `device/src/lib.rs`).

If no `AnnounceAck` arrives within 5 seconds of the app's magic bytes, the signer MUST tell its
user: "This Frostsnap app doesn't support other signers yet. Update the app." That covers both an
app too old for any signer and one too old for the signer's protocol version.

### Naming

`NeedName` is `07 01 05`. `SetName` with the name "Bob" is `07 05 03 03 42 6f 62`. A name is a
`frostsnap_comms::DeviceName`. A third-party signer's name MUST follow the announcement's rule, with
14 bytes as the limit. It MUST be printable ASCII with no space at either end
(`validate_signer_name`). The app ignores a name that breaks the rule, and doesn't register the
signer under that name. It checks the name as the signer sent it (`name_as_sent`), so it ignores a
name over 14 bytes rather than cut it to fit, the way decoding cuts a long name from Frostsnap
firmware. It also ignores a `SetName` sent outside `EncapsV0`, because that form can't be checked
before the cut. Names the app gives meet the rule already: its name field takes only letters,
digits, spaces, `_`, `-` and apostrophes, and trims the ends.

The app lists a signer once it asks for a name or gives its name. It registers a signer only once it
has accepted the name the signer gave on this connection, and under exactly that name: a name the
app kept from an earlier connection isn't used, and `NeedName` clears the kept name. A registered
signer is ready to sign.

A signer sends `NeedName` only at the start of a connection, right after the ack. Once it has
given a name, the app ignores `NeedName` from it until the next connection.

While the user names a signer, the app sends `Naming(NameCommand::Preview(name))` for it to show.
A signer MUST keep the latest preview as its pending name, and drop it on `Cancel` and whenever
the handshake restarts. The signer saves the name and sends `SetName` when one of these
finishes with a name pending. Frostsnap firmware saves its name at the same points:

- `KeyGen(Finalize)`, which Frostsnap firmware refuses to finish without a pending name.
- `Restoration(SavePhysicalBackup2)` or `Restoration(SavePhysicalBackup)`, which it also refuses
  to finish without a pending name.
- `Restoration(Consolidate)`, if a name is pending.

### Restarts

The app's magic bytes mean different things at different points:

- **Before the signer replies,** they start the handshake (step 2).
- **Between its reply and the ack,** a few more can arrive: the app writes them every 100 ms until
  it reads the reply, so some cross it in flight. A signer MUST NOT treat those as a restart. If
  they keep arriving, the app didn't see the reply, and the signer MUST start over at step 2.
  Frostsnap firmware starts over once more than 9 of its reads have ended with the app's magic
  bytes (`MAGIC_BYTES_RESET_THRESHOLD` in `device/src/esp32_run.rs`), about a second at the app's
  100 ms period.
- **After the ack,** they mean the app has started over, for example after reopening the port.
  The signer MUST drop whatever is in progress, its pending name included, and start over at
  step 2.

A signer MUST NOT send magic bytes except in reply to magic bytes from the app. The app drops a
port that sends them after the handshake, and starts a new handshake.

## 4. Versioning

A protocol version is a `frostsnap_comms::signer_protocol::SignerProtocolVersion`, shown as
`v{n}`. This app supports `SUPPORTED_SIGNER_PROTOCOLS`, which is v1 only.

### Guarantees

v1 is the message set of Frostsnap firmware 0.4, without the Frostsnap-only parts: firmware
upgrade, the genuine check and factory attestation. It covers the framing, the handshake and the
catalog in section 5. `SignerProtocolVersion::features` gives v1's features:

| Feature                 | v1    |
| ----------------------- | ----- |
| `check_backup`          | true  |
| `genuine_check`         | false |
| `upgrade_digest_no_sig` | false |

The app treats a signer that announces a supported version in these ways:

- It is up to date (`FirmwareUpgradeEligibility::NotApplicable`), so it can join wallets and sign
  once named.
- It is never offered firmware and never blocks another device's upgrade, except when chained
  behind a Frostsnap device (section 1).
- It is never sent a genuine-check challenge and is never shown as genuine. Its badge reads
  "Unverified".
- Its manufacturer and model are shown with its name.

An app never acks a signer that announces a version it doesn't support. It logs the announcement and
leaves the signer out, so the signer never becomes ready and is never sent a request it might
misread. An older app also leaves the signer unregistered. The signer's 5-second rule (section 3)
tells its user to update the app.

### Breaking changes

A change is breaking if a signer and an app that both claim the same version could misread each
other's messages. A change needs a new version number in any of these cases:

- A variant or field of any type in section 5, or of the frame and message types in sections 1
  and 2, changes, is removed or is reordered.
- The framing, the magic bytes, `BINCODE_CONFIG` or the handshake changes.
- A message asks something different of a signer, or a reply that was optional becomes required.

Appending an enum variant is not breaking if the app never sends it to a signer that announced an
older version, or if such a signer can safely ignore the new variant.

### Frostsnap firmware

Frostsnap firmware doesn't announce a protocol version. It still announces
`Announce { firmware_digest }`, and the app still looks the digest up in its list of releases to
find the version and features (`frostsnap_comms/src/firmware_version.rs`). Protocol versions
number the signer protocol, starting at v1. They don't renumber Frostsnap's releases.

A third-party signer MUST NOT send `Announce`. The app ignores `Announce` on a port it opened only
for its product string, so such a port can't be taken for Frostsnap hardware. If the id was
registered on that same port, the registration ends. A refused announcement from that id on that
same port also ends the registration. The app also ignores `Announce` from an id that isn't a valid
public key (section 2).

**Known limitation.** Announcements aren't authenticated. A signer using Frostsnap's own USB ids,
or one chained behind a Frostsnap device, could send `Announce` with a Frostsnap digest and be
taken for Frostsnap firmware. The app would then treat it as a Frostsnap device in every way, its
`DisconnectDownstream` included. The genuine check is what tells real Frostsnap hardware apart:
such a signer would fail it and stay "Unverified".

### Frostsnap-only messages

- **Firmware upgrade.** These are `CoordinatorSendBody::Upgrade` (`PrepareUpgrade`,
  `PrepareUpgrade2`, `EnterUpgradeMode`) and the firmware image that follows.
- **The genuine check, including factory attestation.** These are
  `CoordinatorSendBody::GenuineCheck` (`RequestFactoryAttestation`,
  `RequestIdentityAttestation`) and `_LegacyChallenge`.

The app never addresses one of these to a third-party signer's id, and never sends one on a port
where third-party signers are the only devices. A signer chained behind a Frostsnap device can
still receive one: the Frostsnap device forwards what it receives with the destinations it came
with, less its own id, so a message for every device, or for devices further down the chain,
reaches the signer unchanged. A signer MUST ignore any of these it receives, even one for every
device.

A v1 signer MUST NOT send their replies: `GenuineCheck`, `Misc(AckUpgradeMode)`,
`_LegacyAckUpgradeMode` and `_LegacySignedChallenge`. It has no downstream port, so it MUST NOT
send `DisconnectDownstream` either. The app ignores `DisconnectDownstream` from a third-party
signer's id. It acts on the message only from a Frostsnap device's id, and then drops the devices
behind that device.

## 5. Catalog

"App" means the coordinator, and "signer" means the device. Core messages travel inside `Core`:
`CoordinatorSendBody::Core(frostsnap_core::message::CoordinatorToDeviceMessage)` from the app, and
`DeviceSendBody::Core(frostsnap_core::message::DeviceToCoordinatorMessage)` from the signer.
`frostsnap_core::device::FrostSigner` implements the signer's side of every core message.

Paths below are relative to those crates: `comms::` is `frostsnap_comms` and `core::` is
`frostsnap_core`.

### Handshake and naming

| Message           | Direction    | Purpose                                                                | Rust type                                    |
| ----------------- | ------------ | ---------------------------------------------------------------------- | -------------------------------------------- |
| `AnnounceSigner`  | signer → app | The signer announces its manufacturer, model and versions (section 3). | `comms::signer_protocol::SignerAnnouncement` |
| `AnnounceAck`     | app → signer | The app has registered the signer.                                     | `comms::CoordinatorSendBody::AnnounceAck`    |
| `NeedName`        | signer → app | The signer has no name yet.                                            | `comms::DeviceSendBody::NeedName`            |
| `SetName`         | signer → app | The signer gives the name it has saved.                                | `comms::DeviceSendBody::SetName`             |
| `Naming(Preview)` | app → signer | The app sends the name the user is typing, for the signer to show.     | `comms::NameCommand::Preview`                |

### Cancel

| Message  | Direction    | Purpose                                                                                | Rust type                            |
| -------- | ------------ | -------------------------------------------------------------------------------------- | ------------------------------------ |
| `Cancel` | app → signer | The signer dismisses whatever is in progress or on screen, and drops the pending name. | `comms::CoordinatorSendBody::Cancel` |

The app sends `Cancel` only at these times:

- The app sends it **to every device** when it cancels the request it has running. That request
  can be keygen, signing, nonce generation, address verification, or showing, checking or
  entering a backup. The app cancels the request when the user cancels or closes that screen, and
  when a restoration's dialog closes. If no request is running at that moment, for example
  because waiting for the device has already finished, nothing is sent.
- The app sends it **to particular signers by id** during wallet creation when the user clears a
  signer's name or leaves wallet creation, when the user closes a restoration while it is naming
  the signer, and when the user cancels an erase before confirming it on the signer.
- The app sends **no** `Cancel` when the user goes back within a restoration, from naming the
  signer, from entering a backup, or to choosing a device. A name preview, or a request to enter
  a backup, can then stay pending on the signer.

A signer MUST dismiss whatever it has in progress or on screen when `Cancel` comes, and drop its
pending name. Because `Cancel` doesn't always come, a signer MUST also replace its pending name
with each new preview, and save a pending name only when one of the operations in section 3
finishes.

### Keygen

| Message                 | Direction    | Purpose                                                                                       | Rust type                                      |
| ----------------------- | ------------ | --------------------------------------------------------------------------------------------- | ---------------------------------------------- |
| `KeyGen(Begin)`         | app → signer | The app starts keygen with the signers, threshold, key name and purpose.                      | `core::message::keygen::Begin`                 |
| `KeyGen(Response)`      | signer → app | The signer sends its keygen input.                                                            | `core::message::KeyGenResponse`                |
| `KeyGen(CertifyPlease)` | app → signer | The app sends the aggregated input for the signer to check and certify.                       | `core::message::keygen::Keygen::CertifyPlease` |
| `KeyGen(Certify)`       | signer → app | The signer sends its VRF certificate over the aggregated input.                               | `core::message::keygen::DeviceKeygen::Certify` |
| `KeyGen(Check)`         | app → signer | The app sends every signer's certificate. The signer shows the keygen check to its user.      | `core::message::keygen::Keygen::Check`         |
| `KeyGen(Ack)`           | signer → app | The user confirmed the check on the signer.                                                   | `core::message::KeyGenAck`                     |
| `KeyGen(Finalize)`      | app → signer | The app tells the signer to save the key. The signer then saves its name and sends `SetName`. | `core::message::keygen::Keygen::Finalize`      |

### Nonces

| Message                     | Direction    | Purpose                                                     | Rust type                                              |
| --------------------------- | ------------ | ----------------------------------------------------------- | ------------------------------------------------------ |
| `Signing(OpenNonceStreams)` | app → signer | The app asks for nonces on these streams, ahead of signing. | `core::message::signing::OpenNonceStreams`             |
| `Signing(NonceResponse)`    | signer → app | The signer sends the nonces it made.                        | `core::message::signing::DeviceSigning::NonceResponse` |

### Signing

| Message                   | Direction    | Purpose                                                                               | Rust type                                               |
| ------------------------- | ------------ | ------------------------------------------------------------------------------------- | ------------------------------------------------------- |
| `Signing(RequestSign)`    | app → signer | The app asks the signer to sign a task. The signer shows the user what it is signing. | `core::message::RequestSign`                            |
| `Signing(SignatureShare)` | signer → app | The signer sends its signature shares after the user confirms, and maybe new nonces.  | `core::message::signing::DeviceSigning::SignatureShare` |

### Address verification

| Message                       | Direction    | Purpose                                                               | Rust type                                    |
| ----------------------------- | ------------ | --------------------------------------------------------------------- | -------------------------------------------- |
| `ScreenVerify(VerifyAddress)` | app → signer | The app asks the signer to show the address at this derivation index. | `core::message::screen_verify::ScreenVerify` |

### Backup display and check

| Message                        | Direction    | Purpose                                                                                         | Rust type                                              |
| ------------------------------ | ------------ | ----------------------------------------------------------------------------------------------- | ------------------------------------------------------ |
| `Restoration(DisplayBackup)`   | app → signer | The app asks the signer to show this share's backup after the user confirms on the signer.      | `core::message::CoordinatorRestoration::DisplayBackup` |
| `Misc(BackupRecorded)`         | signer → app | The user confirmed on the signer that they wrote down the backup.                               | `comms::CommsMisc::BackupRecorded`                     |
| `Restoration(CheckBackup)`     | app → signer | The app asks the signer to check this share's backup, which the user enters on the signer.      | `core::message::CoordinatorRestoration::CheckBackup`   |
| `Misc(BackupChecked)`          | signer → app | The user finished the check.                                                                    | `comms::CommsMisc::BackupChecked`                      |
| `Misc(DisplayBackupConfrimed)` | signer → app | Older firmware sends this message. It's deprecated, so a signer sends `BackupRecorded` instead. | `comms::CommsMisc::DisplayBackupConfrimed`             |

### Restoration

| Message                              | Direction    | Purpose                                                                                      | Rust type                                                    |
| ------------------------------------ | ------------ | -------------------------------------------------------------------------------------------- | ------------------------------------------------------------ |
| `Restoration(RequestHeldShares)`     | app → signer | The app asks which shares the signer holds.                                                  | `core::message::CoordinatorRestoration::RequestHeldShares`   |
| `Restoration(HeldShares2)`           | signer → app | The signer lists the shares it holds.                                                        | `core::message::HeldShare2`                                  |
| `Restoration(HeldShares)`            | signer → app | Older firmware sends the same list in this form.                                             | `core::message::HeldShare`                                   |
| `Restoration(EnterPhysicalBackup)`   | app → signer | The app asks the signer to have the user enter a backup.                                     | `core::message::CoordinatorRestoration::EnterPhysicalBackup` |
| `Restoration(PhysicalEntered)`       | signer → app | The signer sends the entered backup's share image.                                           | `core::message::EnteredPhysicalBackup`                       |
| `Restoration(SavePhysicalBackup2)`   | app → signer | The app tells the signer to keep the entered share for this key.                             | `core::message::CoordinatorRestoration::SavePhysicalBackup2` |
| `Restoration(SavePhysicalBackup)`    | app → signer | This is the same request in an older form. This app sends `SavePhysicalBackup2`.             | `core::message::CoordinatorRestoration::SavePhysicalBackup`  |
| `Restoration(PhysicalSaved)`         | signer → app | The share was kept.                                                                          | `core::message::DeviceRestoration::PhysicalSaved`            |
| `Restoration(Consolidate)`           | app → signer | The app tells the signer to turn the kept share into a share encrypted like one from keygen. | `core::message::ConsolidateBackup`                           |
| `Restoration(FinishedConsolidation)` | signer → app | The signer has finished consolidating.                                                       | `core::message::DeviceRestoration::FinishedConsolidation`    |

### Erase

| Message                | Direction    | Purpose                                                                           | Rust type                               |
| ---------------------- | ------------ | --------------------------------------------------------------------------------- | --------------------------------------- |
| `DataErase`            | app → signer | The app asks the signer to erase everything once the user confirms on the signer. | `comms::CoordinatorSendBody::DataErase` |
| `Misc(EraseConfirmed)` | signer → app | The user confirmed, and erasing has started. The signer then sends `Reset`.       | `comms::CommsMisc::EraseConfirmed`      |

After an erase a signer MUST start over with a new device id. Frostsnap firmware gets a new id
too. Erasing
wipes the seed its keypair comes from, and it makes a new one when it restarts. Nothing about the
erased signer, its name included, carries over to the new id.

### Diagnostics

| Message | Direction    | Purpose                                       | Rust type                      |
| ------- | ------------ | --------------------------------------------- | ------------------------------ |
| `Debug` | signer → app | The signer sends free text for the app's log. | `comms::DeviceSendBody::Debug` |

## 6. Confirmation

The app can't see a signer's screen, so it can't check what the signer shows. A signer MUST show
its user what it is about to do, and MUST act only after the user confirms the action on the
signer.

### Operations

- **Keygen.** It shows the keygen check, and sends `Ack` only after the user confirms it matches
  the app.
- **Signing.** It shows what it is signing, and sends its signature shares only after the user
  confirms.
- **Backup.** It shows its backup only after the user confirms on the signer, and reports it
  recorded or checked only after the user says so on the signer.
- **Erase.** It erases only after the user confirms on the signer.

A signer with no way to show its user these things can't meet this protocol.

## 7. Randomization

A signer chooses its own nonces, and the app can't check that they are honestly random. A
malicious or buggy signer could leak its key share through the nonces in its signatures, the
attack known as [Dark Skippy](https://darkskippy.com/). To close that channel, the coordinator
adds its own randomness to every signature:

- A coordinator MUST start every signing session as a randomized session: it adds a fresh random
  point to the aggregate binonce, and the matching scalar to the final signature. The Frostsnap
  app starts these sessions with `schnorr_fun`'s `Frost::randomized_coordinator_sign_session`
  (`frostsnap_core/src/coordinator.rs`, `SignSessionProgress::new`).
- The nonce in every published signature is then uniformly random, whatever nonces the signers
  chose. A signer can't steer it, so nothing about its share reaches the blockchain through the
  nonce.
- This matters more with signers from several manufacturers: a user shouldn't have to trust each
  manufacturer's nonce generation. Any app that coordinates signing with signers that speak this
  protocol MUST randomize every signing session.

The randomization doesn't cover two cases:

- The randomization assumes an honest coordinator. A coordinator that skips it, or a compromised
  computer running the app, can still receive a leak.
- A signer can still send data to the app directly: its nonce commitments, `Debug` text and other
  free-form fields. That only helps an attacker who also controls the app's computer, but a signer
  that leaks this way is still not one to trust.

## 8. Threat model

A *t*-of-*n* wallet stays safe while fewer than *t* of its signers misbehave. Signers from one manufacturer
don't misbehave independently: they share firmware, an update signing key and a supply chain. So
once a wallet can hold signers from several manufacturers, the number of signers that run one manufacturer's
firmware matters as well as the number that are bad.

- **Theft** needs *t* bad signers. Users should keep any one manufacturer's firmware on fewer than *t* of
  their signers.
- **Lockout** needs *n − t + 1* signers that refuse to sign.
- **A bad app** can't sign. It can show a false receive address, or ask the user to sign a payment
  they didn't mean. Section 6 is the defence: the user checks on the signer. An address checked on
  signers from two manufacturers can't be faked by one manufacturer's firmware working with the app.
- **A bad signer** can leak only its own share. Section 7 keeps that share off the blockchain. An
  app working with the bad signer gets that one share anyway, which is still fewer than *t*.
- **A signer must stay safe even with a bad app.** It never uses a nonce twice. It saves its nonce
  state before any signature share leaves, and never goes back to an earlier nonce (#694).
- **Shared code.** Signers built on the same libraries share their bugs. This protocol doesn't
  require any one implementation, and closer alignment with BIP 445 (section 9) would let signers
  share less code.

## 9. BIP 445 and ChillDKG

Frostsnap uses these, from `schnorr_fun` 0.13:

- **Keygen.** It uses `schnorr_fun::frost::chilldkg::certpedpop`, certified with VRF proofs
  (`certpedpop::vrf_cert::VrfCertScheme<Sha256>`, scheme id `cert-vrf-v0`,
  `frostsnap_core::message::keygen::VRF_CERT_SCHEME_ID`).
- **Signing.** It uses FROST from `schnorr_fun::frost`, which produces BIP 340 signatures.
- **Nonces.** They're made ahead of time in nonce streams (`frostsnap_core/src/nonce_stream.rs`,
  `frostsnap_core/src/device_nonces.rs`).

This document makes no claim of compatibility with BIP 445 (FROST signing) or the ChillDKG draft.
These questions are still open:

- [ ] Does `schnorr_fun`'s FROST signing compute nonce commitments, binding factors, the challenge
      and signature shares the way BIP 445 specifies them, with the same tagged hashes,
      encodings and even-y handling?
- [ ] Do Frostsnap's nonce streams, made ahead of signing and replenished with each signature,
      meet BIP 445's requirements for nonce generation?
- [ ] How do Frostsnap's tweaks and derivation (`frostsnap_core/src/tweak.rs`, `MasterAppkey`)
      relate to BIP 445's tweak handling?
- [ ] How does `certpedpop` relate to ChillDKG's SimplPedPop, EncPedPop and CertEq, given it
      certifies with VRF proofs?
- [ ] How does encrypting each share to the signer's `DeviceId` key compare with EncPedPop's share
      encryption?
- [ ] Do share indices and the encodings of shared keys and share images match?
- [ ] Does ChillDKG's recovery data correspond to anything Frostsnap keeps, and how does
      Frostsnap's backup format (`frost_backup`) relate to that recovery data?
