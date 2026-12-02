import 'package:flutter/material.dart';
import 'package:frostsnap/copy_feedback.dart';
import 'package:frostsnap/nostr_chat/nostr_profile.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';

/// Advanced settings page for shared-wallet display name, custom/private
/// relay URLs, SOCKS5/Tor proxy, and optional Nostr identity management.
class ProfileSettingsPage extends StatefulWidget {
  const ProfileSettingsPage({super.key});

  @override
  State<ProfileSettingsPage> createState() => _ProfileSettingsPageState();
}

class _ProfileSettingsPageState extends State<ProfileSettingsPage> {
  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(title: const Text('Network & Relay Settings')),
      body: MyProfileBuilder(
        builder: (context, pubkey, _) {
          final nostr = NostrContext.of(context);
          final identity = nostr.nostrSettings.currentIdentity();
          return ListView(
            padding: const EdgeInsets.all(24),
            children: [
              if (identity is NostrIdentity_Imported)
                _ImportedModeSection(
                  key: ValueKey((
                    'imported',
                    identityPubkey(identity: identity).toHex(),
                  )),
                  identity: identity,
                  onRefreshed: () => setState(() {}),
                )
              else if (identity is NostrIdentity_Generated)
                _GeneratedModeSection(
                  key: ValueKey((
                    'generated',
                    identityPubkey(identity: identity).toHex(),
                  )),
                  identity: identity,
                  onUpdated: () => setState(() {}),
                )
              else
                _NoIdentitySection(
                  pubkey: pubkey,
                  onCreated: () => setState(() {}),
                ),
              const SizedBox(height: 28),
              const Divider(),
              const SizedBox(height: 20),
              _NetworkTransportSection(onChanged: () => setState(() {})),
              const SizedBox(height: 28),
              const Divider(),
              const SizedBox(height: 12),
              _AdvancedIdentitySection(onChanged: () => setState(() {})),
            ],
          );
        },
      ),
    );
  }
}

class _GeneratedModeSection extends StatefulWidget {
  final NostrIdentity_Generated identity;
  final VoidCallback onUpdated;

  const _GeneratedModeSection({
    super.key,
    required this.identity,
    required this.onUpdated,
  });

  @override
  State<_GeneratedModeSection> createState() => _GeneratedModeSectionState();
}

class _GeneratedModeSectionState extends State<_GeneratedModeSection> {
  late final TextEditingController _nameController;
  bool _saving = false;

  @override
  void initState() {
    super.initState();
    _nameController = TextEditingController(text: widget.identity.name);
  }

  @override
  void dispose() {
    _nameController.dispose();
    super.dispose();
  }

  Future<void> _saveName() async {
    if (_saving) return;
    final name = _nameController.text.trim();
    if (name.isEmpty) {
      ScaffoldMessenger.of(context).showSnackBar(
        const SnackBar(content: Text('Please enter a display name')),
      );
      return;
    }
    setState(() => _saving = true);
    try {
      final nostr = NostrContext.of(context);
      await nostr.nostrSettings.updateGeneratedDisplayName(name: name);
      if (!mounted) return;
      ScaffoldMessenger.of(
        context,
      ).showSnackBar(const SnackBar(content: Text('Display name saved')));
      widget.onUpdated();
    } catch (e) {
      if (!mounted) return;
      ScaffoldMessenger.of(
        context,
      ).showSnackBar(SnackBar(content: Text('Failed to save name: $e')));
    } finally {
      if (mounted) setState(() => _saving = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    final pubkey = identityPubkey(identity: widget.identity);
    final profile = NostrProfile(
      name: widget.identity.name,
      displayName: widget.identity.name,
    );
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Center(
          child: NostrAvatar.large(pubkey: pubkey, profile: profile),
        ),
        const SizedBox(height: 16),
        TextField(
          controller: _nameController,
          decoration: const InputDecoration(
            labelText: 'Display name in shared wallets',
            border: OutlineInputBorder(),
            helperText: 'Shown only to co-signers inside your encrypted groups',
          ),
          textInputAction: TextInputAction.done,
          onSubmitted: (_) => _saveName(),
        ),
        const SizedBox(height: 12),
        Align(
          alignment: Alignment.centerRight,
          child: FilledButton(
            onPressed: _saving ? null : _saveName,
            child: _saving
                ? const SizedBox(
                    width: 16,
                    height: 16,
                    child: CircularProgressIndicator(strokeWidth: 2),
                  )
                : const Text('Save name'),
          ),
        ),
      ],
    );
  }
}

