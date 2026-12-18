import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/restoration/device_discovery.dart';
import 'package:frostsnap/restoration/recovery_flow.dart';
import 'package:frostsnap/restoration/recovery_flow_controller.dart';
import 'package:frostsnap/restoration/target_device.dart';
import 'package:frostsnap/restoration/state.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/src/rust/api/recovery.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeRustApi extends _Stub implements RustLibApi {}

class _FakeAccessStructure extends _Stub implements RecoveringAccessStructure {
  _FakeAccessStructure(this.held);
  final List<RecoverShare> held;

  @override
  bool hasGotShare({
    required DeviceId deviceId,
    required ShareImage shareImage,
  }) => held.any(
    (share) =>
        share.heldBy == deviceId && share.heldShare.shareImage == shareImage,
  );
}

class _FakeRestorationState extends _Stub implements RestorationState {
  _FakeRestorationState(this.held);
  final List<RecoverShare> held;

  @override
  String get keyName => 'Savings';

  @override
  RecoveringAccessStructure get accessStructure => _FakeAccessStructure(held);
}

class _FakeShareImage extends _Stub implements ShareImage {}

class _FakeHeldShare extends _Stub implements HeldShare2 {
  @override
  final shareImage = _FakeShareImage();

  @override
  String get keyName => 'Savings';
}

class _FakeRecoverShare extends _Stub implements RecoverShare {
  /// On the device numbered [device]; device 0 is also [blankDevice].
  _FakeRecoverShare({int device = 0})
    : heldBy = DeviceId(field0: U8Array33(Uint8List(33)..[0] = device));

  @override
  final DeviceId heldBy;

  @override
  final heldShare = _FakeHeldShare();
}

class _FakeFrostKey extends _Stub implements FrostKey {
  @override
  String keyName() => 'Savings';
}

class _FakeRestoreError extends _Stub implements RestoreRecoverShareError {
  @override
  String toString() => 'This device already holds a share of the wallet.';
}

class _FakeNonceRequest extends _Stub implements NonceRequest {
  @override
  bool someNoncesRequested() => false;
}

class _FakePhysicalBackupPhase extends _Stub implements PhysicalBackupPhase {}

/// Devices appear as [devices] says; the restoration holds [held], and the
/// wallet [inWallet]. A backup entered on a device is checked, and its save is
/// never confirmed.
class _FakeCoordinator extends _Stub implements Coordinator {
  // Broadcast, as each discovery after a restart listens again.
  final devices = StreamController<WaitForSingleDeviceState>.broadcast();
  StreamController<EnterPhysicalBackupState>? backupEntry;
  final held = <RecoverShare>[];
  final inWallet = <RecoverShare>[];

  @override
  FrostKey? getFrostKey({required KeyId keyId}) => _FakeFrostKey();

  @override
  bool walletHasShare({
    required AccessStructureRef accessStructureRef,
    required RecoverShare recoverShare,
  }) => inWallet.contains(recoverShare);

  @override
  Stream<WaitForSingleDeviceState> waitForSingleDevice() => devices.stream;

  @override
  RestorationState? getRestorationState({
    required RestorationId restorationId,
  }) => _FakeRestorationState(held);

  @override
  String? getDeviceName({required DeviceId id}) => 'Frosty';

  @override
  ConnectedDevice? getConnectedDevice({required DeviceId id}) => null;

  @override
  DeviceListState deviceListState() =>
      DeviceListState(devices: [], unlisted: [], stateId: 0);

  @override
  Stream<DeviceListUpdate> subDeviceEvents() => const Stream.empty();

  @override
  NonceRequest createNonceRequest({required List<DeviceId> devices}) =>
      _FakeNonceRequest();

  @override
  Stream<EnterPhysicalBackupState> tellDeviceToEnterPhysicalBackup({
    required DeviceId deviceId,
    required String deviceName,
  }) => (backupEntry = StreamController()).stream;

