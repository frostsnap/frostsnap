import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show ExternalLibraryLoaderConfig, loadExternalLibrary;
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/recovery/remote_recovery_page.dart';
import 'package:frostsnap/restoration/state.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/nostr/remote_keygen.dart'
    show DeviceKind;
import 'package:frostsnap/src/rust/api/nostr/remote_recovery.dart';
import 'package:frostsnap/src/rust/api/recovery.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';

// Drives `RemoteRecoveryPage` with a fake lobby handle, so the page's own
// state handling runs and not only the stateless lobby view.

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

AccessStructureRef _asref() => AccessStructureRef(
  keyId: KeyId(field0: U8Array32(Uint8List(32))),
  accessStructureId: AccessStructureId(field0: U8Array32(Uint8List(32))),
);

class _Fake {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeShareImage extends _Fake implements ShareImage {}

class _FakeHeldShare extends _Fake implements HeldShare2 {
  @override
  ShareImage get shareImage => _FakeShareImage();

  @override
  bool get needsConsolidation => false;
}

class _FakeRecoverShare extends _Fake implements RecoverShare {
  @override
  DeviceId get heldBy => _did(1);

  @override
  HeldShare2 get heldShare => _FakeHeldShare();
}

class _FakeCoordinator extends _Fake implements Coordinator {
  @override
  String? getDeviceName({required DeviceId id}) => 'kitchen frostsnap';
}

class _FakeNostrClient extends _Fake implements NostrClient {}

class _FakeFailedBcast extends _Fake implements FinishFailedBcast {
  _FakeFailedBcast(this.stream);

  final Stream<bool> stream;

  @override
  Stream<bool> watch() => stream;
}

class _FakeBcast extends _Fake implements RecoveryLobbyStateBcast {
  _FakeBcast(this.stream);

  final Stream<RecoveryLobbySnapshot> stream;

  @override
  Stream<RecoveryLobbySnapshot> watch() => stream;
}

/// A lobby handle whose share post stays in flight until the test lets it land. Until then the
/// save check fails, the same way the Rust check fails when it doesn't count the post yet.
class _FakeHandle extends _Fake implements RemoteRecoveryLobbyHandle {
  final states = StreamController<RecoveryLobbySnapshot>.broadcast();
  final postLanded = Completer<void>();
  bool posted = false;

  @override
  PublicKey myPubkey() => _pk(1);

  @override
  RecoveryLobbyStateBcast subState() => _FakeBcast(states.stream);

  @override
  Future<void> announcePresence() async {}

  @override
  Future<RecoveryAwaitOutcome> awaitFinished() =>
      Completer<RecoveryAwaitOutcome>().future;

  final finishFailed = StreamController<bool>.broadcast();

  @override
  FinishFailedBcast subFinishFailed() => _FakeFailedBcast(finishFailed.stream);

  @override
  RecoveryCancelReason? cancelReason() => null;

  @override
  String inviteLink() => 'frostsnap://recovery/00';

  bool posting = false;

  /// When set, the post fails with this once it lands.
  Object? postFailure;

  /// When set, the post starts only once this completes, the way the Rust post task starts a
  /// moment after the call.
  Completer<void>? postStarts;

  @override
  Future<EventId> postShare({
    required SharePost post,
    HeldShare2? heldShare,
  }) async {
    await postStarts?.future;
    posting = true;
    await postLanded.future;
    posting = false;
    final failure = postFailure;
    if (failure != null) throw failure;
    posted = true;
    return _eid(1);
  }

  @override
  List<SharePost> sharesToSave() {
    if (posting) {
      throw StateError(
        'A key share is still being posted, so saving waits for the post.',
      );
    }
    if (!posted) {
      throw StateError(
        'The recovered wallet can\'t be saved because none of the key shares you posted in this session fit the wallet.',
      );
    }
    return [
      SharePost(
        deviceId: _did(1),
        deviceName: 'kitchen frostsnap',
        deviceKind: DeviceKind.frostsnap,
        shareImage: _FakeShareImage(),
        needsConsolidation: false,
      ),
    ];
  }

  bool closed = false;