class _ImportedModeSection extends StatefulWidget {
  final NostrIdentity_Imported identity;
  final VoidCallback onRefreshed;

  const _ImportedModeSection({
    super.key,
    required this.identity,
    required this.onRefreshed,
  });

  @override
  State<_ImportedModeSection> createState() => _ImportedModeSectionState();
}

class _ImportedModeSectionState extends State<_ImportedModeSection> {
  bool _refreshing = false;

  Future<void> _refresh() async {
    if (_refreshing) return;
    setState(() => _refreshing = true);
    try {
      final nostr = NostrContext.of(context);
      final client = await nostr.nostrClient;
      final pubkey = identityPubkey(identity: widget.identity);
      final fresh = await client.refreshImportedProfile(pubkey: pubkey);
      if (!mounted) return;
      if (fresh == null) {
        ScaffoldMessenger.of(context).showSnackBar(
          const SnackBar(content: Text('No public profile found.')),
        );
        return;
      }
      final nsec = nostr.nostrSettings.getNsec();
      await nostr.nostrSettings.setImportedIdentity(
        nsec: nsec,
        cachedPublicProfile: fresh,
      );
      if (!mounted) return;
      ScaffoldMessenger.of(
        context,
      ).showSnackBar(const SnackBar(content: Text('Profile refreshed')));
      widget.onRefreshed();
    } catch (e) {
      if (!mounted) return;
      ScaffoldMessenger.of(
        context,
      ).showSnackBar(SnackBar(content: Text('Refresh failed: $e')));
    } finally {
      if (mounted) setState(() => _refreshing = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final pubkey = identityPubkey(identity: widget.identity);
    final profile = widget.identity.cachedProfile;
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Center(
          child: NostrAvatar.large(pubkey: pubkey, profile: profile),
        ),
        const SizedBox(height: 12),
        Center(
          child: Text(
            getDisplayName(profile, pubkey),
            style: theme.textTheme.titleLarge,
          ),
        ),
        const SizedBox(height: 8),
        Center(
          child: Text(
            'Using an imported external Nostr key.\n'
            'Refresh below to pull updates from your configured relays.',
            textAlign: TextAlign.center,
            style: theme.textTheme.bodySmall?.copyWith(
              color: theme.colorScheme.onSurfaceVariant,
            ),
          ),
        ),
        const SizedBox(height: 12),
        Center(
          child: OutlinedButton.icon(
            onPressed: _refreshing ? null : _refresh,
            icon: _refreshing
                ? const SizedBox(
                    width: 16,
                    height: 16,
                    child: CircularProgressIndicator(strokeWidth: 2),
                  )
                : const Icon(Icons.refresh),
            label: const Text('Refresh public profile'),
          ),
        ),
      ],
    );
  }
}

class _NoIdentitySection extends StatelessWidget {
  final PublicKey? pubkey;
  final VoidCallback onCreated;

  const _NoIdentitySection({required this.pubkey, required this.onCreated});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Center(child: NostrAvatar.large(pubkey: pubkey)),
        const SizedBox(height: 12),
        Text(
          'A private coordination key is created automatically the first time '
          'you create, join, or recover a shared wallet.',
          textAlign: TextAlign.center,
          style: theme.textTheme.bodyMedium?.copyWith(
            color: theme.colorScheme.onSurfaceVariant,
          ),
        ),
        const SizedBox(height: 12),
        Center(
          child: FilledButton.tonal(
            onPressed: () async {
              await NostrContext.of(context).ensureIdentity(context);
              onCreated();
            },
            child: const Text('Create local identity now'),
          ),
        ),
      ],
    );
  }
}

class _NetworkTransportSection extends StatefulWidget {
  final VoidCallback onChanged;
  const _NetworkTransportSection({required this.onChanged});

  @override
  State<_NetworkTransportSection> createState() =>
      _NetworkTransportSectionState();
}

class _NetworkTransportSectionState extends State<_NetworkTransportSection> {
  final _relaysController = TextEditingController();
  final _proxyController = TextEditingController();
  bool _saving = false;
  bool _initialized = false;
  String? _error;

  @override
  void didChangeDependencies() {
    super.didChangeDependencies();
    if (!_initialized) {
      final settings = NostrContext.of(context).nostrSettings;
      _relaysController.text = settings.relayUrls().join('\n');
      _proxyController.text = settings.socks5Proxy() ?? '';
      _initialized = true;
    }
  }

