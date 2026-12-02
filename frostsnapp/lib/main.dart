import 'dart:async';
import 'dart:io';

import 'package:confetti/confetti.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/scheduler.dart';
import 'package:flutter/services.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:google_fonts/google_fonts.dart';
import 'package:path_provider/path_provider.dart';
import 'package:wakelock_plus/wakelock_plus.dart';

import 'package:frostsnap/contexts.dart';
import 'package:frostsnap/copy_feedback.dart';
import 'package:frostsnap/global.dart';
import 'package:frostsnap/nostr_chat/nostr_state.dart';
import 'package:frostsnap/serialport.dart';
import 'package:frostsnap/settings.dart';
import 'package:frostsnap/wallet_add.dart';
import 'package:frostsnap/wallet_key_mismatch.dart';
import 'package:frostsnap/stream_ext.dart';
import 'package:frostsnap/theme.dart';
import 'package:frostsnap/wallet.dart';
import 'package:frostsnap/wallet_list_controller.dart';
import 'package:frostsnap/src/rust/api.dart';
import 'package:frostsnap/src/rust/api/coordinator.dart' show KeyState;
import 'package:frostsnap/src/rust/api/device_list.dart';
import 'package:frostsnap/src/rust/api/init.dart';
import 'package:frostsnap/src/rust/api/log.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';

