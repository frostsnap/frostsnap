import 'package:frostsnap/src/rust/api/settings.dart';

/// Stands in for the app's settings where a widget reads only the display
/// settings, as `SatoshiText` does.
class DisplaySettingsOnly implements Settings {
  final bool _hideBalance;

  DisplaySettingsOnly({bool hideBalance = false}) : _hideBalance = hideBalance;

  @override
  Stream<DisplaySettings> subDisplaySettings() =>
      Stream.value(DisplaySettings(hideBalance: _hideBalance));

  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}
