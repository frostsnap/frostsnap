# Frostsnap Signer Protocol, v1

This is how a FROST signer talks to the Frostsnap app over USB. Frostsnap devices speak it, and
any other maker's signer can speak it too, so one wallet can hold shares on signers from
different makers.

The Rust types it names are the authority. Where this document gives bytes, a test pins them:
`frostsnap_comms/src/signer_protocol.rs` for the frames, and
`frostsnap_coordinator/tests/third_party_signer.rs` for how the app treats a signer. If the two
ever disagree, the code is right and this document has a bug.

The key words MUST, MUST NOT, SHOULD and MAY are used as in RFC 2119.

## 1. Transport

### Finding a signer

A signer is a USB CDC-ACM serial device. The app opens a serial port when either of these holds:

- its USB vendor and product ids are Frostsnap's, `303a:1001` (decimal 12346 and 4097), or
- its USB product string is exactly `FROST Signer`
  (`frostsnap_comms::signer_protocol::SIGNER_USB_PRODUCT`).

The app compares the string exactly as the platform reports it: case-sensitive, nothing trimmed,
and a prefix doesn't count. `FROST signer`, `FROST Signer ` and `My FROST Signer` are not opened
(but see Linux below). A port with neither is never opened.

A signer from another maker SHOULD keep its maker's own USB ids and MUST set the product string.

Platform notes:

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
- **Windows: known limitation.** The serial port library the app uses (`serialport` 4.9) reports
  the port's Windows friendly name, such as `USB Serial Device (COM3)`, in place of the USB
  product string. On Windows the app finds signers only by Frostsnap's USB ids.

### Line settings

The app opens the port at 19200 baud (`frostsnap_comms::BAUDRATE`). Over USB CDC the rate isn't
enforced, so a signer MAY ignore it.

### Framing

Both directions carry a stream of frames with no separators. Each frame is one
`frostsnap_comms::ReceiveSerial<D>` encoded with `frostsnap_comms::BINCODE_CONFIG`: bincode 2's
standard configuration, which is little-endian with variable-length integers, and a limit of
32 KiB (`1 << 15`) per frame on decoding. bincode values delimit themselves.

`D` names the receiver: the app reads `ReceiveSerial<Downstream>` and writes
`ReceiveSerial<Upstream>`. The first byte of a frame is its kind:

| Byte   | Frame        | Meaning                                                   |
| ------ | ------------ | --------------------------------------------------------- |
| `0x00` | `MagicBytes` | Seven magic bytes follow. Starts the handshake.            |
| `0x01` | `Message`    | A message follows (section 2).                             |
| `0x02` | `Conch`      | Flow control. Unused in v1.                                |
| `0x03` | `Reset`      | The sender is about to restart. Nothing follows.           |

Kinds `0x04` to `0x0c` are reserved (`Unused8` to `Unused0`), and a receiver ignores them. Any
other kind is a decode error. The app drops the port and starts over. Frostsnap firmware treats
one from the app as fatal: it shows a panic screen and stops until it is power cycled. One from a
device behind it ends only that link: it reports `DisconnectDownstream` and carries on.

### Magic bytes

| From          | Frame                     | Constant                     |
| ------------- | ------------------------- | ---------------------------- |
| App → signer  | `00 ff 5d a3 85 d4 ee 5a` | `MAGICBYTES_RECV_UPSTREAM`   |
| Signer → app  | `00 ff e4 31 b8 02 8b 08` | `MAGICBYTES_RECV_DOWNSTREAM` |

The last magic byte carries a version signal, added to the constant's last byte: 0 from the app,
2 from the signer (`0x06 + 2 = 0x08`). The app turns on conch flow control only when the signal is
1. A signer MUST send the bytes above exactly, like Frostsnap firmware. That leaves the conch
off.

The app writes its magic bytes every 100 ms (`MAGIC_BYTES_PERIOD`) until it reads the signer's.

### Reset

`0x03` on its own is the reset signal. Frostsnap firmware sends it just before it restarts, after
an erase or a firmware upgrade. The app treats it as the port going away and starts again with
magic bytes. A signer SHOULD send it before it restarts.

### The daisy chain

