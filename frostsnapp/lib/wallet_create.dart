import 'dart:async';
import 'dart:io';

import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/device_action_fullscreen_dialog.dart';
import 'package:frostsnap/hex.dart';
import 'package:frostsnap/secure_key_provider.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/threshold_selector.dart';
import 'package:frostsnap/network_advanced_options.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/bitcoin_network_ext.dart';
import 'package:frostsnap/bullet_list.dart';
import 'package:frostsnap/copy_feedback.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/src/rust/api/keygen.dart';
import 'package:frostsnap/src/rust/api/name.dart';
import 'package:frostsnap/src/rust/api/nonce_replenish.dart';
import 'package:frostsnap/nonce_replenish.dart';
import 'package:frostsnap/stream_ext.dart';
import 'package:frostsnap/theme.dart';
import 'package:rxdart/rxdart.dart';
import 'global.dart';
import 'fullscreen_dialog_scaffold.dart';
import 'device_setup_step.dart';

/// Smallest strict majority of `totalDevices` — the recommended / default
/// signing threshold for a new wallet.
int recommendedThresholdFor(int totalDevices) => (totalDevices ~/ 2) + 1;

class WalletCreateException implements Exception {
  final String message;
  WalletCreateException(this.message);

  @override
  String toString() => 'WalletCreateException: $message';
}

class WalletCreateForm {
  BitcoinNetwork network = BitcoinNetwork.bitcoin;
  String? name;

  int? threshold;

  void ensureValidThreshold(int totalCount) {
    if (totalCount > 0 &&
        (threshold == null || threshold! < 1 || threshold! > totalCount)) {
      threshold = recommendedThresholdFor(totalCount);
    }
  }
}

final _host = Platform.isAndroid || Platform.isIOS ? 'phone' : 'computer';

/// A keygen that has started, with the devices it started on and the name
/// each was sent. Finalizing commits those same names.
typedef KeygenStart = ({
  List<DeviceNameCommit> devices,
  Stream<KeyGenState> states,
});

class WalletCreateController extends ChangeNotifier {
  WalletCreateStep _step = WalletCreateStep.values.first;
  final WalletCreateForm _form = WalletCreateForm();
  final _nameController = TextEditingController();
  String? _nameError;
  final DeviceSetupController _deviceSetup = DeviceSetupController();

  /// Bumped on every step change, when the page starts closing and on dispose,
  /// so a keygen start can tell the user has left the threshold step since it
  /// began.
  int _stepEntry = 0;

  /// Settles once every protocol cancel this page started has finished,
  /// whether it failed or not. [startKeygen] waits for them, or one could land
  /// after keygen starts, cancel the keygen and drop the names it sent.
  Future<void> _cancels = Future.value();

  bool _hasAutoAdvanced = false;
  ValueStream<NonceReplenishState>? _nonceStream;

  KeyGenState? _keygenState;
  FullscreenActionDialogController? _keygenController;
  AccessStructureRef? _asRef;

  WalletCreateController() {
    {
      bool firstRun = true;
      _nameController.addListener(() {
        final name = _nameController.text;
        if (!firstRun) {
          if (name.isEmpty) {
            nameError = 'Wallet name required';
            return;
          }
          if (name.length > keyNameMaxLength()) {
            nameError =
                'Wallet name cannot be over ${keyNameMaxLength()} chars';
            return;
          }
        } else if (name.isNotEmpty) {
          firstRun = false;
          notifyListeners();
        }
        nameError = null;
      });
    }
    _deviceSetup.addListener(notifyListeners);
  }

