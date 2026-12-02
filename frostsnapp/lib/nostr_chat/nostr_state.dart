import 'package:flutter/material.dart';
import 'package:frostsnap/nostr_chat/identity_dialogs.dart';
import 'package:frostsnap/nostr_chat/nostr_profile.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/stream_ext.dart';
import 'package:rxdart/rxdart.dart';

/// Provides [NostrSettings] and the shared [NostrClient] to the widget tree.
///
/// Primary flows call [ensureIdentity] to silently bootstrap a private,
/// unlinkable generated identity on first use — no account setup wizard or
/// cryptographic jargon is shown.
// ignore: must_be_immutable
class NostrContext extends InheritedWidget {
  final NostrSettings nostrSettings;
  late final BehaviorSubject<PublicKey?> identityStream;

  /// Hands over the key that seals the coordination key. Tests replace it.
  final Future<SymmetricKey> Function() _identityKey;
  final Future<NostrClient> Function(NostrSettings) _connect;

  final Map<String, BehaviorSubject<NostrProfile?>> _profileCache = {};
  final Set<String> _fetchingProfiles = {};
  NostrClient? _client;
  Future<NostrClient?>? _connectingAttempt;
  int _clientGeneration = 0;

  /// Increments whenever relay or SOCKS5 proxy settings are applied and the
  /// underlying [NostrClient] is recreated, so active channels rebind cleanly.
  final ValueNotifier<int> transportGeneration = ValueNotifier<int>(0);

  NostrContext({
    super.key,
    required this.nostrSettings,
    required super.child,
    Future<SymmetricKey> Function()? identityKey,
    Future<NostrClient> Function(NostrSettings)? connect,
  }) : _identityKey =
           identityKey ??
           (() => SecureKeyProvider.instance.getNostrIdentityKey()),
       _connect =
           connect ??
           ((settings) => NostrClient.connectFromSettings(settings: settings)) {
    identityStream = nostrSettings.subIdentity().toBehaviorSubject();
  }

  /// Reactive stream over a wallet's shared-mode flag.
  Stream<bool> watchCoordinationUi(AccessStructureRef asRef) => nostrSettings
      .accessStructure(accessStructureRef: asRef)
      .watch()
      .map((s) => s.coordinationUiEnabled);

  /// Sync read of a wallet's shared-mode flag.
  bool isCoordinationUiEnabled(AccessStructureRef asRef) => nostrSettings
      .isCoordinationUiEnabled(accessStructureId: asRef.accessStructureId);

  static NostrContext of(BuildContext context) {
    final widget = context.dependOnInheritedWidgetOfExactType<NostrContext>();
    assert(widget != null, 'No NostrContext found in widget tree');
    return widget!;
  }

  static NostrContext? maybeOf(BuildContext context) {
    return context.dependOnInheritedWidgetOfExactType<NostrContext>();
  }

  /// Current local pubkey. Throws if no identity is configured yet.
  PublicKey get myPubkey {
    final pk = identityStream.value ?? nostrSettings.current();
    if (pk == null) {
      throw StateError(
        'remote coordination identity not configured — '
        'call ensureIdentity() before accessing myPubkey',
      );
    }
    return pk;
  }

  bool get hasIdentity =>
      (identityStream.value ?? nostrSettings.current()) != null;

  /// The key that seals the coordination key. When the system keyring can't
  /// hand it over, a dialog explains why and offers a retry. Returns null
  /// when the user closes that dialog.
  Future<SymmetricKey?> identityKey(BuildContext context) async {
    while (true) {
      try {
        return await _identityKey();
      } on NostrKeystoreUnavailable catch (e) {
        if (!context.mounted) return null;
        final retry = await showKeystoreUnavailableDialog(context, e);
        if (!retry || !context.mounted) return null;
      }
    }
  }

