import 'package:flutter/material.dart';
import 'package:frostsnap/animated_check.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/fullscreen_dialog_scaffold.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/invite_link_input.dart';
import 'package:frostsnap/join_link.dart';
import 'package:frostsnap/maybe_fullscreen_dialog.dart';
import 'package:frostsnap/nostr_chat/nostr_profile.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/org_keygen_page.dart';
import 'package:frostsnap/recovery/remote_recovery_lobby_page.dart';
import 'package:frostsnap/recovery/remote_recovery_page.dart';
import 'package:frostsnap/recovery/restore_chooser.dart';
import 'package:frostsnap/restoration.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';
import 'package:frostsnap/src/rust/api/settings.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet_create.dart';

enum AddType { newWallet, recoverWallet, joinFromLink }

enum VerticalButtonGroupPosition { top, bottom, middle, single }

class WalletAddColumn extends StatelessWidget {
  static const iconSize = 24.0;
  static const cardMargin = EdgeInsets.fromLTRB(16, 4, 16, 4);
  static const cardBorder = BorderRadius.all(Radius.circular(28));
  static const cardBorderTop = BorderRadius.only(
    topLeft: Radius.circular(28),
    topRight: Radius.circular(28),
    bottomLeft: Radius.circular(8),
    bottomRight: Radius.circular(8),
  );
  static const cardBorderBottom = BorderRadius.only(
    topLeft: Radius.circular(8),
    topRight: Radius.circular(8),
    bottomLeft: Radius.circular(28),
    bottomRight: Radius.circular(28),
  );
  static const cardBorderMiddle = BorderRadius.all(Radius.circular(8));
  static const contentPadding = EdgeInsets.symmetric(horizontal: 16);

  final bool showNewToFrostsnap;
  final Function(AddType) onPressed;

  WalletAddColumn({
    super.key,
    this.showNewToFrostsnap = true,
    required this.onPressed,
  });

