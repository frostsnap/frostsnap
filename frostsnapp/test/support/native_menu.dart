import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';

/// The native macOS menu as last sent to the platform.
class NativeMenu {
  List<Object?> menus = const [];

  NativeMenu(WidgetTester tester) {
    tester.binding.defaultBinaryMessenger.setMockMethodCallHandler(
      SystemChannels.menu,
      (call) async {
        if (call.method == 'Menu.setMenus') {
          menus = (call.arguments as Map)['0'] as List<Object?>;
        }
        return null;
      },
    );
  }

  Map<Object?, Object?>? item(String label, [List<Object?>? within]) {
    for (final entry in (within ?? menus).cast<Map<Object?, Object?>>()) {
      if (entry['label'] == label) return entry;
      final children = entry['children'];
      if (children is List<Object?>) {
        final found = item(label, children);
        if (found != null) return found;
      }
    }
    return null;
  }

  Future<void> select(WidgetTester tester, String label) async {
    final id = item(label)!['id'];
    await tester.binding.defaultBinaryMessenger.handlePlatformMessage(
      SystemChannels.menu.name,
      SystemChannels.menu.codec.encodeMethodCall(
        MethodCall('Menu.selectedCallback', id),
      ),
      (_) {},
    );
    await tester.pump();
  }
}
