import 'package:collection/collection.dart';
import 'package:flutter/material.dart';

/// Starts signing from a page.
///
/// Starting awaits "Preparing signature…" and then Rust, and the page can change meanwhile. A
/// tap in the same batch of pointer events as the press runs before the page rebuilds, so
/// turning the button off isn't enough. One start runs at a time, the page holds still while it
/// runs, and a start goes on after each await only while its page is on top and shows what it
/// was started for.
mixin SigningStart<T extends StatefulWidget> on State<T> {
  bool _starting = false;

  /// Whether a start is running
  bool get starting => _starting;

  /// [page], held still while a start runs. It takes no input, and Back leaves it alone.
  Widget holdStill(Widget page) => PopScope(
    canPop: !_starting,
    child: AbsorbPointer(absorbing: _starting, child: page),
  );

  /// Runs [start] unless one is running. [start] is handed a check to make after each await. It
  /// says whether the page is still on top and [shows] reads as it did at the press.
  Future<void> startSigning(
    BuildContext context, {
    required List<Object?> Function() shows,
    required Future<void> Function(bool Function() unchanged) start,
  }) async {
    if (_starting) return;
    setState(() => _starting = true);
    try {
      final pressed = shows();
      bool unchanged() =>
          context.mounted &&
          (ModalRoute.of(context)?.isCurrent ?? false) &&
          const DeepCollectionEquality().equals(shows(), pressed);
      await start(unchanged);
    } finally {
      if (mounted) setState(() => _starting = false);
    }
  }
}
