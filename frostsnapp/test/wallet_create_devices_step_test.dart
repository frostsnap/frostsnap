import 'dart:async';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_setup_step.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/firmware.dart';
import 'package:frostsnap/src/rust/lib.dart';

import 'support/rust_lib.dart';

DeviceId _id(int seed) =>
    DeviceId(field0: U8Array33(Uint8List(33)..[0] = seed));

FirmwareVersion _firmware(int byte) => FirmwareVersion(
  digest: Sha256Digest(
    field0: U8Array32(Uint8List(32)..fillRange(0, 32, byte)),
  ),
);

/// The firmware this app carries. No release has its digest, nor the device firmware below, so
/// the app reads as a dev build that can upgrade a device on other dev firmware.
final _latest = _firmware(0xcd);

ConnectedDevice _signer(int seed) => ConnectedDevice(
  thirdParty: const SignerAnnouncement(
    protocol: SignerProtocolVersion(field0: 1),
    maker: 'Acme',
    model: 'S1',
    softwareVersion: '0.1.0',
  ),
  latestFirmware: _latest,
  id: _id(seed),
  recoveryMode: const RecoveryMode.off(),
  genuine: const GenuineStatus.unverified(firmwareSupportsCheck: false),
);

ConnectedDevice _frostsnap(int seed, FirmwareVersion firmware) =>
    ConnectedDevice(
      firmware: firmware,
      latestFirmware: _latest,
      id: _id(seed),
      recoveryMode: const RecoveryMode.off(),
      genuine: const GenuineStatus.unverified(firmwareSupportsCheck: true),
    );

/// Plugs in [devices], with no coordinator behind them. Each device's upgrade eligibility still
/// comes from the Rust library, which is what tells a third-party signer apart.
class _Plugged extends DeviceSetupProtocol {
  _Plugged(List<ConnectedDevice> devices) {
    _updates.add(
      DeviceListUpdate(
        changes: [
          for (final (index, device) in devices.indexed)
            DeviceListChange(
              kind: DeviceListChangeKind.added,
              index: index,
              device: device,
            ),
        ],
        state: DeviceListState(devices: devices, unlisted: [], stateId: 1),
      ),
    );
  }

  final _updates = StreamController<DeviceListUpdate>();

  @override
  Stream<DeviceListUpdate> get deviceListUpdates => _updates.stream;

  @override
  Future<void> updateNamePreview(DeviceId id, String name) async {}

  @override
  Future<void> sendCancel(DeviceId id) async {}
}

/// Whether Add devices lets the user continue with [devices] named as in [names].
Future<bool> devicesStepComplete(
  List<ConnectedDevice> devices,
  Map<DeviceId, String> names,
) async {
  final controller = DeviceSetupController(protocol: _Plugged(devices));
  await pumpEventQueue();
  for (final MapEntry(key: id, value: name) in names.entries) {
    await controller.setDeviceName(id, name);
  }
  final ready = controller.ready;
  controller.dispose();
  return ready;
}

void main() {
  setUpAll(initRustLibForTests);

  group('the devices step', () {
    test('lets a named third-party signer through', () async {
      expect(await devicesStepComplete([_signer(1)], {_id(1): 'Bob'}), isTrue);
      expect(
        await devicesStepComplete(
          [_signer(1), _frostsnap(2, _latest)],
          {_id(1): 'Bob', _id(2): 'Alice'},
        ),
        isTrue,
      );
    });

    test('still wants a name for it', () async {
      expect(await devicesStepComplete([_signer(1)], {}), isFalse);
    });

    test('still stops a Frostsnap device that needs an upgrade', () async {
      expect(
        await devicesStepComplete(
          [_signer(1), _frostsnap(2, _firmware(0xab))],
          {_id(1): 'Bob', _id(2): 'Alice'},
        ),
        isFalse,
      );
    });
  });
}
