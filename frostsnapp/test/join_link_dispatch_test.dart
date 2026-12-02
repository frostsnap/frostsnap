import 'dart:io';

import 'package:flutter_rust_bridge/flutter_rust_bridge.dart';
import 'package:flutter_rust_bridge/flutter_rust_bridge_for_generated.dart'
    show ExternalLibraryLoaderConfig;
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/join_link.dart';
import 'package:frostsnap/src/rust/frb_generated.dart';

const _secret = '0102030405060708090a0b0c0d0e0f10';

/// The x-only key of 1·G.
const _host =
    '79be667ef9dcbbac55a06295ce870b07029bfcdb2dce28d959f2815b16f81798';

void main() {
  setUpAll(() async {
    final repoRoot = Directory.current.parent.path;
    final release = Directory('$repoRoot/target/release').existsSync();
    await RustLib.init(
      externalLibrary: await loadExternalLibrary(
        ExternalLibraryLoaderConfig(
          stem: 'rust_lib_frostsnapp',
          ioDirectory: '$repoRoot/target/${release ? 'release' : 'debug'}/',
          webPrefix: null,
        ),
      ),
    );
  });

  test('channel prefix classifies as LinkKind.channel', () {
    expect(
      classifyJoinLink('frostsnap://channel/$_secret/${'31' * 32}'),
      LinkKind.channel,
    );
  });

  test('keygen prefix classifies as LinkKind.keygen', () {
    expect(
      classifyJoinLink('frostsnap://keygen/$_secret/$_host'),
      LinkKind.keygen,
    );
  });

  test('recovery prefix classifies as LinkKind.recovery', () {
    expect(
      classifyJoinLink('frostsnap://recovery/$_secret/$_host'),
      LinkKind.recovery,
    );
  });

  test('a damaged link still says what it was meant for', () {
    final link = readJoinLink('frostsnap://recovery/deadbeef');
    expect(link.kind, LinkKind.recovery);
    expect(link.usable, isFalse);
    expect(link.problem, damagedLinkMessage);
  });

  test('a link with only the secret is an old link', () {
    final link = readJoinLink('frostsnap://keygen/$_secret');
    expect(link.kind, LinkKind.keygen);
    expect(link.problem, oldLinkMessage);
  });

  test('a lobby link carries its host', () {
    final link = readJoinLink('frostsnap://keygen/$_secret/$_host');
    expect(link.usable, isTrue);
    expect(link.host!.toHex(), _host);
  });

  test('empty string is unknown', () {
    expect(classifyJoinLink(''), LinkKind.unknown);
  });

  test('bare scheme with no host is unknown', () {
    expect(classifyJoinLink('frostsnap://'), LinkKind.unknown);
  });

  test('unrelated frostsnap host is unknown', () {
    expect(
      classifyJoinLink('frostsnap://signing/abc'),
      LinkKind.unknown,
      reason:
          'Only the three enumerated hosts are supported. A new '
          'session type must be added here explicitly.',
    );
  });

  test('wrong scheme is unknown', () {
    expect(
      classifyJoinLink('https://frostsnap.com/recovery/x'),
      LinkKind.unknown,
    );
  });

  test('surrounding whitespace is tolerated', () {
    // Paste from clipboard can include trailing newlines; the classifier
    // must not require callers to trim before dispatch.
    expect(
      classifyJoinLink('  frostsnap://recovery/$_secret/$_host\n'),
      LinkKind.recovery,
    );
  });
}
