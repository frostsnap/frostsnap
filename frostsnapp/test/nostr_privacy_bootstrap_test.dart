import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/nostr_chat/nostr_profile.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/lib.dart';

PublicKey _pk(int seed) {
  final bytes = Uint8List(32);
  bytes[0] = seed;
  return PublicKey(field0: U8Array32(bytes));
}

Future<SymmetricKey> _platformKey() async =>
    SymmetricKey(field0: U8Array32(Uint8List(32)..[0] = 1));

/// Dart only ever holds an identity as an opaque handle.
class _FakeIdentity implements NostrIdentity {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeNostrSettings implements NostrSettings {
  final _idCtrl = StreamController<PublicKey?>.broadcast();
  PublicKey? _pubkey;
  NostrIdentity? _identity;
  bool unreadable = false;
  int ensureCalls = 0;
  int clearCalls = 0;
  NostrProfile? storedProfile;

  @override
  Stream<PublicKey?> subIdentity() => _idCtrl.stream;

  @override
  PublicKey? current() => _pubkey;

  @override
  IdentityStatus identityStatus() {
    if (unreadable) return IdentityStatus.unreadable;
    return _identity == null ? IdentityStatus.none : IdentityStatus.unlocked;
  }

  @override
  Future<NostrIdentity> ensureGeneratedIdentity({
    required SymmetricKey key,
    String? displayName,
  }) async {
    ensureCalls++;
    if (unreadable) throw StateError("the stored identity won't open");
    if (_identity != null) return _identity!;
    final pk = _pk(0x42);
    _pubkey = pk;
    final generated = _FakeIdentity();
    _identity = generated;
    _idCtrl.add(pk);
    return generated;
  }

  @override
  Future<void> clearIdentity() async {
    clearCalls++;
    _identity = null;
    _pubkey = null;
    _idCtrl.add(null);
  }

  @override
  Future<NostrProfile?> cachedProfile({required PublicKey pubkey}) async =>
      storedProfile;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _FakeNostrClient implements NostrClient {
  int shutdownCalls = 0;

  @override
  Future<void> shutdown() async => shutdownCalls++;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Pumps a button that runs [ensureIdentity] and records what it returned.
class _EnsureHarness {
  NostrIdentity? result;
  bool finished = false;

  Future<void> pump(
    WidgetTester tester,
    _FakeNostrSettings settings, {
    Future<SymmetricKey> Function() identityKey = _platformKey,
  }) {
    return tester.pumpWidget(
      MaterialApp(
        home: NostrContext(
          nostrSettings: settings,
          identityKey: identityKey,
          child: Builder(
            builder: (context) => Scaffold(
              body: FilledButton(
                onPressed: () async {
                  result = await NostrContext.of(
                    context,
                  ).ensureIdentity(context);
                  finished = true;
                },
                child: const Text('Go'),
              ),
            ),
          ),
        ),
      ),
    );
  }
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
            identityKey: _platformKey,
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
      expect(first, isNotNull);
      expect(identical(second, first), isTrue);
      expect(settings.ensureCalls, 2);
      expect(settings.current(), isNotNull);
    },
  );

  testWidgets(
    'clearIdentity shuts down the client and empties the profile cache',
    (tester) async {
      final settings = _FakeNostrSettings()
        ..storedProfile = const NostrProfile(name: 'Bob');
      final client = _FakeNostrClient();
      late NostrContext nostr;
      await tester.pumpWidget(
        MaterialApp(
          home: NostrContext(
            nostrSettings: settings,
            identityKey: _platformKey,
            connect: (_) async => client,
            child: Builder(
              builder: (context) {
                nostr = NostrContext.of(context);
                return const SizedBox();
              },
            ),
          ),
        ),
      );

      expect(identical(await nostr.nostrClient, client), isTrue);
      final bob = _pk(0x07);
      nostr.getProfile(bob);
      await tester.pump();
      expect(nostr.getProfile(bob)?.name, 'Bob');
      final generation = nostr.transportGeneration.value;

      settings.storedProfile = null;
      await nostr.clearIdentity();

      expect(client.shutdownCalls, 1);
      expect(settings.clearCalls, 1);
      expect(nostr.transportGeneration.value, greaterThan(generation));
      expect(nostr.getProfile(bob), isNull);
    },
  );

  testWidgets(
    'keyring unavailable shows the keyring dialog and keeps remote features off',
    (tester) async {
      final settings = _FakeNostrSettings();
      final harness = _EnsureHarness();
      var keyRequests = 0;
      await harness.pump(
        tester,
        settings,
        identityKey: () async {
          keyRequests++;
          throw const NostrKeystoreUnavailable(
            noSecretService: true,
            detail: 'no session bus',
          );
        },
      );

      await tester.tap(find.text('Go'));
      await tester.pumpAndSettle();
      expect(find.text('Remote wallets need a system keyring'), findsOneWidget);

      await tester.tap(find.text('Try again'));
      await tester.pumpAndSettle();
      expect(keyRequests, 2);
      expect(find.text('Remote wallets need a system keyring'), findsOneWidget);

      await tester.tap(find.text('Close'));
      await tester.pumpAndSettle();
      expect(harness.finished, isTrue);
      expect(harness.result, isNull);
      expect(settings.ensureCalls, 0);
      expect(find.byType(AlertDialog), findsNothing);
    },
  );

  testWidgets(
    'an identity that will not open is kept until the user replaces it',
    (tester) async {
      final settings = _FakeNostrSettings()..unreadable = true;
      final harness = _EnsureHarness();
      await harness.pump(tester, settings);

      await tester.tap(find.text('Go'));
      await tester.pumpAndSettle();
      expect(find.text('Coordination key locked'), findsOneWidget);
      expect(find.text('Import key'), findsOneWidget);
      expect(find.text('Create new identity'), findsOneWidget);

      await tester.tap(find.text('Cancel'));
      await tester.pumpAndSettle();
      expect(harness.finished, isTrue);
      expect(harness.result, isNull);
      expect(settings.ensureCalls, 1);
      expect(settings.clearCalls, 0);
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
