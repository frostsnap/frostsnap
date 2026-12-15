import 'package:frostsnap/src/rust/api/broadcast.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';

class _FakeBroadcast implements BehaviorBroadcastNonceReplenishState {
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

class _States extends NonceReplenishStateBcast {
  _States(this.states) : super(field0: _FakeBroadcast());

  final Stream<NonceReplenishState> states;

  @override
  Stream<NonceReplenishState> watch() => states;
}

/// What `prepareDevices` hands back, with [states] standing in for what Rust sends. Disposing
/// it stops the preparation, as dropping the Rust handle does.
class FakePreparing implements Preparing {
  FakePreparing(this.states, {this.failToWatch = false});

  final Stream<NonceReplenishState> states;

  /// Whether watching its states throws
  final bool failToWatch;
  var stopped = false;

  @override
  NonceReplenishStateBcast subState() {
    if (failToWatch) throw StateError('no states');
    return _States(states);
  }

  @override
  void dispose() => stopped = true;

  @override
  bool get isDisposed => stopped;

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}
