import 'dart:math' show max;

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';

/// The size a desktop window opens at.
const desktopDefaultWindowSize = Size(1280, 800);

/// The smallest desktop window: sidebar, header and every table column
/// show in full. Measured, not guessed: see `desktop_window_test.dart`.
/// The native runners enforce it; keep them in step.
const desktopMinWindowSize = Size(1030, 600);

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
/// at any window size. The window never gets small enough to need the phone
/// layout (see [desktopMinWindowSize]). Tests pick the platform with
/// `debugDefaultTargetPlatformOverride`.
bool isDesktopLayout() => isDesktopPlatform(defaultTargetPlatform);

/// Lays the home page out at [desktopMinWindowSize] or larger, and scrolls
/// it when the window is smaller. The native runners stop a window there,
/// but a tiling window manager may not, and squeezing the layout would cut
/// off columns. It wraps the page, not the app, so dialogs, sheets and
/// device prompts above the page still lay out against the real window.
class DesktopMinWindow extends StatefulWidget {
  /// Off only in the test that measures the minimum, so it measures what
  /// the layout needs rather than the scrolling below it.
  @visibleForTesting
  static bool enabled = true;

  final Widget child;

  const DesktopMinWindow({super.key, required this.child});

  @override
  State<DesktopMinWindow> createState() => _DesktopMinWindowState();
}

class _DesktopMinWindowState extends State<DesktopMinWindow> {
  final _vertical = ScrollController();
  final _horizontal = ScrollController();

  @override
  void dispose() {
    _vertical.dispose();
    _horizontal.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    if (!isDesktopLayout() || !DesktopMinWindow.enabled) return widget.child;
    final media = MediaQuery.of(context);
    final canvas = Size(
      max(media.size.width, desktopMinWindowSize.width),
      max(media.size.height, desktopMinWindowSize.height),
    );
    // The same tree at every size, so crossing the minimum keeps the app's
    // state. At or above it, nothing scrolls.
    return Scrollbar(
      controller: _vertical,
      child: SingleChildScrollView(
        controller: _vertical,
        child: Scrollbar(
          controller: _horizontal,
          child: SingleChildScrollView(
            controller: _horizontal,
            scrollDirection: Axis.horizontal,
            child: SizedBox.fromSize(
              size: canvas,
              child: MediaQuery(
                data: media.copyWith(size: canvas),
                child: widget.child,
              ),
            ),
          ),
        ),
      ),
    );
  }
}
