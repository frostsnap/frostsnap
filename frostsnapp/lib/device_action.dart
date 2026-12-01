import 'package:flutter/material.dart';
import 'package:frostsnap/theme.dart';
import 'dart:async';

/// Closes the route that `context` belongs to, even when a route above it hasn't closed yet, such
/// as a dialog this flow opened that is still being dismissed. `Navigator.pop` would close that one
/// instead. A route that is already gone is left alone.
void closeOwnRoute<T>(BuildContext context, [T? result]) {
  final route = ModalRoute.of(context);
  if (route == null || !route.isActive) return;
  if (route.isCurrent) {
    Navigator.of(context).pop(result);
  } else {
    Navigator.of(context).removeRoute(route, result);
  }
}

/// Leaves [route], closing anything still stacked on top of it, such as the
/// warning a back gesture brings up over an action dialog.
void leaveRoute(NavigatorState navigator, Route<dynamic> route) {
  if (!route.isActive) return;
  navigator.popUntil((current) => current == route);
  navigator.pop();
}

Future<T?> showDeviceActionDialog<T>({
  required BuildContext context,
  required Widget Function(BuildContext) builder,
  Future<T?>? complete,
}) async {
  var failed = false;
  BuildContext? dialogContext;
  // `complete` can resolve before the sheet first builds; the builder closes it then.
  var completed = false;
  T? completedWith;
  var closeScheduled = false;

  void close(T? result) {
    completed = true;
    completedWith = result;
    final sheet = dialogContext;
    if (sheet != null && sheet.mounted) closeOwnRoute(sheet, result);
  }

  complete?.then(close).catchError((error) {
    if (!failed && context.mounted) {
      ScaffoldMessenger.of(
        context,
      ).showSnackBar(SnackBar(content: Text("ERROR: $error")));
      close(null);
    }
  });

  final theme = Theme.of(context);
  final result = await showAppBottomSheet<T>(
    context,
    isDismissible: false,
    backgroundColor: Colors.transparent,
    builder: (BuildContext dialogContext_) {
      dialogContext = dialogContext_;
      if (completed && !closeScheduled) {
        closeScheduled = true;
        WidgetsBinding.instance.addPostFrameCallback((_) {
          if (dialogContext_.mounted)
            closeOwnRoute(dialogContext_, completedWith);
        });
      }
      return Align(
        alignment: Alignment.bottomCenter,
        child: Stack(
          children: [
            Container(
              padding: EdgeInsets.only(right: 24, left: 24, top: 3),
              decoration: BoxDecoration(
                color: theme.colorScheme.surfaceContainer,
                borderRadius: BorderRadius.vertical(top: Radius.circular(20)),
                boxShadow: const [
                  BoxShadow(blurRadius: 10, offset: Offset(0, -2)),
                ],
              ),
              child: ConstrainedBox(
                constraints: BoxConstraints(
                  maxWidth: 400.0,
                  maxHeight: MediaQuery.of(dialogContext_).size.height * 0.95,
                ),
                child: builder(dialogContext_),
              ),
            ),
            Positioned(
              top: 10,
              right: 10,
              child: IconButton(
                icon: Icon(Icons.close),
                onPressed: () {
                  if (dialogContext_.mounted) {
                    Navigator.pop(dialogContext_);
                  }
                },
              ),
            ),
          ],
        ),
      );
    },
  );

  dialogContext = null;
  if (result == null) {
    failed = true;
  }

  return result;
}

class DialogHeader extends StatelessWidget {
  final Widget child;

  const DialogHeader({super.key, required this.child});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Container(
      width: double.infinity,
      decoration: BoxDecoration(
        color: theme.colorScheme.surfaceContainer,
        border: Border(
          bottom: BorderSide(
            color: Theme.of(context).dividerColor, // Color of the divider
            width: 1.0, // Thickness of the divider
          ),
        ),
      ),
      padding: EdgeInsets.only(
        top: 15.0,
        bottom: 10.0,
        left: 25.0,
        right: 25.0,
      ),
      child: DefaultTextStyle(
        style: TextStyle(
          fontSize: 18.0,
          fontWeight: FontWeight.normal,
          //color: textPrimaryColor,
        ),
        child: Align(alignment: Alignment.topCenter, child: child),
      ),
    );
  }
}

class DialogFooter extends StatelessWidget {
  final Widget child; // Content of the header

  const DialogFooter({super.key, required this.child});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Container(
      width: double.infinity,
      decoration: BoxDecoration(
        color: theme
            .colorScheme
            .surfaceContainer, // Background color of the header
        border: Border(
          top: BorderSide(
            color: Theme.of(context).dividerColor, // Color of the divider
            width: 1.0, // Thickness of the divider
          ),
        ),
      ),
      padding: EdgeInsets.only(
        top: 15.0,
        bottom: 10.0,
        left: 25.0,
        right: 25.0,
      ), // Padding for the header
      child: DefaultTextStyle(
        style: TextStyle(
          fontSize: 18.0, // Default text size
          fontWeight: FontWeight.normal, // Default text weight
        ), // The content passed to the header
        child: Align(alignment: Alignment.topCenter, child: child),
      ),
    );
  }
}
