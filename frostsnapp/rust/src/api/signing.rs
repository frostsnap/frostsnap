use super::signer_selection::SignerSelection;
use super::super_wallet::{PsbtValidationError, SuperWallet};
use super::{
    bitcoin::{Psbt, RTransaction, Transaction, TxOutInfo},
    broadcast::BehaviorBroadcast,
    coordinator::{AccessStructure, Coordinator},
};
use crate::{
    coordinator::FfiCoordinator,
    frb_generated::{RustAutoOpaque, StreamSink},
    sink_wrap::SinkWrap,
};
use anyhow::{anyhow, Result};
use bitcoin::hex::DisplayHex;
use flutter_rust_bridge::frb;
use frostsnap_coordinator::frostsnap_core::coordinator::{FrostCoordinator, StartSignError};
use frostsnap_coordinator::persist::Persisted;
pub use frostsnap_coordinator::signing::SigningState;
use frostsnap_coordinator::signing::{DispatcherCommand, SigningDispatcher};
pub use frostsnap_core::bitcoin_transaction::{ScopedTo, TransactionTemplate};
pub use frostsnap_core::coordinator::signing::{RemoteSignRandomness, RemoteSignSessionId};
pub use frostsnap_core::coordinator::ActiveSignSession;
pub use frostsnap_core::coordinator::{
    ParticipantBinonces, ParticipantSignatureShares, SignSessionProgress, StartSign,
};
use frostsnap_core::MasterAppkey;
pub use frostsnap_core::WireSignTask;
use frostsnap_core::{
    message::EncodedSignature, AccessStructureRef, DeviceId, KeyId, SignSessionId, SymmetricKey,
};
use frostsnapp_macros::broadcast_handle;
use std::collections::{BTreeSet, HashSet};
use std::sync::{mpsc::Sender, Arc, Mutex};
use tracing::{event, Level};

#[frb(mirror(RemoteSignSessionId), non_opaque)]
pub struct _RemoteSignSessionId(pub [u8; 32]);

#[frb(mirror(RemoteSignRandomness), non_opaque)]
pub struct _RemoteSignRandomness(pub [u8; 32]);

#[derive(Debug, Clone)]
#[frb(non_opaque)]
pub enum SigningDetails {
    Message {
        message: String,
    },
    Nostr {
        id: String,
        content: String,
        hash_bytes: String,
    },
    Transaction {
        transaction: Transaction,
    },
}

/// Build a `WireSignTask` for signing a bitcoin transaction without consuming the Dart `UnsignedTx`.
#[frb(sync)]
pub fn wire_sign_task_bitcoin_transaction(unsigned_tx: &UnsignedTx) -> WireSignTask {
    WireSignTask::BitcoinTransaction(unsigned_tx.template_tx().clone())
}

/// Build a `WireSignTask` for signing a plain test message.
#[frb(sync)]
pub fn wire_sign_task_test(message: String) -> WireSignTask {
    WireSignTask::Test { message }
}

/// A transaction is proposed once, so its txid names the proposal.
fn proposal_id(unsigned_tx: &UnsignedTx) -> RemoteSignSessionId {
    let txid = unsigned_tx.template_tx().txid();
    RemoteSignSessionId(bitcoin::hashes::Hash::to_byte_array(txid))
}

pub(crate) fn signing_details_for_key(
    sign_task: &WireSignTask,
    master_appkey: MasterAppkey,
) -> SigningDetails {
    match sign_task {
        WireSignTask::Test { message } => SigningDetails::Message {
            message: message.clone(),
        },
        WireSignTask::Nostr { event } => SigningDetails::Nostr {
            id: event.id.clone(),
            content: event.content.clone(),
            hash_bytes: event.hash_bytes.to_lower_hex_string(),
        },
        WireSignTask::BitcoinTransaction(tx_temp) => SigningDetails::Transaction {
            transaction: Transaction::from_template(&tx_temp.as_seen_by(master_appkey)),
        },
    }
}

pub(crate) fn validate_binonces(all_binonces: &[ParticipantBinonces]) -> Result<()> {
    let first = all_binonces
        .first()
        .ok_or_else(|| anyhow!("binonces cannot be empty"))?;
    let n_sigs = first.binonces.len();
    anyhow::ensure!(n_sigs > 0, "participant binonces cannot be empty");
    let mut seen_indices = BTreeSet::new();
    for entry in all_binonces {
        anyhow::ensure!(
            entry.binonces.len() == n_sigs,
            "mismatched binonce vector lengths across participants"
        );
        anyhow::ensure!(
            seen_indices.insert(entry.share_index),
            "duplicate share index in participant binonces"
        );
    }
    Ok(())
}

/// An outgoing Bitcoin transaction that has not been successfully broadcast.
///
/// May be signed or unsigned, but is guaranteed to have a signing session associated with it.
#[derive(Debug, Clone)]
#[frb]
pub struct UnbroadcastedTx {
    pub tx: Transaction,
    pub session_id: SignSessionId,
    /// Some for active (incomplete) sign sessions.
    pub active_session: Option<ActiveSignSession>,
}

