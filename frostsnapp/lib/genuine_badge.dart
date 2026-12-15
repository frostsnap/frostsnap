import 'package:collection/collection.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/certificate_details.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/theme.dart';

/// Whether a genuine certificate key was compiled into this build. Read once: it is
/// a compile-time constant on the Rust side, so calling across FFI on every badge
/// build would be a round-trip per device per frame. Assignable only so widget tests, which have
/// no coordinator, can choose it before its first read.
bool genuineCheckEnabled = coord.genuineCheckEnabled();

/// [device]'s genuine status, or `null` when this build cannot check: with no check attempted, any
/// status — even a neutral one — would imply we looked.
GenuineStatus? checkedGenuineStatus(ConnectedDevice device) =>
    genuineCheckEnabled ? device.genuine : null;

enum GenuineLook { genuine, updateToVerify, unverified }

/// The badge's colours come only from the status, never the case colour: tinting a "Genuine" pill
/// with it gave a red device a red badge (red being the universal error colour) and made a black
/// device's badge invisible against the dark theme.
extension GenuineStatusExt on GenuineStatus {
  GenuineLook get look => switch (this) {
    GenuineStatus_Genuine() => GenuineLook.genuine,
    GenuineStatus_Unverified(firmwareSupportsCheck: false) =>
      GenuineLook.updateToVerify,
    GenuineStatus_Unverified() => GenuineLook.unverified,
  };

  IconData get icon => look.icon;
  Color color(ColorScheme scheme) => look.color(scheme);
  String get label => look.label;
  (String, String) get explanation => look.explanation;
}

extension ConnectedDeviceGenuineLook on ConnectedDevice {
  /// How [genuine] looks on this device. Another maker's signer can't take the check whatever
  /// software it runs, so it is plainly unverified, never "update to verify".
  GenuineLook get genuineLook =>
      thirdParty != null ? GenuineLook.unverified : genuine.look;
}

extension GenuineLookExt on GenuineLook {
  IconData get icon => switch (this) {
    GenuineLook.genuine => Icons.verified_rounded,
    GenuineLook.updateToVerify => Icons.system_update_rounded,
    GenuineLook.unverified => Icons.gpp_maybe_rounded,
  };

  /// Neutral unless genuine: "unverified" is the ordinary state for dev units, third-party
  /// hardware and older firmware, and dressing it as a warning would train people to ignore the
  /// badge.
  Color color(ColorScheme scheme) => switch (this) {
    GenuineLook.genuine => scheme.primary,
    GenuineLook.updateToVerify => scheme.onSurfaceVariant,
    GenuineLook.unverified => scheme.onSurfaceVariant,
  };

  String get label => switch (this) {
    GenuineLook.genuine => 'Genuine',
    GenuineLook.updateToVerify => 'Update to verify',
    GenuineLook.unverified => 'Unverified',
  };

  (String, String) get explanation => switch (this) {
    GenuineLook.genuine => (
      'Genuine device',
      'The app checks that a device was made at the Frostsnap factory each '
          'time you connect it. This device passed that check.',
    ),
    GenuineLook.updateToVerify => (
      'Update to verify',
      'The app checks that a device was made at the Frostsnap factory each '
          'time you connect it, but this device runs firmware from before that '
          'check existed.\n\n'
          'Update its firmware and it will be checked the next time you connect '
          'it.',
    ),
    GenuineLook.unverified => (
      'Unverified device',
      'The app checks that a device was made at the Frostsnap factory each '
          'time you connect it. This device has not passed that check.\n\n'
          'That is expected for a development unit, third-party or open-source '
          'hardware, or a device with no factory certificate.\n\n'
          'Otherwise, treat it with caution.',
    ),
  };
}

/// Explains what a genuine status means. Kept in-app rather than linking out, in
/// keeping with the other explainers here. [look] overrides how [status] looks, as
/// [ConnectedDeviceGenuineLook.genuineLook] does for a third-party signer.
void showGenuineExplanation(
  BuildContext context,
  GenuineStatus status, {
  GenuineLook? look,
}) {
  final shown = look ?? status.look;
  final (title, body) = shown.explanation;
  showDialog<void>(
    context: context,
    builder: (context) {
      final theme = Theme.of(context);
      return BackdropFilter(
        filter: blurFilter,
        child: AlertDialog(
          constraints: dialogConstraints,
          icon: Icon(
            shown.icon,
            color: shown.color(theme.colorScheme),
            size: 28,
          ),
          title: Text(title),
          content: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Text(
                body,
                style: theme.textTheme.bodyMedium?.copyWith(
                  color: theme.colorScheme.onSurfaceVariant,
                ),
              ),
              // Only a genuine look shows a certificate, whatever the status says.
              if (status case GenuineStatus_Genuine(
                :final certificate,
              ) when shown == GenuineLook.genuine) ...[
                const SizedBox(height: 16),
                CertificateDetails(certificate: certificate),
              ],
            ],
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(context),
              child: const Text('Got it'),
            ),
          ],
        ),
      );
    },
  );
}

/// Compact status pill. Tapping it explains the status.
///
/// Renders nothing at all when this build has no genuine certificate key compiled
/// in: with no check attempted, any badge — even a neutral one — would imply we
/// looked.
class GenuineBadge extends StatelessWidget {
  GenuineBadge({super.key, required this.status, GenuineLook? look})
    : look = look ?? status.look;

  /// Tracks a device by id, repainting as its status resolves. Use this on screens
  /// that only hold a [DeviceId]: the status arrives asynchronously, so a one-shot
  /// read in `build` would freeze on whatever was true at first paint.
  static Widget forDeviceId(DeviceId id) => StreamBuilder<DeviceListUpdate>(
    stream: GlobalStreams.deviceListSubject,
    builder: (context, snapshot) {
      final device = snapshot.data?.state.devices.firstWhereOrNull(
        (device) => device.id == id,
      );
      if (device == null) return const SizedBox.shrink();
      return GenuineBadge(status: device.genuine, look: device.genuineLook);
    },
  );

  final GenuineStatus status;
  final GenuineLook look;

  @override
  Widget build(BuildContext context) {
    if (!genuineCheckEnabled) return const SizedBox.shrink();
    final scheme = Theme.of(context).colorScheme;
    final color = look.color(scheme);

    return InkWell(
      onTap: () => showGenuineExplanation(context, status, look: look),
      borderRadius: BorderRadius.circular(20),
      child: Container(
        padding: const EdgeInsets.symmetric(horizontal: 8, vertical: 3),
        decoration: BoxDecoration(
          color: color.withValues(alpha: 0.12),
          borderRadius: BorderRadius.circular(20),
          border: Border.all(color: color.withValues(alpha: 0.4)),
        ),
        child: Row(
          mainAxisSize: MainAxisSize.min,
          children: [
            Icon(look.icon, size: 14, color: color),
            const SizedBox(width: 4),
            Text(
              look.label,
              style: TextStyle(
                color: color,
                fontSize: 11,
                fontWeight: FontWeight.w500,
              ),
            ),
          ],
        ),
      ),
    );
  }
}
