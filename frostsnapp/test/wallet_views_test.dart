import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/desktop/wallet_views.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/lib.dart';

KeyId key(int n) => KeyId(field0: U8Array32(Uint8List(32)..[0] = n));

void main() {
  test('each wallet keeps its own view', () {
    final views = WalletViews();
    addTearDown(views.dispose);
    expect(views.of(key(1)), WalletView.transactions);

    views.show(key(1), WalletView.coins);
    views.show(key(2), WalletView.addresses);
    expect(views.of(key(1)), WalletView.coins);
    expect(views.of(key(2)), WalletView.addresses);
    expect(views.of(key(3)), WalletView.transactions);
  });

  testWidgets(
    'the strip shows the view and its keys, and switches it',
    (tester) async {
      final picked = <WalletView>[];
      await tester.pumpWidget(
        MaterialApp(
          home: Scaffold(
            body: WalletViewStrip(
              view: WalletView.coins,
              onChanged: picked.add,
            ),
          ),
        ),
      );
      final strip = tester.widget<SegmentedButton<WalletView>>(
        find.byType(SegmentedButton<WalletView>),
      );
      expect(strip.selected, {WalletView.coins});
      expect(find.text('Transactions'), findsOneWidget);
      expect(find.text('Addresses'), findsOneWidget);

      await tester.tap(find.text('Addresses'));
      expect(picked, [WalletView.addresses]);
    },
    variant: TargetPlatformVariant.only(TargetPlatform.macOS),
  );
}
