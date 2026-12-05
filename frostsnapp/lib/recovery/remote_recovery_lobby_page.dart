import 'package:flutter/material.dart';
import 'package:frostsnap/async_action_button.dart';
import 'package:frostsnap/fullscreen_dialog_scaffold.dart';
import 'package:frostsnap/invite_widgets.dart';
import 'package:frostsnap/nostr_chat/nostr_profile.dart';
import 'package:frostsnap/restoration/state.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/nostr/remote_keygen.dart';
import 'package:frostsnap/src/rust/api/nostr/remote_recovery.dart';

/// Convert what the reused recovery flow popped into the lobby's wire shape.
SharePost sharePostFromRemoteResult(
  RemoteShareResult result, {
  required String? Function(DeviceId) deviceNameOf,
}) {
  return switch (result) {
    RemoteShareResultPhysicalBackup(:final phase, :final deviceName) =>
      SharePost(
        deviceId: phase.deviceId(),
        deviceName: deviceName.isNotEmpty
            ? deviceName
            : (deviceNameOf(phase.deviceId()) ?? 'device'),
        deviceKind: DeviceKind.frostsnap,
        shareImage: phase.shareImage(),
        needsConsolidation: true,
      ),
    RemoteShareResultDeviceShare(:final share) => SharePost(
      deviceId: share.heldBy,
      deviceName: deviceNameOf(share.heldBy) ?? 'device',
      deviceKind: DeviceKind.frostsnap,
      shareImage: share.heldShare.shareImage,
      needsConsolidation: share.heldShare.needsConsolidation,
    ),
  };
}

/// Pure state -> UI mapping for the recovery lobby so widget tests can drive
/// it directly without standing up a live `RemoteRecoveryLobbyHandle`.
class RecoveryLobbyView extends StatelessWidget {
  final RecoveryLobbySnapshot? snapshot;
  final bool isLeader;
  final PublicKey myPubkey;
  final String inviteLink;
  final bool finishing;
  final bool persisting;
  final String? error;
  final AccessStructureRef? recoveredRef;

  /// Whether the leader's latest Finish failed to verify. The lobby goes on, so the leader can
  /// try again.
  final bool finishFailed;

  /// Why the lobby stopped, once it has.
  final RecoveryCancelReason? cancelReason;
  final Future<void> Function() onFinish;
  final Future<void> Function() onCancel;
  final Future<void> Function() onLeave;
  final Future<void> Function()? onLoadShare;

  /// Saves the finished recovery. Nothing is saved until the user taps the button this drives.
  final Future<void> Function()? onSave;

  /// The shares of ours the finished recovery would be saved with.
  final List<SharePost>? sharesToSave;

  /// Why the finished recovery must not be saved, when it must not.
  final String? saveBlockedReason;

  /// Whether we posted a share in this session. Only those shares count when saving, so this
  /// decides whether we're still asked for one. Falls back to what the lobby shows when null.
  final bool? postedThisSession;

