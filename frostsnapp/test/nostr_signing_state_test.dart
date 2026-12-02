import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/nostr_chat/nostr_profile.dart';
import 'package:frostsnap/nostr_chat/signing_card.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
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

class _FakeParticipantSignatureShares implements ParticipantSignatureShares {
  @override
  void dispose() {}

  @override
  bool get isDisposed => false;
}

class _FakeSealedSigningData implements SealedSigningData {
  @override
  void dispose() {}

  @override
  bool get isDisposed => false;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  test(
    'multi-device coordinator retains distinct partials keyed by share index',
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
      state.addOffer(pubkeyHex(me), myOffer);
      expect(state.offeredShareCount, 2);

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
      state.addPartial(1, partial1);
      expect(state.signedShareCount, 1);
      expect(state.areAllSharesSigned(const [1, 2]), isFalse);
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
      state.addPartial(2, partial2);
      expect(state.signedShareCount, 2);
      expect(state.partials.keys.toSet(), {1, 2});
      expect(state.areAllSharesSigned(const [1, 2]), isTrue);
      expect(state.isCompleteForThreshold(2), isTrue);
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
        pubkeyHex(alice),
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
        pubkeyHex(bob),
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
        pubkeyHex(carol),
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
}
