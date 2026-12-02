import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:frostsnap/desktop/app_intents.dart';
import 'package:frostsnap/desktop/keyboard_menu_bar.dart';

class AppMenuItem {
  final String label;
  final Intent intent;

  const AppMenuItem(this.label, this.intent);
}

class AppMenu {
  final String label;
  final List<AppMenuItem> items;

  const AppMenu(this.label, this.items);
}

/// The app's own menus, shared by every platform. macOS adds its standard
/// application and window menus around these.
///
/// The balance item names what it will do, so it reads Show Balance while
/// the balance is hidden.
List<AppMenu> appMenus(
  TargetPlatform platform, {
  required bool balanceHidden,
}) => [
  AppMenu('File', [
    const AppMenuItem('New or Restore Wallet…', NewWalletIntent()),
    const AppMenuItem('Open PSBT…', OpenPsbtIntent()),
    // macOS keeps Settings in the application menu.
    if (platform != TargetPlatform.macOS)
      const AppMenuItem('Settings…', OpenSettingsIntent()),
  ]),
  AppMenu('View', [
    const AppMenuItem('Transactions', ShowTransactionsIntent()),
    const AppMenuItem('Coins', ShowCoinsIntent()),
    const AppMenuItem('Addresses', ShowAddressesIntent()),
    AppMenuItem(
      balanceHidden ? 'Show Balance' : 'Hide Balance',
      const ToggleHideBalanceIntent(),
    ),
  ]),
  const AppMenu('Wallet', [
    AppMenuItem('Send…', SendIntent()),
    AppMenuItem('Receive…', ReceiveIntent()),
  ]),
];

/// The menu bar: native on macOS, a Material row above the window content
/// elsewhere. Each item invokes the same intent its key does.
class AppMenuBar extends StatelessWidget {
  final TargetPlatform platform;
  final bool balanceHidden;

  /// Whether an intent can run now; a disabled item is greyed out.
  final bool Function(Intent intent) isEnabled;
  final Widget child;

  const AppMenuBar({
    super.key,
    required this.platform,
    required this.balanceHidden,
    required this.isEnabled,
    required this.child,
  });

  @override
  Widget build(BuildContext context) {
    // Invoked from this context so the lookup starts below the app's Actions,
    // wherever keyboard focus happens to be.
    VoidCallback? onSelected(Intent intent) =>
        isEnabled(intent) ? () => Actions.maybeInvoke(context, intent) : null;
    final menus = appMenus(platform, balanceHidden: balanceHidden);

    if (platform == TargetPlatform.macOS) {
      return PlatformMenuBar(menus: _macMenus(menus, onSelected), child: child);
    }
    return KeyboardMenuBar(
      menus: [
        for (final menu in menus)
          (
            label: menu.label,
            items: [
              for (final item in menu.items)
                MenuItemButton(
                  shortcut: shortcutFor(item.intent, platform),
                  onPressed: onSelected(item.intent),
                  child: Text(item.label),
                ),
            ],
          ),
      ],
      child: child,
    );
  }

  /// The standard Edit menu, which a native menu bar replaces. Each item
  /// asks whatever has focus — a text field — to do the edit, so it does
  /// the same as the key it shows.
  PlatformMenu _editMenu() {
    PlatformMenuItem edit(String label, SingleActivator key, Intent intent) =>
        PlatformMenuItem(
          label: label,
          shortcut: key,
          onSelected: () {
            final focused = FocusManager.instance.primaryFocus?.context;
            if (focused != null) Actions.maybeInvoke(focused, intent);
          },
        );
    SingleActivator cmd(LogicalKeyboardKey key, {bool shift = false}) =>
        SingleActivator(key, meta: true, shift: shift);
    const cause = SelectionChangedCause.keyboard;

    return PlatformMenu(
      label: 'Edit',
      menus: [
        PlatformMenuItemGroup(
          members: [
            edit(
              'Undo',
              cmd(LogicalKeyboardKey.keyZ),
              const UndoTextIntent(cause),
            ),
            edit(
              'Redo',
              cmd(LogicalKeyboardKey.keyZ, shift: true),
              const RedoTextIntent(cause),
            ),
          ],
        ),
        PlatformMenuItemGroup(
          members: [
            edit(
              'Cut',
              cmd(LogicalKeyboardKey.keyX),
              const CopySelectionTextIntent.cut(cause),
            ),
            edit(
              'Copy',
              cmd(LogicalKeyboardKey.keyC),
              CopySelectionTextIntent.copy,
            ),
            edit(
              'Paste',
              cmd(LogicalKeyboardKey.keyV),
              const PasteTextIntent(cause),
            ),
            edit(
              'Select All',
              cmd(LogicalKeyboardKey.keyA),
              const SelectAllTextIntent(cause),
            ),
          ],
        ),
      ],
    );
  }

  List<PlatformMenuItem> _macMenus(
    List<AppMenu> menus,
    VoidCallback? Function(Intent) onSelected,
  ) {
    PlatformMenuItem item(String label, Intent intent) => PlatformMenuItem(
      label: label,
      shortcut: shortcutFor(intent, platform),
      onSelected: onSelected(intent),
    );
    bool provided(PlatformProvidedMenuItemType type) =>
        PlatformProvidedMenuItem.hasMenu(type);

    return [
      PlatformMenu(
        label: 'Frostsnap',
        menus: [
          PlatformMenuItemGroup(
            members: [
              if (provided(PlatformProvidedMenuItemType.about))
                const PlatformProvidedMenuItem(
                  type: PlatformProvidedMenuItemType.about,
                ),
            ],
          ),
          PlatformMenuItemGroup(
            members: [item('Settings…', const OpenSettingsIntent())],
          ),
          PlatformMenuItemGroup(
            members: [
              for (final type in const [
                PlatformProvidedMenuItemType.servicesSubmenu,
                PlatformProvidedMenuItemType.hide,
                PlatformProvidedMenuItemType.hideOtherApplications,
                PlatformProvidedMenuItemType.showAllApplications,
              ])
                if (provided(type)) PlatformProvidedMenuItem(type: type),
            ],
          ),
          PlatformMenuItemGroup(
            members: [
              if (provided(PlatformProvidedMenuItemType.quit))
                const PlatformProvidedMenuItem(
                  type: PlatformProvidedMenuItemType.quit,
                ),
            ],
          ),
        ],
      ),
      // File first, then Edit, where macOS apps keep them.
      for (final (index, menu) in menus.indexed) ...[
        PlatformMenu(
          label: menu.label,
          menus: [
            for (final entry in menu.items) item(entry.label, entry.intent),
          ],
        ),
        if (index == 0) _editMenu(),
      ],
      PlatformMenu(
        label: 'Window',
        menus: [
          for (final type in const [
            PlatformProvidedMenuItemType.minimizeWindow,
            PlatformProvidedMenuItemType.zoomWindow,
            PlatformProvidedMenuItemType.toggleFullScreen,
          ])
            if (provided(type)) PlatformProvidedMenuItem(type: type),
        ],
      ),
    ];
  }
}
