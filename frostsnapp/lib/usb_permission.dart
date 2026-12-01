import 'package:flutter/material.dart';
import 'package:frostsnap/serialport.dart';

/// Floats a notice above every page while Android is blocking USB access to a
/// plugged in device.
class UsbPermissionPrompt extends StatelessWidget {
  const UsbPermissionPrompt({
    super.key,
    required this.handler,
    required this.child,
  });

  final HostPortHandler? handler;
  final Widget child;

  @override
  Widget build(BuildContext context) {
    final handler = this.handler;
    if (handler == null) return child;

    return Stack(
      children: [
        child,
        Positioned(
          left: 16,
          right: 16,
          bottom: MediaQuery.viewPaddingOf(context).bottom + 64 + 16,
          child: ValueListenableBuilder(
            valueListenable: handler.permissionStatus,
            builder: (context, status, _) => AnimatedSwitcher(
              duration: const Duration(milliseconds: 160),
              child: switch (status) {
                UsbPermissionStatus.denied => _UsbPermissionCard(
                  key: const ValueKey(UsbPermissionStatus.denied),
                  message: 'Frostsnap needs permission to talk to your device.',
                  actionLabel: 'Retry',
                  onAction: handler.retryPermission,
                ),
                UsbPermissionStatus.asking => const _UsbPermissionCard(
                  key: ValueKey(UsbPermissionStatus.asking),
                  message:
                      'Your phone will ask if Frostsnap can use this device. Tap Allow.',
                ),
                UsbPermissionStatus.none => const SizedBox.shrink(),
              },
            ),
          ),
        ),
      ],
    );
  }
}

class _UsbPermissionCard extends StatelessWidget {
  const _UsbPermissionCard({
    super.key,
    required this.message,
    this.actionLabel,
    this.onAction,
  });

  final String message;
  final String? actionLabel;
  final VoidCallback? onAction;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final actionLabel = this.actionLabel;

    // Styled like the overlay snack in snackbar.dart
    return Material(
      elevation: 8,
      borderRadius: BorderRadius.circular(4),
      color: theme.colorScheme.inverseSurface,
      child: ConstrainedBox(
        constraints: const BoxConstraints(minHeight: 48),
        child: Padding(
          padding: const EdgeInsets.fromLTRB(16, 12, 12, 12),
          child: Row(
            spacing: 12,
            children: [
              Icon(Icons.usb, color: theme.colorScheme.onInverseSurface),
              Expanded(
                child: Text(
                  message,
                  style: TextStyle(color: theme.colorScheme.onInverseSurface),
                ),
              ),
              if (actionLabel != null)
                TextButton(
                  onPressed: onAction,
                  style: TextButton.styleFrom(
                    foregroundColor: theme.colorScheme.inversePrimary,
                  ),
                  child: Text(actionLabel),
                ),
            ],
          ),
        ),
      ),
    );
  }
}