  @override
  Future<RestorePhysicalBackupError?> checkPhysicalBackupForRestoration({
    required RestorationId restorationId,
    required PhysicalBackupPhase phase,
    required SymmetricKey encryptionKey,
  }) async => null;

  @override
  Future<bool> tellDeviceToSavePhysicalBackup({
    required PhysicalBackupPhase phase,
    required RestorationId restorationId,
    required String deviceName,
  }) async => false;

  @override
  Future<void> cancelProtocol() async {}

  @override
  Future<RestoreRecoverShareError?>
  checkContinueRestoringWalletFromDeviceShare({
    required RestorationId restorationId,
    required RecoverShare recoverShare,
    required SymmetricKey encryptionKey,
  }) async => held.contains(recoverShare) ? _FakeRestoreError() : null;
}

final restorationId = RestorationId(field0: U8Array16(Uint8List(16)));
final continuing = RecoveryContext.continuingRestoration(
  restorationId: restorationId,
);
final addingToWallet = RecoveryContext.addingToWallet(
  accessStructureRef: AccessStructureRef(
    keyId: KeyId(field0: U8Array32(Uint8List(32))),
    accessStructureId: AccessStructureId(field0: U8Array32(Uint8List(32))),
  ),
);

Future<void> settle(WidgetTester tester) async {
  await tester.pump();
  await tester.pump(const Duration(seconds: 1));
}

final blankDevice = WaitForSingleDeviceState.blankDevice(
  deviceId: _FakeRecoverShare().heldBy,
);

RecoveryFlowController flowController(WidgetTester tester) =>
    tester.widget<RecoveryFlowSteps>(find.byType(RecoveryFlowSteps)).controller;

/// Hands discovery a blank device and enters a backup on it whose save the
/// device never confirms, which leaves the flow on its warning.
Future<void> enterUnconfirmedBackup(
  WidgetTester tester,
  _FakeCoordinator fakeCoord,
) async {
  fakeCoord.devices.add(blankDevice);
  await settle(tester);
  final ctrl = flowController(tester);
  ctrl.confirmStartRestoration();
  ctrl.submitDeviceName('Frosty');
  await tester.pump();
  fakeCoord.backupEntry!.add(
    EnterPhysicalBackupState(
      deviceId: _FakeRecoverShare().heldBy,
      entered: _FakePhysicalBackupPhase(),
      saved: false,
    ),
  );
  await settle(tester);
  expect(ctrl.stage, isA<SaveUnconfirmedStage>());
}

/// The error card's buttons fit a 400 wide card only at a smaller text scale
/// with the test font.
Widget smallText(Widget child) => Builder(
  builder: (context) => MediaQuery(
    data: MediaQuery.of(
      context,
    ).copyWith(textScaler: const TextScaler.linear(0.5)),
    child: child,
  ),
);

/// Opens [child] as a page, returning what it closes with.
Future<Future<Object?>> open(WidgetTester tester, Widget child) async {
  late Future<Object?> result;
  await tester.pumpWidget(
    MaterialApp(
      home: Builder(
        builder: (context) => TextButton(
          onPressed: () => result = Navigator.of(
            context,
          ).push(MaterialPageRoute(builder: (_) => Material(child: child))),
          child: const Text('Open'),
        ),
      ),
    ),
  );
  await tester.tap(find.text('Open'));
  await tester.pump();
  await tester.pump(const Duration(seconds: 1));
  return result;
}

