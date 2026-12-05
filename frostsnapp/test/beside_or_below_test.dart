import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/beside_or_below.dart';

const _startKey = Key('start');
const _endKey = Key('end');

/// A start box [startWidth] wide and an end box 50 wide, side by side or stacked in [width].
Widget _boxes({
  required double width,
  double startWidth = 40,
  TextDirection direction = TextDirection.ltr,
}) => Directionality(
  textDirection: direction,
  child: Align(
    alignment: Alignment.topLeft,
    child: SizedBox(
      width: width,
      child: BesideOrBelow(
        spacing: 10,
        start: SizedBox(key: _startKey, width: startWidth, height: 20),
        end: const SizedBox(key: _endKey, width: 50, height: 30),
      ),
    ),
  ),
);

/// Words 30 wide in the test font: each glyph is a square as wide as the font is tall.
const _words = TextStyle(fontSize: 10, height: 1);

void main() {
  testWidgets('puts end at the end of the line when both fit', (tester) async {
    await tester.pumpWidget(_boxes(width: 200));

    expect(
      tester.getRect(find.byKey(_startKey)),
      const Rect.fromLTWH(0, 5, 40, 20),
    );
    expect(
      tester.getRect(find.byKey(_endKey)),
      const Rect.fromLTWH(150, 0, 50, 30),
    );
    expect(tester.getSize(find.byType(BesideOrBelow)), const Size(200, 30));
  });

  testWidgets('puts end below start when it does not fit beside', (
    tester,
  ) async {
    await tester.pumpWidget(_boxes(width: 99));

    expect(
      tester.getRect(find.byKey(_startKey)),
      const Rect.fromLTWH(0, 0, 40, 20),
    );
    expect(
      tester.getRect(find.byKey(_endKey)),
      const Rect.fromLTWH(0, 20, 50, 30),
    );
    expect(tester.getSize(find.byType(BesideOrBelow)), const Size(99, 50));
  });

  testWidgets(
    'leaves start its longest word beside an end that fills its room',
    (tester) async {
      await tester.pumpWidget(
        Directionality(
          textDirection: TextDirection.ltr,
          child: Align(
            alignment: Alignment.topLeft,
            child: SizedBox(
              width: 200,
              child: BesideOrBelow(
                spacing: 10,
                start: const SizedBox(key: _startKey, width: 40, height: 20),
                end: Row(
                  key: _endKey,
                  children: const [SizedBox(width: 50, height: 30)],
                ),
              ),
            ),
          ),
        ),
      );

      expect(tester.takeException(), isNull);
      expect(tester.getRect(find.byKey(_startKey)).width, 40);
      expect(tester.getRect(find.byKey(_endKey)).left, 50);
    },
  );

  testWidgets('mirrors both layouts right to left', (tester) async {
    await tester.pumpWidget(_boxes(width: 200, direction: TextDirection.rtl));
    expect(tester.getRect(find.byKey(_startKey)).right, 200);
    expect(tester.getRect(find.byKey(_endKey)).left, 0);

    await tester.pumpWidget(_boxes(width: 99, direction: TextDirection.rtl));
    expect(tester.getRect(find.byKey(_startKey)).right, 99);
    expect(tester.getRect(find.byKey(_endKey)).right, 99);
  });

  testWidgets('wraps start by its words to keep end beside it', (tester) async {
    await tester.pumpWidget(
      Directionality(
        textDirection: TextDirection.ltr,
        child: Align(
          alignment: Alignment.topLeft,
          child: SizedBox(
            width: 100,
            child: BesideOrBelow(
              spacing: 10,
              start: const Text('aaa bbb ccc', style: _words),
              end: const SizedBox(key: _endKey, width: 50, height: 10),
            ),
          ),
        ),
      ),
    );

    // One 30-wide word fits in the 40 left beside the end box, so each word gets a line.
    final text = tester.getRect(find.byType(Text));
    expect(text.width, lessThanOrEqualTo(40));
    expect(text.height, 30);
    expect(tester.getRect(find.byKey(_endKey)).left, 50);
  });

  testWidgets('lays out across a minimum width it is stretched to', (
    tester,
  ) async {
    await tester.pumpWidget(
      Directionality(
        textDirection: TextDirection.ltr,
        child: OverflowBox(
          alignment: Alignment.topLeft,
          minWidth: 300,
          maxWidth: double.infinity,
          child: BesideOrBelow(
            spacing: 10,
            start: const SizedBox(key: _startKey, width: 40, height: 20),
            end: const SizedBox(key: _endKey, width: 50, height: 30),
          ),
        ),
      ),
    );

    expect(tester.getSize(find.byType(BesideOrBelow)).width, 300);
    expect(tester.getRect(find.byKey(_endKey)).right, 300);
  });

  testWidgets('gives a baseline in dry layout, as baseline rows need', (
    tester,
  ) async {
    await tester.pumpWidget(
      Directionality(
        textDirection: TextDirection.ltr,
        child: Align(
          alignment: Alignment.topLeft,
          child: IntrinsicHeight(
            child: Row(
              crossAxisAlignment: CrossAxisAlignment.baseline,
              textBaseline: TextBaseline.alphabetic,
              children: [
                SizedBox(
                  width: 70,
                  child: BesideOrBelow(
                    start: const Text('aaa', key: _startKey, style: _words),
                    end: const SizedBox(width: 50, height: 30),
                  ),
                ),
                const Text('x', key: _endKey, style: _words),
              ],
            ),
          ),
        ),
      ),
    );

    expect(tester.takeException(), isNull);
    expect(
      tester.getRect(find.byKey(_startKey)).bottom,
      tester.getRect(find.byKey(_endKey)).bottom,
      reason: 'the stacked start text shares the row baseline',
    );
  });
}
