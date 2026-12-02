import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_setup_step.dart';
import 'package:frostsnap/org_keygen_page.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/nostr/remote_keygen.dart';
import 'package:frostsnap/src/rust/lib.dart';

PublicKey _pk(int seed) {
  final bytes = Uint8List(32);
  bytes[0] = seed;
  return PublicKey(field0: U8Array32(bytes));
}

EventId _eid(int seed) {
  final bytes = Uint8List(32);
  bytes[0] = seed;
  return EventId(field0: U8Array32(bytes));
}

DeviceId _did(int seed) {
  final bytes = Uint8List(33);
  bytes[0] = seed;
  return DeviceId(field0: U8Array33(bytes));
}

DeviceRegistration _dev(int seed, String name) => DeviceRegistration(
  deviceId: _did(seed),
  name: name,
  kind: DeviceKind.frostsnap,
);

ParticipantInfo _ready(int seed, List<DeviceRegistration> devices) =>
    ParticipantInfo(
      pubkey: _pk(seed),
      status: ParticipantStatus.ready,
      devices: devices,
      registerEventId: _eid(seed),
    );

LobbySnapshot _snapshot(Map<PublicKey, ParticipantInfo> participants) =>
    LobbySnapshot(
      state: LobbyState(
        initiator: _pk(1),
        keyName: 'Treasury',
        participants: participants,
        cancelled: false,
      ),
      members: const [],
    );

class _FakeDeviceSetupProtocol extends DeviceSetupProtocol {
  const _FakeDeviceSetupProtocol();

  @override
  Stream<DeviceListUpdate> get deviceListUpdates => const Stream.empty();
}

class _CapturingLobbyHandle implements RemoteLobbyHandle {
  _CapturingLobbyHandle(this._myPubkey);

  final PublicKey _myPubkey;
  int? startedThreshold;
  List<SelectedCoordinator>? startedSelected;
  bool closed = false;

  @override
  PublicKey myPubkey() => _myPubkey;

  @override
  void close() {
    closed = true;
  }

  bool left = false;

  @override
  Future<void> leave() async {
    left = true;
  }