Frostsnap devices have a second, downstream port. It is a UART link between devices, not USB.
Each device forwards frames from the devices behind it to the app and from the app to them, so
several devices can share one port. Messages say which
device they are from and which devices they are for (section 2).

A v1 third-party signer has no downstream port and need not forward anything. A USB signer can't
sit behind a Frostsnap device unless it also speaks that UART link. If one speaks it, the Frostsnap
device forwards its messages the same way it forwards any other device's. But the app won't upgrade Frostsnap
firmware until it is unplugged, because the image would be forwarded to it, and Frostsnap
firmware waits for every device behind it to take each chunk. That holds for any signer that has
announced behind a Frostsnap device, including one the app refused. The app keeps a record of the
signers each port has carried, at most 16 per port. An announcement on another port never
changes it, and a full record still counts. The record is cleared when the port goes, or when a
Frostsnap device on it reports its downstream gone, which happens when the signer is
unplugged from it. That clears the whole record for the port: v1 third-party signers have no downstream port,
so every signer on it was behind the device that reported. The app checks the record when the
upgrade starts, while the user confirms, and again just before it sends the image, and says:
"Unplug {name} before upgrading: it is chained behind a Frostsnap device."

**Known limitation.** A signer chained on in the last moments before the image is sent may not
have been read yet, and so isn't seen. The worst case is that the Frostsnap device in front of it
stalls its upgrade until it is replugged, as it can already with any downstream device that
misbehaves. v1 third-party signers attach directly by USB, so they don't sit in a chain.

## 2. Messages

### Signer to app

A `Message` frame from a signer is a `frostsnap_comms::DeviceSendMessage<WireDeviceSendBody>`:

- `from`: the signer's `frostsnap_core::DeviceId`, the 33-byte compressed secp256k1 public key of
  its long-term keypair. Keygen encrypts the signer's share to this key, and the signer certifies
  keygen with it, so a signer MUST keep it while it holds shares.
- `body`: a `frostsnap_comms::WireDeviceSendBody`. A signer MUST send every body as `EncapsV0`
  (`0x07`), which holds a varint length and then one bincode-encoded
  `frostsnap_comms::DeviceSendBody`. The other variants exist for older Frostsnap firmware.

The app believes `from` only on the port that id announced on. It drops every message except
`AnnounceSigner`, `Announce` and `Debug` from an id that hasn't announced on the port it arrived
on.

### App to signer

A `Message` frame from the app is a
`frostsnap_comms::CoordinatorSendMessage<WireCoordinatorSendBody>`:

- `target_destinations`: `0x00` for every device, or `0x01`, a varint count and that many 33-byte
  device ids. A signer acts on a message for every device or for its own id, and ignores the rest.
- `message_body`: a `frostsnap_comms::WireCoordinatorSendBody`:

  | Byte   | Variant       | Meaning                                                       |
  | ------ | ------------- | ------------------------------------------------------------- |
  | `0x02` | `AnnounceAck` | The app has registered the signer.                             |
  | `0x03` | `Cancel`      | Stop what you're doing (section 5).                            |
  | `0x04` | `Upgrade`     | Frostsnap firmware only (section 4).                           |
  | `0x05` | `EncapsV0`    | A varint length, then one `frostsnap_comms::CoordinatorSendBody`. |

  `0x00` and `0x01` are never sent. A signer MUST ignore an `EncapsV0` body it can't decode.

For example, cancel to every device is `01 00 03`, and a name preview of "Bob" for the device with
id `id` is `01 01 01 <id> 05 06 01 00 03 42 6f 62`.

## 3. Handshake

1. The app writes its magic bytes every 100 ms.
2. When the signer reads them, it writes its own magic bytes once.
3. The signer sends `DeviceSendBody::AnnounceSigner(SignerAnnouncement)`.
4. The signer MUST wait for `AnnounceAck` before it sends anything else.
5. Once acked, the signer sends `SetName { name }` if it has a name, or `NeedName` if it hasn't.

### The announcement

`frostsnap_comms::signer_protocol::SignerAnnouncement` has four fields:

| Field              | Type                    | Meaning                                       |
| ------------------ | ----------------------- | --------------------------------------------- |
| `protocol`         | `SignerProtocolVersion` | The protocol version it speaks (a `u16`).     |
| `maker`            | `String`                | Who made it, shown to the user.               |
| `model`            | `String`                | Which signer it is, shown to the user.        |
| `software_version` | `String`                | Its software version, shown to the user.      |

