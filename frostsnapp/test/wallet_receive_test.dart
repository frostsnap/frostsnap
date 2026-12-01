import 'dart:async';

import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:frostsnap/src/rust/api/super_wallet.dart';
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

  testWidgets('Copy again puts back the exact text the page last copied', (
    tester,
  ) async {
    final clipboard = recordClipboard(tester);
    final address = SuperWallet.testAddressInfo();
    await pumpReceivePage(tester, address);
    final request = 'bitcoin:${address.address}?amount=0.00025';

    await receivePageState(tester).copyAndRemember(request);
    await tester.tap(find.text('Verify Address'));
    await letPageMoveOn(tester);
    await tester.tap(copyAgain);
    await letPageMoveOn(tester);

    expect(clipboard.texts, [request, request]);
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
}
