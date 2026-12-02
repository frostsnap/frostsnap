import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show ExternalLibraryLoaderConfig;
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/join_link.dart';
import 'package:frostsnap/main.dart';
import 'package:frostsnap/nostr_chat/nostr_profile.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet_add.dart';

class _TestPurpose implements KeyPurpose {
  @override
  BitcoinNetwork? bitcoinNetwork() => null;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeInvite implements ChannelInvite {
  @override
  String keyName() => 'Treasury';

  @override
  int threshold() => 2;

  @override
  KeyPurpose purpose() => _TestPurpose();

  @override
  AccessStructureRef accessStructureRef() => AccessStructureRef(
    keyId: KeyId(field0: U8Array32(Uint8List(32))),
    accessStructureId: AccessStructureId(
      field0: U8Array32(Uint8List.fromList(List.filled(32, 0xab))),
    ),
  );

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// The x-only key of 1·G, a valid host for lobby links.
const _host =
    '79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798';
const _creationEventId =
    '3131313131313131313131313131313131313131313131313131313131313131';
const _channelLink =
    'frostsnap://channel/0102030405060708090a0b0c0d0e0f10/$_creationEventId';
const _keygenLink =
    'frostsnap://keygen/0102030405060708090a0b0c0d0e0f10/$_host';
const _recoveryLink =
    'frostsnap://recovery/100f0e0d0c0b0a090807060504030201/$_host';

Widget _page(String link, {bool remoteEnabled = true}) => MaterialApp(
  home: Scaffold(
    body: JoinLinkPage(initialLink: link, remoteEnabled: remoteEnabled),
  ),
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
  });

  // These pages have no NostrContext above them. Joining, looking up a
  // wallet or creating an identity would throw, so a page that stays quiet
  // here has done none of those things on its own.
  for (final (link, title, action) in [
    (_channelLink, 'Shared wallet', 'Look up wallet'),
    (_keygenLink, 'New wallet', 'Join'),
    (_recoveryLink, 'Wallet recovery', 'Join'),
  ]) {
    testWidgets('a $title link waits for the user before doing anything', (
      tester,
    ) async {
      await tester.pumpWidget(_page(link));
      await tester.pumpAndSettle();

      expect(find.text(title), findsOneWidget);
      expect(find.widgetWithText(FilledButton, action), findsOneWidget);
      expect(find.text('Cancel'), findsOneWidget);
      expect(find.textContaining('IP address'), findsOneWidget);
      expect(tester.takeException(), isNull);
    });
  }

  testWidgets('without developer mode a link only says what it is', (
    tester,
  ) async {
    await tester.pumpWidget(_page(_keygenLink, remoteEnabled: false));
    await tester.pumpAndSettle();

    expect(find.text('New wallet'), findsOneWidget);
    expect(find.textContaining('developer mode'), findsOneWidget);
    expect(find.byType(FilledButton), findsNothing);
    expect(find.text('Close'), findsOneWidget);
  });

  testWidgets(
    'an OS link opens the confirm page, and a second link does not stack another page',
    (tester) async {
      await tester.pumpWidget(
        FrostsnapDeepLinkScope(
          builder: (context, deepLinks) => MaterialApp(
            home: MyHomePage(
              initialLink: _recoveryLink,
              deepLinks: deepLinks,
              keyStream: Stream.value(const KeyState(keys: [], restoring: [])),
              homeChild: const SizedBox.shrink(),
            ),
          ),
        ),
      );
      await tester.pumpAndSettle();

      expect(find.byType(JoinLinkPage), findsOneWidget);
      expect(find.text('Wallet recovery'), findsOneWidget);
      // No SettingsContext means developer mode reads as off.
      expect(find.textContaining('developer mode'), findsOneWidget);

      await tester.binding.handlePushRoute(_channelLink);
      await tester.pumpAndSettle();
      expect(find.byType(JoinLinkPage), findsOneWidget);
      expect(tester.takeException(), isNull);
    },
  );

  for (final (saved, button, note) in [
    (false, 'Add wallet', "you can't sign from here"),
    (true, 'Open wallet', 'already in the app'),
  ]) {
    testWidgets(
      'a looked up wallet shows its details and asks before saving (saved: $saved)',
      (tester) async {
        var lookups = 0;
        await tester.pumpWidget(
          MaterialApp(
            home: Scaffold(
              body: JoinLinkPage(
                initialLink: _channelLink,
                lookUpChannel: (_) async {
                  lookups++;
                  return _FakeInvite();
                },
                alreadySaved: (_) => saved,
              ),
            ),
          ),
        );
        await tester.pumpAndSettle();
        expect(lookups, 0, reason: 'nothing is looked up before the tap');

        await tester.tap(find.widgetWithText(FilledButton, 'Look up wallet'));
        await tester.pumpAndSettle();

        expect(lookups, 1);
        expect(find.text('Treasury'), findsOneWidget);
        expect(
          find.textContaining('Any 2 of its keys can sign.'),
          findsOneWidget,
        );
        expect(find.textContaining('ABAB-ABAB'), findsOneWidget);
        expect(find.textContaining(note), findsOneWidget);
        expect(find.widgetWithText(FilledButton, button), findsOneWidget);
        expect(tester.takeException(), isNull);
      },
    );
  }

