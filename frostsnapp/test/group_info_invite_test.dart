import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show ExternalLibraryLoaderConfig;
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/nostr_chat/group_info_page.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';

final _me = PublicKey(field0: U8Array32(Uint8List(32)..[0] = 1));

class _FakeNostrSettings implements NostrSettings {
  @override
  Stream<PublicKey?> subIdentity() => Stream.value(_me);

  @override
  PublicKey? current() => _me;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

final _asid = AccessStructureId(
  field0: U8Array32(Uint8List.fromList(List.filled(32, 0x42))),
);

Widget _page(EventId? creationEventId) => NostrContext(
  nostrSettings: _FakeNostrSettings(),
  child: MaterialApp(
    home: GroupInfoPage(
      walletName: 'Treasury',
      members: const [],
      accessStructureId: _asid,
      creationEventId: creationEventId,
    ),
  ),
);

ListTile _inviteTile(WidgetTester tester) =>
    tester.widget<ListTile>(find.widgetWithText(ListTile, 'Invite someone'));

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
  });

  testWidgets('the invite link waits for the creation event it pins', (
    tester,
  ) async {
    await tester.pumpWidget(_page(null));
    await tester.pump();
    expect(find.text('Loading wallet details…'), findsOneWidget);
    expect(_inviteTile(tester).enabled, isFalse);
  });

  testWidgets('the invite link pins the creation event the channel reported', (
    tester,
  ) async {
    String? copied;
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.platform,
      (call) async {
        if (call.method == 'Clipboard.setData') {
          copied = (call.arguments as Map)['text'] as String?;
        }
        return null;
      },
    );
    final creationEventId = EventId(
      field0: U8Array32(Uint8List.fromList(List.filled(32, 0x31))),
    );
    await tester.pumpWidget(_page(creationEventId));
    await tester.pump();
    expect(find.text('Copy invite link'), findsOneWidget);
    expect(_inviteTile(tester).enabled, isTrue);

    await tester.tap(find.text('Invite someone'));
    await tester.pump(const Duration(seconds: 2));
    final secret = ChannelSecret.fromAccessStructureId(id: _asid);
    expect(
      copied,
      WalletInvite(secret: secret, creationEventId: creationEventId).link(),
    );
    expect(copied, endsWith('/${'31' * 32}'));
  });
}
