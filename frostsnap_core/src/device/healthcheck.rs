use super::*;
use crate::{
    bitcoin_transaction::LocalSpk,
    message::health_check::{self, DeviceHealthCheck, HealthCheckRequest},
    tweak::{AppTweak, BitcoinBip32Path, NormalIndex},
    MasterAppkey,
};
use alloc::collections::BTreeSet;
use bitcoin::{
    absolute::LockTime,
    hashes::Hash as _,
    opcodes::all::OP_RETURN,
    script::Builder,
    sighash::{Prevouts, SighashCache, TapSighashType},
    transaction::Version,
    Amount, OutPoint, ScriptBuf, Sequence, Transaction, TxIn, TxOut, Witness,
};
use sha2::{Digest, Sha256};

const MESSAGE_PREFIX: &[u8] = b"frostsnap health check v0";

pub fn bip32_path() -> BitcoinBip32Path {
    BitcoinBip32Path::external(NormalIndex::ZERO)
}

pub fn app_tweak() -> AppTweak {
    AppTweak::Bitcoin(bip32_path())
}

/// What a health check signs: the `SIGHASH_DEFAULT` sighash of a BIP-322 `to_sign` transaction.
///
/// `to_sign` spends an output that can never exist on-chain: `to_spend` spends the null outpoint
/// and is not a valid coinbase (BIP-34 height 0), so no transaction with its txid can be mined.
/// The sighash commits to that outpoint, so a signature over it can never authorise a real spend.
///
/// Everything here is fixed by the device, never taken from the coordinator.
pub fn sighash(master_appkey: MasterAppkey, access_structure_id: AccessStructureId) -> [u8; 32] {
    let tag = Sha256::digest(b"BIP0322-signed-message");
    let message_hash: [u8; 32] = Sha256::new()
        .chain_update(tag)
        .chain_update(tag)
        .chain_update(MESSAGE_PREFIX)
        .chain_update(access_structure_id.0)
        .finalize()
        .into();

    let to_spend = Transaction {
        version: Version(0),
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint::null(),
            script_sig: Builder::new()
                .push_int(0)
                .push_slice(message_hash)
                .into_script(),
            sequence: Sequence(0),
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::ZERO,
            script_pubkey: LocalSpk {
                master_appkey,
                bip32_path: bip32_path(),
            }
            .spk(),
        }],
    };

    let to_sign = Transaction {
        version: Version(0),
        lock_time: LockTime::ZERO,
        input: vec![TxIn {
            previous_output: OutPoint {
                txid: to_spend.compute_txid(),
                vout: 0,
            },
            script_sig: ScriptBuf::new(),
            sequence: Sequence(0),
            witness: Witness::new(),
        }],
        output: vec![TxOut {
            value: Amount::ZERO,
            script_pubkey: Builder::new().push_opcode(OP_RETURN).into_script(),
        }],
    };

    SighashCache::new(&to_sign)
        .taproot_key_spend_signature_hash(
            0,
            &Prevouts::All(&to_spend.output),
            TapSighashType::Default,
        )
        .expect("one input with one prevout")
        .to_byte_array()
}

#[derive(Clone, Debug, PartialEq)]
pub struct HealthCheckPhase1 {
    request: HealthCheckRequest,
    parties: BTreeSet<ShareIndex>,
    encrypted_secret_share: EncryptedSecretShare,
    pub session_id: SignSessionId,
}

impl HealthCheckPhase1 {
    pub fn share_index(&self) -> ShareIndex {
        self.request.share_index
    }
}

