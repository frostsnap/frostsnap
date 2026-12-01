import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

import 'package:file_picker/file_picker.dart';
import 'package:flutter/material.dart';
import 'package:frostsnap/camera/camera.dart';
import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/copy_feedback.dart';
import 'package:frostsnap/device_action.dart';
import 'package:frostsnap/device_selector.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/nonce_replenish.dart';
import 'package:frostsnap/maybe_fullscreen_dialog.dart';
import 'package:frostsnap/signing_start.dart';
import 'package:frostsnap/snackbar.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/qr.dart';
import 'package:frostsnap/src/rust/api/signing.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/src/rust/api/bitcoin.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_tx_details.dart';
import 'package:pretty_qr_code/pretty_qr_code.dart';

class LoadPsbtPage extends StatefulWidget {
  final Wallet wallet;

  const LoadPsbtPage({super.key, required this.wallet});

  @override
  LoadPsbtPageState createState() => LoadPsbtPageState();
}

class LoadPsbtPageState extends State<LoadPsbtPage>
    with SigningStart<LoadPsbtPage> {
  String? fileContents;
  late final accessStructure = widget.wallet.frostKey()!.accessStructures()[0];
  late final selection = coord.signerSelection(
    accessStructure: accessStructure,
  );
  SignedTx? signedTx;
  // Loading awaits the scanner or picker and the PSBT's validation before the signing sheet
  // covers these buttons, and a second load in that gap would open a second signing session.
  bool _loading = false;

  // Back leaves this route mounted while it animates out, and nothing may be shown or navigated
  // from it then.
  bool _routeActive(BuildContext context) =>
      context.mounted && (ModalRoute.of(context)?.isActive ?? false);

  Future<void> _load(
    BuildContext context,
    Future<Uint8List?> Function() readPsbt,
  ) => _whileLoading(() async {
    final psbtBytes = await readPsbt();
    if (psbtBytes == null || !_routeActive(context)) return;
    await tryStartSigningPsbt(context, psbtBytes);
  });

  Future<void> _whileLoading(Future<void> Function() load) async {
    // A button can be pressed again before the frame that disables it.
    if (_loading) return;
    setState(() => _loading = true);
    try {
      await load();
    } finally {
      if (mounted) setState(() => _loading = false);
    }
  }

  /// A PSBT that the chosen devices turned out not to have the nonces for, waiting on a new choice.
  /// Signers are picked before loading, because how many nonces are needed isn't known until then.
  ({Psbt psbt, UnsignedTx unsignedTx})? awaitingSigners;

  /// A PSBT that can't be signed is reported and closes this page.
  Future<void> tryStartSigningPsbt(
    BuildContext context,
    Uint8List psbtBytes,
  ) async {
    final wallet = widget.wallet;

    final Psbt psbt;
    final UnsignedTx unsignedTx;

    try {
      psbt = parseImportedPsbt(bytes: psbtBytes);
    } catch (e) {
      await _failLoad(context, 'Invalid PSBT', e);
      return;
    }

    try {
      unsignedTx = await wallet.superWallet.psbtToUnsignedTx(
        psbt: psbt,
        masterAppkey: wallet.masterAppkey,
        signers: selection,
      );
    } on PsbtValidationError catch (e) {
      await _failLoad(context, 'Unable to process PSBT', e);
      return;
    }

    if (!_routeActive(context)) return;
    if (selection.remaining() == 0) {
      if (context.mounted) await showDetails(context, psbt, unsignedTx);
    } else {
      setState(() => awaitingSigners = (psbt: psbt, unsignedTx: unsignedTx));
    }
  }

  Future<void> _failLoad(
    BuildContext context,
    String subtitle,
    Object exception,
  ) async {
    if (!_routeActive(context)) return;
    await showExceptionDialog(
      context,
      subtitle: subtitle,
      exception: exception,
    );
    if (context.mounted) closeOwnRoute(context);
  }

  Future<void> showDetails(
    BuildContext context,
    Psbt psbt,
    UnsignedTx unsignedTx,
  ) async {
    // A tap earlier in the same batch of pointer events can have changed the signers already.
    if (selection.remaining() > 0) return;
    final devices = selection.selected();
    await startSigning(
      context,
      shows: () => [selection.selected().toSet()],
      start: (unchanged) =>
          _sign(context, psbt, unsignedTx, devices, unchanged),
    );
  }

  Future<void> _sign(
    BuildContext context,
    Psbt psbt,
    UnsignedTx unsignedTx,
    List<DeviceId> devices,
    bool Function() unchanged,
  ) async {
    final ready = await prepareSignature(
      context,
      devices: devices,
      nonces: unsignedTx.ownedInputCount(),
    );
    // A stopped start keeps the PSBT, so the user can choose other devices, or come back to the
    // page, and continue. One that goes on has this page on top, so popUntil below closes it and
    // what is beneath it, never a route above.
    if (!ready || !unchanged()) {
      if (mounted) {
        setState(() => awaitingSigners = (psbt: psbt, unsignedTx: unsignedTx));
      }
      return;
    }
    final fsCtx = FrostsnapContext.of(context)!;
    final psbtMan = fsCtx.psbtManager;
    final walletCtx = WalletContext.of(context)!;

    final txDetails = TxDetailsModel(
      tx: unsignedTx.details(),
      now: DateTime.now(),
    );

    Navigator.popUntil(context, (r) => r.isFirst);
    await showBottomSheetOrDialog(
      context,
      title: Text('Transaction Details'),
      builder: (context, scrollController) => walletCtx.wrap(
        TxDetailsPage(
          txStates: walletCtx.txStream,
          txDetails: txDetails,
          psbtMan: psbtMan,
          psbt: psbt,
          signingParams: StartSigning(
            accessStructureRef: accessStructure.accessStructureRef(),
            unsignedTx: unsignedTx,
            devices: devices,
          ),
        ),
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final threshold = selection.threshold();
    Widget scanPsbtButton(bool enoughSelected) => TextButton.icon(
      onPressed: !enoughSelected
          ? null
          : () => _load(
              context,
              () => MaybeFullscreenDialog.show<Uint8List>(
                context: context,
                child: PsbtCameraReader(),
              ),
            ),
      label: Text("Scan"),
      icon: Icon(Icons.qr_code_scanner),
    );
    // ...

    Widget loadPsbtFileButton(bool enoughSelected) => TextButton.icon(
      onPressed: !enoughSelected
          ? null
          : () => _load(context, () async {
              FilePickerResult? fileResult = await FilePicker.platform
                  .pickFiles();
              if (fileResult == null) return null;
              File file = File(fileResult.files.single.path!);
              return file.readAsBytes();
            }),
      label: Text("Open file"),
      icon: Icon(Icons.file_open),
    );

    final awaitingSigners = this.awaitingSigners;
    final column = Column(
      crossAxisAlignment: CrossAxisAlignment.stretch,
      mainAxisSize: MainAxisSize.min,
      spacing: 16,
      children: [
        Padding(
          padding: const EdgeInsets.symmetric(horizontal: 16),
          child: Text(
            awaitingSigners == null
                ? 'Select $threshold device${threshold > 1 ? "s" : ""} to sign with.'
                : 'Signing this PSBT needs $threshold device${threshold > 1 ? "s" : ""} that can sign all ${awaitingSigners.unsignedTx.ownedInputCount()} of its inputs at once.',
          ),
        ),
        DeviceSelectorList(selection: selection),
      ],
    );

    final scrollView = CustomScrollView(
      physics: ClampingScrollPhysics(),
      shrinkWrap: true,
      slivers: [
        TopBarSliver(
          title: Text('Sign PSBT'),
          leading: IconButton(
            icon: Icon(Icons.arrow_back),
            onPressed: () => Navigator.pop(context),
          ),
          showClose: false,
        ),
        SliverToBoxAdapter(child: column),
        SliverToBoxAdapter(child: SizedBox(height: 16)),
      ],
    );

    return holdStill(
      SafeArea(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            WindowSizeContext.of(context) == WindowSizeClass.compact
                ? Expanded(child: scrollView)
                : scrollView,
            Divider(height: 1),
            Padding(
              padding: const EdgeInsets.all(16.0),
              child: SignerSelectionBuilder(
                selection: selection,
                builder: (context) {
                  final enoughSelected =
                      !_loading && selection.remaining() == 0;
                  return Row(
                    mainAxisAlignment: MainAxisAlignment.end,
                    spacing: 8,
                    children: awaitingSigners == null
                        ? [
                            scanPsbtButton(enoughSelected),
                            loadPsbtFileButton(enoughSelected),
                          ]
                        : [
                            FilledButton(
                              onPressed: !enoughSelected
                                  ? null
                                  : () => _whileLoading(
                                      () => showDetails(
                                        context,
                                        awaitingSigners.psbt,
                                        awaitingSigners.unsignedTx,
                                      ),
                                    ),
                              child: Text('Continue'),
                            ),
                          ],
                  );
                },
              ),
            ),
          ],
        ),
      ),
    );
  }
}