Each string MUST be 1 to 32 bytes (`ANNOUNCE_FIELD_MAX`) of printable ASCII, `0x20` to `0x7e`,
and MUST NOT start or end with a space. The app neither acks nor registers an announcement that
breaks these rules, or that names a protocol version the app doesn't support (section 4). It logs
it, ignores any name the signer sends, and the signer stays out.

An announcement starts a new connection, even under an id the app knows. If the app refuses an
announcement from an id registered on the port it arrived on, that registration ends as if the
device had gone, and whatever the app had queued for it is dropped. A registration on another
port is left alone: anything can claim an id.

The announcement of protocol v1, maker "Acme", model "S1" and software version "0.1.0" is this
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

### The ack

The app acks with `01 01 01 <id> 02`: a message for the signer's id alone, with body
`AnnounceAck`.

A signer MUST wait for it. An older app can't decode `AnnounceSigner`, so it ignores it and never
acks. If the signer sent `NeedName` anyway, that app would get a name request for a device it
never registered, and `append` in `frostsnapp/rust/src/device_list.rs` panics on
`expect("invariant")` there. With the wait, an older app just never acks, and the signer stays
out. Frostsnap firmware waits the same way: it queues its name message right after its announce,
but sends nothing more until the ack (`dequeue_message` in `device/src/lib.rs`).

If no `AnnounceAck` arrives within 5 seconds of the app's magic bytes, the signer MUST tell its
user: "This Frostsnap app doesn't support other signers yet. Update the app." That covers both an
app too old for any signer and one too old for the signer's protocol version.

### Naming

`NeedName` is `07 01 05`. `SetName` with the name "Bob" is `07 05 03 03 42 6f 62`. A name is a
`frostsnap_comms::DeviceName`. A third-party signer's name MUST follow the announcement's rule,
with 14 bytes as the limit: printable ASCII only, and no space at either end
(`validate_signer_name`). The app ignores a name that breaks it, and doesn't register the signer
under it. Names the app gives meet it already: its name field takes only letters, digits,
spaces, `_`, `-` and apostrophes, and trims the ends.

The app lists a signer once it asks for a name or gives one. It registers a signer only once it
has accepted the name the signer gave on this connection, and under exactly that name: a name
the app kept from an earlier connection isn't used, and `NeedName` clears it. A registered
signer is ready to sign.

A signer sends `NeedName` only at the start of a connection, right after the ack. Once it has
given a name, the app ignores `NeedName` from it until the next connection.

While the user names a signer, the app sends `Naming(NameCommand::Preview(name))` for it to show.
A signer MUST keep the latest preview as its pending name, and drop it on `Cancel` and whenever
the handshake starts over. Like Frostsnap firmware, the signer saves the name and
sends `SetName` when one of these finishes with a name pending:

- `KeyGen(Finalize)`, which Frostsnap firmware refuses to finish without a pending name.
- `Restoration(SavePhysicalBackup2)` or `Restoration(SavePhysicalBackup)`, which it refuses the same way.
- `Restoration(Consolidate)`, if a name is pending.

### Starting over

The app's magic bytes mean different things at different points:

- **Before the signer replies,** they start the handshake (step 2).
- **Between its reply and the ack,** a few more can arrive: the app writes them every 100 ms until
  it reads the reply, so some cross it in flight. A signer MUST NOT treat those as a restart. If
  they keep arriving, the app didn't see the reply, and the signer MUST start over at step 2.
  Frostsnap firmware does that once more than 9 of its reads have ended with the app's magic
  bytes (`MAGIC_BYTES_RESET_THRESHOLD` in `device/src/esp32_run.rs`), about a second at the app's
  100 ms period.
- **After the ack,** they mean the app has started over, for example after reopening the port.
  The signer MUST drop whatever is in progress, its pending name included, and start over at
  step 2.

A signer MUST NOT send magic bytes except in reply to the app's. The app drops a port that sends
them after the handshake, and starts over.

## 4. Versioning

A protocol version is a `frostsnap_comms::signer_protocol::SignerProtocolVersion`, shown as
`v{n}`. This app supports `SUPPORTED_SIGNER_PROTOCOLS`, which is v1 only.