  @override
  void close() {
    closed = true;
  }
}

late final KeyPurpose _regtest;

RecoveryLobbyState _state({required bool finished}) => RecoveryLobbyState(
  metadata: RecoveryChannelMetadata(
    keyName: 'Test wallet',
    purpose: _regtest,
    thresholdHint: 2,
  ),
  leader: _pk(2),
  participants: {
    _pk(1): RecoveryParticipantInfo(
      pubkey: _pk(1),
      joinedAtSecs: 1,
      postedShares: const [],
      left: false,
    ),
  },
  shares: const [],
  currentRecovery: null,
  finished: finished
      ? FinishedRecovery(accessStructureRef: _asref(), shareRefs: [_eid(1)])
      : null,
  cancelled: false,
  tooManyShares: false,
);

void main() {
  setUpAll(() async {
    final repoRoot = Directory.current.parent.path;
    final release = Directory('$repoRoot/target/release').existsSync();
    await RustLib.init(
      externalLibrary: await loadExternalLibrary(
        ExternalLibraryLoaderConfig(
          stem: 'rust_lib_frostsnapp',
          ioDirectory: '$repoRoot/target/${release ? 'release' : 'debug'}/',
          webPrefix: null,
        ),
      ),
    );
    _regtest = keyPurposeBitcoin(network: BitcoinNetwork.regtest);
  });

  testWidgets(
    'a finish that lands while our share is being posted still lets us save',
    (tester) async {
      final handle = _FakeHandle();
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: RemoteRecoveryPage.joined(
              coord: _FakeCoordinator(),
              nostrClient: _FakeNostrClient(),
              handle: handle,
              encryptionKey: SymmetricKey(field0: U8Array32(Uint8List(32))),
              pickShare: (_) async =>
                  RemoteShareResultDeviceShare(share: _FakeRecoverShare()),
            ),
          ),
        ),
      );
      handle.states.add(
        RecoveryLobbySnapshot(
          state: _state(finished: false),
          members: const [],
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Load key share'));
      await tester.pump();
      // The leader finishes while our post is still on its way.
      handle.states.add(
        RecoveryLobbySnapshot(state: _state(finished: true), members: const []),
      );
      await tester.pump();
      // The save check waits for the post instead of refusing the wallet.
      expect(find.textContaining("can't be saved"), findsNothing);
      expect(find.text('Save wallet'), findsNothing);

      handle.postLanded.complete();
      await tester.pumpAndSettle();

      expect(find.textContaining("can't be saved"), findsNothing);
      expect(find.text('Save wallet'), findsOneWidget);
    },
  );