void main() {
  late _FakeCoordinator fakeCoord;
  setUpAll(() => RustLib.initMock(api: _FakeRustApi()));
  setUp(() => coord = fakeCoord = _FakeCoordinator());

  // After an unconfirmed save, a new restoration's flow restarts discovery to
  // continue the restoration it created; leaving then still hands it back, so
  // the wallet list can show it.
  testWidgets('leaving discovery while continuing a restoration returns it', (
    tester,
  ) async {
    final result = await open(
      tester,
      RecoveryFlowWithDiscovery(recoveryContext: continuing),
    );

    await tester.tap(find.widgetWithText(TextButton, 'Cancel'));
    await tester.pump();
    await tester.pump(const Duration(seconds: 1));

    expect(await result, restorationId);
  });

  // A save the app reported unconfirmed may still have been confirmed just
  // after, so after Try Again the device's share can already be in the
  // restoration.
  testWidgets('after Try Again a device whose share the restoration already '
      'has needs nothing more', (tester) async {
    final result = await open(
      tester,
      RecoveryFlowWithDiscovery(recoveryContext: continuing),
    );
    await enterUnconfirmedBackup(tester, fakeCoord);
    await tester.tap(find.text('Try Again'));
    await settle(tester);

    final share = _FakeRecoverShare();
    fakeCoord.held.add(share);
    fakeCoord.devices.add(
      WaitForSingleDeviceState.deviceWithShare(
        deviceId: share.heldBy,
        share: share,
      ),
    );
    await settle(tester);

    expect(find.text('Incompatible Device'), findsNothing);
    expect(await result, restorationId);
  });

  // The same for a consolidation into a wallet.
  testWidgets('after an unconfirmed consolidation a device the wallet already '
      'has needs nothing more', (tester) async {
    final share = _FakeRecoverShare();
    fakeCoord.inWallet.add(share);
    final result = await open(
      tester,
      DeviceDiscoveryWidget(
        recoveryContext: addingToWallet,
        unconfirmedSaveOn: share.heldBy,
        onDeviceReady: (_, _) {},
      ),
    );

    fakeCoord.devices.add(
      WaitForSingleDeviceState.deviceWithShare(
        deviceId: share.heldBy,
        share: share,
      ),
    );
    await settle(tester);

    expect(find.text('Incompatible Device'), findsNothing);
    expect(find.byType(DeviceDiscoveryWidget), findsNothing);
    expect(await result, isNull);
  });

  // While discovery hands over to the flow both are built, and only the flow
  // may handle back.
  testWidgets('one back during the switch to the flow leaves only the '
      'flow', (tester) async {
    await tester.pumpWidget(
      MaterialApp(
        home: Builder(
          builder: (context) => TextButton(
            onPressed: () => Navigator.of(context).push(
              MaterialPageRoute(
                builder: (context) => TextButton(
                  onPressed: () => Navigator.of(context).push(
                    MaterialPageRoute(
                      builder: (_) => Material(
                        child: RecoveryFlowWithDiscovery(
                          recoveryContext: continuing,
                        ),
                      ),
                    ),
                  ),
                  child: const Text('Open'),
                ),
              ),
            ),
            child: const Text('Page'),
          ),
        ),
      ),
    );
    await tester.tap(find.text('Page'));
    await settle(tester);
    await tester.tap(find.text('Open'));
    await settle(tester);

    fakeCoord.devices.add(
      WaitForSingleDeviceState.blankDevice(
        deviceId: _FakeRecoverShare().heldBy,
      ),
    );
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 100));
    await tester.binding.handlePopRoute();
    await settle(tester);

    expect(find.byType(RecoveryFlowWithDiscovery), findsNothing);
    expect(find.text('Open'), findsOneWidget);
  });

  testWidgets('a device share continuing a restoration is offered as '
      'continuing it', (tester) async {
    final share = _FakeRecoverShare();
    await open(
      tester,
      WalletRecoveryFlow(
        recoveryContext: continuing,
        targetDevice: TargetDevice(share.heldBy),
        recoverShare: share,
        onRestart: (_) {},
      ),
    );

    expect(find.textContaining('continue restoring'), findsOneWidget);
    expect(find.widgetWithText(FilledButton, 'Continue'), findsOneWidget);
    expect(find.text('Add to wallet'), findsNothing);
  });

  // Try Again starts discovery while the flow it replaces is still animating
  // out, and a device still plugged in is picked at once. The new flow starts
  // afresh rather than taking over the one on its way out.
  testWidgets('a device picked while the previous flow leaves gets a new '
      'flow', (tester) async {
    await open(tester, RecoveryFlowWithDiscovery(recoveryContext: continuing));
    await enterUnconfirmedBackup(tester, fakeCoord);
    final previous = flowController(tester);

    await tester.tap(find.text('Try Again'));
    await tester.pump();
    fakeCoord.devices.add(blankDevice);
    await tester.pump();
    await tester.pump(const Duration(milliseconds: 100));
    await settle(tester);

    final flow = flowController(tester);
    expect(flow, isNot(same(previous)));
    expect(flow.stage, isA<StartRestorationWithPhysicalBackupStage>());
    expect(find.text('Backup not confirmed'), findsNothing);
  });

  // After Try Again the flow continues the restoration the save went to, so
  // leaving it once a device is picked still hands that restoration back.
  testWidgets('leaving the flow after Try Again returns the restoration', (
    tester,
  ) async {
    final result = await open(
      tester,
      RecoveryFlowWithDiscovery(recoveryContext: continuing),
    );
    await enterUnconfirmedBackup(tester, fakeCoord);
    await tester.tap(find.text('Try Again'));
    await settle(tester);
    fakeCoord.devices.add(blankDevice);
    await settle(tester);
    expect(
      flowController(tester).stage,
      isA<StartRestorationWithPhysicalBackupStage>(),
    );

    await tester.binding.handlePopRoute();
    await settle(tester);

    expect(find.byType(RecoveryFlowWithDiscovery), findsNothing);
    expect(await result, restorationId);
  });

  // The close button leaves discovery the same way Cancel and Back do, so it
  // hands back the restoration the unconfirmed save went to.
  testWidgets('closing discovery after Try Again returns the restoration', (
    tester,
  ) async {
    final result = await open(
      tester,
      RecoveryFlowWithDiscovery(recoveryContext: continuing),
    );
    await enterUnconfirmedBackup(tester, fakeCoord);
    await tester.tap(find.text('Try Again'));
    await settle(tester);

    await tester.tap(find.byIcon(Icons.close));
    await settle(tester);

    expect(find.byType(RecoveryFlowWithDiscovery), findsNothing);
    expect(await result, restorationId);
  });

  // Only after an unconfirmed save can the share have landed unseen. On a
  // first open, a device whose share the restoration already holds is
  // turned away with the reason, as before.
  testWidgets('on a first open a device whose share the restoration already '
      'holds is turned away', (tester) async {
    final share = _FakeRecoverShare();
    fakeCoord.held.add(share);
    await open(
      tester,
      smallText(RecoveryFlowWithDiscovery(recoveryContext: continuing)),
    );

    fakeCoord.devices.add(
      WaitForSingleDeviceState.deviceWithShare(
        deviceId: share.heldBy,
        share: share,
      ),
    );
    await settle(tester);

    expect(find.textContaining('already holds a share'), findsOneWidget);
    expect(find.byType(RecoveryFlowWithDiscovery), findsOneWidget);
  });

  // Only the device whose save went unconfirmed can have its share land
  // unseen. Leaving for another device whose share the restoration already
  // holds would pass for the retried save while its share may be missing.
  testWidgets('after Try Again another device whose share the restoration '
      'already holds is turned away', (tester) async {
    await open(
      tester,
      smallText(RecoveryFlowWithDiscovery(recoveryContext: continuing)),
    );
    await enterUnconfirmedBackup(tester, fakeCoord);
    await tester.tap(find.text('Try Again'));
    await settle(tester);

    final other = _FakeRecoverShare(device: 1);
    fakeCoord.held.add(other);
    fakeCoord.devices.add(
      WaitForSingleDeviceState.deviceWithShare(
        deviceId: other.heldBy,
        share: other,
      ),
    );
    await settle(tester);

    expect(find.textContaining('already holds a share'), findsOneWidget);
    expect(find.byType(RecoveryFlowWithDiscovery), findsOneWidget);
  });
}