  /// Silently opens the local coordination identity, or generates and saves a
  /// private one on first use. Returns null when the keyring can't hand over
  /// its key, or when the stored identity won't open and the user keeps it.
  Future<NostrIdentity?> ensureIdentity(
    BuildContext context, {
    String? displayName,
  }) async {
    while (true) {
      final key = await identityKey(context);
      if (key == null || !context.mounted) return null;
      try {
        return await nostrSettings.ensureGeneratedIdentity(
          key: key,
          displayName: displayName,
        );
      } catch (_) {
        if (nostrSettings.identityStatus() != IdentityStatus.unreadable) {
          rethrow;
        }
        if (!context.mounted) return null;
        final replaced = await showIdentityLockedDialog(context);
        if (!replaced || !context.mounted) return null;
      }
    }
  }

  /// Stream of local/in-channel profile updates for [pubkey].
  Stream<NostrProfile?> profileStream(PublicKey pubkey) {
    final hex = pubkeyHex(pubkey);
    _ensureProfileSubject(hex, pubkey);
    return _profileCache[hex]!.stream;
  }

  /// Cached local/in-channel profile for [pubkey] (may be null).
  NostrProfile? getProfile(PublicKey pubkey) {
    final hex = pubkeyHex(pubkey);
    _ensureProfileSubject(hex, pubkey);
    return _profileCache[hex]!.value;
  }

  void _ensureProfileSubject(String hex, PublicKey pubkey) {
    if (!_profileCache.containsKey(hex)) {
      _profileCache[hex] = BehaviorSubject.seeded(null);
      _fetchProfileFromCache(pubkey);
    }
  }

  /// Cache-only local lookup (never queries public relays for kind 0).
  Future<void> _fetchProfileFromCache(PublicKey pubkey) async {
    final hex = pubkeyHex(pubkey);
    if (_fetchingProfiles.contains(hex)) return;
    _fetchingProfiles.add(hex);

    try {
      // Reads the local cache directly, so showing a name never connects to a relay.
      final profile = await nostrSettings.cachedProfile(pubkey: pubkey);
      if (profile != null) {
        _profileCache[hex]?.add(profile);
      }
    } catch (e) {
      debugPrint('Failed to read cached profile for $hex: $e');
    } finally {
      _fetchingProfiles.remove(hex);
    }
  }

  /// Update the profile cache from channel events.
  void updateProfilesFromChannel(List<GroupMember> members) {
    for (final member in members) {
      final hex = pubkeyHex(member.pubkey);
      if (!_profileCache.containsKey(hex)) {
        _profileCache[hex] = BehaviorSubject.seeded(member.profile);
      } else if (member.profile != null) {
        _profileCache[hex]!.add(member.profile);
      }
    }
  }

  /// Update the profile cache for a single member from an in-channel profile.
  void updateMemberProfile(PublicKey pubkey, NostrProfile profile) {
    final hex = pubkeyHex(pubkey);
    if (!_profileCache.containsKey(hex)) {
      _profileCache[hex] = BehaviorSubject.seeded(profile);
    } else {
      _profileCache[hex]!.add(profile);
    }
  }

  /// Lazily initialized shared client configured with persisted relay URLs and
  /// optional SOCKS5 proxy. Deduplicates concurrent initialization and fails
  /// closed if persisted transport settings were corrupted on load.
  Future<NostrClient> get nostrClient async {
    while (true) {
      final existing = _client;
      if (existing != null) return existing;

      final inflight = _connectingAttempt;
      if (inflight != null) {
        final result = await inflight;
        if (result != null && identical(_client, result)) return result;
        continue;
      }

      final gen = _clientGeneration;
      late final Future<NostrClient?> attempt;
      attempt = _connect(nostrSettings).then(
        (client) async {
          if (identical(_connectingAttempt, attempt)) {
            _connectingAttempt = null;
          }
          if (gen != _clientGeneration) {
            await client.shutdown();
            return null;
          }
          _client = client;
          return client;
        },
        onError: (Object error, StackTrace stackTrace) {
          if (identical(_connectingAttempt, attempt)) {
            _connectingAttempt = null;
          }
          if (gen != _clientGeneration) {
            return null;
          }
          Error.throwWithStackTrace(error, stackTrace);
        },
      );
      _connectingAttempt = attempt;
      final result = await attempt;
      if (result != null && identical(_client, result)) return result;
    }
  }

