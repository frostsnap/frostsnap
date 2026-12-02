import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/desktop/app_intents.dart';
import 'package:frostsnap/desktop/app_menu.dart';
import 'package:frostsnap/desktop/desktop_layout.dart';

/// What each app command does right now. A `null` command is unavailable,
/// e.g. Send with no wallet selected.
class AppCommands {
  final VoidCallback? newWallet;
  final VoidCallback? openPsbt;
  final VoidCallback? send;
  final VoidCallback? receive;
  final VoidCallback? openSettings;
  final VoidCallback? showTransactions;
  final VoidCallback? showCoins;
  final VoidCallback? showAddresses;
  final VoidCallback? toggleHideBalance;

  /// Whether the balance is hidden now, which names the toggle in the menu.
  final bool balanceHidden;

  const AppCommands({
    this.newWallet,
    this.openPsbt,
    this.send,
    this.receive,
    this.openSettings,
    this.showTransactions,
    this.showCoins,
    this.showAddresses,
    this.toggleHideBalance,
    this.balanceHidden = false,
  });

  VoidCallback? operator [](Intent intent) => switch (intent) {
    NewWalletIntent() => newWallet,
    OpenPsbtIntent() => openPsbt,
    SendIntent() => send,
    ReceiveIntent() => receive,
    OpenSettingsIntent() => openSettings,
    ShowTransactionsIntent() => showTransactions,
    ShowCoinsIntent() => showCoins,
    ShowAddressesIntent() => showAddresses,
    ToggleHideBalanceIntent() => toggleHideBalance,
    _ => null,
  };
}

/// Binds the app's keys and menu bar to [commands] in the desktop layout.
/// On phones it adds nothing.
class DesktopCommandScope extends StatefulWidget {
  final AppCommands commands;
  final Widget child;

  const DesktopCommandScope({
    super.key,
    required this.commands,
    required this.child,
  });

  /// Notifies its listeners each time an app command runs, so something
  /// left open on the page, such as a row's menu, can close.
  static Listenable? commandRunsOf(BuildContext context) =>
      context.getInheritedWidgetOfExactType<_CommandRunsScope>()?.runs;

  @override
  State<DesktopCommandScope> createState() => _DesktopCommandScopeState();

  /// Commands open sheets and pages, so they only run from the screen the
  /// user is looking at: never over a dialog or sheet, which would stack a
  /// second one, and never while typing, where the keys mean something else.
  static bool _isIdle(ModalRoute<Object?>? route) {
    if (route != null && !route.isCurrent) return false;
    final focused = FocusManager.instance.primaryFocus?.context;
    return focused == null ||
        focused.findAncestorWidgetOfExactType<EditableText>() == null;
  }
}

class _DesktopCommandScopeState extends State<DesktopCommandScope> {
  final _runs = _CommandRuns();

  @override
  void dispose() {
    _runs.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final commands = widget.commands;
    final child = widget.child;
    if (!isDesktopLayout()) return child;
    final platform = defaultTargetPlatform;
    final route = ModalRoute.of(context);
    bool canRun(Intent intent) => commands[intent] != null;
    // Greyed out over a dialog or sheet, where a command would do nothing.
    bool canRunNow(Intent intent) =>
        canRun(intent) && (route == null || route.isCurrent);

    return Shortcuts(
      shortcuts: appShortcuts(platform),
      child: Actions(
        actions: {
          for (final (intent, _) in appKeyBindings(platform))
            intent.runtimeType: _CommandAction(
              run: commands[intent],
              enabled: () =>
                  canRun(intent) && DesktopCommandScope._isIdle(route),
              onRun: _runs.ran,
            ),
        },
        child: AppMenuBar(
          platform: platform,
          balanceHidden: commands.balanceHidden,
          isEnabled: canRunNow,
          // Holds focus at start so the keys work before anything is
          // clicked, without becoming a tab stop of its own. It sits under
          // the menu bar, so F10 reaches the bar from it too.
          child: _CommandRunsScope(
            runs: _runs,
            child: Focus(autofocus: true, skipTraversal: true, child: child),
          ),
        ),
      ),
    );
  }
}

class _CommandRuns extends ChangeNotifier {
  void ran() => notifyListeners();
}

class _CommandRunsScope extends InheritedWidget {
  final _CommandRuns runs;

  const _CommandRunsScope({required this.runs, required super.child});

  @override
  bool updateShouldNotify(_CommandRunsScope oldWidget) =>
      runs != oldWidget.runs;
}

class _CommandAction extends Action<Intent> {
  final VoidCallback? run;
  final bool Function() enabled;
  final VoidCallback onRun;

  _CommandAction({
    required this.run,
    required this.enabled,
    required this.onRun,
  });

  @override
  bool isEnabled(Intent intent) => run != null && enabled();

  @override
  void invoke(Intent intent) {
    onRun();
    run!();
  }
}
