import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';

/// Promote a locally created wallet to shared mode by publishing its initial
/// coordination channel creation event (if not already on relays) and enabling
/// shared UI mode.
Future<bool> enableSharedWallet(BuildContext context, FrostKey frostKey) async {
  final nostr = NostrContext.maybeOf(context);
  if (nostr == null) return false;
  final identity = await nostr.ensureIdentity(context);
  if (identity == null || !context.mounted) return false;

  final accessStruct = frostKey.accessStructures()[0];
  final asRef = accessStruct.accessStructureRef();
  final localShareIndices = <int>[
    for (final d in accessStruct.devices())
      ?accessStruct.getDeviceShortShareIndex(deviceId: d),
  ];
  final participants = [
    ChannelParticipant(
      pubkey: identityPubkey(identity: identity),
      shareIndices: Uint32List.fromList(localShareIndices),
    ),
  ];
  return setupCoordinationChannel(
    context,
    asRef: asRef,
    participants: participants,
  );
}

/// Connect (or create) a shared wallet's coordination channel and enable
/// shared mode. Shows a cancellable progress dialog; returns `true` when
/// confirmed and enabled, or `false` if cancelled by the user.
Future<bool> setupCoordinationChannel(
  BuildContext context, {
  required AccessStructureRef asRef,
  required List<ChannelParticipant> participants,
}) async {
  final status = ValueNotifier<String>('Connecting…');
  var cancelled = false;
  ChannelHandle? activeHandle;
  final cancelCompleter = Completer<void>();

  void requestCancel() {
    if (cancelled) return;
    cancelled = true;
    activeHandle?.close();
    if (!cancelCompleter.isCompleted) {
      cancelCompleter.complete();
    }
  }

  final dialogRoute = DialogRoute<void>(
    context: context,
    barrierDismissible: false,
    builder: (ctx) => ValueListenableBuilder<String>(
      valueListenable: status,
      builder: (ctx, text, _) => AlertDialog(
        icon: const SizedBox(
          width: 32,
          height: 32,
          child: CircularProgressIndicator(strokeWidth: 3),
        ),
        title: const Text('Setting up shared wallet…'),
        content: Text(text),
        actions: [
          TextButton(
            onPressed: () {
              requestCancel();
              if (ctx.mounted) Navigator.of(ctx).pop();
            },
            child: const Text('Cancel'),
          ),
        ],
      ),
    ),
  );
  Navigator.of(context).push(dialogRoute);

  try {
    // Obtain encryption key once up front so user cancellation exits cleanly
    // instead of looping on an unlock prompt.
    final SymmetricKey encryptionKey;
    try {
      encryptionKey = await SecureKeyProvider.getEncryptionKey();
    } catch (e) {
      debugPrint('Channel setup cancelled during unlock: $e');
      return false;
    }
    if (cancelled || !context.mounted) return false;

    while (context.mounted && !cancelled) {
      try {
        status.value = 'Connecting…';
        final params = coord.connectMaybeCreateChannel(
          accessStructureRef: asRef,
          encryptionKey: encryptionKey,
          participants: participants,
        );
        if (cancelled || !context.mounted) return false;
        final nostr = NostrContext.of(context);
        final identity = await nostr.ensureIdentity(context);
        if (identity == null || cancelled || !context.mounted) return false;
        final client = await nostr.nostrClient;
        if (cancelled || !context.mounted) return false;
        final handle = await client.connectToChannel(
          identity: identity,
          params: params,
        );
        activeHandle = handle;
        if (cancelled || !context.mounted) {
          handle.close();
          return false;
        }
        try {
          status.value = 'Confirming group connection…';
          final waitForConfirmation = handle
              .events()
              .watch()
              .firstWhere((event) => event is ChannelEvent_ChannelState)
              .timeout(const Duration(seconds: 30));
          await handle.start();
          await Future.any<Object?>([
            waitForConfirmation,
            cancelCompleter.future,
          ]);
          if (cancelled || !context.mounted) return false;
          status.value = 'Enabling shared mode…';
          await NostrContext.of(context).nostrSettings.setCoordinationUiEnabled(
            accessStructureRef: asRef,
            enabled: true,
          );
        } finally {
          handle.close();
          if (identical(activeHandle, handle)) {
            activeHandle = null;
          }
        }
        return true;
      } catch (e) {
        if (cancelled || !context.mounted) return false;
        debugPrint('Channel setup attempt failed: $e — retrying');
        status.value = 'Connection offline — retrying…';
        await Future.any<void>([
          Future.delayed(const Duration(seconds: 3)),
          cancelCompleter.future,
        ]);
      }
    }
    return false;
  } finally {
    status.dispose();
    if (context.mounted && dialogRoute.isActive) {
      Navigator.of(context).removeRoute(dialogRoute);
    }
  }
}