### What v1 promises

v1 is the message set of Frostsnap firmware 0.4, without the parts only Frostsnap firmware has:
firmware upgrade, the genuine check and factory attestation. It covers the framing, the handshake
and the catalog in section 5. Its features (`SignerProtocolVersion::features`) are:

| Feature                 | v1    |
| ----------------------- | ----- |
| `check_backup`          | true  |
| `genuine_check`         | false |
| `upgrade_digest_no_sig` | false |

The app treats a signer that announces a supported version like this:

- It is up to date (`FirmwareUpgradeEligibility::NotApplicable`), so it can join wallets and sign
  once named.
- It is never offered firmware and never blocks another device's upgrade, except when chained
  behind a Frostsnap device (section 1).
- It is never sent a genuine-check challenge and is never shown as genuine. Its badge reads
  "Unverified".
- Its maker and model are shown with its name.

An app never acks a signer that announces a version it doesn't support. It logs the announcement
and leaves the signer out, like an older app, so the signer never becomes ready and is never
sent a request it might misread. The signer's 5-second rule (section 3) tells its user to update
the app.

### What counts as breaking

A change is breaking if a signer and an app that both claim the same version could misread each
other. These need a new version number:

- Changing, removing or reordering a variant or field of any type in section 5, or of the frame
  and message types in sections 1 and 2.
- Changing the framing, the magic bytes, `BINCODE_CONFIG` or the handshake.
- Changing what a message asks of a signer, or requiring a reply that was optional.

Appending an enum variant is not breaking if the app never sends it to a signer that announced an
older version, or if such a signer can safely ignore it.

### Frostsnap firmware

Frostsnap firmware doesn't announce a protocol version. It still announces
`Announce { firmware_digest }`, and the app looks the digest up in its list of releases to find
the version and features, as before (`frostsnap_comms/src/firmware_version.rs`). Protocol versions
number the signer protocol from here on. They don't renumber Frostsnap's releases.

A third-party signer MUST NOT send `Announce`. The app ignores `Announce` on a port it opened
only for its product string, so such a port can't be taken for Frostsnap hardware. If the id
was registered on that same port, the registration ends, as for a refused announcement.

**Known limitation.** Announcements aren't authenticated. A signer using Frostsnap's own USB ids
could send `Announce` with a Frostsnap digest and be taken for Frostsnap firmware. The genuine
check is what tells real Frostsnap hardware apart: such a signer would fail it and stay
"Unverified".

### Messages only for Frostsnap firmware

The app never addresses one of these to a third-party signer's id, and never sends one on a port
where third-party signers are the only devices. A signer chained behind a Frostsnap device can
still receive one: the Frostsnap device forwards what it receives with the destinations it came
with, less its own id, so a message for every device, or for devices further down the chain,
reaches the signer as it was. A signer MUST ignore any of these it receives, even one for every
device. They are:

- **Firmware upgrade.** `CoordinatorSendBody::Upgrade` (`PrepareUpgrade`, `PrepareUpgrade2`,
  `EnterUpgradeMode`) and the firmware image that follows.
- **The genuine check, including factory attestation.** `CoordinatorSendBody::GenuineCheck`
  (`RequestFactoryAttestation`, `RequestIdentityAttestation`) and `_LegacyChallenge`.

A v1 signer MUST NOT send their replies: `GenuineCheck`, `Misc(AckUpgradeMode)`,
`_LegacyAckUpgradeMode` and `_LegacySignedChallenge`. It has no downstream port, so it doesn't
send `DisconnectDownstream` either.

## 5. Message catalog

"App" is the coordinator, "signer" the device. Core messages travel inside `Core`:
`CoordinatorSendBody::Core(frostsnap_core::message::CoordinatorToDeviceMessage)` from the app, and
`DeviceSendBody::Core(frostsnap_core::message::DeviceToCoordinatorMessage)` from the signer.
`frostsnap_core::device::FrostSigner` implements the signer's side of every core message.

Paths below are relative to those crates: `comms::` is `frostsnap_comms` and `core::` is
`frostsnap_core`.

### Handshake and naming

