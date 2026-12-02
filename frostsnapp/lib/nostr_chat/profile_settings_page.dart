import 'package:flutter/material.dart';
import 'package:frostsnap/copy_feedback.dart';
import 'package:frostsnap/nostr_chat/identity_dialogs.dart';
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
          final status = nostr.nostrSettings.identityStatus();
          final info = nostr.nostrSettings.identityInfo();
          return ListView(
            padding: const EdgeInsets.all(24),
            children: [
              if (status == IdentityStatus.unreadable)
                _LockedIdentitySection(onReplaced: () => setState(() {}))
              else if (info is IdentityInfo_Imported)
                _ImportedModeSection(
                  key: ValueKey(('imported', info.pubkey.toHex())),
                  info: info,
                  onRefreshed: () => setState(() {}),
                )
              else if (info is IdentityInfo_Generated)
                _GeneratedModeSection(
                  key: ValueKey(('generated', info.pubkey.toHex())),
                  info: info,
                  onUpdated: () => setState(() {}),
                )
              else
                _NoIdentitySection(
                  pubkey: pubkey,
                  onCreated: () => setState(() {}),
                ),
              if (_canBackUp(status)) ...[
                const SizedBox(height: 16),
                ListTile(
                  contentPadding: EdgeInsets.zero,
                  leading: const Icon(Icons.key),
                  title: const Text('Back up key'),
                  subtitle: const Text(
                    'Save your coordination key to restore it on a new device',
                  ),
                  onTap: () => showBackupKeyDialog(context),
                ),
              ],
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

/// Only a stored key that this device can open has anything to back up.
bool _canBackUp(IdentityStatus status) =>
    status == IdentityStatus.locked || status == IdentityStatus.unlocked;

/// Edits to a stored identity that's still a plaintext row from before sealing need the
/// identity unlocked first, which seals it. Returns false when the keyring refused.
Future<bool> _readyToEdit(BuildContext context) async {
  final nostr = NostrContext.of(context);
  if (nostr.nostrSettings.identityStatus() != IdentityStatus.locked) {
    return true;
  }
  return await nostr.ensureIdentity(context) != null;
}

class _LockedIdentitySection extends StatelessWidget {
  final VoidCallback onReplaced;

  const _LockedIdentitySection({required this.onReplaced});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      children: [
        Icon(Icons.lock_outline, size: 48, color: theme.colorScheme.error),
        const SizedBox(height: 12),
        Text(
          lockedIdentityTitle,
          textAlign: TextAlign.center,
          style: theme.textTheme.titleLarge,
        ),
        const SizedBox(height: 8),
        Text(
          lockedIdentityBody,
          textAlign: TextAlign.center,
          style: theme.textTheme.bodyMedium?.copyWith(
            color: theme.colorScheme.onSurfaceVariant,
          ),
        ),
        const SizedBox(height: 16),
        Wrap(
          alignment: WrapAlignment.center,
          spacing: 8,
          runSpacing: 8,
          children: [
            OutlinedButton(
              onPressed: () async {
                if (await showImportIdentityDialog(context)) onReplaced();
              },
              child: const Text('Import key'),
            ),
            FilledButton.tonal(
              onPressed: () async {
                final replaced = await showGenerateIdentityDialog(
                  context,
                  replacingLockedKey: true,
                );
                if (replaced) onReplaced();
              },
              child: const Text('Create new identity'),
            ),
          ],
        ),
      ],
    );
  }
}

class _GeneratedModeSection extends StatefulWidget {
  final IdentityInfo_Generated info;
  final VoidCallback onUpdated;

  const _GeneratedModeSection({
    super.key,
    required this.info,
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
    _nameController = TextEditingController(text: widget.info.name);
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
      if (!await _readyToEdit(context) || !mounted) return;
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
    final pubkey = widget.info.pubkey;
    final profile = NostrProfile(
      name: widget.info.name,
      displayName: widget.info.name,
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
  final IdentityInfo_Imported info;
  final VoidCallback onRefreshed;

  const _ImportedModeSection({
    super.key,
    required this.info,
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
      final fresh = await client.refreshImportedProfile(
        pubkey: widget.info.pubkey,
      );
      if (!mounted) return;
      if (fresh == null) {
        ScaffoldMessenger.of(context).showSnackBar(
          const SnackBar(content: Text('No public profile found.')),
        );
        return;
      }
      if (!await _readyToEdit(context) || !mounted) return;
      await nostr.nostrSettings.updateImportedProfile(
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
    final pubkey = widget.info.pubkey;
    final profile = widget.info.cachedProfile;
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

enum _ClearChoice { backUp, clear }

class _AdvancedIdentitySection extends StatelessWidget {
  final VoidCallback onChanged;
  const _AdvancedIdentitySection({required this.onChanged});

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    final nostr = NostrContext.of(context);
    final pubkey = nostr.nostrSettings.identityInfo()?.pubkey;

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
          leading: const Icon(Icons.download),
          title: const Text('Import key'),
          subtitle: const Text('Restore a backup or use an existing Nostr key'),
          onTap: () async {
            if (await showImportIdentityDialog(context)) onChanged();
          },
        ),
        ListTile(
          contentPadding: EdgeInsets.zero,
          leading: const Icon(Icons.refresh),
          title: const Text('Generate new private identity'),
          subtitle: const Text('Replace with a fresh unlinkable key'),
          onTap: () async {
            if (await showGenerateIdentityDialog(context)) onChanged();
          },
        ),
        if (nostr.nostrSettings.hasIdentity())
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

  Future<void> _clearIdentity(BuildContext context) async {
    final canBackUp = _canBackUp(
      NostrContext.of(context).nostrSettings.identityStatus(),
    );
    final choice = await showDialog<_ClearChoice>(
      context: context,
      builder: (ctx) => AlertDialog(
        title: const Text('Clear stored identity?'),
        content: Text(
          [
            'This removes your coordination key and deletes cached group '
                'messages and member profiles from this device.',
            if (canBackUp)
              "Back up the key first. Without a backup, you can't sign again "
                  'for shared wallets that list this key.',
            'A fresh private identity is created the next time you join or '
                'create a shared wallet.',
          ].join(' '),
        ),
        actions: [
          TextButton(
            onPressed: () => Navigator.of(ctx).pop(),
            child: const Text('Cancel'),
          ),
          if (canBackUp)
            TextButton(
              onPressed: () => Navigator.of(ctx).pop(_ClearChoice.backUp),
              child: const Text('Back up key'),
            ),
          FilledButton(
            onPressed: () => Navigator.of(ctx).pop(_ClearChoice.clear),
            child: const Text('Clear'),
          ),
        ],
      ),
    );
    if (choice == _ClearChoice.backUp && context.mounted) {
      await showBackupKeyDialog(context);
      return;
    }
    if (choice != _ClearChoice.clear || !context.mounted) return;
    try {
      await NostrContext.of(context).clearIdentity();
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
