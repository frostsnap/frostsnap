import 'package:flutter/material.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';

/// Connect (or create) a shared wallet's coordination channel and enable
/// shared mode. Retries until confirmed, showing a progress dialog.
Future<void> setupCoordinationChannel(
  BuildContext context, {
  required AccessStructureRef asRef,
  required List<ChannelParticipant> participants,
}) async {
  final status = ValueNotifier<String>('Connecting…');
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
      ),
    ),
  );
  Navigator.of(context).push(dialogRoute);

  try {
    while (context.mounted) {
      try {
        status.value = 'Connecting…';
        final encryptionKey = await SecureKeyProvider.getEncryptionKey();
        final params = coord.connectMaybeCreateChannel(
          accessStructureRef: asRef,
          encryptionKey: encryptionKey,
          participants: participants,
        );
        if (!context.mounted) return;
        final nostr = NostrContext.of(context);
        final identity = await nostr.ensureIdentity(context);
        if (identity == null || !context.mounted) return;
        final client = await nostr.nostrClient;
        final handle = await client.connectToChannel(
          identity: identity,
          params: params,
        );
        try {
          status.value = 'Confirming group connection…';
          final waitForConfirmation = handle
              .events()
              .watch()
              .firstWhere((event) => event is ChannelEvent_ChannelState)
              .timeout(const Duration(seconds: 30));
          await handle.start();
          await waitForConfirmation;
          status.value = 'Enabling shared mode…';
          if (!context.mounted) return;
          await NostrContext.of(context).nostrSettings.setCoordinationUiEnabled(
            accessStructureRef: asRef,
            enabled: true,
          );
        } finally {
          handle.close();
        }
        return;
      } catch (e) {
        debugPrint('Channel setup attempt failed: $e — retrying');
        status.value = 'Connection offline — retrying…';
        await Future.delayed(const Duration(seconds: 3));
      }
    }
  } finally {
    status.dispose();
    if (context.mounted && dialogRoute.isActive) {
      Navigator.of(context).removeRoute(dialogRoute);
    }
  }
}