  FullscreenActionDialogController _buildKeygenController(
    BuildContext context,
    List<DeviceId> devices,
  ) {
    return FullscreenActionDialogController(
      context: context,
      devices: devices,
      title: 'Security Check',
      body: (context) => ListenableBuilder(
        listenable: this,
        builder: (context, _) {
          final theme = Theme.of(context);
          final state = _keygenState;
          if (state == null) return const SizedBox();

          final sessionHash = state.sessionHash;
          final n = state.devices.length;
          final tOfN = '${state.threshold}-of-$n';
          return Column(
            crossAxisAlignment: CrossAxisAlignment.center,
            spacing: 12,
            children: [
              Text(
                n == 1
                    ? 'Check the device shows $tOfN and this code'
                    : 'Check all $n devices show $tOfN and this same code',
                textAlign: TextAlign.center,
              ),
              Card.filled(
                child: Padding(
                  padding: const EdgeInsets.all(16),
                  child: AnimatedCrossFade(
                    firstChild: Padding(
                      padding: const EdgeInsets.all(8),
                      child: Column(
                        mainAxisSize: MainAxisSize.min,
                        spacing: 12,
                        children: [
                          CircularProgressIndicator(),
                          Text(
                            'This can take a few seconds...',
                            style: theme.textTheme.bodySmall?.copyWith(
                              color: theme.colorScheme.onSurfaceVariant,
                            ),
                          ),
                        ],
                      ),
                    ),
                    secondChild: Column(
                      mainAxisSize: MainAxisSize.min,
                      children: [
                        Text(tOfN, style: theme.textTheme.labelLarge),
                        Text(
                          keygenChecksum,
                          style: theme.textTheme.headlineLarge?.copyWith(
                            fontFamily: monospaceTextStyle.fontFamily,
                          ),
                        ),
                      ],
                    ),
                    crossFadeState: sessionHash == null
                        ? CrossFadeState.showFirst
                        : CrossFadeState.showSecond,
                    duration: Durations.medium1,
                  ),
                ),
              ),
              Text.rich(
                TextSpan(
                  text:
                      'This check guarantees that every device (including '
                      'this $_host) has contributed randomness and agrees on '
                      'the same wallet. ',
                  children: [
                    WidgetSpan(
                      alignment: PlaceholderAlignment.baseline,
                      baseline: TextBaseline.alphabetic,
                      child: InkWell(
                        onTap: () => _showSecurityCheckInfo(context),
                        child: Text(
                          'Learn more',
                          style: theme.textTheme.bodySmall?.copyWith(
                            color: theme.colorScheme.primary,
                            decoration: TextDecoration.underline,
                          ),
                        ),
                      ),
                    ),
                  ],
                ),
                textAlign: TextAlign.center,
                style: theme.textTheme.bodySmall?.copyWith(
                  color: theme.colorScheme.onSurfaceVariant,
                ),
              ),
            ],
          );
        },
      ),
      actionButtons: [
        OutlinedButton(onPressed: _onCancel, child: Text('Cancel')),
        ListenableBuilder(
          listenable: this,
          builder: (context, _) {
            final theme = Theme.of(context);
            final state = _keygenState;
            if (state == null) return const SizedBox();
            return Row(
              mainAxisSize: MainAxisSize.min,
              spacing: 12,
              children: [
                Text(
                  'Confirm on device',
                  style: theme.textTheme.labelMedium?.copyWith(
                    color: theme.colorScheme.onSurfaceVariant,
                  ),
                ),
                LargeCircularProgressIndicator(
                  size: 36,
                  progress: state.sessionAcks.length,
                  total: state.devices.length,
                ),
              ],
            );
          },
        ),
      ],
    );
  }

  @override
  void dispose() {
    _stepEntry++;
    _nameController.dispose();
    _deviceSetup.removeListener(notifyListeners);
    _deviceSetup.dispose();
    // Null the field first so the page's `_beginThresholdKeygen` finally (if
    // it's racing) doesn't double-dispose via its `identical` check.
    final keygenController = _keygenController;
    _keygenController = null;
    keygenController?.dispose();
    super.dispose();
  }

  @override
  void notifyListeners() {
    if (hasListeners) super.notifyListeners();
  }

  void _onCancel() async {
    await _cancelProtocol();
  }

  Future<void> _cancelProtocol() {
    final cancel = coord.cancelProtocol();
    _cancels = Future.wait([_cancels, cancel.catchError((_) {})]);
    return cancel;
  }

  /// Shows an in-app explainer for the security check. Deliberately an
  /// in-app dialog rather than an external link (url_launcher): this screen is
  /// shown while the user is actively comparing a code across devices, and
  /// navigating away mid-comparison is a bad UX and a security risk.
  void _showSecurityCheckInfo(BuildContext context) {
    showDialog<void>(
      context: context,
      builder: (dialogContext) {
        final theme = Theme.of(dialogContext);
        return BackdropFilter(
          filter: blurFilter,
          child: AlertDialog(
            constraints: dialogConstraints,
            scrollable: true,
            title: const Text('Security check'),
            content: DefaultTextStyle(
              style: theme.textTheme.bodyMedium!.copyWith(
                color: theme.colorScheme.onSurfaceVariant,
              ),
              child: Column(
                mainAxisSize: MainAxisSize.min,
                crossAxisAlignment: CrossAxisAlignment.start,
                spacing: 12,
                children: [
                  Text(
                    'Every device, and this $_host, contributes its own '
                    "randomness to the wallet's key, so it stays "
                    'unpredictable as long as any one of them is honest.',
                  ),
                  Text(
                    'The code is a fingerprint of the whole key generation '
                    'transcript: which devices participated and what messages '
                    'were sent. Each device calculates the code itself and '
                    'mixes in a secret of its own, so nobody can predict it.',
                  ),
                  Text(
                    "Before you confirm, check on each device's screen that:",
                  ),
                  BulletList([
                    Text('The threshold and device count are what you expect'),
                    Text('Every device you plugged in is showing the code'),
                    Text('The code is the same on all of them'),
                  ]),
                  Text.rich(
                    TextSpan(
                      text:
                          'These checks would catch any app that attempts to '
                          'trick your devices into setting up different '
                          'wallets, or that secretly adds a device of its '
                          "own. If anything doesn't match, cancel and "
                          'contact ',
                      children: [
                        WidgetSpan(
                          alignment: PlaceholderAlignment.baseline,
                          baseline: TextBaseline.alphabetic,
                          child: CopyTapTarget(
                            data: 'support@frostsnap.com',
                            builder: (context, onCopy, _) => InkWell(
                              onTap: onCopy,
                              child: Text(
                                'support@frostsnap.com',
                                style: TextStyle(
                                  color: theme.colorScheme.primary,
                                  decoration: TextDecoration.underline,
                                ),
                              ),
                            ),
                          ),
                        ),
                        const TextSpan(text: '.'),
                      ],
                    ),
                  ),
                ],
              ),
            ),
            actions: [
              TextButton(
                onPressed: () => Navigator.of(dialogContext).pop(),
                child: const Text('Ok'),
              ),
            ],
          ),
        );
      },
    );
  }

