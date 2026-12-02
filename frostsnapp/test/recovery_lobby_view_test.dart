import 'dart:io';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show ExternalLibraryLoaderConfig;
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/recovery/remote_recovery_lobby_page.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/nostr/remote_keygen.dart'
    show DeviceKind;
import 'package:frostsnap/src/rust/api/nostr/remote_recovery.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';

// Widget test drives `RecoveryLobbyView` directly. The pure-UI
// widget is kept separate from `RemoteRecoveryPage` precisely so
// the state → UI mapping can be tested without a live
// `RemoteRecoveryLobbyHandle` (a RustOpaqueInterface).
//
// Loads the real Rust library once so it can construct opaque
// values like `KeyPurpose` via `keyPurposeBitcoin`. Only
// NostrProfile.displayName-populated participants are used so
// `PublicKey.toNpub()` (which would also require the FFI) never
// gets called by `_ParticipantRow._displayName` — but the FFI is
// there if that path ever fires.
//
// The `shares` list is left empty in every test case: no test
// asserts against share-list rendering, and `ObservedShare`
// requires an opaque `ShareImage` we can't cheaply build outside
// a full recovery flow. Progress derives from
// `state.currentRecovery` + `state.shares.length` — a length of 0
// still exercises the "waiting for shares" branch cleanly.

PublicKey _pk(int seed) {
  final bytes = Uint8List(32);
  for (var i = 0; i < 32; i++) {
    bytes[i] = seed;
  }
  return PublicKey(field0: U8Array32(bytes));
}

EventId _eid(int seed) {
  final bytes = Uint8List(32);
  for (var i = 0; i < 32; i++) {
    bytes[i] = seed;
  }
  return EventId(field0: U8Array32(bytes));
}

AccessStructureRef _asref() => AccessStructureRef(
  keyId: KeyId(field0: U8Array32(Uint8List(32))),
  accessStructureId: AccessStructureId(field0: U8Array32(Uint8List(32))),
);

late final KeyPurpose _bitcoinRegtest;

RecoveryChannelMetadata _meta() => RecoveryChannelMetadata(
  keyName: 'Test wallet',
  purpose: _bitcoinRegtest,
  thresholdHint: 2,
);

NostrProfile _profile(String displayName) =>
    NostrProfile(displayName: displayName);

RecoveryParticipantInfo _participant({
  required int seed,
  List<EventId> posted = const [],
  bool left = false,
}) => RecoveryParticipantInfo(
  pubkey: _pk(seed),
  joinedAtSecs: seed,
  postedShares: posted,
  left: left,
);

GroupMember _member(int seed, String name) =>
    GroupMember(pubkey: _pk(seed), profile: _profile(name));

RecoveryLobbySnapshot _snap(
  RecoveryLobbyState state, {
  List<GroupMember> members = const [],
}) => RecoveryLobbySnapshot(state: state, members: members);

class _FakeShareImage implements ShareImage {
  @override
  void dispose() {}

  @override
  bool get isDisposed => false;
}

ObservedShare _observedShare({
  required int eid,
  required int author,
  required String deviceName,
}) => ObservedShare(
  eventId: _eid(eid),
  author: _pk(author),
  post: SharePost(
    deviceId: DeviceId(field0: U8Array33(Uint8List(33))),
    deviceName: deviceName,
    deviceKind: DeviceKind.frostsnap,
    shareImage: _FakeShareImage(),
    needsConsolidation: true,
  ),
);

// Scaffold stands in for the Material surface MaybeFullscreenDialog
// provides in production (Chip/ListTile require a Material ancestor).
Widget _wrap(Widget child) => MaterialApp(home: Scaffold(body: child));

