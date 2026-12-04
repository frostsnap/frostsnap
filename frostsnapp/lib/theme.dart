import 'dart:ui';

import 'package:flutter/material.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:frostsnap/beside_or_below.dart';
import 'package:frostsnap/copy_feedback.dart';
import 'package:frostsnap/maybe_fullscreen_dialog.dart';
import 'package:google_fonts/google_fonts.dart';
import 'package:sliver_tools/sliver_tools.dart';

final monospaceTextStyle = GoogleFonts.notoSansMono();
final blurFilter = ImageFilter.blur(sigmaX: 21, sigmaY: 21);
const seedColor = Color(0xFF1595B2);
const cautionColor = Colors.amber;
const double iconSize = 20.0;

/// M3 standard dialog constraints
const dialogConstraints = BoxConstraints(minWidth: 280, maxWidth: 560);

/// Converts bridge exceptions into text suitable for showing to a user.
///
/// Flutter Rust Bridge's [AnyhowException.toString] includes the Dart wrapper
/// name. The underlying Rust error message is the useful part.
String displayExceptionMessage(Object exception) =>
    exception is AnyhowException ? exception.message : exception.toString();

RoundedRectangleBorder cardShape(BuildContext context) =>
    RoundedRectangleBorder(
      borderRadius: BorderRadius.all(Radius.circular(28)),
      side: BorderSide(
        color: Theme.of(context).colorScheme.outlineVariant,
        width: 1,
      ),
    );

/// The left-hand label of a transaction-summary row — the send review and the consolidation
/// review are the same surface visually, so they share this rather than each inventing a style.
Widget summaryRowLabel(BuildContext context, String text) =>
    Text(text, style: Theme.of(context).textTheme.labelLarge);

/// A summary row's label and amount, side by side with the amount at the end. When the amount
/// doesn't fit beside the label with at least [spacing] between them, as at large text sizes on
/// a phone, it goes on its own line under the label. An amount wider than the whole row shrinks
/// to fit rather than fade its last digits.
///
/// The default [spacing] is a ListTile's gap between its leading widget and its title, where
/// these rows kept their label and amount before.
Widget labelAndAmount({
  required Widget label,
  required Widget amount,
  double spacing = 16.0,
}) => BesideOrBelow(
  start: label,
  end: FittedBox(fit: BoxFit.scaleDown, child: amount),
  spacing: spacing,
);

/// A summary row's label with an optional chip after it. When the chip doesn't fit beside the
/// label, as at large text sizes, it moves under the label whole. Its narrowest width is its
/// whole text, so a row puts its amount below sooner than break the chip onto two lines.
Widget summaryRowLabelWithChip(
  BuildContext context,
  String label, {
  String? chip,
}) => Wrap(
  spacing: 4.0,
  crossAxisAlignment: WrapCrossAlignment.center,
  children: [
    summaryRowLabel(context, label),
    if (chip != null) IntrinsicWidth(child: summaryRowChip(context, chip)),
  ],
);

/// A small chip annotating a summary row: 'Max' on an amount, the feerate on a fee.
Widget summaryRowChip(BuildContext context, String data) {
  final theme = Theme.of(context);
  return Card(
    color: theme.colorScheme.secondaryContainer,
    child: Padding(
      padding: EdgeInsets.symmetric(vertical: 2.0, horizontal: 6.0),
      child: Text(
        data,
        style: theme.textTheme.labelSmall?.copyWith(
          color: theme.colorScheme.onSecondaryContainer,
        ),
      ),
    ),
  );
}

Color tintSurfaceContainer(
  BuildContext context, {
  required Color tint,
  double elevation = 3.0,
}) => ElevationOverlay.applySurfaceTint(
  Theme.of(context).colorScheme.surfaceContainer,
  tint,
  elevation,
);

Color tintOnSurface(
  BuildContext context, {
  required Color tint,
  double elevation = 3.0,
}) => ElevationOverlay.applySurfaceTint(
  Theme.of(context).colorScheme.onSurface,
  tint,
  elevation,
);

