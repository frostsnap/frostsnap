import 'dart:io';
import 'dart:typed_data';
import 'package:flutter/material.dart';
import 'package:frostsnap/src/rust/api/qr.dart';
import 'package:frostsnap/src/rust/api/camera.dart' as camera;
import 'camera_native.dart';
import 'camera_mobile.dart';

class FrameScanResult<T> {
  final T? result;
  final double? progress;
  final String? error;

  const FrameScanResult({this.result, this.progress, this.error});

  static FrameScanResult<T> success<T>(T result) =>
      FrameScanResult(result: result);

  static FrameScanResult<T> withProgress<T>(double progress) =>
      FrameScanResult(progress: progress);

  static FrameScanResult<T> withError<T>(String error) =>
      FrameScanResult(error: error);
}

const psbtTooLargeToScan =
    'This QR code is too large to scan here. Raise the QR density in the '
    'other wallet, or load the PSBT as a file.';

const psbtUnreadable =
    "Couldn't read this code. Close the scanner and try again.";

/// Turns PSBT decoder statuses into what the scanner shows. The decoder sends
/// each notice about a code once.
class PsbtScanReporter {
  double progress = 0.0;

  FrameScanResult<Uint8List> report(QrDecoderStatus status) {
    switch (status) {
      case QrDecoderStatus_Progress(:final progress):
        this.progress = progress.toDouble();
        return FrameScanResult(progress: this.progress);
      case QrDecoderStatus_Decoded(:final field0):
        return FrameScanResult(result: field0);
      case QrDecoderStatus_Failed(:final field0):
        return FrameScanResult(
          error: "Failed to decode QR: $field0",
          progress: progress,
        );
      case QrDecoderStatus_TooLarge(:final progress):
        return _notice(psbtTooLargeToScan, progress);
      case QrDecoderStatus_Unreadable(:final progress):
        return _notice(psbtUnreadable, progress);
    }
  }

  FrameScanResult<Uint8List> _notice(String message, double progress) {
    this.progress = progress;
    return FrameScanResult(error: message, progress: progress);
  }
}

// PSBT-specific scanner with progress overlay
class PsbtCameraReader extends StatefulWidget {
  const PsbtCameraReader({super.key});

  @override
  State<PsbtCameraReader> createState() => _PsbtCameraReaderState();
}

class _PsbtCameraReaderState extends State<PsbtCameraReader> {
  final qrReader = PsbtQrDecoder();
  final reporter = PsbtScanReporter();
  bool _processing = false;

  Future<FrameScanResult<Uint8List>> _scanPsbtFrame(camera.Frame frame) async {
    // Drop frame if already processing, return current progress
    if (_processing) return FrameScanResult(progress: reporter.progress);

    _processing = true;
    try {
      return reporter.report(await qrReader.decodeQrFrame(frame: frame));
    } catch (e) {
      return FrameScanResult(
        error: "Error decoding frame: $e",
        progress: reporter.progress,
      );
    } finally {
      _processing = false;
    }
  }

  @override
  void dispose() {
    qrReader.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    if (Platform.isLinux || Platform.isWindows) {
      return NativeCameraWidget<Uint8List>(
        title: "Scan PSBT",
        scanFrame: _scanPsbtFrame,
      );
    }
    return MobileCameraWidget<Uint8List>(
      title: "Scan PSBT",
      scanFrame: _scanPsbtFrame,
    );
  }
}

class AddressScanner extends StatefulWidget {
  const AddressScanner({super.key});

  @override
  State<AddressScanner> createState() => _AddressScannerState();
}

class _AddressScannerState extends State<AddressScanner> {
  bool _processing = false;

  Future<String?> _handleAddressDetection(capture) async {
    if (capture.barcodes.isNotEmpty) {
      return capture.barcodes.first.rawValue;
    }
    return null;
  }

  Future<FrameScanResult<String>> _scanAddressFrame(camera.Frame frame) async {
    if (_processing) return FrameScanResult();

    _processing = true;
    try {
      final qrStrings = await readQrCodeBytes(bytes: frame.data);
      if (qrStrings.isNotEmpty) {
        return FrameScanResult(result: qrStrings.first);
      }
      return FrameScanResult();
    } catch (e) {
      return FrameScanResult(error: "Error scanning QR: $e");
    } finally {
      _processing = false;
    }
  }

  @override
  Widget build(BuildContext context) {
    if (Platform.isLinux || Platform.isWindows) {
      return NativeCameraWidget<String>(
        title: "Scan Address",
        scanFrame: _scanAddressFrame,
      );
    }
    return MobileQrScanner<String>(
      title: 'Scan Address',
      onDetect: _handleAddressDetection,
    );
  }
}
