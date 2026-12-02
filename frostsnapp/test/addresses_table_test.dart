import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/desktop/addresses_table.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';

import 'support/fakes.dart';
import 'support/fonts.dart';

AddressRow row(
  int index, {
  bool change = false,
  bool used = false,
  int txs = 0,
  int balance = 0,
  bool next = false,
}) => AddressRow(
  index: index,
  address: '${change ? 'change' : 'receive'}-address-$index',
  isChange: change,
  used: used,
  txCount: txs,
  balance: balance,
  isNext: next,
);

final receive = [
  row(0, used: true, txs: 7),
  row(1, used: true, txs: 1, balance: 5000),
  row(2),
  row(3, next: true),
];
final change = [
  row(0, change: true, used: true, txs: 1, balance: 700),
  row(1, change: true, next: true),
];

class Calls {
  final log = <String>[];
  final read = <bool>[];
}

Widget table(Calls calls, {ThemeData? theme, List<AddressRow>? receiveRows}) =>
    MaterialApp(
      theme: theme,
      home: SettingsContext(
        settings: FakeSettings(),
        child: Scaffold(
          body: AddressesTable(
            rowsFor: (wantChange) {
              calls.read.add(wantChange);
              return wantChange ? change : receiveRows ?? receive;
            },
            scanAhead: 50,
            onCopy: (r) => calls.log.add('copy ${r.address}'),
            onVerify: (r) => calls.log.add('verify ${r.address}'),
            onShowInReceive: (r) => calls.log.add('show ${r.address}'),
          ),
        ),
      ),
    );

Future<void> setWindow(WidgetTester tester) async {
  tester.view.physicalSize = const Size(1280, 800);
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
}

