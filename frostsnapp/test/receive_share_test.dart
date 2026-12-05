import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/receive_amount.dart';
import 'package:frostsnap/receive_share.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/wallet_send_controllers.dart';
import 'package:google_fonts/google_fonts.dart';

import 'support/rust_lib.dart';

const _addressA =
    'bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr';
const _addressB =
    'bc1pp7w6kxnj7lzgm29pmuhezwl0vjdlcrthqukll5gn9xuqfq5n673smy4m63';

Address _address(String text) =>
    Address.fromString(s: text, network: BitcoinNetwork.bitcoin)!;

/// What the Share card handed to the page.
class _Shared {
  final copied = <String>[];
  final shownQr = <(String, RequestedAmount?)>[];
  final requests = <AmountRequest>[];

  /// Whether the page's copies work.
  bool copyWorks = true;

  /// When set, the next copy waits on this until the test completes it.
  Completer<void>? holdNextCopy;

  Future<bool> copy(String text) async {
    final hold = holdNextCopy;
    holdNextCopy = null;
    await hold?.future;
    if (copyWorks) copied.add(text);
    return copyWorks;
  }
}

Future<void> _pumpBody(
  WidgetTester tester,
  _Shared shared, {
  String address = _addressA,
  bool allowAmount = true,
}) => tester.pumpWidget(
  MaterialApp(
    home: Scaffold(
      body: ReceiveShareBody(
        address: _address(address),
        minNonDust: 330,
        allowAmount: allowAmount,
        onCopy: shared.copy,
        onRequestChanged: shared.requests.add,
        onShowQr: (data, amount) => shared.shownQr.add((data, amount)),
      ),
    ),
  ),
);

Future<void> _addAmount(WidgetTester tester, String text) async {
  await tester.tap(find.text('Add amount'));
  await tester.pump();
  await tester.enterText(find.byType(TextField), text);
  await tester.pump();
}

Finder _button(String label) => find.ancestor(
  of: find.text(label),
  matching: find.bySubtype<ButtonStyleButton>(),
);

bool _isEnabled(WidgetTester tester, String label) =>
    tester.widget<ButtonStyleButton>(_button(label)).enabled;

/// Taps [label] and lets the "Copied" flash run out.
Future<void> _tap(WidgetTester tester, String label) async {
  await tester.tap(_button(label));
  await tester.pump(const Duration(seconds: 1));
}

