import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/nonce_replenish.dart';
import 'package:frostsnap/restoration/error_view.dart';
import 'package:frostsnap/restoration/physical_backup_success_view.dart';
import 'package:frostsnap/restoration/recovery_flow.dart';
import 'package:frostsnap/restoration/recovery_flow_controller.dart';
import 'package:frostsnap/restoration/state.dart';
import 'package:frostsnap/restoration/target_device.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/src/rust/api/recovery.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';

// The Rust library is mocked with only what the views read, so any
// coordinator call the controller makes outside its RecoveryProtocol seam
// throws. Tests that reach a terminal without an ErrorStage therefore prove no
// such call was made.

DeviceId deviceId(int seed) {
  final bytes = Uint8List(33);
  bytes[0] = seed;
  return DeviceId(field0: U8Array33(bytes));
}

EnterPhysicalBackupState backupState({
  PhysicalBackupPhase? entered,
  String? abort,
}) => EnterPhysicalBackupState(
  deviceId: deviceId(1),
  entered: entered,
  saved: false,
  abort: abort,
);

final accessStructureRef = AccessStructureRef(
  keyId: KeyId(field0: U8Array32(Uint8List(32))),
  accessStructureId: AccessStructureId(field0: U8Array32(Uint8List(32))),
);

final walletKey = SymmetricKey(field0: U8Array32(Uint8List(32)));

RestorationId restorationId(int seed) {
  final bytes = Uint8List(16);
  bytes[0] = seed;
  return RestorationId(field0: U8Array16(bytes));
}

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class StubRecoverShare extends _Stub implements RecoverShare {}

class StubPhysicalBackupPhase extends _Stub implements PhysicalBackupPhase {}

class FakeRustApi extends _Stub implements RustLibApi {
  @override
  int crateApiNameKeyNameMaxLength() => 20;
}

class FakeSettings extends _Stub implements Settings {
  @override
  bool isInDeveloperMode() => false;

  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  Stream<DisplaySettings> subDisplaySettings() => const Stream.empty();
}

/// Only what the backup prompt reads: no device is connected, so it never shows.
class FakeCoordinator extends _Stub implements Coordinator {
  @override
  DeviceListState deviceListState() =>
      const DeviceListState(devices: [], unlisted: [], stateId: 0);

  @override
  Stream<DeviceListUpdate> subDeviceEvents() => const Stream.empty();
}

/// Rejects every name, as the coordinator does one longer than a device takes.
class RejectingCoordinator extends _Stub implements Coordinator {
  @override
  void updateNamePreview({required DeviceId id, required String name}) =>
      throw AnyhowException('name too long');
}

class StubRestorePhysicalBackupError extends _Stub
    implements RestorePhysicalBackupError {}

class FakeTargetDevice extends TargetDevice {
  FakeTargetDevice([int seed = 1]) : super(deviceId(seed));

  final _watchers = <StreamController<bool>>[];

  /// Watches the controller currently holds open.
  int get watchCount => _watchers.length;

  void setConnected(bool connected) {
    for (final watcher in List.of(_watchers)) {
      watcher.add(connected);
    }
  }

  @override
  ConnectedDevice? get device => null;

  @override
  bool needsFirmwareUpgrade() => false;

  @override
  Stream<bool> get connected {
    late final StreamController<bool> watcher;
    watcher = StreamController<bool>(
      onListen: () => _watchers.add(watcher),
      onCancel: () => _watchers.remove(watcher),
    );
    return watcher.stream;
  }
}

class FakeProtocol extends RecoveryProtocol {
  bool needNonces = false;
  int replenishCalls = 0;
  int cancelCalls = 0;
  int enterBackupCalls = 0;
  StreamController<NonceReplenishState>? replenish;
  StreamController<EnterPhysicalBackupState>? backupEvents;
  final created = <RestorationId>[];
  final cancelled = <RestorationId>[];
  final checks = <RestorationId>[];
  final saves = <RestorationId>[];
  Completer<RestorePhysicalBackupError?>? check;
  Completer<bool>? save;
  int consolidateCalls = 0;
  Completer<bool>? consolidate;
  final enrolled = <(RestorationId, RecoverShare)>[];

  /// What the flow asked of the device, in order.
  final sent = <String>[];

  @override
  bool noncesNeeded(DeviceId device) => needNonces;

  @override
  Stream<NonceReplenishState> replenishNonces(DeviceId device) {
    replenishCalls++;
    replenish = StreamController<NonceReplenishState>();
    return replenish!.stream;
  }

  @override
  void cancelProtocol() => cancelCalls++;

  @override
  void updateNamePreview(DeviceId device, String name) =>
      sent.add('preview #${device.field0[0]} as $name');

  @override
  void cancelNamePreview(DeviceId device) =>
      sent.add('cancel preview #${device.field0[0]}');

  @override
  Stream<EnterPhysicalBackupState> enterPhysicalBackup(
    DeviceId device,
    String deviceName,
  ) {
    enterBackupCalls++;
    sent.add('enter backup #${device.field0[0]} as $deviceName');
    backupEvents = StreamController<EnterPhysicalBackupState>();
    return backupEvents!.stream;
  }

  @override
  void leavePhysicalBackup(DeviceId device) =>
      sent.add('leave backup #${device.field0[0]}');