  /// Keygen ended without a wallet: the user said the devices showed another
  /// code, or finalizing failed. The devices still hold the keygen, and so does
  /// the coordinator, where a later unplug would abort it and cancel every
  /// device. So cancel it on its own devices, and show them their names again,
  /// as [resetKeygenState] does after an abort, since the Cancel drops the name
  /// each one was previewing. Other devices hear nothing. A keygen that did
  /// finalize, where only the bookkeeping after it failed, has nothing to
  /// cancel, and its devices keep the names they saved.
  ///
  /// The cancel runs on the worker pool, so it joins the page's other cancels,
  /// which keygen and Add devices wait for. The names go out only while the
  /// user is still on the threshold step. Add devices shows them itself, and a
  /// preview that lands after the page closed would replace whatever the
  /// device shows next.
  Future<void> abandonKeygen(KeyGenState keygen) async {
    final entry = _stepEntry;
    final cancel = coord.cancelKeygen(keygenId: keygen.keygenId);
    _cancels = Future.wait([_cancels, cancel.catchError((_) => false)]);
    final cancelled = await cancel;
    await _keygenController?.clearAllActionsNeeded();
    _keygenState = null;
    if (cancelled && entry == _stepEntry) {
      for (final id in keygen.devices) {
        if (_deviceSetup.names[id] case final name?) {
          coord.updateNamePreview(id: id, name: name);
        }
      }
    }
    notifyListeners();
  }

  Future<void> resetKeygenState() async {
    await _keygenController?.clearAllActionsNeeded();
    _keygenState = null;
    final names = _deviceSetup.names;
    for (final device in _deviceSetup.devices) {
      final id = device.id;
      final name = names[id];
      name != null
          ? coord.updateNamePreview(id: id, name: name)
          : coord.sendCancel(id: id);
    }
    notifyListeners();
  }

  /// Starts keygen on the wallet's participants, with the name each one was
  /// given.
  ///
  /// A device saves its pending name when keygen finalizes and panics if it
  /// has none, but any `Cancel` or reconnect on the way drops that name: going
  /// back from "Preparing devices", an aborted nonce or firmware-upgrade
  /// protocol, a cancelled keygen, an unplug. [deviceSetup] still holds every
  /// name, and keygen sends each device its name right before the request to
  /// start, so that covers all of those at once. A device without a name would
  /// panic the same way, so that stops keygen here instead.
  ///
  /// The threshold, wallet name and network are the ones from when this was
  /// called. The participants and names are read once nothing more is awaited,
  /// right where they're checked. Returns null when the user left the
  /// threshold step or closed the page before keygen could start.
  Future<KeygenStart?> startKeygen() async {
    final entry = _stepEntry;
    final threshold = _form.threshold!;
    final keyName = _form.name!;
    final network = _form.network;
    await _cancelsLanded();
    if (entry != _stepEntry) return null;
    if (!_deviceSetup.participantsNamed) {
      throw WalletCreateException('every device needs a name before keygen');
    }
    final names = _deviceSetup.names;
    final devices = [
      for (final id in _deviceSetup.participants)
        DeviceNameCommit(id: id, name: names[id]!),
    ];
    return (
      devices: devices,
      states: coord.generateNewKey(
        threshold: threshold,
        devices: devices,
        keyName: keyName,
        network: network,
      ),
    );
  }

  /// Waits for every protocol cancel this page started, including one started
  /// while it waits.
  Future<void> _cancelsLanded() async {
    Future<void> cancels;
    do {
      cancels = _cancels;
      await cancels;
    } while (!identical(cancels, _cancels));
  }

  /// The page is closing. It's disposed only once its exit animation ends, so
  /// this stops a keygen start still waiting before then.
  void close() => _stepEntry++;

  void _setStep(WalletCreateStep step) {
    _step = step;
    _stepEntry++;
    // Past Add devices keygen sends the names itself, and a preview that
    // reached a device after keygen started would replace its keygen screen.
    final onDevices = step == WalletCreateStep.devices;
    _deviceSetup.editing = onDevices;
    if (onDevices) _previewNamesAgain(_stepEntry);
  }

  /// A device can lose its name on the way back to Add devices, to a cancel or
  /// to a reconnect while previews were off. Once the page's cancels have
  /// landed, every connected device is shown its name again.
  Future<void> _previewNamesAgain(int entry) async {
    await _cancelsLanded();
    if (entry == _stepEntry) _deviceSetup.previewNamesAgain();
  }

  WalletCreateForm get form => _form;
  DeviceSetupController get deviceSetup => _deviceSetup;
  WalletCreateStep get step => _step;
  KeyGenState? get keygenState => _keygenState;
  bool get keygenComplete => _keygenState?.allAcks ?? false;

