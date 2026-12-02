import 'dart:async';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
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

/// Imports a key in place of the current identity. Returns true once it's saved. A key backed
/// up from Frostsnap is restored privately, without asking relays for anything. A public Nostr
/// key can bring its public profile along.
Future<bool> showImportIdentityDialog(BuildContext context) async {
  final keyController = TextEditingController();
  final nameController = TextEditingController();
  var publicProfile = false;
  String? keyError;
  String? nameError;
  bool busy = false;

  final completed = await showDialog<bool>(
    context: context,
    barrierDismissible: false,
    builder: (dialogContext) => StatefulBuilder(
      builder: (dialogContext, setDialogState) {
        Future<void> submit() async {
          final nsec = keyController.text.trim();
          final name = nameController.text.trim();
          setDialogState(() {
            keyError = nsec.isEmpty
                ? 'Please enter an nsec'
                : (isValidNsec(nsec: nsec) ? null : 'Invalid nsec format');
            nameError = !publicProfile && name.isEmpty
                ? 'Please enter a display name'
                : null;
          });
          if (keyError != null || nameError != null) return;
          setDialogState(() => busy = true);
          try {
            final nostr = NostrContext.of(context);
            NostrProfile? cachedProfile;
            if (publicProfile) {
              final client = await nostr.nostrClient;
              cachedProfile = await client.fetchProfileForImport(nsec: nsec);
            }
            if (!context.mounted) return;
            final key = await nostr.identityKey(context);
            if (key == null) {
              setDialogState(() => busy = false);
              return;
            }
            if (publicProfile) {
              await nostr.nostrSettings.setImportedIdentity(
                key: key,
                nsec: nsec,
                cachedPublicProfile: cachedProfile,
              );
            } else {
              await nostr.nostrSettings.restoreGeneratedIdentity(
                key: key,
                nsec: nsec,
                name: name,
              );
            }
            if (!dialogContext.mounted) return;
            Navigator.of(dialogContext).pop(true);
          } catch (e) {
            setDialogState(() {
              busy = false;
              keyError = '$e';
            });
          }
        }

        return AlertDialog(
          title: const Text('Import key'),
          content: SingleChildScrollView(
            child: Column(
              mainAxisSize: MainAxisSize.min,
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                const Text(
                  'Paste a coordination key you backed up, or an existing '
                  'Nostr key.',
                ),
                const SizedBox(height: 12),
                TextField(
                  controller: keyController,
                  enabled: !busy,
                  decoration: InputDecoration(
                    labelText: 'Enter nsec',
                    hintText: 'nsec1...',
                    border: const OutlineInputBorder(),
                    errorText: keyError,
                  ),
                  autocorrect: false,
                  enableSuggestions: false,
                ),
                const SizedBox(height: 8),
                CheckboxListTile(
                  contentPadding: EdgeInsets.zero,
                  controlAffinity: ListTileControlAffinity.leading,
                  value: publicProfile,
                  onChanged: busy
                      ? null
                      : (value) =>
                            setDialogState(() => publicProfile = value == true),
                  title: const Text('Use my public Nostr profile'),
                  subtitle: const Text(
                    "Frostsnap asks your relays for this key's profile once. "
                    'Leave this off for a key you backed up from Frostsnap.',
                  ),
                ),
                if (!publicProfile) ...[
                  const SizedBox(height: 8),
                  TextField(
                    controller: nameController,
                    enabled: !busy,
                    decoration: InputDecoration(
                      labelText: 'Display name',
                      helperText:
                          'Shown only to co-signers inside your encrypted '
                          'groups',
                      border: const OutlineInputBorder(),
                      errorText: nameError,
                    ),
                    textInputAction: TextInputAction.done,
                    onSubmitted: busy ? null : (_) => submit(),
                  ),
                ],
              ],
            ),
          ),
          actions: [
            TextButton(
              onPressed: busy
                  ? null
                  : () => Navigator.of(dialogContext).pop(false),
              child: const Text('Cancel'),
            ),
            FilledButton(
              onPressed: busy ? null : submit,
              child: busy
                  ? const SizedBox(
                      width: 16,
                      height: 16,
                      child: CircularProgressIndicator(strokeWidth: 2),
                    )
                  : const Text('Import'),
            ),
          ],
        );
      },
    ),
  );

  if (completed == true && context.mounted) {
    ScaffoldMessenger.of(context).showSnackBar(
      SnackBar(
        content: Text(
          publicProfile
              ? 'Nostr identity imported'
              : 'Coordination key restored',
        ),
      ),
    );
  }
  return completed == true;
}

