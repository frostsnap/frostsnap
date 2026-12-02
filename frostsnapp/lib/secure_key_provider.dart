import 'dart:async';
import 'dart:io';
import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/keystore.dart';
import 'package:frostsnap/src/rust/lib.dart';

/// The platform key store couldn't hand over the key that seals the coordination key.
class NostrKeystoreUnavailable implements Exception {
  /// Linux has no Secret Service, so there's nowhere to keep the key.
  final bool noSecretService;
  final String detail;

  const NostrKeystoreUnavailable({
    required this.noSecretService,
    required this.detail,
  });

  @override
  String toString() => 'NostrKeystoreUnavailable($detail)';
}

/// Platform-agnostic interface for secure key management
abstract class SecureKeyProvider {
  /// Get or create the encryption key
  Future<SymmetricKey> getOrCreateKey();

  /// Check if authentication is required
  Future<bool> requiresAuthentication();

  /// Clear the authentication cache
  Future<void> clearKey();

  /// Delete the key from storage
  Future<void> deleteKey();

  /// The key that seals the Nostr coordination key at rest. It's separate from the wallet key,
  /// and clearing the identity keeps it. Throws [NostrKeystoreUnavailable] when the platform key
  /// store can't hand it over.
  Future<SymmetricKey> getNostrIdentityKey();

  /// Factory method to create the appropriate provider for the platform
  static SecureKeyProvider create() {
    if (Platform.isAndroid) {
      return AndroidSecureKeyProvider._();
    } else {
      return DesktopSecureKeyProvider._();
    }
  }

  /// Global singleton instance (lazy initialization)
  static SecureKeyProvider? _instance;
  static SecureKeyProvider get instance {
    _instance ??= create();
    return _instance!;
  }

  /// Convenience accessor for the app encryption key from the global instance.
  ///
  /// The Android side heals a permanently-invalidated key in place (deletes the
  /// dead alias and recreates it), so this always yields a working key or throws
  /// a genuine platform failure. A wallet that was under the old key then reads
  /// as wrong-key and drives per-wallet recovery.
  static Future<SymmetricKey> getEncryptionKey() => instance.getOrCreateKey();
}

/// Copies a secret to the clipboard. Android 13 and later mark the copy sensitive, which keeps
/// the secret out of the clipboard preview and keyboard suggestions.
Future<void> copySecretToClipboard(String secret) async {
  if (defaultTargetPlatform == TargetPlatform.android) {
    try {
      await AndroidSecureKeyProvider._channel.invokeMethod(
        'copySensitiveText',
        {'text': secret},
      );
      return;
    } catch (_) {
      // A plain copy still lets the user save the secret.
    }
  }
  await Clipboard.setData(ClipboardData(text: secret));
}

/// Android implementation using the native SecureKeyManager plugin
class AndroidSecureKeyProvider extends SecureKeyProvider {
  static const _channel = MethodChannel('com.frostsnap/secure_key');

  AndroidSecureKeyProvider._();

  @override
  Future<SymmetricKey> getOrCreateKey() async {
    final List<int> keyBytes = await _channel.invokeMethod('getOrCreateKey');
    // Create SymmetricKey directly without Rust call
    final array = U8Array32(Uint8List.fromList(keyBytes));
    return SymmetricKey(field0: array);
  }

  @override
  Future<bool> requiresAuthentication() async {
    return await _channel.invokeMethod('requiresAuthentication');
  }

  @override
  Future<void> clearKey() async {
    await _channel.invokeMethod('clearKey');
  }

  @override
  Future<void> deleteKey() async {
    await _channel.invokeMethod('deleteKey');
  }

  @override
  Future<SymmetricKey> getNostrIdentityKey() async {
    try {
      final List<int> keyBytes = await _channel.invokeMethod(
        'getNostrIdentityKey',
      );
      return SymmetricKey(field0: U8Array32(Uint8List.fromList(keyBytes)));
    } on PlatformException catch (e) {
      throw NostrKeystoreUnavailable(
        noSecretService: false,
        detail: e.message ?? e.code,
      );
    }
  }
}

/// iOS and desktop implementation. The wallet key is still a hardcoded placeholder, and the Nostr
/// identity key comes from the system keyring through Rust.
class DesktopSecureKeyProvider extends SecureKeyProvider {
  static final _tempKeyBytes = [
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
    0,
  ];

  DesktopSecureKeyProvider._();

  @override
  Future<SymmetricKey> getOrCreateKey() async {
    // Create SymmetricKey directly without Rust call
    final array = U8Array32(Uint8List.fromList(_tempKeyBytes));
    return SymmetricKey(field0: array);
  }

  @override
  Future<bool> requiresAuthentication() async {
    return false;
  }

  @override
  Future<void> clearKey() async {
    // No-op for desktop
  }

  @override
  Future<void> deleteKey() async {
    // No-op for desktop
  }

  @override
  Future<SymmetricKey> getNostrIdentityKey() async {
    try {
      return await nostrIdentityKey();
    } on KeystoreError catch (e) {
      throw switch (e) {
        KeystoreError_NoSecretService(:final field0) =>
          NostrKeystoreUnavailable(noSecretService: true, detail: field0),
        KeystoreError_Unavailable(:final field0) => NostrKeystoreUnavailable(
          noSecretService: false,
          detail: field0,
        ),
      };
    }
  }
}