/// A bottom-anchored bar (toolbar / action row) that owns its safe-area inset.
///
/// Use this — or `Scaffold.persistentFooterButtons` — for any custom
/// bottom-anchored controls. A plain `Scaffold.bottomNavigationBar` child is NOT
/// auto-inset by Flutter, so hand-building one is exactly how bottom controls end
/// up under the Android gesture bar.
class BottomActionBar extends StatelessWidget {
  final Widget child;
  final EdgeInsetsGeometry padding;

  const BottomActionBar({
    super.key,
    required this.child,
    this.padding = EdgeInsets.zero,
  });

  @override
  Widget build(BuildContext context) => SafeArea(
    top: false,
    child: Padding(padding: padding, child: child),
  );
}

/// Shows a modal bottom sheet that owns its bottom safe-area inset.
///
/// Flutter's `showModalBottomSheet(useSafeArea: true)` is `SafeArea(bottom:
/// false)` — it never insets the bottom, so action content would sit under the
/// Android gesture/navigation bar. This is the only sanctioned way to open a
/// bottom sheet; raw `showModalBottomSheet` is rejected by the lint guard so the
/// bottom inset can't be forgotten.
Future<T?> showAppBottomSheet<T>(
  BuildContext context, {
  required WidgetBuilder builder,
  Color? backgroundColor,
  bool isScrollControlled = true,
  bool isDismissible = true,
  bool showDragHandle = false,
  Clip? clipBehavior,
}) {
  // This is the one sanctioned showModalBottomSheet call; the
  // `check-safe-area-surfaces` lint guard forbids it everywhere else.
  return showModalBottomSheet<T>(
    context: context,
    backgroundColor: backgroundColor,
    isScrollControlled: isScrollControlled,
    isDismissible: isDismissible,
    showDragHandle: showDragHandle,
    clipBehavior: clipBehavior,
    useSafeArea: true,
    builder: (context) => SafeArea(top: false, child: builder(context)),
  );
}

Future<T?> showBottomSheetOrDialog<T>(
  BuildContext context, {
  required Widget Function(BuildContext, ScrollController) builder,
  Widget? title,
  Color? backgroundColor,
}) {
  final windowSize = WindowSizeContext.of(context);
  backgroundColor = backgroundColor ?? Theme.of(context).colorScheme.surface;
  final scrollController = ScrollController();

  final column = ConstrainedBox(
    constraints: BoxConstraints(maxWidth: 580),
    child: Column(
      mainAxisSize: MainAxisSize.min,
      children: [
        TopBar(
          title: title,
          backgroundColor: backgroundColor,
          scrollController: scrollController,
        ),
        Flexible(
          child: Builder(
            builder: (context) => builder(context, scrollController),
          ),
        ),
      ],
    ),
  );

  final result = windowSize != WindowSizeClass.compact
      ? showDialog<T>(
          context: context,
          builder: (context) => Dialog(
            backgroundColor: backgroundColor,
            clipBehavior: Clip.hardEdge,
            child: column,
          ),
        )
      : showAppBottomSheet<T>(
          context,
          clipBehavior: Clip.hardEdge,
          backgroundColor: backgroundColor,
          builder: (context) => column,
        );

  // FIXME: Actually this is not quite right since showDialog returns before the
  // route has been disposed in the lifecycle according to ChatGPT. The solution
  // is to make a stateful widget that handles this.
  result.whenComplete(scrollController.dispose);
  return result;
}

