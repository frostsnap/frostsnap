import 'dart:ui' show AppExitType;

import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

/// Shown instead of the wallets when another Frostsnap process already has
/// this data directory open. Two apps writing one database could lose writes,
/// so this app leaves the database closed.
class DataDirInUseScreen extends StatelessWidget {
  const DataDirInUseScreen({super.key, this.quit = _exitApp});

  /// Ends the app. Tests swap it out, because the test binding refuses to exit.
  final VoidCallback quit;

  static const _maxTextWidth = 432.0;

  static void _exitApp() =>
      ServicesBinding.instance.exitApplication(AppExitType.required);

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Scaffold(
      body: SafeArea(
        child: Center(
          // Scrolls so large text never pushes Quit off the screen.
          child: SingleChildScrollView(
            padding: const EdgeInsets.all(24),
            child: ConstrainedBox(
              constraints: const BoxConstraints(maxWidth: _maxTextWidth),
              child: Column(
                mainAxisSize: MainAxisSize.min,
                children: [
                  Text(
                    'Another Frostsnap window already has this wallet data open, so close the other window first.',
                    style: theme.textTheme.titleMedium,
                    textAlign: TextAlign.center,
                  ),
                  const SizedBox(height: 24),
                  FilledButton(onPressed: quit, child: const Text('Quit')),
                ],
              ),
            ),
          ),
        ),
      ),
    );
  }
}