void main() {
  testWidgets('receive and change each list their own addresses', (
    tester,
  ) async {
    await setWindow(tester);
    await tester.pumpWidget(table(Calls()));
    expect(find.text('receive-address-1'), findsOneWidget);
    expect(find.text('change-address-0'), findsNothing);

    await tester.tap(find.text('Change'));
    await tester.pumpAndSettle();
    expect(find.text('change-address-0'), findsOneWidget);
    expect(find.text('receive-address-1'), findsNothing);
  });

  testWidgets('rows show counts, balance, the next marker and the gap', (
    tester,
  ) async {
    await setWindow(tester);
    await tester.pumpWidget(table(Calls()));

    final balances = tester.widgetList<SatoshiText>(find.byType(SatoshiText));
    expect([for (final b in balances) b.value], [0, 5000, 0, 0]);
    expect(find.text('7'), findsOneWidget, reason: 'transactions at #0');
    expect(find.text('Used'), findsNWidgets(2));
    expect(find.text('Next'), findsOneWidget);

    // The gap starts after the last used address, #1.
    final gap = tester.getRect(find.byKey(const Key('address-gap')));
    expect(
      gap.top,
      greaterThan(tester.getRect(find.text('receive-address-1')).bottom),
    );
    expect(
      gap.bottom,
      lessThan(tester.getRect(find.text('receive-address-2')).top),
    );
    expect(find.textContaining('50 addresses'), findsOneWidget);
  });

  testWidgets('verify and show in Receive are offered on receive rows only', (
    tester,
  ) async {
    await setWindow(tester);
    final calls = Calls();
    await tester.pumpWidget(table(calls));

    await tester.tap(find.text('receive-address-3'), buttons: kSecondaryButton);
    await tester.pumpAndSettle();
    expect(find.text('Copy address'), findsOneWidget);
    expect(find.text('Show in Receive'), findsOneWidget);
    await tester.tap(find.text('Verify on device'));
    await tester.pumpAndSettle();

    await tester.tap(find.text('Change'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('change-address-0'), buttons: kSecondaryButton);
    await tester.pumpAndSettle();
    expect(find.text('Verify on device'), findsNothing);
    expect(find.text('Show in Receive'), findsNothing);
    await tester.tap(find.text('Copy change address…'));
    await tester.pumpAndSettle();
    await tester.tap(find.widgetWithText(FilledButton, 'Copy'));
    await tester.pumpAndSettle();

    expect(calls.log, ['verify receive-address-3', 'copy change-address-0']);
  });

  testWidgets('a change address is copied only past a warning', (tester) async {
    await setWindow(tester);
    final calls = Calls();
    await tester.pumpWidget(table(calls));
    await tester.tap(find.text('Change'));
    await tester.pumpAndSettle();

    await tester.tap(find.text('change-address-1'), buttons: kSecondaryButton);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Copy change address…'));
    await tester.pumpAndSettle();
    expect(find.text('Copy a change address?'), findsOneWidget);
    await tester.tap(find.text('Cancel'));
    await tester.pumpAndSettle();
    expect(calls.log, isEmpty);
  });

  testWidgets('a click or Enter on a row opens its menu', (tester) async {
    await setWindow(tester);
    final calls = Calls();
    await tester.pumpWidget(table(calls));

    await tester.tap(find.text('receive-address-3'));
    await tester.pumpAndSettle();
    expect(find.text('Verify on device'), findsOneWidget);
    await tester.tapAt(Offset.zero);
    await tester.pumpAndSettle();
    expect(find.text('Verify on device'), findsNothing);

    // Afresh, so Tab starts from the top.
    await tester.pumpWidget(const SizedBox());
    await tester.pumpWidget(table(calls));
    // Past the Receive and Change switch to the first address.
    for (var i = 0; i < 3; i++) {
      await tester.sendKeyEvent(LogicalKeyboardKey.tab);
    }
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await tester.pumpAndSettle();
    // The keyboard is in the menu: Down then Enter picks its second item.
    await tester.sendKeyEvent(LogicalKeyboardKey.arrowDown);
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await tester.pumpAndSettle();
    expect(calls.log, ['verify receive-address-0']);
  });

  testWidgets(
    'Enter after a cancelled click still opens the menu by keyboard',
    (tester) async {
      await setWindow(tester);
      final calls = Calls();
      await tester.pumpWidget(table(calls));
      // Past the Receive and Change switch to the first address.
      for (var i = 0; i < 3; i++) {
        await tester.sendKeyEvent(LogicalKeyboardKey.tab);
      }

      // A press that turns into a drag is no click.
      final press = await tester.startGesture(
        tester.getCenter(find.text('receive-address-0')),
      );
      // Held long enough to count as a press down, then dragged away.
      await tester.pump(const Duration(milliseconds: 300));
      await press.moveBy(const Offset(0, 300));
      await press.up();
      await tester.pumpAndSettle();
      expect(find.text('Verify on device'), findsNothing);

      await tester.sendKeyEvent(LogicalKeyboardKey.enter);
      await tester.pumpAndSettle();
      // The keyboard is in the menu: Down then Enter picks its second item.
      await tester.sendKeyEvent(LogicalKeyboardKey.arrowDown);
      await tester.sendKeyEvent(LogicalKeyboardKey.enter);
      await tester.pumpAndSettle();
      expect(calls.log, ['verify receive-address-0']);
    },
  );

  testWidgets('rows are announced as buttons', (tester) async {
    final semantics = tester.ensureSemantics();
    await setWindow(tester);
    await tester.pumpWidget(table(Calls()));
    expect(
      tester.getSemantics(
        find.ancestor(
          of: find.text('receive-address-2'),
          matching: find.byType(MergeSemantics),
        ),
      ),
      containsSemantics(isButton: true, hasTapAction: true),
    );
    semantics.dispose();
  });

  testWidgets('opening a menu reads no addresses', (tester) async {
    await setWindow(tester);
    final calls = Calls();
    await tester.pumpWidget(table(calls));
    final reads = calls.read.length;

    await tester.tap(find.text('receive-address-2'), buttons: kSecondaryButton);
    await tester.pumpAndSettle();
    expect(find.text('Copy address'), findsOneWidget);
    expect(calls.read.length, reads);
  });

  testWidgets('with nothing used yet, the gap starts above the first row', (
    tester,
  ) async {
    await setWindow(tester);
    await tester.pumpWidget(table(Calls(), receiveRows: [row(0, next: true)]));
    final gap = tester.getRect(find.byKey(const Key('address-gap')));
    expect(
      gap.bottom,
      lessThanOrEqualTo(tester.getRect(find.text('receive-address-0')).top),
    );
  });

  testWidgets('only the shown keychain is read', (tester) async {
    await setWindow(tester);
    final calls = Calls();
    await tester.pumpWidget(table(calls));
    expect(calls.read.toSet(), {false});

    await tester.tap(find.text('Change'));
    await tester.pumpAndSettle();
    expect(calls.read.last, isTrue);
  });

  testWidgets('the gap marker is announced', (tester) async {
    final semantics = tester.ensureSemantics();
    await setWindow(tester);
    await tester.pumpWidget(table(Calls()));
    expect(
      find.bySemanticsLabel(
        'The addresses below this line have no payments yet.',
      ),
      findsOneWidget,
    );
    semantics.dispose();
  });

  testWidgets('an address menu opened from the keyboard takes the keyboard', (
    tester,
  ) async {
    await setWindow(tester);
    final calls = Calls();
    await tester.pumpWidget(table(calls));

    // Past the Receive and Change switch to the first address.
    for (var i = 0; i < 3; i++) {
      await tester.sendKeyEvent(LogicalKeyboardKey.tab);
    }
    await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
    await tester.sendKeyEvent(LogicalKeyboardKey.f10);
    await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
    await tester.pumpAndSettle();
    expect(find.text('Verify on device'), findsOneWidget);

    // Down moves through the menu, not to the next address under it.
    await tester.sendKeyEvent(LogicalKeyboardKey.arrowDown);
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await tester.pumpAndSettle();
    expect(calls.log, ['verify receive-address-0']);
  });

  testWidgets('rows grow to fit large text', (tester) async {
    await loadAppFonts(tester);
    // Windows offers up to 225% and GNOME up to 300%.
    tester.platformDispatcher.textScaleFactorTestValue = 2.5;
    addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
    await setWindow(tester);
    await tester.pumpWidget(table(Calls(), theme: appTheme(darkColorScheme())));
    await tester.pump();

    expect(tester.takeException(), isNull);
    double needs(Finder text) {
      final paragraph = tester.renderObject<RenderParagraph>(text);
      return paragraph.getMaxIntrinsicHeight(paragraph.size.width);
    }

    final status = find.text('Next');
    final rowBox = find.ancestor(of: status, matching: find.byType(InkWell));
    expect(
      tester.getSize(rowBox.first).height,
      greaterThanOrEqualTo(needs(status)),
    );
    final heading = find.text('Transactions');
    final headingBox = find.ancestor(
      of: heading,
      matching: find.byType(ConstrainedBox),
    );
    expect(
      tester.getSize(headingBox.first).height,
      greaterThanOrEqualTo(needs(heading)),
    );
  });

  testWidgets('large text in a narrow pane cuts no balance and no label', (
    tester,
  ) async {
    await loadAppFonts(tester);
    tester.platformDispatcher.textScaleFactorTestValue = 2.5;
    addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
    await setWindow(tester);
    await tester.pumpWidget(
      MaterialApp(
        theme: appTheme(darkColorScheme()),
        home: SettingsContext(
          settings: FakeSettings(),
          child: Scaffold(
            body: Align(
              alignment: Alignment.topLeft,
              child: SizedBox(
                // What the minimum window leaves beside the sidebar.
                width: 670,
                height: 780,
                child: AddressesTable(
                  rowsFor: (_) => [
                    row(0, used: true, txs: 1234, balance: 9999999999),
                    row(1, next: true),
                  ],
                  scanAhead: 51,
                  onCopy: (_) {},
                  onVerify: (_) {},
                  onShowInReceive: (_) {},
                ),
              ),
            ),
          ),
        ),
      ),
    );
    await tester.pump();

    expect(tester.takeException(), isNull);
    final balances = find.descendant(
      of: find.byType(SatoshiText),
      matching: find.byType(RichText),
    );
    for (final text in tester.renderObjectList<RenderParagraph>(balances)) {
      expect(
        text.size.width + 0.5,
        greaterThanOrEqualTo(text.getMaxIntrinsicWidth(double.infinity)),
        reason: 'a balance lost digits',
      );
    }
    for (final label in ['Transactions', 'Balance', 'Status', 'Next', '1234']) {
      final text = tester.renderObject<RenderParagraph>(find.text(label));
      expect(
        text.size.width + 0.5,
        greaterThanOrEqualTo(text.getMaxIntrinsicWidth(double.infinity)),
        reason: label,
      );
    }
  });

  testWidgets('an address menu closes when a page opens over the table', (
    tester,
  ) async {
    await setWindow(tester);
    await tester.pumpWidget(table(Calls()));
    await tester.tap(find.text('receive-address-3'), buttons: kSecondaryButton);
    await tester.pumpAndSettle();
    expect(find.text('Verify on device'), findsOneWidget);

    final navigator = Navigator.of(tester.element(find.byType(AddressesTable)));
    navigator.push(
      MaterialPageRoute<void>(builder: (_) => const Text('another page')),
    );
    await tester.pumpAndSettle();
    navigator.pop();
    await tester.pumpAndSettle();
    expect(find.text('Verify on device'), findsNothing);
  });

  testWidgets('the note under the table says where the wallet watches', (
    tester,
  ) async {
    await setWindow(tester);
    await tester.pumpWidget(table(Calls()));
    expect(
      find.text(
        'The wallet watches the next 50 addresses after the last one shown. '
        'A payment to an address further out is not seen until the wallet '
        'reaches that address.',
      ),
      findsOneWidget,
    );
  });
}
