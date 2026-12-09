# Signing health check

A health check asks one device to produce a real FROST signature share with its share of a wallet's key, and the coordinator verifies it.
It shows that the device still holds a working share and working nonces, without producing anything that could move coins.

The coordinator is trusted to report the outcome honestly.
The device has to keep two things true on its own: it never signs with a nonce twice, and it never signs anything a health check could turn into a spend.

## What the device signs

The device signs the message `"frostsnap health check v0" ‖ access_structure_id` the way BIP-322 signs a message for an address.
The address is the wallet's first receive address, so the key, derivation path and taproot tweak are the ones a spend from that address uses.

BIP-322 defines two virtual transactions:

- `to_spend` has one input spending the null outpoint, with the message hash in its `scriptSig`, and one zero-value output paying the address.
- `to_sign` has one input spending that output and one zero-value `OP_RETURN` output.

What gets signed is the BIP-341 key-path sighash of `to_sign` with `SIGHASH_DEFAULT`.

The request has no field for a transaction, prevout, script, amount, sighash, message, path or party set.
The coordinator chooses which share to check and which nonce to use, and the device builds everything else itself.
A coordinator therefore has nowhere to put a sighash of its own.

**Why the signature can never be valid on-chain.**
Under `SIGHASH_DEFAULT` the sighash commits to every prevout's outpoint, amount and script, and to every output.
So the signature authorises exactly one thing: spending `to_spend`'s output into a zero-value `OP_RETURN`.

That output can never exist.
`to_spend` spends the null outpoint, which only a coinbase may do, and it isn't a valid coinbase: BIP-34 requires a coinbase `scriptSig` to begin with the block height, and `to_spend`'s begins with `OP_0`, the height of the genesis block.
No transaction with `to_spend`'s txid can be mined, and a real transaction with the same txid would be a SHA-256d second preimage.

Health checks are only for Bitcoin keys. The device refuses one for any other kind of key.

## Exactly `t` parties, with placeholder nonces

A signature share only verifies inside a signing session, and a session needs `t` parties: their indices fix each share's Lagrange coefficient, and their nonces fix the aggregate nonce.
Only one device is being checked, so the other `t - 1` parties are placeholders.
Nobody has to hold their shares, because nothing but their index and a public nonce enters the session.

The parties are the checked share plus the first `t - 1` other indices, counting from 1.
Both sides derive this from the share index and the threshold, so the request carries no party set for the device to validate, and no health check session has more than `t` parties.

For each placeholder the coordinator draws a fresh random nonce, keeps the public half and throws the secret away.
No other device's nonces are touched, and an honest coordinator cannot complete the session into a signature: nobody knows the placeholders' secret nonces.
With `t = 1` there are no placeholders.

The device cannot tell a placeholder's nonce from a real one.
A dishonest coordinator can therefore check the devices holding shares 1 to `t`, give each the others' real nonces, and add their shares into a full signature.
That signature is over the health check message and nothing else, so a check's safety comes from the message it signs.

## The nonce rule

A health check consumes one nonce, and its nonce stream stays locked until the check ends.

**Consumed.**
The coordinator records the nonce as used, on disk, before the request can reach the device.
The nonce is never offered again, whether the check is answered, cancelled or lost.

**Locked.**
The coordinator counts the nonce as used from the moment it sends the request, but the device keeps reporting it unused until it signs.
A replenishment landing in that window would hand the nonce back to the coordinator, which would then offer it to a session the device refuses.
So while a stream is locked the coordinator:

- never picks it for a signing session or another check, and doesn't count its nonces as available;
- ignores what the device reports for it;
- opens no new stream on that device, since a device short of slots makes room by evicting a stream and could evict the locked one.

Signing sessions lock their streams the same way.
A check's lock is released when the device answers, which also replenishes the stream, when the app cancels the check, or when the app restarts.
A device has one live check at a time, so a second check is refused until the first ends.
