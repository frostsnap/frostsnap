import 'dart:typed_data';

import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/src/rust/lib.dart';
import 'package:frostsnap/wallet.dart';

DeviceId deviceId(int seed) => DeviceId(
  field0: U8Array33(
    Uint8List.fromList(List.generate(33, (i) => (seed + i) & 0xff)),
  ),
);

class _FakeNonceRequest implements NonceRequest {
  _FakeNonceRequest(this._someNoncesRequested);

  final bool _someNoncesRequested;

  @override
  bool someNoncesRequested() => _someNoncesRequested;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _RecordingCoordinator implements Coordinator {
  _RecordingCoordinator({this.someNoncesRequested = false});

  final bool someNoncesRequested;
  List<DeviceId>? requestedDevices;

  @override
  NonceRequest createNonceRequest({required List<DeviceId> devices}) {
    requestedDevices = devices;
    return _FakeNonceRequest(someNoncesRequested);
  }

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

void main() {
  final a = deviceId(1);
  final b = deviceId(2);
  final c = deviceId(3);

  test('reconciles connected wallet devices even without fresh streams', () {
    // Retained streams: the old gate (someNoncesRequested == false) would skip.
    final coordinator = _RecordingCoordinator(someNoncesRequested: false);

    final replenish = restoreNonceReplenish(coordinator, [a, b], [a, b]);

    expect(replenish, isNotNull);
    expect(replenish!.devices, [a, b]);
    expect(coordinator.requestedDevices, [a, b]);
  });

  test('limits the request to connected wallet devices', () {
    final coordinator = _RecordingCoordinator();

    // wallet {a, b}; connected {a, c}: b is absent, c belongs to no wallet.
    final replenish = restoreNonceReplenish(coordinator, [a, b], [a, c]);

    expect(replenish, isNotNull);
    expect(replenish!.devices, [a]);
    expect(coordinator.requestedDevices, [a]);
  });

  test('skips when no wallet device is connected', () {
    final coordinator = _RecordingCoordinator();

    final replenish = restoreNonceReplenish(coordinator, [a, b], [c]);

    expect(replenish, isNull);
    expect(coordinator.requestedDevices, isNull);
  });
}