impl UnbroadcastedTx {
    #[frb(sync)]
    pub fn is_signed(&self) -> bool {
        self.active_session.is_none()
    }
}

#[frb(mirror(SigningState), unignore)]
pub struct _SigningState {
    pub session_id: SignSessionId,
    pub got_shares: Vec<DeviceId>,
    pub needed_from: Vec<DeviceId>,
    pub finished_signatures: Option<Vec<EncodedSignature>>,
    pub aborted: Option<String>,
    pub connected_but_need_request: Vec<DeviceId>,
}

#[frb(mirror(ActiveSignSession), unignore)]
pub struct _ActiveSignSession {
    pub progress: Vec<SignSessionProgress>,
    pub init: StartSign,
    pub key_id: KeyId,
    pub sent_req_to_device: HashSet<DeviceId>,
}

pub trait ActiveSignSessionExt {
    #[frb(sync)]
    fn state(&self) -> SigningState;
    #[frb(sync)]
    fn access_structure_ref(&self) -> AccessStructureRef;
}

impl ActiveSignSessionExt for ActiveSignSession {
    #[frb(sync)]
    fn state(&self) -> SigningState {
        let session_id = self.session_id();
        let session_init = &self.init;
        let got_shares = self.received_from();
        let state = SigningState {
            session_id,
            got_shares: got_shares.into_iter().collect(),
            needed_from: session_init.local_nonces.keys().copied().collect(),
            finished_signatures: None,
            aborted: None,
            connected_but_need_request: Default::default(),
        };

        state
    }

    #[frb(sync)]
    fn access_structure_ref(&self) -> AccessStructureRef {
        ActiveSignSession::access_structure_ref(self)
    }
}

#[derive(Clone, Debug)]
pub struct UnsignedTx {
    /// The form that will be sent. Held unscoped because that is what goes on the wire, and
    /// there is deliberately no way back from a scoped one.
    ///
    /// Private so [`Self::new`] is the only way to get one, which is what makes its check an
    /// invariant rather than a habit of the two callers. It also leaves frb no accessor to
    /// generate, which it could not do for a second instantiation of a generic anyway.
    template_tx: TransactionTemplate,
    /// Whose transaction this is. Every question about ownership needs it.
    pub master_appkey: MasterAppkey,
}

impl UnsignedTx {
    /// Fails when no input belongs to `master_appkey`.
    ///
    /// Every reader below answers *for* that key without re-checking, so a template with
    /// nothing of its own would report a balance and a recipient list for a transaction the
    /// key has no part in. `TransactionTemplate::from_psbt` rejects a PSBT owned by none of
    /// the keys it was given, which is a weaker statement as soon as it is given more
    /// than one.
    #[frb(ignore)]
    pub(crate) fn new(
        template_tx: TransactionTemplate,
        master_appkey: MasterAppkey,
    ) -> Option<Self> {
        template_tx
            .as_seen_by(master_appkey)
            .has_any_inputs_to_sign()
            .then_some(Self {
                template_tx,
                master_appkey,
            })
    }

    #[frb(ignore)]
    pub(crate) fn from_psbt(
        psbt: &Psbt,
        master_appkey: MasterAppkey,
        signers: &mut SignerSelection,
    ) -> Result<Self, PsbtValidationError> {
        let template = TransactionTemplate::from_psbt(psbt, &[master_appkey])?;

        // Unreachable while one key goes in: `from_psbt` returning `Ok` already means that key
        // owns an input. It is the guard for the day more than one does.
        let unsigned_tx = Self::new(template, master_appkey).ok_or_else(|| {
            PsbtValidationError::Other("no input in this PSBT belongs to this key".into())
        })?;
        signers.require_nonces(unsigned_tx.owned_input_count());
        Ok(unsigned_tx)
    }

    /// This transaction as its own key sees it. Cheap enough for the handful of UI-rate
    /// reads below, and it keeps the sendable form the only one stored.
    #[frb(ignore)]
    fn scoped(&self) -> TransactionTemplate<ScopedTo> {
        self.template_tx.as_seen_by(self.master_appkey)
    }

    #[frb(ignore)]
    pub(crate) fn template_tx(&self) -> &TransactionTemplate {
        &self.template_tx
    }

    /// How many inputs this key signs, and so how many nonces each signer spends on it.
    #[frb(sync)]
    pub fn owned_input_count(&self) -> u32 {
        self.scoped().iter_our_inputs().count() as u32
    }

    /// Whether we alone can produce something broadcastable.
    ///
    /// `false` for a PSBT holding inputs that are not ours: our signatures go back into the
    /// PSBT for whoever else must sign, and offering to broadcast would produce a transaction
    /// the network rejects.
    #[frb(sync)]
    pub fn can_broadcast(&self) -> bool {
        self.scoped().owns_every_input()
    }

