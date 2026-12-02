import 'package:flutter/gestures.dart';
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/desktop/app_commands.dart';
import 'package:frostsnap/desktop/desktop_wallet_view.dart';
import 'package:frostsnap/desktop/tx_table.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';

import 'support/fakes.dart';
import 'support/fonts.dart';

final macOS = TargetPlatformVariant.only(TargetPlatform.macOS);

SigningState signing({
  required int got,
  required int needed,
  bool done = false,
}) {
  DeviceId device(int i) => DeviceId(field0: U8Array33(Uint8List(33)..[0] = i));
  return SigningState(
    sessionId: SignSessionId(field0: U8Array32(Uint8List(32))),
    gotShares: [for (var i = 0; i < got; i++) device(i)],
    neededFrom: [for (var i = 0; i < needed; i++) device(i)],
    finishedSignatures: done
        ? [EncodedSignature(field0: U8Array64(Uint8List(64)))]
        : null,
    connectedButNeedRequest: const [],
  );
}

Future<void> setWindow(WidgetTester tester, Size size) async {
  tester.view.physicalSize = size;
  tester.view.devicePixelRatio = 1.0;
  addTearDown(tester.view.reset);
}

Widget app(Widget child) => MaterialApp(
  home: SettingsContext(
    settings: FakeSettings(),
    child: Scaffold(body: child),
  ),
);