impl<S: NonceStreamSlot + core::fmt::Debug> FrostSigner<S> {
    pub(super) fn recv_health_check_request(
        &mut self,
        request: HealthCheckRequest,
        message: &CoordinatorToDeviceMessage,
    ) -> MessageResult<Vec<DeviceSend>> {
        let invalid = |reason: &str| Error::signer_invalid_message(message, reason);
        let access_structure_ref = request.access_structure_ref;
        let key_id = access_structure_ref.key_id;

        if KeyId::from_rootkey(request.rootkey) != key_id {
            return Err(invalid("rootkey does not belong to the requested key"));
        }
        let key_data = self
            .keys
            .get(&key_id)
            .ok_or_else(|| invalid("device doesn't have that key"))?;
        if !matches!(key_data.purpose, KeyPurpose::Bitcoin(_)) {
            return Err(invalid("health checks are only for bitcoin keys"));
        }
        let access_structure = key_data
            .access_structures
            .get(&access_structure_ref.access_structure_id)
            .ok_or_else(|| invalid("device is not part of that access structure"))?;
        let encrypted_secret_share = *access_structure
            .shares
            .get(&request.share_index)
            .ok_or_else(|| invalid("device doesn't hold that share"))?;
        if self.nonce_slots.get(request.nonces.stream_id).is_none() {
            return Err(invalid("device doesn't have that nonce stream"));
        }

        let parties =
            health_check::health_check_parties(request.share_index, access_structure.threshold);
        let key_name = key_data.key_name.clone();
        let session_id = request.session_id();
        Ok(vec![DeviceSend::ToUser(Box::new(
            DeviceToUserMessage::HealthCheckRequest {
                key_name,
                phase: Box::new(HealthCheckPhase1 {
                    request,
                    parties,
                    encrypted_secret_share,
                    session_id,
                }),
            },
        ))])
    }