  @override
  Future<RestorationId> startRestoringWallet({
    required String name,
    required int? threshold,
    required BitcoinNetwork network,
  }) async {
    final bytes = Uint8List(16);
    bytes[0] = created.length + 1;
    final id = RestorationId(field0: U8Array16(bytes));
    created.add(id);
    return id;
  }

  @override
  Future<RestorePhysicalBackupError?> checkPhysicalBackupForRestoration({
    required RestorationId restorationId,
    required PhysicalBackupPhase phase,
  }) {
    checks.add(restorationId);
    check = Completer();
    return check!.future;
  }

  @override
  Future<bool> tellDeviceToSavePhysicalBackup({
    required PhysicalBackupPhase phase,
    required RestorationId restorationId,
    required String deviceName,
  }) {
    saves.add(restorationId);
    save = Completer();
    return save!.future;
  }

  @override
  Future<void> cancelRestoration(RestorationId restorationId) async =>
      cancelled.add(restorationId);

  @override
  Future<bool> checkPhysicalBackup({
    required AccessStructureRef accessStructureRef,
    required PhysicalBackupPhase phase,
    required SymmetricKey encryptionKey,
  }) async => true;

  @override
  Future<bool> tellDeviceToConsolidatePhysicalBackup({
    required AccessStructureRef accessStructureRef,
    required PhysicalBackupPhase phase,
    required SymmetricKey encryptionKey,
    required String deviceName,
  }) {
    consolidateCalls++;
    consolidate = Completer();
    return consolidate!.future;
  }

  @override
  Future<void> continueRestoringWalletFromDeviceShare({
    required RestorationId restorationId,
    required RecoverShare recoverShare,
  }) async => enrolled.add((restorationId, recoverShare));
}

class Harness {
  Harness({
    required RecoveryContext context,
    required RecoveryFlowStage initialStage,
    SymmetricKey? walletKey,
    FakeTargetDevice? device,
  }) : device = device ?? FakeTargetDevice() {
    controller = RecoveryFlowController(
      recoveryContext: context,
      targetDevice: this.device,
      initialStage: initialStage,
      protocol: protocol,
      existingWalletKey: (ref, action) async {
        keyRequests.add(action);
        return walletKey;
      },
    );
  }

  final FakeTargetDevice device;
  final protocol = FakeProtocol();
  final keyRequests = <String>[];
  late final RecoveryFlowController controller;
}

const newRestoration = RecoveryContext.newRestoration();
const namedNewRestoration = RecoveryContext.newRestoration(
  walletName: 'Rec',
  network: BitcoinNetwork.regtest,
);
final addingToWallet = RecoveryContext.addingToWallet(
  accessStructureRef: accessStructureRef,
);
final continuingRestoration = RecoveryContext.continuingRestoration(
  restorationId: RestorationId(field0: U8Array16(Uint8List(16))),
);

/// Names the target device and has it report the backup entered, so the next
/// [RecoveryFlowController.completeBackupEntry] saves it.
void enterBackup(Harness h) {
  h.controller.submitDeviceName('frosty');
  h.protocol.backupEvents!.add(
    EnterPhysicalBackupState(
      deviceId: h.device.id,
      entered: StubPhysicalBackupPhase(),
      saved: false,
    ),
  );
}

/// Enters a backup, passes its check against the restoration, and has the
/// device confirm the save or not.
Future<void> saveInto(Harness h, {required bool confirmed}) async {
  enterBackup(h);
  await pumpEventQueue();
  final saving = h.controller.completeBackupEntry();
  await pumpEventQueue();
  h.protocol.check!.complete(null);
  await pumpEventQueue();
  h.protocol.save!.complete(confirmed);
  await saving;
}

RecoveryContext restartedIn(RecoveryFlowController ctrl) {
  final outcome = ctrl.outcome;
  expect(outcome, isA<RecoveryFlowRestart>());
  return (outcome as RecoveryFlowRestart).recoveryContext;
}