Future<void> saveOrBroadcastSignedPsbtDialog(
  BuildContext context, {
  required Wallet wallet,
  required SignedTx tx,
  required Psbt psbt,
}) {
  return showDialog(
    context: context,
    builder: (context) {
      final broadcastButton = ElevatedButton(
        onPressed: () async {
          final broadcasted = await showBroadcastConfirmDialog(
            context,
            masterAppkey: wallet.masterAppkey,
            tx: tx,
            superWallet: wallet.superWallet,
          );
          if (broadcasted && context.mounted) {
            ScaffoldMessenger.of(
              context,
            ).showSnackBar(SnackBar(content: Text('Broadcasted transaction!')));
          }
        },
        child: Text("Broadcast"),
      );

      final showQr = ElevatedButton(
        onPressed: () async {
          await showDialog(
            context: context,
            builder: (BuildContext context) {
              return AnimatedQr(input: psbt.serialize());
            },
          );
        },
        child: Text("Show QR"),
      );

      final saveToFileButton = ElevatedButton(
        onPressed: () async {
          final outputFile = await FilePicker.platform.saveFile(
            dialogTitle: 'Please select where to save the PSBT file:',
            fileName: 'signed.psbt',
          );

          if (outputFile == null) {
            // user canceled the picker
          } else {
            final newFile = File(outputFile);
            final psbtBytes = psbt.serialize();
            await newFile.writeAsBytes(psbtBytes);
          }
        },
        child: Text("Save PSBT"),
      );

      return AlertDialog(
        title: Text("Signed PSBT"),
        content: SizedBox(
          width: Platform.isAndroid ? double.maxFinite : 400.0,
          child: Align(
            alignment: Alignment.center,
            child: Column(
              children: [
                broadcastButton,
                SizedBox(height: 20),
                if (!Platform.isAndroid) ...[
                  saveToFileButton,
                  SizedBox(height: 20),
                ],
                SizedBox(height: 20),
                showQr,
                SizedBox(height: 20),
                CopyIconButton(
                  data: psbt
                      .serialize()
                      .map((byte) => byte.toRadixString(16).padLeft(2, '0'))
                      .join(),
                  icon: Icons.content_copy,
                ),
              ],
            ),
          ),
        ),
        actions: [
          ElevatedButton(
            onPressed: () {
              if (context.mounted) {
                Navigator.pop(context, false);
              }
            },
            child: Text("Close"),
          ),
        ],
      );
    },
  );
}

