import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/wallet_send.dart';

const _cantCoverFee = 'The selected coins can\'t cover the fee.';

/// Builds the line as the amount step does, and returns what it built.
Future<Widget?> _buildLine(
  WidgetTester tester, {
  required bool isSendMax,
  required Widget? amountErr,
}) async {
  Widget? line;
  await tester.pumpWidget(
    MaterialApp(
      home: Scaffold(
        body: Builder(
          builder: (context) {
            line = sendMaxErrorLine(
              context,
              isSendMax: isSendMax,
              amountErr: amountErr,
            );
            return line ?? const SizedBox.shrink();
          },
        ),
      ),
    ),
  );
  return line;
}

TextStyle? _styleOf(WidgetTester tester, Finder text) => tester
    .widget<RichText>(
      find.descendant(of: text, matching: find.byType(RichText)),
    )
    .text
    .style;

void main() {
  group('the line under the coins button', () {
    testWidgets('under send max, says why ✓ is disabled, as the field would', (
      tester,
    ) async {
      await _buildLine(
        tester,
        isSendMax: true,
        amountErr: const Text(_cantCoverFee),
      );

      final text = find.text(_cantCoverFee);
      expect(text, findsOneWidget);
      final theme = Theme.of(tester.element(text));
      final style = _styleOf(tester, text);
      expect(style?.color, theme.colorScheme.error);
      expect(style?.fontSize, theme.textTheme.bodySmall?.fontSize);
    });

    testWidgets('under send max, carries an error of any cause', (
      tester,
    ) async {
      await _buildLine(
        tester,
        isSendMax: true,
        amountErr: Row(
          mainAxisSize: MainAxisSize.min,
          children: const [Text('Minimum amount is '), Text('546 sat')],
        ),
      );

      expect(find.text('Minimum amount is '), findsOneWidget);
      expect(find.text('546 sat'), findsOneWidget);
    });

    testWidgets('without send max, is not there: the amount field says it', (
      tester,
    ) async {
      final line = await _buildLine(
        tester,
        isSendMax: false,
        amountErr: const Text(_cantCoverFee),
      );

      expect(line, isNull);
    });

    testWidgets('under send max with nothing wrong, is not there', (
      tester,
    ) async {
      final line = await _buildLine(tester, isSendMax: true, amountErr: null);

      expect(line, isNull);
    });
  });

  group('the signers step', () {
    test('goes back when a chosen coin went, though the amount still holds', () {
      // Two coins chosen and one spent: the amount counts only the one left, so it is still
      // valid, while the plan on screen spends the coin that went.
      expect(
        signersStepMustGoBack(amountValid: true, selectedCoinsGone: true),
        isTrue,
      );
    });

    test('goes back when the amount is no longer valid', () {
      expect(
        signersStepMustGoBack(amountValid: false, selectedCoinsGone: false),
        isTrue,
      );
    });

    test('stays while the amount holds and every chosen coin is there', () {
      expect(
        signersStepMustGoBack(amountValid: true, selectedCoinsGone: false),
        isFalse,
      );
    });
  });
}