  testWidgets(
    "a post that fails after the finish shows why the wallet can't be saved",
    (tester) async {
      final handle = _FakeHandle()
        ..postFailure = StateError('no relay accepted the post');
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: RemoteRecoveryPage.joined(
              coord: _FakeCoordinator(),
              nostrClient: _FakeNostrClient(),
              handle: handle,
              encryptionKey: SymmetricKey(field0: U8Array32(Uint8List(32))),
              pickShare: (_) async =>
                  RemoteShareResultDeviceShare(share: _FakeRecoverShare()),
            ),
          ),
        ),
      );
      handle.states.add(
        RecoveryLobbySnapshot(
          state: _state(finished: false),
          members: const [],
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Load key share'));
      await tester.pump();
      handle.states.add(
        RecoveryLobbySnapshot(state: _state(finished: true), members: const []),
      );
      await tester.pump();
      expect(find.textContaining("can't be saved"), findsNothing);

      handle.postLanded.complete();
      await tester.pumpAndSettle();

      expect(find.textContaining("can't be saved"), findsWidgets);
      expect(find.text('Save wallet'), findsNothing);
    },
  );

  testWidgets(
    'save stays hidden from picking a new share until its post settles',
    (tester) async {
      // An earlier post of ours counts, so a finish shows Save at once.
      final handle = _FakeHandle()..posted = true;
      final picked = Completer<RemoteShareResult?>();
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: RemoteRecoveryPage.joined(
              coord: _FakeCoordinator(),
              nostrClient: _FakeNostrClient(),
              handle: handle,
              encryptionKey: SymmetricKey(field0: U8Array32(Uint8List(32))),
              pickShare: (_) => picked.future,
            ),
          ),
        ),
      );
      handle.states.add(
        RecoveryLobbySnapshot(
          state: _state(finished: false),
          members: const [],
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Load key share'));
      await tester.pump();
      // The leader finishes while the user is still picking a share.
      handle.states.add(
        RecoveryLobbySnapshot(state: _state(finished: true), members: const []),
      );
      await tester.pump();
      expect(find.text('Save wallet'), findsOneWidget);

      picked.complete(RemoteShareResultDeviceShare(share: _FakeRecoverShare()));
      await tester.pump();
      expect(find.text('Save wallet'), findsNothing);

      handle.postLanded.complete();
      await tester.pumpAndSettle();
      expect(find.text('Save wallet'), findsOneWidget);
    },
  );

  testWidgets(
    'a finish that lands before a picked share starts posting keeps save hidden',
    (tester) async {
      // An earlier post of ours counts, but the user has just picked a new share.
      final handle = _FakeHandle()
        ..posted = true
        ..postStarts = Completer<void>();
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: RemoteRecoveryPage.joined(
              coord: _FakeCoordinator(),
              nostrClient: _FakeNostrClient(),
              handle: handle,
              encryptionKey: SymmetricKey(field0: U8Array32(Uint8List(32))),
              pickShare: (_) async =>
                  RemoteShareResultDeviceShare(share: _FakeRecoverShare()),
            ),
          ),
        ),
      );
      handle.states.add(
        RecoveryLobbySnapshot(
          state: _state(finished: false),
          members: const [],
        ),
      );
      await tester.pumpAndSettle();

      await tester.tap(find.text('Load key share'));
      await tester.pump();
      handle.states.add(
        RecoveryLobbySnapshot(state: _state(finished: true), members: const []),
      );
      await tester.pump();
      expect(find.text('Save wallet'), findsNothing);

      handle.postStarts!.complete();
      await tester.pump();
      expect(find.text('Save wallet'), findsNothing);

      handle.postLanded.complete();
      await tester.pumpAndSettle();
      expect(find.text('Save wallet'), findsOneWidget);
    },
  );

  testWidgets(
    'a failed finish that comes right after its state shows the mismatch card',
    (tester) async {
      final handle = _FakeHandle();
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: RemoteRecoveryPage.joined(
              coord: _FakeCoordinator(),
              nostrClient: _FakeNostrClient(),
              handle: handle,
              encryptionKey: SymmetricKey(field0: U8Array32(Uint8List(32))),
            ),
          ),
        ),
      );
      // The library sends the state first and the failure right after it.
      handle.states.add(
        RecoveryLobbySnapshot(
          state: _state(finished: false),
          members: const [],
        ),
      );
      handle.finishFailed.add(true);
      await tester.pump();
      await tester.pump();
      expect(find.text("Finish doesn't match"), findsOneWidget);

      handle.finishFailed.add(false);
      await tester.pump();
      await tester.pump();
      expect(find.text("Finish doesn't match"), findsNothing);
    },
  );

  testWidgets('a recovery whose leader is someone else stops with an error', (
    tester,
  ) async {
    final handle = _FakeHandle();
    await tester.pumpWidget(
      MaterialApp(
        home: Scaffold(
          body: RemoteRecoveryPage.joined(
            coord: _FakeCoordinator(),
            nostrClient: _FakeNostrClient(),
            handle: handle,
            encryptionKey: SymmetricKey(field0: U8Array32(Uint8List(32))),
            joinedAsLeader: true,
          ),
        ),
      ),
    );
    // `_state` names `_pk(2)` as the leader while this app is `_pk(1)`.
    handle.states.add(
      RecoveryLobbySnapshot(state: _state(finished: false), members: const []),
    );
    for (var i = 0; i < 5; i++) {
      await tester.pump(const Duration(milliseconds: 100));
    }

    expect(find.text('Recovery taken over'), findsOneWidget);
    expect(handle.closed, isTrue);
  });
}
