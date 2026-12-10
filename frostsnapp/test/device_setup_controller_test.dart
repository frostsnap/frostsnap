import 'dart:async';
import 'dart:typed_data';

import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_setup_step.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/firmware.dart';
import 'package:frostsnap/src/rust/lib.dart';

// The Rust library isn't loaded here, so any coordinator call the controller
// makes outside its DeviceSetupProtocol seam throws.

DeviceId deviceId(int seed) {
  final bytes = Uint8List(33);
  bytes[0] = seed;
  return DeviceId(field0: U8Array33(bytes));
}

ConnectedDevice device(int seed, {String? name}) => ConnectedDevice(
  name: name,
  firmware: FirmwareVersion(
    digest: Sha256Digest(field0: U8Array32(Uint8List(32))),
  ),
  id: deviceId(seed),
  recoveryMode: const RecoveryMode.off(),
  genuine: const GenuineStatus.unverified(firmwareSupportsCheck: true),
);

class FakeProtocol extends DeviceSetupProtocol {
  final deviceList = StreamController<DeviceListUpdate>();
  final sent = <String>[];

  @override
  Stream<DeviceListUpdate> get deviceListUpdates => deviceList.stream;

  @override
  FirmwareUpgradeEligibility firmwareUpgradeEligibility(
    ConnectedDevice device,
  ) => const FirmwareUpgradeEligibility.upToDate();

  /// Like the device, takes names of up to 14 characters.
  @override
  bool updateNamePreview(DeviceId id, String name) {
    if (name.length > 14) return false;
    sent.add('preview ${id.field0[0]} $name');
    return true;
  }

  @override
  void sendCancel(DeviceId id) => sent.add('cancel ${id.field0[0]}');
}

class _RejectingCoordinator implements Coordinator {
  @override
  void updateNamePreview({required DeviceId id, required String name}) =>
      throw AnyhowException('name too long');

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class Harness {
  Harness() {
    controller = DeviceSetupController(protocol: protocol);
  }

  final protocol = FakeProtocol();
  late final DeviceSetupController controller;
  List<ConnectedDevice> _devices = [];

  Future<void> plug(ConnectedDevice dev) async {
    _devices = [..._devices, dev];
    protocol.deviceList.add(
      DeviceListUpdate(
        changes: [
          DeviceListChange(
            kind: DeviceListChangeKind.added,
            index: _devices.length - 1,
            device: dev,
          ),
        ],
        state: _state(),
      ),
    );
    await pumpEventQueue();
  }

  Future<void> unplug(int seed) async {
    final index = _devices.indexWhere((d) => d.id == deviceId(seed));
    final dev = _devices[index];
    _devices = [..._devices]..removeAt(index);
    protocol.deviceList.add(
      DeviceListUpdate(
        changes: [
          DeviceListChange(
            kind: DeviceListChangeKind.removed,
            index: index,
            device: dev,
          ),
        ],
        state: _state(),
      ),
    );
    await pumpEventQueue();
  }

  DeviceListState _state() =>
      DeviceListState(devices: _devices, unlisted: const [], stateId: 0);
}

void main() {
  late Harness h;

  setUp(() => h = Harness());

  test('ready once every connected device is named', () async {
    await h.plug(device(1));
    await h.plug(device(2));
    expect(h.controller.ready, isFalse);

    h.controller.setDeviceName(deviceId(1), ' Cold ');
    expect(h.controller.ready, isFalse);
    h.controller.setDeviceName(deviceId(2), 'cold');
    expect(h.controller.duplicateNamedDeviceIds, {deviceId(1), deviceId(2)});
    expect(h.controller.ready, isFalse);
    h.controller.setDeviceName(deviceId(2), 'Warm');
    expect(h.controller.ready, isTrue);
    expect(h.protocol.sent, [
      'preview 1 Cold',
      'preview 2 cold',
      'preview 2 Warm',
    ]);
  });

  test('clearing a name cancels its preview', () async {
    await h.plug(device(1));
    h.controller.setDeviceName(deviceId(1), 'Cold');
    h.controller.setDeviceName(deviceId(1), '  ');

    expect(h.controller.names, isEmpty);
    expect(h.controller.ready, isFalse);
    expect(h.protocol.sent, ['preview 1 Cold', 'cancel 1']);
  });

  test('a replugged device gets its preview again', () async {
    await h.plug(device(1));
    await h.plug(device(2));
    h.controller.setDeviceName(deviceId(1), 'Cold');
    h.controller.setDeviceName(deviceId(2), 'Warm');

    await h.unplug(1);
    expect(h.controller.connectedIds, {deviceId(2)});
    expect(h.controller.names[deviceId(1)], 'Cold');
    expect(h.controller.ready, isTrue);

    h.protocol.sent.clear();
    await h.plug(device(1));
    expect(h.protocol.sent, ['preview 1 Cold']);
    expect(h.controller.ready, isTrue);
  });

  // Once the names are settled, whatever starts keygen sends them, and a
  // preview landing after keygen began would replace the keygen screen.
  test('a replugged device gets no preview once editing is over', () async {
    await h.plug(device(1));
    h.controller.setDeviceName(deviceId(1), 'Cold');
    await h.unplug(1);

    h.controller.editing = false;
    h.protocol.sent.clear();
    await h.plug(device(1));
    expect(h.protocol.sent, isEmpty);
    expect(h.controller.connectedIds, {deviceId(1)});
    expect(h.controller.names[deviceId(1)], 'Cold');
  });

  test('previewing names again shows each connected device its name', () async {
    await h.plug(device(1));
    await h.plug(device(2));
    await h.plug(device(3));
    h.controller.setDeviceName(deviceId(1), 'Cold');
    h.controller.setDeviceName(deviceId(2), 'Warm');
    await h.unplug(2);

    h.protocol.sent.clear();
    h.controller.previewNamesAgain();
    expect(h.protocol.sent, ['preview 1 Cold']);
  });

  // An IME can hand over a name past the limit while it's still composing it.
  test('a name the device can not take keeps the last one', () async {
    await h.plug(device(1));
    h.controller.setDeviceName(deviceId(1), 'Cold');
    h.controller.setDeviceName(deviceId(1), 'Coldcoldcoldcold');

    expect(h.controller.names[deviceId(1)], 'Cold');
    expect(h.protocol.sent, ['preview 1 Cold']);
  });

  test('a name edited once editing is over changes nothing', () async {
    await h.plug(device(1));
    h.controller.setDeviceName(deviceId(1), 'Cold');
    h.controller.editing = false;
    h.protocol.sent.clear();

    h.controller.setDeviceName(deviceId(1), 'Warm');
    h.controller.setDeviceName(deviceId(1), '');
    expect(h.controller.names[deviceId(1)], 'Cold');
    expect(h.protocol.sent, isEmpty);
  });

  // An IME can hand over a name past the limit, which the coordinator rejects
  // when it's previewed.
  test('the protocol reports a name the device can not take as not sent', () {
    coord = _RejectingCoordinator();
    final protocol = DeviceSetupProtocol();
    expect(
      protocol.updateNamePreview(deviceId(1), 'Coldcoldcoldcold'),
      isFalse,
    );
  });

  test('dispose cancels connected previews and stops listening', () async {
    await h.plug(device(1));
    await h.plug(device(2));
    h.controller.setDeviceName(deviceId(1), 'Cold');
    await h.unplug(2);
    h.protocol.sent.clear();

    h.controller.dispose();
    expect(h.protocol.sent, ['cancel 1']);
    expect(h.protocol.deviceList.hasListener, isFalse);
  });
}