  @override
  Future<void> startKeygen({
    required int threshold,
    required List<SelectedCoordinator> selected,
  }) async {
    startedThreshold = threshold;
    startedSelected = selected;
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  test(
    'clamps pending threshold when a participant leaves before startKeygen',
    () async {
      final host = _pk(1);
      final peerA = _pk(2);
      final peerB = _pk(3);
      final handle = _CapturingLobbyHandle(host);
      final streamCtrl = StreamController<LobbySnapshot>();
      final ctrl = LobbyAndKeygenController(
        handle: handle,
        isHost: true,
        walletName: 'Treasury',
        deviceSetup: DeviceSetupController(
          protocol: const _FakeDeviceSetupProtocol(),
        ),
        stateStream: streamCtrl.stream,
      );

      // 3 participants, 1 device each -> host picks 3-of-3.
      ctrl.applyLobbySnapshot(
        _snapshot({
          host: _ready(1, [_dev(1, 'Host')]),
          peerA: _ready(2, [_dev(2, 'Alice')]),
          peerB: _ready(3, [_dev(3, 'Bob')]),
        }),
      );
      ctrl.setPendingThreshold(3);
      expect(ctrl.totalDevices, 3);
      expect(ctrl.displayThreshold, 3);

      // Bob leaves -> only 2 devices remain. Threshold must clamp to 2.
      ctrl.applyLobbySnapshot(
        _snapshot({
          host: _ready(1, [_dev(1, 'Host')]),
          peerA: _ready(2, [_dev(2, 'Alice')]),
        }),
      );
      expect(ctrl.totalDevices, 2);
      expect(ctrl.displayThreshold, 2);

      await ctrl.startKeygen();
      expect(handle.startedThreshold, 2);
      expect(handle.startedSelected?.length, 2);

      await streamCtrl.close();
      ctrl.dispose();
    },
  );

  test(
    'clamps pending threshold when host excludes a participant before startKeygen',
    () async {
      final host = _pk(1);
      final peerA = _pk(2);
      final peerB = _pk(3);
      final handle = _CapturingLobbyHandle(host);
      final streamCtrl = StreamController<LobbySnapshot>();
      final ctrl = LobbyAndKeygenController(
        handle: handle,
        isHost: true,
        walletName: 'Treasury',
        deviceSetup: DeviceSetupController(
          protocol: const _FakeDeviceSetupProtocol(),
        ),
        stateStream: streamCtrl.stream,
      );

      ctrl.applyLobbySnapshot(
        _snapshot({
          host: _ready(1, [_dev(1, 'Host')]),
          peerA: _ready(2, [_dev(2, 'Alice')]),
          peerB: _ready(3, [_dev(3, 'Bob'), _dev(4, 'Bob2')]),
        }),
      );
      // 4 devices total -> host picks 4-of-4, then excludes Bob (2 devices).
      ctrl.setPendingThreshold(4);
      expect(ctrl.displayThreshold, 4);

      ctrl.setIncluded(peerB, false);
      expect(ctrl.totalDevices, 2);
      expect(ctrl.displayThreshold, 2);

      await ctrl.startKeygen();
      expect(handle.startedThreshold, 2);
      expect(handle.startedSelected?.map((s) => s.pubkey), [host, peerA]);

      await streamCtrl.close();
      ctrl.dispose();
      expect(handle.closed, isTrue);
    },
  );

  test(
    'bounces from review to lobby with notice when participant leaves below threshold',
    () async {
      final host = _pk(1);
      final peerA = _pk(2);
      final peerB = _pk(3);
      final handle = _CapturingLobbyHandle(host);
      final streamCtrl = StreamController<LobbySnapshot>();
      final ctrl = LobbyAndKeygenController(
        handle: handle,
        isHost: true,
        walletName: 'Treasury',
        deviceSetup: DeviceSetupController(
          protocol: const _FakeDeviceSetupProtocol(),
        ),
        stateStream: streamCtrl.stream,
      );

      ctrl.applyLobbySnapshot(
        _snapshot({
          host: _ready(1, [_dev(1, 'Host')]),
          peerA: _ready(2, [_dev(2, 'Alice')]),
          peerB: _ready(3, [_dev(3, 'Bob')]),
        }),
      );
      ctrl.goToReview();
      expect(ctrl.step, LobbyAndKeygenStep.review);
      ctrl.setPendingThreshold(3);
      expect(ctrl.displayThreshold, 3);

      // Bob leaves while host is on the Review step -> must bounce back to
      // Lobby with an explicit notice instead of silently downgrading 3-of-3.
      ctrl.applyLobbySnapshot(
        _snapshot({
          host: _ready(1, [_dev(1, 'Host')]),
          peerA: _ready(2, [_dev(2, 'Alice')]),
        }),
      );
      expect(ctrl.step, LobbyAndKeygenStep.lobby);
      expect(ctrl.displayThreshold, 2);
      expect(ctrl.thresholdNotice, contains('Participants changed'));

      // Returning to Review clears the notice.
      ctrl.goToReview();
      expect(ctrl.step, LobbyAndKeygenStep.review);
      expect(ctrl.thresholdNotice, isNull);

      await streamCtrl.close();
      ctrl.dispose();
      expect(handle.closed, isTrue);
    },
  );

  test(
    'bounces from review to lobby when participant leaves even if total still meets threshold (2-of-3 to 2-of-2)',
    () async {
      final host = _pk(1);
      final peerA = _pk(2);
      final peerB = _pk(3);
      final handle = _CapturingLobbyHandle(host);
      final streamCtrl = StreamController<LobbySnapshot>();
      final ctrl = LobbyAndKeygenController(
        handle: handle,
        isHost: true,
        walletName: 'Treasury',
        deviceSetup: DeviceSetupController(
          protocol: const _FakeDeviceSetupProtocol(),
        ),
        stateStream: streamCtrl.stream,
      );

      ctrl.applyLobbySnapshot(
        _snapshot({
          host: _ready(1, [_dev(1, 'Host')]),
          peerA: _ready(2, [_dev(2, 'Alice')]),
          peerB: _ready(3, [_dev(3, 'Bob')]),
        }),
      );
      // Host picks 2-of-3 and advances to Review.
      ctrl.setPendingThreshold(2);
      ctrl.goToReview();
      expect(ctrl.step, LobbyAndKeygenStep.review);
      expect(ctrl.displayThreshold, 2);

      // Bob leaves: remaining devices (2) still meet threshold (2), but the
      // signing group changed from 2-of-3 to 2-of-2 — host must review again.
      ctrl.applyLobbySnapshot(
        _snapshot({
          host: _ready(1, [_dev(1, 'Host')]),
          peerA: _ready(2, [_dev(2, 'Alice')]),
        }),
      );
      expect(ctrl.step, LobbyAndKeygenStep.lobby);
      expect(ctrl.totalDevices, 2);
      expect(ctrl.displayThreshold, 2);
      expect(ctrl.thresholdNotice, contains('Participants changed'));

      await streamCtrl.close();
      ctrl.dispose();
    },
  );

  test(
    'bounces from review to lobby when a member is swapped for another with the same device count',
    () async {
      final host = _pk(1);
      final handle = _CapturingLobbyHandle(host);
      final streamCtrl = StreamController<LobbySnapshot>();
      final ctrl = LobbyAndKeygenController(
        handle: handle,
        isHost: true,
        walletName: 'Treasury',
        deviceSetup: DeviceSetupController(
          protocol: const _FakeDeviceSetupProtocol(),
        ),
        stateStream: streamCtrl.stream,
      );

      ctrl.applyLobbySnapshot(
        _snapshot({
          host: _ready(1, [_dev(1, 'Host')]),
          _pk(2): _ready(2, [_dev(2, 'Alice')]),
        }),
      );
      ctrl.goToReview();
      expect(ctrl.step, LobbyAndKeygenStep.review);

      // Alice leaves and Mallory joins with one device, so the count stays at
      // two while the group the host reviewed is gone.
      ctrl.applyLobbySnapshot(
        _snapshot({
          host: _ready(1, [_dev(1, 'Host')]),
          _pk(3): _ready(3, [_dev(3, 'Mallory')]),
        }),
      );
      expect(ctrl.totalDevices, 2);
      expect(ctrl.step, LobbyAndKeygenStep.lobby);
      expect(ctrl.thresholdNotice, contains('Participants changed'));

      await streamCtrl.close();
      ctrl.dispose();
    },
  );

  test(
    'cancelKeygen flags cancellation and closes handle even before a keygen session exists',
    () async {
      final host = _pk(1);
      final handle = _CapturingLobbyHandle(host);
      final streamCtrl = StreamController<LobbySnapshot>();
      final ctrl = LobbyAndKeygenController(
        handle: handle,
        isHost: true,
        walletName: 'Treasury',
        deviceSetup: DeviceSetupController(
          protocol: const _FakeDeviceSetupProtocol(),
        ),
        stateStream: streamCtrl.stream,
      );

      expect(ctrl.keygenCancelled, isFalse);
      expect(ctrl.keygenSession, isNull);

      var notified = 0;
      ctrl.addListener(() => notified += 1);
      ctrl.cancelKeygen();

      expect(ctrl.keygenCancelled, isTrue);
      expect(handle.closed, isTrue);
      expect(notified, 1);

      await streamCtrl.close();
      ctrl.dispose();
    },
  );

  ParticipantInfo joining(int seed) => ParticipantInfo(
    pubkey: _pk(seed),
    status: ParticipantStatus.joining,
    devices: const [],
  );

  test(
    'a member who only announced themselves can be excluded and stops blocking review',
    () async {
      final host = _pk(1);
      final handle = _CapturingLobbyHandle(host);
      final streamCtrl = StreamController<LobbySnapshot>();
      final ctrl = LobbyAndKeygenController(
        handle: handle,
        isHost: true,
        walletName: 'Treasury',
        deviceSetup: DeviceSetupController(
          protocol: const _FakeDeviceSetupProtocol(),
        ),
        stateStream: streamCtrl.stream,
      );
      ctrl.applyLobbySnapshot(
        _snapshot({
          host: _ready(1, [_dev(1, 'Host')]),
          _pk(2): _ready(2, [_dev(2, 'Alice')]),
          _pk(3): joining(3),
        }),
      );
      expect(ctrl.includedAllReady, isFalse);
      ctrl.goToReview();
      expect(ctrl.step, LobbyAndKeygenStep.lobby);

      ctrl.setIncluded(_pk(3), false);
      expect(ctrl.includedAllReady, isTrue);
      ctrl.goToReview();
      expect(ctrl.step, LobbyAndKeygenStep.review);

      await streamCtrl.close();
      ctrl.dispose();
    },
  );

  test(
    'a lobby whose host is someone else is reported as taken over',
    () async {
      final me = _pk(9);
      final handle = _CapturingLobbyHandle(me);
      final streamCtrl = StreamController<LobbySnapshot>();
      final ctrl = LobbyAndKeygenController(
        handle: handle,
        isHost: true,
        walletName: 'Treasury',
        deviceSetup: DeviceSetupController(
          protocol: const _FakeDeviceSetupProtocol(),
        ),
        stateStream: streamCtrl.stream,
      );
      // `_snapshot` names `_pk(1)` as the initiator.
      ctrl.applyLobbySnapshot(
        _snapshot({
          me: _ready(9, [_dev(9, 'Mine')]),
        }),
      );
      expect(ctrl.hostTakenOver, isTrue);

      await streamCtrl.close();
      ctrl.dispose();
    },
  );

  test('a joiner who closes the page leaves the lobby', () async {
    final me = _pk(2);
    final handle = _CapturingLobbyHandle(me);
    final streamCtrl = StreamController<LobbySnapshot>();
    final ctrl = LobbyAndKeygenController(
      handle: handle,
      isHost: false,
      walletName: '',
      deviceSetup: DeviceSetupController(
        protocol: const _FakeDeviceSetupProtocol(),
      ),
      stateStream: streamCtrl.stream,
    );
    await streamCtrl.close();
    ctrl.dispose();
    await Future<void>.delayed(Duration.zero);

    expect(handle.left, isTrue);
    expect(handle.closed, isTrue);
  });

  testWidgets('a personal wallet never waits on relays', (tester) async {
    var connects = 0;
    WalletTypeChoice? choice;
    await tester.pumpWidget(
      MaterialApp(
        home: Builder(
          builder: (context) => Scaffold(
            body: Center(
              child: TextButton(
                onPressed: () async {
                  choice = await Navigator.of(context).push<WalletTypeChoice>(
                    MaterialPageRoute(
                      builder: (_) => OrgKeygenPage(
                        connect: () {
                          connects++;
                          return Future.error(
                            StateError('relay settings are corrupted'),
                          );
                        },
                      ),
                    ),
                  );
                },
                child: const Text('open'),
              ),
            ),
          ),
        ),
      ),
    );
    await tester.tap(find.text('open'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Just me'));
    await tester.pumpAndSettle();

    expect(choice, isA<WalletTypeChoicePersonal>());
    expect(connects, 0);
  });
}
