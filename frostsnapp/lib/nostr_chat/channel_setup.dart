import 'dart:async';
import 'dart:typed_data';

import 'package:flutter/material.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';

/// Who owns which share of a wallet. Our own devices' shares are always listed under [me],
/// since this app knows them first hand. Everyone else comes from [saved], the list kept from
/// the keygen, recovery or invite. With nothing saved only our own shares are listed, which is
/// the whole list for a wallet whose devices are all ours.
List<ChannelParticipant> channelShareOwners({
  required List<ChannelParticipant> saved,
  required Iterable<int> localShareIndices,
  required PublicKey me,
}) {
  final mine = localShareIndices.toSet();
  return [
    for (final p in saved)
      if (p.pubkey != me)
        ChannelParticipant(
          pubkey: p.pubkey,
          shareIndices: Uint32List.fromList(
            p.shareIndices.where((i) => !mine.contains(i)).toList(),
          ),
        ),
    ChannelParticipant(
      pubkey: me,
      shareIndices: Uint32List.fromList(mine.toList()..sort()),
    ),
  ].where((p) => p.shareIndices.isNotEmpty || p.pubkey == me).toList();
}

/// [trusted] with the shares from [fallback] that [trusted] doesn't name. The list this app
/// learned first hand wins, and the channel's creation event only fills gaps.
List<ChannelParticipant> mergeShareOwners(
  List<ChannelParticipant> trusted,
  List<ChannelParticipant> fallback,
) {
  final known = {for (final p in trusted) ...p.shareIndices};
  final merged = [
    for (final p in trusted)
      (pubkey: p.pubkey, shareIndices: p.shareIndices.toList()),
  ];
  for (final p in fallback) {
    final added = p.shareIndices.where((i) => !known.contains(i)).toList();
    if (added.isEmpty) continue;
    final index = merged.indexWhere((m) => m.pubkey == p.pubkey);
    if (index == -1) {
      merged.add((pubkey: p.pubkey, shareIndices: added));
    } else {
      merged[index].shareIndices.addAll(added);
    }
    known.addAll(added);
  }
  return [
    for (final m in merged)
      ChannelParticipant(
        pubkey: m.pubkey,
        shareIndices: Uint32List.fromList(m.shareIndices..sort()),
      ),
  ];
}

/// [channelShareOwners] for a wallet this app has saved.
List<ChannelParticipant> savedShareOwners(
  NostrSettings settings,
  AccessStructure accessStruct,
  PublicKey me,
) => channelShareOwners(
  saved: settings.shareOwners(
    accessStructureId: accessStruct.accessStructureRef().accessStructureId,
  ),
  localShareIndices: [
    for (final d in accessStruct.devices())
      ?accessStruct.getDeviceShortShareIndex(deviceId: d),
  ],
  me: me,
);

/// Promote a wallet to shared mode by publishing its coordination channel's creation event
/// (if relays don't have one yet) and enabling shared UI mode.
Future<bool> enableSharedWallet(BuildContext context, FrostKey frostKey) async {
  final nostr = NostrContext.maybeOf(context);
  if (nostr == null) return false;
  final identity = await nostr.ensureIdentity(context);
  if (identity == null || !context.mounted) return false;

  final accessStruct = frostKey.accessStructures()[0];
  return setupCoordinationChannel(
    context,
    asRef: accessStruct.accessStructureRef(),
    participants: savedShareOwners(
      nostr.nostrSettings,
      accessStruct,
      identityPubkey(identity: identity),
    ),
    fromTranscript: false,
  );
}

/// Connect (or create) a shared wallet's coordination channel and enable
/// shared mode. Shows a cancellable progress dialog; returns `true` when
/// confirmed and enabled, or `false` if cancelled by the user.
///
/// [fromTranscript] says the owner list comes from a keygen or a recovery of
/// a wallet that's new to this app, so the list replaces the saved one.
/// Otherwise it only fills gaps in the saved list.
Future<bool> setupCoordinationChannel(
  BuildContext context, {
  required AccessStructureRef asRef,
  required List<ChannelParticipant> participants,
  required bool fromTranscript,
}) async {
  // Kept even when setup is cancelled, so the wallet can still be shared later with the full
  // list of who owns which share.
  final settings = NostrContext.of(context).nostrSettings;
  if (fromTranscript) {
    await settings.setShareOwners(
      accessStructureId: asRef.accessStructureId,
      owners: participants,
    );
  } else {
    await settings.addShareOwners(
      accessStructureId: asRef.accessStructureId,
      owners: participants,
    );
  }
  if (!context.mounted) return false;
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
          creationEventId: nostr.nostrSettings.creationEventId(
            accessStructureId: asRef.accessStructureId,
          ),
        );
        activeHandle = handle;
        if (cancelled || !context.mounted) {
          handle.close();
          return false;
        }
        try {
          status.value = 'Confirming group connection…';
          final confirmed = Completer<void>();
          StreamSubscription<ChannelEvent>? sub;
          Timer? timeoutTimer;
          unawaited(
            cancelCompleter.future.then((_) {
              if (!confirmed.isCompleted) {
                confirmed.complete();
              }
            }),
          );
          try {
            sub = handle.events().watch().listen(
              (event) {
                if (event is ChannelEvent_ChannelState &&
                    !confirmed.isCompleted) {
                  // The first creation event the channel accepted is the one later
                  // connections pin.
                  unawaited(
                    nostr.nostrSettings
                        .rememberCreationEvent(
                          accessStructureId: asRef.accessStructureId,
                          creationEventId: event.creationEventId,
                        )
                        .catchError((Object e) {
                          debugPrint(
                            "Couldn't save the channel's creation event: $e",
                          );
                        }),
                  );
                  confirmed.complete();
                }
              },
              onError: (Object error, StackTrace stackTrace) {
                if (!confirmed.isCompleted) {
                  confirmed.completeError(error, stackTrace);
                }
              },
              onDone: () {
                if (!confirmed.isCompleted && !cancelled) {
                  confirmed.completeError(
                    StateError(
                      'channel event stream closed before confirmation',
                    ),
                  );
                }
              },
            );
            timeoutTimer = Timer(const Duration(seconds: 30), () {
              if (!confirmed.isCompleted) {
                confirmed.completeError(
                  TimeoutException('Timed out waiting for group confirmation'),
                );
              }
            });
            await handle.start();
            await confirmed.future;
          } finally {
            timeoutTimer?.cancel();
            await sub?.cancel();
          }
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