/// Shows a Material Design 3 error dialog
///
/// Uses error color scheme to clearly indicate something is wrong.
/// Follows Material Design 3 guidelines with max width of 560dp.
/// See: https://m3.material.io/components/dialogs/guidelines
Future<void> showErrorDialog(
  BuildContext context, {
  required Widget title,
  required Widget content,
  String actionLabel = 'OK',
  VoidCallback? onAction,
}) {
  return showDialog<void>(
    context: context,
    builder: (context) {
      final theme = Theme.of(context);
      final colorScheme = theme.colorScheme;

      return AlertDialog(
        // Material Design 3 spec: dialogs have a maximal width of 560dp
        // https://m3.material.io/components/dialogs/guidelines
        // Note: AlertDialog doesn't enforce this by default
        // See: https://github.com/flutter/flutter/issues/163709
        constraints: const BoxConstraints(maxWidth: 560),
        icon: Icon(Icons.error_outline, color: colorScheme.error, size: 24),
        iconPadding: const EdgeInsets.only(top: 24),
        title: DefaultTextStyle(
          style: theme.textTheme.headlineSmall!.copyWith(
            color: colorScheme.onSurface,
          ),
          child: title,
        ),
        content: DefaultTextStyle(
          style: theme.textTheme.bodyMedium!.copyWith(
            color: colorScheme.onSurfaceVariant,
          ),
          child: content,
        ),
        actions: [
          TextButton(
            onPressed: () {
              Navigator.of(context).pop();
              onAction?.call();
            },
            child: Text(actionLabel),
          ),
        ],
      );
    },
  );
}

/// Shows a Material Design 3 error dialog for exceptions
///
/// Displays exception details with scrollable content and a copy button
/// for reporting. Handles AnyhowException specially by extracting the message.
Future<void> showExceptionDialog(
  BuildContext context, {
  required String subtitle,
  required Object exception,
}) {
  return showDialog<void>(
    context: context,
    builder: (context) {
      final theme = Theme.of(context);
      final colorScheme = theme.colorScheme;
      final scrollController = ScrollController();

      final errorMessage = displayExceptionMessage(exception);

      return AlertDialog(
        constraints: const BoxConstraints(maxWidth: 560),
        title: Text(
          'Error',
          style: theme.textTheme.headlineSmall?.copyWith(
            color: colorScheme.onSurface,
          ),
        ),
        content: Container(
          decoration: BoxDecoration(
            color: colorScheme.errorContainer,
            borderRadius: BorderRadius.circular(12),
          ),
          padding: const EdgeInsets.all(16),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(
                Icons.error_outline,
                color: colorScheme.onErrorContainer,
                size: 32,
              ),
              const SizedBox(height: 12),
              Text(
                subtitle,
                style: theme.textTheme.titleMedium?.copyWith(
                  color: colorScheme.onErrorContainer,
                  fontWeight: FontWeight.w600,
                ),
              ),
              const SizedBox(height: 16),
              ConstrainedBox(
                constraints: const BoxConstraints(maxHeight: 300),
                child: Scrollbar(
                  controller: scrollController,
                  thumbVisibility: true,
                  child: SingleChildScrollView(
                    controller: scrollController,
                    child: SelectableText(
                      errorMessage,
                      style: theme.textTheme.bodyMedium?.copyWith(
                        color: colorScheme.onErrorContainer,
                      ),
                    ),
                  ),
                ),
              ),
            ],
          ),
        ),
        actions: [
          CopyTapTarget(
            data: errorMessage,
            builder: (ctx, onCopy, checked) => TextButton.icon(
              onPressed: onCopy,
              icon: CopyIcon(checked: checked),
              label: const Text('Copy'),
            ),
          ),
          FilledButton(
            onPressed: () => Navigator.of(context).pop(),
            child: const Text('OK'),
          ),
        ],
      );
    },
  );
}

String spacedHex(String input, {int groupSize = 4, int? groupsPerLine}) {
  StringBuffer result = StringBuffer();

  for (int i = 0; i < input.length; i++) {
    result.write(input[i]);

    // Add a space after every x characters
    if ((i + 1) % groupSize == 0) {
      if (groupsPerLine != null) {
        if ((i + 1) % (groupSize * groupsPerLine) == 0) {
          result.write('\n');
        } else {
          result.write(' ');
        }
      } else {
        result.write(' ');
      }
    }
  }

  // Ensure the last group has exactly x characters by adding spaces
  int remainder = input.length % groupSize;
  if (remainder > 0) {
    for (int i = 0; i < groupSize - remainder; i++) {
      result.write('\u00A0');
    }
  }
  return result.toString();
}