  @override
  Widget build(BuildContext context) {
    final settingsCtx = SettingsContext.of(context);
    return StreamBuilder<DeveloperSettings>(
      stream: settingsCtx?.developerSettings,
      initialData: DeveloperSettings(
        developerMode: settingsCtx?.settings.isInDeveloperMode() ?? false,
      ),
      builder: (context, snap) {
        final devMode = snap.data?.developerMode ?? false;
        return Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            if (showNewToFrostsnap) buildTitle(context, text: 'Add a wallet'),
            buildCard(
              context,
              action: () => onPressed(AddType.newWallet),
              emphasize: true,
              isThreeLine: true,
              icon: const Icon(Icons.add_rounded, size: iconSize),
              title: 'Create a multi-sig wallet',
              subtitle:
                  'Set up a secure wallet using multiple Frostsnap devices',
            ),
            buildCard(
              context,
              action: () => onPressed(AddType.recoverWallet),
              isThreeLine: true,
              icon: const Icon(Icons.restore_rounded, size: iconSize),
              title: 'Restore a wallet',
              subtitle: devMode
                  ? 'Bring a wallet back from keys, backups, or other people'
                  : 'Use an existing device key or load a physical backup',
            ),
            if (devMode)
              buildCard(
                context,
                action: () => onPressed(AddType.joinFromLink),
                isThreeLine: true,
                icon: const Icon(Icons.link_rounded, size: iconSize),
                title: 'Join with invite link',
                subtitle:
                    'Wallet, keygen, or recovery — the link tells us which',
              ),
          ],
        );
      },
    );
  }

  static Widget buildTitle(
    BuildContext context, {
    required String text,
    String? subText,
    bool showInfoIcon = false,
    Widget? trailing,
  }) {
    final theme = Theme.of(context);
    return ListTile(
      dense: true,
      contentPadding: const EdgeInsets.symmetric(
        horizontal: 16,
      ).copyWith(top: 12),
      title: Text.rich(
        TextSpan(
          text: text,
          children: showInfoIcon
              ? [
                  const TextSpan(text: ' '),
                  WidgetSpan(
                    child: Icon(
                      Icons.info_outline_rounded,
                      size: 16,
                      color: theme.colorScheme.secondary,
                    ),
                  ),
                ]
              : null,
          style: TextStyle(
            color: theme.colorScheme.secondary,
            fontWeight: FontWeight.bold,
          ),
        ),
      ),
      subtitle: subText == null ? null : Text(subText),
      trailing: trailing,
      subtitleTextStyle: theme.textTheme.labelSmall?.copyWith(
        color: theme.colorScheme.secondary,
      ),
    );
  }

  static Widget buildCard(
    BuildContext context, {
    required Widget icon,
    required String title,
    required String subtitle,
    VerticalButtonGroupPosition? groupPosition,
    String? subsubtitle,
    bool emphasize = false,
    bool? isThreeLine,
    Function()? action,
  }) {
    final theme = Theme.of(context);
    final Color? emphasisColor = theme.colorScheme.secondary;
    final Color? onEmphasisColor = theme.colorScheme.onSecondary;
    final Color? color = theme.colorScheme.secondaryContainer;
    final Color? onColor = theme.colorScheme.onSecondaryContainer;

    final listTile = ListTile(
      textColor: emphasize ? onEmphasisColor : onColor,
      iconColor: emphasize ? onEmphasisColor : onColor,
      onTap: action,
      contentPadding: const EdgeInsets.symmetric(horizontal: 16, vertical: 8),
      leading: icon,
      trailing: const Icon(Icons.chevron_right_rounded),
      title: Text(title),
      isThreeLine: isThreeLine,
      subtitle: Text.rich(
        TextSpan(
          text: subtitle,
          children: subsubtitle == null
              ? null
              : [
                  const TextSpan(text: '\n'),
                  TextSpan(
                    text: subsubtitle,
                    style: TextStyle(
                      fontStyle: FontStyle.italic,
                      color: theme.colorScheme.outline,
                      fontSize: 13,
                    ),
                  ),
                ],
        ),
      ),
    );

    return Card.filled(
      color: emphasize ? emphasisColor : color,
      shape: RoundedRectangleBorder(
        borderRadius: switch (groupPosition) {
          null => cardBorder,
          VerticalButtonGroupPosition.top => cardBorderTop,
          VerticalButtonGroupPosition.bottom => cardBorderBottom,
          VerticalButtonGroupPosition.middle => cardBorderMiddle,
          VerticalButtonGroupPosition.single => cardBorder,
        },
      ),
      clipBehavior: Clip.hardEdge,
      margin:
          (groupPosition == VerticalButtonGroupPosition.top ||
              groupPosition == VerticalButtonGroupPosition.middle)
          ? cardMargin.copyWith(bottom: 0)
          : cardMargin,
      child: listTile,
    );
  }

  static void showWalletCreateDialog(BuildContext context) async {
    final homeCtx = HomeContext.of(context)!;
    final devMode =
        SettingsContext.of(context)?.settings.isInDeveloperMode() ?? false;

    AccessStructureRef? asRef;
    if (!devMode) {
      asRef = await MaybeFullscreenDialog.show<AccessStructureRef>(
        context: context,
        barrierDismissible: false,
        child: WalletCreatePage(),
      );
    } else {
      // Relays are only reached once the user picks a group wallet, so a personal wallet never
      // waits on them or fails because of their settings.
      final nostr = NostrContext.of(context);
      final choice = await MaybeFullscreenDialog.show<WalletTypeChoice>(
        context: context,
        barrierDismissible: false,
        child: OrgKeygenPage(connect: () => nostr.nostrClient),
      );
      if (!context.mounted || choice == null) return;

      switch (choice) {
        case WalletTypeChoicePersonal():
          asRef = await MaybeFullscreenDialog.show<AccessStructureRef>(
            context: context,
            barrierDismissible: false,
            child: WalletCreatePage(),
          );
        case WalletTypeChoiceOrganisation(:final accessStructureRef):
          asRef = accessStructureRef;
      }
    }

    if (!context.mounted || asRef == null) return;
    await showUnplugDevicesDialog(context);
    if (!context.mounted) return;
    homeCtx.openNewlyCreatedWallet(asRef.keyId);
  }

  static Future<void> showRestoreChooserDialog(BuildContext context) async {
    final devMode =
        SettingsContext.of(context)?.settings.isInDeveloperMode() ?? false;
    if (!devMode) {
      showWalletRecoverDialog(context);
      return;
    }
    final choice = await MaybeFullscreenDialog.show<RestoreChoice>(
      context: context,
      barrierDismissible: true,
      child: const RestoreChooser(),
    );
    if (choice == null || !context.mounted) return;
    switch (choice) {
      case RestoreChoice.local:
        showWalletRecoverDialog(context);
      case RestoreChoice.remote:
        await showRemoteRecoveryDialog(context);
    }
  }

  static void showWalletRecoverDialog(BuildContext context) async {
    final homeCtx = HomeContext.of(context)!;

    final restorationId = await MaybeFullscreenDialog.show<RestorationId>(
      context: context,
      barrierDismissible: true,
      child: RecoveryFlowWithDiscovery(
        recoveryContext: RecoveryContext.newRestoration(),
      ),
    );

    await coord.cancelProtocol();
    if (restorationId == null) return;
    homeCtx.walletListController.selectRecoveringWallet(restorationId);
  }

  static Future<void> showRemoteRecoveryDialog(BuildContext context) async {
    final homeCtx = HomeContext.of(context)!;
    final nostrClient = await NostrContext.of(context).nostrClient;
    if (!context.mounted) return;
    final asRef = await MaybeFullscreenDialog.show<AccessStructureRef>(
      context: context,
      barrierDismissible: false,
      child: RemoteRecoveryPage.create(coord: coord, nostrClient: nostrClient),
    );
    if (asRef == null || !context.mounted) return;
    await showUnplugDevicesDialog(context);
    if (!context.mounted) return;
    homeCtx.openNewlyCreatedWallet(asRef.keyId);
  }

  static Future<void> showJoinFromLinkDialog(
    BuildContext context, {
    String? initialLink,
  }) async {
    final homeCtx = HomeContext.of(context)!;
    final devMode =
        SettingsContext.of(context)?.settings.isInDeveloperMode() ?? false;
    final keyId = await MaybeFullscreenDialog.show<KeyId>(
      context: context,
      child: JoinLinkPage(initialLink: initialLink, remoteEnabled: devMode),
    );
    if (keyId != null && context.mounted) {
      homeCtx.openNewlyCreatedWallet(keyId);
    }
  }

  static void showAddKeyDialog(
    BuildContext context,
    AccessStructureRef accessStructureRef,
  ) async {
    await MaybeFullscreenDialog.show<RestorationId>(
      context: context,
      child: RecoveryFlowWithDiscovery(
        recoveryContext: RecoveryContext.addingToWallet(
          accessStructureRef: accessStructureRef,
        ),
      ),
    );
    await coord.cancelProtocol();
  }
}

