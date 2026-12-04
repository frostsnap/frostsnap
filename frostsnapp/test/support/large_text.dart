import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/theme.dart';
import 'package:google_fonts/google_fonts.dart';

/// The narrowest phone the app supports, and a common one.
const phoneWidths = [320.0, 360.0];

/// Android's largest font size setting, and a common large one.
const largeTextScales = [2.0, 3.2];

/// Draws the next frames on a window [width] wide, with text at [textScale] times its size.
void setScreen(
  WidgetTester tester, {
  required double width,
  double height = 800,
  double textScale = 1,
}) {
  tester.view.physicalSize = Size(width, height);
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  tester.platformDispatcher.textScaleFactorTestValue = textScale;
  addTearDown(tester.platformDispatcher.clearTextScaleFactorTestValue);
}

/// Loads the fonts the app ships, from its own assets, so text is as wide as on a phone.
Future<void> loadAppFonts(WidgetTester tester) async {
  GoogleFonts.config.allowRuntimeFetching = false;
  await tester.runAsync(
    () => GoogleFonts.pendingFonts([
      GoogleFonts.notoSansMono(),
      GoogleFonts.notoSansTextTheme(),
    ]),
  );
}

/// The theme the app builds in `main.dart`.
ThemeData appTheme() {
  final base = ThemeData(
    useMaterial3: true,
    colorScheme: ColorScheme.fromSeed(
      brightness: Brightness.dark,
      seedColor: seedColor,
    ),
  );
  return base.copyWith(
    textTheme: GoogleFonts.notoSansTextTheme(base.textTheme),
  );
}

/// Whether every word fits on a line at [textScale]. At 3.2x a long word like "Consolidating" is
/// wider than a 320 px phone's whole row, and only a smaller font could keep it in one piece.
bool wordsFitAt(double textScale) => textScale <= 2;

/// Expects every piece of [text] painted whole: not faded at an edge, inside [within] on every
/// side, which is the screen when not given, and with no word broken across lines unless
/// [wholeWords] is false. A FittedBox that let text keep its width would paint it past its box
/// without an overflow error or a fade.
///
/// Text that shrinks to fit its row, as an amount wider than the row does, must still be drawn
/// no smaller than at normal text size when the screen's text is [textScale] times that size.
void expectWholeText(
  WidgetTester tester,
  Finder text, {
  Finder? within,
  bool wholeWords = true,
  double textScale = 1,
}) {
  expect(text, findsWidgets);
  final bounds = within == null
      ? Offset.zero & tester.view.physicalSize / tester.view.devicePixelRatio
      : tester.getRect(within);
  for (final element in text.evaluate()) {
    final paragraph = element.renderObject! as RenderParagraph;
    final plain = paragraph.text.toPlainText();
    expect(
      paragraph.debugHasOverflowShader,
      isFalse,
      reason: '"$plain" shows whole, not faded at the edge',
    );
    expect(
      paragraph.didExceedMaxLines,
      isFalse,
      reason: '"$plain" shows whole, not cut off after its last line',
    );
    expect(
      paragraph.textSize.width,
      lessThanOrEqualTo(paragraph.size.width + 0.5),
      reason: '"$plain" shows whole, not clipped at its side',
    );
    expect(
      paragraph.textSize.height,
      lessThanOrEqualTo(paragraph.size.height + 0.5),
      reason: '"$plain" shows whole, not clipped at its foot',
    );
    if (wholeWords) {
      expect(
        paragraph.size.width,
        greaterThanOrEqualTo(
          paragraph.getMinIntrinsicWidth(double.infinity) - 0.5,
        ),
        reason: 'the longest word of "$plain" fits on a line',
      );
    }
    final at = MatrixUtils.transformRect(
      paragraph.getTransformTo(null),
      Offset.zero & paragraph.size,
    );
    final reason = '"$plain" is painted inside its box';
    expect(at.left, greaterThanOrEqualTo(bounds.left - 0.5), reason: reason);
    expect(at.right, lessThanOrEqualTo(bounds.right + 0.5), reason: reason);
    expect(at.top, greaterThanOrEqualTo(bounds.top - 0.5), reason: reason);
    expect(at.bottom, lessThanOrEqualTo(bounds.bottom + 0.5), reason: reason);
    expect(
      at.height / paragraph.size.height * textScale,
      greaterThanOrEqualTo(1 - 0.01),
      reason: '"$plain" is drawn no smaller than at normal text size',
    );
  }
}

/// Expects [end] on the same line as [start] and after it, the way a row that fits lays them
/// out at normal text size.
void expectBeside(WidgetTester tester, Finder start, Finder end) {
  final a = tester.getRect(start.first);
  final b = tester.getRect(end.first);
  expect(b.left, greaterThan(a.right), reason: 'after it, not below it');
  expect((a.center.dy - b.center.dy).abs(), lessThan(1), reason: 'one line');
}

/// The paragraph whose whole text is [text].
Finder paragraphOf(String text) => find.byWidgetPredicate(
  (w) => w is RichText && w.text.toPlainText().trim() == text,
);

/// The paragraph a SatoshiText draws [digits] in, with its sign column and unit around them.
Finder amountOf(String digits) => find.byWidgetPredicate(
  (w) => w is RichText && w.text.toPlainText().contains(digits),
);

/// Expects every one of [finders] to end at the same right edge, the way a column of values
/// lines up at the end of its rows.
void expectSameRightEdge(WidgetTester tester, List<Finder> finders) {
  final rights = [for (final f in finders) tester.getRect(f.first).right];
  for (final right in rights) {
    expect(right, closeTo(rights.first, 0.5), reason: 'the values line up');
  }
}

class _Stub {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Settings that never change, which is all a SatoshiText needs to draw itself.
class StillSettings extends _Stub implements Settings {
  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  Stream<DisplaySettings> subDisplaySettings() => const Stream.empty();
}
