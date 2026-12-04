import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/nostr_chat/chat_page.dart'
    show declineRemoteSigning, offerDevices, offerWithDevices;
import 'package:frostsnap/nostr_chat/signing_card.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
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

class _FakeWireSignTask implements WireSignTask {
  @override
  void dispose() {}

  @override
  bool get isDisposed => false;
}

class _FakeParticipantBinonces implements ParticipantBinonces {
  @override
  void dispose() {}

  @override
  bool get isDisposed => false;
}

class _IndexedBinonces implements ParticipantBinonces {
  _IndexedBinonces(this.shareIndex);

  final int shareIndex;

  @override
  void dispose() {}

  @override
  bool get isDisposed => false;
}

class _FakeParticipantSignatureShares implements ParticipantSignatureShares {
  @override
  void dispose() {}

  @override
  bool get isDisposed => false;
}

class _FakeSealedSigningData implements SealedSigningData {
  _FakeSealedSigningData({
    this.signerIndices = const [1, 2],
    bool Function(ParticipantSignatureShares)? onVerify,
  }) : _onVerify = onVerify;

  final List<int> signerIndices;
  final bool Function(ParticipantSignatureShares)? _onVerify;

  @override
  Uint32List signerShareIndices() => Uint32List.fromList(signerIndices);

  @override
  bool verifySignatureShares({required ParticipantSignatureShares shares}) =>
      _onVerify?.call(shares) ?? true;

  @override
  void dispose() {}

  @override
  bool get isDisposed => false;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  test(
    'multi-device coordinator retains distinct verified partials keyed by share index',
    () {
      final me = _pk(1);
      final reqId = _eid(10);
      final offerId = _eid(11);
      final state = SigningRequestState(
        SigningEvent.request(
              eventId: reqId,
              author: me,
              signTask: _FakeWireSignTask(),
              message: 'Send',
              timestamp: 1000,
            )
            as SigningEvent_Request,
      );

      final myOffer =
          SigningEvent.offer(
                eventId: offerId,
                author: me,
                requestId: reqId,
                binonces: [
                  _FakeParticipantBinonces(),
                  _FakeParticipantBinonces(),
                ],
                timestamp: 1001,
              )
              as SigningEvent_Offer;
      state.addOffer(myOffer);
      expect(state.offeredShareCount, 2);

      // Confirm the round with shares #1 and #2.
      state.setRoundConfirmed(
        _FakeSealedSigningData(signerIndices: const [1, 2]),
        [offerId],
      );

      // Device 1 (share #1) signs and is echoed.
      final sessionId = SignSessionId(field0: U8Array32(Uint8List(32)));
      final partial1 =
          SigningEvent.partial(
                eventId: _eid(21),
                author: me,
                requestId: reqId,
                offerSubset: [offerId],
                sessionId: sessionId,
                signatureShares: _FakeParticipantSignatureShares(),
                timestamp: 1002,
              )
              as SigningEvent_Partial;
      expect(state.addPartial(1, partial1), isTrue);
      expect(state.signedShareCount, 1);
      expect(
        state.areAllSharesSigned(const [1, 2], expectedAuthor: me),
        isFalse,
      );
      expect(state.isCompleteForThreshold(2), isFalse);

      // Device 2 (share #2) from the SAME coordinator signs and is echoed.
      // Must NOT overwrite share #1.
      final partial2 =
          SigningEvent.partial(
                eventId: _eid(22),
                author: me,
                requestId: reqId,
                offerSubset: [offerId],
                sessionId: sessionId,
                signatureShares: _FakeParticipantSignatureShares(),
                timestamp: 1003,
              )
              as SigningEvent_Partial;
      expect(state.addPartial(2, partial2), isTrue);
      expect(state.signedShareCount, 2);
      expect(state.partials.keys.toSet(), {1, 2});
      expect(
        state.areAllSharesSigned(const [1, 2], expectedAuthor: me),
        isTrue,
      );
      expect(state.isCompleteForThreshold(2), isTrue);
    },
  );

