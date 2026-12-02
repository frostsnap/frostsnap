import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/wallet_send.dart';
import 'package:google_fonts/google_fonts.dart';

/// The amount card's inner width on a 320-wide phone. The page's 16-pixel margins and the card's
/// 12-pixel padding come off each side.
const _narrowCardWidth = 320.0 - 2 * 16 - 2 * 12;

/// A little above iOS's largest accessibility size, which draws body text at 53 points against
/// the default 17.
const _largestTextScale = 3.2;

void main() {
  setUpAll(() {
    // The fonts the app ships, from its own assets, so widths are the ones a phone lays out.
    GoogleFonts.config.allowRuntimeFetching = false;
  });

  for (final count in [null, 1, 12, 1000]) {
    final value = count == null ? 'Automatic' : '$count selected';
    testWidgets('fits a 320-wide phone at the largest text size with $value', (
      tester,
    ) async {
      await tester.runAsync(
        () => GoogleFonts.pendingFonts([GoogleFonts.notoSansTextTheme()]),
      );
      await tester.pumpWidget(
        MaterialApp(
          theme: ThemeData(textTheme: GoogleFonts.notoSansTextTheme()),
          builder: (context, child) => MediaQuery(
            data: MediaQuery.of(
              context,
            ).copyWith(textScaler: const TextScaler.linear(_largestTextScale)),
            child: child!,
          ),
          // Scrolling, as the send page is, so the row takes all the height its text needs.
          home: Scaffold(
            body: SingleChildScrollView(
              child: Center(
                child: SizedBox(
                  width: _narrowCardWidth,
                  child: CoinsRow(selectedCount: count, onTap: () {}),
                ),
              ),
            ),
          ),
        ),
      );

      expect(find.text(value), findsOneWidget);
      expect(tester.takeException(), isNull, reason: 'nothing overflows');
    });
  }
}