  /// Shuts down any active or in-flight client after the relay or SOCKS5 proxy
  /// settings change. Nothing connects here. The next remote action connects
  /// with the new settings, and open channels are told to rebind onto them.
  Future<void> reconnectClient() async {
    await _dropClient();
    transportGeneration.value = _clientGeneration;
  }

  /// Deletes the coordination identity along with the cached group messages
  /// and member profiles. The client shuts down first, so nothing writes to
  /// the cache while Rust wipes it. Open channels then drop their handles.
  Future<void> clearIdentity() async {
    await _dropClient();
    try {
      await nostrSettings.clearIdentity();
    } finally {
      _profileCache.clear();
      _fetchingProfiles.clear();
      transportGeneration.value = _clientGeneration;
    }
  }

  Future<void> _dropClient() async {
    _clientGeneration += 1;
    final old = _client;
    _client = null;
    final pending = _connectingAttempt;
    _connectingAttempt = null;

    if (old != null) {
      await old.shutdown();
    }
    if (pending != null) {
      // The superseded attempt shuts down its own stale client before
      // resolving to null — wait for cleanup without double-shutting down.
      try {
        await pending;
      } catch (_) {}
    }
  }

  @override
  bool updateShouldNotify(NostrContext oldWidget) => false;
}

/// Builder widget for reactive identity updates downstream of [ensureIdentity].
class NostrIdentityBuilder extends StatelessWidget {
  final Widget Function(BuildContext, PublicKey) builder;

  const NostrIdentityBuilder({super.key, required this.builder});

  @override
  Widget build(BuildContext context) {
    final nostr = NostrContext.of(context);
    return StreamBuilder<PublicKey?>(
      stream: nostr.identityStream,
      initialData: nostr.identityStream.value ?? nostr.nostrSettings.current(),
      builder: (context, snap) {
        final pk = snap.data;
        if (pk == null) return const SizedBox.shrink();
        return builder(context, pk);
      },
    );
  }
}

/// StreamBuilder wrapper for the current user's profile based on identity.
class MyProfileBuilder extends StatelessWidget {
  final Widget Function(
    BuildContext context,
    PublicKey? pubkey,
    NostrProfile? profile,
  )
  builder;

  const MyProfileBuilder({super.key, required this.builder});

  @override
  Widget build(BuildContext context) {
    final nostr = NostrContext.of(context);
    return StreamBuilder<PublicKey?>(
      stream: nostr.identityStream,
      initialData: nostr.identityStream.value ?? nostr.nostrSettings.current(),
      builder: (context, idSnap) {
        final pubkey = idSnap.data;
        if (pubkey == null) {
          return builder(context, null, null);
        }
        return StreamBuilder<NostrProfile?>(
          stream: nostr.profileStream(pubkey),
          initialData: nostr.getProfile(pubkey),
          builder: (context, profileSnap) {
            return builder(context, pubkey, profileSnap.data);
          },
        );
      },
    );
  }
}

/// StreamBuilder wrapper for any participant's profile.
class ProfileBuilder extends StatelessWidget {
  final PublicKey pubkey;
  final Widget Function(BuildContext context, NostrProfile? profile) builder;

  const ProfileBuilder({
    super.key,
    required this.pubkey,
    required this.builder,
  });

  @override
  Widget build(BuildContext context) {
    final nostr = NostrContext.of(context);
    return StreamBuilder<NostrProfile?>(
      stream: nostr.profileStream(pubkey),
      initialData: nostr.getProfile(pubkey),
      builder: (context, snapshot) {
        return builder(context, snapshot.data);
      },
    );
  }
}