  String get keygenChecksum => toSpacedHex(
    Uint8List.fromList(
      keygenState?.sessionHash?.field0.sublist(0, 4) ?? [0, 0, 0, 0],
    ),
  );

  TextEditingController get nameController => _nameController;
  String? get nameError => _nameError;
  set nameError(String? errorStr) {
    if (errorStr == _nameError) return;
    _nameError = errorStr;
    notifyListeners();
  }

  bool get allWalletDevicesConnected =>
      _deviceSetup.connectedIds.containsAll(_deviceSetup.participants);

  bool get canGoNext => switch (_step) {
    WalletCreateStep.name =>
      _nameError == null && _nameController.value.text.isNotEmpty,
    WalletCreateStep.devices => _deviceSetup.ready,
    WalletCreateStep.nonceReplenish => false, // Auto-advances, no manual next
    WalletCreateStep.threshold =>
      allWalletDevicesConnected &&
          _deviceSetup.participantsNamed &&
          _form.threshold != null &&
          _form.threshold! > 0 &&
          _form.threshold! <= _deviceSetup.participants.length,
  };
  bool get canGoBack => _step.index != 0;

  bool setNetwork(BitcoinNetwork network) {
    if (_asRef != null) return false;
    _form.network = network;
    notifyListeners();
    return true;
  }

  bool _isAnimationForward = true;
  bool get isAnimationForward => _isAnimationForward;

  /// Does additional checks (maybe) and tries to populate the _form.
  Future<bool> _handleNext(BuildContext context) async {
    _isAnimationForward = true;
    // Skip canGoNext check for nonceReplenish since it auto-advances
    if (_step != WalletCreateStep.nonceReplenish && !canGoNext) return false;
    switch (_step) {
      case WalletCreateStep.name:
        _form.name = _nameController.text.trim();
        return true;
      case WalletCreateStep.devices:
        final devices = _deviceSetup.confirm().toList();
        final nonceRequest = await coord.createNonceRequest(devices: devices);
        if (nonceRequest.someNoncesRequested()) {
          _nonceStream = coord
              .replenishNonces(nonceRequest: nonceRequest, devices: devices)
              .toBehaviorSubject();
          _hasAutoAdvanced = false;
        }
        return true;
      case WalletCreateStep.nonceReplenish:
        return true;
      case WalletCreateStep.threshold:
        // Keygen is driven by `_WalletCreatePageState._beginThresholdKeygen`
        // directly from the Next button, not through `next()`. Assert so
        // we trip in debug if someone wires it back up, then no-op.
        assert(false, 'threshold keygen is driven by the page, not next()');
        return false;
    }
  }

  void next(BuildContext context) async {
    if (_step == WalletCreateStep.devices &&
        _deviceSetup.connectedDeviceCount == 1 &&
        canGoNext) {
      final confirmed = await showDialog<bool>(
        context: context,
        builder: (context) => AlertDialog(
          title: const Text('Only one device'),
          content: const Text(
            'Make sure you\'ve connected all the devices you want to include '
            'in this wallet.',
          ),
          actions: [
            TextButton(
              onPressed: () => Navigator.pop(context, false),
              child: const Text('Go back'),
            ),
            FilledButton(
              onPressed: () => Navigator.pop(context, true),
              child: const Text('Continue anyway'),
            ),
          ],
        ),
      );
      if (confirmed != true || !context.mounted) return;
    }

    if (!await _handleNext(context)) {
      return;
    }
    if (!context.mounted) {
      return;
    }

    WalletCreateStep? nextStep;
    if (_step == WalletCreateStep.devices) {
      if (_nonceStream == null) {
        nextStep = WalletCreateStep.threshold;
      } else {
        nextStep = WalletCreateStep.nonceReplenish;
      }
    } else if (_step == WalletCreateStep.nonceReplenish) {
      nextStep = WalletCreateStep.threshold;
    } else {
      nextStep = WalletCreateStep.values.elementAtOrNull(_step.index + 1);
    }

    if (nextStep != null) {
      if (nextStep == WalletCreateStep.threshold) {
        // Validate before rendering: returning to device selection can reduce
        // the device count below the previously chosen threshold.
        _form.ensureValidThreshold(_deviceSetup.participants.length);
      }
      _setStep(nextStep);
      notifyListeners();
    }
  }

  bool _handleBack(BuildContext context) {
    _isAnimationForward = false;
    switch (_step) {
      case _:
        return true;
    }
  }

  void back(context) {
    if (!_handleBack(context)) return;

    WalletCreateStep? prevStep;
    if (_step == WalletCreateStep.threshold ||
        _step == WalletCreateStep.nonceReplenish) {
      // Skip nonce step on the way back since nonce generation is automatic
      // and shouldn't be re-shown. Clear the stream so it can be re-generated.
      prevStep = WalletCreateStep.devices;
      if (_step == WalletCreateStep.nonceReplenish && _nonceStream != null) {
        _cancelProtocol();
      }
      _nonceStream = null;
      _hasAutoAdvanced = false;
    } else {
      final prevIndex = _step.index - 1;
      prevStep = WalletCreateStep.values.elementAtOrNull(prevIndex);
    }

    if (prevStep != null) {
      _setStep(prevStep);
      notifyListeners();
    }
  }