Future<void> main(List<String> args) async {
  // enable this if you're trying to figure out why things are displaying in
  // certain positions/sizes
  debugPaintSizeEnabled = false;
  // dunno what this is but for some reason it's needed 🤦
  // https://stackoverflow.com/questions/57689492/flutter-unhandled-exception-servicesbinding-defaultbinarymessenger-was-accesse
  WidgetsFlutterBinding.ensureInitialized();

  // 💡 re-enable if you want to mess around with different fonts
  GoogleFonts.config.allowRuntimeFetching = false;
  // 🖕 to all intellectual property but I am doing what I am told.
  LicenseRegistry.addLicense(() async* {
    final license = await rootBundle.loadString('assets/google_fonts/OFL.txt');
    yield LicenseEntryWithLineBreaks(['google_fonts'], license);
  });

  await RustLib.init();
  api = Api();

  String? startupError;
  // // set logging up first before doing anything else
  final Stream<String> logStream = api
      .turnLoggingOn(level: LogLevel.debug)
      .toReplaySubject();

  // // wait for first message to appear so that logging is working before we carry on
  await logStream.first;
  AppCtx? appCtx;

  try {
    // Lets `just run-dual` start two instances with separate wallets on one host.
    final dataDirArg = args
        .where((arg) => arg.startsWith('--data-dir='))
        .firstOrNull;
    final String appDirPath;
    if (dataDirArg != null) {
      appDirPath = dataDirArg.substring('--data-dir='.length);
      await Directory(appDirPath).create(recursive: true);
    } else {
      appDirPath = (await getApplicationSupportDirectory()).path;
    }
    if (Platform.isAndroid) {
      final (coord_, appCtx_, ffiserial) = await api.loadHostHandlesSerial(
        appDir: appDirPath,
      );
      globalHostPortHandler = HostPortHandler(ffiserial);
      coord = coord_;
      appCtx = appCtx_;
    } else {
      final (coord_, appCtx_) = await api.load(appDir: appDirPath);
      coord = coord_;
      appCtx = appCtx_;
      globalHostPortHandler = null;
    }
    coord.startThread();
  } on PanicException catch (e) {
    startupError = "rust panic'd with: ${e.message}";
  } on AnyhowException catch (e, stacktrace) {
    startupError = "rust error: ${e.message}\n$stacktrace";
  } catch (error, stacktrace) {
    startupError = "$error\n$stacktrace";
    log(level: LogLevel.info, message: "startup failed with $startupError");
  }

  if (startupError != null) {
    runApp(MyApp(startupError: startupError));
  } else {
    GlobalStreams.deviceListSubject.forEach((update) {
      // If we detect a device that's in recovery mode we should tell it to exit
      // ASAP. Right now we don't confirm with the user this action but maybe in
      // the future we will.
      for (var change in update.changes) {
        // `pending` is the DEFERRED consolidation work left by finished restorations. Empty
        // does not mean the device is idle — an active restoration can have consolidation in
        // flight of its own — it means there is nothing for this background auto-exit to pick
        // up, because that flow holds the key and takes the device back out itself.
        final recoveryMode = change.device.recoveryMode;
        if (change.kind == DeviceListChangeKind.recoveryMode &&
            recoveryMode is RecoveryMode_On &&
            recoveryMode.pending.isNotEmpty) {
          final pendingConsolidations = recoveryMode.pending;
          final deviceId = change.device.id;
          () async {
            // Each wallet may be under a different key, so resolve and finish
            // them one at a time; a wallet whose key is gone must not block the
            // rest. Show the shared recovery dialog once after the batch, not per
            // dead wallet.
            var anyNeedsRecovery = false;
            final unavailable = <String>[];
            for (final asRef in pendingConsolidations) {
              switch (await resolveWalletKey(asRef)) {
                case WalletKeyResolved(:final key):
                  await coord.exitRecoveryMode(
                    deviceId: deviceId,
                    accessStructureRef: asRef,
                    encryptionKey: key,
                  );
                case WalletKeyNeedsRecovery():
                  anyNeedsRecovery = true;
                case WalletKeyUnavailable(:final detail):
                  unavailable.add(detail);
              }
            }
            if (anyNeedsRecovery) {
              await showWalletKeyMismatchDialog(
                action: 'take this device out of recovery mode',
              );
            }
            if (unavailable.isNotEmpty) {
              showOrdinaryKeyError(
                'take this device out of recovery mode',
                unavailable.first,
              );
            }
          }();
        }
      }

      // we want to stop the app from sleeping on mobile if there's a device plugged in.
      if (Platform.isLinux) {
        return; // not supported by wakelock
      }
      if (update.state.devices.isNotEmpty) {
        WakelockPlus.enable();
      } else {
        WakelockPlus.disable();
      }
    });
    // Lock orientation to portrait mode only
    SystemChrome.setPreferredOrientations([
      DeviceOrientation.portraitUp,
      DeviceOrientation.portraitDown,
    ]);
    SystemChrome.setEnabledSystemUIMode(SystemUiMode.edgeToEdge);
    SystemChrome.setSystemUIOverlayStyle(
      SystemUiOverlayStyle(systemNavigationBarColor: Colors.transparent),
    );

    final initialLink = args
        .where((arg) => arg.startsWith('frostsnap://'))
        .firstOrNull;
    final mainWidget = buildMainWidget(
      appCtx!,
      logStream,
      initialLink: initialLink,
    );
    runApp(mainWidget);
  }
}

Widget buildMainWidget(
  AppCtx appCtx,
  Stream<String> logStream, {
  String? initialLink,
}) {
  return FrostsnapContext(
    appCtx: appCtx,
    logStream: logStream,
    child: SettingsContext(
      settings: appCtx.settings,
      child: NostrContext(
        nostrSettings: appCtx.nostrSettings,
        child: SuperWalletContext(
          appCtx: appCtx,
          child: MyApp(initialLink: initialLink),
        ),
      ),
    ),
  );
}

/// Intercepts OS `frostsnap://` deep links above [MaterialApp] so
/// `_WidgetsAppState.didPushRouteInformation` never attempts to look up the
/// deep-link URI as a named Flutter route.
class FrostsnapDeepLinkScope extends StatefulWidget {
  final Widget Function(BuildContext context, Stream<String> deepLinks) builder;

  const FrostsnapDeepLinkScope({super.key, required this.builder});

  @override
  State<FrostsnapDeepLinkScope> createState() => _FrostsnapDeepLinkScopeState();
}

