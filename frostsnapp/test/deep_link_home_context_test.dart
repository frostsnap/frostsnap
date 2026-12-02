import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/main.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';

void main() {
  testWidgets(
    'cold and warm frostsnap:// deep links intercept above MaterialApp and dispatch below HomeContext',
    (tester) async {
      final receivedLinks = <String>[];
      final homeContexts = <HomeContext?>[];

      await tester.pumpWidget(
        FrostsnapDeepLinkScope(
          builder: (context, deepLinks) => MaterialApp(
            initialRoute: '/',
            home: MyHomePage(
              initialLink:
                  'frostsnap://keygen/0102030405060708090a0b0c0d0e0f10',
              deepLinks: deepLinks,
              keyStream: Stream.value(const KeyState(keys: [], restoring: [])),
              homeChild: const SizedBox.shrink(),
              onDeepLink: (ctx, link) {
                receivedLinks.add(link);
                homeContexts.add(HomeContext.of(ctx));
              },
            ),
          ),
        ),
      );
      await tester.pump();

      expect(receivedLinks, [
        'frostsnap://keygen/0102030405060708090a0b0c0d0e0f10',
      ]);
      expect(homeContexts.single, isNotNull);

      // Warm OS deep link via WidgetsBindingObserver.didPushRouteInformation
      // must be intercepted before MaterialApp attempts Navigator.pushNamed.
      final warmLink = 'frostsnap://recovery/100f0e0d0c0b0a090807060504030201';
      await tester.binding.handlePushRoute(warmLink);
      await tester.pump();

      expect(receivedLinks, [
        'frostsnap://keygen/0102030405060708090a0b0c0d0e0f10',
        warmLink,
      ]);
      expect(homeContexts.length, 2);
      expect(homeContexts[1], isNotNull);
    },
  );
}
