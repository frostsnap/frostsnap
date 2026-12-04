import 'dart:async';
import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/nonce_replenish.dart';
import 'package:frostsnap/recovery/remote_recovery_page.dart';
import 'package:frostsnap/restoration/recovery_flow_controller.dart';
import 'package:frostsnap/restoration/state.dart';
import 'package:frostsnap/restoration/target_device.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/src/rust/api/recovery.dart';
import 'package:frostsnap/src/rust/lib.dart';

DeviceId devId(int b) {
  final bytes = Uint8List(33);
  bytes[0] = b;
  return DeviceId(field0: U8Array33(bytes));
}

class _FakeTargetDevice extends TargetDevice {
  _FakeTargetDevice() : super(devId(1));

  @override
  ConnectedDevice? get device => null;

  @override
  bool needsFirmwareUpgrade() => false;

  @override
  Stream<bool> get connected => const Stream<bool>.empty();
}

class _FakeProtocol extends RecoveryProtocol {
  _FakeProtocol({required this.needNonces});

  final bool needNonces;
  int cancelCalls = 0;

  @override
  bool noncesNeeded(DeviceId device) => needNonces;

  @override
  Stream<NonceReplenishState> replenishNonces(DeviceId device) =>
      const Stream<NonceReplenishState>.empty();

  @override
  void cancelProtocol() => cancelCalls++;

  @override
  Stream<EnterPhysicalBackupState> enterPhysicalBackup(DeviceId device) =>
      const Stream<EnterPhysicalBackupState>.empty();

  @override
  Future<void> tellDeviceToSavePhysicalBackupForRemote({
    required PhysicalBackupPhase phase,
    required String deviceName,
  }) async {}
}

class _StubRecoverShare implements RecoverShare {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _StubPhysicalBackupPhase implements PhysicalBackupPhase {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

RecoveryFlowController makeController({
  required RecoveryFlowStage stage,
  required bool needNonces,
}) => RecoveryFlowController(
  recoveryContext: const RecoveryContext.remoteLobby(),
  targetDevice: _FakeTargetDevice(),
  initialStage: stage,
  existingWalletKey: (_, _) async => null,
  protocol: _FakeProtocol(needNonces: needNonces),
);

void main() {
  test(
    'device-share path: generatingNonces precedes remote share outcome',
    () async {
      final share = _StubRecoverShare();
      final ctrl = makeController(
        stage: RecoveryFlowStage.candidateReady(candidate: share),
        needNonces: true,
      );

      ctrl.confirmCandidate();
      final stage = ctrl.stage;
      expect(stage, isA<GeneratingNoncesStage>());
      expect(
        (stage as GeneratingNoncesStage).nextStage,
        isA<CompletingDeviceShareEnrollmentStage>(),
      );
      expect(ctrl.outcome, isNull);

      ctrl.onNonceTerminal(const NonceReplenishCompleted());
      await pumpEventQueue();
      final outcome = ctrl.outcome;
      expect(outcome, isA<RecoveryFlowRemoteShare>());
      final result = (outcome as RecoveryFlowRemoteShare).result;
      expect(result, isA<RemoteShareResultDeviceShare>());
      expect((result as RemoteShareResultDeviceShare).share, same(share));

      ctrl.dispose();
    },
  );

  test('device-share path: nonce abort never completes the flow', () async {
    final share = _StubRecoverShare();
    final ctrl = makeController(
      stage: RecoveryFlowStage.candidateReady(candidate: share),
      needNonces: true,
    );

    ctrl.confirmCandidate();
    ctrl.onNonceTerminal(const NonceReplenishAborted());
    await pumpEventQueue();
    expect(ctrl.stage, isA<ErrorStage>());
    expect(ctrl.outcome, isNull);

    ctrl.dispose();
  });

  test('physical-backup path: nonces needed interposes generatingNonces '
      'before backup entry', () {
    final ctrl = makeController(
      stage: const RecoveryFlowStage.enterDeviceName(),
      needNonces: true,
    );

    ctrl.submitDeviceName('frosty');
    final stage = ctrl.stage;
    expect(stage, isA<GeneratingNoncesStage>());
    final next = (stage as GeneratingNoncesStage).nextStage;
    expect(next, isA<EnterBackupStage>());
    expect((next as EnterBackupStage).deviceName, 'frosty');

    ctrl.dispose();
  });

  test('physical-backup path: nothing needed goes straight to backup entry '
      'and returns RemoteShareResultPhysicalBackup', () async {
    final phase = _StubPhysicalBackupPhase();
    final ctrl = RecoveryFlowController(
      recoveryContext: const RecoveryContext.remoteLobby(),
      targetDevice: _FakeTargetDevice(),
      initialStage: const RecoveryFlowStage.enterDeviceName(),
      existingWalletKey: (_, _) async => null,
      protocol: _BackupInjectingProtocol(phase: phase),
    );

    ctrl.submitDeviceName('frosty');
    expect(ctrl.stage, isA<EnterBackupStage>());
    await pumpEventQueue();
    await ctrl.completeBackupEntry();

    final outcome = ctrl.outcome;
    expect(outcome, isA<RecoveryFlowRemoteShare>());
    final result = (outcome as RecoveryFlowRemoteShare).result;
    expect(result, isA<RemoteShareResultPhysicalBackup>());
    final backup = result as RemoteShareResultPhysicalBackup;
    expect(backup.phase, same(phase));
    expect(backup.deviceName, 'frosty');

    ctrl.dispose();
  });

  test('nonceTopUpDevices keeps only locally-present access-structure '
      'devices', () {
    final here = devId(1);
    final alsoHere = devId(2);
    final remoteParticipants = devId(3);
    final unrelated = devId(9);

    final devices = nonceTopUpDevices(
      accessStructureDevices: [here, remoteParticipants, alsoHere],
      locallyConnected: {alsoHere, here, unrelated},
    );

    expect(devices, [here, alsoHere]);
    expect(devices, isNot(contains(remoteParticipants)));
  });
}

class _BackupInjectingProtocol extends _FakeProtocol {
  _BackupInjectingProtocol({required this.phase}) : super(needNonces: false);
  final PhysicalBackupPhase phase;

  @override
  Stream<EnterPhysicalBackupState> enterPhysicalBackup(DeviceId device) =>
      Stream.value(
        EnterPhysicalBackupState(
          deviceId: device,
          entered: phase,
          saved: false,
        ),
      );
}