  test(
    'whole-offer subset exceeding threshold requires every sealed signer share',
    () {
      final alice = _pk(1);
      final bob = _pk(2);
      final reqId = _eid(10);
      final offerAlice = _eid(11);
      final offerBob = _eid(12);
      final sessionId = SignSessionId(field0: U8Array32(Uint8List(32)));

      final state = SigningRequestState(
        SigningEvent.request(
              eventId: reqId,
              author: alice,
              signTask: _FakeWireSignTask(),
              message: 'Send',
              timestamp: 1000,
            )
            as SigningEvent_Request,
      );
      // 2-of-3 wallet where Alice offers 1 share (#1) and Bob offers 2 shares
      // (#2, #3) -> confirmed subset commits all 3 nonces {1, 2, 3}.
      state.setRoundConfirmed(
        _FakeSealedSigningData(signerIndices: const [1, 2, 3]),
        [offerAlice, offerBob],
      );
      expect(state.targetShareCount(2), 3);

      SigningEvent_Partial makePartial(int seed, PublicKey author) =>
          SigningEvent.partial(
                eventId: _eid(seed),
                author: author,
                requestId: reqId,
                offerSubset: [offerAlice, offerBob],
                sessionId: sessionId,
                signatureShares: _FakeParticipantSignatureShares(),
                timestamp: 1000 + seed,
              )
              as SigningEvent_Partial;

      expect(state.addPartial(1, makePartial(21, alice)), isTrue);
      expect(state.addPartial(2, makePartial(22, bob)), isTrue);
      // 2 partials == threshold, but share #3 is committed in aggregate nonce!
      expect(state.signedShareCount, 2);
      expect(state.isCompleteForThreshold(2), isFalse);

      // Once share #3 arrives, the exact sealed signer set is complete.
      expect(state.addPartial(3, makePartial(23, bob)), isTrue);
      expect(state.signedShareCount, 3);
      expect(state.isCompleteForThreshold(2), isTrue);
    },
  );