  @override
  void dispose() {
    _relaysController.dispose();
    _proxyController.dispose();
    super.dispose();
  }

  Future<void> _saveTransport() async {
    if (_saving) return;
    setState(() {
      _saving = true;
      _error = null;
    });
    try {
      final nostr = NostrContext.of(context);
      final urls = _relaysController.text
          .split(RegExp(r'[\n,]'))
          .map((s) => s.trim())
          .where((s) => s.isNotEmpty)
          .toList();
      final proxyRaw = _proxyController.text.trim();
      await nostr.nostrSettings.setRelayUrls(urls: urls);
      await nostr.nostrSettings.setSocks5Proxy(
        proxy: proxyRaw.isEmpty ? null : proxyRaw,
      );
      await nostr.reconnectClient();
      if (!mounted) return;
      ScaffoldMessenger.of(context).showSnackBar(
        const SnackBar(content: Text('Relay and proxy settings saved')),
      );
      widget.onChanged();
    } catch (e) {
      if (!mounted) return;
      setState(() => _error = '$e');
    } finally {
      if (mounted) setState(() => _saving = false);
    }
  }

  Future<void> _resetDefaults() async {
    if (_saving) return;
    setState(() {
      _saving = true;
      _error = null;
    });
    try {
      final nostr = NostrContext.of(context);
      _relaysController.clear();
      _proxyController.clear();
      await nostr.nostrSettings.resetNetworkSettings();
      await nostr.reconnectClient();
      if (!mounted) return;
      ScaffoldMessenger.of(context).showSnackBar(
        const SnackBar(content: Text('Network settings reset to defaults')),
      );
      widget.onChanged();
    } catch (e) {
      if (!mounted) return;
      setState(() => _error = '$e');
    } finally {
      if (mounted) setState(() => _saving = false);
    }
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final defaults = defaultRelayUrls();
    final configError = NostrContext.of(context).nostrSettings.configError();
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Text('Relays & Proxy', style: theme.textTheme.titleMedium),
        const SizedBox(height: 6),
        if (configError != null) ...[
          Card.filled(
            color: theme.colorScheme.errorContainer,
            child: Padding(
              padding: const EdgeInsets.all(12),
              child: Row(
                crossAxisAlignment: CrossAxisAlignment.start,
                children: [
                  Icon(
                    Icons.gpp_maybe_outlined,
                    color: theme.colorScheme.onErrorContainer,
                  ),
                  const SizedBox(width: 10),
                  Expanded(
                    child: Text(
                      configError,
                      style: theme.textTheme.bodySmall?.copyWith(
                        color: theme.colorScheme.onErrorContainer,
                      ),
                    ),
                  ),
                ],
              ),
            ),
          ),
          const SizedBox(height: 12),
        ],
        Text(
          'Leave relay URLs empty to use default relays (${defaults.join(", ")}). '
          'Enter one wss:// or .onion ws:// URL per line to use private relays.',
          style: theme.textTheme.bodySmall?.copyWith(
            color: theme.colorScheme.onSurfaceVariant,
          ),
        ),
        const SizedBox(height: 12),
        TextField(
          controller: _relaysController,
          minLines: 2,
          maxLines: 5,
          decoration: const InputDecoration(
            labelText: 'Custom relay URLs (optional)',
            hintText: 'wss://relay.example.com',
            border: OutlineInputBorder(),
          ),
          autocorrect: false,
          enableSuggestions: false,
        ),
        const SizedBox(height: 16),
        TextField(
          controller: _proxyController,
          decoration: const InputDecoration(
            labelText: 'SOCKS5 / Tor proxy (optional)',
            hintText: '127.0.0.1:9050',
            helperText: 'Routes relay traffic through a local SOCKS5 proxy',
            border: OutlineInputBorder(),
          ),
          autocorrect: false,
          enableSuggestions: false,
        ),
        if (_error != null) ...[
          const SizedBox(height: 12),
          Text(_error!, style: TextStyle(color: theme.colorScheme.error)),
        ],
        const SizedBox(height: 12),
        Row(
          mainAxisAlignment: MainAxisAlignment.end,
          spacing: 8,
          children: [
            TextButton(
              onPressed: _saving ? null : _resetDefaults,
              child: const Text('Reset defaults'),
            ),
            FilledButton(
              onPressed: _saving ? null : _saveTransport,
              child: _saving
                  ? const SizedBox(
                      width: 16,
                      height: 16,
                      child: CircularProgressIndicator(strokeWidth: 2),
                    )
                  : const Text('Save network settings'),
            ),
          ],
        ),
      ],
    );
  }
}