Future<void> savePsbt(BuildContext context, Psbt psbt) async {
  try {
    // Pick a file to save the PSBT
    String? outputFile = await FilePicker.platform.saveFile(
      dialogTitle: 'Please select where to save the PSBT file:',
      fileName: "signed.psbt",
    );

    if (outputFile == null) {
      // User canceled the file picker
      return;
    }

    final file = File(outputFile);

    final psbtBytes = psbt.serialize();

    // Write the bytes to the selected file
    await file.writeAsBytes(psbtBytes);
  } catch (e) {
    if (context.mounted) {
      ScaffoldMessenger.of(
        context,
      ).showSnackBar(SnackBar(content: Text('Error saving PSBT: $e')));
    }
  }
}

class AnimatedQr extends StatefulWidget {
  final Uint8List input;
  const AnimatedQr({super.key, required this.input});

  @override
  State<AnimatedQr> createState() => _AnimatedQrState();
}

class _AnimatedQrState extends State<AnimatedQr> {
  late final QrEncoder qrEncoder;
  String? currentData;

  @override
  void initState() {
    super.initState();
    qrEncoder = QrEncoder(bytes: widget.input);
    run();
  }

  void run() async {
    while (true) {
      final next = await qrEncoder.nextPart();
      if (!mounted) return;
      setState(() => currentData = next);
      await Future.delayed(Duration(milliseconds: 100));
    }
  }