  test(
    'rejects forged, wrong-subset, out-of-subset, and spoofed-author partials',
    () {
      final alice = _pk(1);
      final bob = _pk(2);
      final attacker = _pk(9);
      final reqId = _eid(10);
      final offerAlice = _eid(11);
      final offerBob = _eid(12);
      final otherOffer = _eid(13);
      final sessionId = SignSessionId(field0: U8Array32(Uint8List(32)));

      final goodShares = _FakeParticipantSignatureShares();
      final badShares = _FakeParticipantSignatureShares();

      final state = SigningRequestState(
        SigningEvent.request(
              eventId: reqId,
              author: alice,
              signTask: _FakeWireSignTask(),
              message: 'Send',
              timestamp: 1000,
            )
            as SigningEvent_Request,
      );

      // Pre-seal partials are buffered and NOT counted before confirmation.
      final preSealValid =
          SigningEvent.partial(
                eventId: _eid(30),
                author: bob,
                requestId: reqId,
                offerSubset: [offerAlice, offerBob],
                sessionId: sessionId,
                signatureShares: goodShares,
                timestamp: 1001,
              )
              as SigningEvent_Partial;
      final preSealForged =
          SigningEvent.partial(
                eventId: _eid(31),
                author: alice,
                requestId: reqId,
                offerSubset: [offerAlice, offerBob],
                sessionId: sessionId,
                signatureShares: badShares,
                timestamp: 1002,
              )
              as SigningEvent_Partial;
      expect(state.addPartial(2, preSealValid), isFalse);
      expect(state.addPartial(1, preSealForged), isFalse);
      expect(state.signedShareCount, 0);
      expect(state.isCompleteForThreshold(2), isFalse);

      // Confirm round: only the valid pre-seal partial (#2) is promoted.
      state.setRoundConfirmed(
        _FakeSealedSigningData(
          signerIndices: const [1, 2],
          onVerify: (s) => identical(s, goodShares),
        ),
        [offerAlice, offerBob],
      );
      expect(state.partials.keys.toSet(), {2});
      expect(state.isCompleteForThreshold(2), isFalse);

      // Wrong offer_subset is rejected even with valid signature share.
      final wrongSubset =
          SigningEvent.partial(
                eventId: _eid(32),
                author: alice,
                requestId: reqId,
                offerSubset: [offerAlice, otherOffer],
                sessionId: sessionId,
                signatureShares: goodShares,
                timestamp: 1003,
              )
              as SigningEvent_Partial;
      expect(state.addPartial(1, wrongSubset), isFalse);

      // Share index not in sealed signer set is rejected.
      final outOfSubsetShare =
          SigningEvent.partial(
                eventId: _eid(33),
                author: attacker,
                requestId: reqId,
                offerSubset: [offerAlice, offerBob],
                sessionId: sessionId,
                signatureShares: goodShares,
                timestamp: 1004,
              )
              as SigningEvent_Partial;
      expect(state.addPartial(3, outOfSubsetShare), isFalse);

      // Forged signature share is rejected.
      final forged =
          SigningEvent.partial(
                eventId: _eid(34),
                author: alice,
                requestId: reqId,
                offerSubset: [offerAlice, offerBob],
                sessionId: sessionId,
                signatureShares: badShares,
                timestamp: 1005,
              )
              as SigningEvent_Partial;
      expect(state.addPartial(1, forged), isFalse);
      expect(state.signedShareCount, 1);

      // Author-scoped check rejects when expectedAuthor doesn't match partial author.
      expect(
        state.areAllSharesSigned(const [2], expectedAuthor: alice),
        isFalse,
      );
      expect(state.areAllSharesSigned(const [2], expectedAuthor: bob), isTrue);
    },
  );

  test(
    'subset selection excludes unpicked offers from starting device signing',
    () {
      final alice = _pk(1);
      final bob = _pk(2);
      final carol = _pk(3);
      final reqId = _eid(10);
      final offerAlice = _eid(11);
      final offerBob = _eid(12);
      final offerCarol = _eid(13);

      final state = SigningRequestState(
        SigningEvent.request(
              eventId: reqId,
              author: alice,
              signTask: _FakeWireSignTask(),
              message: 'Send',
              timestamp: 1000,
            )
            as SigningEvent_Request,
      );

      state.addOffer(
        SigningEvent.offer(
              eventId: offerAlice,
              author: alice,
              requestId: reqId,
              binonces: [_FakeParticipantBinonces()],
              timestamp: 1001,
            )
            as SigningEvent_Offer,
      );
      state.addOffer(
        SigningEvent.offer(
              eventId: offerBob,
              author: bob,
              requestId: reqId,
              binonces: [_FakeParticipantBinonces()],
              timestamp: 1002,
            )
            as SigningEvent_Offer,
      );
      state.addOffer(
        SigningEvent.offer(
              eventId: offerCarol,
              author: carol,
              requestId: reqId,
              binonces: [_FakeParticipantBinonces()],
              timestamp: 1003,
            )
            as SigningEvent_Offer,
      );

      // Before confirmation, nobody is selected.
      expect(state.isOfferSelected(offerAlice), isFalse);
      expect(state.isParticipantOfferSelected(carol), isFalse);

      // Confirm subset choosing only Alice + Bob (Carol excluded).
      state.setRoundConfirmed(_FakeSealedSigningData(), [offerAlice, offerBob]);
      expect(state.isOfferSelected(offerAlice), isTrue);
      expect(state.isOfferSelected(offerBob), isTrue);
      expect(state.isOfferSelected(offerCarol), isFalse);
      expect(state.isParticipantOfferSelected(alice), isTrue);
      expect(state.isParticipantOfferSelected(bob), isTrue);
      expect(state.isParticipantOfferSelected(carol), isFalse);
    },
  );

