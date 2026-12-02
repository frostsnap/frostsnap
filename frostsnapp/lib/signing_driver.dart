import 'dart:async';
import 'dart:collection';

import 'package:flutter/material.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet_key_mismatch.dart';

/// Asks every device a signing session is waiting on to sign, unlocking the wallet key the
/// first time a state needs it. States are handled one at a time and in order, `onState` first,
/// and each state's requests go to the devices the newest state is waiting on.
class SigningDriver {
  final BuildContext _context;
  final SigningSessionHandle _handle;
  final AccessStructureRef _accessStructureRef;
  final String _action;
  final Future<void> Function(SigningState state)? _onState;
  late final StreamSubscription<SigningState> _sub;
  final _pending = Queue<SigningState>();
  late SigningState _latest;
  bool _handling = false;
  SymmetricKey? _encryptionKey;
  bool _closed = false;

  SigningDriver({
    required BuildContext context,
    required SigningSessionHandle handle,
    required AccessStructureRef accessStructureRef,
    required String action,
    Future<void> Function(SigningState state)? onState,
  }) : _context = context,
       _handle = handle,
       _accessStructureRef = accessStructureRef,
       _action = action,
       _onState = onState {
    _sub = handle.subState().watch().listen((state) async {
      // States queue up rather than pausing the stream, so `_latest` keeps moving while one is
      // handled: the session can end during `onState` or the key prompt, and requests must go
      // by the newest state.
      _latest = state;
      _pending.add(state);
      if (_handling) return;
      _handling = true;
      try {
        while (_pending.isNotEmpty && !_closed) {
          final state = _pending.removeFirst();
          await _onState?.call(state);
          if (_closed || state.connectedButNeedRequest.isEmpty) continue;
          // Only a key that resolved is kept: a dismissed prompt asks again on the next state.
          final encryptionKey = _encryptionKey ??= await existingWalletKey(
            context: _context.mounted ? _context : null,
            accessStructureRef: _accessStructureRef,
            action: _action,
          );
          // The owner can close while the key prompt is up.
          if (encryptionKey == null || _closed) continue;
          for (final deviceId in _latest.connectedButNeedRequest) {
            try {
              _handle.requestDeviceSign(
                deviceId: deviceId,
                encryptionKey: encryptionKey,
              );
            } catch (error) {
              if (_context.mounted) {
                showErrorSnackbar(
                  _context,
                  'Signing failed: ${displayExceptionMessage(error)}',
                );
              }
            }
          }
        }
      } finally {
        _handling = false;
      }
    });
  }

  /// Stops driving: no `onState` call or request happens after this, even from a state whose
  /// key prompt is still up. The caller still owns the handle.
  Future<void> close() async {
    _closed = true;
    await _sub.cancel();
  }
}