  String? get backText => switch (_step) {
    WalletCreateStep.name => 'Close',
    _ => null,
  };

  String? get nextText => switch (_step) {
    WalletCreateStep.name => null,
    WalletCreateStep.devices => switch (_deviceSetup.connectedDeviceCount) {
      1 => 'Continue with 1 device',
      final n => 'Continue with $n devices',
    },
    WalletCreateStep.nonceReplenish => null,
    WalletCreateStep.threshold => 'Generate keys',
  };

  String get title => switch (_step) {
    WalletCreateStep.name => 'Name wallet',
    WalletCreateStep.devices => 'Add devices',
    WalletCreateStep.nonceReplenish => "Preparing devices",
    WalletCreateStep.threshold => 'Choose threshold',
  };

  String get subtitle => switch (_step) {
    WalletCreateStep.name => 'Choose a name for this wallet',
    WalletCreateStep.devices =>
      'Connect all devices you want to hold a key in "${form.name ?? ''}".\nGive each a name you will recognise later.',
    WalletCreateStep.nonceReplenish => '',
    WalletCreateStep.threshold => '',
  };
}

enum WalletCreateStep { name, devices, nonceReplenish, threshold }

/// Shows a fullscreen dialog instructing the user to unplug all currently
/// connected devices. Returns when every device that was connected at call
/// time has been disconnected. No-op if nothing is connected.
Future<void> showUnplugDevicesDialog(BuildContext context) async {
  final deviceListUpdate = await GlobalStreams.deviceListSubject.first;
  final connectedDevices = deviceListUpdate.state.devices;
  if (connectedDevices.isEmpty) return;

  final controller = FullscreenActionDialogController<void>(
    context: context,
    devices: connectedDevices.map((d) => d.id).toList(),
    title: 'Wallet created!',
    body: (context) =>
        Text('Unplug devices to continue', textAlign: TextAlign.center),
    actionButtons: [
      DeviceActionHint(label: 'Unplug devices', icon: Icons.usb_off),
    ],
    onDismissed: () {},
  );
  try {
    await controller.awaitDismissed();
  } finally {
    controller.dispose();
  }
}

class WalletCreatePage extends StatefulWidget {
  const WalletCreatePage({super.key, this.controller});

  /// Drives the page, which then owns it and disposes it. Tests pass one in.
  final WalletCreateController? controller;

  @override
  State<WalletCreatePage> createState() => _WalletCreatePageState();
}

class _WalletCreatePageState extends State<WalletCreatePage> {
  late WalletCreateController _controller;
  bool _keygenInFlight = false;

