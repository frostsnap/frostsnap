import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/device_setup_step.dart';
import 'package:frostsnap/org_keygen_page.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/nostr/remote_keygen.dart';
import 'package:frostsnap/src/rust/lib.dart';

PublicKey _pk(int seed) {
  final bytes = Uint8List(32);
  bytes[0] = seed;
  return PublicKey(field0: U8Array32(bytes));
}

LobbySnapshot _snapshot({required bool cancelled}) => LobbySnapshot(
  state: LobbyState(
    initiator: _pk(1),
    keyName: 'Treasury',
    participants: const {},
    cancelled: cancelled,
  ),
  members: const [],
);

class _NoDevices extends DeviceSetupProtocol {
  const _NoDevices();

  @override
  Stream<DeviceListUpdate> get deviceListUpdates => const Stream.empty();
}

class _LobbyHandle implements RemoteLobbyHandle {
  _LobbyHandle(this.reason, {required this.isHost});

  final CancelReason? reason;
  final bool isHost;

  /// The snapshots name key 1 as the host.
  @override
  PublicKey myPubkey() => isHost ? _pk(1) : _pk(2);

  @override
  CancelReason? cancelReason() => reason;

  @override
  void close() {}

  @override
  Future<void> leave() async {}

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Opens the lobby page, cancels the lobby with [reason] and returns once the page has reacted.
Future<void> _cancelLobby(
  WidgetTester tester, {
  required CancelReason reason,
  required bool isHost,
}) async {
  final states = StreamController<LobbySnapshot>(sync: true);
  await tester.pumpWidget(
    MaterialApp(
      home: Builder(
        builder: (context) => Scaffold(
          body: FilledButton(
            onPressed: () => Navigator.of(context).push(
              MaterialPageRoute<void>(
                builder: (_) => LobbyAndKeygenPage(
                  handle: _LobbyHandle(reason, isHost: isHost),
                  isHost: isHost,
                  walletName: '',
                  deviceSetup: DeviceSetupController(
                    protocol: const _NoDevices(),
                  ),
                  stateStream: states.stream,
                ),
              ),
            ),
            child: const Text('Open'),
          ),
        ),
      ),
    ),
  );
  // The lobby page shows spinners, so the test pumps frames instead of settling.
  await tester.tap(find.text('Open'));
  await tester.pump(const Duration(milliseconds: 500));
  states.add(_snapshot(cancelled: false));
  await tester.pump();
  expect(find.byType(AlertDialog), findsNothing);
  states.add(_snapshot(cancelled: true));
  await tester.pump();
  await tester.pump(const Duration(milliseconds: 500));
}

void main() {
  for (final (reason, words) in [
    (CancelReason.hostCancelled, 'The host cancelled this keygen session.'),
    (CancelReason.selectedMemberLeft, 'A member the host chose left'),
    (CancelReason.hostEquivocated, 'two conflicting starts'),
  ]) {
    testWidgets('a joiner hears why the lobby stopped ($reason)', (
      tester,
    ) async {
      await _cancelLobby(tester, reason: reason, isHost: false);
      expect(find.text('Lobby cancelled'), findsOneWidget);
      expect(find.text(lobbyCancelledMessage(reason)), findsOneWidget);
      expect(lobbyCancelledMessage(reason), contains(words));

      await tester.tap(find.text('OK'));
      await tester.pump(const Duration(milliseconds: 500));
      await tester.pump(const Duration(milliseconds: 500));
      expect(find.byType(LobbyAndKeygenPage), findsNothing);
    });
  }

  testWidgets('a host hears when a chosen member left', (tester) async {
    await _cancelLobby(
      tester,
      reason: CancelReason.selectedMemberLeft,
      isHost: true,
    );
    expect(
      find.text(lobbyCancelledMessage(CancelReason.selectedMemberLeft)),
      findsOneWidget,
    );
  });

  testWidgets('a host who cancelled closes the lobby without a dialog', (
    tester,
  ) async {
    await _cancelLobby(
      tester,
      reason: CancelReason.hostCancelled,
      isHost: true,
    );
    expect(find.byType(AlertDialog), findsNothing);
    await tester.pump(const Duration(milliseconds: 500));
    expect(find.byType(LobbyAndKeygenPage), findsNothing);
  });
}