| Message                         | Direction    | Purpose                                         | Rust type                                       |
| ------------------------------- | ------------ | ----------------------------------------------- | ----------------------------------------------- |
| `AnnounceSigner`                | signer → app | Says what the signer is (section 3).            | `comms::signer_protocol::SignerAnnouncement`    |
| `AnnounceAck`                   | app → signer | The app has registered the signer.              | `comms::CoordinatorSendBody::AnnounceAck`       |
| `NeedName`                      | signer → app | The signer has no name yet.                     | `comms::DeviceSendBody::NeedName`               |
| `SetName`                       | signer → app | The signer's name, after it saves one.          | `comms::DeviceSendBody::SetName`                |
| `Naming(Preview)`               | app → signer | The name the user is typing, to show.           | `comms::NameCommand::Preview`                   |

### Cancel

| Message  | Direction    | Purpose                                                                 | Rust type                            |
| -------- | ------------ | ----------------------------------------------------------------------- | ------------------------------------ |
| `Cancel` | app → signer | Dismiss whatever is in progress or on screen, and the pending name.     | `comms::CoordinatorSendBody::Cancel` |

The app sends `Cancel` at these times, and only these:

- **To every device,** when it cancels the request it has running: keygen, signing, nonce
  generation, address verification, or showing, checking or entering a backup. That happens when
  the user cancels or closes that screen, and when a restoration's dialog closes. If no request
  is running at that moment, for example because waiting for the device has already finished,
  nothing is sent.
- **To particular signers by id,** during wallet creation when the user clears a signer's name
  or leaves wallet creation, when the user closes a restoration while it is naming the signer,
  and when the user cancels an erase before confirming it on the signer.
- **Not at all** when the user goes back within a restoration: from naming the signer, from
  entering a backup, or to choosing a device. A name preview, or a request to enter a backup, can
  then stay pending on the signer.

A signer MUST dismiss whatever it has in progress or on screen when `Cancel` comes, and drop its
pending name. Because `Cancel` doesn't always come, a signer MUST also replace its pending name
with each new preview, and save a pending name only when one of the operations in section 3
finishes.

### Keygen

| Message                | Direction    | Purpose                                                                      | Rust type                                    |
| ---------------------- | ------------ | ---------------------------------------------------------------------------- | -------------------------------------------- |
| `KeyGen(Begin)`        | app → signer | Start keygen: the signers, threshold, key name and purpose.                  | `core::message::keygen::Begin`               |
| `KeyGen(Response)`     | signer → app | The signer's keygen input.                                                   | `core::message::KeyGenResponse`              |
| `KeyGen(CertifyPlease)`| app → signer | The aggregated input, for the signer to check and certify.                   | `core::message::keygen::Keygen::CertifyPlease` |
| `KeyGen(Certify)`      | signer → app | The signer's VRF certificate over the aggregated input.                      | `core::message::keygen::DeviceKeygen::Certify` |
| `KeyGen(Check)`        | app → signer | Every signer's certificate. The signer shows the keygen check to its user.   | `core::message::keygen::Keygen::Check`       |
| `KeyGen(Ack)`          | signer → app | The user confirmed the check on the signer.                                  | `core::message::KeyGenAck`                   |
| `KeyGen(Finalize)`     | app → signer | Save the key. The signer then saves its name and sends `SetName`.            | `core::message::keygen::Keygen::Finalize`    |

### Nonces

| Message                     | Direction    | Purpose                                                   | Rust type                                       |
| --------------------------- | ------------ | --------------------------------------------------------- | ----------------------------------------------- |
| `Signing(OpenNonceStreams)` | app → signer | Make nonces ahead of signing, on these streams.           | `core::message::signing::OpenNonceStreams`      |
| `Signing(NonceResponse)`    | signer → app | The nonces made.                                          | `core::message::signing::DeviceSigning::NonceResponse` |

### Signing

| Message                   | Direction    | Purpose                                                                      | Rust type                                              |
| ------------------------- | ------------ | ---------------------------------------------------------------------------- | ------------------------------------------------------ |
| `Signing(RequestSign)`    | app → signer | Sign a task. The signer shows the user what it is signing.                   | `core::message::RequestSign`                           |
| `Signing(SignatureShare)` | signer → app | The signer's signature shares, after the user confirmed, and maybe new nonces. | `core::message::signing::DeviceSigning::SignatureShare` |

