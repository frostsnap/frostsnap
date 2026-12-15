import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/udev_setup.dart';

const _frostsnapRule =
    'SUBSYSTEM=="tty", SUBSYSTEMS=="usb", ATTRS{idVendor}=="303a", ATTRS{idProduct}=="1001", MODE="0666"';
const _signerRule =
    'SUBSYSTEM=="tty", SUBSYSTEMS=="usb", ATTRS{product}=="FROST Signer", MODE="0666"';

void main() {
  group('udev rules', () {
    test('a file from before third-party signers is out of date', () {
      expect(
        udevRulesComplete('# Frostsnap USB device\n$_frostsnapRule\n'),
        isFalse,
      );
    });

    test('a file with both rules is complete', () {
      expect(
        udevRulesComplete('# header\n$_frostsnapRule\n$_signerRule\n'),
        isTrue,
      );
    });
  });
}
