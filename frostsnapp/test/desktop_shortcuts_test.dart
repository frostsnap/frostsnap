import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/desktop/app_commands.dart';
import 'package:frostsnap/desktop/app_intents.dart';
import 'package:frostsnap/desktop/desktop_wallet_view.dart';
import 'package:frostsnap/desktop/tx_table.dart';
import 'package:frostsnap/settings.dart';

import 'support/fakes.dart';

import 'support/native_menu.dart';

final macOS = TargetPlatformVariant.only(TargetPlatform.macOS);
final linux = TargetPlatformVariant.only(TargetPlatform.linux);
final materialMenus = TargetPlatformVariant({
  TargetPlatform.windows,
  TargetPlatform.linux,
});

/// Counts each command's invocations, so a test can see which one ran.
class CommandLog {
  final counts = <String, int>{};

  VoidCallback _count(String name) =>
      () => counts[name] = (counts[name] ?? 0) + 1;

  int operator [](String name) => counts[name] ?? 0;

  AppCommands commands({
    bool walletSelected = true,
    bool balanceHidden = false,
  }) => AppCommands(
    balanceHidden: balanceHidden,
    newWallet: _count('newWallet'),
    openSettings: _count('openSettings'),
    toggleHideBalance: _count('toggleHideBalance'),
    showTransactions: walletSelected ? _count('showTransactions') : null,
    showCoins: walletSelected ? _count('showCoins') : null,
    showAddresses: walletSelected ? _count('showAddresses') : null,
    openPsbt: walletSelected ? _count('openPsbt') : null,
    send: walletSelected ? _count('send') : null,
    receive: walletSelected ? _count('receive') : null,
  );
}

Future<void> setWindow(WidgetTester tester, Size size) async {
  tester.view.physicalSize = size;
  tester.view.devicePixelRatio = 1.0;
  addTearDown(tester.view.reset);
}

Future<void> chord(
  WidgetTester tester,
  LogicalKeyboardKey modifier,
  LogicalKeyboardKey key, {
  bool shift = false,
}) async {
  await tester.sendKeyDownEvent(modifier);
  if (shift) await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
  await tester.sendKeyEvent(key);
  if (shift) await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
  await tester.sendKeyUpEvent(modifier);
}

Widget harness(AppCommands commands, {Widget? body}) => MaterialApp(
  home: DesktopCommandScope(
    commands: commands,
    child: Scaffold(body: body ?? const Center(child: Text('home'))),
  ),
);