/// Matches both `FilledButton` and `FilledButton.icon` (`_FilledButtonWithIcon`).
Finder _filledButtonWithText(String text) => find.ancestor(
  of: find.text(text),
  matching: find.bySubtype<FilledButton>(),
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
    _bitcoinRegtest = keyPurposeBitcoin(network: BitcoinNetwork.regtest);
  });

  final me = _pk(0x11);
  final peer1 = _pk(0x22);
  final peer2 = _pk(0x33);

  testWidgets('empty state shows loading indicator', (tester) async {
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: null,
          isLeader: true,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    expect(find.byType(CircularProgressIndicator), findsOneWidget);
  });

  testWidgets('leader who posted sees disabled Waiting-for-key-shares', (
    tester,
  ) async {
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x11),
      participants: {
        me: _participant(seed: 0x11, posted: [_eid(1)]),
      },
      shares: const [],
      currentRecovery: null,
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: true,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    final button = tester.widget<FilledButton>(
      _filledButtonWithText('Waiting for key shares'),
    );
    expect(button.onPressed, isNull);
    expect(find.text('Recover'), findsNothing);
  });

  testWidgets('leader Recover enables when currentRecovery is present', (
    tester,
  ) async {
    var pressed = 0;
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x11),
      participants: {
        me: _participant(seed: 0x11, posted: [_eid(1)]),
        peer1: _participant(seed: 0x22, posted: [_eid(2)]),
        peer2: _participant(seed: 0x33, posted: [_eid(3)]),
      },
      shares: const [],
      currentRecovery: RecoveredKey(
        accessStructureRef: _asref(),
        winningShareRefs: [_eid(1), _eid(2), _eid(3)],
      ),
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: true,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {
            pressed += 1;
          },
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    final button = tester.widget<FilledButton>(
      _filledButtonWithText('Recover'),
    );
    expect(button.onPressed, isNotNull);
    await tester.tap(_filledButtonWithText('Recover'));
    await tester.pump();
    expect(pressed, 1);
  });

  RecoveryLobbyState finishState({
    PendingFinish? pendingFinish,
    bool finished = false,
    bool tooManyShares = false,
    bool recoveryFound = true,
  }) => RecoveryLobbyState(
    metadata: _meta(),
    leader: _pk(0x11),
    participants: {
      me: _participant(seed: 0x11, posted: [_eid(1)]),
    },
    shares: const [],
    currentRecovery: recoveryFound
        ? RecoveredKey(
            accessStructureRef: _asref(),
            winningShareRefs: [_eid(1)],
          )
        : null,
    finished: finished
        ? FinishedRecovery(accessStructureRef: _asref(), shareRefs: [_eid(1)])
        : null,
    cancelled: false,
    tooManyShares: tooManyShares,
    pendingFinish: pendingFinish,
  );

  Widget finishView(
    RecoveryLobbyState state, {
    bool isLeader = true,
    bool finishFailed = false,
    Future<void> Function()? onFinish,
  }) => _wrap(
    RecoveryLobbyView(
      snapshot: _snap(state),
      isLeader: isLeader,
      myPubkey: isLeader ? me : peer1,
      inviteLink: 'frostsnap://recovery/deadbeef',
      finishing: false,
      persisting: false,
      error: null,
      recoveredRef: null,
      finishFailed: finishFailed,
      onFinish: onFinish ?? () async {},
      onCancel: () async {},
      onLeave: () async {},
    ),
  );

  testWidgets(
    'waiting card shows missing shares and disables the leader button',
    (tester) async {
      final pending = PendingFinish(missing: 2, total: 3, gaveUp: false);
      await tester.pumpWidget(finishView(finishState(pendingFinish: pending)));

      expect(find.text('Finishing recovery'), findsOneWidget);
      expect(
        find.text('Waiting for 2 of 3 key shares from the relays.'),
        findsOneWidget,
      );
      final button = tester.widget<FilledButton>(
        _filledButtonWithText('Finishing…'),
      );
      expect(button.onPressed, isNull);
      expect(find.text('Recover'), findsNothing);
      expect(find.text('Cancel lobby'), findsOneWidget);

      final one = PendingFinish(missing: 1, total: 1, gaveUp: false);
      await tester.pumpWidget(finishView(finishState(pendingFinish: one)));
      expect(
        find.text('Waiting for 1 of 1 key share from the relays.'),
        findsOneWidget,
      );
    },
  );

  testWidgets('gave-up card keeps Recover enabled for the leader', (
    tester,
  ) async {
    var pressed = 0;
    final pending = PendingFinish(missing: 1, total: 2, gaveUp: true);
    await tester.pumpWidget(
      finishView(
        finishState(pendingFinish: pending),
        onFinish: () async => pressed++,
      ),
    );

    expect(find.text('Key shares missing'), findsOneWidget);
    expect(
      find.text(
        "Frostsnap couldn't find 1 of the key shares the leader picked. "
        'Tap Recover to try again.',
      ),
      findsOneWidget,
    );
    await tester.tap(_filledButtonWithText('Recover'));
    await tester.pump();
    expect(pressed, 1);

    await tester.pumpWidget(
      finishView(finishState(pendingFinish: pending), isLeader: false),
    );
    expect(find.textContaining('Ask the leader to try again.'), findsOneWidget);
  });

  testWidgets('invalid card asks the joiner to wait for the leader', (
    tester,
  ) async {
    await tester.pumpWidget(
      finishView(finishState(), isLeader: false, finishFailed: true),
    );
    expect(find.text("Finish doesn't match"), findsOneWidget);
    expect(
      find.text(
        "The leader's finish message doesn't match the posted shares. "
        'Ask the leader to try again.',
      ),
      findsOneWidget,
    );

    await tester.pumpWidget(finishView(finishState(), finishFailed: true));
    expect(find.textContaining('Tap Recover to try again.'), findsOneWidget);
    final button = tester.widget<FilledButton>(
      _filledButtonWithText('Recover'),
    );
    expect(button.onPressed, isNotNull);
  });

  testWidgets('late Finished clears the error card', (tester) async {
    final gaveUp = PendingFinish(missing: 1, total: 2, gaveUp: true);
    await tester.pumpWidget(
      finishView(finishState(pendingFinish: gaveUp), finishFailed: true),
    );
    expect(find.text('Key shares missing'), findsOneWidget);

    await tester.pumpWidget(
      finishView(finishState(finished: true), finishFailed: true),
    );
    expect(find.text('Key shares missing'), findsNothing);
    expect(find.text("Finish doesn't match"), findsNothing);
    expect(find.text('Finishing recovery'), findsNothing);
  });

  testWidgets('a lobby with too many shares to search says so', (tester) async {
    await tester.pumpWidget(
      finishView(finishState(tooManyShares: true, recoveryFound: false)),
    );
    expect(find.text('Too many key shares'), findsOneWidget);
    expect(
      find.textContaining(
        "start a new recovery and send its link only to the wallet's members",
      ),
      findsOneWidget,
    );

    await tester.pumpWidget(finishView(finishState(tooManyShares: true)));
    expect(find.text('Too many key shares'), findsNothing);
  });

  testWidgets('finished + persisting shows saving banner', (tester) async {
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x11),
      participants: {me: _participant(seed: 0x11)},
      shares: const [],
      currentRecovery: null,
      finished: FinishedRecovery(
        accessStructureRef: _asref(),
        shareRefs: [_eid(1)],
      ),
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: true,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: true,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    // Terminal state: the phase-aware primary disappears — the
    // banner carries the story and Close is the only exit.
    expect(find.text('Recover'), findsNothing);
    expect(find.text('Load key share'), findsNothing);
    expect(find.textContaining('Saving wallet'), findsOneWidget);
  });

  testWidgets('recovered state shows Recovered banner', (tester) async {
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x11),
      participants: {me: _participant(seed: 0x11)},
      shares: const [],
      currentRecovery: null,
      finished: FinishedRecovery(
        accessStructureRef: _asref(),
        shareRefs: [_eid(1)],
      ),
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: false,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: _asref(),
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    expect(find.textContaining('Recovered'), findsOneWidget);
  });

  testWidgets('cancelled state shows cancellation notice', (tester) async {
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x11),
      participants: {me: _participant(seed: 0x11)},
      shares: const [],
      currentRecovery: null,
      finished: null,
      cancelled: true,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: false,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    expect(find.text('The leader cancelled this recovery.'), findsOneWidget);
    // Nothing left to announce on a cancelled lobby — plain Close,
    // no Leave.
    expect(find.text('Close'), findsOneWidget);
    expect(find.text('Leave lobby'), findsNothing);

    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: false,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          cancelReason: RecoveryCancelReason.malformedMetadata,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    expect(
      find.text(
        "The leader's lobby details can't be read, so this recovery stopped.",
      ),
      findsOneWidget,
    );
  });

  testWidgets('joiner Leave lobby publishes leave via onLeave', (tester) async {
    var leaves = 0;
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x11),
      participants: {me: _participant(seed: 0x11)},
      shares: const [],
      currentRecovery: null,
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: false,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {
            leaves += 1;
          },
        ),
      ),
    );
    // Joiners must announce their exit, not silently close.
    expect(find.text('Close'), findsNothing);
    await tester.tap(find.text('Leave lobby'));
    await tester.pump();
    expect(leaves, 1);
  });

  testWidgets('leader footer offers Cancel lobby, not Leave', (tester) async {
    var cancels = 0;
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x11),
      participants: {me: _participant(seed: 0x11)},
      shares: const [],
      currentRecovery: null,
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: true,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {
            cancels += 1;
          },
          onLeave: () async {},
        ),
      ),
    );
    expect(find.text('Leave lobby'), findsNothing);
    await tester.tap(find.text('Cancel lobby'));
    await tester.pump();
    expect(cancels, 1);
  });

  testWidgets('posted key shares list their device names', (tester) async {
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x11),
      participants: {
        me: _participant(seed: 0x11, posted: [_eid(1), _eid(2)]),
      },
      shares: [
        _observedShare(eid: 1, author: 0x11, deviceName: 'kitchen frostsnap'),
        _observedShare(eid: 2, author: 0x11, deviceName: 'office frostsnap'),
      ],
      currentRecovery: null,
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: true,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    // Key shares live behind the card's chevron (keygen style) —
    // tapping the row expands the list. (AnimatedCrossFade keeps the
    // hidden child in the tree, so we assert presence post-expand
    // rather than absence pre-expand.)
    await tester.tap(find.text('You'));
    await tester.pumpAndSettle();
    expect(find.text('kitchen frostsnap'), findsOneWidget);
    expect(find.text('office frostsnap'), findsOneWidget);
    expect(find.byType(Chip), findsNothing);
  });

  testWidgets(
    'peer without profile falls back to short pubkey, not full npub',
    (tester) async {
      final state = RecoveryLobbyState(
        metadata: _meta(),
        leader: _pk(0x11),
        participants: {peer1: _participant(seed: 0x22)},
        shares: const [],
        currentRecovery: null,
        finished: null,
        cancelled: false,
        tooManyShares: false,
      );
      await tester.pumpWidget(
        _wrap(
          RecoveryLobbyView(
            snapshot: _snap(state),
            isLeader: false,
            myPubkey: me,
            inviteLink: 'frostsnap://recovery/deadbeef',
            finishing: false,
            persisting: false,
            error: null,
            recoveredRef: null,
            onFinish: () async {},
            onCancel: () async {},
            onLeave: () async {},
          ),
        ),
      );
      // 0x22 repeated = '222222…'; the row shows a short plain-language label
      // instead of an unreadable full npub string.
      expect(find.text('Participant 222222'), findsOneWidget);
      expect(find.textContaining('npub1'), findsNothing);
    },
  );

  testWidgets('unposted participant gets Load key share primary', (
    tester,
  ) async {
    var loads = 0;
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x22),
      participants: {me: _participant(seed: 0x11)},
      shares: const [],
      currentRecovery: null,
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: false,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
          onLoadShare: () async {
            loads += 1;
          },
        ),
      ),
    );
    await tester.tap(_filledButtonWithText('Load key share'));
    await tester.pump();
    expect(loads, 1);
  });

  testWidgets('posted joiner waits; own card offers + for another share', (
    tester,
  ) async {
    var loads = 0;
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x22),
      participants: {
        me: _participant(seed: 0x11, posted: [_eid(1)]),
      },
      shares: const [],
      currentRecovery: null,
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: false,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
          onLoadShare: () async {
            loads += 1;
          },
        ),
      ),
    );
    // Footer flips to a disabled wait once you've contributed…
    final waiting = tester.widget<FilledButton>(
      find.widgetWithText(FilledButton, 'Waiting for recovery'),
    );
    expect(waiting.onPressed, isNull);
    // …and posting ANOTHER share moves onto your own card (keygen's
    // edit-pencil placement).
    await tester.tap(find.byTooltip('Load another key share'));
    await tester.pump();
    expect(loads, 1);
  });

  testWidgets('leader row wears the Leader badge', (tester) async {
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x22),
      participants: {
        me: _participant(seed: 0x11),
        peer1: _participant(seed: 0x22),
      },
      shares: const [],
      currentRecovery: null,
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: false,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    expect(find.byTooltip('Leader'), findsOneWidget);
  });

  testWidgets('names resolve from the snapshot member block', (tester) async {
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x11),
      participants: {
        me: _participant(seed: 0x11),
        peer1: _participant(seed: 0x22),
      },
      shares: const [],
      currentRecovery: null,
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(
            state,
            members: [_member(0x11, 'floyd2'), _member(0x22, 'floyd')],
          ),
          isLeader: false,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    // Names come from the runner-owned member block on the snapshot —
    // the walkthrough bug (joiners seeing pubkeys) is structurally
    // impossible now that the lobby fold never carries profiles.
    expect(find.text('floyd2 (You)'), findsOneWidget);
    expect(find.text('floyd'), findsOneWidget);
  });

  testWidgets('self shows You even without any profile', (tester) async {
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x11),
      participants: {me: _participant(seed: 0x11)},
      shares: const [],
      currentRecovery: null,
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: false,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    // No NostrContext in the test tree, so the identity-name path is
    // unavailable — but self must never render as a pubkey.
    expect(find.text('You'), findsOneWidget);
  });

  testWidgets('displays wallet check code when recovery is available', (
    tester,
  ) async {
    final asIdBytes = Uint8List(32);
    asIdBytes[0] = 0x1A;
    asIdBytes[1] = 0x2B;
    asIdBytes[2] = 0x3C;
    asIdBytes[3] = 0x4D;
    final asRef = AccessStructureRef(
      keyId: KeyId(field0: U8Array32(Uint8List(32))),
      accessStructureId: AccessStructureId(field0: U8Array32(asIdBytes)),
    );
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x11),
      participants: {
        me: _participant(seed: 0x11, posted: [_eid(1)]),
      },
      shares: const [],
      currentRecovery: RecoveredKey(
        accessStructureRef: asRef,
        winningShareRefs: [_eid(1)],
      ),
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: true,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
        ),
      ),
    );
    expect(find.text('Wallet check code: 1A2B-3C4D'), findsOneWidget);
  });

  RecoveryLobbyState finishedState() => RecoveryLobbyState(
    metadata: _meta(),
    leader: _pk(0x22),
    participants: {
      me: _participant(seed: 0x11, posted: [_eid(1)]),
      peer1: _participant(seed: 0x22, posted: [_eid(2)]),
    },
    shares: [
      _observedShare(eid: 1, author: 0x11, deviceName: 'kitchen frostsnap'),
      _observedShare(eid: 2, author: 0x22, deviceName: 'peer frostsnap'),
    ],
    currentRecovery: null,
    finished: FinishedRecovery(
      accessStructureRef: _asref(),
      shareRefs: [_eid(1), _eid(2)],
    ),
    cancelled: false,
    tooManyShares: false,
  );

  RecoveryLobbyView finishedView({
    required Future<void> Function() onSave,
    String? blockedReason,
  }) => RecoveryLobbyView(
    snapshot: _snap(finishedState()),
    isLeader: false,
    myPubkey: me,
    inviteLink: 'frostsnap://recovery/deadbeef',
    finishing: false,
    persisting: false,
    error: null,
    recoveredRef: null,
    onFinish: () async {},
    onCancel: () async {},
    onLeave: () async {},
    onSave: onSave,
    sharesToSave: [finishedState().shares.first.post],
    saveBlockedReason: blockedReason,
  );

  testWidgets('a finished recovery is saved only when the user taps Save', (
    tester,
  ) async {
    var saves = 0;
    await tester.pumpWidget(_wrap(finishedView(onSave: () async => saves++)));
    await tester.pumpAndSettle();

    expect(saves, 0, reason: 'finishing must not save on its own');
    expect(find.textContaining('Check the wallet code'), findsOneWidget);
    expect(find.textContaining('kitchen frostsnap.'), findsOneWidget);

    await tester.tap(_filledButtonWithText('Save wallet'));
    await tester.pump();
    expect(saves, 1);
  });

  testWidgets(
    'a recovery that must not be saved shows why and offers no Save',
    (tester) async {
      await tester.pumpWidget(
        _wrap(
          finishedView(
            onSave: () async => fail('a blocked recovery must not be saved'),
            blockedReason:
                'kitchen frostsnap holds a share of a different wallet',
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.textContaining("can't be saved"), findsOneWidget);
      expect(find.textContaining('different wallet'), findsOneWidget);
      expect(_filledButtonWithText('Save wallet'), findsNothing);
    },
  );

  testWidgets('a failed save keeps Save so the user can try again', (
    tester,
  ) async {
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(finishedState()),
          isLeader: false,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: 'database is locked',
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
          onSave: () async {},
          sharesToSave: const [],
        ),
      ),
    );
    await tester.pumpAndSettle();

    expect(find.text('database is locked'), findsOneWidget);
    expect(_filledButtonWithText('Save wallet'), findsOneWidget);
  });

  testWidgets('a share replayed from another session still asks for a share', (
    tester,
  ) async {
    final state = RecoveryLobbyState(
      metadata: _meta(),
      leader: _pk(0x22),
      participants: {
        me: _participant(seed: 0x11, posted: [_eid(1)]),
        peer1: _participant(seed: 0x22),
      },
      shares: [
        _observedShare(eid: 1, author: 0x11, deviceName: 'kitchen frostsnap'),
      ],
      currentRecovery: null,
      finished: null,
      cancelled: false,
      tooManyShares: false,
    );
    await tester.pumpWidget(
      _wrap(
        RecoveryLobbyView(
          snapshot: _snap(state),
          isLeader: false,
          myPubkey: me,
          inviteLink: 'frostsnap://recovery/deadbeef',
          finishing: false,
          persisting: false,
          error: null,
          recoveredRef: null,
          onFinish: () async {},
          onCancel: () async {},
          onLeave: () async {},
          onLoadShare: () async {},
          postedThisSession: false,
        ),
      ),
    );
    await tester.pumpAndSettle();
    expect(_filledButtonWithText('Load key share'), findsOneWidget);
  });
}