Function(AddType) makeOnPressed(BuildContext context) {
  return (addType) {
    switch (addType) {
      case AddType.newWallet:
        WalletAddColumn.showWalletCreateDialog(context);
      case AddType.recoverWallet:
        WalletAddColumn.showRestoreChooserDialog(context);
      case AddType.joinFromLink:
        WalletAddColumn.showJoinFromLinkDialog(context);
    }
  };
}

enum _JoinState { input, confirm, loading, notFound, preview, success, error }

/// The keygen host or the recovery leader that a link names. Joiners only trust this key's
/// lobby, so the user sees it before joining.
class _LinkHost extends StatelessWidget {
  const _LinkHost({required this.host, required this.isLeader});

  final PublicKey host;
  final bool isLeader;

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final npub = shortenNpub(host.toNpub());
    return Row(
      mainAxisSize: MainAxisSize.min,
      children: [
        NostrAvatar.small(pubkey: host),
        const SizedBox(width: 8),
        Flexible(
          child: Text(
            isLeader ? 'Led by $npub' : 'Hosted by $npub',
            style: theme.textTheme.bodyMedium,
          ),
        ),
      ],
    );
  }
}

/// What the confirm step says about each kind of link. Nothing is joined, looked up or saved
/// until the user taps the action.
({String title, String body, String action, IconData icon}) joinLinkDescription(
  LinkKind kind,
) => switch (kind) {
  LinkKind.channel => (
    title: 'Shared wallet',
    body:
        'This link invites you to watch a shared wallet and talk with its '
        'members. Frostsnap looks the wallet up on your relays, and nothing '
        'is saved until you add the wallet.',
    action: 'Look up wallet',
    icon: Icons.account_balance_wallet_outlined,
  ),
  LinkKind.keygen => (
    title: 'New wallet',
    body:
        'This link invites you to create a new wallet with other people. '
        'Joining shows you and your devices to everyone who has the link.',
    action: 'Join',
    icon: Icons.add_rounded,
  ),
  LinkKind.recovery => (
    title: 'Wallet recovery',
    body:
        'This link invites you to recover a wallet with other people. '
        'Joining shows you to everyone who has the link, and you choose '
        'which key shares to post.',
    action: 'Join',
    icon: Icons.restore_rounded,
  ),
  LinkKind.unknown => (
    title: 'Invite link',
    body: "This link isn't a Frostsnap invite.",
    action: 'Join',
    icon: Icons.link_off_rounded,
  ),
};

