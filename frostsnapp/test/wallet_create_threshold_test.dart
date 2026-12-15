import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/wallet_create.dart';

void main() {
  // Devices top up their nonces in the background, so choosing them leads
  // straight to the threshold.
  test('device selection is followed by the threshold', () {
    expect(WalletCreateStep.values, [
      WalletCreateStep.name,
      WalletCreateStep.devices,
      WalletCreateStep.threshold,
    ]);
  });

  // Regression guard for #324: a 7-of-9 choice survived a trip back to device
  // selection, and rendering it over 3 devices tripped the Slider assertion.
  for (final count in [3, 1]) {
    test('reducing 9 devices to $count resets an invalid threshold', () {
      final form = WalletCreateForm();
      form.threshold = 7;

      form.ensureValidThreshold(count);

      expect(form.threshold, recommendedThresholdFor(count));
    });
  }
}