class TopBarSliver extends StatelessWidget {
  final Widget? title;
  final Widget? leading;
  final bool showCloseOnCompact;
  final bool showClose;
  final bool automaticallyImplyLeadingOnCompact;

  TopBarSliver({
    super.key,
    this.title,
    this.leading,
    this.showClose = true,
    this.showCloseOnCompact = true,
    this.automaticallyImplyLeadingOnCompact = false,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final windowSize = WindowSizeContext.of(context);
    final isFullscreen = windowSize == WindowSizeClass.compact;

    final closeButton = IconButton(
      onPressed: () => Navigator.pop(context, null),
      icon: Icon(Icons.close_rounded),
      tooltip: 'Close',
      style: IconButton.styleFrom(
        backgroundColor: theme.colorScheme.surfaceContainerHigh,
      ),
    );

    return isFullscreen
        ? SliverAppBar.large(
            pinned: true,
            title: title,
            automaticallyImplyLeading: automaticallyImplyLeadingOnCompact,
            leading: leading,
            actionsPadding: EdgeInsets.symmetric(horizontal: 8),
            actions: [if (showCloseOnCompact && showClose) closeButton],
          )
        : SliverPinnedHeader(
            child: TopBar(
              title: title,
              leadingButton: leading,
              showClose: showClose,
            ),
          );
  }
}

class TopBar extends StatefulWidget implements PreferredSizeWidget {
  static const headerPadding = EdgeInsets.fromLTRB(16, 12, 16, 16);
  static const animationDuration = Durations.short3;
  final Widget? title;
  final Color? backgroundColor;
  final ScrollController? scrollController;
  final Widget? leadingButton;
  final bool showClose;

  const TopBar({
    super.key,
    this.title,
    this.backgroundColor,
    this.scrollController,
    this.leadingButton,
    this.showClose = true,
  });

  @override
  Size get preferredSize => const Size.fromHeight(64.0);

  @override
  State<TopBar> createState() => _TopBarState();
}

class _TopBarState extends State<TopBar> {
  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final windowSize = WindowSizeContext.of(context);
    final isDialog = windowSize != WindowSizeClass.compact;

    final dragHandle = SizedBox(
      height: 16,
      child: Align(
        alignment: Alignment.bottomCenter,
        child: Container(
          width: 32,
          height: 4,
          decoration: BoxDecoration(
            color: theme.colorScheme.outline,
            borderRadius: BorderRadius.circular(2),
          ),
        ),
      ),
    );

    final leadingButton = widget.leadingButton;

    final headline = Padding(
      padding: TopBar.headerPadding,
      child: Row(
        spacing: 20,
        children: [
          if (leadingButton != null) leadingButton,
          Expanded(
            child: DefaultTextStyle(
              style: theme.textTheme.titleLarge!,
              child: widget.title ?? const SizedBox.shrink(),
            ),
          ),
          if (isDialog && widget.showClose)
            IconButton(
              onPressed: () => Navigator.pop(context),
              icon: Icon(Icons.close),
              style: IconButton.styleFrom(
                backgroundColor: theme.colorScheme.surfaceContainerHighest,
              ),
            ),
        ],
      ),
    );

    return Material(
      color: widget.backgroundColor,
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        mainAxisAlignment: MainAxisAlignment.spaceBetween,
        children: [
          isDialog ? SizedBox(height: 8) : dragHandle,
          headline,
          if (widget.scrollController != null)
            buildDivider(context, widget.scrollController!),
        ],
      ),
    );
  }

  Widget buildDivider(BuildContext context, ScrollController scrollController) {
    return ListenableBuilder(
      listenable: scrollController,
      builder: (context, _) {
        return AnimatedCrossFade(
          firstChild: Divider(height: 1),
          secondChild: SizedBox(height: 1),
          crossFadeState:
              scrollController.hasClients && scrollController.offset > 0
              ? CrossFadeState.showFirst
              : CrossFadeState.showSecond,
          duration: TopBar.animationDuration,
        );
      },
    );
  }
}
