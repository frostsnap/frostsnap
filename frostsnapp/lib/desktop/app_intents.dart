import 'package:flutter/services.dart';
import 'package:flutter/widgets.dart';

class NewWalletIntent extends Intent {
  const NewWalletIntent();
}

class OpenPsbtIntent extends Intent {
  const OpenPsbtIntent();
}

class SendIntent extends Intent {
  const SendIntent();
}

class ReceiveIntent extends Intent {
  const ReceiveIntent();
}

class OpenSettingsIntent extends Intent {
  const OpenSettingsIntent();
}

class ShowTransactionsIntent extends Intent {
  const ShowTransactionsIntent();
}

class ShowCoinsIntent extends Intent {
  const ShowCoinsIntent();
}

class ShowAddressesIntent extends Intent {
  const ShowAddressesIntent();
}

class ToggleHideBalanceIntent extends Intent {
  const ToggleHideBalanceIntent();
}

/// Every app command and the key that runs it. The keyboard and the menu bar
/// both read this, so a key is defined once.
///
/// Each key needs Cmd (macOS) or Ctrl (elsewhere): a plain letter would fire
/// while the user types.
List<(Intent, SingleActivator)> appKeyBindings(TargetPlatform platform) {
  final isApple =
      platform == TargetPlatform.macOS || platform == TargetPlatform.iOS;
  SingleActivator key(LogicalKeyboardKey trigger, {bool shift = false}) =>
      SingleActivator(trigger, meta: isApple, control: !isApple, shift: shift);

  return [
    (const NewWalletIntent(), key(LogicalKeyboardKey.keyN)),
    (const OpenPsbtIntent(), key(LogicalKeyboardKey.keyO)),
    (const SendIntent(), key(LogicalKeyboardKey.keyS)),
    (const ReceiveIntent(), key(LogicalKeyboardKey.keyR)),
    (const OpenSettingsIntent(), key(LogicalKeyboardKey.comma)),
    (const ShowTransactionsIntent(), key(LogicalKeyboardKey.digit1)),
    (const ShowCoinsIntent(), key(LogicalKeyboardKey.digit2)),
    (const ShowAddressesIntent(), key(LogicalKeyboardKey.digit3)),
    (
      const ToggleHideBalanceIntent(),
      key(LogicalKeyboardKey.keyH, shift: true),
    ),
  ];
}

Map<ShortcutActivator, Intent> appShortcuts(TargetPlatform platform) => {
  for (final (intent, key) in appKeyBindings(platform)) key: intent,
};

SingleActivator? shortcutFor(Intent intent, TargetPlatform platform) {
  for (final (bound, key) in appKeyBindings(platform)) {
    if (bound.runtimeType == intent.runtimeType) return key;
  }
  return null;
}

/// How [key] is written in a menu or on a button: `⇧⌘H` on macOS,
/// `Ctrl+Shift+H` elsewhere.
String shortcutLabel(SingleActivator key, TargetPlatform platform) {
  final trigger = key.trigger.keyLabel;
  if (platform == TargetPlatform.macOS || platform == TargetPlatform.iOS) {
    return [
      if (key.control) '⌃',
      if (key.alt) '⌥',
      if (key.shift) '⇧',
      if (key.meta) '⌘',
      trigger,
    ].join();
  }
  return [
    if (key.control) 'Ctrl',
    if (key.alt) 'Alt',
    if (key.shift) 'Shift',
    if (key.meta) 'Meta',
    trigger,
  ].join('+');
}
