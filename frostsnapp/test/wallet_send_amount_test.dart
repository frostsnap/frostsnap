import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/nonce_limit_warning.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_send_amount.dart';
import 'package:frostsnap/wallet_send_controllers.dart';
import 'package:frostsnap/wallet_send_recipient.dart';
import 'package:google_fonts/google_fonts.dart';

import 'support/display_settings.dart';
import 'support/fake_send_form.dart';
import 'support/rust_lib.dart';

const _address =
    'bc1p5cyxnuxmeuwuvkwfem96lqzszd02n6xdcjrs20cac6yqjjwudpxqkedrcr';

/// More inputs than the tests' wallets have coins, so nothing is capped.
const _plentyOfInputs = 100;

void main() {
  setUpAll(() async {
    GoogleFonts.config.allowRuntimeFetching = false;
    await initRustLibForTests();
  });

  late FakeSendForm form;
  late AmountInputController amount;
  late int maxInputs;
  late int confirms;

  setUp(() {
    form = FakeSendForm()..setRecipientWithUri(recipient: 0, uri: _address);
    // As the send page wires it.
    amount = AmountInputController(
      onAmountChanged: (sats) => sats == null
          ? form.clearAmount(recipient: 0)
          : form.setAmount(recipient: 0, amount: sats),
    );
    maxInputs = _plentyOfInputs;
    confirms = 0;
  });

  tearDown(() => amount.dispose());

  /// Pumps the card the way the send page shows it: rebuilt whenever the
  /// form reports a change.
  Future<void> pumpCard(WidgetTester tester) => tester.pumpWidget(
    SettingsContext(
      settings: DisplaySettingsOnly(),
      child: MaterialApp(
        home: Scaffold(
          body: ListenableBuilder(
            listenable: form,
            builder: (context, _) => SendAmountCard(
              form: form,
              amount: amount,
              maxInputs: maxInputs,
              onConfirm: () => confirms++,
            ),
          ),
        ),
      ),
    ),
  );

  Future<void> type(WidgetTester tester, String text) async {
    await tester.enterText(find.byType(TextField), text);
    await tester.pump();
  }

  Future<void> switchToBitcoin(WidgetTester tester) async {
    await tester.tap(find.text('sat'));
    await tester.pump();
  }

  bool isDoneEnabled(WidgetTester tester) =>
      tester
          .widget<IconButton>(find.widgetWithIcon(IconButton, Icons.done))
          .onPressed !=
      null;

  Future<void> pressDoneAndEnter(WidgetTester tester) async {
    await tester.tap(find.widgetWithIcon(IconButton, Icons.done));
    await tester.testTextInput.receiveAction(TextInputAction.done);
    await tester.pump();
  }

  final nonceLimitButton = find.byTooltip('Why is this limited?');

  // The parse error reports no amount, so Done must turn off at once and not
  // wait for an unrelated rebuild.
  testWidgets('Done turns off as soon as the field shows an error', (
    tester,
  ) async {
    await pumpCard(tester);
    await switchToBitcoin(tester);
    await type(tester, '0.0002');
    expect(isDoneEnabled(tester), isTrue);

    await type(tester, '0.000200001');

    expect(find.text('Too many decimal places.'), findsOneWidget);
    expect(isDoneEnabled(tester), isFalse);
  });

  testWidgets('neither Done nor Enter continues past a field error', (
    tester,
  ) async {
    await pumpCard(tester);
    await switchToBitcoin(tester);
    await type(tester, '0.0002');
    await type(tester, '0.000200001');

    await pressDoneAndEnter(tester);

    expect(confirms, 0);
  });

  // The field parses 329 fine; only the form knows it is dust.
  testWidgets('neither Done nor Enter continues below the dust limit', (
    tester,
  ) async {
    await pumpCard(tester);
    await type(tester, '329');

    await pressDoneAndEnter(tester);

    expect(find.textContaining('Minimum amount is'), findsOneWidget);
    expect(isDoneEnabled(tester), isFalse);
    expect(confirms, 0);
  });

  // Send Max off restores the field's amount; a field showing an error has
  // none to restore, only the kept last good one.
  testWidgets('Send Max off brings back no amount over a field error', (
    tester,
  ) async {
    await pumpCard(tester);
    await switchToBitcoin(tester);
    await type(tester, '0.0002');
    await type(tester, '0.000200001');

    await tester.tap(find.text('Send Max'));
    await tester.pump();
    await tester.tap(find.text('Send Max'));
    await tester.pump();

    expect(form.amountType, isNull);
    expect(find.text('Too many decimal places.'), findsOneWidget);
  });

  // The balance covers 800,000 sat, but two inputs can spend only 700,000.
  testWidgets('neither Done nor Enter continues past the nonce cap', (
    tester,
  ) async {
    form.coins = [400000, 300000, 300000];
    maxInputs = 2;
    await pumpCard(tester);
    await type(tester, '800000');

    await pressDoneAndEnter(tester);

    expect(find.text('Exceeds max by '), findsOneWidget);
    expect(find.text('100000 sat'), findsOneWidget);
    expect(isDoneEnabled(tester), isFalse);
    expect(confirms, 0);

    // In sat the error is plain text, so Send Max's figure is the only one.
    expect(tester.widget<SatoshiText>(find.byType(SatoshiText)).value, 700000);
    expect(nonceLimitButton, findsOneWidget);
    final warning = tester.widget<NonceLimitWarning>(
      find.byType(NonceLimitWarning),
    );
    expect(warning.action, NonceLimitedAction.send);
    expect(warning.maxInputs, 2);
    expect(warning.spendable, 700000);
    expect(warning.total, 1000000);
  });

  // 10,000 sat is within the balance but over what two inputs can spend.
  testWidgets('a BIP21 amount fills the field and is held to the nonce cap', (
    tester,
  ) async {
    form.coins = [6000, 3000, 3000];
    maxInputs = 2;
    final recipient = AddressInputController(form);
    addTearDown(recipient.dispose);
    recipient.controller.text = 'bitcoin:$_address?amount=0.0001';
    expect(submitRecipient(recipient, amount), isTrue);
    await pumpCard(tester);

    await pressDoneAndEnter(tester);

    expect(find.widgetWithText(TextField, '10000'), findsOneWidget);
    expect(find.text('Exceeds max by '), findsOneWidget);
    expect(find.text('1000 sat'), findsOneWidget);
    expect(confirms, 0);

    await type(tester, '9000');
    await pressDoneAndEnter(tester);

    expect(confirms, 2);
  });

  testWidgets('no nonce-limit button while the devices can sign it all', (
    tester,
  ) async {
    form.coins = [400000, 300000, 300000];
    maxInputs = 3;
    await pumpCard(tester);

    expect(nonceLimitButton, findsNothing);
  });

  // A spend landing in the wallet lowers what is available without the form
  // reporting a change. A press that finds the amount over the new limit
  // must show why it did not continue.
  for (final (key, press) in [
    (
      'Done',
      (WidgetTester tester) =>
          tester.tap(find.widgetWithIcon(IconButton, Icons.done)),
    ),
    (
      'Enter',
      (WidgetTester tester) =>
          tester.testTextInput.receiveAction(TextInputAction.done),
    ),
  ]) {
    testWidgets('$key over a limit the card does not show yet shows it', (
      tester,
    ) async {
      await pumpCard(tester);
      await type(tester, '25000');
      expect(isDoneEnabled(tester), isTrue);

      form.coins = [20000];
      await press(tester);
      await tester.pump();

      expect(confirms, 0);
      expect(find.text('Exceeds max by '), findsOneWidget);
      expect(find.text('5000 sat'), findsOneWidget);
      expect(isDoneEnabled(tester), isFalse);
    });
  }

  testWidgets('a valid amount continues by Done and by Enter', (tester) async {
    await pumpCard(tester);
    await type(tester, '25000');

    await pressDoneAndEnter(tester);

    expect(confirms, 2);
  });
}
