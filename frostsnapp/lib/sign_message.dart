import 'dart:async';
import 'dart:typed_data';
import 'dart:io';
import 'package:flutter/material.dart';
import 'package:frostsnap/animated_check.dart';
import 'package:frostsnap/device_action.dart';
import 'package:frostsnap/device_selector.dart';
import 'package:frostsnap/id_ext.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/signing_driver.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/theme.dart';
import 'hex.dart';

class SignMessagePage extends StatelessWidget {
  final FrostKey frostKey;

  const SignMessagePage({super.key, required this.frostKey});

  @override
  Widget build(BuildContext context) {
    final scrollView = CustomScrollView(
      shrinkWrap: true,
      slivers: [
        TopBarSliver(
          title: Text('Sign message'),
          leading: IconButton(
            icon: Icon(Icons.arrow_back),
            onPressed: () => Navigator.pop(context),
          ),
          showClose: false,
        ),
        SliverToBoxAdapter(child: SignMessageForm(frostKey: frostKey)),
        SliverToBoxAdapter(child: SizedBox(height: 16)),
      ],
    );

    return SafeArea(child: scrollView);
  }
}

class SignMessageForm extends StatefulWidget {
  final FrostKey frostKey;

  const SignMessageForm({super.key, required this.frostKey});

  @override
  State<SignMessageForm> createState() => _SignMessageFormState();
}

class _SignMessageFormState extends State<SignMessageForm> {
  final _messageController = TextEditingController();
  late final accessStructure = widget.frostKey.accessStructures()[0];
  late final selection = coord.signerSelection(
    accessStructure: accessStructure,
  );
  // Starting is a round trip to Rust before the progress dialog covers the button, and a second
  // tap in that gap would open a second signing session.
  bool _starting = false;

  @override
  void dispose() {
    _messageController.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final threshold = selection.threshold();

    return Column(
      mainAxisSize: MainAxisSize.min,
      crossAxisAlignment: CrossAxisAlignment.stretch,
      spacing: 24,
      children: [
        Padding(
          padding: const EdgeInsets.symmetric(horizontal: 16),
          child: TextField(
            controller: _messageController,
            onChanged: (_) {
              setState(() {});
            },
            decoration: InputDecoration(labelText: 'Message to sign'),
          ),
        ),
        Padding(
          padding: const EdgeInsets.symmetric(horizontal: 16),
          child: Text(
            'Select $threshold device${threshold > 1 ? "s" : ""} to sign with:',
          ),
        ),
        DeviceSelectorList(selection: selection),
        Padding(
          padding: const EdgeInsets.symmetric(horizontal: 16),
          child: SignerSelectionBuilder(
            selection: selection,
            builder: (context) {
              final ready =
                  !_starting &&
                  selection.remaining() == 0 &&
                  _messageController.text.isNotEmpty;
              return FilledButton(
                onPressed: ready ? () => _submit(context) : null,
                child: Text('Submit'),
              );
            },
          ),
        ),
      ],
    );
  }

  Future<void> _submit(BuildContext context) async {
    // The button can be pressed again before the frame that disables it.
    if (_starting) return;
    setState(() => _starting = true);
    final message = _messageController.text;
    final accessStructureRef = accessStructure.accessStructureRef();
    final SigningSessionHandle handle;
    try {
      handle = await coord.startSigning(
        accessStructureRef: accessStructureRef,
        devices: selection.selected(),
        message: message,
      );
    } catch (e) {
      if (context.mounted) {
        showErrorSnackbar(
          context,
          'Signing failed: ${displayExceptionMessage(e)}',
        );
      }
      return;
    } finally {
      if (mounted) setState(() => _starting = false);
    }
    // A route on its way out after Back is still mounted until its exit animation ends.
    if (!context.mounted || !(ModalRoute.of(context)?.isActive ?? false)) {
      // Nobody will see this session, so it goes as a dismissal would.
      handle.cancel();
      try {
        await coord.cancelSignSession(ssid: handle.sessionId());
      } finally {
        handle.dispose();
      }
      return;
    }

    try {
      await signMessageWorkflowDialog(
        context,
        handle,
        accessStructureRef,
        message,
      );
    } finally {
      handle.dispose();
    }
    if (context.mounted) closeOwnRoute(context);
  }
}

Future<bool> signMessageWorkflowDialog(
  BuildContext context,
  SigningSessionHandle handle,
  AccessStructureRef accessStructureRef,
  String message,
) async {
  final signatures = await showSigningProgressDialog(
    context,
    handle,
    accessStructureRef,
    Text("signing ‘$message’"),
  );
  if (signatures != null && context.mounted) {
    await _showSignatureDialog(context, signatures[0]);
  }
  return signatures == null;
}