class _AdvancedIdentitySection extends StatelessWidget {
  final VoidCallback onChanged;
  const _AdvancedIdentitySection({required this.onChanged});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final nostr = NostrContext.of(context);
    final identity = nostr.nostrSettings.currentIdentity();
    final pubkey = identity != null ? identityPubkey(identity: identity) : null;

    return ExpansionTile(
      tilePadding: EdgeInsets.zero,
      shape: const Border(),
      collapsedShape: const Border(),
      title: Text(
        'Advanced Nostr Identity',
        style: theme.textTheme.titleMedium,
      ),
      subtitle: Text(
        'Optional key import, key rotation, and public identifier',
        style: theme.textTheme.bodySmall?.copyWith(
          color: theme.colorScheme.onSurfaceVariant,
        ),
      ),
      children: [
        if (pubkey != null) ...[
          const SizedBox(height: 8),
          _InfoSection(
            label: 'Public key (npub)',
            value: pubkey.toNpub(),
            onCopy: () => copyToClipboard(pubkey.toNpub()),
          ),
        ],
        const SizedBox(height: 12),
        ListTile(
          contentPadding: EdgeInsets.zero,
          leading: const Icon(Icons.key),
          title: const Text('Import existing nsec'),
          subtitle: const Text('Use an existing Nostr key instead'),
          onTap: () => _importNsec(context),
        ),
        ListTile(
          contentPadding: EdgeInsets.zero,
          leading: const Icon(Icons.refresh),
          title: const Text('Generate new private identity'),
          subtitle: const Text('Replace with a fresh unlinkable key'),
          onTap: () => _generateNew(context),
        ),
        if (identity != null)
          ListTile(
            contentPadding: EdgeInsets.zero,
            leading: Icon(Icons.delete_outline, color: theme.colorScheme.error),
            title: Text(
              'Clear stored identity',
              style: TextStyle(color: theme.colorScheme.error),
            ),
            onTap: () => _clearIdentity(context),
          ),
      ],
    );
  }

  Future<void> _importNsec(BuildContext context) async {
    final controller = TextEditingController();
    String? error;
    bool busy = false;

    final completed = await showDialog<bool>(
      context: context,
      barrierDismissible: false,
      builder: (dialogContext) => StatefulBuilder(
        builder: (dialogContext, setDialogState) => AlertDialog(
          title: const Text('Import existing nsec'),
          content: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const Text(
                'Importing an existing Nostr key links your shared-wallet '
                'identity to that Nostr profile and queries configured relays '
                'once for its profile metadata.',
              ),
              const SizedBox(height: 12),
              TextField(
                controller: controller,
                enabled: !busy,
                decoration: InputDecoration(
                  labelText: 'Enter nsec',
                  hintText: 'nsec1...',
                  border: const OutlineInputBorder(),
                  errorText: error,
                ),
                autocorrect: false,
                enableSuggestions: false,
              ),
            ],
          ),
          actions: [
            TextButton(
              onPressed: busy
                  ? null
                  : () => Navigator.of(dialogContext).pop(false),
              child: const Text('Cancel'),
            ),
            FilledButton(
              onPressed: busy
                  ? null
                  : () async {
                      final nsec = controller.text.trim();
                      if (nsec.isEmpty) {
                        setDialogState(() => error = 'Please enter an nsec');
                        return;
                      }
                      try {
                        Nsec.parse(s: nsec);
                      } catch (_) {
                        setDialogState(() => error = 'Invalid nsec format');
                        return;
                      }
                      setDialogState(() {
                        busy = true;
                        error = null;
                      });
                      try {
                        final nostr = NostrContext.of(context);
                        final client = await nostr.nostrClient;
                        final cached = await client.fetchProfileForImport(
                          nsec: nsec,
                        );
                        await nostr.nostrSettings.setImportedIdentity(
                          nsec: nsec,
                          cachedPublicProfile: cached,
                        );
                        if (!dialogContext.mounted) return;
                        Navigator.of(dialogContext).pop(true);
                      } catch (e) {
                        setDialogState(() {
                          busy = false;
                          error = '$e';
                        });
                      }
                    },
              child: busy
                  ? const SizedBox(
                      width: 16,
                      height: 16,
                      child: CircularProgressIndicator(strokeWidth: 2),
                    )
                  : const Text('Import'),
            ),
          ],
        ),
      ),
    );

    if (completed == true && context.mounted) {
      ScaffoldMessenger.of(
        context,
      ).showSnackBar(const SnackBar(content: Text('Nostr identity imported')));
      onChanged();
    }
  }

  Future<void> _generateNew(BuildContext context) async {
    final controller = TextEditingController();
    String? error;
    bool busy = false;

    final completed = await showDialog<bool>(
      context: context,
      barrierDismissible: false,
      builder: (dialogContext) => StatefulBuilder(
        builder: (dialogContext, setDialogState) => AlertDialog(
          title: const Text('Generate new identity'),
          content: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              const Text(
                'Replaces your current coordination key with a fresh private '
                'one. Choose the display name other group members will see.',
              ),
              const SizedBox(height: 12),
              TextField(
                controller: controller,
                enabled: !busy,
                autofocus: true,
                decoration: InputDecoration(
                  labelText: 'Display name',
                  errorText: error,
                  border: const OutlineInputBorder(),
                ),
                textInputAction: TextInputAction.done,
              ),
            ],
          ),
          actions: [
            TextButton(
              onPressed: busy
                  ? null
                  : () => Navigator.of(dialogContext).pop(false),
              child: const Text('Cancel'),
            ),
            FilledButton(
              onPressed: busy
                  ? null
                  : () async {
                      final name = controller.text.trim();
                      if (name.isEmpty) {
                        setDialogState(
                          () => error = 'Please enter a display name',
                        );
                        return;
                      }
                      setDialogState(() {
                        busy = true;
                        error = null;
                      });
                      try {
                        final nostr = NostrContext.of(context);
                        await nostr.nostrSettings.generateNewIdentity(
                          name: name,
                        );
                        if (!dialogContext.mounted) return;
                        Navigator.of(dialogContext).pop(true);
                      } catch (e) {
                        setDialogState(() {
                          busy = false;
                          error = '$e';
                        });
                      }
                    },
              child: busy
                  ? const SizedBox(
                      width: 16,
                      height: 16,
                      child: CircularProgressIndicator(strokeWidth: 2),
                    )
                  : const Text('Generate'),
            ),
          ],
        ),
      ),
    );

    if (completed == true && context.mounted) {
      ScaffoldMessenger.of(context).showSnackBar(
        const SnackBar(content: Text('New private identity generated')),
      );
      onChanged();
    }
  }

  Future<void> _clearIdentity(BuildContext context) async {
    final confirmed = await showDialog<bool>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Clear stored identity?'),
        content: const Text(
          'Removes the stored coordination key. A fresh private identity '
          'will be created the next time you join or create a shared wallet.',
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.of(ctx).pop(false),
            child: const Text('Cancel'),
          ),
          FilledButton(
            onPressed: () => Navigator.of(ctx).pop(true),
            child: const Text('Clear'),
          ),
        ],
      ),
    );
    if (confirmed != true || !context.mounted) return;
    try {
      await NostrContext.of(context).nostrSettings.clearIdentity();
      if (!context.mounted) return;
      ScaffoldMessenger.of(
        context,
      ).showSnackBar(const SnackBar(content: Text('Identity cleared')));
      onChanged();
    } catch (e) {
      if (!context.mounted) return;
      ScaffoldMessenger.of(
        context,
      ).showSnackBar(SnackBar(content: Text('Error: $e')));
    }
  }
}

class _InfoSection extends StatelessWidget {
  final String label;
  final String value;
  final VoidCallback onCopy;

  const _InfoSection({
    required this.label,
    required this.value,
    required this.onCopy,
  });

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        Text(
          label,
          style: theme.textTheme.labelMedium?.copyWith(
            color: theme.colorScheme.onSurfaceVariant,
          ),
        ),
        const SizedBox(height: 6),
        InkWell(
          onTap: onCopy,
          borderRadius: BorderRadius.circular(8),
          child: Container(
            width: double.infinity,
            padding: const EdgeInsets.symmetric(horizontal: 12, vertical: 12),
            decoration: BoxDecoration(
              color: theme.colorScheme.surfaceContainerHighest,
              borderRadius: BorderRadius.circular(8),
            ),
            child: Row(
              children: [
                Expanded(
                  child: Text(
                    shortenNpub(value),
                    style: theme.textTheme.bodyMedium?.copyWith(
                      fontFamily: 'monospace',
                    ),
                  ),
                ),
                const SizedBox(width: 8),
                Icon(
                  Icons.copy,
                  size: 18,
                  color: theme.colorScheme.onSurfaceVariant,
                ),
              ],
            ),
          ),
        ),
      ],
    );
  }
}