  @override
  Widget build(BuildContext context) {
    final data = currentData;
    if (data == null) return SizedBox.shrink();

    final qrImage = QrImage(
      QrCode.fromData(data: data, errorCorrectLevel: QrErrorCorrectLevel.L),
    );

    return PrettyQrView(qrImage: qrImage);
  }
}

class EffectTable extends StatelessWidget {
  final EffectOfTx effect;
  final BitcoinNetwork network;
  const EffectTable({super.key, required this.effect, required this.network});

  @override
  Widget build(BuildContext context) {
    List<TableRow> transactionRows = effect.foreignOutputs.map((output) {
      final address = output.address(network: network)?.toString();
      final value = output.amount;
      return TableRow(
        children: [
          Padding(
            padding: const EdgeInsets.all(8.0),
            child: Text(
              address == null
                  ? 'Send to an unrecognized script'
                  : 'Send to $address',
            ),
          ),
          Padding(
            padding: const EdgeInsets.all(8.0),
            child: SatoshiText.withSign(value: -value),
          ),
        ],
      );
    }).toList();

    transactionRows.add(
      TableRow(
        children: [
          Padding(
            padding: const EdgeInsets.all(8.0),
            child: effect.feerate != null
                ? Text("${effect.feerate!.toStringAsFixed(1)} (sats/vb))")
                : Text("unknown"),
          ),
          Padding(
            padding: const EdgeInsets.all(8.0),
            child: SatoshiText.withSign(value: -effect.fee),
          ),
        ],
      ),
    );

    transactionRows.add(
      TableRow(
        children: [
          Padding(padding: const EdgeInsets.all(8.0), child: Text('Net value')),
          Padding(
            padding: const EdgeInsets.all(8.0),
            child: SatoshiText.withSign(value: effect.netValue),
          ),
        ],
      ),
    );

    final effectTable = Table(
      columnWidths: const {0: FlexColumnWidth(4), 1: FlexColumnWidth(2)},
      border: TableBorder.all(),
      children: transactionRows,
    );

    final effectWidget = Column(
      children: [
        describeEffect(context, effect, network),
        Divider(),
        effectTable,
      ],
    );

    return effectWidget;
  }
}

Widget describeEffect(
  BuildContext context,
  EffectOfTx effect,
  BitcoinNetwork network,
) {
  final style = DefaultTextStyle.of(
    context,
  ).style.copyWith(fontWeight: FontWeight.w600);
  final Widget description;

  if (effect.foreignOutputs.length == 1) {
    final output = effect.foreignOutputs[0];
    final dest = output.address(network: network)?.toString();
    description = Wrap(
      direction: Axis.horizontal,
      children: <Widget>[
        Text('Sending '),
        SatoshiText(value: output.amount, style: style),
        Text(' to '),
        Text(dest ?? 'an unrecognized script', style: style),
      ],
    );
  } else if (effect.foreignOutputs.isEmpty) {
    description = Text("Internal transfer");
  } else {
    description = Text("cannot describe this yet");
  }

  return description;
}

Future<bool> showBroadcastConfirmDialog(
  BuildContext context, {
  required MasterAppkey masterAppkey,
  required SignedTx tx,
  required SuperWallet superWallet,
}) async {
  final wasBroadcast = await showDialog<bool>(
    context: context,
    barrierDismissible: false,
    builder: (dialogContext) {
      final effect = tx.effect();
      final effectWidget = EffectTable(
        effect: effect,
        network: superWallet.network,
      );
      return AlertDialog(
        title: Text("Broadcast?"),
        content: SizedBox(
          width: Platform.isAndroid ? double.maxFinite : 400.0,
          child: Align(alignment: Alignment.center, child: effectWidget),
        ),
        actions: [
          ElevatedButton(
            onPressed: () {
              if (dialogContext.mounted) {
                Navigator.pop(dialogContext, false);
              }
            },
            child: Text("Cancel"),
          ),
          ElevatedButton(
            onPressed: () async {
              try {
                await superWallet.broadcastTx(
                  masterAppkey: masterAppkey,
                  tx: tx.signedTx,
                );
                if (dialogContext.mounted) {
                  Navigator.pop(context, true);
                }
              } catch (e) {
                if (dialogContext.mounted) {
                  Navigator.pop(dialogContext, false);
                  showErrorSnackbar(dialogContext, "Broadcast error: $e");
                }
              }
            },
            child: Text("Broadcast"),
          ),
        ],
      );
    },
  );

  return wasBroadcast ?? false;
}