class _FrostsnapDeepLinkScopeState extends State<FrostsnapDeepLinkScope>
    with WidgetsBindingObserver {
  final List<String> _bufferedLinks = [];
  late final StreamController<String> _deepLinks;

  @override
  void initState() {
    super.initState();
    _deepLinks = StreamController<String>.broadcast(
      onListen: _flushBufferedLinks,
    );
    WidgetsBinding.instance.addObserver(this);
  }

  void _flushBufferedLinks() {
    if (_bufferedLinks.isEmpty || !_deepLinks.hasListener) return;
    final pending = List<String>.of(_bufferedLinks);
    _bufferedLinks.clear();
    scheduleMicrotask(() {
      if (_deepLinks.isClosed || !_deepLinks.hasListener) {
        _bufferedLinks.insertAll(0, pending);
        return;
      }
      for (final link in pending) {
        _deepLinks.add(link);
      }
    });
  }

  @override
  Future<bool> didPushRouteInformation(
    RouteInformation routeInformation,
  ) async {
    final trimmed = routeInformation.uri.toString().trim();
    if (trimmed.startsWith('frostsnap://')) {
      if (_deepLinks.hasListener) {
        _deepLinks.add(trimmed);
      } else {
        _bufferedLinks.add(trimmed);
      }
      return true;
    }
    return super.didPushRouteInformation(routeInformation);
  }

  @override
  void dispose() {
    WidgetsBinding.instance.removeObserver(this);
    _bufferedLinks.clear();
    _deepLinks.close();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return widget.builder(context, _deepLinks.stream);
  }
}

class MyApp extends StatefulWidget {
  final String? startupError;
  final String? initialLink;

  const MyApp({super.key, this.startupError, this.initialLink});

  @override
  State<MyApp> createState() => _MyAppState();
}

class _MyAppState extends State<MyApp> {
  late final Future<List<void>> googleFontsPending;
  late ColorScheme colorScheme;

  void _setColorTheme() => colorScheme = ColorScheme.fromSeed(
    brightness: Brightness.dark,
    seedColor: seedColor,
  );

  @override
  void initState() {
    super.initState();
    googleFontsPending = GoogleFonts.pendingFonts([
      GoogleFonts.notoSansMono(),
      GoogleFonts.notoSansTextTheme(),
    ]);
    _setColorTheme();
  }

  @override
  void reassemble() {
    super.reassemble();
    _setColorTheme();
  }

  // This widget is the root of your application.
  @override
  Widget build(BuildContext context) {
    final baseTheme = ThemeData(useMaterial3: true, colorScheme: colorScheme);

    return FrostsnapDeepLinkScope(
      builder: (context, deepLinks) => FutureBuilder(
        future: googleFontsPending,
        builder: (context, snapshot) {
          if (snapshot.connectionState != ConnectionState.done) {
            return Center(child: CircularProgressIndicator());
          }
          final textTheme = GoogleFonts.notoSansTextTheme(baseTheme.textTheme);

          return MaterialApp(
            navigatorKey: rootNavKey,
            scaffoldMessengerKey: rootScaffoldMessengerKey,
            title: 'Frostsnap',
            initialRoute: '/',
            theme: baseTheme.copyWith(
              colorScheme: colorScheme,
              textTheme: textTheme,
            ),
            home: widget.startupError == null
                ? MyHomePage(
                    initialLink: widget.initialLink,
                    deepLinks: deepLinks,
                  )
                : StartupErrorWidget(error: widget.startupError!),
            debugShowCheckedModeBanner: false,
          );
        },
      ),
    );
  }
}

class MyHomePage extends StatefulWidget {
  final String? initialLink;
  final Stream<String>? deepLinks;

  @visibleForTesting
  final Widget? homeChild;

  @visibleForTesting
  final Stream<KeyState>? keyStream;

