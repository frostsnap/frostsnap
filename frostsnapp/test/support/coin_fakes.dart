import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/coins.dart';
import 'package:frostsnap/src/rust/api/settings.dart';

/// Stands in for the bridge's opaque outpoint, which only Rust can make. The app keys coins by
/// `toString`, so that is all a fake needs.
class FakeOutPoint implements OutPoint {
  FakeOutPoint(this.key);

  final String key;

  @override
  String toString() => key;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// Settings that never change, which is all a coin's value needs to draw itself.
class FakeSettings implements Settings {
  @override
  Stream<DeveloperSettings> subDeveloperSettings() => const Stream.empty();

  @override
  Stream<ElectrumSettings> subElectrumSettings() => const Stream.empty();

  @override
  Stream<DisplaySettings> subDisplaySettings() => const Stream.empty();

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

/// A coin keyed `key`, paid to a fixed address.
Coin fakeCoin(
  String key, {
  int value = 10000,
  bool isChange = false,
  int index = 0,
  int? height,
  bool frozen = false,
  bool possibleDustAttack = false,
}) => Coin(
  outpoint: FakeOutPoint(key),
  value: value,
  address: 'bc1qw508d6qejxtdg4y5r3zarvary0c5xw7kv8f3t4',
  isChange: isChange,
  derivationIndex: index,
  confirmationHeight: height,
  confirmationTime: height == null ? null : 1700000000,
  frozen: frozen,
  possibleDustAttack: possibleDustAttack,
);