  @override
  void initState() {
    super.initState();
    _controller = widget.controller ?? WalletCreateController();
    _controller.addListener(() => mounted ? setState(() {}) : null);
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  Widget buildWalletNameBody(BuildContext context) {
    return SliverToBoxAdapter(
      child: TextField(
        autofocus: true,
        controller: _controller.nameController,
        decoration: InputDecoration(
          border: OutlineInputBorder(),
          errorText: _controller.nameError,
        ),
        maxLength: keyNameMaxLength(),
        inputFormatters: [nameInputFormatter],
        textCapitalization: TextCapitalization.words,
        onSubmitted: (_) {
          _controller.next(context);
        },
      ),
    );
  }

  Widget buildDevicesBody(BuildContext context) =>
      DeviceSetupView(controller: _controller.deviceSetup);

  Widget buildThresholdBody(BuildContext context) {
    final form = _controller.form;
    final totalCount = _controller.deviceSetup.participants.length;
    assert(totalCount > 0);
    // `form.threshold` is seeded by `WalletCreateController.next()` when it
    // transitions into the threshold step; just read it here.
    return SliverList.list(
      children: [
        ThresholdSelector(
          threshold: form.threshold!,
          totalDevices: totalCount,
          recommendedThreshold: recommendedThresholdFor(totalCount),
          onChanged: (value) => setState(() => form.threshold = value),
        ),
        if (!_controller.allWalletDevicesConnected)
          buildDisconnectedWarningCard(context),
      ],
    );
  }

  /// Runs the full keygen flow: starts the Rust keygen stream, pumps each
  /// state into the controller (for reactive rebuilds of the dialog body
  /// and footer), shows the Final-check alert when all devices have ack'd,
  /// and on a matching code finalizes the keygen and pops the page with
  /// the resulting AccessStructureRef.
  ///
  /// This lives on the page (not `WalletCreateController.next()`) because
  /// the keygen step is driven directly by the "Generate keys" button —
  /// advancing past the threshold step IS running keygen. `next()` has no
  /// threshold case; the button skips `next()` and calls this instead.
  Future<void> _beginThresholdKeygen(BuildContext context) async {
    if (_keygenInFlight) return;

    final form = _controller.form;

    // Warn loudly before creating a 1-of-N wallet: a single threshold means
    // any one device or backup is enough to spend everything.
    final totalDevices = _controller.deviceSetup.participants.length;
    if (form.threshold == 1 && totalDevices > 1) {
      final proceed =
          await showDialog<bool>(
            context: context,
            builder: (context) {
              final theme = Theme.of(context);
              return BackdropFilter(
                filter: blurFilter,
                child: AlertDialog(
                  icon: Icon(
                    Icons.warning_rounded,
                    color: theme.colorScheme.error,
                  ),
                  title: Text('Create a 1-of-$totalDevices wallet?'),
                  content: Card.filled(
                    margin: EdgeInsets.zero,
                    color: theme.colorScheme.errorContainer,
                    child: Padding(
                      padding: const EdgeInsets.symmetric(
                        horizontal: 16,
                        vertical: 12,
                      ),
                      child: Text(
                        'With a 1-of-$totalDevices wallet, if anyone finds '
                        'any single one of your devices or backups, they '
                        'can spend all the bitcoin protected by this wallet.',
                        style: TextStyle(
                          color: theme.colorScheme.onErrorContainer,
                        ),
                      ),
                    ),
                  ),
                  actionsAlignment: MainAxisAlignment.spaceBetween,
                  actions: [
                    TextButton(
                      onPressed: () => Navigator.pop(context, true),
                      child: const Text('Continue'),
                    ),
                    FilledButton(
                      onPressed: () => Navigator.pop(context, false),
                      child: const Text('Reconsider'),
                    ),
                  ],
                ),
              );
            },
          ) ??
          false;
      if (proceed != true || !context.mounted) return;
    }

    setState(() => _keygenInFlight = true);
    try {
      // Dismiss any leftover keygen dialog from a previous attempt before
      // spinning up a new one. Awaits the dismissal animation so the new
      // dialog doesn't stack on top of the old one. Done before keygen starts
      // so a page closed meanwhile never starts one.
      final previous = _controller._keygenController;
      _controller._keygenController = null;
      await previous?.clearAllActionsNeeded();
      previous?.dispose();
      if (!context.mounted) return;

      final KeygenStart? started;
      try {
        started = await _controller.startKeygen();
      } catch (e) {
        if (context.mounted) {
          showErrorSnackbar(context, 'Failed to start keygen: $e');
        }
        return;
      }
      // Null once the user left the step or closed the page. Otherwise keygen
      // started with nothing awaited after that check, so the page is still
      // open here.
      if (started == null) return;
      final keygen = started;
      final participants = [for (final device in keygen.devices) device.id];
      final stream = keygen.states.toBehaviorSubject();

      final keygenController = _controller._buildKeygenController(
        context,
        participants,
      );
      _controller._keygenController = keygenController;

      try {
        await for (final state in stream) {
          _controller._keygenState = state;
          _controller.notifyListeners();

          for (final id in state.sessionAcks) {
            await keygenController.removeActionNeeded(id);
          }

          if (state.aborted != null) {
            await _controller.resetKeygenState();
            return;
          }

          if (!state.allAcks) continue;

          // The "Final check" dialog owns the finalize itself: tapping Yes
          // shows an in-button spinner while it saves to devices, then pops
          // the resulting AccessStructureRef (null if the user tapped No or
          // the save failed).
          final asRef = await showDialog<AccessStructureRef>(
            context: context,
            barrierDismissible: false,
            builder: (dialogContext) {
              final theme = Theme.of(dialogContext);
              var saving = false;
              return StatefulBuilder(
                builder: (_, setDialogState) {
                  Future<void> finalize() async {
                    if (saving) return;
                    setDialogState(() => saving = true);
                    try {
                      final encryptionKey =
                          await SecureKeyProvider.getEncryptionKey();
                      final asRef = await coord.finalizeKeygen(
                        keygenId: state.keygenId,
                        encryptionKey: encryptionKey,
                        // The names keygen sent, which the devices save.
                        deviceNames: keygen.devices,
                      );
                      await Future<void>.delayed(const Duration(seconds: 1));
                      if (dialogContext.mounted) {
                        Navigator.pop(dialogContext, asRef);
                      }
                    } catch (e) {
                      if (dialogContext.mounted) {
                        Navigator.pop(dialogContext, null);
                      }
                      if (context.mounted) {
                        showErrorSnackbar(
                          context,
                          'The wallet may not be saved. Check the wallet list '
                          'before you try again. ${displayExceptionMessage(e)}',
                        );
                      }
                    }
                  }

                  return PopScope(
                    canPop: !saving,
                    child: BackdropFilter(
                      filter: blurFilter,
                      child: AlertDialog(
                        title: Text('Final check'),
                        content: Stack(
                          children: [
                            Column(
                              mainAxisSize: MainAxisSize.min,
                              crossAxisAlignment: CrossAxisAlignment.stretch,
                              spacing: 16,
                              children: [
                                Text('Do all devices show this code?'),
                                Card.filled(
                                  child: Center(
                                    child: Padding(
                                      padding: EdgeInsets.symmetric(
                                        vertical: 12,
                                        horizontal: 16,
                                      ),
                                      child: Column(
                                        mainAxisSize: MainAxisSize.min,
                                        children: [
                                          Text(
                                            '${state.threshold}-of-${state.devices.length}',
                                            style: theme.textTheme.labelLarge,
                                          ),
                                          Text(
                                            _controller.keygenChecksum,
                                            style: theme.textTheme.headlineLarge
                                                ?.copyWith(
                                                  fontFamily: monospaceTextStyle
                                                      .fontFamily,
                                                ),
                                          ),
                                        ],
                                      ),
                                    ),
                                  ),
                                ),
                              ],
                            ),
                            // Announce the saving state to screen readers while
                            // the inline spinner runs. A zero-size Positioned.fill
                            // overlay so it never adds height to the dialog.
                            if (saving)
                              Positioned.fill(
                                child: Semantics(
                                  container: true,
                                  liveRegion: true,
                                  label: 'Saving wallet to devices',
                                  child: const SizedBox.shrink(),
                                ),
                              ),
                          ],
                        ),
                        actionsAlignment: MainAxisAlignment.spaceBetween,
                        actions: [
                          TextButton(
                            onPressed: saving
                                ? null
                                : () => Navigator.pop(dialogContext, null),
                            child: Text('No'),
                          ),
                          TextButton(
                            onPressed: saving ? null : finalize,
                            // The always-present (transparent) 'Yes' label is the
                            // ONLY child that sizes the button; the spinner is a
                            // Positioned.fill overlay, so it can never change the
                            // button's width or height — no jump on press.
                            child: Stack(
                              alignment: Alignment.center,
                              children: [
                                Opacity(
                                  opacity: saving ? 0 : 1,
                                  child: const Text('Yes'),
                                ),
                                if (saving)
                                  const Positioned.fill(
                                    child: Center(
                                      child: SizedBox.square(
                                        dimension: 16,
                                        child: CircularProgressIndicator(
                                          strokeWidth: 2,
                                        ),
                                      ),
                                    ),
                                  ),
                              ],
                            ),
                          ),
                        ],
                      ),
                    ),
                  );
                },
              );
            },
          );

          if (asRef == null) {
            await _controller.abandonKeygen(state);
            return;
          }
          _controller._asRef = asRef;
          if (context.mounted) Navigator.pop(context, asRef);
          return;
        }
      } finally {
        // Only dispose if we're still the active keygen controller. The
        // field could have been nulled out from under us by
        // `WalletCreateController.dispose()` or by a follow-up call to
        // `_beginThresholdKeygen` that swapped in a fresh controller.
        if (identical(_controller._keygenController, keygenController)) {
          _controller._keygenController = null;
          keygenController.dispose();
        }
      }
    } finally {
      if (mounted) {
        setState(() => _keygenInFlight = false);
      } else {
        _keygenInFlight = false;
      }
    }
  }

  Widget buildDisconnectedWarningCard(BuildContext context) => Card.outlined(
    margin: EdgeInsets.symmetric(vertical: 16),
    child: ListTile(
      dense: true,
      contentPadding: EdgeInsets.symmetric(horizontal: 16),
      leading: Icon(Icons.warning_rounded),
      title: Text(
        'One or more devices have been disconnected. Reconnect to continue.',
      ),
    ),
  );

  void _resetNonceReplenishStep() {
    _controller._cancelProtocol();
    _controller._nonceStream = null;
    _controller._setStep(WalletCreateStep.devices);
    _controller.notifyListeners();
  }

  Widget buildNonceReplenish(BuildContext context) {
    final theme = Theme.of(context);

    // Use the pre-initialized stream
    final stream = _controller._nonceStream;
    if (stream == null) {
      // This shouldn't happen as we skip the step when no nonces are needed
      // But if it does, auto-advance immediately
      WidgetsBinding.instance.addPostFrameCallback((_) {
        if (mounted && !_controller._hasAutoAdvanced) {
          _controller._hasAutoAdvanced = true;
          _controller.next(context);
        }
      });
      return SliverToBoxAdapter(
        child: Padding(
          padding: EdgeInsets.symmetric(vertical: 32),
          child: Column(
            mainAxisSize: MainAxisSize.min,
            children: [
              CircularProgressIndicator(),
              SizedBox(height: 24),
              Text('Initializing...', style: theme.textTheme.bodyLarge),
            ],
          ),
        ),
      );
    }

    return SliverToBoxAdapter(
      child: Padding(
        padding: const EdgeInsets.symmetric(vertical: 32),
        child: NonceReplenishIndicator(
          stream: stream,
          onTerminal: (terminal) {
            switch (terminal) {
              case NonceReplenishCompleted():
                if (mounted && !_controller._hasAutoAdvanced) {
                  _controller._hasAutoAdvanced = true;
                  _controller.next(context);
                }
                break;
              case NonceReplenishAborted():
              case NonceReplenishFailed():
                if (mounted) _resetNonceReplenishStep();
                break;
            }
          },
        ),
      ),
    );
  }

  Widget buildBody(BuildContext context) {
    switch (_controller.step) {
      case WalletCreateStep.name:
        return buildWalletNameBody(context);
      case WalletCreateStep.devices:
        return buildDevicesBody(context);
      case WalletCreateStep.nonceReplenish:
        return buildNonceReplenish(context);
      case WalletCreateStep.threshold:
        return buildThresholdBody(context);
    }
  }

  @override
  Widget build(BuildContext context) {
    final network = _controller.form.network;
    final appBarTrailingText = network.isMainnet()
        ? ''
        : ' (${network.displayName})';

    final column = MultiStepDialogScaffold(
      stepKey: _controller.step,
      title: Text('${_controller.title}$appBarTrailingText'),
      subtitle: _controller.subtitle,
      leading: IconButton(
        icon: Icon(Icons.arrow_back_rounded),
        onPressed: () => goBackOrClose(context),
        tooltip: 'Back',
      ),
      showClose: true,
      forward: _controller.isAnimationForward,
      duration: Durations.medium4,
      reverseDuration: Duration.zero,
      body: buildBody(context),
      footer: _controller.step == WalletCreateStep.nonceReplenish
          ? null
          : Column(
              mainAxisSize: MainAxisSize.min,
              spacing: 16,
              children: [
                if (SettingsContext.of(context)?.settings.isInDeveloperMode() ??
                    false)
                  NetworkAdvancedOptions(
                    selected: _controller.form.network,
                    onChanged: _controller.setNetwork,
                  ),
                Align(
                  alignment: Alignment.centerRight,
                  child: FilledButton(
                    onPressed:
                        !_controller.canGoNext ||
                            (_controller.step == WalletCreateStep.threshold &&
                                _keygenInFlight)
                        ? null
                        : () {
                            if (_controller.step ==
                                WalletCreateStep.threshold) {
                              _beginThresholdKeygen(context);
                            } else {
                              _controller.next(context);
                            }
                          },
                    child: Text(
                      _controller.nextText ?? 'Next',
                      softWrap: false,
                      overflow: TextOverflow.fade,
                    ),
                  ),
                ),
              ],
            ),
    );

    return PopScope(
      canPop: false,
      onPopInvokedWithResult: (didPop, result) {
        if (didPop) {
          // Closed outright, as the close button does.
          _controller.close();
          return;
        }
        goBackOrClose(context);
      },
      child: column,
    );
  }

  void goBackOrClose(BuildContext context) {
    if (_controller.canGoBack) {
      _controller.back(context);
    } else {
      Navigator.pop(context, null);
    }
  }

  void close(BuildContext context) {
    Navigator.pop(context, null);
  }
}

class LargeCircularProgressIndicator extends StatefulWidget {
  final int progress;
  final int total;
  final double size;