  SigningEvent_Offer offerFrom(PublicKey author, EventId id, int ts) =>
      SigningEvent.offer(
            eventId: id,
            author: author,
            requestId: _eid(10),
            binonces: [_FakeParticipantBinonces()],
            timestamp: ts,
          )
          as SigningEvent_Offer;

  SigningRequestState newRequest(PublicKey author) => SigningRequestState(
    SigningEvent.request(
          eventId: _eid(10),
          author: author,
          signTask: _FakeWireSignTask(),
          message: 'Send',
          timestamp: 1000,
        )
        as SigningEvent_Request,
  );

  test(
    'a member with two offers stays selected when the earlier one is picked',
    () {
      final me = _pk(1);
      final peer = _pk(2);
      final first = _eid(11);
      final second = _eid(12);
      final state = newRequest(peer);
      state.addOffer(offerFrom(me, first, 1001));
      state.addOffer(offerFrom(me, second, 1005));
      state.addOffer(offerFrom(peer, _eid(13), 1002));

      expect(
        state.offeredShareCount,
        3,
        reason: 'no offer may replace another',
      );
      expect(state.offersBy(me).map((o) => o.eventId), [first, second]);

      state.setRoundConfirmed(_FakeSealedSigningData(), [first, _eid(13)]);
      expect(state.isParticipantOfferSelected(me), isTrue);
      expect(state.isOfferSelected(second), isFalse);
    },
  );

  SigningEvent_Partial partialFor(PublicKey author, List<EventId> subset) =>
      SigningEvent.partial(
            eventId: _eid(30),
            author: author,
            requestId: _eid(10),
            offerSubset: subset,
            sessionId: SignSessionId(field0: U8Array32(Uint8List(32))),
            signatureShares: _FakeParticipantSignatureShares(),
            timestamp: 1010,
          )
          as SigningEvent_Partial;

  test('a different confirmed round keeps the first and stops the request', () {
    final me = _pk(1);
    final peer = _pk(2);
    final roundA = [_eid(11)];
    final roundB = [_eid(12)];
    final state = newRequest(me);
    final firstSeal = _FakeSealedSigningData(signerIndices: const [1, 2]);
    state.setRoundConfirmed(firstSeal, roundA);
    expect(state.addPartial(1, partialFor(me, roundA)), isTrue);
    var notified = 0;
    state.addListener(() => notified++);

    state.setRoundConfirmed(
      _FakeSealedSigningData(signerIndices: const [1, 2]),
      roundB,
    );
    expect(state.roundChanged, isTrue);
    expect(notified, 1);
    expect(state.sealedData, same(firstSeal));
    expect(state.sealedOfferSubset, roundA);
    expect(state.partials.keys, [
      1,
    ], reason: 'the pinned round keeps its partials');
    expect(
      state.addPartial(2, partialFor(peer, roundB)),
      isFalse,
      reason: 'a partial for the other round never counts',
    );

    // A third round, or the second again, changes nothing more.
    state.setRoundConfirmed(_FakeSealedSigningData(), [_eid(13)]);
    state.setRoundConfirmed(_FakeSealedSigningData(), roundB);
    expect(notified, 1);
    expect(state.sealedData, same(firstSeal));
  });

  test(
    'an offer the pinned round picked stays when a later tree turns it away',
    () {
      final me = _pk(1);
      final peer = _pk(2);
      final state = newRequest(peer);
      state.addOffer(offerFrom(me, _eid(11), 1001));
      state.addOffer(offerFrom(peer, _eid(12), 1002));
      state.addOffer(offerFrom(peer, _eid(13), 1003));
      state.setRoundConfirmed(_FakeSealedSigningData(), [_eid(11), _eid(12)]);

      state.removeOffer(_eid(12));
      state.removeOffer(_eid(13));

      expect(state.offers.keys, [_eid(11), _eid(12)]);
      expect(state.isParticipantOfferSelected(peer), isTrue);
    },
  );