  const RecoveryLobbyView({
    super.key,
    required this.snapshot,
    required this.isLeader,
    required this.myPubkey,
    required this.inviteLink,
    required this.finishing,
    required this.persisting,
    required this.error,
    required this.recoveredRef,
    this.finishFailed = false,
    this.cancelReason,
    required this.onFinish,
    required this.onCancel,
    required this.onLeave,
    this.onLoadShare,
    this.onSave,
    this.sharesToSave,
    this.saveBlockedReason,
    this.postedThisSession,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final s = snapshot?.state;
    final live = s != null && !s.cancelled && s.finished == null;
    final mePosted =
        postedThisSession ??
        (s?.participants[myPubkey]?.postedShares.isNotEmpty ?? false);

    return MultiStepDialogScaffold(
      stepKey: 'recoveryLobby',
      title: Text(s?.metadata.keyName ?? 'Recovery lobby'),
      subtitle: s == null
          ? null
          : (s.metadata.thresholdHint == null
                ? 'Collect key shares from participants to recover this wallet.'
                : 'Collect ${s.metadata.thresholdHint} key shares from participants to recover this wallet.'),
      body: SliverToBoxAdapter(
        child: s == null
            ? Padding(
                padding: const EdgeInsets.symmetric(vertical: 48),
                child: Column(
                  children: [
                    const Center(child: CircularProgressIndicator()),
                    const SizedBox(height: 16),
                    Text(
                      'Connecting…',
                      style: theme.textTheme.bodyMedium?.copyWith(
                        color: theme.colorScheme.onSurfaceVariant,
                      ),
                    ),
                  ],
                ),
              )
            : Column(
                crossAxisAlignment: CrossAxisAlignment.stretch,
                children: [
                  _ShareProgress(state: s),
                  const SizedBox(height: 24),
                  Row(
                    children: [
                      Expanded(
                        child: Text(
                          'Participants',
                          style: theme.textTheme.labelLarge,
                        ),
                      ),
                      Text(
                        '${s.participants.length} joined',
                        style: theme.textTheme.labelLarge,
                      ),
                    ],
                  ),
                  const SizedBox(height: 8),
                  ..._participantCards(s),
                  if (isLeader && live) ...[
                    const SizedBox(height: 12),
                    InviteTile(
                      onTap: () => showInviteDialog(context, inviteLink),
                    ),
                  ],
                  if (_finishCard(s) case final card?) ...[
                    const SizedBox(height: 16),
                    card,
                  ],
                  if (s.finished != null) ...[
                    const SizedBox(height: 16),
                    _FinishedBanner(
                      persisting: persisting,
                      recoveredRef: recoveredRef,
                      blockedReason: saveBlockedReason,
                      sharesToSave: sharesToSave,
                    ),
                  ],
                  if (s.cancelled) ...[
                    const SizedBox(height: 16),
                    Text(
                      cancelReason == RecoveryCancelReason.malformedMetadata
                          ? "The leader's lobby details can't be read, so this "
                                'recovery stopped.'
                          : 'The leader cancelled this recovery.',
                      style: theme.textTheme.titleMedium?.copyWith(
                        color: theme.colorScheme.error,
                      ),
                    ),
                  ],
                  if (error != null) ...[
                    const SizedBox(height: 16),
                    Text(
                      error!,
                      style: TextStyle(color: theme.colorScheme.error),
                    ),
                  ],
                ],
              ),
      ),
      footer: Row(
        children: [
          if (live)
            AsyncActionButton(
              onPressed: isLeader ? onCancel : onLeave,
              style: FilledButton.styleFrom(
                backgroundColor: theme.colorScheme.error,
                foregroundColor: theme.colorScheme.onError,
              ),
              child: Text(isLeader ? 'Cancel lobby' : 'Leave lobby'),
            )
          else
            TextButton(
              // Leaving mid-save would drop the result of the save.
              onPressed: persisting ? null : () => Navigator.of(context).pop(),
              child: const Text('Close'),
            ),
          const Spacer(),
          _primaryButton(s, live: live, mePosted: mePosted),
        ],
      ),
    );
  }

  Widget _primaryButton(
    RecoveryLobbyState? s, {
    required bool live,
    required bool mePosted,
  }) {
    if (s == null) {
      return const FilledButton(onPressed: null, child: Text('Connecting…'));
    }
    final save = onSave;
    // Save appears once the check knows which of our shares the wallet would be saved with.
    if (s.finished != null &&
        recoveredRef == null &&
        saveBlockedReason == null &&
        sharesToSave != null &&
        save != null) {
      return FilledButton.icon(
        icon: persisting
            ? const SizedBox(
                width: 16,
                height: 16,
                child: CircularProgressIndicator(strokeWidth: 2),
              )
            : const Icon(Icons.save_alt_rounded),
        label: Text(persisting ? 'Saving…' : 'Save wallet'),
        onPressed: persisting ? null : () => save(),
      );
    }
    if (!live) return const SizedBox.shrink();
    if (!mePosted && onLoadShare != null) {
      return FilledButton.icon(
        icon: const Icon(Icons.add_rounded),
        label: const Text('Load key share'),
        onPressed: () => onLoadShare!(),
      );
    }
    if (isLeader) {
      // A held Finish still waits for its shares, so another one would only race it.
      final holding = s.pendingFinish?.gaveUp == false;
      final canRecover = s.currentRecovery != null && !holding;
      return FilledButton.icon(
        icon: finishing || holding
            ? const SizedBox(
                width: 16,
                height: 16,
                child: CircularProgressIndicator(strokeWidth: 2),
              )
            : const Icon(Icons.check),
        label: Text(
          finishing
              ? 'Finalizing…'
              : holding
              ? 'Finishing…'
              : (canRecover ? 'Recover' : 'Waiting for key shares'),
        ),
        onPressed: canRecover && !finishing ? () => onFinish() : null,
      );
    }
    return const FilledButton(
      onPressed: null,
      child: Text('Waiting for recovery'),
    );
  }

  /// What the leader's Finish is waiting for or why it didn't work, and a lobby holding more
  /// shares than it can search. A finished lobby shows none of these.
  Widget? _finishCard(RecoveryLobbyState s) {
    if (s.finished != null || s.cancelled) return null;
    final retry = isLeader
        ? 'Tap Recover to try again.'
        : 'Ask the leader to try again.';
    final pending = s.pendingFinish;
    if (pending != null && !pending.gaveUp) {
      final shares = pending.total == 1 ? 'key share' : 'key shares';
      return _LobbyNotice(
        title: 'Finishing recovery',
        body:
            'Waiting for ${pending.missing} of ${pending.total} $shares from '
            'the relays.',
        busy: true,
      );
    }
    if (pending != null) {
      return _LobbyNotice(
        title: 'Key shares missing',
        body:
            "Frostsnap couldn't find ${pending.missing} of the key shares the "
            'leader picked. $retry',
      );
    }
    if (finishFailed) {
      return _LobbyNotice(
        title: "Finish doesn't match",
        body:
            "The leader's finish message doesn't match the posted shares. "
            '$retry',
      );
    }
    if (s.tooManyShares && s.currentRecovery == null) {
      return const _LobbyNotice(
        title: 'Too many key shares',
        body:
            'This lobby holds more key shares than Frostsnap can search, so '
            "it can't find the wallet by itself. Anyone with this lobby's "
            'link can post shares here, so start a new recovery and send its '
            "link only to the wallet's members.",
      );
    }
    return null;
  }

  List<Widget> _participantCards(RecoveryLobbyState s) {
    final entries = s.participants.values.toList()
      ..sort((a, b) => a.joinedAtSecs.compareTo(b.joinedAtSecs));
    final live = !s.cancelled && s.finished == null;
    return [
      for (final p in entries)
        _ParticipantCard(
          info: p,
          profile: snapshot?.profileOf(p.pubkey),
          isMe: p.pubkey == myPubkey,
          isLeader: p.pubkey == s.leader,
          devices: [
            for (final ref in p.postedShares)
              for (final share in s.shares)
                if (share.eventId == ref) share.post.deviceName,
          ],
          onAddShare:
              p.pubkey == myPubkey &&
                  live &&
                  p.postedShares.isNotEmpty &&
                  onLoadShare != null
              ? () => onLoadShare!()
              : null,
        ),
    ];
  }
}

class _ParticipantCard extends StatefulWidget {
  final RecoveryParticipantInfo info;
  final NostrProfile? profile;
  final bool isMe;
  final bool isLeader;
  final List<String> devices;
  final VoidCallback? onAddShare;

