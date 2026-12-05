import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/nostr_chat/channel_setup.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/lib.dart';

PublicKey _pk(int seed) {
  final bytes = Uint8List(32);
  bytes[0] = seed;
  return PublicKey(field0: U8Array32(bytes));
}

ChannelParticipant _owner(PublicKey pk, List<int> indices) =>
    ChannelParticipant(pubkey: pk, shareIndices: Uint32List.fromList(indices));

Map<PublicKey, List<int>> _asMap(List<ChannelParticipant> owners) => {
  for (final o in owners) o.pubkey: o.shareIndices.toList(),
};

void main() {
  final me = _pk(1);
  final alice = _pk(2);
  final bob = _pk(3);

  test('the saved list from the keygen names every member', () {
    final owners = channelShareOwners(
      saved: [
        _owner(me, [1]),
        _owner(alice, [2]),
        _owner(bob, [3]),
      ],
      localShareIndices: [1],
      me: me,
    );
    expect(_asMap(owners), {
      me: [1],
      alice: [2],
      bob: [3],
    });
  });

  test('a wallet with nothing saved lists only our own shares', () {
    final owners = channelShareOwners(
      saved: const [],
      localShareIndices: [2, 1],
      me: me,
    );
    expect(_asMap(owners), {
      me: [1, 2],
    });
  });

  test('our own devices win over a saved entry for the same share', () {
    // The identity changed since the list was saved, so the old key's
    // entry for our share must not keep our new key from offering it.
    final oldMe = _pk(9);
    final owners = channelShareOwners(
      saved: [
        _owner(oldMe, [1]),
        _owner(alice, [2]),
      ],
      localShareIndices: [1],
      me: me,
    );
    expect(_asMap(owners), {
      me: [1],
      alice: [2],
    });
  });
}
