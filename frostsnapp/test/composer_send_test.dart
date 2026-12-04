import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/nostr_chat/composer_send.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/signing.dart' show UnsignedTx;
import 'package:frostsnap/src/rust/lib.dart';

class _FakeTx implements UnsignedTx {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

U8Array32 _bytes(int byte) => U8Array32(Uint8List(32)..fillRange(0, 32, byte));

ComposerSend _send() => (
  asRef: AccessStructureRef(
    keyId: KeyId(field0: _bytes(1)),
    accessStructureId: AccessStructureId(field0: _bytes(2)),
  ),
  unsignedTx: _FakeTx(),
  devices: const [],
);

/// Records, in order, what the slot asks the coordinator to hold and release.
class _Coordinator {
  final List<(String, ComposerSend)> calls = [];
  Object? refusal;

  late final slot = ComposerSendSlot(
    hold: (send) {
      final refusal = this.refusal;
      if (refusal != null) throw refusal;
      calls.add(('hold', send));
    },
    release: (send) => calls.add(('release', send)),
  );
}

void main() {
  test('closing the page lets go of the send waiting in the composer', () {
    final coordinator = _Coordinator();
    final send = _send();
    coordinator.slot.propose(send);
    expect(coordinator.slot.send, same(send));

    coordinator.slot.dispose();

    expect(coordinator.calls, [('hold', send), ('release', send)]);
    expect(coordinator.slot.send, isNull);
  });

  test('a send whose proposal fails stays out of the composer', () {
    final coordinator = _Coordinator()..refusal = StateError('db is locked');

    expect(() => coordinator.slot.propose(_send()), throwsStateError);

    expect(coordinator.slot.send, isNull);
    expect(coordinator.calls, isEmpty);
  });

  test('a newer send lets go of the one it replaces before it holds', () {
    final coordinator = _Coordinator();
    final first = _send();
    final second = _send();
    coordinator.slot.propose(first);
    coordinator.slot.propose(second);

    expect(coordinator.calls, [
      ('hold', first),
      ('release', first),
      ('hold', second),
    ]);
    expect(coordinator.slot.send, same(second));
  });

  test('a dropped send lets go of its proposal', () {
    final coordinator = _Coordinator();
    final send = _send();
    coordinator.slot.propose(send);

    coordinator.slot.drop();

    expect(coordinator.calls, [('hold', send), ('release', send)]);
    expect(coordinator.slot.send, isNull);
  });

  test(
    'a send taken for its request keeps its proposal when the page closes',
    () {
      final coordinator = _Coordinator();
      final send = _send();
      coordinator.slot.propose(send);

      expect(coordinator.slot.take(), same(send));
      coordinator.slot.dispose();

      expect(coordinator.calls, [('hold', send)]);
    },
  );
}
