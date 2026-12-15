import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
import 'package:frostsnap/receive_amount.dart';
import 'package:frostsnap/receive_share.dart';
import 'package:frostsnap/wallet_send_controllers.dart';
import 'package:frostsnap/wallet_receive.dart';

import 'support/receive_page.dart';

const _copyFailed = "Couldn't copy to the clipboard";

void main() {
  setUpAll(setUpReceivePageTests);

  testWidgets('Copy again repeats the copy once the page is on Verify', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    final address = SuperWallet.testAddressInfo();
    final wallet = await pumpReceivePage(tester, address);
    expect(copyAgain, findsNothing);

    await copyFromShareCard(tester);
    expect(find.text(verifyPrompt), findsOneWidget);
    expect(find.text('Copy').hitTestable(), findsNothing);

    tester.takeAnnouncements();
    await tester.tap(copyAgain);
    await tester.pump();
    expect(copyAgainIcon(Icons.check_rounded), findsOneWidget);
    expect(tester.takeAnnouncements().map((a) => a.message), ['Copied']);
    await letPageMoveOn(tester);
    expect(copyAgainIcon(Icons.copy_rounded), findsOneWidget);

    expect(clipboard.texts, hasLength(2));
    expect(clipboard.texts.last, clipboard.texts.first);
    expect(clipboard.texts.first, address.address.toString());
    expect(wallet.shared, [address.index, address.index]);
    expect(find.text(verifyPrompt), findsOneWidget);
  });

  testWidgets('Copy again repeats the copy while waiting for payment', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    final address = SuperWallet.testAddressInfo();
    final wallet = await pumpReceivePage(tester, address);
    await copyFromShareCard(tester);
    expect(waitingForTxs, findsNothing);
    await tester.tap(find.text('Skip'));
    await letPageMoveOn(tester);
    expect(waitingForTxs, findsOneWidget);

    await tester.tap(copyAgain);
    await letPageMoveOn(tester);

    expect(clipboard.texts, hasLength(2));
    expect(clipboard.texts.last, clipboard.texts.first);
    expect(wallet.shared, [address.index, address.index]);
    expect(waitingForTxs, findsOneWidget);
  });

  testWidgets('Copy again repeats the copy of a change address', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    final change = SuperWallet.testAddressInfo()..external = false;
    final wallet = await pumpReceivePage(tester, change);
    await copyFromShareCard(tester);
    expect(waitingForTxs, findsOneWidget);

    await tester.tap(copyAgain);
    await letPageMoveOn(tester);

    expect(clipboard.texts, hasLength(2));
    expect(clipboard.texts.last, clipboard.texts.first);
    expect(wallet.shared, isEmpty);
    expect(waitingForTxs, findsOneWidget);
  });

  testWidgets('Copy again copies the request the card asks for', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    final address = SuperWallet.testAddressInfo();
    final wallet = await pumpReceivePage(tester, address);
    final request = 'bitcoin:${address.address}?amount=0.00025';
    await addAmount(tester, '25000');

    await copyFromShareCard(tester, label: 'Copy request');
    await tester.tap(copyAgain);
    await letPageMoveOn(tester);

    expect(clipboard.texts, [request, request]);
    expect(wallet.shared, [address.index, address.index]);
  });

  testWidgets('Copy again copies a request shared as a QR code', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    final address = SuperWallet.testAddressInfo();
    await pumpReceivePage(tester, address);
    await addAmount(tester, '25000');

    await tester.tap(find.text('QR Code'));
    await tester.pumpAndSettle();
    await tester.tap(find.text('Done'));
    await letPageMoveOn(tester);
    await tester.tap(copyAgain);
    await letPageMoveOn(tester);

    expect(clipboard.texts, ['bitcoin:${address.address}?amount=0.00025']);
  });

  testWidgets('Copy again is off while the amount shows an error', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    await addAmount(tester, '100');

    await tester.tap(find.text('Verify Address'));
    await letPageMoveOn(tester);

    final button = find.descendant(
      of: copyAgain,
      matching: find.byType(IconButton),
    );
    expect(tester.widget<IconButton>(button).onPressed, isNull);
    expect(clipboard.texts, isEmpty);
  });

  testWidgets('Copy again copies the address the card shows now', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    final address = SuperWallet.testAddressInfo();
    final other = address25();
    await pumpReceivePage(tester, address, others: [other]);
    await copyFromShareCard(tester);
    await tester.tap(find.text('Share Address').hitTestable());
    await letPageMoveOn(tester);

    await pickAddress(tester, chip: 'Address #24', pick: '#25');
    await tester.tap(find.text('Verify Address'));
    await letPageMoveOn(tester);
    expect(find.text('#25').hitTestable(), findsOneWidget);

    await tester.tap(copyAgain);
    await letPageMoveOn(tester);

    expect(clipboard.texts, [
      address.address.toString(),
      other.address.toString(),
    ]);
  });

  testWidgets('a mark that finishes after a switch keeps the new address', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    final address = SuperWallet.testAddressInfo();
    final other = address25();
    final wallet = await pumpReceivePage(tester, address, others: [other]);
    final markFirst = wallet.holdNextMark = Completer<bool>();
    await copyFromShareCard(tester);
    await tester.tap(find.text('Share Address').hitTestable());
    await letPageMoveOn(tester);
    await pickAddress(tester, chip: 'Address #24', pick: '#25');
    await copyFromShareCard(tester);

    markFirst.complete(true);
    await letPageMoveOn(tester);
    expect(find.text('#25').hitTestable(), findsOneWidget);

    await tester.tap(copyAgain);
    await letPageMoveOn(tester);

    final otherText = other.address.toString();
    expect(clipboard.texts, [address.address.toString(), otherText, otherText]);
  });

  testWidgets('a copy that finishes after a switch leaves the new card alone', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    final address = SuperWallet.testAddressInfo();
    final other = address25();
    final wallet = await pumpReceivePage(tester, address, others: [other]);
    final write = clipboard.holdNextWrite = Completer<void>();

    await tester.tap(find.text('Copy'));
    await tester.pump();
    expect(find.text('Copied'), findsNothing, reason: 'still copying');
    receivePageState(tester).updateToIndex(25, next: ReceivePageFocus.share);
    await tester.pump();
    write.complete();
    await tester.pump();

    expect(find.text('Copied'), findsNothing);
    expect(wallet.shared, [address.index]);
    await letPageMoveOn(tester);
    expect(find.text(verifyPrompt), findsNothing);

    await tester.tap(find.text('Verify Address'));
    await letPageMoveOn(tester);
    await tester.tap(copyAgain);
    await letPageMoveOn(tester);

    final otherText = other.address.toString();
    expect(clipboard.texts, [address.address.toString(), otherText]);
  });

  testWidgets('a failed copy stays on Share and says so', (tester) async {
    final clipboard = recordClipboard(tester)..failing = true;
    final wallet = await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    tester.takeAnnouncements();

    await tester.tap(find.text('Copy'));
    await tester.pump();

    expect(find.text('Copied'), findsNothing);
    expect(find.text(_copyFailed), findsOneWidget);
    expect(tester.takeAnnouncements().map((a) => a.message), [_copyFailed]);
    await letPageMoveOn(tester);
    expect(find.text(verifyPrompt), findsNothing);
    expect(find.text('Copy').hitTestable(), findsOneWidget);
    expect(clipboard.texts, isEmpty);
    expect(wallet.shared, isEmpty);
    // Lets the message time out.
    await tester.pump(const Duration(seconds: 5));
  });

  testWidgets('a switch on Verify ends the old address\'s verify', (
    tester,
  ) async {
    recordClipboard(tester);
    await pumpReceivePage(
      tester,
      SuperWallet.testAddressInfo(),
      others: [address25()],
    );
    await copyFromShareCard(tester);
    expect(find.text(verifyPrompt), findsOneWidget);
    final cancelsBefore = protocolCancels;

    receivePageState(tester).updateToIndex(25, next: ReceivePageFocus.share);
    await tester.pump();

    expect(protocolCancels, cancelsBefore + 1);
    expect(find.text(verifyPrompt), findsNothing);
    expect(find.text('Address #25').hitTestable(), findsOneWidget);
  });

  testWidgets('a switch during the pause before Verify stays on Share', (
    tester,
  ) async {
    recordClipboard(tester);
    await pumpReceivePage(
      tester,
      SuperWallet.testAddressInfo(),
      others: [address25()],
    );

    await tester.tap(find.text('Copy'));
    await tester.pump();
    receivePageState(tester).updateToIndex(25, next: ReceivePageFocus.share);
    await letPageMoveOn(tester);

    expect(find.text(verifyPrompt), findsNothing);
    expect(find.text('Address #25').hitTestable(), findsOneWidget);
  });

  testWidgets('a copy that ends after the page closed leaves no timer', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    final write = clipboard.holdNextWrite = Completer<void>();
    await tester.tap(find.text('Copy'));
    await tester.pump();

    await tester.pumpWidget(const SizedBox());
    write.complete();
    await tester.pump();
    // The test fails on its own if a timer is still pending.
  });

  testWidgets('an older copy that ends late leaves the newer one\'s move to '
      'Verify alone', (tester) async {
    final clipboard = recordClipboard(tester);
    await pumpReceivePage(
      tester,
      SuperWallet.testAddressInfo(),
      others: [address25()],
    );
    final first = clipboard.holdNextWrite = Completer<void>();
    await tester.tap(find.text('Copy'));
    await tester.pump();
    receivePageState(tester).updateToIndex(25, next: ReceivePageFocus.share);
    await tester.pump();

    await tester.tap(find.text('Copy'));
    await tester.pump();
    first.complete();
    await letPageMoveOn(tester);

    expect(find.text(verifyPrompt), findsOneWidget);
  });

  testWidgets('a move elsewhere during the pause before Verify stands', (
    tester,
  ) async {
    recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());

    await tester.tap(find.text('Copy'));
    await tester.pump();
    receivePageState(tester).focus = ReceivePageFocus.awaitTx;
    await letPageMoveOn(tester);

    expect(find.text(verifyPrompt), findsNothing);
    expect(waitingForTxs, findsOneWidget);
  });

  testWidgets('a copy that fails during the pause before Verify stays on '
      'Share', (tester) async {
    final clipboard = recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    await tester.tap(find.text('Copy'));
    await tester.pump();

    clipboard.failing = true;
    await tester.tap(find.text('Copied'));
    await letPageMoveOn(tester);

    expect(find.text(verifyPrompt), findsNothing);
    expect(find.text(_copyFailed), findsOneWidget);
    await tester.pump(const Duration(seconds: 5));
  });

  testWidgets('a failed Copy again stops showing the check', (tester) async {
    final clipboard = recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    await copyFromShareCard(tester);
    await tester.tap(copyAgain);
    await tester.pump();
    expect(copyAgainIcon(Icons.check_rounded), findsOneWidget);

    clipboard.failing = true;
    await tester.tap(copyAgain);
    await tester.pump();

    expect(copyAgainIcon(Icons.copy_rounded), findsOneWidget);
    await tester.pump(const Duration(seconds: 5));
  });

  testWidgets('a move during the copy stands', (tester) async {
    final clipboard = recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    final write = clipboard.holdNextWrite = Completer<void>();
    await tester.tap(find.text('Copy'));
    await tester.pump();

    receivePageState(tester).focus = ReceivePageFocus.awaitTx;
    await tester.pump();
    write.complete();
    await letPageMoveOn(tester);

    expect(find.text(verifyPrompt), findsNothing);
    expect(waitingForTxs, findsOneWidget);
  });

  testWidgets('an older copy that fails after a newer one worked says '
      'nothing', (tester) async {
    final clipboard = recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    final first = clipboard.holdNextWrite = Completer<void>();
    await tester.tap(find.text('Copy'));
    await tester.pump();
    await tester.tap(find.text('Copy'));
    await tester.pump();

    clipboard.failing = true;
    first.complete();
    await tester.pump();

    expect(find.text(_copyFailed), findsNothing);
    await letPageMoveOn(tester);
    expect(find.text(verifyPrompt), findsOneWidget);
  });

  testWidgets('an older copy that ends after a newer one failed stays on '
      'Share', (tester) async {
    final clipboard = recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    final first = clipboard.holdNextWrite = Completer<void>();
    await tester.tap(find.text('Copy'));
    await tester.pump();
    clipboard.failing = true;
    await tester.tap(find.text('Copy'));
    await tester.pump();

    clipboard.failing = false;
    first.complete();
    await letPageMoveOn(tester);

    expect(find.text(verifyPrompt), findsNothing);
    await tester.pump(const Duration(seconds: 5));
  });

  testWidgets('opening the address picker during the pause stays on Share', (
    tester,
  ) async {
    recordClipboard(tester);
    await pumpReceivePage(
      tester,
      SuperWallet.testAddressInfo(),
      others: [address25()],
    );
    await tester.tap(find.text('Copy'));
    await tester.pump();

    await tester.tap(find.text('Address #24').hitTestable());
    await letPageMoveOn(tester);

    expect(receivePageState(tester).focus, ReceivePageFocus.share);
  });

  testWidgets('Copy again stops showing the check once the request changes', (
    tester,
  ) async {
    recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    await copyFromShareCard(tester);
    await tester.tap(copyAgain);
    await tester.pump();
    expect(copyAgainIcon(Icons.check_rounded), findsOneWidget);

    final card = tester.widget<ReceiveShareBody>(find.byType(ReceiveShareBody));
    card.onRequestChanged!(const RequestedAmount(25000, AmountUnit.satoshi));
    await tester.pump();

    expect(copyAgainIcon(Icons.copy_rounded), findsOneWidget);
    await letPageMoveOn(tester);
  });

  testWidgets('a request changed during the copy stays on Share', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    final write = clipboard.holdNextWrite = Completer<void>();
    await tester.tap(find.text('Copy'));
    await tester.pump();

    await addAmount(tester, '25000');
    write.complete();
    await letPageMoveOn(tester);

    expect(find.text(verifyPrompt), findsNothing);
  });

  testWidgets('a request changed and changed back during the copy stays on '
      'Share', (tester) async {
    final clipboard = recordClipboard(tester);
    await pumpReceivePage(tester, SuperWallet.testAddressInfo());
    final write = clipboard.holdNextWrite = Completer<void>();
    await tester.tap(find.text('Copy'));
    await tester.pump();

    final card = tester.widget<ReceiveShareBody>(find.byType(ReceiveShareBody));
    card.onRequestChanged!(const RequestedAmount(25000, AmountUnit.satoshi));
    card.onRequestChanged!(const NoAmount());
    write.complete();
    await letPageMoveOn(tester);

    expect(find.text(verifyPrompt), findsNothing);
  });
}
