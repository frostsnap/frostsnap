import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show ExternalLibraryLoaderConfig;
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/nostr_chat/identity_dialogs.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';
import 'package:frostsnap/src/rust/lib.dart';

/// The NIP-19 example secret key, so the import dialog's real `isValidNsec` accepts it.
const _backedUpNsec =
    'nsec1vl029mgpspedva04g90vltkh6fvh240zqtv9k0t9af8935ke9laqsnlfe5';

Future<SymmetricKey> _platformKey() async =>
    SymmetricKey(field0: U8Array32(Uint8List(32)..[0] = 1));

class _FakeNostrSettings implements NostrSettings {
  int backupCalls = 0;
  (String, String)? restored;

  @override
  Stream<PublicKey?> subIdentity() => const Stream.empty();

  @override
  Future<String> backupNsec({required SymmetricKey key}) async {
    backupCalls++;
    return _backedUpNsec;
  }

  @override
  Future<void> restoreGeneratedIdentity({
    required SymmetricKey key,
    required String nsec,
    required String name,
  }) async {
    restored = (nsec, name);
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Stands in for the platform clipboard and for the Android plugin's sensitive copy.
class _Clipboard {
  String? text;
  final sensitiveCopies = <String>[];

  _Clipboard(WidgetTester tester) {
    final messenger = tester.binding.defaultBinaryMessenger;
    messenger.setMockMethodCallHandler(SystemChannels.platform, (call) async {
      switch (call.method) {
        case 'Clipboard.setData':
          text = (call.arguments as Map)['text'] as String?;
        case 'Clipboard.getData':
          return {'text': text};
      }
      return null;
    });
    messenger.setMockMethodCallHandler(
      const MethodChannel('com.frostsnap/secure_key'),
      (call) async {
        if (call.method == 'copySensitiveText') {
          text = (call.arguments as Map)['text'] as String;
          sensitiveCopies.add(text!);
        }
        return null;
      },
    );
  }
}

class _Harness {
  final settings = _FakeNostrSettings();
  int relayConnections = 0;

  Future<void> pump(WidgetTester tester) {
    return tester.pumpWidget(
      MaterialApp(
        home: NostrContext(
          nostrSettings: settings,
          identityKey: _platformKey,
          connect: (_) async {
            relayConnections++;
            throw StateError('a restore never asks relays for anything');
          },
          child: Builder(
            builder: (context) => Scaffold(
              body: Column(
                children: [
                  FilledButton(
                    onPressed: () => showBackupKeyDialog(context),
                    child: const Text('Open backup'),
                  ),
                  FilledButton(
                    onPressed: () => showImportIdentityDialog(context),
                    child: const Text('Open import'),
                  ),
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }
}

Future<void> _revealAndCopy(WidgetTester tester) async {
  await tester.tap(find.text('Open backup'));
  await tester.pumpAndSettle();
  await tester.tap(find.text('Show key'));
  await tester.pumpAndSettle();
  await tester.tap(find.text('Copy'));
  await tester.pump();
}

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

  testWidgets('the key is revealed only after the warning is confirmed', (
    tester,
  ) async {
    final harness = _Harness();
    final clipboard = _Clipboard(tester);
    await harness.pump(tester);

    await tester.tap(find.text('Open backup'));
    await tester.pumpAndSettle();
    expect(find.text('Back up coordination key'), findsOneWidget);
    expect(
      find.textContaining('act as you in every shared wallet'),
      findsOneWidget,
    );
    expect(find.text(_backedUpNsec), findsNothing);

    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(harness.settings.backupCalls, 0);
    expect(find.text(_backedUpNsec), findsNothing);

    await _revealAndCopy(tester);
    expect(harness.settings.backupCalls, 1);
    expect(find.text(_backedUpNsec), findsOneWidget);
    expect(clipboard.text, _backedUpNsec);
    // Tests run as Android, where the copy is marked sensitive.
    expect(clipboard.sensitiveCopies, [_backedUpNsec]);

    await tester.pump(keyClipboardLifetime + const Duration(seconds: 1));
    await tester.pump();
    expect(clipboard.text, '');
  });

  testWidgets('the clipboard keeps text the user copied after the key', (
    tester,
  ) async {
    final harness = _Harness();
    final clipboard = _Clipboard(tester);
    await harness.pump(tester);

    await _revealAndCopy(tester);
    clipboard.text = 'a payment address';
    await tester.pump(keyClipboardLifetime + const Duration(seconds: 1));
    await tester.pump();
    expect(clipboard.text, 'a payment address');
  });

  testWidgets('other platforms copy the key plainly and still clear it', (
    tester,
  ) async {
    debugDefaultTargetPlatformOverride = TargetPlatform.macOS;
    try {
      final harness = _Harness();
      final clipboard = _Clipboard(tester);
      await harness.pump(tester);

      await _revealAndCopy(tester);
      expect(clipboard.text, _backedUpNsec);
      expect(clipboard.sensitiveCopies, isEmpty);
      await tester.pump(keyClipboardLifetime + const Duration(seconds: 1));
      await tester.pump();
      expect(clipboard.text, '');
    } finally {
      debugDefaultTargetPlatformOverride = null;
    }
  });

  testWidgets('a backed-up key round-trips through Import', (tester) async {
    final harness = _Harness();
    final clipboard = _Clipboard(tester);
    await harness.pump(tester);

    await _revealAndCopy(tester);
    await tester.tap(find.text('Done'));
    await tester.pumpAndSettle();

    await tester.tap(find.text('Open import'));
    await tester.pumpAndSettle();
    await tester.enterText(
      find.widgetWithText(TextField, 'Enter nsec'),
      clipboard.text!,
    );
    await tester.enterText(
      find.widgetWithText(TextField, 'Display name'),
      'Alice',
    );
    await tester.tap(find.widgetWithText(FilledButton, 'Import'));
    await tester.pumpAndSettle();

    expect(harness.settings.restored, (_backedUpNsec, 'Alice'));
    expect(harness.relayConnections, 0);
    expect(find.text('Coordination key restored'), findsOneWidget);

    // The copied key leaves the clipboard on schedule.
    await tester.pump(keyClipboardLifetime);
    await tester.pump();
    expect(clipboard.text, '');
  });
}