  const _ParticipantCard({
    required this.info,
    required this.profile,
    required this.isMe,
    required this.isLeader,
    required this.devices,
    this.onAddShare,
  });

  @override
  State<_ParticipantCard> createState() => _ParticipantCardState();
}

class _ParticipantCardState extends State<_ParticipantCard> {
  bool _expanded = false;

  String _displayName() {
    final name = widget.profile?.displayName ?? widget.profile?.name;
    if (widget.isMe) {
      return (name != null && name.isNotEmpty) ? '$name (You)' : 'You';
    }
    return (name != null && name.isNotEmpty)
        ? name
        : 'Participant ${pubkeyHex(widget.info.pubkey).substring(0, 6)}';
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final p = widget.info;
    final hasShares = widget.devices.isNotEmpty;

    final Widget statusLabel;
    if (p.left) {
      statusLabel = Text(
        'Left',
        style: theme.textTheme.bodySmall?.copyWith(
          color: theme.colorScheme.onSurfaceVariant,
        ),
      );
    } else if (hasShares) {
      statusLabel = Row(
        mainAxisSize: MainAxisSize.min,
        spacing: 4,
        children: [
          Text(
            'Ready',
            style: theme.textTheme.labelMedium?.copyWith(color: Colors.green),
          ),
          const Icon(Icons.verified_rounded, size: 18, color: Colors.green),
        ],
      );
    } else {
      statusLabel = Text(
        widget.isMe ? 'Waiting for you' : 'Joined',
        style: theme.textTheme.bodySmall?.copyWith(
          color: theme.colorScheme.onSurfaceVariant,
        ),
      );
    }

    return Card.filled(
      margin: const EdgeInsets.symmetric(vertical: 4),
      color: theme.colorScheme.surfaceContainerHigh,
      clipBehavior: Clip.hardEdge,
      child: Column(
        mainAxisSize: MainAxisSize.min,
        children: [
          ListTile(
            leading: Stack(
              clipBehavior: Clip.none,
              children: [
                NostrAvatar.small(pubkey: p.pubkey, profile: widget.profile),
                if (widget.isLeader)
                  Positioned(
                    right: -2,
                    bottom: -2,
                    child: Tooltip(
                      message: 'Leader',
                      child: Container(
                        padding: const EdgeInsets.all(2),
                        decoration: BoxDecoration(
                          color: theme.colorScheme.surfaceContainerHigh,
                          shape: BoxShape.circle,
                        ),
                        child: Icon(
                          Icons.star_rounded,
                          size: 12,
                          color: theme.colorScheme.primary,
                        ),
                      ),
                    ),
                  ),
              ],
            ),
            title: Text(_displayName(), overflow: TextOverflow.ellipsis),
            trailing: Row(
              mainAxisSize: MainAxisSize.min,
              spacing: 8,
              children: [
                statusLabel,
                if (widget.onAddShare != null)
                  IconButton(
                    icon: const Icon(Icons.add_rounded, size: 18),
                    tooltip: 'Load another key share',
                    visualDensity: VisualDensity.compact,
                    padding: EdgeInsets.zero,
                    color: theme.colorScheme.onSurfaceVariant,
                    onPressed: widget.onAddShare,
                  ),
                if (hasShares)
                  AnimatedRotation(
                    turns: _expanded ? 0.5 : 0.0,
                    duration: Durations.short3,
                    child: Icon(
                      Icons.keyboard_arrow_down_rounded,
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                  ),
              ],
            ),
            onTap: hasShares
                ? () => setState(() => _expanded = !_expanded)
                : null,
          ),
          AnimatedCrossFade(
            firstChild: const SizedBox(width: double.infinity),
            secondChild: _KeyShareList(devices: widget.devices),
            crossFadeState: _expanded && hasShares
                ? CrossFadeState.showSecond
                : CrossFadeState.showFirst,
            duration: Durations.short4,
          ),
        ],
      ),
    );
  }
}

class _KeyShareList extends StatelessWidget {
  const _KeyShareList({required this.devices});
  final List<String> devices;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Container(
      width: double.infinity,
      color: theme.colorScheme.surfaceContainerHighest,
      padding: const EdgeInsets.fromLTRB(72, 4, 16, 12),
      child: Column(
        crossAxisAlignment: CrossAxisAlignment.start,
        children: [
          for (final name in devices)
            Padding(
              padding: const EdgeInsets.symmetric(vertical: 4),
              child: Row(
                children: [
                  Icon(
                    Icons.key,
                    size: 16,
                    color: theme.colorScheme.onSurfaceVariant,
                  ),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Text(
                      name,
                      style: theme.textTheme.bodyMedium,
                      overflow: TextOverflow.ellipsis,
                    ),
                  ),
                ],
              ),
            ),
        ],
      ),
    );
  }
}