### Address verification

| Message                       | Direction    | Purpose                                         | Rust type                                           |
| ----------------------------- | ------------ | ----------------------------------------------- | --------------------------------------------------- |
| `ScreenVerify(VerifyAddress)` | app → signer | Show the address at this derivation index.      | `core::message::screen_verify::ScreenVerify`        |

### Backup display and check

| Message                         | Direction    | Purpose                                                                  | Rust type                                         |
| ------------------------------- | ------------ | ------------------------------------------------------------------------ | ------------------------------------------------- |
| `Restoration(DisplayBackup)`    | app → signer | Show this share's backup, after the user confirms on the signer.         | `core::message::CoordinatorRestoration::DisplayBackup` |
| `Misc(BackupRecorded)`          | signer → app | The user confirmed on the signer that they wrote the backup down.        | `comms::CommsMisc::BackupRecorded`                |
| `Restoration(CheckBackup)`      | app → signer | Have the user enter this share's backup on the signer to check it.       | `core::message::CoordinatorRestoration::CheckBackup` |
| `Misc(BackupChecked)`           | signer → app | The user finished the check.                                             | `comms::CommsMisc::BackupChecked`                 |
| `Misc(DisplayBackupConfrimed)`  | signer → app | Deprecated: older firmware. Send `BackupRecorded` instead.               | `comms::CommsMisc::DisplayBackupConfrimed`        |

### Restoration

| Message                             | Direction    | Purpose                                                              | Rust type                                                  |
| ----------------------------------- | ------------ | -------------------------------------------------------------------- | ---------------------------------------------------------- |
| `Restoration(RequestHeldShares)`    | app → signer | Which shares do you hold?                                            | `core::message::CoordinatorRestoration::RequestHeldShares` |
| `Restoration(HeldShares2)`          | signer → app | The shares the signer holds.                                         | `core::message::HeldShare2`                                |
| `Restoration(HeldShares)`           | signer → app | The same, from older firmware.                                       | `core::message::HeldShare`                                 |
| `Restoration(EnterPhysicalBackup)`  | app → signer | Have the user enter a backup on the signer.                          | `core::message::CoordinatorRestoration::EnterPhysicalBackup` |
| `Restoration(PhysicalEntered)`      | signer → app | The entered backup's share image.                                    | `core::message::EnteredPhysicalBackup`                     |
| `Restoration(SavePhysicalBackup2)`  | app → signer | Keep the entered share, for this key.                                | `core::message::CoordinatorRestoration::SavePhysicalBackup2` |
| `Restoration(SavePhysicalBackup)`   | app → signer | The same in an older form. This app sends `SavePhysicalBackup2`.     | `core::message::CoordinatorRestoration::SavePhysicalBackup` |
| `Restoration(PhysicalSaved)`        | signer → app | The share was kept.                                                  | `core::message::DeviceRestoration::PhysicalSaved`          |
| `Restoration(Consolidate)`          | app → signer | Turn the kept share into a share encrypted like one from keygen.     | `core::message::ConsolidateBackup`                         |
| `Restoration(FinishedConsolidation)`| signer → app | Done.                                                                | `core::message::DeviceRestoration::FinishedConsolidation`  |

### Erase

| Message               | Direction    | Purpose                                                                     | Rust type                               |
| --------------------- | ------------ | --------------------------------------------------------------------------- | --------------------------------------- |
| `DataErase`           | app → signer | Erase everything, once the user confirms on the signer.                     | `comms::CoordinatorSendBody::DataErase` |
| `Misc(EraseConfirmed)`| signer → app | The user confirmed, and erasing has started. The signer then sends `Reset`. | `comms::CommsMisc::EraseConfirmed`      |

After an erase a signer MUST start over with a new device id, like Frostsnap firmware. Erasing
wipes the seed its keypair comes from, and it makes a new one when it restarts. Nothing about the
erased signer, its name included, carries over to the new id.

### Diagnostics

| Message | Direction    | Purpose                            | Rust type                       |
| ------- | ------------ | ---------------------------------- | ------------------------------- |
| `Debug` | signer → app | Free text for the app's log.       | `comms::DeviceSendBody::Debug`  |

## 6. The signer's duty to the user

