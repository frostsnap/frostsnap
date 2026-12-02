import 'package:flutter/material.dart';
import 'package:flutter/services.dart';

/// One menu in a [KeyboardMenuBar]: its title and its items.
typedef KeyboardMenu = ({String label, List<Widget> items});

/// A Material menu bar above [child] that the keyboard can reach. F10 opens
/// the first menu, as GTK apps do and close to the Windows convention, and
/// F10 or Esc closes it. Closing hands focus back to where it was before.
class KeyboardMenuBar extends StatefulWidget {
  /// The menus, left to right.
  final List<KeyboardMenu> menus;
  final Widget child;

  const KeyboardMenuBar({super.key, required this.menus, required this.child});

  @override
  State<KeyboardMenuBar> createState() => _KeyboardMenuBarState();
}

class _KeyboardMenuBarState extends State<KeyboardMenuBar> {
  final _bar = MenuController();
  final _firstMenu = MenuController();

  /// Has focus whenever a menu in the bar does.
  final _barFocus = FocusNode(
    debugLabel: 'menu bar',
    canRequestFocus: false,
    skipTraversal: true,
  );

  @override
  void dispose() {
    _barFocus.dispose();
    super.dispose();
  }

  void _toggle() {
    if (_barFocus.hasFocus) {
      _bar.close();
      return;
    }
    // The bar's menus take focus only while one of them is open.
    _firstMenu.open();
    WidgetsBinding.instance.addPostFrameCallback((_) {
      if (!mounted) return;
      _barFocus.traversalDescendants.firstOrNull?.requestFocus();
    });
  }

  @override
  Widget build(BuildContext context) {
    return CallbackShortcuts(
      bindings: {const SingleActivator(LogicalKeyboardKey.f10): _toggle},
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Focus(
            focusNode: _barFocus,
            child: MenuBar(
              controller: _bar,
              children: [
                for (final (index, menu) in widget.menus.indexed)
                  SubmenuButton(
                    controller: index == 0 ? _firstMenu : null,
                    menuChildren: menu.items,
                    child: Text(menu.label),
                  ),
              ],
            ),
          ),
          Expanded(child: widget.child),
        ],
      ),
    );
  }
}