  @visibleForTesting
  final void Function(BuildContext homeDescendantContext, String link)?
  onDeepLink;

  const MyHomePage({
    super.key,
    this.initialLink,
    this.deepLinks,
    this.homeChild,
    this.keyStream,
    this.onDeepLink,
  });

  @override
  State<MyHomePage> createState() => _MyHomePageState();
}

class _MyHomePageState extends State<MyHomePage> {
  late final GlobalKey<ScaffoldState> scaffoldKey;
  final GlobalKey _homeDescendantKey = GlobalKey();
  late final WalletListController walletListController;
  late final ConfettiController confettiController;
  StreamSubscription<String>? _deepLinkSub;

  @override
  void initState() {
    super.initState();
    scaffoldKey = GlobalKey();
    walletListController = WalletListController(
      keyStream: widget.keyStream ?? GlobalStreams.keyStateSubject,
    );
    confettiController = ConfettiController(duration: Duration(seconds: 4));

    _deepLinkSub = widget.deepLinks?.listen(_maybeHandleDeepLink);

    final initial =
        widget.initialLink ??
        WidgetsBinding.instance.platformDispatcher.defaultRouteName;
    _maybeHandleDeepLink(initial);
  }

  @override
  void didUpdateWidget(covariant MyHomePage oldWidget) {
    super.didUpdateWidget(oldWidget);
    if (oldWidget.deepLinks != widget.deepLinks) {
      _deepLinkSub?.cancel();
      _deepLinkSub = widget.deepLinks?.listen(_maybeHandleDeepLink);
    }
  }

  /// Set while an invite link's confirm page is on screen.
  bool _joinLinkOpen = false;

  void _dispatchDeepLink(String trimmed) {
    final descendantContext = _homeDescendantKey.currentContext;
    if (!mounted || descendantContext == null) return;
    final handler = widget.onDeepLink;
    if (handler != null) {
      handler(descendantContext, trimmed);
      return;
    }
    // One invite at a time. Another link arriving meanwhile would stack a second page over
    // the first one.
    if (_joinLinkOpen) return;
    _joinLinkOpen = true;
    WalletAddColumn.showJoinFromLinkDialog(
      descendantContext,
      initialLink: trimmed,
    ).whenComplete(() => _joinLinkOpen = false);
  }

  bool _maybeHandleDeepLink(String raw) {
    final trimmed = raw.trim();
    if (!trimmed.startsWith('frostsnap://')) return false;
    if (_homeDescendantKey.currentContext != null &&
        WidgetsBinding.instance.schedulerPhase == SchedulerPhase.idle) {
      _dispatchDeepLink(trimmed);
      return true;
    }
    WidgetsBinding.instance.addPostFrameCallback((_) {
      _dispatchDeepLink(trimmed);
    });
    WidgetsBinding.instance.scheduleFrame();
    return true;
  }

  @override
  void dispose() {
    _deepLinkSub?.cancel();
    confettiController.dispose();
    walletListController.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return HomeContext(
      scaffoldKey: scaffoldKey,
      walletListController: walletListController,
      confettiController: confettiController,
      child: Stack(
        key: _homeDescendantKey,
        alignment: AlignmentDirectional.center,
        children: [
          widget.homeChild ?? const WalletHome(),
          Center(
            child: ConfettiWidget(
              confettiController: confettiController,
              blastDirectionality: BlastDirectionality.explosive,
              numberOfParticles: 101,
            ),
          ),
        ],
      ),
    );
  }
}

class StartupErrorWidget extends StatefulWidget {
  final String error;

  const StartupErrorWidget({super.key, required this.error});

  @override
  State<StartupErrorWidget> createState() => _StartupErrorWidgetState();
}

class _StartupErrorWidgetState extends State<StartupErrorWidget> {
  final List<String> _logs = [];
  StreamSubscription<String>? _subscription;

