import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/nonce_limit_warning.dart';
import 'package:frostsnap/settings.dart';

import 'support/coin_fakes.dart';

Future<void> _show(WidgetTester tester, {int? chosenCoins, int? frozen}) =>
    tester.pumpWidget(
      SettingsContext(
        settings: FakeSettings(),
        child: MaterialApp(
          home: Scaffold(
            body: NonceLimitExplanation(
              action: NonceLimitedAction.send,
              maxInputs: 2,
              spendable: 15000,
              total: 20000,
              chosenCoins: chosenCoins,
              frozen: frozen,
              hasPendingSessions: false,
            ),
          ),
        ),
      ),
    );

void main() {
  group('the send limit explanation', () {
    testWidgets('calls the total owned when nothing is frozen', (tester) async {
      await _show(tester);

      expect(find.text('Spendable now'), findsOneWidget);
      expect(find.text('Owned'), findsOneWidget);
      expect(find.text('Frozen'), findsNothing);
    });

    testWidgets('says the total leaves frozen coins out, and shows them', (
      tester,
    ) async {
      await _show(tester, frozen: 300000);

      expect(find.text('Owned'), findsNothing);
      expect(find.text('Not frozen'), findsOneWidget);
      expect(find.text('Frozen'), findsOneWidget);
    });

    testWidgets('measures a manual choice against its own coins', (
      tester,
    ) async {
      await _show(tester, chosenCoins: 3, frozen: 300000);

      expect(
        find.text(
          'You chose 3 coins, and your devices can sign 2 coins at a time right now.',
        ),
        findsOneWidget,
      );
      expect(find.text('Chosen'), findsOneWidget);
      expect(find.text('Frozen'), findsNothing, reason: 'none can be chosen');
      expect(find.text('Choose at most 2 coins to send.'), findsOneWidget);
    });
  });
}