  const LargeCircularProgressIndicator({
    super.key,
    required this.progress,
    required this.total,
    this.size = 70,
  });

  @override
  State<LargeCircularProgressIndicator> createState() =>
      _LargeCircularProgressIndicatorState();
}

class _LargeCircularProgressIndicatorState
    extends State<LargeCircularProgressIndicator>
    with SingleTickerProviderStateMixin {
  late AnimationController _controller;
  late Animation<double> _animation;
  double _oldFraction = 0;

  @override
  void initState() {
    super.initState();
    _controller = AnimationController(
      vsync: this,
      duration: const Duration(milliseconds: 600),
    );
    _initAnimation();
  }

  void _initAnimation() {
    final newFraction = widget.total == 0
        ? 0.0
        : (widget.progress / widget.total).clamp(0.0, 1.0);
    _animation = Tween<double>(begin: _oldFraction, end: newFraction).animate(
      CurvedAnimation(parent: _controller, curve: Curves.easeOutCubic),
    )..addListener(() => setState(() {}));
    _controller.forward(from: 0);
    _oldFraction = newFraction;
  }

  @override
  void didUpdateWidget(covariant LargeCircularProgressIndicator oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.progress != widget.progress ||
        oldWidget.total != widget.total) {
      _initAnimation();
    }
  }

  @override
  Widget build(BuildContext context) {
    final cs = Theme.of(context).colorScheme;
    final complete = widget.total > 0 && widget.progress >= widget.total;
    final fraction = complete ? 1.0 : _animation.value;

    return UnconstrainedBox(
      child: SizedBox.square(
        dimension: widget.size,
        child: Stack(
          alignment: Alignment.center,
          children: [
            AspectRatio(
              aspectRatio: 1,
              child: CircularProgressIndicator(
                value: fraction,
                strokeWidth: widget.size * 0.07,
                backgroundColor: cs.surfaceContainerHighest,
                color: cs.primary,
              ),
            ),
            complete
                ? Icon(Icons.check, size: widget.size * 0.5, color: cs.primary)
                : SizedBox(
                    width: widget.size * 0.6,
                    height: widget.size * 0.6,
                    child: FittedBox(
                      fit: BoxFit.scaleDown,
                      child: Text(
                        '${widget.progress}/${widget.total}',
                        style: Theme.of(context).textTheme.titleLarge,
                        textAlign: TextAlign.center,
                      ),
                    ),
                  ),
          ],
        ),
      ),
    );
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }
}
