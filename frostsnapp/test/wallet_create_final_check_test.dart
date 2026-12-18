import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/firmware.dart';
import 'package:frostsnap/src/rust/api/keygen.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet_create.dart';

// After No at the final check, the devices still hold the keygen. Left on the
// coordinator's stack, a later unplug of one of them aborts it and sends
// every device a Cancel, whatever else they're doing.

ConnectedDevice _connectedDevice(int seed) => ConnectedDevice(
  firmware: FirmwareVersion(
    digest: Sha256Digest(field0: U8Array32(Uint8List(32))),
  ),
  id: DeviceId(field0: U8Array33(Uint8List(33)..[0] = seed)),
  recoveryMode: const RecoveryMode.off(),
  genuine: const GenuineStatus.unverified(firmwareSupportsCheck: false),
);

final _alpha = _connectedDevice(1);
final _bravo = _connectedDevice(2);
final _charlie = _connectedDevice(3);
final _keygenId = KeygenId(field0: U8Array16(Uint8List(16)..[0] = 7));

String _label(DeviceId id) => switch (id.field0[0]) {
  1 => 'alpha',
  2 => 'bravo',
  _ => 'charlie',
};

DeviceListUpdate _added(List<ConnectedDevice> before, ConnectedDevice device) =>
    DeviceListUpdate(
      changes: [
        DeviceListChange(
          kind: DeviceListChangeKind.added,
          index: before.length,
          device: device,
        ),
      ],
      state: DeviceListState(
        devices: [...before, device],
        unlisted: [],
        stateId: before.length + 1,
      ),
    );

// The app reads the device list once, through `GlobalStreams`, so every test
// shares it. Never closed, so the devices stay connected.
final _deviceEvents = StreamController<DeviceListUpdate>()
  ..add(_added([], _alpha))
  ..add(_added([_alpha], _bravo));

class _FakeApi implements RustLibApi {
  @override
  int crateApiNameKeyNameMaxLength() => 20;

  @override
  bool crateApiBitcoinBitcoinNetworkIsMainnet({required BitcoinNetwork that}) =>
      that == BitcoinNetwork.bitcoin;

  @override
  bool crateApiDeviceListConnectedDeviceNeedsFirmwareUpgrade({
    required ConnectedDevice that,
  }) => false;