/// Short human-comparable wallet check code (`XXXX-XXXX`) derived from the
/// recovered `AccessStructureId` for out-of-band verification with co-signers.
String recoveryCheckCode(AccessStructureId id) {
  final bytes = id.field0;
  final buf = StringBuffer();
  for (var i = 0; i < 4 && i < bytes.length; i++) {
    if (i == 2) buf.write('-');
    buf.write(bytes[i].toRadixString(16).padLeft(2, '0').toUpperCase());
  }
  return buf.toString();
}

class _ShareProgress extends StatelessWidget {
  final RecoveryLobbyState state;
  const _ShareProgress({required this.state});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final total = state.shares.length;
    final threshold = state.metadata.thresholdHint;
    final recovered = state.currentRecovery != null;
    final checkAsId =
        state.finished?.accessStructureRef.accessStructureId ??
        state.currentRecovery?.accessStructureRef.accessStructureId;
    return Card.filled(
      margin: EdgeInsets.zero,
      color: recovered
          ? theme.colorScheme.primaryContainer
          : theme.colorScheme.surfaceContainerHighest,
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Column(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Row(
              children: [
                Icon(
                  recovered ? Icons.check_circle : Icons.hourglass_top,
                  color: recovered
                      ? theme.colorScheme.primary
                      : theme.colorScheme.onSurfaceVariant,
                ),
                const SizedBox(width: 12),
                Expanded(
                  child: Column(
                    crossAxisAlignment: CrossAxisAlignment.start,
                    children: [
                      Text(
                        recovered
                            ? 'Recovery available'
                            : 'Waiting for key shares',
                        style: theme.textTheme.titleMedium,
                      ),
                      Text(
                        threshold == null
                            ? '$total key shares posted'
                            : '$total of $threshold key shares posted',
                        style: theme.textTheme.bodySmall,
                      ),
                    ],
                  ),
                ),
              ],
            ),
            if (checkAsId != null) ...[
              const SizedBox(height: 12),
              const Divider(height: 1),
              const SizedBox(height: 10),
              Row(
                children: [
                  Icon(
                    Icons.verified_user_outlined,
                    size: 16,
                    color: theme.colorScheme.onSurfaceVariant,
                  ),
                  const SizedBox(width: 8),
                  Expanded(
                    child: Column(
                      crossAxisAlignment: CrossAxisAlignment.start,
                      children: [
                        Text(
                          'Wallet check code: ${recoveryCheckCode(checkAsId)}',
                          style: theme.textTheme.labelLarge?.copyWith(
                            fontFamily: 'monospace',
                          ),
                        ),
                        Text(
                          'Everyone in the recovery should see this same code.',
                          style: theme.textTheme.bodySmall?.copyWith(
                            color: theme.colorScheme.onSurfaceVariant,
                          ),
                        ),
                      ],
                    ),
                  ),
                ],
              ),
            ],
          ],
        ),
      ),
    );
  }
}