    pub fn health_check_ack(
        &mut self,
        phase: HealthCheckPhase1,
        symm_keygen: &mut impl DeviceSecretDerivation,
    ) -> Result<Vec<DeviceSend>, ActionError> {
        let HealthCheckPhase1 {
            request,
            parties,
            encrypted_secret_share,
            session_id,
        } = phase;

        let secret_share = encrypted_secret_share
            .decrypt(
                request.access_structure_ref,
                request.coord_share_decryption_contrib,
                symm_keygen,
            )
            .ok_or_else(|| {
                ActionError::StateInconsistent("couldn't decrypt secret share".into())
            })?;
        let app_paired_secret_share = Xpub::from_rootkey(PairedSecretShare::new_unchecked(
            secret_share,
            request.rootkey,
        ))
        .rootkey_to_master_appkey();
        let derived_xonly_key = app_tweak().derive_xonly_key(&app_paired_secret_share);

        let sighash = sighash(
            MasterAppkey::derive_from_rootkey(request.rootkey),
            request.access_structure_ref.access_structure_id,
        );

        let session = frost::new_without_nonce_generation::<sha2::Sha256>().party_sign_session(
            derived_xonly_key.public_key(),
            parties,
            request.agg_nonce,
            schnorr_fun::Message::raw(&sighash),
        );

        let (signature_shares, replenish_task) = self
            .nonce_slots
            .sign_guaranteeing_nonces_destroyed(
                session_id,
                request.nonces,
                [(derived_xonly_key, session)],
                symm_keygen,
                self.nonce_batch_size,
            )
            .map_err(|e| ActionError::StateInconsistent(e.to_string()))?;

        let signature_share = match signature_shares[..] {
            [share] => share,
            _ => {
                return Err(ActionError::StateInconsistent(
                    "cached reply for this session is not a health check".into(),
                ))
            }
        };

        let replenish_nonces = replenish_task.map(|mut task| {
            task.run_until_finished(symm_keygen);
            task.into_segment()
        });

        Ok(vec![DeviceSend::ToCoordinator(Box::new(
            DeviceToCoordinatorMessage::HealthCheck(DeviceHealthCheck::Share {
                session_id,
                signature_share,
                replenish_nonces,
            }),
        ))])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bitcoin::{Address, Network, Txid};
    use core::str::FromStr;

    fn bip322_message_hash(message: &[u8]) -> [u8; 32] {
        let tag = Sha256::digest(b"BIP0322-signed-message");
        Sha256::new()
            .chain_update(tag)
            .chain_update(tag)
            .chain_update(message)
            .finalize()
            .into()
    }

    fn bip322_transactions(message: &[u8], script_pubkey: ScriptBuf) -> (Transaction, Transaction) {
        let to_spend = Transaction {
            version: Version(0),
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint {
                    txid: Txid::all_zeros(),
                    vout: 0xFFFFFFFF,
                },
                script_sig: Builder::new()
                    .push_opcode(bitcoin::opcodes::OP_0)
                    .push_slice(bip322_message_hash(message))
                    .into_script(),
                sequence: Sequence(0),
                witness: Witness::new(),
            }],
            output: vec![TxOut {
                value: Amount::ZERO,
                script_pubkey,
            }],
        };
        let to_sign = Transaction {
            version: Version(0),
            lock_time: LockTime::ZERO,
            input: vec![TxIn {
                previous_output: OutPoint {
                    txid: to_spend.compute_txid(),
                    vout: 0,
                },
                script_sig: ScriptBuf::new(),
                sequence: Sequence(0),
                witness: Witness::new(),
            }],
            output: vec![TxOut {
                value: Amount::ZERO,
                script_pubkey: Builder::new().push_opcode(OP_RETURN).into_script(),
            }],
        };
        (to_spend, to_sign)
    }

    #[test]
    fn a_health_check_signs_a_bip322_to_sign() {
        let hex = |bytes: [u8; 32]| crate::hex::encode(&bytes);
        assert_eq!(
            hex(bip322_message_hash(b"")),
            "c90c269c4f8fcbe6880f72a721ddfbf1914268a794cbb21cfafee13770ae19f1"
        );
        assert_eq!(
            hex(bip322_message_hash(b"Hello World")),
            "f0eb03b1a75ac6d9847f55c624a99169b5dccba2a31f5b23bea77ba270de0a7a"
        );

        let spec_address = Address::from_str("bc1q9vza2e8x573nczrlzms0wvx3gsqjx7vavgkx0l")
            .unwrap()
            .require_network(Network::Bitcoin)
            .unwrap();
        let txids = |message: &[u8]| {
            let (to_spend, to_sign) = bip322_transactions(message, spec_address.script_pubkey());
            (
                to_spend.compute_txid().to_string(),
                to_sign.compute_txid().to_string(),
            )
        };
        assert_eq!(
            txids(b""),
            (
                "c5680aa69bb8d860bf82d4e9cd3504b55dde018de765a91bb566283c545a99a7".to_string(),
                "1e9654e951a5ba44c8604c4de6c67fd78a27e81dcadcfe1edf638ba3aaebaed6".to_string()
            )
        );
        assert_eq!(
            txids(b"Hello World"),
            (
                "b79d196740ad5217771c1098fc4a4b51e0535c32236c71f1ea4d61a2d603352b".to_string(),
                "88737ae86f2077145f93cc4b153ae9a1cb8d56afa511988c149c5c8c9d93bddf".to_string()
            )
        );

        let master_appkey = MasterAppkey::derive_from_rootkey(schnorr_fun::fun::G.normalize());
        let access_structure_id = AccessStructureId([7; 32]);
        let message = [MESSAGE_PREFIX, &access_structure_id.0[..]].concat();
        let (to_spend, to_sign) = bip322_transactions(
            &message,
            LocalSpk {
                master_appkey,
                bip32_path: bip32_path(),
            }
            .spk(),
        );
        let to_sign_sighash = SighashCache::new(&to_sign)
            .taproot_key_spend_signature_hash(
                0,
                &Prevouts::All(&to_spend.output),
                TapSighashType::Default,
            )
            .unwrap();

        assert_eq!(
            sighash(master_appkey, access_structure_id),
            to_sign_sighash.to_byte_array()
        );
    }
}