  test('offers republished under new event ids still change the round', () {
    final me = _pk(1);
    final roundA = [_eid(11), _eid(12)];
    // A second publish of the peer's offer, with the nonces of the first. A member whose tree
    // kept the first copy can't resolve shares that name this one.
    final republished = [_eid(11), _eid(14)];
    final state = newRequest(me);
    final firstSeal = _FakeSealedSigningData(signerIndices: const [1, 2]);
    state.setRoundConfirmed(firstSeal, roundA);

    state.setRoundConfirmed(
      _FakeSealedSigningData(signerIndices: const [1, 2]),
      republished,
    );
    expect(state.roundChanged, isTrue);
    expect(state.sealedOfferSubset, roundA);
    expect(state.sealedData, same(firstSeal));
  });

  test('a changed round keeps every reservation', () {
    final me = _pk(1);
    final peer = _pk(2);
    final state = newRequest(peer);
    state.addOffer(offerFrom(me, _eid(11), 1001));
    state.addOffer(offerFrom(peer, _eid(12), 1002));
    state.addOffer(offerFrom(peer, _eid(13), 1003));
    expect(state.releasesReservationOf(me), isFalse, reason: 'no round yet');

    // After a restart the first round this app sees left us out, while core remembers our
    // device signing another round.
    state.setRoundConfirmed(_FakeSealedSigningData(), [
      _eid(12),
      _eid(13),
    ], signedAnotherRound: true);
    expect(state.releasesReservationOf(me), isFalse);

    final unchanged = newRequest(peer);
    unchanged.addOffer(offerFrom(me, _eid(11), 1001));
    unchanged.setRoundConfirmed(_FakeSealedSigningData(), [_eid(12), _eid(13)]);
    expect(unchanged.releasesReservationOf(me), isTrue);
  });

  test('a first round our devices signed differently stops the request', () {
    final me = _pk(1);
    final round = [_eid(11)];
    final state = newRequest(me);
    final seal = _FakeSealedSigningData(signerIndices: const [1]);
    state.setRoundConfirmed(seal, round, signedAnotherRound: true);
    expect(state.roundChanged, isTrue);
    expect(state.sealedData, same(seal));
  });

  test('the same confirmed round seen again keeps its partials', () {
    final me = _pk(1);
    final round = [_eid(11)];
    final state = newRequest(me);
    final firstSeal = _FakeSealedSigningData(signerIndices: const [1]);
    state.setRoundConfirmed(firstSeal, round);
    expect(state.addPartial(1, partialFor(me, round)), isTrue);

    state.setRoundConfirmed(
      _FakeSealedSigningData(signerIndices: const [1]),
      round,
    );
    expect(state.isCompleteForThreshold(1), isTrue);
    expect(state.sealedData, same(firstSeal));
    expect(state.roundChanged, isFalse);
  });

