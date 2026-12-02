import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/nostr_chat/nostr_profile.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/lib.dart';

PublicKey _pk(int seed) {
  final bytes = Uint8List(32);
  bytes[0] = seed;
  return PublicKey(field0: U8Array32(bytes));
}

class _FakeNostrSettings implements NostrSettings {
  final _idCtrl = StreamController<PublicKey?>.broadcast();
  PublicKey? _pubkey;
  NostrIdentity? _identity;
  int ensureCalls = 0;

  @override
  Stream<PublicKey?> subIdentity() => _idCtrl.stream;

  @override
  PublicKey? current() => _pubkey;

  @override
  NostrIdentity? currentIdentity() => _identity;

  @override
  Future<NostrIdentity> ensureGeneratedIdentity({String? displayName}) async {
    ensureCalls++;
    if (_identity != null) return _identity!;
    final pk = _pk(0x42);
    _pubkey = pk;
    final generated = NostrIdentity.generated(
      nsec: const Nsec(field0: 'nsec1stub'),
      name: displayName ?? '',
      createdAt: 1,
    );
    _identity = generated;
    _idCtrl.add(pk);
    return generated;
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  testWidgets(
    'ensureIdentity silently bootstraps generated identity without showing any dialog',
    (tester) async {
      final settings = _FakeNostrSettings();
      NostrIdentity? first;
      NostrIdentity? second;

      await tester.pumpWidget(
        MaterialApp(
          home: NostrContext(
            nostrSettings: settings,
            child: Builder(
              builder: (context) => Scaffold(
                body: FilledButton(
                  onPressed: () async {
                    final nostr = NostrContext.of(context);
                    first = await nostr.ensureIdentity(context);
                    if (!context.mounted) return;
                    second = await nostr.ensureIdentity(context);
                  },
                  child: const Text('Go'),
                ),
              ),
            ),
          ),
        ),
      );

      await tester.tap(find.text('Go'));
      await tester.pumpAndSettle();

      // Zero modal setup dialogs opened; idempotent generated identity returned.
      expect(find.byType(AlertDialog), findsNothing);
      expect(first, isA<NostrIdentity_Generated>());
      expect(second, equals(first));
      expect(settings.ensureCalls, 2);
      expect(settings.current(), isNotNull);
    },
  );

  testWidgets(
    'NostrAvatar never fetches remote picture URLs and renders deterministic initials',
    (tester) async {
      final profile = const NostrProfile(
        displayName: 'Alice Nakamoto',
        picture: 'https://tracker.example.com/pixel.png',
      );
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: NostrAvatar.medium(pubkey: _pk(0x7a), profile: profile),
          ),
        ),
      );

      expect(find.byType(Image), findsNothing);
      expect(find.text('AN'), findsOneWidget);
    },
  );
}