  @override
  void initState() {
    super.initState();
    // Delay the context access until after the first frame
    WidgetsBinding.instance.addPostFrameCallback((_) {
      final logStream = FrostsnapContext.of(context)?.logStream;

      if (logStream != null) {
        _subscription = logStream.listen((log) {
          setState(() {
            _logs.add(log);
          });
        });
      }
    });
  }

  @override
  void dispose() {
    _subscription?.cancel();
    super.dispose();
  }

  /// Combines all logs and the error message into a single string.
  String get _combinedErrorWithLogs {
    if (_logs.isEmpty) {
      return widget.error;
    }

    // Format each log entry
    final String logsText = _logs.join('\n');

    // Combine logs with the error message
    return '$logsText\n------------------\n${widget.error}';
  }

  @override
  Widget build(BuildContext context) {
    final theme = Theme.of(context);
    return Scaffold(
      appBar: AppBar(title: Text('Startup Error')),
      body: Padding(
        padding: EdgeInsets.all(16.0),
        child: SingleChildScrollView(
          child: Column(
            mainAxisAlignment: MainAxisAlignment.start,
            crossAxisAlignment: CrossAxisAlignment.center,
            children: <Widget>[
              Text(
                'STARTUP ERROR',
                style: theme.textTheme.titleMedium?.copyWith(
                  color: theme.colorScheme.error,
                ),
              ),
              SizedBox(height: 8),
              Text(
                "Sorry! Something has gone wrong with the app. Please report this directly to the frostsnap team.",
                style: theme.textTheme.titleMedium,
              ),
              SizedBox(height: 16),
              Container(
                padding: EdgeInsets.all(12.0),
                decoration: BoxDecoration(
                  color: theme.colorScheme.primaryContainer,
                  borderRadius: BorderRadius.circular(8.0),
                ),
                child: Row(
                  children: [
                    Icon(
                      Icons.info_outline,
                      color: theme.colorScheme.onPrimaryContainer,
                    ),
                    SizedBox(width: 12),
                    Expanded(
                      child: Text(
                        "Try upgrading to the latest version of Frostsnap. This may resolve the issue.",
                        style: theme.textTheme.bodyMedium?.copyWith(
                          color: theme.colorScheme.onPrimaryContainer,
                        ),
                      ),
                    ),
                  ],
                ),
              ),
              SizedBox(height: 12),
              Row(
                mainAxisAlignment: MainAxisAlignment.center,
                children: [
                  Text("Contact support: ", style: theme.textTheme.bodyMedium),
                  CopyTapTarget(
                    data: "support@frostsnap.com",
                    builder: (context, onCopy, _) => InkWell(
                      onTap: onCopy,
                      child: Text(
                        "support@frostsnap.com",
                        style: theme.textTheme.bodyMedium?.copyWith(
                          color: theme.colorScheme.primary,
                          decoration: TextDecoration.underline,
                        ),
                      ),
                    ),
                  ),
                ],
              ),
              SizedBox(height: 8),
              Builder(
                builder: (context) {
                  const buildVersion = String.fromEnvironment(
                    'BUILD_VERSION',
                    defaultValue: 'unknown',
                  );
                  return Text(
                    "Current version: $buildVersion",
                    style: theme.textTheme.bodySmall?.copyWith(
                      color: theme.colorScheme.onSurfaceVariant,
                    ),
                  );
                },
              ),
              SizedBox(height: 20),
              Container(
                width: double.infinity, // Ensure the container takes full width
                padding: EdgeInsets.all(8.0),
                decoration: BoxDecoration(
                  color: theme.colorScheme.surfaceContainer,
                  borderRadius: BorderRadius.circular(4.0),
                  border: Border.all(),
                ),
                child: SelectableText(_combinedErrorWithLogs),
              ),
              SizedBox(height: 20),
              CopyIconButton(
                data: _combinedErrorWithLogs,
                icon: Icons.content_copy,
              ),
            ],
          ),
        ),
      ),
    );
  }
}