void main() {
  setUpAll(() => RustLib.initMock(api: FakeRustApi()));

  group('stage side effects', () {
    test('generating nonces holds one replenish per entry and releases it '
        'on leaving', () {
      final h = Harness(
        context: addingToWallet,
        initialStage: RecoveryFlowStage.candidateReady(
          candidate: StubRecoverShare(),
        ),
      );
      final ctrl = h.controller;
      expect(h.protocol.replenishCalls, 0);
      expect(h.device.watchCount, 0);

      ctrl.confirmCandidate();
      expect(ctrl.stage, isA<GeneratingNoncesStage>());
      expect(h.protocol.replenishCalls, 1);
      expect(h.protocol.replenish!.hasListener, isTrue);
      expect(h.device.watchCount, 1);

      ctrl.notifyListeners();
      ctrl.notifyListeners();
      expect(h.protocol.replenishCalls, 1);
      expect(h.device.watchCount, 1);

      final firstReplenish = h.protocol.replenish!;
      ctrl.back();
      expect(ctrl.stage, isA<CandidateReadyStage>());
      expect(h.protocol.cancelCalls, 1);
      expect(firstReplenish.hasListener, isFalse);
      expect(ctrl.nonceStream, isNull);
      expect(h.device.watchCount, 0);

      ctrl.confirmCandidate();
      expect(h.protocol.replenishCalls, 2);
      expect(h.device.watchCount, 1);
      ctrl.dispose();
      expect(h.protocol.cancelCalls, 2);
      expect(h.protocol.replenish!.hasListener, isFalse);
      expect(h.device.watchCount, 0);
    });

    test('a completed replenish is not cancelled on leaving', () {
      final h = Harness(
        context: addingToWallet,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
      );
      h.protocol.needNonces = true;
      final ctrl = h.controller;

      ctrl.submitDeviceName('frosty');
      ctrl.onNonceTerminal(const NonceReplenishCompleted());
      expect(ctrl.stage, isA<EnterBackupStage>());
      expect(h.protocol.cancelCalls, 0);
      expect(h.device.watchCount, 0);
      ctrl.dispose();
    });

    test('entering the backup starts the device once and stops on leave', () {
      final h = Harness(
        context: addingToWallet,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
      );
      final ctrl = h.controller;

      ctrl.submitDeviceName('frosty');
      expect(ctrl.stage, isA<EnterBackupStage>());
      expect(h.protocol.enterBackupCalls, 1);
      expect(h.protocol.backupEvents!.hasListener, isTrue);

      ctrl.notifyListeners();
      expect(h.protocol.enterBackupCalls, 1);

      ctrl.back();
      expect(ctrl.stage, isA<EnterDeviceNameStage>());
      expect(h.protocol.backupEvents!.hasListener, isFalse);
      expect(h.device.watchCount, 1);
      ctrl.dispose();
      expect(h.device.watchCount, 0);
    });

    test(
      'disconnect and reconnect leave only the current entry subscribed',
      () async {
        final h = Harness(
          context: addingToWallet,
          initialStage: const RecoveryFlowStage.enterDeviceName(),
        );
        final ctrl = h.controller;
        expect(h.device.watchCount, 1);

        h.protocol.needNonces = true;
        ctrl.submitDeviceName('frosty');
        expect(ctrl.stage, isA<GeneratingNoncesStage>());
        expect(h.device.watchCount, 1);
        final firstReplenish = h.protocol.replenish!;

        h.device.setConnected(false);
        await pumpEventQueue();
        expect(ctrl.stage, isA<WaitReconnectDeviceStage>());
        expect(firstReplenish.hasListener, isFalse);
        expect(h.protocol.cancelCalls, 1);
        expect(h.device.watchCount, 1);

        h.device.setConnected(true);
        await pumpEventQueue();
        expect(ctrl.stage, isA<GeneratingNoncesStage>());
        expect(h.protocol.replenishCalls, 2);
        expect(h.protocol.replenish!.hasListener, isTrue);
        expect(h.device.watchCount, 1);

        ctrl.back();
        expect(ctrl.stage, isA<EnterDeviceNameStage>());
        expect(h.protocol.cancelCalls, 2);
        expect(h.device.watchCount, 1);
        ctrl.dispose();
        expect(h.device.watchCount, 0);
      },
    );

    testWidgets('rebuilding the steps never repeats protocol work', (
      tester,
    ) async {
      final h = Harness(
        context: addingToWallet,
        initialStage: RecoveryFlowStage.candidateReady(
          candidate: StubRecoverShare(),
        ),
      );
      h.controller.confirmCandidate();
      late StateSetter rebuild;
      await tester.pumpWidget(
        MaterialApp(
          home: Material(
            child: StatefulBuilder(
              builder: (context, setState) {
                rebuild = setState;
                return RecoveryFlowSteps(
                  controller: h.controller,
                  onRestart: (_) {},
                );
              },
            ),
          ),
        ),
      );
      for (var i = 0; i < 3; i++) {
        rebuild(() {});
        await tester.pump();
      }
      expect(find.text('Preparing Device'), findsOneWidget);
      expect(h.protocol.replenishCalls, 1);
      expect(h.device.watchCount, 1);

      await tester.pumpWidget(const SizedBox());
      h.controller.dispose();
    });
  });

  // The device saves the name it was previewed once the backup is saved (or
  // consolidated into a wallet). Reconnecting soft-resets the device, which
  // drops that name, and a reconnect while generating nonces carries on to the
  // backup without going back to the name stage. So the backup entry itself
  // carries the name, and the coordinator previews it right before asking.
  // Unplugging or reconnecting drops the backup the device entered, along with
  // its name, so a save still to come would send it a stale phase.
  group('backup dropped after entry', () {
    test('an abort before the save starts ends the entry', () async {
      final h = Harness(
        context: namedNewRestoration,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
      );
      h.controller.submitDeviceName('frosty');
      h.protocol.backupEvents!.add(
        backupState(entered: StubPhysicalBackupPhase()),
      );
      await pumpEventQueue();
      expect(h.controller.pendingBackupEntry, isA<BackupEntered>());

      h.protocol.backupEvents!.add(backupState(abort: 'device was unplugged'));
      await pumpEventQueue();
      await h.controller.completeBackupEntry();
      expect(h.controller.stage, isA<ErrorStage>());
      expect(h.protocol.created, isEmpty);
      expect(h.protocol.saves, isEmpty);
      h.controller.dispose();
    });
  });

  group('backup entry view', () {
    testWidgets('takes up a retried entry while the old save still waits', (
      tester,
    ) async {
      coord = FakeCoordinator();
      final h = Harness(
        context: namedNewRestoration,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
      );
      h.controller.submitDeviceName('frosty');
      await tester.pumpWidget(
        SettingsContext(
          settings: FakeSettings(),
          child: MaterialApp(
            home: Material(
              child: RecoveryFlowSteps(
                controller: h.controller,
                onRestart: (_) {},
              ),
            ),
          ),
        ),
      );

      h.protocol.backupEvents!.add(
        backupState(entered: StubPhysicalBackupPhase()),
      );
      await tester.pump();
      expect(h.protocol.created, hasLength(1));
      final firstCheck = h.protocol.check!;

      h.protocol.backupEvents!.add(backupState(abort: 'device was unplugged'));
      await tester.pump();
      expect(h.controller.stage, isA<ErrorStage>());

      h.controller.retryFromError();
      h.controller.submitDeviceName('frosty');
      await tester.pump();
      h.protocol.backupEvents!.add(
        backupState(entered: StubPhysicalBackupPhase()),
      );
      await tester.pump();
      expect(h.protocol.created, hasLength(2));

      firstCheck.complete(null);
      h.protocol.check!.complete(StubRestorePhysicalBackupError());
      await tester.pump();
      await tester.pumpWidget(const SizedBox());
      h.controller.dispose();
    });
  });

  group('device name', () {
    for (final (label, context) in [
      ('a new restoration', namedNewRestoration),
      ('a continuing restoration', continuingRestoration),
      ('adding to a wallet', addingToWallet),
    ]) {
      test('$label asks for the backup with the submitted name, even after '
          'a reconnect', () async {
        final h = Harness(
          context: context,
          initialStage: const RecoveryFlowStage.enterDeviceName(),
        );
        final ctrl = h.controller;
        h.protocol.needNonces = true;

        ctrl.submitDeviceName('frosty');
        expect(h.protocol.sent, isEmpty);
        h.device.setConnected(false);
        await pumpEventQueue();
        h.device.setConnected(true);
        await pumpEventQueue();
        expect(ctrl.stage, isA<GeneratingNoncesStage>());

        ctrl.onNonceTerminal(const NonceReplenishCompleted());
        expect(ctrl.stage, isA<EnterBackupStage>());
        expect(h.protocol.sent, ['enter backup #1 as frosty']);
        ctrl.dispose();
      });
    }

    // The name field stays on screen while the next stage slides in, and a
    // preview typed into it then would land after the request to enter the
    // backup. It would replace the device's backup screen and the name the
    // device saves.
    test('a name typed after it was submitted is not previewed', () {
      final h = Harness(
        context: continuingRestoration,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
      );
      final ctrl = h.controller;

      ctrl.previewDeviceName('fros');
      ctrl.submitDeviceName('frosty');
      ctrl.previewDeviceName('frostyy');
      expect(h.protocol.sent, [
        'preview #1 as fros',
        'enter backup #1 as frosty',
      ]);
      ctrl.dispose();
    });

    test('going back from the name step takes the device off the name', () {
      final h = Harness(
        context: namedNewRestoration,
        initialStage: const RecoveryFlowStage.enterThreshold(
          walletName: 'Rec',
          network: BitcoinNetwork.regtest,
        ),
      );
      final ctrl = h.controller;
      ctrl.submitThreshold(2);
      expect(ctrl.stage, isA<EnterDeviceNameStage>());

      ctrl.previewDeviceName('frosty');
      ctrl.back();
      expect(ctrl.stage, isA<EnterThresholdStage>());
      expect(h.protocol.sent, ['preview #1 as frosty', 'cancel preview #1']);
      ctrl.dispose();
    });

    // A back tap can still reach a closing flow, and a later flow may
    // already have the device entering a backup.
    test('going back after the flow ended sends no cancel', () {
      final h = Harness(
        context: namedNewRestoration,
        initialStage: const RecoveryFlowStage.enterThreshold(
          walletName: 'Rec',
          network: BitcoinNetwork.regtest,
        ),
      );
      final ctrl = h.controller;
      ctrl.submitThreshold(2);

      ctrl.dismiss();
      ctrl.back();
      expect(h.protocol.sent, isEmpty);
      ctrl.dispose();
    });

    // A closing flow keeps its last stage while its route animates out, and a
    // later flow may already have asked the device for the backup.
    test('a name typed after the flow ended is not previewed', () {
      final h = Harness(
        context: continuingRestoration,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
      );
      final ctrl = h.controller;

      ctrl.dismiss();
      ctrl.previewDeviceName('frosty');
      ctrl.dispose();
      ctrl.previewDeviceName('frostyy');
      expect(h.protocol.sent, isEmpty);
    });

    // An IME can hand over a name past the limit while it's still composing
    // it. The device keeps the last name it was shown.
    test('a name the device can not take is not sent and does not throw', () {
      coord = RejectingCoordinator();
      const RecoveryProtocol().updateNamePreview(
        deviceId(1),
        'frostyfrostyfro',
      );
    });
  });

  group('back stack', () {
    testWidgets('back to a prefilled wallet name rebuilds cleanly', (
      tester,
    ) async {
      final h = Harness(
        context: newRestoration,
        initialStage: const RecoveryFlowStage.enterRestorationDetails(),
      );
      await tester.pumpWidget(
        SettingsContext(
          settings: FakeSettings(),
          child: MaterialApp(
            home: Material(
              child: RecoveryFlowSteps(
                controller: h.controller,
                onRestart: (_) {},
              ),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();
      await tester.enterText(find.byType(TextFormField), 'Savings');
      await tester.pump();
      await tester.tap(find.text('Continue'));
      await tester.pumpAndSettle();
      expect(h.controller.stage, isA<EnterThresholdStage>());

      await tester.tap(find.byTooltip('Back'));
      await tester.pumpAndSettle();

      expect(tester.takeException(), isNull);
      expect(h.controller.stage, isA<EnterRestorationDetailsStage>());
      expect(find.text('Savings'), findsOneWidget);
      final next = tester.widget<ButtonStyleButton>(
        find.ancestor(
          of: find.text('Continue'),
          matching: find.bySubtype<ButtonStyleButton>(),
        ),
      );
      expect(next.onPressed, isNotNull);

      await tester.pumpWidget(const SizedBox());
      h.controller.dispose();
    });

    test('back retraces pushed stages, then dismisses', () {
      final h = Harness(
        context: newRestoration,
        initialStage:
            const RecoveryFlowStage.startRestorationWithPhysicalBackup(),
      );
      final ctrl = h.controller;

      ctrl.confirmStartRestoration();
      ctrl.submitWalletName('Savings', BitcoinNetwork.bitcoin);
      ctrl.submitThreshold(2);
      expect(ctrl.stage, isA<EnterDeviceNameStage>());
      expect(ctrl.isAnimationForward, isTrue);
      expect(
        ctrl.recoveryContext,
        const RecoveryContext.newRestoration(
          walletName: 'Savings',
          network: BitcoinNetwork.bitcoin,
          threshold: 2,
        ),
      );

      ctrl.back();
      expect(ctrl.stage, isA<EnterThresholdStage>());
      expect(ctrl.isAnimationForward, isFalse);
      ctrl.back();
      expect(ctrl.stage, isA<EnterRestorationDetailsStage>());
      ctrl.back();
      expect(ctrl.stage, isA<StartRestorationWithPhysicalBackupStage>());
      expect(ctrl.outcome, isNull);

      ctrl.back();
      expect(ctrl.outcome, isA<RecoveryFlowDismissed>());
      ctrl.dispose();
    });

    test('an error pops the stage it came from and retry returns to it', () {
      final h = Harness(
        context: addingToWallet,
        initialStage: RecoveryFlowStage.candidateReady(
          candidate: StubRecoverShare(),
        ),
      );
      final ctrl = h.controller;

      ctrl.confirmCandidate();
      ctrl.onNonceTerminal(const NonceReplenishAborted());
      final stage = ctrl.stage;
      expect(stage, isA<ErrorStage>());
      expect((stage as ErrorStage).returnStage, isA<CandidateReadyStage>());

      ctrl.onNonceTerminal(const NonceReplenishCompleted());
      expect(ctrl.stage, isA<ErrorStage>());

      ctrl.retryFromError();
      expect(ctrl.stage, isA<CandidateReadyStage>());
      ctrl.back();
      expect(ctrl.outcome, isA<RecoveryFlowDismissed>());
      ctrl.dispose();
    });

    test('back is ignored while the share is being enrolled', () {
      final h = Harness(
        context: addingToWallet,
        initialStage: RecoveryFlowStage.candidateReady(
          candidate: StubRecoverShare(),
        ),
        walletKey: null,
      );
      final ctrl = h.controller;
      ctrl.confirmCandidate();
      ctrl.onNonceTerminal(const NonceReplenishCompleted());
      expect(ctrl.stage, isA<CompletingDeviceShareEnrollmentStage>());

      ctrl.back();
      expect(ctrl.stage, isA<CompletingDeviceShareEnrollmentStage>());
      expect(ctrl.outcome, isNull);
      ctrl.dispose();
    });
  });

  group('wallet key mismatch', () {
    test('adding a device share dismisses without enrolling', () async {
      final h = Harness(
        context: addingToWallet,
        initialStage: RecoveryFlowStage.candidateReady(
          candidate: StubRecoverShare(),
        ),
      );
      final ctrl = h.controller;

      ctrl.confirmCandidate();
      ctrl.onNonceTerminal(const NonceReplenishCompleted());
      await pumpEventQueue();

      expect(h.keyRequests, ['recover this key into the wallet']);
      expect(ctrl.outcome, isA<RecoveryFlowDismissed>());
      expect(ctrl.stage, isA<CompletingDeviceShareEnrollmentStage>());

      ctrl.back();
      ctrl.retryFromError();
      expect(ctrl.outcome, isA<RecoveryFlowDismissed>());
      ctrl.dispose();
    });

    test('adding a physical backup dismisses without saving', () async {
      final h = Harness(
        context: addingToWallet,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
      );
      final ctrl = h.controller;

      ctrl.submitDeviceName('frosty');
      h.protocol.backupEvents!.add(
        EnterPhysicalBackupState(
          deviceId: deviceId(1),
          entered: StubPhysicalBackupPhase(),
          saved: false,
        ),
      );
      await pumpEventQueue();
      expect(ctrl.pendingBackupEntry, isA<BackupEntered>());
      expect(h.keyRequests, isEmpty);

      await ctrl.completeBackupEntry();

      expect(h.keyRequests, ['add this backup to the wallet']);
      expect(ctrl.outcome, isA<RecoveryFlowDismissed>());
      expect(h.protocol.backupEvents!.hasListener, isFalse);
      ctrl.dispose();
    });
  });

  // An entry left on the coordinator's stack keeps the device on its entry
  // screen. The flow ends the entry when the user leaves before the save goes
  // out. After that, the coordinator ends the entry once the backup is saved.
  group('leaving the backup entry', () {
    Harness entering() {
      final h = Harness(
        context: namedNewRestoration,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
      );
      h.controller.submitDeviceName('frosty');
      expect(h.controller.stage, isA<EnterBackupStage>());
      return h;
    }

    test('going back before the save ends the entry', () {
      final h = entering();
      h.controller.back();
      expect(h.protocol.sent, ['enter backup #1 as frosty', 'leave backup #1']);
      h.controller.dispose();
    });

    test('closing before the save ends the entry', () {
      final h = entering();
      h.controller.dismiss();
      expect(h.protocol.sent.last, 'leave backup #1');
      h.controller.dispose();
    });

    test('closing while the backup is checked ends the entry', () async {
      final h = entering();
      h.protocol.backupEvents!.add(
        backupState(entered: StubPhysicalBackupPhase()),
      );
      await pumpEventQueue();
      final saving = h.controller.completeBackupEntry();
      await pumpEventQueue();
      h.controller.dismiss();
      h.protocol.check!.complete(null);
      await saving;

      expect(h.protocol.saves, isEmpty);
      expect(h.protocol.sent.last, 'leave backup #1');
      h.controller.dispose();
    });

    test('closing mid-save leaves the entry to the coordinator', () async {
      final h = entering();
      h.protocol.backupEvents!.add(
        backupState(entered: StubPhysicalBackupPhase()),
      );
      await pumpEventQueue();
      final saving = h.controller.completeBackupEntry();
      await pumpEventQueue();
      h.protocol.check!.complete(null);
      await pumpEventQueue();
      expect(h.protocol.saves, hasLength(1));
      h.controller.dismiss();
      h.protocol.save!.complete(true);
      await saving;

      expect(h.protocol.sent, ['enter backup #1 as frosty']);
      h.controller.dispose();
    });

    test('a save refused before it went out ends the entry', () async {
      final h = entering();
      h.protocol.backupEvents!.add(
        backupState(entered: StubPhysicalBackupPhase()),
      );
      await pumpEventQueue();
      final saving = h.controller.completeBackupEntry();
      await pumpEventQueue();
      h.protocol.check!.complete(null);
      await pumpEventQueue();
      h.protocol.save!.completeError(AnyhowException('entry ended'));
      await saving;

      expect(h.controller.stage, isA<ErrorStage>());
      expect(h.protocol.sent.last, 'leave backup #1');
      h.controller.dispose();
    });

    test('a saved backup leaves the entry to the coordinator', () async {
      final h = entering();
      h.protocol.backupEvents!.add(
        backupState(entered: StubPhysicalBackupPhase()),
      );
      await pumpEventQueue();
      final saving = h.controller.completeBackupEntry();
      await pumpEventQueue();
      h.protocol.check!.complete(null);
      await pumpEventQueue();
      h.protocol.save!.complete(true);
      await saving;

      expect(h.controller.stage, isA<PhysicalBackupSuccessStage>());
      h.controller.finish();
      expect(h.protocol.sent, ['enter backup #1 as frosty']);
      h.controller.dispose();
    });

    // The save went out, so its Cancel would race the save on the device.
    test('an unconfirmed save leaves the entry alone', () async {
      final h = entering();
      h.protocol.backupEvents!.add(
        backupState(entered: StubPhysicalBackupPhase()),
      );
      await pumpEventQueue();
      final saving = h.controller.completeBackupEntry();
      await pumpEventQueue();
      h.protocol.check!.complete(null);
      await pumpEventQueue();
      h.protocol.save!.complete(false);
      await saving;

      expect(h.controller.stage, isA<SaveUnconfirmedStage>());
      h.controller.dismiss();
      expect(h.protocol.sent, ['enter backup #1 as frosty']);
      h.controller.dispose();
    });
  });

  group('new restoration save', () {
    Future<(Harness, Future<void>)> startSave() async {
      final h = Harness(
        context: namedNewRestoration,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
      );
      enterBackup(h);
      await pumpEventQueue();
      final saving = h.controller.completeBackupEntry();
      await pumpEventQueue();
      expect(h.protocol.created, hasLength(1));
      return (h, saving);
    }

    test(
      'leaving while the backup is checked cancels the restoration',
      () async {
        final (h, saving) = await startSave();
        h.controller.dismiss();
        h.protocol.check!.complete(null);
        await saving;

        expect(h.protocol.cancelled, h.protocol.created);
        expect(h.protocol.saves, isEmpty);
        expect(h.controller.outcome, isA<RecoveryFlowDismissed>());
        h.controller.dispose();
      },
    );

    test('an abort while the backup is checked stops the save', () async {
      final (h, saving) = await startSave();
      h.protocol.backupEvents!.add(backupState(abort: 'device was unplugged'));
      await pumpEventQueue();
      expect(h.controller.stage, isA<ErrorStage>());

      h.protocol.check!.complete(null);
      await saving;
      expect(h.protocol.saves, isEmpty);
      expect(h.protocol.cancelled, h.protocol.created);
      h.controller.dispose();
    });

    test('a refused backup cancels the restoration and shows why', () async {
      final (h, saving) = await startSave();
      h.protocol.check!.complete(StubRestorePhysicalBackupError());
      await saving;

      expect(h.protocol.cancelled, h.protocol.created);
      expect(h.protocol.saves, isEmpty);
      expect(h.controller.stage, isA<ErrorStage>());
      h.controller.dispose();
    });

    test('a check that throws cancels the restoration', () async {
      final (h, saving) = await startSave();
      h.protocol.check!.completeError(StateError('check failed'));
      await saving;

      expect(h.protocol.cancelled, h.protocol.created);
      expect(h.protocol.saves, isEmpty);
      expect(h.controller.stage, isA<ErrorStage>());
      h.controller.dispose();
    });

    test('a completed save keeps the restoration', () async {
      final (h, saving) = await startSave();
      h.protocol.check!.complete(null);
      await pumpEventQueue();
      h.protocol.save!.complete(true);
      await saving;

      expect(h.protocol.saves, h.protocol.created);
      expect(h.protocol.cancelled, isEmpty);
      expect(h.controller.stage, isA<PhysicalBackupSuccessStage>());
      h.controller.dispose();
    });

    // The coordinator refuses the save, sending nothing, once an unplug or
    // reconnect has ended the entry. The restoration it was going into is
    // empty, and trying again would start another.
    test('a save refused before it went out cancels the restoration', () async {
      final (h, saving) = await startSave();
      h.protocol.check!.complete(null);
      await pumpEventQueue();
      expect(h.protocol.saves, h.protocol.created);

      h.protocol.save!.completeError(AnyhowException('entry ended'));
      await saving;

      expect(h.protocol.cancelled, h.protocol.created);
      expect(h.controller.stage, isA<ErrorStage>());
      h.controller.dispose();
    });

    // The flow hands its restoration back as it closes, so one refused after
    // the flow closed stays.
    test('a save refused after the flow closed keeps the restoration it '
        'handed back', () async {
      final (h, saving) = await startSave();
      h.protocol.check!.complete(null);
      await pumpEventQueue();

      h.controller.dismiss();
      h.protocol.save!.completeError(AnyhowException('entry ended'));
      await saving;

      expect(h.protocol.cancelled, isEmpty);
      expect(
        h.controller.recoveryContext.currentRestorationId,
        h.protocol.created.single,
      );
      h.controller.dispose();
    });

    // Leaving the flow hands back its restoration, so a cancelled one must
    // not stay in the context.
    test(
      'a save refused before it went out hands back no restoration',
      () async {
        final (h, saving) = await startSave();
        h.protocol.check!.complete(null);
        await pumpEventQueue();

        h.protocol.save!.completeError(AnyhowException('entry ended'));
        await saving;
        h.controller.dismiss();

        expect(h.controller.recoveryContext.currentRestorationId, isNull);
        h.controller.dispose();
      },
    );

    test('a save that fails after being sent keeps the restoration', () async {
      final (h, saving) = await startSave();
      h.protocol.check!.complete(null);
      await pumpEventQueue();
      expect(h.protocol.saves, h.protocol.created);

      h.controller.dismiss();
      h.protocol.save!.completeError(StateError('device went away'));
      await saving;

      expect(h.protocol.cancelled, isEmpty);
      expect(h.controller.outcome, isA<RecoveryFlowDismissed>());
      h.controller.dispose();
    });

    test('a save the device never confirmed warns instead of reporting '
        'success', () async {
      final (h, saving) = await startSave();
      h.protocol.check!.complete(null);
      await pumpEventQueue();
      h.protocol.save!.complete(false);
      await saving;

      expect(h.controller.stage, isA<SaveUnconfirmedStage>());
      expect(h.controller.outcome, isNull);
      expect(h.protocol.cancelled, isEmpty);
      h.controller.dispose();
    });

    test('a save that fails once sent is treated as unconfirmed', () async {
      final (h, saving) = await startSave();
      h.protocol.check!.complete(null);
      await pumpEventQueue();
      h.protocol.save!.completeError(StateError('device went away'));
      await saving;

      expect(h.controller.stage, isA<SaveUnconfirmedStage>());
      expect(h.protocol.cancelled, isEmpty);
      h.controller.dispose();
    });

    test('trying again after an unconfirmed save restarts discovery, '
        'continuing the restoration', () async {
      final (h, saving) = await startSave();
      h.protocol.check!.complete(null);
      await pumpEventQueue();
      h.protocol.save!.complete(false);
      await saving;

      h.controller.restart();

      expect(
        restartedIn(h.controller),
        RecoveryContext.continuingRestoration(
          restorationId: h.protocol.created.single,
        ),
      );
      h.controller.dispose();
    });

    test(
      'back from an unconfirmed save never reaches the wallet details',
      () async {
        final h = Harness(
          context: newRestoration,
          initialStage:
              const RecoveryFlowStage.startRestorationWithPhysicalBackup(),
        );
        final ctrl = h.controller;
        ctrl.confirmStartRestoration();
        ctrl.submitWalletName('Savings', BitcoinNetwork.bitcoin);
        ctrl.submitThreshold(2);
        await saveInto(h, confirmed: false);
        expect(ctrl.stage, isA<SaveUnconfirmedStage>());

        ctrl.retryFromError();
        expect(ctrl.stage, isA<SaveUnconfirmedStage>());
        ctrl.back();

        expect(ctrl.stage, isA<SaveUnconfirmedStage>());
        final outcome = ctrl.outcome;
        expect(outcome, isA<RecoveryFlowFinished>());
        expect(
          (outcome as RecoveryFlowFinished).restorationId,
          h.protocol.created.single,
        );
        ctrl.dispose();
      },
    );

    testWidgets('an unconfirmed save shows a warning, and Try Again '
        'restarts discovery', (tester) async {
      late Harness h;
      await tester.runAsync(() async {
        final (harness, saving) = await startSave();
        h = harness;
        h.protocol.check!.complete(null);
        await pumpEventQueue();
        h.protocol.save!.complete(false);
        await saving;
      });
      final restarts = <RecoveryContext>[];
      await tester.pumpWidget(
        MaterialApp(
          home: Material(
            child: RecoveryFlowSteps(
              controller: h.controller,
              onRestart: restarts.add,
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byType(ErrorView), findsOneWidget);
      expect(find.byType(PhysicalBackupSuccessView), findsNothing);
      await tester.tap(find.text('Try Again'));
      await tester.pumpAndSettle();

      expect(restarts, [
        RecoveryContext.continuingRestoration(
          restorationId: h.protocol.created.single,
        ),
      ]);
      expect(find.byType(RecoveryFlowSteps), findsOneWidget);
      await tester.pumpWidget(const SizedBox());
      h.controller.dispose();
    });
  });

  group('continuing restoration save', () {
    test('an unconfirmed save restarts discovery in the same '
        'restoration', () async {
      final restoration = RecoveryContext.continuingRestoration(
        restorationId: restorationId(7),
      );
      final h = Harness(
        context: restoration,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
      );
      await saveInto(h, confirmed: false);

      expect(h.controller.stage, isA<SaveUnconfirmedStage>());
      h.controller.restart();
      expect(restartedIn(h.controller), restoration);
      h.controller.dispose();
    });

    // Nothing went out, so nothing can be unconfirmed.
    test('a save refused before it went out shows an error', () async {
      final h = Harness(
        context: continuingRestoration,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
      );
      enterBackup(h);
      await pumpEventQueue();
      final saving = h.controller.completeBackupEntry();
      await pumpEventQueue();
      h.protocol.check!.complete(null);
      await pumpEventQueue();

      h.protocol.save!.completeError(AnyhowException('entry ended'));
      await saving;

      expect(h.controller.stage, isA<ErrorStage>());
      h.controller.dispose();
    });
  });

  // After an unconfirmed save, discovery hands the flow whichever device is
  // plugged in, in the restoration the save went to.
  group('trying again from device discovery', () {
    final restoration = RecoveryContext.continuingRestoration(
      restorationId: restorationId(7),
    );

    test('a device that saved the backup is enrolled from its share, '
        'without entering the backup again', () async {
      final share = StubRecoverShare();
      final h = Harness(
        context: restoration,
        initialStage: RecoveryFlowStage.candidateReady(candidate: share),
      );
      final ctrl = h.controller;
      ctrl.confirmCandidate();
      ctrl.onNonceTerminal(const NonceReplenishCompleted());
      await pumpEventQueue();

      expect(h.protocol.enterBackupCalls, 0);
      expect(h.protocol.enrolled, [(restorationId(7), share)]);
      final outcome = ctrl.outcome;
      expect(outcome, isA<RecoveryFlowFinished>());
      expect((outcome as RecoveryFlowFinished).restorationId, restorationId(7));
      ctrl.dispose();
    });

    for (final (name, device) in [
      ('a blank device', 1),
      ('a replacement device', 2),
    ]) {
      test('$name has the backup entered into the same restoration, '
          'without its details', () async {
        final h = Harness(
          context: restoration,
          initialStage:
              const RecoveryFlowStage.startRestorationWithPhysicalBackup(),
          device: FakeTargetDevice(device),
        );
        final ctrl = h.controller;
        ctrl.confirmStartRestoration();
        expect(ctrl.stage, isA<EnterDeviceNameStage>());
        await saveInto(h, confirmed: true);

        expect(h.protocol.created, isEmpty);
        expect(h.protocol.checks, [restorationId(7)]);
        expect(h.protocol.saves, [restorationId(7)]);
        expect(ctrl.stage, isA<PhysicalBackupSuccessStage>());
        ctrl.dispose();
      });
    }
  });

  group('adding a physical backup to a wallet', () {
    Future<(Harness, Future<void>)> startConsolidation() async {
      final h = Harness(
        context: addingToWallet,
        initialStage: const RecoveryFlowStage.enterDeviceName(),
        walletKey: walletKey,
      );
      enterBackup(h);
      await pumpEventQueue();
      final consolidating = h.controller.completeBackupEntry();
      await pumpEventQueue();
      expect(h.protocol.consolidateCalls, 1);
      return (h, consolidating);
    }

    test('a confirmed consolidation finishes the flow', () async {
      final (h, consolidating) = await startConsolidation();
      h.protocol.consolidate!.complete(true);
      await consolidating;

      expect(h.controller.outcome, isA<RecoveryFlowFinished>());
      h.controller.dispose();
    });

    test('an unconfirmed consolidation restarts discovery for the same '
        'wallet', () async {
      final (h, consolidating) = await startConsolidation();
      h.protocol.consolidate!.complete(false);
      await consolidating;

      expect(h.controller.stage, isA<SaveUnconfirmedStage>());
      expect(h.controller.outcome, isNull);
      h.controller.restart();
      expect(restartedIn(h.controller), addingToWallet);
      h.controller.dispose();
    });

    test('a consolidation refused before it went out shows an error', () async {
      final (h, consolidating) = await startConsolidation();
      h.protocol.consolidate!.completeError(AnyhowException('entry ended'));
      await consolidating;

      expect(h.controller.stage, isA<ErrorStage>());
      h.controller.dispose();
    });
  });
}
