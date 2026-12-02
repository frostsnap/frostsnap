import 'package:flutter/foundation.dart';

/// Platforms with a pointer, a keyboard and resizable windows.
bool isDesktopPlatform(TargetPlatform platform) => switch (platform) {
  TargetPlatform.macOS ||
  TargetPlatform.windows ||
  TargetPlatform.linux => true,
  TargetPlatform.android ||
  TargetPlatform.iOS ||
  TargetPlatform.fuchsia => false,
};

/// Whether to lay the app out as a desktop app: on every desktop platform,
/// at any window size. Tests pick the platform with
/// `debugDefaultTargetPlatformOverride`.
bool isDesktopLayout() => isDesktopPlatform(defaultTargetPlatform);
