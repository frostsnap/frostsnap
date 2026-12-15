import 'package:flutter/material.dart';
import 'package:frostsnap/desktop/app_commands.dart';

/// Closes a table row's menu once the user has moved on: when an app
/// command runs, or a page, sheet or dialog opens over the table. Left open,
/// the menu would wait under the new route and still show after it closes.
mixin ClosesRowMenu<T extends StatefulWidget> on State<T> {
  MenuController get rowMenu;

  Listenable? _commandRuns;

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    // A route opening on top makes this one no longer current. The menu
    // closes after the frame, since closing it rebuilds the overlay.
    if (ModalRoute.of(context)?.isCurrent == false) {
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (mounted) _closeRowMenu();
      });
    }
    final runs = DesktopCommandScope.commandRunsOf(context);
    if (runs != _commandRuns) {
      _commandRuns?.removeListener(_closeRowMenu);
      _commandRuns = runs?..addListener(_closeRowMenu);
    }
  }

  @override
  void dispose() {
    _commandRuns?.removeListener(_closeRowMenu);
    super.dispose();
  }

  void _closeRowMenu() {
    if (rowMenu.isOpen) rowMenu.close();
  }
}