void main() {
  test('running balances end at the current balance', () {
    final txs = [
      FakeTx('c', delta: -300),
      FakeTx('b', delta: 1000),
      FakeTx('a', delta: 500),
    ];
    expect(runningBalances(txs, 1200), [1200, 1500, 500]);
  });

  test('balances stop where a transaction has an unknown effect', () {
    final txs = [
      FakeTx('c', delta: -300),
      FakeTx('b', delta: null),
      FakeTx('a', delta: 500),
    ];
    expect(runningBalances(txs, 1200), [1200, 1500, null]);
  });

  test('a send of unconfirmed incoming coins keeps older balances right', () {
    // TxState reports this wallet's balance as 0: the send counts, the
    // incoming coins it spends don't, and the total below zero shows as 0.
    final txs = [
      FakeTx('send', delta: -80000, confirmations: 0),
      FakeTx('incoming', delta: 100000, confirmations: 0, untrusted: true),
      FakeTx('deposit', delta: 10000),
    ];
    expect(runningBalances(txs, 0), [null, null, 10000]);
    // An unknown effect leaves nothing to count from.
    expect(runningBalances([FakeTx('send', delta: null)], 0), [null]);
  });

  testWidgets('pending and unbroadcast rows', (tester) async {
    await setWindow(tester, const Size(1280, 800));
    final canonical = [
      FakeTx('incoming', delta: 700, confirmations: 0, untrusted: true),
      FakeTx(
        'outgoing',
        delta: -200,
        confirmations: 0,
        outputsMine: [false, true],
      ),
      FakeTx('old', delta: 1000, confirmations: 3),
    ];
    // The header shows 800: the pending incoming 700 is not in it yet.
    final balances = runningBalances(canonical, 800);
    expect(balances, [null, 800, 1000]);

    final rows = [
      TxTableRow.unbroadcast(
        FakeTx('signing', delta: -50, seconds: null),
        signing(got: 1, needed: 2),
      ),
      TxTableRow.unbroadcast(
        FakeTx('signed', delta: -60, seconds: null),
        signing(got: 2, needed: 2, done: true),
      ),
      for (final (i, tx) in canonical.indexed)
        TxTableRow.canonical(tx, balance: balances[i]),
    ];

    expect(
      [for (final row in rows) (row.type, row.status, row.balance)],
      [
        ('Signing…', '1 signature left', null),
        ('Signed', 'Ready to broadcast', null),
        ('Received', 'Pending', null),
        ('Sent', 'Pending', 800),
        ('Received', '3 confirmations', 1000),
      ],
    );

    await tester.pumpWidget(
      app(
        TxTable(
          rows: rows,
          onOpen: (_) {},
          onCopyTxid: (_) {},
          onExplore: (_) {},
        ),
      ),
    );
    expect(find.text('Ready to broadcast'), findsOneWidget);
    expect(find.text('1 signature left'), findsOneWidget);
    expect(find.text('Pending'), findsNWidgets(2));
  });

  test('confirmations count up to six, then read Confirmed', () {
    String status(int confirmations) => TxTableRow.canonical(
      FakeTx('tx', delta: 5, confirmations: confirmations),
      balance: 5,
    ).status;
    expect(status(0), 'Pending');
    expect(status(1), '1 confirmation');
    expect(status(5), '5 confirmations');
    expect(status(6), 'Confirmed');
    expect(status(123456), 'Confirmed');
  });

  test('self-transfer shows the fee only', () {
    final row = TxTableRow.canonical(
      FakeTx('consolidate', delta: -250, outputsMine: [true, true]),
      balance: 5000,
    );
    expect(row.type, 'Self-transfer');
    expect(row.amount, -250);

    final payment = TxTableRow.canonical(
      FakeTx('pay', delta: -10250, outputsMine: [false, true]),
      balance: 5000,
    );
    expect(payment.type, 'Sent');
  });

  test('times under a day are relative, older ones absolute', () {
    final now = DateTime(2026, 11, 30, 12, 0);
    expect(txTimeLabel(null, now), '—');
    expect(txTimeLabel(DateTime(2026, 11, 30, 9, 0), now), '3 hours ago');
    expect(txTimeLabel(DateTime(2026, 11, 28, 7, 5), now), '2026-11-28 07:05');
  });

  testWidgets('a row click opens its details', (tester) async {
    await setWindow(tester, const Size(1280, 800));
    final opened = <String>[];
    await tester.pumpWidget(
      app(
        TxTable(
          rows: [TxTableRow.canonical(FakeTx('abc', delta: 5), balance: 5)],
          onOpen: (row) => opened.add(row.txid),
          onCopyTxid: (_) {},
          onExplore: (_) {},
        ),
      ),
    );
    await tester.tap(find.text('Received'));
    expect(opened, ['abc']);
  });

  testWidgets('Tab reaches each row and Enter opens it', (tester) async {
    await setWindow(tester, const Size(1280, 800));
    final opened = <String>[];
    await tester.pumpWidget(
      app(
        TxTable(
          rows: [
            TxTableRow.canonical(FakeTx('abc', delta: 5), balance: 5),
            TxTableRow.canonical(FakeTx('def', delta: 7), balance: 0),
          ],
          onOpen: (row) => opened.add(row.txid),
          onCopyTxid: (_) {},
          onExplore: (_) {},
        ),
      ),
    );

    await tester.sendKeyEvent(LogicalKeyboardKey.tab);
    await tester.sendKeyEvent(LogicalKeyboardKey.tab);
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await tester.pump();
    expect(opened, ['def']);
  });

  testWidgets('context menu lists copy/details/explorer', (tester) async {
    await setWindow(tester, const Size(1280, 800));
    final calls = <String>[];
    await tester.pumpWidget(
      app(
        TxTable(
          rows: [
            TxTableRow.canonical(FakeTx('abc', delta: 5), balance: 5),
            TxTableRow.canonical(FakeTx('def', delta: 7), balance: 0),
          ],
          onOpen: (row) => calls.add('open ${row.txid}'),
          onCopyTxid: (row) => calls.add('copy ${row.txid}'),
          onExplore: (row) => calls.add('explore ${row.txid}'),
        ),
      ),
    );

    await tester.tap(find.text('Received').first, buttons: kSecondaryButton);
    await tester.pumpAndSettle();
    expect(find.text('Copy transaction ID'), findsOneWidget);
    expect(find.text('Show details'), findsOneWidget);
    expect(find.text('View in block explorer'), findsOneWidget);
    await tester.tap(find.text('Copy transaction ID'));
    await tester.pumpAndSettle();

    // The keyboard reaches the same menu from a focused row.
    await tester.sendKeyEvent(LogicalKeyboardKey.tab);
    await tester.sendKeyEvent(LogicalKeyboardKey.tab);
    await tester.pump();
    await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
    await tester.sendKeyEvent(LogicalKeyboardKey.f10);
    await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
    await tester.pumpAndSettle();
    await tester.tap(find.text('View in block explorer'));
    await tester.pumpAndSettle();

    await tester.tap(find.text('Received').first, buttons: kSecondaryButton);
    await tester.pumpAndSettle();
    await tester.tap(find.text('Show details'));
    await tester.pumpAndSettle();

    expect(calls, ['copy abc', 'explore def', 'open abc']);
  });

  testWidgets('a menu opened from the keyboard takes the keyboard', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final calls = <String>[];
    await tester.pumpWidget(
      app(
        TxTable(
          rows: [
            TxTableRow.canonical(FakeTx('abc', delta: 5), balance: 5),
            TxTableRow.canonical(FakeTx('def', delta: 7), balance: 0),
          ],
          onOpen: (row) => calls.add('open ${row.txid}'),
          onCopyTxid: (row) => calls.add('copy ${row.txid}'),
          onExplore: (row) => calls.add('explore ${row.txid}'),
        ),
      ),
    );
    Future<void> openMenu() async {
      await tester.sendKeyDownEvent(LogicalKeyboardKey.shiftLeft);
      await tester.sendKeyEvent(LogicalKeyboardKey.f10);
      await tester.sendKeyUpEvent(LogicalKeyboardKey.shiftLeft);
      await tester.pumpAndSettle();
    }

    await tester.sendKeyEvent(LogicalKeyboardKey.tab);
    await openMenu();
    // Down moves through the menu, not to the next row under it.
    await tester.sendKeyEvent(LogicalKeyboardKey.arrowDown);
    await tester.sendKeyEvent(LogicalKeyboardKey.arrowDown);
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await tester.pumpAndSettle();
    expect(calls, ['explore abc']);

    // Escape closes the menu and the row has the keyboard again.
    await openMenu();
    await tester.sendKeyEvent(LogicalKeyboardKey.escape);
    await tester.pumpAndSettle();
    expect(find.text('Show details'), findsNothing);
    await tester.sendKeyEvent(LogicalKeyboardKey.enter);
    await tester.pump();
    expect(calls, ['explore abc', 'open abc']);
  });

  testWidgets(
    'a context menu opened before a refresh acts on the current row',
    (tester) async {
      await setWindow(tester, const Size(1280, 800));
      // Like the wallet view: each refresh builds new rows and a new lookup.
      var opens = <TxTableRow, String>{};
      final opened = <String>[];
      Widget table(String label) {
        final row = TxTableRow.canonical(FakeTx('abc', delta: 5), balance: 5);
        opens = {row: label};
        return app(
          TxTable(
            rows: [row],
            onOpen: (row) => opened.add(opens[row]!),
            onCopyTxid: (_) {},
            onExplore: (_) {},
          ),
        );
      }

      await tester.pumpWidget(table('first'));
      await tester.tap(find.text('Received'), buttons: kSecondaryButton);
      await tester.pumpAndSettle();
      await tester.pumpWidget(table('refreshed'));
      await tester.tap(find.text('Show details'));
      await tester.pumpAndSettle();
      expect(opened, ['refreshed']);
    },
  );

  testWidgets('rows grow to fit large text', (tester) async {
    await loadAppFonts(tester);
    // Windows offers up to 225% and GNOME up to 300%.
    tester.platformDispatcher.textScaleFactorTestValue = 2.5;
    addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
    await setWindow(tester, const Size(1280, 800));
    await tester.pumpWidget(
      MaterialApp(
        theme: appTheme(darkColorScheme()),
        home: SettingsContext(
          settings: FakeSettings(),
          child: Scaffold(
            body: Align(
              alignment: Alignment.topLeft,
              child: SizedBox(
                // What a small desktop window leaves beside the sidebar.
                width: 640,
                height: 600,
                child: Column(
                  children: [
                    DesktopWalletHeader(
                      name: 'Savings',
                      balance: DesktopBalance(
                        txStream: Stream.value(
                          const TxState(
                            txs: [],
                            balance: 1234567890,
                            untrustedPendingBalance: 50000,
                          ),
                        ),
                      ),
                      outgoing: 1,
                      onMore: () {},
                    ),
                    Expanded(
                      child: TxTable(
                        rows: [
                          TxTableRow.canonical(
                            FakeTx(
                              'abc',
                              delta: -12345678,
                              outputsMine: [false, true],
                            ),
                            balance: 1234567890,
                          ),
                        ],
                        onOpen: (_) {},
                        onCopyTxid: (_) {},
                        onExplore: (_) {},
                      ),
                    ),
                  ],
                ),
              ),
            ),
          ),
        ),
      ),
    );
    await tester.pump();

    expect(tester.takeException(), isNull);
    // The height each line needs, which a fixed row height would clip.
    double needs(String text) {
      final paragraph = tester.renderObject<RenderParagraph>(find.text(text));
      return paragraph.getMaxIntrinsicHeight(paragraph.size.width);
    }

    for (final (cell, row) in [('Sent', InkWell), ('Status', ConstrainedBox)]) {
      final box = find.ancestor(
        of: find.text(cell),
        matching: find.byType(row),
      );
      expect(
        tester.getSize(box.first).height,
        greaterThanOrEqualTo(needs(cell)),
        reason: cell,
      );
    }
  }, variant: macOS);

  testWidgets('the header keeps the balance full size at large text', (
    tester,
  ) async {
    await loadAppFonts(tester);
    tester.platformDispatcher.textScaleFactorTestValue = 2.5;
    addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
    await setWindow(tester, const Size(1280, 800));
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
                child: DesktopWalletHeader(
                  name: 'Savings',
                  balance: DesktopBalance(
                    txStream: Stream.value(
                      const TxState(
                        txs: [],
                        balance: 99 * 100000000 + 99999999,
                        untrustedPendingBalance: 0,
                      ),
                    ),
                  ),
                  outgoing: 0,
                  onMore: () {},
                ),
              ),
            ),
          ),
        ),
      ),
    );
    await tester.pump();

    expect(tester.takeException(), isNull);
    final fitted = tester.renderObject<RenderFittedBox>(
      find.descendant(
        of: find.byType(DesktopBalance),
        matching: find.byType(FittedBox),
      ),
    );
    expect(
      fitted.child!.size.width,
      lessThanOrEqualTo(fitted.size.width + 0.5),
      reason: 'the balance shrank to fit',
    );
    // The actions moved under it.
    expect(
      tester.getTopLeft(find.text('Receive')).dy,
      greaterThan(tester.getBottomLeft(find.byType(DesktopBalance)).dy),
    );
  }, variant: macOS);

  testWidgets(
    'the header actions wrap at 300% text with Ctrl hints',
    (tester) async {
      await loadAppFonts(tester);
      tester.platformDispatcher.textScaleFactorTestValue = 3.0;
      addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
      await setWindow(tester, const Size(1280, 800));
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
                  child: DesktopWalletHeader(
                    name: 'Savings',
                    balance: DesktopBalance(
                      txStream: Stream.value(
                        const TxState(
                          txs: [],
                          balance: 1234,
                          untrustedPendingBalance: 0,
                        ),
                      ),
                    ),
                    // The longest label, Continue, beside Ctrl+R and Ctrl+S.
                    outgoing: 1,
                    onMore: () {},
                  ),
                ),
              ),
            ),
          ),
        ),
      );
      await tester.pump();

      expect(tester.takeException(), isNull);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.linux),
  );

  testWidgets('header actions show their keys and run the same commands', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final ran = <String>[];
    await tester.pumpWidget(
      MaterialApp(
        home: DesktopCommandScope(
          commands: AppCommands(
            send: () => ran.add('send'),
            receive: () => ran.add('receive'),
          ),
          child: Scaffold(
            body: DesktopWalletActions(
              outgoing: 0,
              onMore: () => ran.add('more'),
            ),
          ),
        ),
      ),
    );

    expect(find.text('⌘R'), findsOneWidget);
    expect(find.text('⌘S'), findsOneWidget);
    await tester.tap(find.text('Receive'));
    await tester.tap(find.text('Send'));
    await tester.tap(find.byTooltip('More actions'));
    expect(ran, ['receive', 'send', 'more']);
  }, variant: macOS);

  testWidgets(
    'an unfinished send turns Send into Continue',
    (tester) async {
      await setWindow(tester, const Size(1280, 800));
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: DesktopWalletActions(outgoing: 2, onMore: () {}),
          ),
        ),
      );
      expect(find.text('Continue'), findsOneWidget);
      expect(find.text('Send'), findsNothing);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.linux),
  );

  testWidgets('the explorer is offered once a transaction is on the network', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final explored = <String>[];
    await tester.pumpWidget(
      app(
        TxTable(
          rows: [
            TxTableRow.unbroadcast(
              FakeTx('unsent', delta: -50, seconds: null),
              signing(got: 1, needed: 2),
            ),
            TxTableRow.canonical(FakeTx('mined', delta: 5), balance: 5),
          ],
          onOpen: (_) {},
          onCopyTxid: (_) {},
          onExplore: (row) => explored.add(row.txid),
        ),
      ),
    );
    MenuItemButton explorer() => tester.widget<MenuItemButton>(
      find.widgetWithText(MenuItemButton, 'View in block explorer'),
    );

    // Its txid would tell the explorer about it before it is broadcast.
    await tester.tap(find.text('Signing…'), buttons: kSecondaryButton);
    await tester.pumpAndSettle();
    expect(explorer().onPressed, isNull);
    await tester.tapAt(Offset.zero);
    await tester.pumpAndSettle();

    await tester.tap(find.text('Received'), buttons: kSecondaryButton);
    await tester.pumpAndSettle();
    expect(explorer().onPressed, isNotNull);
    await tester.tap(find.text('View in block explorer'));
    await tester.pumpAndSettle();
    expect(explored, ['mined']);
  });

  testWidgets('rows are announced as buttons', (tester) async {
    final semantics = tester.ensureSemantics();
    await setWindow(tester, const Size(1280, 800));
    await tester.pumpWidget(
      app(
        TxTable(
          rows: [TxTableRow.canonical(FakeTx('abc', delta: 5), balance: 5)],
          onOpen: (_) {},
          onCopyTxid: (_) {},
          onExplore: (_) {},
        ),
      ),
    );
    expect(
      tester.getSemantics(
        find.ancestor(
          of: find.text('Received'),
          matching: find.byType(MergeSemantics),
        ),
      ),
      containsSemantics(isButton: true, hasTapAction: true),
    );
    semantics.dispose();
  });

  testWidgets('a long history builds only the rows on screen', (tester) async {
    await setWindow(tester, const Size(1280, 800));
    final history = [
      for (var i = 0; i < 2000; i++)
        _CountingTx('tx$i', delta: i.isEven ? 5 : -3),
    ];
    await tester.pumpWidget(
      app(
        TxTable(
          rows: TxRows(unbroadcast: const [], history: history, balance: 1000),
          onOpen: (_) {},
          onCopyTxid: (_) {},
          onExplore: (_) {},
        ),
      ),
    );

    // Each read is a call into Rust in the app. 800 px shows about 18 rows.
    final read = history.where((tx) => tx.reads > 0).length;
    expect(read, lessThan(60));
  });

  testWidgets('amounts keep every digit at large text in a narrow window', (
    tester,
  ) async {
    await loadAppFonts(tester);
    tester.platformDispatcher.textScaleFactorTestValue = 2.5;
    addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
    await setWindow(tester, const Size(1280, 800));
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
                height: 700,
                child: TxTable(
                  rows: [
                    TxTableRow.canonical(
                      FakeTx(
                        'big',
                        delta: -(12 * 100000000 + 34567890),
                        outputsMine: [false, true],
                      ),
                      balance: 99 * 100000000 + 99999999,
                    ),
                  ],
                  onOpen: (_) {},
                  onCopyTxid: (_) {},
                  onExplore: (_) {},
                ),
              ),
            ),
          ),
        ),
      ),
    );
    await tester.pump();

    expect(tester.takeException(), isNull);
    final amounts = find.descendant(
      of: find.byType(SatoshiText),
      matching: find.byType(RichText),
    );
    expect(amounts, findsNWidgets(2));
    for (final amount in tester.renderObjectList<RenderParagraph>(amounts)) {
      expect(
        amount.size.width + 0.5,
        greaterThanOrEqualTo(amount.getMaxIntrinsicWidth(double.infinity)),
        reason: 'an amount lost digits',
      );
    }
    // The other columns keep their labels in full too.
    for (final label in ['Sent', 'Status', '1 confirmation', 'Balance']) {
      final text = tester.renderObject<RenderParagraph>(find.text(label));
      expect(
        text.size.width + 0.5,
        greaterThanOrEqualTo(text.getMaxIntrinsicWidth(double.infinity)),
        reason: label,
      );
    }
  }, variant: macOS);

  testWidgets('a narrow pane scrolls the table sideways and keeps its place', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    final rows = [
      for (var i = 0; i < 60; i++)
        TxTableRow.canonical(FakeTx('tx$i', delta: 5), balance: 5),
    ];
    Widget sized(double width) => app(
      Align(
        alignment: Alignment.topLeft,
        child: SizedBox(
          width: width,
          height: 600,
          child: TxTable(
            rows: rows,
            onOpen: (_) {},
            onCopyTxid: (_) {},
            onExplore: (_) {},
          ),
        ),
      ),
    );
    await tester.pumpWidget(sized(1000));
    ScrollableState list() => tester.state<ScrollableState>(
      find.descendant(
        of: find.byType(ListView),
        matching: find.byType(Scrollable),
      ),
    );
    list().position.jumpTo(800);
    await tester.pump();

    await tester.pumpWidget(sized(400));
    expect(tester.takeException(), isNull);
    expect(list().position.pixels, 800);
    // The columns keep their room, and the table scrolls sideways instead.
    final status = tester.renderObject<RenderParagraph>(find.text('Status'));
    expect(
      status.size.width + 0.5,
      greaterThanOrEqualTo(status.getMaxIntrinsicWidth(double.infinity)),
    );
  });

  testWidgets('a row menu closes when a page opens over the table', (
    tester,
  ) async {
    await setWindow(tester, const Size(1280, 800));
    await tester.pumpWidget(
      app(
        TxTable(
          rows: [TxTableRow.canonical(FakeTx('abc', delta: 5), balance: 5)],
          onOpen: (_) {},
          onCopyTxid: (_) {},
          onExplore: (_) {},
        ),
      ),
    );
    await tester.tap(find.text('Received'), buttons: kSecondaryButton);
    await tester.pumpAndSettle();
    expect(find.text('Copy transaction ID'), findsOneWidget);

    final navigator = Navigator.of(tester.element(find.byType(TxTable)));
    navigator.push(
      MaterialPageRoute<void>(builder: (_) => const Text('another page')),
    );
    await tester.pumpAndSettle();
    navigator.pop();
    await tester.pumpAndSettle();
    // Back on the table, the menu is gone rather than left behind.
    expect(find.text('Copy transaction ID'), findsNothing);
  });
}

/// Counts how often the table reads it, each read a call into Rust in the app.
class _CountingTx extends FakeTx {
  var reads = 0;

  _CountingTx(super.txid, {required super.delta});

  @override
  int? balanceDelta() {
    reads++;
    return super.balanceDelta();
  }

  @override
  int? timestamp() {
    reads++;
    return super.timestamp();
  }

  @override
  List<TxOutInfo> recipients() {
    reads++;
    return super.recipients();
  }
}
