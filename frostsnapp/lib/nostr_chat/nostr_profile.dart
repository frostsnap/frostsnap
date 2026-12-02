import 'package:flutter/material.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';

/// Privacy-first local avatar widget: renders deterministic initials or a
/// person glyph without ever fetching peer-supplied remote image URLs.
class NostrAvatar extends StatelessWidget {
  final NostrProfile? profile;
  final PublicKey? pubkey;
  final double size;
  final VoidCallback? onTap;

  const NostrAvatar({
    super.key,
    this.profile,
    this.pubkey,
    this.size = 36,
    this.onTap,
  });

  /// Small avatar for chat messages (36dp)
  const NostrAvatar.small({super.key, this.profile, this.pubkey, this.onTap})
    : size = 36;

  /// Medium avatar for list items (48dp)
  const NostrAvatar.medium({super.key, this.profile, this.pubkey, this.onTap})
    : size = 48;

  /// Large avatar for profile pages (64dp)
  const NostrAvatar.large({super.key, this.profile, this.pubkey, this.onTap})
    : size = 64;

  String? get _displayName {
    final display = profile?.displayName?.trim();
    if (display != null && display.isNotEmpty) return display;
    final name = profile?.name?.trim();
    if (name != null && name.isNotEmpty) return name;
    return null;
  }

  String _initials(String name) {
    final parts = name.split(RegExp(r'\s+')).where((p) => p.isNotEmpty);
    final list = parts.toList();
    if (list.isEmpty) return '?';
    if (list.length == 1) {
      return list.first.characters.first.toUpperCase();
    }
    return '${list.first.characters.first}${list.last.characters.first}'
        .toUpperCase();
  }

  Color _deterministicBackground(ThemeData theme) {
    final key = pubkey;
    if (key == null) return theme.colorScheme.primaryContainer;
    final bytes = key.field0;
    final hueSeed = (bytes[0] << 8) | bytes[1];
    final hue = (hueSeed % 360).toDouble();
    final isDark = theme.brightness == Brightness.dark;
    return HSLColor.fromAHSL(1.0, hue, 0.35, isDark ? 0.30 : 0.82).toColor();
  }

  Color _deterministicForeground(ThemeData theme) {
    if (pubkey == null) return theme.colorScheme.onPrimaryContainer;
    return theme.brightness == Brightness.dark
        ? Colors.white.withValues(alpha: 0.92)
        : Colors.black.withValues(alpha: 0.82);
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final name = _displayName;

    final Widget avatar;
    if (name != null) {
      avatar = CircleAvatar(
        radius: size / 2,
        backgroundColor: _deterministicBackground(theme),
        child: Text(
          _initials(name),
          style: TextStyle(
            fontSize: size * 0.38,
            fontWeight: FontWeight.w600,
            color: _deterministicForeground(theme),
          ),
        ),
      );
    } else {
      avatar = CircleAvatar(
        radius: size / 2,
        backgroundColor: pubkey != null
            ? _deterministicBackground(theme)
            : theme.colorScheme.surfaceContainerHighest,
        child: Icon(
          Icons.person,
          size: size * 0.56,
          color: pubkey != null
              ? _deterministicForeground(theme)
              : theme.colorScheme.onSurfaceVariant,
        ),
      );
    }

    if (onTap != null) {
      return GestureDetector(onTap: onTap, child: avatar);
    }
    return avatar;
  }
}

/// Pure-Dart hex encoding of a 32-byte public key (avoids crossing FFI).
String pubkeyHex(PublicKey pubkey) {
  final buf = StringBuffer();
  for (final byte in pubkey.field0) {
    buf.write(byte.toRadixString(16).padLeft(2, '0'));
  }
  return buf.toString();
}

/// Plain-language display name from a participant's profile or key.
String getDisplayName(NostrProfile? profile, PublicKey? pubkey) {
  final display = profile?.displayName?.trim();
  if (display != null && display.isNotEmpty) return display;
  final name = profile?.name?.trim();
  if (name != null && name.isNotEmpty) return name;
  if (pubkey != null) {
    final hex = pubkeyHex(pubkey);
    final short = hex.length >= 6 ? hex.substring(0, 6) : hex;
    return 'Member $short';
  }
  return 'Unknown';
}

/// Shorten an npub for Advanced Settings / detail views.
String shortenNpub(String npub) {
  if (npub.length <= 16) return npub;
  return '${npub.substring(0, 12)}...${npub.substring(npub.length - 4)}';
}

/// Shorten a hex pubkey for Advanced Settings / detail views.
String shortenPubkeyHex(String hex) {
  if (hex.length <= 12) return hex;
  return '${hex.substring(0, 6)}...${hex.substring(hex.length - 4)}';
}