  for (final (link, line) in [
    (_keygenLink, 'Hosted by'),
    (_recoveryLink, 'Led by'),
  ]) {
    testWidgets('a lobby link names its host before joining ($line)', (
      tester,
    ) async {
      await tester.pumpWidget(_page(link));
      await tester.pumpAndSettle();

      final npub = shortenNpub(readJoinLink(link).host!.toNpub());
      expect(npub, startsWith('npub1'));
      expect(find.text('$line $npub'), findsOneWidget);
      expect(find.byType(NostrAvatar), findsOneWidget);
    });
  }

  for (final (name, link, message) in [
    (
      'old one-segment link',
      'frostsnap://keygen/0102030405060708090a0b0c0d0e0f10',
      oldLinkMessage,
    ),
    (
      'old one-segment wallet link',
      'frostsnap://channel/0102030405060708090a0b0c0d0e0f10',
      oldLinkMessage,
    ),
    ('cut-off link', _keygenLink.substring(0, 80), damagedLinkMessage),
    (
      'link with a host that is not a key',
      _keygenLink.replaceAll(_host, '11' * 32),
      damagedLinkMessage,
    ),
    ('link with extra text', '$_recoveryLink/x', damagedLinkMessage),
  ]) {
    testWidgets('an $name explains itself and offers no Join', (tester) async {
      await tester.pumpWidget(_page(link));
      await tester.pumpAndSettle();

      expect(find.text(message), findsOneWidget);
      expect(find.byType(FilledButton), findsNothing);
      expect(find.text('Close'), findsOneWidget);
      expect(find.textContaining('IP address'), findsNothing);
    });
  }

  for (final (link, who) in [
    (_keygenLink, 'host'),
    (_recoveryLink, 'leader'),
  ]) {
    testWidgets('a lobby join waits for the $who, then offers Retry and Leave', (
      tester,
    ) async {
      final attempts = <Completer<KeyId?>>[];
      await tester.pumpWidget(
        MaterialApp(
          home: Builder(
            builder: (context) => Scaffold(
              body: FilledButton(
                onPressed: () => Navigator.of(context).push(
                  MaterialPageRoute<void>(
                    builder: (_) => Scaffold(
                      body: JoinLinkPage(
                        initialLink: link,
                        joinLobby: (kind, link) {
                          final attempt = Completer<KeyId?>();
                          attempts.add(attempt);
                          return attempt.future;
                        },
                      ),
                    ),
                  ),
                ),
                child: const Text('Open'),
              ),
            ),
          ),
        ),
      );
      await tester.tap(find.text('Open'));
      await tester.pumpAndSettle();

      // The waiting step shows a spinner, so the test pumps frames instead of settling.
      await tester.tap(find.widgetWithText(FilledButton, 'Join'));
      await tester.pump();
      expect(find.text('Waiting for the $who'), findsOneWidget);
      expect(attempts, hasLength(1));

      attempts.last.completeError(const LobbyNotFound());
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 500));
      expect(find.text('Lobby not found'), findsOneWidget);
      expect(
        find.text(
          "Frostsnap can't find this lobby. Check that the $who is online "
          'and that you have the whole link.',
        ),
        findsOneWidget,
      );

      await tester.tap(find.text('Retry'));
      await tester.pump();
      expect(attempts, hasLength(2));
      expect(find.text('Waiting for the $who'), findsOneWidget);

      attempts.last.completeError(const LobbyNotFound());
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 500));
      await tester.tap(find.text('Leave'));
      await tester.pump();
      await tester.pump(const Duration(milliseconds: 500));
      expect(find.byType(JoinLinkPage), findsNothing);
      expect(find.text('Open'), findsOneWidget);
    });
  }

  testWidgets('a typed link goes to the confirm step before anything happens', (
    tester,
  ) async {
    await tester.pumpWidget(MaterialApp(home: Scaffold(body: JoinLinkPage())));
    await tester.enterText(find.byType(TextField), _keygenLink);
    await tester.tap(find.text('Join'));
    await tester.pumpAndSettle();

    expect(find.text('New wallet'), findsOneWidget);
    expect(find.widgetWithText(FilledButton, 'Join'), findsOneWidget);
    expect(tester.takeException(), isNull);
  });
}