  group('offerWithDevices', () {
    final id = RemoteSignSessionId(field0: U8Array32(Uint8List(32)));
    DeviceId device(int seed) {
      final bytes = Uint8List(33);
      bytes[0] = seed;
      return DeviceId(field0: U8Array33(bytes));
    }

    test('a failed offer releases only the devices it reserved', () async {
      final released = <DeviceId>[];
      await expectLater(
        offerWithDevices<void>(
          reservationId: id,
          devices: [device(2), device(3)],
          reserve: (d) async {
            if (d == device(3)) throw StateError('device B has no nonces');
            return _FakeParticipantBinonces();
          },
          publish: (_) async {},
          release: (_, d) async => released.add(d),
        ),
        throwsStateError,
      );
      // Device A's offer went out earlier and keeps its nonces. Device B never got any.
      expect(released, [device(2)]);
      expect(released.contains(device(1)), isFalse);
    });

    test('a failed publish releases every device of that attempt', () async {
      final released = <DeviceId>[];
      await expectLater(
        offerWithDevices<void>(
          reservationId: id,
          devices: [device(2), device(3)],
          reserve: (_) async => _FakeParticipantBinonces(),
          publish: (_) async => throw StateError('no relay took the offer'),
          release: (_, d) async => released.add(d),
        ),
        throwsStateError,
      );
      expect(released, [device(2), device(3)]);
    });

    test('a failed offer keeps a reservation the device held before', () async {
      final released = <DeviceId>[];
      await expectLater(
        offerWithDevices<void>(
          reservationId: id,
          devices: [device(2), device(3)],
          reserve: (_) async => _FakeParticipantBinonces(),
          publish: (_) async => throw StateError('the round changed'),
          release: (_, d) async => released.add(d),
          heldBefore: {device(2)},
        ),
        throwsStateError,
      );
      expect(released, [device(3)]);
    });

    test('a published offer keeps its nonces', () async {
      final released = <DeviceId>[];
      final result = await offerWithDevices(
        reservationId: id,
        devices: [device(2)],
        reserve: (_) async => _FakeParticipantBinonces(),
        publish: (_) async => 7,
        release: (_, d) async => released.add(d),
      );
      expect(result, 7);
      expect(released, isEmpty);
    });

    test('declining frees every device that has not signed yet', () async {
      final released = <DeviceId>[];
      await declineRemoteSigning(
        id,
        [device(1), device(2)],
        release: (_, d) async => released.add(d),
        completedShares: (_) => [
          (device(1), _FakeParticipantSignatureShares()),
        ],
      );
      expect(released, [device(2)]);
    });
  });

  group('offerDevices', () {
    DeviceId device(int seed) {
      final bytes = Uint8List(33);
      bytes[0] = seed;
      return DeviceId(field0: U8Array33(bytes));
    }

    List<bool> enabledFor({required int? needed}) => [
      for (final d in offerDevices(
        devices: [device(1), device(2), device(3)],
        nameOf: (d) => 'device ${d.field0[0]}',
        shareIndexOf: (d) => d.field0[0],
        noncesAvailable: (d) => const {1: 0, 2: 5, 3: 30}[d.field0[0]]!,
        noncesNeeded: needed,
      ))
        d.enabled,
    ];

    test('a device needs a nonce for each item the request signs', () {
      expect(enabledFor(needed: 1), [false, true, true]);
      expect(enabledFor(needed: 6), [false, false, true]);
      expect(enabledFor(needed: 30), [false, false, true]);
      expect(enabledFor(needed: 31), [false, false, false]);
    });

    test('a request that does not fit the wallet enables no device', () {
      expect(enabledFor(needed: null), [false, false, false]);
    });
  });

  test('selected share indices come only from the offers the round picked', () {
    final me = _pk(1);
    final first = _eid(11);
    final second = _eid(12);
    final state = SigningRequestState(
      SigningEvent.request(
            eventId: _eid(10),
            author: _pk(9),
            signTask: _FakeWireSignTask(),
            message: 'Send',
            timestamp: 1000,
          )
          as SigningEvent_Request,
      shareIndicesOf: (binonces) => [
        for (final b in binonces) (b as _IndexedBinonces).shareIndex,
      ],
    );
    for (final (id, index) in [(first, 1), (second, 2)]) {
      state.addOffer(
        SigningEvent.offer(
              eventId: id,
              author: me,
              requestId: _eid(10),
              binonces: [_IndexedBinonces(index)],
              timestamp: 1001,
            )
            as SigningEvent_Offer,
      );
    }
    expect(state.offeredShareIndicesBy(me), {1, 2});
    state.setRoundConfirmed(_FakeSealedSigningData(), [first]);
    expect(state.selectedShareIndicesOf(me), {1});
  });
}
