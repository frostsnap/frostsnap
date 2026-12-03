import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/sign_message.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/broadcast.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/device_colors.dart';
import 'package:frostsnap/src/rust/api/signer_selection.dart';
import 'package:frostsnap/src/rust/api/transaction.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/lib.dart';

U8Array32 _bytes(int byte) => U8Array32(Uint8List(32)..fillRange(0, 32, byte));

final _session = SignSessionId(field0: _bytes(1));
final _accessStructureRef = AccessStructureRef(
  keyId: KeyId(field0: _bytes(2)),
  accessStructureId: AccessStructureId(field0: _bytes(3)),
);

SigningState _state({String? aborted}) => SigningState(
  sessionId: _session,
  gotShares: const [],
  neededFrom: const [],
  aborted: aborted,
  connectedButNeedRequest: const [],
);

class _FakeBroadcast implements BehaviorBroadcastSigningState {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeBcast extends SigningStateBcast {
  _FakeBcast(this.states) : super(field0: _FakeBroadcast());

  final Stream<SigningState> states;

  @override
  Stream<SigningState> watch() => states;
}

class _FakeHandle implements SigningSessionHandle {
  final states = StreamController<SigningState>.broadcast();
  var cancelled = 0;

  @override
  SigningStateBcast subState() => _FakeBcast(states.stream);

  @override
  SignSessionId sessionId() => _session;

  @override
  void cancel() => cancelled++;

  @override
  void dispose() {}

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeUnitBcast extends UnitBcast {
  _FakeUnitBcast() : super(field0: _FakeOpaqueBroadcast());

  @override
  Stream<void> watch() => const Stream.empty();
}

class _FakeOpaqueBroadcast implements Broadcast {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeSelection implements SignerSelection {
  @override
  UnitBcast changes() => _FakeUnitBcast();

  @override
  int threshold() => 1;

  @override
  int remaining() => 0;

  @override
  List<SignerRow> rows() => const [];

  @override
  List<DeviceId> selected() => const [];

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeAccessStructure implements AccessStructure {
  @override
  AccessStructureRef accessStructureRef() => _accessStructureRef;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeFrostKey implements FrostKey {
  @override
  List<AccessStructure> accessStructures() => [_FakeAccessStructure()];

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeCoordinator implements Coordinator {
  final forgotten = <SignSessionId>[];
  final starts = <Completer<SigningSessionHandle>>[];

  @override
  SignerSelection signerSelection({required AccessStructure accessStructure}) =>
      _FakeSelection();

  @override
  Future<SigningSessionHandle> startSigning({
    required AccessStructureRef accessStructureRef,
    required List<DeviceId> devices,
    required String message,
  }) {
    final start = Completer<SigningSessionHandle>();
    starts.add(start);
    return start.future;
  }

  @override
  Stream<DeviceListUpdate> subDeviceEvents() => Stream.value(
    const DeviceListUpdate(
      changes: [],
      state: DeviceListState(
        devices: [],
        unlisted: [],
        busyPorts: [],
        stateId: 0,
      ),
    ),
  );

  @override
  ActiveSignSession? activeSigningSession({required SignSessionId sessionId}) =>
      null;

  @override
  Future<void> cancelSignSession({required SignSessionId ssid}) async =>
      forgotten.add(ssid);

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

final _coordinator = _FakeCoordinator();

// A record, so awaiting the dialog's opening doesn't also await its result.
Future<({Future<List<EncodedSignature>?> result})> _show(
  WidgetTester tester,
  _FakeHandle handle,
) async {
  late BuildContext home;
  await tester.pumpWidget(
    MaterialApp(
      home: Builder(
        builder: (context) {
          home = context;
          return const SizedBox();
        },
      ),
    ),
  );
  final result = showSigningProgressDialog(
    home,
    handle,
    _accessStructureRef,
    const Text('message'),
  );
  handle.states.add(_state());
  await _settle(tester);
  return (result: result);
}

// The progress list spins while it waits on streams, so it never settles. Cancelling a stream
// subscription completes on a real event-loop turn, which fake time alone never takes.
Future<void> _settle(WidgetTester tester) async {
  for (var i = 0; i < 10; i++) {
    await tester.pump(const Duration(milliseconds: 100));
    await tester.runAsync(() => Future<void>.delayed(Duration.zero));
  }
}

/// Opens a page holding the form over a home route and types a message, so Submit is ready.
Future<void> _openForm(WidgetTester tester) async {
  late BuildContext home;
  await tester.pumpWidget(
    MaterialApp(
      home: Builder(
        builder: (context) {
          home = context;
          return const SizedBox();
        },
      ),
    ),
  );
  Navigator.of(home).push(
    MaterialPageRoute<void>(
      builder: (_) =>
          Scaffold(body: SignMessageForm(frostKey: _FakeFrostKey())),
    ),
  );
  await _settle(tester);
  await tester.enterText(find.byType(TextField), 'hello');
  await tester.pump();
}

void main() {
  setUpAll(() {
    coord = _coordinator;
    caseAccentSource = (devices: const Stream.empty(), recorded: (_) => null);
  });
  setUp(() {
    _coordinator.forgotten.clear();
    _coordinator.starts.clear();
  });

  testWidgets('a second press before the next frame starts no second session', (
    tester,
  ) async {
    await _openForm(tester);

    await tester.tap(find.text('Submit'));
    await tester.tap(find.text('Submit'));

    expect(_coordinator.starts, hasLength(1));
  });

  testWidgets(
    'a start that lands while the form is leaving discards its session',
    (tester) async {
      await _openForm(tester);
      await tester.tap(find.text('Submit'));
      Navigator.of(tester.element(find.byType(SignMessageForm))).pop();
      await tester.pump(const Duration(milliseconds: 50));
      expect(find.byType(SignMessageForm), findsOneWidget);

      final handle = _FakeHandle();
      _coordinator.starts.single.complete(handle);
      await _settle(tester);

      expect(handle.cancelled, 1);
      expect(_coordinator.forgotten, [_session]);
      expect(find.text('plug in each device'), findsNothing);
    },
  );

  testWidgets(
    'an abort from elsewhere closes the dialog and keeps the session',
    (tester) async {
      final handle = _FakeHandle();
      final (:result) = await _show(tester, handle);

      handle.states.add(_state(aborted: 'cancelled'));
      await _settle(tester);

      expect(await result, isNull);
      expect(handle.cancelled, 1);
      expect(_coordinator.forgotten, isEmpty);
    },
  );

  testWidgets('dismissing the dialog discards its session', (tester) async {
    final handle = _FakeHandle();
    final (:result) = await _show(tester, handle);

    await tester.tap(find.byIcon(Icons.close));
    await _settle(tester);

    expect(await result, isNull);
    expect(handle.cancelled, 1);
    expect(_coordinator.forgotten, [_session]);
  });
}