    #[frb(sync)]
    pub fn txid(&self) -> String {
        self.template_tx.txid().to_string()
    }

    #[frb(sync, type_64bit_int)]
    pub fn fee(&self) -> Option<u64> {
        self.template_tx.fee()
    }

    #[frb(sync)]
    pub fn feerate(&self) -> Option<f64> {
        self.scoped().feerate()
    }

    #[frb(sync)]
    pub fn details(&self) -> Transaction {
        Transaction::from_template(&self.scoped())
    }

    /// The transaction with these signatures witnessed onto the inputs they were produced for.
    ///
    /// Lives here rather than on `Transaction` because it needs the template, and only a
    /// transaction that came from a signing session has one. `signatures_by_input_index` on
    /// the scoped template stays the only thing deciding which signature belongs where.
    pub fn with_signatures(&self, signatures: Vec<EncodedSignature>) -> Result<RTransaction> {
        Ok(self.scoped().to_signed_rust_bitcoin_tx(&signatures)?)
    }

    /// `None` when the signatures cannot be placed — the list does not match the inputs this
    /// key owns, or the PSBT has fewer inputs than the template it was signed against.
    #[frb(sync)]
    pub fn attach_signatures_to_psbt(
        &self,
        signatures: Vec<EncodedSignature>,
        psbt: &Psbt,
    ) -> Option<Psbt> {
        match self.scoped().attach_signatures_to_psbt(&signatures, psbt) {
            Ok(psbt) => Some(psbt),
            Err(e) => {
                event!(Level::ERROR, error = e.to_string(), "couldn't sign PSBT");
                None
            }
        }
    }

    #[frb(sync)]
    pub fn complete(&self, signatures: Vec<EncodedSignature>) -> Result<SignedTx> {
        Ok(SignedTx {
            signed_tx: self.scoped().to_signed_rust_bitcoin_tx(&signatures)?,
            unsigned_tx: self.clone(),
        })
    }

    /// Takes no key: which key this is about is a property of the transaction, not of the
    /// question, and a parameter would let a caller ask about one it is not for.
    #[frb(sync)]
    /// Takes no network: an address is a rendering, and rendering belongs to whoever displays.
    pub fn effect(&self) -> Result<EffectOfTx> {
        let scoped = self.scoped();
        let fee = self
            .template_tx
            .fee()
            .ok_or(anyhow!("invalid transaction"))?;

        let foreign_outputs = self
            .details()
            .recipients()
            .into_iter()
            .filter(|output| !output.is_mine)
            .collect();

        Ok(EffectOfTx {
            net_value: scoped.our_net_value(),
            fee,
            feerate: scoped.feerate(),
            foreign_outputs,
        })
    }
}

#[derive(Debug, Clone)]
pub struct SignedTx {
    pub signed_tx: RTransaction,
    pub unsigned_tx: UnsignedTx,
}

impl SignedTx {
    #[frb(sync)]
    pub fn txid(&self) -> String {
        self.signed_tx.compute_txid().to_string()
    }

    #[frb(sync)]
    pub fn effect(&self) -> Result<EffectOfTx> {
        self.unsigned_tx.effect()
    }
}

/// A signing session that is over, and what came out of it.
///
/// One value from one lookup: a transaction and the signatures that completed it cannot be
/// fetched separately and then disagree about which session they came from.
#[derive(Debug, Clone)]
pub struct FinishedSigning {
    pub unsigned_tx: UnsignedTx,
    pub signatures: Vec<EncodedSignature>,
}

broadcast_handle! { pub struct SigningStateBcast(pub BehaviorBroadcast<SigningState>); }

pub(crate) struct RemoteSigningContext {
    remote_sign_session_id: RemoteSignSessionId,
    all_binonces: Vec<ParticipantBinonces>,
    randomness: RemoteSignRandomness,
}

/// One signing session in flight.
///
/// Dropping this ends the session, so hold it for as long as you watch [`Self::sub_state`] and
/// release it when you are done with the session rather than leaving that to the garbage
/// collector.
pub struct SigningSessionHandle {
    coordinator: Arc<Mutex<Persisted<FrostCoordinator>>>,
    db: Arc<Mutex<rusqlite::Connection>>,
    /// `None` once cancelled. Requests and [`Self::cancel`] take `&mut self`, so frb's
    /// `RustAutoOpaque` write lock keeps a request from persisting a sign request after `cancel`
    /// returns.
    commands: Option<Sender<DispatcherCommand>>,
    state: BehaviorBroadcast<SigningState>,
    session_id: SignSessionId,
    key_id: KeyId,
    /// `None` for local signing, `Some` for remote signing (carries round-scoped binonces and
    /// blinding randomness so `request_device_sign` has a single uniform signature).
    remote: Option<RemoteSigningContext>,
}

impl SigningSessionHandle {
    #[frb(sync)]
    pub fn sub_state(&self) -> SigningStateBcast {
        SigningStateBcast::new(self.state.clone())
    }

