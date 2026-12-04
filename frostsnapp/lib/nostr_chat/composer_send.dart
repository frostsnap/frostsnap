import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/signing.dart' show UnsignedTx;

/// A transaction waiting in the chat composer for its signing request to go out.
typedef ComposerSend = ({
  AccessStructureRef asRef,
  UnsignedTx unsignedTx,
  List<DeviceId> devices,
});

/// The send waiting in the chat composer.
///
/// Proposing a send persists a remote signing proposal that holds the transaction's coins and
/// change index, so nothing else spends them while the request is written. A send that leaves
/// the composer without its request going out lets go of its proposal, also when the page
/// closes. Otherwise the coins stay held with no request in the channel to cancel, and every
/// later send that picks one of them is refused.
///
/// [hold] and [release] finish before they return. The transaction names its proposal, so a
/// hold and a release of one transaction that overlapped could leave a send in the composer
/// whose coins nothing holds.
class ComposerSendSlot {
  ComposerSendSlot({required this.hold, required this.release});

  /// Persists the proposal that holds a send's coins, and throws when it can't.
  final void Function(ComposerSend send) hold;

  /// Lets go of a send's proposal.
  final void Function(ComposerSend send) release;

  ComposerSend? _send;

  /// The send in the composer. Its proposal holds its coins.
  ComposerSend? get send => _send;

  /// Drops the send in the composer, then holds [send]'s coins and puts [send] in its place. A
  /// failed hold throws and leaves the composer empty, since a request sent without the hold
  /// would hold no coins.
  void propose(ComposerSend send) {
    drop();
    hold(send);
    _send = send;
  }

  /// Takes the send out of the composer for its request to go out. Whoever takes the send owns
  /// its proposal from then on.
  ComposerSend? take() {
    final send = _send;
    _send = null;
    return send;
  }

  /// Drops the send in the composer and lets go of its proposal.
  void drop() {
    final send = take();
    if (send != null) release(send);
  }

  /// Drops the send when the page closes.
  void dispose() => drop();
}