/// Universal join-via-link entry point accepting any `frostsnap://…` invite.
///
/// A link that arrives from outside the app (`initialLink`) opens on a confirm step that says
/// what the link is. The app connects to relays, creates an identity or saves anything only
/// after the user taps the action there.
class JoinLinkPage extends StatefulWidget {
  final String? initialLink;

  /// Remote wallets are a developer feature for now. When this is false a link only shows
  /// what it is and how to turn the feature on.
  final bool remoteEnabled;

  /// Looks a shared wallet link up. Tests replace it, since the real lookup reaches relays.
  @visibleForTesting
  final Future<ChannelInvite> Function(String link)? lookUpChannel;

  /// Whether the invited wallet is already in the app. Tests replace it, since the real check
  /// reads the coordinator.
  @visibleForTesting
  final bool Function(ChannelInvite invite)? alreadySaved;

  /// Joins a keygen or recovery lobby. Tests replace it, since the real join reaches relays.
  @visibleForTesting
  final Future<KeyId?> Function(LinkKind kind, String link)? joinLobby;

  const JoinLinkPage({
    super.key,
    this.initialLink,
    this.remoteEnabled = true,
    this.lookUpChannel,
    this.alreadySaved,
    this.joinLobby,
  });

  @override
  State<JoinLinkPage> createState() => _JoinLinkPageState();
}

class _JoinLinkPageState extends State<JoinLinkPage> {
  late final TextEditingController _controller;
  late _JoinState _state;
  String? _error;
  String _loadingText = 'Connecting…';
  String? _walletName;
  KeyId? _keyId;
  String? _invalidLinkError;
  ChannelInvite? _invite;
  bool _inviteAlreadySaved = false;