    #[frb(sync)]
    pub fn session_id(&self) -> SignSessionId {
        self.session_id
    }

    #[frb(sync)]
    pub fn key_id(&self) -> KeyId {
        self.key_id
    }

    /// Fails once this handle is cancelled or its session has been aborted or has finished.
    #[frb(sync)]
    pub fn request_device_sign(
        &mut self,
        device_id: DeviceId,
        encryption_key: SymmetricKey,
    ) -> Result<()> {
        let ended = || anyhow!("this signing session has ended");
        // The only ends from outside this handle are a global cancel and finishing, and both
        // happen under `coordinator`. Holding it until the request is queued keeps a request out
        // of core once its session has ended, and enforces the `coordinator -> db` lock order.
        let mut coordinator = self.coordinator.lock().unwrap();
        let commands = self.commands.as_ref().ok_or_else(ended)?;
        if self.state.latest().is_some_and(|state| {
            state.aborted.is_some()
                || state.finished_signatures.is_some()
                || (self.remote.is_some()
                    && !state.needed_from.is_empty()
                    && state
                        .needed_from
                        .iter()
                        .all(|target| state.got_shares.contains(target)))
        }) {
            return Err(ended());
        }

        let sign_req = match &self.remote {
            None => {
                // A finished session leaves core before its dispatcher hears that it finished,
                // and core panics on a session or device it doesn't have.
                let session = coordinator
                    .active_signing_sessions_by_ssid()
                    .get(&self.session_id)
                    .ok_or_else(ended)?;
                if !session.init.local_nonces.contains_key(&device_id) {
                    return Err(anyhow!("that device is not part of this signing session"));
                }
                coordinator.staged_mutate(&mut self.db.lock().unwrap(), |coordinator| {
                    Ok(coordinator.request_device_sign(self.session_id, device_id, encryption_key))
                })?
            }
            Some(ctx) => {
                coordinator.staged_mutate(&mut self.db.lock().unwrap(), |coordinator| {
                    let result = coordinator.sign_with_nonce_reservation(
                        ctx.remote_sign_session_id,
                        device_id,
                        &ctx.all_binonces,
                        &ctx.randomness,
                        encryption_key,
                    );
                    if let Err(error) = &result {
                        release_unusable_reservation(
                            coordinator,
                            ctx.remote_sign_session_id,
                            device_id,
                            error,
                        );
                    }
                    Ok(result)
                })??
            }
        };
        commands
            .send(DispatcherCommand::SendSignRequest(Box::new(sign_req)))
            .map_err(|_| ended())
    }

    /// Aborts this session and sends Cancel to every device; later requests through this handle
    /// fail. The session stays in the coordinator to be resumed;
    /// `Coordinator::cancel_sign_session` drops it.
    #[frb(sync)]
    pub fn cancel(&mut self) {
        if let Some(commands) = self.commands.take() {
            // An error means the dispatcher is already gone, which is what was asked for.
            let _ = commands.send(DispatcherCommand::Cancel);
        }
    }
}

/// Releases a device's reservation once the confirmed round has shown it can never be used: the
/// round left out the device's nonces, or they were already spent. Holding it would only keep the
/// device's nonce stream busy.
pub(crate) fn release_unusable_reservation(
    coordinator: &mut FrostCoordinator,
    id: RemoteSignSessionId,
    device_id: DeviceId,
    error: &StartSignError,
) {
    if matches!(
        error,
        StartSignError::ReservationNotInSession | StartSignError::ReservationNoncesSpent
    ) {
        coordinator.cancel_remote_sign_device(id, device_id);
    }
}

impl SigningSessionHandle {
    pub(crate) fn install(
        ffi: &FfiCoordinator,
        mut dispatcher: SigningDispatcher,
        commands: Sender<DispatcherCommand>,
        state: BehaviorBroadcast<SigningState>,
        remote: Option<RemoteSigningContext>,
    ) -> Self {
        let handle = Self {
            coordinator: ffi.coordinator.clone(),
            db: ffi.db.clone(),
            commands: Some(commands),
            state,
            session_id: dispatcher.session_id,
            key_id: dispatcher.key_id,
            remote,
        };
        dispatcher.emit_state();
        ffi.start_protocol(dispatcher);
        handle
    }

    #[cfg(test)]
    pub(crate) fn install_remote_for_test(
        ffi: &FfiCoordinator,
        dispatcher: SigningDispatcher,
        commands: Sender<DispatcherCommand>,
        state: BehaviorBroadcast<SigningState>,
        remote_sign_session_id: RemoteSignSessionId,
        randomness: RemoteSignRandomness,
    ) -> Self {
        Self::install(
            ffi,
            dispatcher,
            commands,
            state,
            Some(RemoteSigningContext {
                remote_sign_session_id,
                all_binonces: vec![],
                randomness,
            }),
        )
    }
}