The app can't see a signer's screen, so it can't check what the signer shows. A signer MUST show
its user what it is about to do, and MUST act only after the user confirms on the signer itself.
In particular:

- **Keygen.** It shows the keygen check, and sends `Ack` only after the user confirms it matches
  the app.
- **Signing.** It shows what it is signing, and sends its signature shares only after the user
  confirms.
- **Backup.** It shows its backup only after the user confirms on the signer, and reports it
  recorded or checked only after the user says so on the signer.
- **Erase.** It erases only after the user confirms on the signer.

A signer with no way to show its user these things can't meet this protocol.

## 7. The coordinator's duty: randomize every signing session

A signer chooses its own nonces, and the app can't check that they are honestly random. A
malicious or buggy signer could leak its key share through the nonces in its signatures, the
attack known as [Dark Skippy](https://darkskippy.com/). To close that channel, the coordinator
adds its own randomness to every signature:

- A coordinator MUST start every signing session as a randomized session: it adds a fresh random
  point to the aggregate binonce, and the matching scalar to the final signature. The Frostsnap
  app does this with `schnorr_fun`'s `Frost::randomized_coordinator_sign_session`
  (`frostsnap_core/src/coordinator.rs`, `SignSessionProgress::new`).
- The nonce in every published signature is then uniformly random, whatever nonces the signers
  chose. A signer can't steer it, so nothing about its share reaches the blockchain this way.
- This matters more with signers from several makers: a user shouldn't have to trust each
  maker's nonce generation. Any app that coordinates signing with signers that speak this
  protocol MUST do the same.

What this doesn't cover:

- The randomization assumes an honest coordinator. A coordinator that skips it, or a compromised
  computer running the app, can still receive a leak.
- A signer can still send data to the app directly: its nonce commitments, `Debug` text and other
  free-form fields. That only helps an attacker who also controls the app's computer, but a signer
  that leaks this way is still not one to trust.

## 8. Threat model

A *t*-of-*n* wallet stays safe while fewer than *t* of its signers misbehave. Signers from one maker
don't misbehave independently: they share firmware, an update signing key and a supply chain. So
once a wallet can hold signers from several makers, what matters is not only how many signers are
bad, but how many run one maker's firmware.

- **Theft** needs *t* bad signers. Users should keep any one maker's firmware on fewer than *t* of
  their signers.
- **Lockout** needs *n − t + 1* signers that refuse to sign.
- **A bad app** can't sign. It can show a false receive address, or ask the user to sign a payment
  they didn't mean. Section 6 is the defence: the user checks on the signer. An address checked on
  signers from two makers can't be faked by one maker's firmware working with the app.
- **A bad signer** can leak only its own share. Section 7 keeps that share off the blockchain. An
  app working with the bad signer gets that one share anyway, which is still fewer than *t*.
- **A signer must stay safe even with a bad app.** It never uses a nonce twice. It saves its nonce
  state before any signature share leaves, and never goes back to an earlier nonce (#694).
- **Shared code.** Signers built on the same libraries share their bugs. This protocol doesn't
  require any one implementation, and closer alignment with BIP 445 (section 9) would let signers
  share less.

## 9. Relation to BIP 445 and the ChillDKG draft

What Frostsnap uses, from `schnorr_fun` 0.13:

- **Keygen.** `schnorr_fun::frost::chilldkg::certpedpop`, certified with VRF proofs
  (`certpedpop::vrf_cert::VrfCertScheme<Sha256>`, scheme id `cert-vrf-v0`,
  `frostsnap_core::message::keygen::VRF_CERT_SCHEME_ID`).
- **Signing.** FROST from `schnorr_fun::frost`, producing BIP 340 signatures.
- **Nonces.** Made ahead of time in nonce streams (`frostsnap_core/src/nonce_stream.rs`,
  `frostsnap_core/src/device_nonces.rs`).

This document makes no claim of compatibility with BIP 445 (FROST signing) or the ChillDKG draft.
To be checked:

- [ ] Does `schnorr_fun`'s FROST signing compute nonce commitments, binding factors, the challenge
      and signature shares like BIP 445, with the same tagged hashes, encodings and even-y
      handling?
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
      Frostsnap's backup format (`frost_backup`) relate to it?