  @override
  void initState() {
    super.initState();
    _controller = TextEditingController(text: widget.initialLink ?? '');
    _state = _startState;
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  String get _link => _controller.text.trim();

  /// A link from outside the app starts on the confirm step, and a link typed
  /// in starts on the input step.
  _JoinState get _startState =>
      widget.initialLink != null ? _JoinState.confirm : _JoinState.input;

  /// A typed, pasted or scanned link goes to the same confirm step as a link from outside
  /// the app, so nothing happens until the user has seen what the link is.
  void _review() {
    final link = _link;
    if (link.isEmpty) return;
    if (classifyJoinLink(link) == LinkKind.unknown) {
      setState(() => _invalidLinkError = "This isn't a Frostsnap invite link.");
      return;
    }
    setState(() {
      _invalidLinkError = null;
      _state = _JoinState.confirm;
    });
  }

  Future<void> _submit() async {
    final link = _link;
    if (link.isEmpty) return;

    final kind = classifyJoinLink(link);
    if (kind == LinkKind.unknown) {
      setState(() => _invalidLinkError = "This isn't a Frostsnap invite link.");
      return;
    }

    switch (kind) {
      case LinkKind.channel:
        await _run('Looking up the wallet…', () async {
          final invite = await _lookUpChannel(link);
          if (invite == null || !mounted) return;
          final alreadySaved =
              (widget.alreadySaved ??
              (invite) => invite.alreadySaved(coord: coord))(invite);
          setState(() {
            _inviteAlreadySaved = alreadySaved;
            _invite = invite;
            _state = _JoinState.preview;
          });
        });
      case LinkKind.keygen:
        await _run(
          'Waiting for the host',
          () => _finishWith(_joinLobby(kind, link)),
        );
      case LinkKind.recovery:
        await _run(
          'Waiting for the leader',
          () => _finishWith(_joinLobby(kind, link)),
        );
      case LinkKind.unknown:
        throw StateError(
          'unreachable because unknown links are filtered above',
        );
    }
  }

  Future<void> _run(String loadingText, Future<void> Function() work) async {
    setState(() {
      _state = _JoinState.loading;
      _loadingText = loadingText;
      _error = null;
      _invalidLinkError = null;
    });
    try {
      await work();
    } on LobbyNotFound {
      if (mounted) setState(() => _state = _JoinState.notFound);
    } catch (e) {
      if (!mounted) return;
      setState(() {
        _state = _JoinState.error;
        _error = displayExceptionMessage(e);
      });
    }
  }

  Future<KeyId?> _joinLobby(LinkKind kind, String link) {
    final join = widget.joinLobby;
    if (join != null) return join(kind, link);
    return kind == LinkKind.keygen ? _joinKeygen(link) : _joinRecovery(link);
  }

  Future<void> _finishWith(Future<KeyId?> joining) async {
    final keyId = await joining;
    if (!mounted) return;
    if (keyId == null) {
      setState(() => _state = _startState);
      return;
    }
    _keyId = keyId;
    _walletName = coord.getFrostKey(keyId: keyId)?.keyName() ?? 'Wallet';
    setState(() => _state = _JoinState.success);
    await Future.delayed(const Duration(milliseconds: 1200));
    if (mounted) Navigator.pop(context, _keyId);
  }

  Future<ChannelInvite?> _lookUpChannel(String link) async {
    final lookUp = widget.lookUpChannel;
    if (lookUp != null) return lookUp(link);
    final invite = parseFrostsnapLink(link: link);
    final client = await NostrContext.of(context).nostrClient;
    if (!mounted) return null;
    return client.fetchChannelInvite(invite: invite);
  }

  Future<void> _addInvitedWallet() async {
    final invite = _invite;
    if (invite == null) return;
    await _run('Adding the wallet…', () => _finishWith(_saveInvite(invite)));
  }

  Future<KeyId?> _saveInvite(ChannelInvite invite) async {
    // A wallet that's already here only opens. The invite can't change who owns its shares or
    // turn shared mode on for the wallet.
    if (invite.alreadySaved(coord: coord)) {
      return invite.accessStructureRef().keyId;
    }
    final nostr = NostrContext.of(context);
    final encryptionKey = await SecureKeyProvider.getEncryptionKey();
    if (!mounted) return null;
    return invite.save(
      coord: coord,
      settings: nostr.nostrSettings,
      encryptionKey: encryptionKey,
    );
  }

  Future<KeyId?> _joinKeygen(String link) async {
    final client = await NostrContext.of(context).nostrClient;
    if (!mounted) return null;
    final asRef = await OrgKeygenPage.dispatchKeygenJoin(
      context: context,
      nostrClient: client,
      link: link,
    );
    return asRef?.keyId;
  }

  Future<KeyId?> _joinRecovery(String link) async {
    final client = await NostrContext.of(context).nostrClient;
    if (!mounted) return null;
    final asRef = await RemoteRecoveryPage.dispatchJoin(
      context: context,
      coord: coord,
      nostrClient: client,
      link: link,
    );
    return asRef?.keyId;
  }

  @override
  Widget build(BuildContext context) {
    return switch (_state) {
      _JoinState.input => _buildInputStep(context),
      _JoinState.confirm => _buildConfirmStep(context),
      _JoinState.loading => _buildLoadingStep(context),
      _JoinState.notFound => _buildNotFoundStep(context),
      _JoinState.preview => _buildPreviewStep(context, _invite!),
      _JoinState.success => _buildSuccessStep(context),
      _JoinState.error => _buildErrorStep(context),
    };
  }

  MultiStepDialogScaffold _buildInputStep(BuildContext context) {
    final theme = Theme.of(context);
    return MultiStepDialogScaffold(
      stepKey: _JoinState.input,
      title: const Text('Join with invite link'),
      showClose: true,
      body: SliverToBoxAdapter(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(
              Icons.link_rounded,
              size: 64,
              color: theme.colorScheme.primary,
            ),
            const SizedBox(height: 24),
            Text(
              'Paste or scan a Frostsnap invite. It can be for a shared '
              'wallet, a new wallet or a recovery.',
              style: theme.textTheme.bodyLarge,
              textAlign: TextAlign.center,
            ),
            const SizedBox(height: 24),
            InviteLinkInput(
              controller: _controller,
              onSubmit: _review,
              errorText: _invalidLinkError,
              hintText: 'frostsnap://…',
            ),
          ],
        ),
      ),
      footer: Align(
        alignment: Alignment.centerRight,
        child: FilledButton.icon(
          onPressed: _review,
          icon: const Icon(Icons.login_rounded),
          label: const Text('Join'),
        ),
      ),
    );
  }

  MultiStepDialogScaffold _buildConfirmStep(BuildContext context) {
    final theme = Theme.of(context);
    final joinLink = readJoinLink(_link);
    final kind = joinLink.kind;
    final description = joinLinkDescription(kind);
    final problem = joinLink.problem;
    final host = joinLink.host;
    final canJoin = widget.remoteEnabled && joinLink.usable;
    return MultiStepDialogScaffold(
      stepKey: _JoinState.confirm,
      title: Text(description.title),
      showClose: true,
      body: SliverToBoxAdapter(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(description.icon, size: 64, color: theme.colorScheme.primary),
            const SizedBox(height: 24),
            Text(
              description.body,
              style: theme.textTheme.bodyLarge,
              textAlign: TextAlign.center,
            ),
            if (host != null) ...[
              const SizedBox(height: 16),
              _LinkHost(host: host, isLeader: kind == LinkKind.recovery),
            ],
            if (problem != null) ...[
              const SizedBox(height: 16),
              Text(
                problem,
                style: theme.textTheme.bodyMedium?.copyWith(
                  color: theme.colorScheme.error,
                ),
                textAlign: TextAlign.center,
              ),
            ],
            if (canJoin) ...[
              const SizedBox(height: 16),
              Text(
                _connectionNote(context),
                style: theme.textTheme.bodyMedium?.copyWith(
                  color: theme.colorScheme.onSurfaceVariant,
                ),
                textAlign: TextAlign.center,
              ),
            ],
            if (!widget.remoteEnabled && joinLink.usable) ...[
              const SizedBox(height: 16),
              Text(
                'Joining with invite links is still in development. Turn on '
                'developer mode in Settings to try the feature.',
                style: theme.textTheme.bodyMedium?.copyWith(
                  color: theme.colorScheme.onSurfaceVariant,
                ),
                textAlign: TextAlign.center,
              ),
            ],
          ],
        ),
      ),
      footer: Row(
        children: [
          TextButton(
            onPressed: () => widget.initialLink != null
                ? Navigator.pop(context)
                : setState(() => _state = _JoinState.input),
            child: Text(canJoin ? 'Cancel' : 'Close'),
          ),
          const Spacer(),
          if (canJoin)
            FilledButton(onPressed: _submit, child: Text(description.action)),
        ],
      ),
    );
  }

  /// How joining reaches the relays, so the user knows who sees their
  /// address before they agree.
  String _connectionNote(BuildContext context) {
    final settings = NostrContext.maybeOf(context)?.nostrSettings;
    if (settings?.socks5Proxy() != null) {
      return 'Joining connects to your relays through your SOCKS5 proxy.';
    }
    return 'Joining connects to your relays directly, so they can see your '
        'IP address.';
  }

  MultiStepDialogScaffold _buildPreviewStep(
    BuildContext context,
    ChannelInvite invite,
  ) {
    final theme = Theme.of(context);
    final asRef = invite.accessStructureRef();
    final alreadyAdded = _inviteAlreadySaved;
    final network = invite.purpose().bitcoinNetwork();
    final networkText = switch (network) {
      null => 'This is a test wallet.',
      final n when n.isMainnet() => 'This wallet holds real bitcoin.',
      final n => 'This wallet uses the ${n.name()} network.',
    };
    final paragraphs = [
      'Any ${invite.threshold()} of its keys can sign. $networkText',
      alreadyAdded
          ? 'This wallet is already in the app.'
          : 'None of your devices will hold a key for this wallet in this '
                "app. You can watch the wallet and talk with its members, but "
                "you can't sign from here.",
      'Check that the wallet code '
          '${recoveryCheckCode(asRef.accessStructureId)} matches what the '
          'person who invited you sees.',
    ];
    return MultiStepDialogScaffold(
      stepKey: _JoinState.preview,
      title: Text(invite.keyName()),
      showClose: true,
      body: SliverToBoxAdapter(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.stretch,
          children: [
            for (final text in paragraphs)
              Padding(
                padding: const EdgeInsets.only(bottom: 16),
                child: Text(text, style: theme.textTheme.bodyLarge),
              ),
          ],
        ),
      ),
      footer: Row(
        children: [
          TextButton(
            onPressed: () => Navigator.pop(context),
            child: const Text('Cancel'),
          ),
          const Spacer(),
          FilledButton(
            onPressed: _addInvitedWallet,
            child: Text(alreadyAdded ? 'Open wallet' : 'Add wallet'),
          ),
        ],
      ),
    );
  }

  MultiStepDialogScaffold _buildLoadingStep(BuildContext context) {
    final theme = Theme.of(context);
    return MultiStepDialogScaffold(
      stepKey: _JoinState.loading,
      title: const Text('Joining…'),
      showClose: true,
      body: SliverToBoxAdapter(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            const SizedBox(
              width: 64,
              height: 64,
              child: CircularProgressIndicator(strokeWidth: 3),
            ),
            const SizedBox(height: 24),
            Text(
              _loadingText,
              style: theme.textTheme.headlineSmall,
              textAlign: TextAlign.center,
            ),
          ],
        ),
      ),
    );
  }

  /// The host or leader didn't turn up within the wait. Nothing is left running, so Retry
  /// joins again and Leave closes the page.
  MultiStepDialogScaffold _buildNotFoundStep(BuildContext context) {
    final theme = Theme.of(context);
    final who = classifyJoinLink(_link) == LinkKind.recovery
        ? 'leader'
        : 'host';
    return MultiStepDialogScaffold(
      stepKey: _JoinState.notFound,
      title: const Text('Lobby not found'),
      showClose: true,
      body: SliverToBoxAdapter(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(
              Icons.search_off_rounded,
              size: 64,
              color: theme.colorScheme.onSurfaceVariant,
            ),
            const SizedBox(height: 24),
            Text(
              "Frostsnap can't find this lobby. Check that the $who is online "
              'and that you have the whole link.',
              style: theme.textTheme.bodyLarge,
              textAlign: TextAlign.center,
            ),
          ],
        ),
      ),
      footer: Row(
        children: [
          TextButton(
            onPressed: () => Navigator.pop(context),
            child: const Text('Leave'),
          ),
          const Spacer(),
          FilledButton.icon(
            onPressed: _submit,
            icon: const Icon(Icons.refresh),
            label: const Text('Retry'),
          ),
        ],
      ),
    );
  }

  MultiStepDialogScaffold _buildSuccessStep(BuildContext context) {
    final theme = Theme.of(context);
    return MultiStepDialogScaffold(
      stepKey: _JoinState.success,
      title: const Text('Joined'),
      body: SliverToBoxAdapter(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            const AnimatedCheckCircle(size: 64),
            const SizedBox(height: 24),
            Text(
              _walletName ?? 'Wallet',
              style: theme.textTheme.headlineSmall,
              textAlign: TextAlign.center,
            ),
            const SizedBox(height: 8),
            const Text('The wallet is ready.', textAlign: TextAlign.center),
          ],
        ),
      ),
    );
  }

  MultiStepDialogScaffold _buildErrorStep(BuildContext context) {
    final theme = Theme.of(context);
    return MultiStepDialogScaffold(
      stepKey: _JoinState.error,
      title: const Text('Error'),
      showClose: true,
      body: SliverToBoxAdapter(
        child: Container(
          decoration: BoxDecoration(
            color: theme.colorScheme.errorContainer,
            borderRadius: BorderRadius.circular(12),
          ),
          padding: const EdgeInsets.all(24),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              Icon(
                Icons.error_outline_rounded,
                size: 64,
                color: theme.colorScheme.onErrorContainer,
              ),
              const SizedBox(height: 24),
              Text(
                'Failed to join',
                style: theme.textTheme.headlineSmall?.copyWith(
                  color: theme.colorScheme.onErrorContainer,
                ),
                textAlign: TextAlign.center,
              ),
              const SizedBox(height: 16),
              Text(
                _error ?? 'Unknown error',
                style: TextStyle(color: theme.colorScheme.onErrorContainer),
                textAlign: TextAlign.center,
              ),
            ],
          ),
        ),
      ),
      footer: Align(
        alignment: Alignment.centerRight,
        child: FilledButton.icon(
          onPressed: () => setState(() => _state = _startState),
          icon: const Icon(Icons.refresh),
          label: const Text('Try Again'),
          style: FilledButton.styleFrom(
            backgroundColor: theme.colorScheme.error,
            foregroundColor: theme.colorScheme.onError,
          ),
        ),
      ),
    );
  }
}