impl Coordinator {
    pub fn start_signing(
        &self,
        access_structure_ref: AccessStructureRef,
        devices: Vec<DeviceId>,
        message: String,
    ) -> Result<SigningSessionHandle> {
        self.start_signing_task(
            access_structure_ref,
            devices.into_iter().collect(),
            WireSignTask::Test { message },
        )
    }

    /// Borrows rather than takes: frb disposes the Dart handle for a value it moves, and the
    /// caller still needs this one — the same transaction answers for the review screen and
    /// receives the signatures when they arrive.
    pub fn start_signing_tx(
        &self,
        access_structure_ref: AccessStructureRef,
        unsigned_tx: &UnsignedTx,
        devices: Vec<DeviceId>,
    ) -> Result<SigningSessionHandle> {
        self.start_signing_task(
            access_structure_ref,
            devices.into_iter().collect(),
            WireSignTask::BitcoinTransaction(unsigned_tx.template_tx.clone()),
        )
    }

    fn start_signing_task(
        &self,
        access_structure_ref: AccessStructureRef,
        devices: BTreeSet<DeviceId>,
        task: WireSignTask,
    ) -> Result<SigningSessionHandle> {
        let mut coordinator = self.0.coordinator.lock().unwrap();
        let session_id =
            coordinator.staged_mutate(&mut self.0.db.lock().unwrap(), |coordinator| {
                Ok(coordinator.start_sign(
                    access_structure_ref,
                    task,
                    &devices,
                    &mut rand::thread_rng(),
                )?)
            })?;
        let key_id = access_structure_ref.key_id;
        let state = BehaviorBroadcast::empty();
        let (dispatcher, commands) = SigningDispatcher::new(
            devices,
            key_id,
            session_id,
            Box::new(self.0.with_signing_signal(key_id, state.clone())),
        );
        drop(coordinator);
        Ok(SigningSessionHandle::install(
            &self.0, dispatcher, commands, state, None,
        ))
    }

    #[frb(sync)]
    pub fn signer_selection(&self, access_structure: &AccessStructure) -> SignerSelection {
        SignerSelection::new(self.0.signers(access_structure))
    }

    pub fn try_restore_signing_session(
        &self,
        session_id: SignSessionId,
    ) -> Result<SigningSessionHandle> {
        let coordinator = self.0.coordinator.lock().unwrap();
        let session = coordinator
            .active_signing_sessions_by_ssid()
            .get(&session_id)
            .ok_or(anyhow!("this signing session no longer exists"))?;
        let state = BehaviorBroadcast::empty();
        let (dispatcher, commands) = SigningDispatcher::restore_signing_session(
            session,
            Box::new(self.0.with_signing_signal(session.key_id, state.clone())),
        );
        // Installed before releasing `coordinator`: a share or signature the worker takes in
        // after the snapshot above must reach this dispatcher, not an empty stack.
        let handle = SigningSessionHandle::install(&self.0, dispatcher, commands, state, None);
        drop(coordinator);
        Ok(handle)
    }

    /// Install a `SigningDispatcher` for a remote signing session and return a handle bound to it.
    ///
    /// Borrows `all_binonces` via `RustAutoOpaque` so Dart handles stay valid across retries.
    pub fn sub_remote_sign_session(
        &self,
        remote_sign_session_id: RemoteSignSessionId,
        all_binonces: Vec<RustAutoOpaque<ParticipantBinonces>>,
        randomness: RemoteSignRandomness,
        targets: Vec<DeviceId>,
        got_signatures: Vec<DeviceId>,
    ) -> Result<SigningSessionHandle> {
        anyhow::ensure!(!targets.is_empty(), "targets cannot be empty");
        let binonces: Vec<ParticipantBinonces> = all_binonces
            .iter()
            .map(|b| b.blocking_read().clone())
            .collect();
        validate_binonces(&binonces)?;

        let (access_structure_ref, sign_task) = {
            let coordinator = self.0.coordinator.lock().unwrap();
            let mut iter = coordinator.remote_sign_sessions_by_id(remote_sign_session_id);
            let (_, session) = iter
                .next()
                .ok_or_else(|| anyhow!("no reservation exists for this id"))?;
            (session.access_structure_ref, session.sign_task.clone())
        };

        let session_id = frostsnap_core::message::GroupSignReq::from_binonces(
            sign_task,
            access_structure_ref.access_structure_id,
            &binonces,
            &randomness,
        )?
        .session_id();

        let targets_set: BTreeSet<DeviceId> = targets.into_iter().collect();
        let got_signatures_set: BTreeSet<DeviceId> = got_signatures.into_iter().collect();
        let key_id = access_structure_ref.key_id;
        let state = BehaviorBroadcast::empty();
        let (dispatcher, commands) = SigningDispatcher::new_remote(
            targets_set,
            key_id,
            session_id,
            got_signatures_set,
            Box::new(self.0.with_signing_signal(key_id, state.clone())),
        );
        // `coordinator` is already released before `install` acquires `ui_stack`,
        // matching `start_signing_task` and avoiding any lock-order inversion.
        let handle = SigningSessionHandle::install(
            &self.0,
            dispatcher,
            commands,
            state,
            Some(RemoteSigningContext {
                remote_sign_session_id,
                all_binonces: binonces,
                randomness,
            }),
        );
        Ok(handle)
    }

