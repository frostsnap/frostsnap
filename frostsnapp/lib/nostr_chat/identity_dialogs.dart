import 'package:flutter/material.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/src/rust/api/nostr.dart';

const lockedIdentityTitle = 'Coordination key locked';
const lockedIdentityBody =
    "The coordination key on this device can't be unlocked. Import your key "
    'or create a new identity.';
const _replacingLockedKeyWarning =
    "A new identity can't sign for shared wallets that list your old key.";

/// Explains why the system keyring can't hand over the coordination key. Returns true when the
/// user wants to try again.
Future<bool> showKeystoreUnavailableDialog(
  BuildContext context,
  NostrKeystoreUnavailable error,
) async {
  final retry = await showDialog<bool>(
    context: context,
    builder: (dialogContext) => AlertDialog(
      title: error.noSecretService
          ? const Text('Remote wallets need a system keyring')
          : null,
      content: Text(
        error.noSecretService
            ? 'Frostsnap keeps your coordination key in the system keyring. '
                  'Start a Secret Service keyring such as GNOME Keyring or '
                  'KWallet, then try again.'
            : "Frostsnap can't reach the system keyring, so your coordination "
                  'key stays locked.',
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.of(dialogContext).pop(false),
          child: const Text('Close'),
        ),
        FilledButton(
          onPressed: () => Navigator.of(dialogContext).pop(true),
          child: const Text('Try again'),
        ),
      ],
    ),
  );
  return retry == true;
}

enum _LockedChoice { importKey, createNew }

/// Offers to replace a stored identity that this device can't open. Nothing replaces it without
/// the user's choice. Returns true when the user imported a key or created a new identity.
Future<bool> showIdentityLockedDialog(BuildContext context) async {
  final choice = await showDialog<_LockedChoice>(
    context: context,
    builder: (dialogContext) => AlertDialog(
      title: const Text(lockedIdentityTitle),
      content: const Text(lockedIdentityBody),
      actions: [
        TextButton(
          onPressed: () => Navigator.of(dialogContext).pop(),
          child: const Text('Cancel'),
        ),
        TextButton(
          onPressed: () =>
              Navigator.of(dialogContext).pop(_LockedChoice.importKey),
          child: const Text('Import key'),
        ),
        FilledButton(
          onPressed: () =>
              Navigator.of(dialogContext).pop(_LockedChoice.createNew),
          child: const Text('Create new identity'),
        ),
      ],
    ),
  );
  if (!context.mounted) return false;
  return switch (choice) {
    _LockedChoice.importKey => showImportIdentityDialog(context),
    _LockedChoice.createNew => showGenerateIdentityDialog(
      context,
      replacingLockedKey: true,
    ),
    null => false,
  };
}

/// Imports an existing nsec in place of the current identity. Returns true once it's saved.
Future<bool> showImportIdentityDialog(BuildContext context) async {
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
                    if (!isValidNsec(nsec: nsec)) {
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
                      if (!context.mounted) return;
                      final key = await nostr.identityKey(context);
                      if (key == null) {
                        setDialogState(() => busy = false);
                        return;
                      }
                      await nostr.nostrSettings.setImportedIdentity(
                        key: key,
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
  }
  return completed == true;
}

/// Replaces the current identity with a fresh private one. Returns true once it's saved.
Future<bool> showGenerateIdentityDialog(
  BuildContext context, {
  bool replacingLockedKey = false,
}) async {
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
            if (replacingLockedKey) ...[
              const SizedBox(height: 12),
              const Text(_replacingLockedKeyWarning),
            ],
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
                      final key = await nostr.identityKey(context);
                      if (key == null) {
                        setDialogState(() => busy = false);
                        return;
                      }
                      await nostr.nostrSettings.generateNewIdentity(
                        key: key,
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
  }
  return completed == true;
}