void main() {
  setUpAll(() async {
    GoogleFonts.config.allowRuntimeFetching = false;
    await initRustLibForTests();
  });

  late _Shared shared;
  setUp(() => shared = _Shared());

  testWidgets('Copy with no amount copies the bare address', (tester) async {
    await _pumpBody(tester, shared);

    await _tap(tester, 'Copy');

    expect(shared.copied, [_addressA]);
  });

  testWidgets('Copy with an amount copies the request', (tester) async {
    await _pumpBody(tester, shared);
    await _addAmount(tester, '25000');

    await _tap(tester, 'Copy request');

    expect(shared.copied.single, 'bitcoin:$_addressA?amount=0.00025');
  });

  testWidgets('the QR code carries what Copy copies', (tester) async {
    await _pumpBody(tester, shared);
    await _addAmount(tester, '25000');

    await _tap(tester, 'Copy request');
    await _tap(tester, 'QR Code');

    final (data, amount) = shared.shownQr.single;
    expect(data, shared.copied.single);
    expect(amount, const RequestedAmount(25000, AmountUnit.satoshi));
  });

  testWidgets('the QR code without an amount is a plain URI', (tester) async {
    await _pumpBody(tester, shared);

    await _tap(tester, 'QR Code');

    final (data, amount) = shared.shownQr.single;
    expect(data, 'bitcoin:$_addressA');
    expect(amount, isNull);
  });

  testWidgets('below dust disables Copy and QR Code', (tester) async {
    await _pumpBody(tester, shared);
    await _addAmount(tester, '100');

    await _tap(tester, 'Copy');
    await _tap(tester, 'QR Code');

    expect(find.text('Minimum amount is 330 sat'), findsOneWidget);
    expect(_isEnabled(tester, 'Copy'), isFalse);
    expect(_isEnabled(tester, 'QR Code'), isFalse);
    expect(shared.copied, isEmpty);
    expect(shared.shownQr, isEmpty);
  });

  testWidgets('an unparsable amount disables Copy and QR Code', (tester) async {
    await _pumpBody(tester, shared);
    await _addAmount(tester, '25000');
    await tester.enterText(find.byType(TextField), '99999999999999999999');
    await tester.pump();

    expect(_isEnabled(tester, 'Copy'), isFalse);
    expect(_isEnabled(tester, 'QR Code'), isFalse);
  });

  // The sat field's input filter would drop the dot, so the text is set
  // directly, with the field unfocused so nothing moves the cursor; switching
  // to BTC then shows exactly that text and cursor, and the field's text
  // listener stays quiet.
  testWidgets('switching units over a field error restores the request', (
    tester,
  ) async {
    await _pumpBody(tester, shared);
    await _addAmount(tester, '25000');
    FocusManager.instance.primaryFocus?.unfocus();
    await tester.pump();
    tester.widget<TextField>(find.byType(TextField)).controller!.text =
        '0.00025';
    await tester.pump();
    expect(_isEnabled(tester, 'Copy'), isFalse);

    await tester.tap(find.text('sat'));
    await tester.pump();
    await _tap(tester, 'Copy request');

    expect(shared.copied.single, 'bitcoin:$_addressA?amount=0.00025');
  });

  testWidgets('zero shares the bare address', (tester) async {
    await _pumpBody(tester, shared);
    await _addAmount(tester, '0');

    await _tap(tester, 'Copy');

    expect(shared.copied, [_addressA]);
  });

  testWidgets('removing an invalid amount shares the bare address', (
    tester,
  ) async {
    await _pumpBody(tester, shared);
    await _addAmount(tester, '100');
    await tester.tap(find.byTooltip('Remove amount'));
    await tester.pump();

    await _tap(tester, 'Copy');

    expect(shared.copied, [_addressA]);
  });

  testWidgets('the QR code gets the amount in the unit typed', (tester) async {
    await _pumpBody(tester, shared);
    await _addAmount(tester, '25000');
    await tester.tap(find.text('sat'));
    await tester.pump();

    await _tap(tester, 'QR Code');

    final (data, amount) = shared.shownQr.single;
    expect(data, 'bitcoin:$_addressA?amount=0.00025');
    expect(amount, const RequestedAmount(25000, AmountUnit.bitcoin));
  });

  testWidgets('switching address keeps the amount', (tester) async {
    await _pumpBody(tester, shared);
    await _addAmount(tester, '25000');

    await _pumpBody(tester, shared, address: _addressB);
    await _tap(tester, 'Copy request');

    expect(shared.copied.single, 'bitcoin:$_addressB?amount=0.00025');
  });

  testWidgets('change addresses offer no amount', (tester) async {
    await _pumpBody(tester, shared, allowAmount: false);

    await _tap(tester, 'Copy');

    expect(find.text('Add amount'), findsNothing);
    expect(shared.copied, [_addressA]);
  });

  testWidgets('Copy says Copied right after a tap', (tester) async {
    await _pumpBody(tester, shared);

    await tester.tap(_button('Copy'));
    await tester.pump();

    expect(find.text('Copied'), findsOneWidget);
    await tester.pump(const Duration(seconds: 1));
    expect(find.text('Copy'), findsOneWidget);
  });

  testWidgets('a copy that fails never says Copied', (tester) async {
    shared.copyWorks = false;
    await _pumpBody(tester, shared);

    await tester.tap(_button('Copy'));
    await tester.pump();

    expect(find.text('Copied'), findsNothing);
    expect(find.text('Copy'), findsOneWidget);
  });

  testWidgets('a copy that ends after a switch of address never says Copied', (
    tester,
  ) async {
    final copy = shared.holdNextCopy = Completer<void>();
    await _pumpBody(tester, shared);
    await tester.tap(_button('Copy'));
    await tester.pump();
    expect(find.text('Copied'), findsNothing, reason: 'still copying');

    await _pumpBody(tester, shared, address: _addressB);
    copy.complete();
    await tester.pump();

    expect(find.text('Copied'), findsNothing);
    expect(shared.copied, [_addressA]);
  });

  testWidgets('a copy that ends after the amount changed never says Copied', (
    tester,
  ) async {
    final copy = shared.holdNextCopy = Completer<void>();
    await _pumpBody(tester, shared);
    await tester.tap(_button('Copy'));
    await tester.pump();
    expect(find.text('Copied'), findsNothing, reason: 'still copying');

    await _addAmount(tester, '25000');
    copy.complete();
    await tester.pump();

    expect(find.text('Copied'), findsNothing);
    expect(shared.copied, [_addressA]);
  });

  testWidgets('a copy that fails right after one that worked stops saying '
      'Copied', (tester) async {
    await _pumpBody(tester, shared);
    await tester.tap(_button('Copy'));
    await tester.pump();
    expect(find.text('Copied'), findsOneWidget);

    shared.copyWorks = false;
    await tester.tap(_button('Copied'));
    await tester.pump();

    expect(find.text('Copied'), findsNothing);
    await tester.pump(const Duration(seconds: 1));
  });

  testWidgets('another address never says Copied for the last one', (
    tester,
  ) async {
    await _pumpBody(tester, shared);
    await tester.tap(_button('Copy'));
    await tester.pump();
    expect(find.text('Copied'), findsOneWidget);

    await _pumpBody(tester, shared, address: _addressB);

    expect(find.text('Copied'), findsNothing);
    await tester.pump(const Duration(seconds: 1));
  });

  testWidgets('an older copy that fails after a newer one worked keeps '
      'Copied', (tester) async {
    final first = shared.holdNextCopy = Completer<void>();
    await _pumpBody(tester, shared);
    await tester.tap(_button('Copy'));
    await tester.pump();
    await tester.tap(_button('Copy'));
    await tester.pump();
    expect(find.text('Copied'), findsOneWidget);

    shared.copyWorks = false;
    first.complete();
    await tester.pump();

    expect(find.text('Copied'), findsOneWidget);
    await tester.pump(const Duration(seconds: 1));
  });

  testWidgets('the card reports every request it asks for', (tester) async {
    await _pumpBody(tester, shared);

    await _addAmount(tester, '100');
    expect(shared.requests.last, const InvalidAmount());
    await tester.enterText(find.byType(TextField), '25000');
    await tester.pump();
    expect(
      shared.requests.last,
      const RequestedAmount(25000, AmountUnit.satoshi),
    );
    await tester.tap(find.byTooltip('Remove amount'));
    await tester.pump();
    expect(shared.requests.last, const NoAmount());
  });
}