    #[frb(sync)]
    pub fn nonces_available(&self, id: DeviceId) -> u32 {
        self.0.nonces_available(id)
    }

    #[frb(sync)]
    pub fn active_signing_session(&self, session_id: SignSessionId) -> Option<ActiveSignSession> {
        self.0
            .inner()
            .active_signing_sessions_by_ssid()
            .get(&session_id)
            .cloned()
    }

    /// What a finished session produced, as `master_appkey` sees it.
    ///
    /// The signatures are durable state here, not something a screen can only learn by
    /// watching a stream — which is why a session reopened after signing had none: it
    /// subscribes to nothing, correctly, and was reading stream state for a stored fact.
    ///
    /// `None` when there is no finished session with that id, or it was not signing a bitcoin
    /// transaction.
    #[frb(sync)]
    pub fn finished_signing_for_session(
        &self,
        session_id: SignSessionId,
        master_appkey: MasterAppkey,
    ) -> Option<FinishedSigning> {
        let coord = self.0.inner();
        let session = coord.finished_signing_sessions().get(&session_id)?;
        match &session.init.group_request.sign_task {
            WireSignTask::BitcoinTransaction(tx_temp) => {
                // A session with no signatures has not finished anything. Returning it would
                // hand a screen an empty list that reads as "ready to broadcast" and fails at
                // the count check, which is the failure this whole plan is about.
                if session.signatures.is_empty() {
                    return None;
                }
                Some(FinishedSigning {
                    unsigned_tx: UnsignedTx::new(tx_temp.clone(), master_appkey)?,
                    signatures: session.signatures.clone(),
                })
            }
            _ => None,
        }
    }

    /// The transaction an in-flight session is signing, as `master_appkey` sees it.
    ///
    /// A session reopened from its id recovers this the same way it recovers its devices and
    /// access structure: from the session. The alternative is the transaction on screen
    /// carrying the template, which is what made `Transaction` two types at once.
    ///
    /// Looks in finished sessions as well as active ones: a transaction waiting to be
    /// broadcast has a session that is over, and that screen needs the transaction most of
    /// all — it is the only state that can broadcast.
    ///
    /// `None` means there is no such session either way, or it is not signing a bitcoin
    /// transaction. Missing data, not a mode — a session can end or be forgotten between a
    /// caller's check and this call.
    #[frb(sync)]
    pub fn unsigned_tx_for_session(
        &self,
        session_id: SignSessionId,
        master_appkey: MasterAppkey,
    ) -> Option<UnsignedTx> {
        let coord = self.0.inner();
        let sign_task = coord
            .active_signing_sessions_by_ssid()
            .get(&session_id)
            .map(|session| session.init.group_request.sign_task.clone())
            .or_else(|| {
                coord
                    .finished_signing_sessions()
                    .get(&session_id)
                    .map(|session| session.init.group_request.sign_task.clone())
            })?;
        match sign_task {
            WireSignTask::BitcoinTransaction(tx_temp) => UnsignedTx::new(tx_temp, master_appkey),
            _ => None,
        }
    }

    #[frb(sync)]
    pub fn active_signing_sessions(&self, key_id: KeyId) -> Vec<ActiveSignSession> {
        self.0
            .inner()
            .active_signing_sessions()
            .filter(|session| session.key_id == key_id)
            .collect()
    }

    #[frb(sync)]
    pub fn unbroadcasted_txs(
        &self,
        s_wallet: &SuperWallet,
        master_appkey: MasterAppkey,
    ) -> Vec<UnbroadcastedTx> {
        let key_id = master_appkey.key_id();
        let coord = self.0.inner();

        let s_wallet = &mut *s_wallet.inner.lock().unwrap();
        let canonical_txids = s_wallet
            .list_transactions(master_appkey)
            .into_iter()
            .map(|tx| tx.txid)
            .collect::<HashSet<bitcoin::Txid>>();

        let unsigned_txs = coord
            .active_signing_sessions()
            .filter(|session| session.key_id == key_id)
            .filter_map(|session| {
                let sign_task = &session.init.group_request.sign_task;
                match sign_task {
                    WireSignTask::BitcoinTransaction(tx_temp) => {
                        let tx = Transaction::from_template(&tx_temp.as_seen_by(master_appkey));
                        let session_id = session.session_id();
                        Some(UnbroadcastedTx {
                            tx,
                            session_id,
                            active_session: Some(session),
                        })
                    }
                    _ => None,
                }
            });

        let unbroadcasted_txs = coord
            .finished_signing_sessions()
            .iter()
            .filter(|(_, session)| session.key_id == key_id)
            .filter_map(
                |(&session_id, session)| match &session.init.group_request.sign_task {
                    WireSignTask::BitcoinTransaction(tx_temp) => {
                        // Showing an unbroadcastable transaction is worse than omitting it:
                        // its witnesses would be on inputs that did not produce them.
                        let tx = match Transaction::signed_from_template(
                            &tx_temp.as_seen_by(master_appkey),
                            &session.signatures,
                        ) {
                            Ok(tx) => tx,
                            Err(e) => {
                                event!(
                                    Level::ERROR,
                                    session = session_id.to_string(),
                                    error = e.to_string(),
                                    "signatures don't match the transaction they signed"
                                );
                                return None;
                            }
                        };
                        Some(UnbroadcastedTx {
                            tx,
                            session_id,
                            active_session: None,
                        })
                    }
                    _ => None,
                },
            );

        unsigned_txs
            .chain(unbroadcasted_txs)
            .filter(move |uncanonical_tx| {
                let txid = uncanonical_tx.tx.raw_txid();
                !canonical_txids.contains(&txid)
            })
            .collect()
    }

