import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/nostr_chat/nostr_signing_page.dart';
import 'package:frostsnap/nostr_chat/signing_card.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/broadcast.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/lib.dart';

// Drives `NostrSigningPage` with a fake coordinator and channel, so the page's own handling of a
// round that changes under it runs.

U8Array32 _bytes(int byte) => U8Array32(Uint8List(32)..fillRange(0, 32, byte));

PublicKey _pk(int seed) => PublicKey(field0: _bytes(seed));

EventId _eid(int seed) => EventId(field0: _bytes(seed));

final _me = _pk(1);
final _peer = _pk(2);
final _myDevice = DeviceId(field0: U8Array33(Uint8List(33)..[0] = 7));
final _accessStructureRef = AccessStructureRef(
  keyId: KeyId(field0: _bytes(3)),
  accessStructureId: AccessStructureId(field0: _bytes(4)),
);

const _roundChangedText = 'must start again';

class _Fake {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _Binonces extends _Fake implements ParticipantBinonces {
  _Binonces(this.shareIndex);

  final int shareIndex;
}

class _Shares extends _Fake implements ParticipantSignatureShares {}

class _Task extends _Fake implements WireSignTask {}

class _Seal extends _Fake implements SealedSigningData {
  @override
  Uint32List signerShareIndices() => Uint32List.fromList([1, 2]);

  @override
  bool verifySignatureShares({required ParticipantSignatureShares shares}) =>
      true;

  @override
  List<ParticipantBinonces> binonces() => [_Binonces(1), _Binonces(2)];

  @override
  RemoteSignRandomness randomness() => RemoteSignRandomness(field0: _bytes(5));
}

class _FakeBroadcast extends _Fake implements BehaviorBroadcastSigningState {}

class _Bcast extends SigningStateBcast {
  _Bcast(this.states) : super(field0: _FakeBroadcast());

  final Stream<SigningState> states;

  @override
  Stream<SigningState> watch() => states;
}

class _Session extends _Fake implements SigningSessionHandle {
  final states = StreamController<SigningState>.broadcast();
  var cancelled = 0;

  @override
  SigningStateBcast subState() => _Bcast(states.stream);

  @override
  void cancel() => cancelled++;
}

class _AccessStructure extends _Fake implements AccessStructure {
  @override
  List<DeviceId> devices() => [_myDevice];

  @override
  int? getDeviceShortShareIndex({required DeviceId deviceId}) =>
      deviceId == _myDevice ? 1 : null;
}

class _Channel extends _Fake implements ChannelHandle {
  /// The first byte of each offer id a partial was sent for.
  final sentFor = <List<int>>[];

  @override
  Future<EventId> sendSignPartial({
    required EventId requestId,
    required List<EventId> offerSubset,
    required ParticipantSignatureShares shares,
  }) async {
    sentFor.add([for (final id in offerSubset) id.field0[0]]);
    return _eid(99);
  }
}

class _Coordinator extends _Fake implements Coordinator {
  var completed = <(DeviceId, ParticipantSignatureShares)>[];
  final sessions = <_Session>[];

  @override
  Stream<DeviceListUpdate> subDeviceEvents() => Stream.value(
    const DeviceListUpdate(
      changes: [],
      state: DeviceListState(devices: [], unlisted: [], stateId: 0),
    ),
  );

  @override
  DeviceListState deviceListState() =>
      const DeviceListState(devices: [], unlisted: [], stateId: 0);

  @override
  AccessStructure? getAccessStructure({required AccessStructureRef asRef}) =>
      _AccessStructure();

  @override
  List<(DeviceId, ParticipantSignatureShares)> getCompletedSignatureShares({
    required RemoteSignSessionId id,
  }) => completed;

  @override
  String? getDeviceName({required DeviceId id}) => 'Blue';

  @override
  Future<SigningSessionHandle> subRemoteSignSession({
    required RemoteSignSessionId remoteSignSessionId,
    required List<ParticipantBinonces> allBinonces,
    required RemoteSignRandomness randomness,
    required List<DeviceId> targets,
    required List<DeviceId> gotSignatures,
  }) async {
    final session = _Session();
    sessions.add(session);
    return session;
  }
}

final _coordinator = _Coordinator();

SigningEvent_Offer _offer(int id, PublicKey author, int shareIndex) =>
    SigningEvent.offer(
          eventId: _eid(id),
          author: author,
          requestId: _eid(10),
          binonces: [_Binonces(shareIndex)],
          timestamp: 1000 + id,
        )
        as SigningEvent_Offer;

/// A request whose round A, offers 11 and 12, picked our share 1 and the peer's share 2.
/// Offer 13 makes a round B that picks our share and a third member's.
SigningRequestState _requestInRoundA() {
  final state = SigningRequestState(
    SigningEvent.request(
          eventId: _eid(10),
          author: _peer,
          signTask: _Task(),
          message: 'hello',
          timestamp: 1000,
        )
        as SigningEvent_Request,
    shareIndicesOf: (binonces) => [
      for (final b in binonces) (b as _Binonces).shareIndex,
    ],
  );
  state.addOffer(_offer(11, _me, 1));
  state.addOffer(_offer(12, _peer, 2));
  state.addOffer(_offer(13, _pk(3), 3));
  state.setRoundConfirmed(_Seal(), [_eid(11), _eid(12)]);
  return state;
}

void _confirmRoundB(SigningRequestState state) =>
    state.setRoundConfirmed(_Seal(), [_eid(11), _eid(13)]);

Future<void> _open(
  WidgetTester tester,
  SigningRequestState state,
  _Channel channel,
) async {
  await tester.pumpWidget(
    MaterialApp(
      home: Scaffold(
        body: NostrSigningPage(
          messageText: 'hello',
          signingState: state,
          threshold: 2,
          getProfile: (_) => null,
          myPubkey: _me,
          handle: channel,
          accessStructureRef: _accessStructureRef,
        ),
      ),
    ),
  );
  for (var i = 0; i < 3; i++) {
    await tester.pump();
  }
}

void main() {
  setUpAll(() => coord = _coordinator);
  setUp(() {
    _coordinator.completed = [];
    _coordinator.sessions.clear();
  });

  testWidgets(
    'a round that changes after our device signed stops sending its share',
    (tester) async {
      _coordinator.completed = [(_myDevice, _Shares())];
      final state = _requestInRoundA();
      final channel = _Channel();
      await _open(tester, state, channel);
      expect(channel.sentFor, [
        [11, 12],
      ]);

      _confirmRoundB(state);
      await tester.pump();
      await tester.pump(const Duration(seconds: 31));

      expect(
        channel.sentFor,
        hasLength(1),
        reason: 'the share went out for round A and never goes out again',
      );
      expect(find.textContaining(_roundChangedText), findsOneWidget);
    },
  );

  testWidgets('a round that changes while our device signs stops the device', (
    tester,
  ) async {
    final state = _requestInRoundA();
    await _open(tester, state, _Channel());
    final session = _coordinator.sessions.single;
    expect(find.textContaining(_roundChangedText), findsNothing);

    _confirmRoundB(state);
    await tester.pump();

    expect(session.cancelled, 1);
    expect(
      _coordinator.sessions,
      hasLength(1),
      reason: 'no device is asked to sign the other round',
    );
    expect(find.textContaining(_roundChangedText), findsOneWidget);
  });

  testWidgets('a page opened on a changed round never signs', (tester) async {
    final state = _requestInRoundA();
    _confirmRoundB(state);
    await _open(tester, state, _Channel());

    expect(_coordinator.sessions, isEmpty);
    expect(find.textContaining(_roundChangedText), findsOneWidget);
  });
}