  @override
  FirmwareUpgradeEligibility
  crateApiDeviceListConnectedDeviceFirmwareUpgradeEligibility({
    required ConnectedDevice that,
  }) => const FirmwareUpgradeEligibility.upToDate();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeNonceRequest implements NonceRequest {
  @override
  bool someNoncesRequested() => false;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Records, in order, what wallet create sends towards the devices.
class _FakeCoordinator implements Coordinator {
  final sent = <String>[];

  /// Whether a keygen is there to cancel, as it is until it finalizes.
  bool keygenLive = true;

  final keygenStates = StreamController<KeyGenState>();

  @override
  Stream<DeviceListUpdate> subDeviceEvents() => _deviceEvents.stream;

  @override
  DeviceListState deviceListState() =>
      DeviceListState(devices: [_alpha, _bravo], unlisted: [], stateId: 2);

  @override
  void updateNamePreview({required DeviceId id, required String name}) =>
      sent.add('preview ${_label(id)} $name');

  @override
  void sendCancel({required DeviceId id}) => sent.add('cancel ${_label(id)}');

  @override
  Future<void> cancelProtocol() async => sent.add('cancel all');

  @override
  NonceRequest createNonceRequest({required List<DeviceId> devices}) =>
      _FakeNonceRequest();

  @override
  Stream<KeyGenState> generateNewKey({
    required int threshold,
    required List<DeviceNameCommit> devices,
    required String keyName,
    required BitcoinNetwork network,
  }) {
    sent.add('keygen');
    return keygenStates.stream;
  }

  /// Holds `cancelKeygen` until released, like a cancel still on its way.
  Completer<void>? cancelGate;

  @override
  Future<bool> cancelKeygen({required KeygenId keygenId}) async {
    await (cancelGate?.future ?? Future<void>.value());
    if (!keygenLive || keygenId != _keygenId) {
      sent.add('nothing to cancel');
      return false;
    }
    keygenLive = false;
    sent.add('cancel keygen');
    return true;
  }

  @override
  Future<AccessStructureRef> finalizeKeygen({
    required KeygenId keygenId,
    required SymmetricKey encryptionKey,
    required List<DeviceNameCommit> deviceNames,
  }) async {
    // Saved the key, then failed on what comes after.
    keygenLive = false;
    throw StateError('backup run not saved');
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Every device has acked, so the page shows the final check next.
final _allAcked = KeyGenState(
  threshold: 2,
  devices: [_alpha.id, _bravo.id],
  gotShares: [_alpha.id, _bravo.id],
  allShares: true,
  sessionAcks: [_alpha.id, _bravo.id],
  allAcks: true,
  sessionHash: SessionHash(field0: U8Array32(Uint8List(32))),
  keygenId: _keygenId,
);

/// Lets dialogs open and close. The page keeps an animation running, so it
/// never settles by itself.
Future<void> _settle(WidgetTester tester) async {
  for (var i = 0; i < 20; i++) {
    await tester.pump(const Duration(milliseconds: 100));
  }
}

final _charlieRemoved = DeviceListUpdate(
  changes: [
    DeviceListChange(
      kind: DeviceListChangeKind.removed,
      index: 2,
      device: _charlie,
    ),
  ],
  state: DeviceListState(devices: [_alpha, _bravo], unlisted: [], stateId: 4),
);

void main() {
  late _FakeCoordinator fake;

  setUpAll(() => RustLib.initMock(api: _FakeApi()));

  setUp(() => coord = fake = _FakeCoordinator());

  /// Opens wallet create on the threshold step, with both devices named.
  Future<(WalletCreateController, BuildContext)> openOnThreshold(
    WidgetTester tester,
  ) async {
    tester.view.physicalSize = const Size(1280, 1000);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    late BuildContext context;
    await tester.pumpWidget(
      Builder(
        builder: (c) {
          context = c;
          return const SizedBox();
        },
      ),
    );
    final controller = WalletCreateController();
    await tester.pump();
    controller.nameController.text = 'Savings';
    controller.next(context);
    await tester.pump();
    controller.deviceSetup.setDeviceName(_alpha.id, 'Alpha');
    controller.deviceSetup.setDeviceName(_bravo.id, 'Bravo');
    controller.next(context);
    await tester.pump();
    expect(controller.step, WalletCreateStep.threshold);
    // Plugged in after the wallet's devices were chosen, so not part of it.
    _deviceEvents.add(_added([_alpha, _bravo], _charlie));
    addTearDown(() => _deviceEvents.add(_charlieRemoved));
    await tester.pump();
    return (controller, context);
  }

  /// Opens wallet create on the threshold step, with both devices named, and
  /// taps Generate keys.
  Future<WalletCreateController> generateKeys(WidgetTester tester) async {
    final (controller, _) = await openOnThreshold(tester);
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(body: WalletCreatePage(controller: controller)),
      ),
    );
    await _settle(tester);
    fake.sent.clear();
    await tester.tap(find.text('Generate keys'));
    await tester.pump();
    fake.keygenStates.add(_allAcked);
    await _settle(tester);
    expect(find.text('Final check'), findsOneWidget);
    return controller;
  }

  testWidgets('No at the final check cancels the keygen on its own devices', (
    tester,
  ) async {
    await generateKeys(tester);

    await tester.tap(find.text('No'));
    await _settle(tester);

    expect(find.text('Final check'), findsNothing);
    expect(fake.sent, [
      'keygen',
      'cancel keygen',
      'preview alpha Alpha',
      'preview bravo Bravo',
    ]);
  });

  testWidgets('a finalize that fails after saving the key leaves the devices '
      'alone', (tester) async {
    await generateKeys(tester);

    await tester.tap(find.text('Yes'));
    await _settle(tester);

    expect(find.text('Final check'), findsNothing);
    expect(fake.sent, ['keygen', 'nothing to cancel']);
  });

  // The keygen cancel runs on the worker pool. Add devices shows every device
  // its name again once the page's cancels land, and must not show them
  // before this one, whose Cancel would drop them.
  testWidgets('going back after No waits for the keygen cancel', (
    tester,
  ) async {
    final (controller, context) = await openOnThreshold(tester);
    addTearDown(controller.dispose);
    final cancel = fake.cancelGate = Completer();
    fake.sent.clear();

    final abandoning = controller.abandonKeygen(_allAcked);
    controller.back(context);
    await tester.pump();
    expect(controller.step, WalletCreateStep.devices);
    expect(fake.sent, isEmpty);

    cancel.complete();
    await abandoning;
    await tester.pump();
    expect(fake.sent, [
      'cancel keygen',
      'preview alpha Alpha',
      'preview bravo Bravo',
    ]);
  });

  // A preview that lands after the page closed would replace whatever the
  // device shows next.
  testWidgets('closing the page after No sends no names', (tester) async {
    final controller = await generateKeys(tester);
    final cancel = fake.cancelGate = Completer();

    await tester.tap(find.text('No'));
    await tester.pump();
    controller.close();
    cancel.complete();
    await _settle(tester);
    expect(fake.sent, ['keygen', 'cancel keygen']);
  });
}