    pub fn cancel_sign_session(&self, ssid: SignSessionId) -> Result<()> {
        self.0.cancel_sign_session(ssid)
    }

    pub fn forget_finished_sign_session(&self, ssid: SignSessionId) -> Result<()> {
        self.0.forget_finished_sign_session(ssid)
    }

    pub fn sub_signing_session_signals(&self, key_id: KeyId, sink: StreamSink<()>) {
        self.0.sub_signing_session_signals(key_id, SinkWrap(sink))
    }

    /// Reserve nonces for a remote signing offer. Borrows `sign_task` so the Dart opaque handle
    /// stays valid across multiple device reservations (#640), and locks `coordinator` before `db`
    /// (#652).
    pub fn reserve_nonces(
        &self,
        id: RemoteSignSessionId,
        access_structure_ref: AccessStructureRef,
        sign_task: &WireSignTask,
        device_id: DeviceId,
    ) -> Result<ParticipantBinonces> {
        let mut coordinator = self.0.coordinator.lock().unwrap();
        let mut db = self.0.db.lock().unwrap();
        coordinator.staged_mutate(&mut *db, |coordinator| {
            let offer = coordinator.offer_to_sign(
                id,
                access_structure_ref,
                sign_task.clone(),
                device_id,
            )?;
            Ok(offer.participant_binonces)
        })
    }

    /// How many nonces each device needs to offer on `sign_task` with this key: one per item the
    /// task signs, such as each of our inputs in a transaction. An offer takes them all from one
    /// stream, so a device can offer only when its best free stream holds this many.
    #[frb(sync)]
    pub fn nonces_needed(&self, key_id: KeyId, sign_task: &WireSignTask) -> Result<u32> {
        let coordinator = self.0.coordinator.lock().unwrap();
        let key = coordinator
            .get_frost_key(key_id)
            .ok_or_else(|| anyhow!("this app doesn't have the wallet's key"))?;
        let checked = sign_task
            .clone()
            .check(key.complete_key.master_appkey, key.purpose)?;
        Ok(checked.sign_items().len().try_into()?)
    }

    pub fn cancel_remote_sign_session(&self, id: RemoteSignSessionId) -> Result<()> {
        let mut coordinator = self.0.coordinator.lock().unwrap();
        let mut db = self.0.db.lock().unwrap();
        coordinator.staged_mutate(&mut *db, |coordinator| {
            coordinator.cancel_remote_sign_session(id);
            Ok(())
        })
    }

    /// Releases one device's reservation for `id`, leaving the other devices' offers in place.
    pub fn cancel_remote_sign_device(
        &self,
        id: RemoteSignSessionId,
        device_id: DeviceId,
    ) -> Result<()> {
        let mut coordinator = self.0.coordinator.lock().unwrap();
        let mut db = self.0.db.lock().unwrap();
        coordinator.staged_mutate(&mut *db, |coordinator| {
            coordinator.cancel_remote_sign_device(id, device_id);
            Ok(())
        })
    }

    /// Holds the change index and coins of a transaction we're about to propose for remote
    /// signing, from before anyone offers to sign it. The hold is written before the call
    /// returns, so the wallet's next send already finds the coins held.
    #[frb(sync)]
    pub fn propose_remote_sign(
        &self,
        access_structure_ref: AccessStructureRef,
        unsigned_tx: &UnsignedTx,
    ) -> Result<()> {
        let id = proposal_id(unsigned_tx);
        let task = WireSignTask::BitcoinTransaction(unsigned_tx.template_tx().clone());
        let mut coordinator = self.0.coordinator.lock().unwrap();
        let mut db = self.0.db.lock().unwrap();
        coordinator.staged_mutate(&mut *db, |coordinator| {
            coordinator.propose_remote_sign(id, access_structure_ref, task);
            Ok(())
        })
    }