/// A card about the leader's Finish or the share pool. It shows a spinner while the lobby
/// waits, and an error look otherwise.
class _LobbyNotice extends StatelessWidget {
  final String title;
  final String body;
  final bool busy;

  const _LobbyNotice({
    required this.title,
    required this.body,
    this.busy = false,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final color = busy
        ? theme.colorScheme.onSurfaceVariant
        : theme.colorScheme.error;
    return Card.filled(
      margin: EdgeInsets.zero,
      color: theme.colorScheme.surfaceContainerHighest,
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Row(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            busy
                ? const SizedBox(
                    width: 24,
                    height: 24,
                    child: CircularProgressIndicator(strokeWidth: 2),
                  )
                : Icon(Icons.error_outline, color: color),
            const SizedBox(width: 12),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(title, style: theme.textTheme.titleMedium),
                  const SizedBox(height: 4),
                  Text(
                    body,
                    style: theme.textTheme.bodyMedium?.copyWith(
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                  ),
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }
}

class _FinishedBanner extends StatelessWidget {
  final bool persisting;
  final AccessStructureRef? recoveredRef;
  final String? blockedReason;
  final List<SharePost>? sharesToSave;

  const _FinishedBanner({
    required this.persisting,
    required this.recoveredRef,
    required this.blockedReason,
    required this.sharesToSave,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final IconData icon;
    final String title;
    final Color color;
    String? detail;
    if (recoveredRef != null) {
      icon = Icons.check_circle_outline;
      title = 'Recovered and saved on this device';
      color = theme.colorScheme.primary;
    } else if (blockedReason != null) {
      icon = Icons.error_outline;
      title = "This wallet can't be saved";
      color = theme.colorScheme.error;
      detail = blockedReason;
    } else if (persisting) {
      icon = Icons.sync;
      title = 'Saving wallet on this device…';
      color = theme.colorScheme.onSurfaceVariant;
    } else {
      icon = Icons.verified_user_outlined;
      title = 'Check the wallet code with your co-signers';
      color = theme.colorScheme.onSurfaceVariant;
      final names = [
        for (final post in sharesToSave ?? const <SharePost>[]) post.deviceName,
      ];
      detail = names.isEmpty
          ? 'Save the wallet once everyone sees the same code.'
          : 'Save the wallet once everyone sees the same code. It will be '
                'saved with ${names.join(', ')}.';
    }
    return Card.filled(
      margin: EdgeInsets.zero,
      color: theme.colorScheme.surfaceContainerHighest,
      child: Padding(
        padding: const EdgeInsets.all(16),
        child: Row(
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            Icon(icon, color: color),
            const SizedBox(width: 12),
            Expanded(
              child: Column(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Text(title, style: theme.textTheme.titleMedium),
                  if (detail != null) ...[
                    const SizedBox(height: 4),
                    Text(detail, style: theme.textTheme.bodyMedium),
                  ],
                ],
              ),
            ),
          ],
        ),
      ),
    );
  }
}