/// How long a copied key stays on the clipboard before the app clears it.
const keyClipboardLifetime = Duration(minutes: 1);

/// Shows the coordination key so the user can save it. A warning comes first, and the app asks
/// the keyring for the key only after the user confirms the warning.
Future<void> showBackupKeyDialog(BuildContext context) async {
  final confirmed = await showDialog<bool>(
    context: context,
    builder: (dialogContext) => AlertDialog(
      title: const Text('Back up coordination key'),
      content: const Text(
        'Anyone with this key can act as you in every shared wallet. Store '
        'the key somewhere private, such as a password manager. Import key '
        'restores the key on a new device.',
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.of(dialogContext).pop(false),
          child: const Text('Cancel'),
        ),
        FilledButton(
          onPressed: () => Navigator.of(dialogContext).pop(true),
          child: const Text('Show key'),
        ),
      ],
    ),
  );
  if (confirmed != true || !context.mounted) return;

  final nostr = NostrContext.of(context);
  final key = await nostr.identityKey(context);
  if (key == null || !context.mounted) return;
  final String nsec;
  try {
    nsec = await nostr.nostrSettings.backupNsec(key: key);
  } catch (e) {
    if (context.mounted) {
      ScaffoldMessenger.of(context).showSnackBar(
        SnackBar(content: Text("The key couldn't be unlocked. $e")),
      );
    }
    return;
  }
  if (!context.mounted) return;

  var copied = false;
  await showDialog<void>(
    context: context,
    builder: (dialogContext) => StatefulBuilder(
      builder: (dialogContext, setDialogState) => AlertDialog(
        title: const Text('Your coordination key'),
        content: Column(
          mainAxisSize: MainAxisSize.min,
          crossAxisAlignment: CrossAxisAlignment.start,
          children: [
            SelectableText(
              nsec,
              style: const TextStyle(fontFamily: 'monospace'),
            ),
            const SizedBox(height: 12),
            Text(
              copied
                  ? (defaultTargetPlatform == TargetPlatform.iOS
                        ? 'The key stays on the clipboard until you copy other '
                              'text.'
                        : 'The key stays on the clipboard for one minute.')
                  : 'Anyone with this key can act as you in every shared '
                        'wallet.',
            ),
          ],
        ),
        actions: [
          TextButton(
            onPressed: () async {
              await _copyKeyBriefly(nsec);
              setDialogState(() => copied = true);
            },
            child: Text(copied ? 'Copied' : 'Copy'),
          ),
          FilledButton(
            onPressed: () => Navigator.of(dialogContext).pop(),
            child: const Text('Done'),
          ),
        ],
      ),
    ),
  );
}

/// Copies the key and clears the clipboard after [keyClipboardLifetime] if it still holds the
/// key. iOS asks the user before an app reads the clipboard, so on iOS the copy stays until the
/// user copies other text.
Future<void> _copyKeyBriefly(String nsec) async {
  await copySecretToClipboard(nsec);
  if (defaultTargetPlatform == TargetPlatform.iOS) return;
  Timer(keyClipboardLifetime, () async {
    try {
      final current = await Clipboard.getData(Clipboard.kTextPlain);
      if (current?.text == nsec) {
        await Clipboard.setData(const ClipboardData(text: ''));
      }
    } catch (_) {
      // A clipboard the platform won't let the app read keeps its contents.
    }
  });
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