    /// Ends the draft mark of our proposal of `unsigned_tx` just before its request goes out.
    /// From then on the request may reach a relay even if the app dies or the send seems to fail,
    /// so the proposal keeps holding its coins until the request is cancelled or the transaction
    /// is out. Startup lets go only of proposals still marked as drafts.
    #[frb(sync)]
    pub fn start_publishing_remote_proposal(&self, unsigned_tx: &UnsignedTx) -> Result<()> {
        let id = proposal_id(unsigned_tx);
        let mut coordinator = self.0.coordinator.lock().unwrap();
        let mut db = self.0.db.lock().unwrap();
        coordinator.staged_mutate(&mut *db, |coordinator| {
            coordinator.start_publishing_remote_proposal(id);
            Ok(())
        })
    }

    /// Lets go of our proposal of `unsigned_tx` when its request never went out. An offer we
    /// made on someone else's request for the same transaction keeps its reservation.
    #[frb(sync)]
    pub fn forget_remote_proposal(&self, unsigned_tx: &UnsignedTx) -> Result<()> {
        let id = proposal_id(unsigned_tx);
        let mut coordinator = self.0.coordinator.lock().unwrap();
        let mut db = self.0.db.lock().unwrap();
        coordinator.staged_mutate(&mut *db, |coordinator| {
            coordinator.forget_remote_proposal(id);
            Ok(())
        })
    }

    /// Frees everything held for remote signing of `sign_task`: our proposal of the
    /// transaction and our reservations for it. Used when the request is cancelled, abandoned
    /// or broadcast.
    pub fn forget_remote_signing_for_task(&self, sign_task: &WireSignTask) -> Result<()> {
        let mut coordinator = self.0.coordinator.lock().unwrap();
        let mut db = self.0.db.lock().unwrap();
        coordinator.staged_mutate(&mut *db, |coordinator| {
            if let WireSignTask::BitcoinTransaction(template) = sign_task {
                coordinator.forget_remote_signing_for_tx(template.txid());
            }
            Ok(())
        })
    }

    /// The devices that still hold a reservation for `id`.
    #[frb(sync)]
    pub fn remote_sign_devices(&self, id: RemoteSignSessionId) -> Vec<DeviceId> {
        self.0
            .coordinator
            .lock()
            .unwrap()
            .remote_sign_sessions_by_id(id)
            .map(|(device_id, _)| device_id)
            .collect()
    }

    /// Returns every completed signature share cached under this `RemoteSignSessionId`, paired with
    /// the device that produced it.
    #[frb(sync)]
    pub fn get_completed_signature_shares(
        &self,
        id: RemoteSignSessionId,
    ) -> Vec<(DeviceId, ParticipantSignatureShares)> {
        self.0
            .coordinator
            .lock()
            .unwrap()
            .get_completed_signature_shares(id)
            .into_iter()
            .collect()
    }

    /// Borrows `all_binonces` so Dart handles stay alive across checks, validates binonce shape
    /// before entering core, and threads `randomness` for blinded session matching.
    #[frb(sync)]
    pub fn can_sign_with_nonce_reservation(
        &self,
        all_binonces: Vec<RustAutoOpaque<ParticipantBinonces>>,
        randomness: RemoteSignRandomness,
        id: RemoteSignSessionId,
        device_id: DeviceId,
    ) -> bool {
        let binonces: Vec<ParticipantBinonces> = all_binonces
            .iter()
            .map(|b| b.blocking_read().clone())
            .collect();
        if validate_binonces(&binonces).is_err() {
            return false;
        }
        self.0
            .coordinator
            .lock()
            .unwrap()
            .can_sign_with_nonce_reservation(&binonces, &randomness, id, device_id)
    }

    /// Whether one of our devices already signed `id`, or began to, in a round other than the
    /// one `all_binonces` and `randomness` describe. That round's nonces are spent, so this
    /// round can't finish with the device's share.
    #[frb(sync)]
    pub fn signed_another_round(
        &self,
        id: RemoteSignSessionId,
        all_binonces: Vec<RustAutoOpaque<ParticipantBinonces>>,
        randomness: RemoteSignRandomness,
    ) -> bool {
        let binonces: Vec<ParticipantBinonces> = all_binonces
            .iter()
            .map(|b| b.blocking_read().clone())
            .collect();
        self.0
            .coordinator
            .lock()
            .unwrap()
            .signed_another_round(id, &binonces, &randomness)
    }
}

#[derive(Clone, Debug)]
#[frb(type_64bit_int)]
pub struct EffectOfTx {
    pub net_value: i64,
    pub fee: u64,
    pub feerate: Option<f64>,
    /// One entry per output that is not ours, gross. `TxOutInfo::address` already answers
    /// `Option`, so a script with no address form is a row the caller renders rather than a
    /// panic — and one entry per output means two payments to one address stay two rows.
    pub foreign_outputs: Vec<TxOutInfo>,
}