/// Cancels and discards the session if the user dismisses the dialog, and closes without
/// signatures if the session is aborted from elsewhere. The caller still owns `handle`.
Future<List<EncodedSignature>?> showSigningProgressDialog(
  BuildContext context,
  SigningSessionHandle handle,
  AccessStructureRef accessStructureRef,
  Widget description,
) async {
  final finished = Completer<List<EncodedSignature>?>();
  final driver = SigningDriver(
    context: context,
    handle: handle,
    accessStructureRef: accessStructureRef,
    action: 'sign this message',
    onState: (state) async {
      if (finished.isCompleted) return;
      final signatures = state.finishedSignatures;
      if (signatures != null) {
        finished.complete(signatures);
      } else if (state.aborted != null) {
        finished.complete(null);
      }
    },
  );

  try {
    final result = await showDeviceActionDialog(
      context: context,
      complete: finished.future,
      builder: (context) {
        return Column(
          children: [
            DialogHeader(
              child: Column(
                children: [
                  description,
                  SizedBox(height: 10),
                  Text("plug in each device"),
                ],
              ),
            ),
            DeviceSigningProgress(stream: handle.subState().watch()),
          ],
        );
      },
    );
    await driver.close();
    if (result == null) {
      // An abort from elsewhere, a global cancel, completed `finished` and leaves the session to
      // be resumed; only a dismissal discards it.
      final dismissed = !finished.isCompleted;
      handle.cancel();
      if (dismissed) await coord.cancelSignSession(ssid: handle.sessionId());
    }
    return result;
  } finally {
    await driver.close();
  }
}

Future<void> showSignatureDialog(
  BuildContext context,
  EncodedSignature signature,
) => _showSignatureDialog(context, signature);

Future<void> _showSignatureDialog(
  BuildContext context,
  EncodedSignature signature,
) {
  return showDialog(
    context: context,
    builder: (context) {
      return AlertDialog(
        title: Text("Signing success"),
        content: SizedBox(
          width: Platform.isAndroid ? double.maxFinite : 400.0,
          child: Align(
            alignment: Alignment.center,
            child: Column(
              children: [
                Text("Here's your signature!"),
                SizedBox(height: 20),
                SelectableText(
                  toHex(Uint8List.fromList(signature.field0.toList())),
                ),
              ],
            ),
          ),
        ),
      );
    },
  );
}

class DeviceSigningProgress extends StatelessWidget {
  final Stream<SigningState> stream;

  const DeviceSigningProgress({super.key, required this.stream});

  @override
  Widget build(BuildContext context) {
    return StreamBuilder(
      stream: GlobalStreams.deviceListSubject.map((update) => update.state),
      builder: (context, snapshot) {
        final theme = Theme.of(context);
        if (!snapshot.hasData) {
          return CircularProgressIndicator();
        }
        final devicesPluggedIn = snapshot.data!.devices
            .map((device) => device.id)
            .toSet();
        return StreamBuilder<SigningState>(
          stream: stream,
          builder: (context, snapshot) {
            if (!snapshot.hasData) {
              return CircularProgressIndicator();
            }
            final state = snapshot.data!;
            final gotShares = state.gotShares.toSet();
            final asRef = coord
                .activeSigningSession(sessionId: state.sessionId)
                ?.accessStructureRef();
            final accessStruct = asRef == null
                ? null
                : coord.getAccessStructure(asRef: asRef);
            final neededFrom = state.neededFrom.sortByKeyShareIndex(
              accessStruct,
              (id) => id,
            );
            return ListView.builder(
              physics: NeverScrollableScrollPhysics(),
              shrinkWrap: true,
              itemCount: neededFrom.length,
              itemBuilder: (context, index) {
                final Widget icon;
                final id = neededFrom[index];
                final name = coord.getDeviceName(id: id);
                if (gotShares.contains(id)) {
                  icon = AnimatedCheckCircle();
                } else if (devicesPluggedIn.contains(id)) {
                  icon = Icon(
                    Icons.touch_app,
                    color: theme.colorScheme.secondary,
                    size: iconSize,
                  );
                } else {
                  icon = Icon(
                    Icons.circle_outlined,
                    color: theme.colorScheme.onSurface,
                    size: iconSize,
                  );
                }
                return ListTile(
                  title: Text(name ?? "<unknown>"),
                  trailing: SizedBox(height: iconSize, child: icon),
                );
              },
            );
          },
        );
      },
    );
  }
}