void main() {
  testWidgets('shortcut and menu invoke the same send intent on macOS', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final menu = NativeMenu(tester);
    final log = CommandLog();
    await tester.pumpWidget(harness(log.commands()));

    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.keyS);
    expect(log['send'], 1);

    await menu.select(tester, 'Send…');
    expect(log['send'], 2);
    expect(log.counts.keys, ['send']);
  }, variant: macOS);

  testWidgets('shortcut and menu invoke the same send intent on Linux', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final log = CommandLog();
    await tester.pumpWidget(harness(log.commands()));

    await chord(
      tester,
      LogicalKeyboardKey.controlLeft,
      LogicalKeyboardKey.keyS,
    );
    expect(log['send'], 1);

    await tester.tap(find.text('Wallet'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Send…'));
    await tester.pumpAndSettle();
    expect(log['send'], 2);
    expect(log.counts.keys, ['send']);
  }, variant: linux);

  testWidgets('every command has its documented key', (tester) async {
    await setWindow(tester, const Size(1280, 800));
    final log = CommandLog();
    await tester.pumpWidget(harness(log.commands()));
    const meta = LogicalKeyboardKey.metaLeft;

    await chord(tester, meta, LogicalKeyboardKey.keyN);
    await chord(tester, meta, LogicalKeyboardKey.keyO);
    await chord(tester, meta, LogicalKeyboardKey.keyR);
    await chord(tester, meta, LogicalKeyboardKey.comma);
    await chord(tester, meta, LogicalKeyboardKey.digit1);
    await chord(tester, meta, LogicalKeyboardKey.digit2);
    await chord(tester, meta, LogicalKeyboardKey.digit3);
    await chord(tester, meta, LogicalKeyboardKey.keyH, shift: true);

    expect(log.counts, {
      'newWallet': 1,
      'openPsbt': 1,
      'receive': 1,
      'openSettings': 1,
      'showTransactions': 1,
      'showCoins': 1,
      'showAddresses': 1,
      'toggleHideBalance': 1,
    });
  }, variant: macOS);

  test('plain letters are never shortcuts', () {
    for (final platform in TargetPlatform.values) {
      for (final activator in appShortcuts(platform).keys) {
        final key = activator as SingleActivator;
        expect(
          key.meta || key.control,
          isTrue,
          reason: '$key on $platform needs Cmd or Ctrl',
        );
      }
    }
  });

  testWidgets('shortcuts are ignored while a text field has focus', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final log = CommandLog();
    final field = TextEditingController();
    addTearDown(field.dispose);
    await tester.pumpWidget(
      harness(log.commands(), body: TextField(controller: field)),
    );
    await tester.tap(find.byType(TextField));
    await tester.pump();

    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.keyS);
    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.keyR);
    await tester.enterText(find.byType(TextField), 's');
    expect(log.counts, isEmpty);
    expect(field.text, 's');
  }, variant: macOS);

  testWidgets('shortcuts do nothing while a modal route is open', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final menu = NativeMenu(tester);
    final log = CommandLog();
    late BuildContext homeContext;
    var sheets = 0;
    final commands = log.commands();
    await tester.pumpWidget(
      harness(
        AppCommands(
          newWallet: commands.newWallet,
          openSettings: commands.openSettings,
          toggleHideBalance: commands.toggleHideBalance,
          send: () {
            commands.send!();
            sheets++;
            showDialog<void>(
              context: homeContext,
              builder: (_) => const AlertDialog(content: Text('Send sheet')),
            );
          },
        ),
        body: Builder(
          builder: (context) {
            homeContext = context;
            return const Text('home');
          },
        ),
      ),
    );

    // Two presses inside one frame: the second must not stack another sheet.
    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.keyS);
    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.keyS);
    await tester.pumpAndSettle();
    expect(sheets, 1);

    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.keyS);
    await menu.select(tester, 'Send…');
    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.keyN);
    await tester.pumpAndSettle();
    expect(sheets, 1);
    expect(log['newWallet'], 0);
    expect(find.text('Send sheet'), findsOneWidget);

    Navigator.of(homeContext).pop();
    await tester.pumpAndSettle();
    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.keyN);
    expect(log['newWallet'], 1);
  }, variant: macOS);

  testWidgets('menu items grey out while a dialog is open', (tester) async {
    await setWindow(tester, const Size(1280, 800));
    final menu = NativeMenu(tester);
    late BuildContext home;
    await tester.pumpWidget(
      harness(
        CommandLog().commands(),
        body: Builder(
          builder: (context) {
            home = context;
            return const Text('home');
          },
        ),
      ),
    );
    expect(menu.item('Send…')!['enabled'], isTrue);

    showDialog<void>(context: home, builder: (_) => const Text('dialog'));
    await tester.pumpAndSettle();
    for (final label in ['Send…', 'Receive…', 'Settings…', 'Hide Balance']) {
      expect(menu.item(label)!['enabled'], isFalse, reason: label);
    }

    Navigator.of(home).pop();
    await tester.pumpAndSettle();
    expect(menu.item('Send…')!['enabled'], isTrue);
  }, variant: macOS);

  testWidgets('F10 opens the menu bar right after launch', (tester) async {
    await setWindow(tester, const Size(1280, 800));
    await tester.pumpWidget(harness(CommandLog().commands()));

    // Nothing clicked or tabbed to yet.
    await tester.sendKeyEvent(LogicalKeyboardKey.f10);
    await tester.pumpAndSettle();
    expect(find.text('New or Restore Wallet…'), findsOneWidget);
  }, variant: materialMenus);

  testWidgets('an app command closes an open row menu', (tester) async {
    await setWindow(tester, const Size(1280, 800));
    await tester.pumpWidget(
      harness(
        CommandLog().commands(),
        body: SettingsContext(
          settings: FakeSettings(),
          child: TxTable(
            rows: [TxTableRow.canonical(FakeTx('abc', delta: 5), balance: 5)],
            onOpen: (_) {},
            onCopyTxid: (_) {},
            onExplore: (_) {},
          ),
        ),
      ),
    );
    await tester.tap(find.text('Received'), buttons: kSecondaryButton);
    await tester.pumpAndSettle();
    expect(find.text('Copy transaction ID'), findsOneWidget);

    // A command that opens nothing on top, so only the command closes it.
    await chord(
      tester,
      LogicalKeyboardKey.metaLeft,
      LogicalKeyboardKey.keyH,
      shift: true,
    );
    await tester.pumpAndSettle();
    expect(find.text('Copy transaction ID'), findsNothing);
  }, variant: macOS);

  testWidgets(
    'no shortcuts on a phone',
    (tester) async {
      await setWindow(tester, const Size(1280, 800));
      final log = CommandLog();
      await tester.pumpWidget(harness(log.commands()));

      await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.keyS);
      await chord(
        tester,
        LogicalKeyboardKey.controlLeft,
        LogicalKeyboardKey.keyS,
      );
      expect(log.counts, isEmpty);
      expect(find.byType(MenuBar), findsNothing);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.android),
  );

  testWidgets('a small desktop window keeps its keys and menus', (
    tester,
  ) async {
    // The desktop keys and menus do not depend on the window's size.
    await setWindow(tester, const Size(390, 844));
    final menu = NativeMenu(tester);
    final log = CommandLog();
    await tester.pumpWidget(harness(log.commands()));

    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.keyS);
    expect(log['send'], 1);
    expect(menu.item('Send…'), isNotNull);
    expect(menu.item('Paste'), isNotNull);
  }, variant: macOS);

  testWidgets('menu items are disabled without a wallet and show their keys', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final log = CommandLog();
    await tester.pumpWidget(harness(log.commands(walletSelected: false)));

    await tester.tap(find.text('Wallet'));
    await tester.pumpAndSettle();
    final send = tester.widget<MenuItemButton>(
      find.widgetWithText(MenuItemButton, 'Send…'),
    );
    expect(send.onPressed, isNull);
    final key = send.shortcut! as SingleActivator;
    expect(key.trigger, LogicalKeyboardKey.keyS);
    expect((key.control, key.meta), (true, false));

    await chord(
      tester,
      LogicalKeyboardKey.controlLeft,
      LogicalKeyboardKey.keyS,
    );
    expect(log.counts, isEmpty);
  }, variant: linux);

  testWidgets('the command scope adds no tab stop of its own', (tester) async {
    await setWindow(tester, const Size(1280, 800));
    await tester.pumpWidget(
      harness(
        CommandLog().commands(),
        body: Row(
          children: [
            TextButton(onPressed: () {}, child: const Text('first')),
            TextButton(onPressed: () {}, child: const Text('last')),
          ],
        ),
      ),
    );
    String? focused() => FocusManager.instance.primaryFocus?.context
        ?.findAncestorWidgetOfExactType<TextButton>()
        ?.child
        .toString();

    await tester.sendKeyEvent(LogicalKeyboardKey.tab);
    await tester.pump();
    expect(focused(), contains('first'));

    // Back from the first control wraps to the last, not to an invisible stop.
    await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
    await tester.sendKeyEvent(LogicalKeyboardKey.tab);
    await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
    await tester.pump();
    expect(focused(), contains('last'));
  }, variant: macOS);

  testWidgets('the macOS Edit menu edits the focused text field', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final menu = NativeMenu(tester);
    final field = TextEditingController(text: 'bc1qexample');
    addTearDown(field.dispose);
    await tester.pumpWidget(
      harness(CommandLog().commands(), body: TextField(controller: field)),
    );
    await tester.tap(find.byType(TextField));
    await tester.pump();

    await menu.select(tester, 'Select All');
    expect(
      field.selection,
      const TextSelection(baseOffset: 0, extentOffset: 11),
    );
    for (final label in ['Undo', 'Redo', 'Cut', 'Copy', 'Paste']) {
      expect(menu.item(label), isNotNull, reason: label);
    }
  }, variant: macOS);

  testWidgets('the balance item says Show Balance while it is hidden', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final menu = NativeMenu(tester);
    final log = CommandLog();

    await tester.pumpWidget(harness(log.commands()));
    expect(menu.item('Hide Balance'), isNotNull);
    expect(menu.item('Show Balance'), isNull);

    await tester.pumpWidget(harness(log.commands(balanceHidden: true)));
    expect(menu.item('Show Balance'), isNotNull);
    expect(menu.item('Hide Balance'), isNull);
    await menu.select(tester, 'Show Balance');
    expect(log['toggleHideBalance'], 1);
  }, variant: macOS);

  testWidgets('the Material View menu names the balance item the same way', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    await tester.pumpWidget(
      harness(CommandLog().commands(balanceHidden: true)),
    );
    await tester.tap(find.text('View'));
    await tester.pumpAndSettle();
    expect(find.text('Show Balance'), findsOneWidget);
    expect(find.text('Hide Balance'), findsNothing);
  }, variant: linux);

  testWidgets(
    'F10 opens the menu bar from the keyboard, and F10 or Esc leaves it',
    (tester) async {
      await setWindow(tester, const Size(1280, 800));
      await tester.pumpWidget(
        harness(
          CommandLog().commands(),
          body: TextButton(onPressed: () {}, child: const Text('content')),
        ),
      );
      bool inMenuBar() =>
          FocusManager.instance.primaryFocus?.context
              ?.findAncestorWidgetOfExactType<MenuBar>() !=
          null;
      bool onContent() =>
          FocusManager.instance.primaryFocus?.context
              ?.findAncestorWidgetOfExactType<TextButton>() !=
          null;

      await tester.sendKeyEvent(LogicalKeyboardKey.tab);
      await tester.pump();
      expect(onContent(), isTrue);

      // F10 opens the first menu with the keyboard in it.
      await tester.sendKeyEvent(LogicalKeyboardKey.f10);
      await tester.pumpAndSettle();
      expect(inMenuBar(), isTrue);
      expect(find.text('New or Restore Wallet…'), findsOneWidget);
      // The arrow keys move on to the next menu.
      await tester.sendKeyEvent(LogicalKeyboardKey.arrowRight);
      await tester.pumpAndSettle();
      expect(find.text('Hide Balance'), findsOneWidget);

      // Esc closes it and hands the keyboard back.
      await tester.sendKeyEvent(LogicalKeyboardKey.escape);
      await tester.pumpAndSettle();
      expect(find.text('Hide Balance'), findsNothing);
      expect(onContent(), isTrue);

      // So does F10 a second time.
      await tester.sendKeyEvent(LogicalKeyboardKey.f10);
      await tester.pumpAndSettle();
      expect(inMenuBar(), isTrue);
      await tester.sendKeyEvent(LogicalKeyboardKey.f10);
      await tester.pumpAndSettle();
      expect(find.text('New or Restore Wallet…'), findsNothing);
      expect(onContent(), isTrue);
    },
    variant: materialMenus,
  );

  testWidgets('the Send button, its key and its menu item run one command', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final menu = NativeMenu(tester);
    final log = CommandLog();
    await tester.pumpWidget(
      harness(
        log.commands(),
        body: DesktopWalletActions(outgoing: 0, onMore: () {}),
      ),
    );

    await tester.tap(find.text('Send'));
    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.keyS);
    await menu.select(tester, 'Send…');
    expect(log.counts, {'send': 3});
  }, variant: macOS);

  testWidgets('the View menu switches to Coins and Addresses like the keys', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final menu = NativeMenu(tester);
    final log = CommandLog();
    await tester.pumpWidget(harness(log.commands()));

    await menu.select(tester, 'Coins');
    await menu.select(tester, 'Addresses');
    await menu.select(tester, 'Transactions');
    expect(log.counts, {
      'showCoins': 1,
      'showAddresses': 1,
      'showTransactions': 1,
    });
    expect(
      [
        for (final label in ['Transactions', 'Coins', 'Addresses'])
          menu.item(label)!['shortcutTrigger'],
      ],
      [
        LogicalKeyboardKey.digit1.keyId,
        LogicalKeyboardKey.digit2.keyId,
        LogicalKeyboardKey.digit3.keyId,
      ],
    );
  }, variant: macOS);

  testWidgets('⌘2 does nothing while a dialog is open', (tester) async {
    await setWindow(tester, const Size(1280, 800));
    final log = CommandLog();
    late BuildContext home;
    await tester.pumpWidget(
      harness(
        log.commands(),
        body: Builder(
          builder: (context) {
            home = context;
            return const Text('home');
          },
        ),
      ),
    );
    showDialog<void>(context: home, builder: (_) => const Text('dialog'));
    await tester.pumpAndSettle();
    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.digit2);
    await chord(tester, LogicalKeyboardKey.metaLeft, LogicalKeyboardKey.digit3);
    expect(log.counts, isEmpty);
  }, variant: macOS);
}
