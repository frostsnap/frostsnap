use super::signer_selection::SignerSelection;
use super::super_wallet::{CoordSuperWallet, PsbtValidationError, SuperWallet};
use super::{
    bitcoin::{Psbt, RTransaction, Transaction, TxOutInfo},
    broadcast::BehaviorBroadcast,
    coordinator::{AccessStructure, Coordinator},
};
use crate::{coordinator::FfiCoordinator, frb_generated::StreamSink, sink_wrap::SinkWrap};
use anyhow::{anyhow, Result};
use flutter_rust_bridge::frb;
use frostsnap_coordinator::frostsnap_core::coordinator::FrostCoordinator;
use frostsnap_coordinator::persist::Persisted;
pub use frostsnap_coordinator::signing::SigningState;
use frostsnap_coordinator::signing::{DispatcherCommand, SigningDispatcher};
pub use frostsnap_core::bitcoin_transaction::{ScopedTo, TransactionTemplate};
pub use frostsnap_core::coordinator::ActiveSignSession;
pub use frostsnap_core::coordinator::{SignSessionProgress, StartSign};
use frostsnap_core::MasterAppkey;
use frostsnap_core::{
    message::EncodedSignature, AccessStructureRef, DeviceId, KeyId, SignSessionId, SymmetricKey,
    WireSignTask,
};
use frostsnapp_macros::broadcast_handle;
use std::collections::{BTreeSet, HashSet};
use std::sync::{mpsc::Sender, Arc, Mutex, MutexGuard};
use tracing::{event, Level};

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
            needed_from: session_init.nonces.keys().copied().collect(),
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

    /// Read through `wallet`, which refuses a PSBT that spends one of its frozen coins.
    #[frb(ignore)]
    pub(crate) fn from_psbt(
        psbt: &Psbt,
        master_appkey: MasterAppkey,
        wallet: &mut CoordSuperWallet,
        signers: &mut SignerSelection,
    ) -> Result<Self, PsbtValidationError> {
        let template = wallet.template_from_psbt(psbt, master_appkey)?;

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
        // of core once its session has ended.
        let mut coordinator = self.coordinator.lock().unwrap();
        let commands = self.commands.as_ref().ok_or_else(ended)?;
        if self
            .state
            .latest()
            .is_some_and(|state| state.aborted.is_some() || state.finished_signatures.is_some())
        {
            return Err(ended());
        }
        // A finished session leaves core before its dispatcher hears that it finished, and core
        // panics on a session or device it doesn't have.
        let session = coordinator
            .active_signing_sessions_by_ssid()
            .get(&self.session_id)
            .ok_or_else(ended)?;
        if !session.init.nonces.contains_key(&device_id) {
            return Err(anyhow!("that device is not part of this signing session"));
        }
        let sign_req = coordinator.staged_mutate(&mut self.db.lock().unwrap(), |coordinator| {
            Ok(coordinator.request_device_sign(self.session_id, device_id, encryption_key))
        })?;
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

impl SigningSessionHandle {
    pub(crate) fn install(
        ffi: &FfiCoordinator,
        mut dispatcher: SigningDispatcher,
        commands: Sender<DispatcherCommand>,
        state: BehaviorBroadcast<SigningState>,
    ) -> Self {
        let handle = Self {
            coordinator: ffi.coordinator.clone(),
            db: ffi.db.clone(),
            commands: Some(commands),
            state,
            session_id: dispatcher.session_id,
            key_id: dispatcher.key_id,
        };
        dispatcher.emit_state();
        ffi.start_protocol(dispatcher);
        handle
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
            || Ok(()),
        )
    }

    /// Borrows rather than takes, because frb disposes the Dart handle for a moved value and the
    /// caller still needs this transaction for the review screen and for attaching signatures.
    ///
    /// Refuses to start when the transaction spends a frozen coin of `super_wallet` or conflicts
    /// with a canonical wallet transaction whose outputs include a frozen coin (see
    /// [`refuse_frozen_inputs`]). Once the devices have the transaction, nothing else stands
    /// between the freeze and a signature. A session already started is not stopped by a later
    /// freeze. Also refuses a `super_wallet` that does not track the transaction's key, because
    /// its frozen coins say nothing about this key's transactions.
    pub fn start_signing_tx(
        &self,
        access_structure_ref: AccessStructureRef,
        unsigned_tx: &UnsignedTx,
        super_wallet: &SuperWallet,
        devices: Vec<DeviceId>,
    ) -> Result<SigningSessionHandle> {
        self.start_signing_unfrozen(
            access_structure_ref,
            devices.into_iter().collect(),
            WireSignTask::BitcoinTransaction(unsigned_tx.template_tx.clone()),
            || refuse_frozen_inputs(super_wallet.inner.lock().unwrap(), unsigned_tx),
        )
    }

    /// [`Self::start_signing_task`] for a transaction that must not spend a frozen coin.
    ///
    /// The only thing `check` can return is an [`UnfrozenInputs`], made only by
    /// [`refuse_frozen_inputs`] and holding the wallet lock that check ran under. It is kept until
    /// the session is staged, so no freeze can land between the check and the start. The type,
    /// not a convention, is what keeps it.
    ///
    /// Takes `coordinator`, then the wallet, then `db`.
    fn start_signing_unfrozen<'w>(
        &self,
        access_structure_ref: AccessStructureRef,
        devices: BTreeSet<DeviceId>,
        task: WireSignTask,
        check: impl FnOnce() -> Result<UnfrozenInputs<'w>>,
    ) -> Result<SigningSessionHandle> {
        self.start_signing_task(access_structure_ref, devices, task, check)
    }

    /// `check` runs once `coordinator` is held, and what it returns is held until the session is
    /// staged.
    fn start_signing_task<Held>(
        &self,
        access_structure_ref: AccessStructureRef,
        devices: BTreeSet<DeviceId>,
        task: WireSignTask,
        check: impl FnOnce() -> Result<Held>,
    ) -> Result<SigningSessionHandle> {
        let mut coordinator = self.0.coordinator.lock().unwrap();
        let held = check()?;
        let session_id =
            coordinator.staged_mutate(&mut self.0.db.lock().unwrap(), |coordinator| {
                Ok(coordinator.start_sign(
                    access_structure_ref,
                    task,
                    &devices,
                    &mut rand::thread_rng(),
                )?)
            })?;
        drop(held);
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
            &self.0, dispatcher, commands, state,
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
        let handle = SigningSessionHandle::install(&self.0, dispatcher, commands, state);
        drop(coordinator);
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

/// Proof that a transaction spends no frozen coin and replaces no wallet transaction paying a
/// frozen coin, holding the wallet lock that keeps the check valid.
///
/// Only [`refuse_frozen_inputs`] creates this proof from the guard it checked under, and the start
/// behind [`Coordinator::start_signing_tx`] accepts nothing else, so a signing start cannot
/// release the wallet lock between the check and staging the session.
pub(crate) struct UnfrozenInputs<'w>(#[allow(dead_code)] MutexGuard<'w, CoordSuperWallet>);

/// Runs the signing-start freeze check under the wallet lock, refusing any transaction that spends
/// a frozen coin of `wallet` or conflicts with a canonical wallet transaction paying a frozen
/// coin. The error names the coin the way the coin list shows the coin, and when nothing is frozen
/// the guard is returned inside the proof so the lock outlives the check.
///
/// First it refuses a `wallet` that does not track the transaction's key. Frozen coins are kept
/// per wallet, so another wallet's set says nothing about this key's coins.
pub(crate) fn refuse_frozen_inputs<'w>(
    wallet: MutexGuard<'w, CoordSuperWallet>,
    unsigned_tx: &UnsignedTx,
) -> Result<UnfrozenInputs<'w>> {
    if !wallet.tracks_key(unsigned_tx.master_appkey) {
        return Err(anyhow!("This transaction does not spend from this wallet."));
    }
    if let Some(frozen) = wallet.frozen_input(&unsigned_tx.template_tx) {
        event!(
            Level::DEBUG,
            outpoint = frozen.outpoint.to_string(),
            "refusing to sign a transaction that spends a frozen coin"
        );
        return Err(anyhow!(
            "This transaction spends the frozen coin of {frozen}. To sign this \
             transaction, unfreeze the coin on the Coins page."
        ));
    }
    if let Some(frozen) = wallet.frozen_replaced_coin(&unsigned_tx.template_tx) {
        event!(
            Level::DEBUG,
            outpoint = frozen.outpoint.to_string(),
            "refusing to sign a replacement that would end a coin's freeze"
        );
        return Err(anyhow!(
            "This transaction would replace a transaction that pays the frozen coin of {frozen}, \
             ending the freeze. To sign this transaction, unfreeze the coin on the Coins page."
        ));
    }
    Ok(UnfrozenInputs(wallet))
}

#[cfg(test)]
mod test {
    use super::{refuse_frozen_inputs, CoordSuperWallet, SuperWallet, UnsignedTx};
    use crate::api::coordinator::Coordinator;
    use crate::coordinator::FfiCoordinator;
    use crate::test_signer::TestSigner;
    use crate::test_wallet::{TestWallet, NETWORK};
    use anyhow::Result;
    use bitcoin::OutPoint;
    use frostsnap_coordinator::bitcoin::fee_bump::TxSource;
    use frostsnap_coordinator::{DesktopSerial, Sink, UsbSerialManager};
    use frostsnap_core::{AccessStructureId, AccessStructureRef, KeyId, SignSessionId};
    use rusqlite::hooks::Action;
    use std::sync::{mpsc, Arc, Mutex};
    use std::time::{Duration, Instant};

    /// Long enough for a start on another thread to take whatever it takes before it blocks.
    const SETTLE: Duration = Duration::from_millis(200);

    /// How long a start on another thread gets to take the wallet before the test gives up.
    const TAKE_WALLET_TIMEOUT: Duration = Duration::from_secs(10);

    /// Never started, so no port is ever polled.
    fn coordinator() -> Coordinator {
        Coordinator(
            FfiCoordinator::new(
                Arc::new(Mutex::new(rusqlite::Connection::open_in_memory().unwrap())),
                UsbSerialManager::new(Box::new(DesktopSerial)),
                None,
            )
            .unwrap(),
        )
    }

    fn unsigned_tx_spending(w: &TestWallet, coin: OutPoint) -> UnsignedTx {
        w.super_wallet
            .psbt_to_unsigned_tx(
                &w.psbt_spending(coin, 3, 500_000),
                w.master_appkey,
                &mut TestWallet::no_signers(),
            )
            .unwrap()
    }

    /// Made up, so a start that gets as far as staging fails there.
    fn made_up_access_structure(w: &TestWallet) -> AccessStructureRef {
        AccessStructureRef {
            key_id: w.master_appkey.key_id(),
            access_structure_id: AccessStructureId([0; 32]),
        }
    }

    /// `start_signing_tx` hands the devices nothing until this passes. The transaction was checked
    /// when it was built, but a coin it spends can be frozen before signing starts.
    #[test]
    fn signing_does_not_start_on_a_coin_frozen_since_the_transaction_was_built() {
        let w = TestWallet::new();
        let coin = w.fund(3, 500_000);
        let unsigned_tx = unsigned_tx_spending(&w, coin);
        let check = |w: &TestWallet| {
            refuse_frozen_inputs(w.super_wallet.inner.lock().unwrap(), &unsigned_tx).map(drop)
        };
        check(&w).expect("nothing is frozen yet");

        w.set_frozen(coin, true);
        let err = check(&w).expect_err("the coin it spends is frozen now");
        assert!(
            err.to_string()
                .starts_with("This transaction spends the frozen coin of 500,000 sats at "),
            "got: {err}"
        );
    }

    /// The whole start through its entry point: a transaction spending a coin frozen since it
    /// was built is refused before anything is staged, so no session exists to sign it.
    #[test]
    fn a_refused_signing_start_stages_no_session() {
        let coordinator = coordinator();
        let w = TestWallet::new();
        let coin = w.fund(3, 500_000);
        let unsigned_tx = unsigned_tx_spending(&w, coin);
        w.set_frozen(coin, true);

        let err = coordinator
            .start_signing_tx(
                // The refusal comes before the access structure is ever looked up.
                made_up_access_structure(&w),
                &unsigned_tx,
                &w.super_wallet,
                vec![],
            )
            .err()
            .expect("the coin it spends is frozen");
        assert!(
            err.to_string()
                .starts_with("This transaction spends the frozen coin of 500,000 sats at "),
            "got: {err}"
        );
        assert_eq!(coordinator.0.inner().active_signing_sessions().count(), 0);
    }

    /// A wallet that does not track the transaction's key keeps a different set of frozen coins,
    /// so its answer would mean nothing. The start refuses it before asking.
    #[test]
    fn a_signing_start_refuses_a_wallet_that_does_not_track_the_key() {
        let coordinator = coordinator();
        let w = TestWallet::new();
        let other = TestWallet::new();
        let unsigned_tx = unsigned_tx_spending(&w, w.fund(3, 500_000));

        let err = coordinator
            .start_signing_tx(
                made_up_access_structure(&w),
                &unsigned_tx,
                &other.super_wallet,
                vec![],
            )
            .err()
            .expect("the wallet does not track the key");
        assert_eq!(
            err.to_string(),
            "This transaction does not spend from this wallet."
        );
        assert_eq!(coordinator.0.inner().active_signing_sessions().count(), 0);
    }

    /// Whether `wallet` gets locked by another thread within [`TAKE_WALLET_TIMEOUT`].
    fn locked_soon(wallet: &Mutex<CoordSuperWallet>) -> bool {
        let deadline = Instant::now() + TAKE_WALLET_TIMEOUT;
        while wallet.try_lock().is_ok() {
            if Instant::now() > deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        true
    }

    /// Records, at each write to the coordinator's database, whether `wallet` is locked then.
    /// The writer is the thread holding it, which `try_lock` reports as locked.
    fn wallet_at_each_db_write(
        coordinator: &Coordinator,
        wallet: Arc<Mutex<CoordSuperWallet>>,
    ) -> Arc<Mutex<Vec<bool>>> {
        let seen = Arc::new(Mutex::new(vec![]));
        let record = seen.clone();
        let hook = move |_: Action, _: &str, _: &str, _: i64| {
            record.lock().unwrap().push(wallet.try_lock().is_err());
        };
        coordinator.0.db.lock().unwrap().update_hook(Some(hook));
        seen
    }

    /// Records, at each signing signal for `key_id`, whether `wallet` is free then. A start sends
    /// the first one as it installs its session.
    fn wallet_at_each_signal(
        coordinator: &Coordinator,
        key_id: KeyId,
        wallet: Arc<Mutex<CoordSuperWallet>>,
    ) -> Arc<Mutex<Vec<bool>>> {
        let seen = Arc::new(Mutex::new(vec![]));
        let record = seen.clone();
        let sink = ().inspect(move |_| record.lock().unwrap().push(wallet.try_lock().is_ok()));
        coordinator.0.sub_signing_session_signals(key_id, sink);
        // Subscribing signals once straight away, before any start.
        seen.lock().unwrap().clear();
        seen
    }

    /// What a start running on another thread did with the wallet while this one held first
    /// `coordinator`, then `db`.
    struct Observed {
        free_while_waiting_for_coordinator: bool,
        held_while_waiting_for_db: bool,
        started: Result<SignSessionId>,
    }

    /// Asserts nothing: it lets go of every guard and joins the start before returning, so a
    /// failing check cannot leave the start blocked on a lock the test holds.
    fn start_between_locks(
        signer: &TestSigner,
        super_wallet: &SuperWallet,
        unsigned_tx: &UnsignedTx,
    ) -> Observed {
        let wallet = &super_wallet.inner;
        let coordinator = &signer.coordinator;
        let held_coordinator = coordinator.0.coordinator.lock().unwrap();
        let held_db = coordinator.0.db.lock().unwrap();
        let (started_tx, started) = mpsc::channel();
        std::thread::scope(|s| {
            let start = s.spawn(move || {
                started_tx.send(()).unwrap();
                let devices = vec![signer.device_id];
                let asr = signer.access_structure_ref;
                let handle = coordinator.start_signing_tx(asr, unsigned_tx, super_wallet, devices);
                handle.map(|handle| handle.session_id())
            });
            started.recv().unwrap();
            // A start that took the wallet before `coordinator` would hold it from here on.
            std::thread::sleep(SETTLE);
            let free_while_waiting_for_coordinator = wallet.try_lock().is_ok();
            drop(held_coordinator);
            // After the check the start waits for `db`, which this thread holds, so a start that
            // keeps the wallet keeps it from then on.
            let held_while_waiting_for_db = locked_soon(wallet) && {
                std::thread::sleep(SETTLE);
                wallet.try_lock().is_err()
            };
            drop(held_db);
            Observed {
                free_while_waiting_for_coordinator,
                held_while_waiting_for_db,
                started: start.join().unwrap(),
            }
        })
    }

    /// A start takes the wallet only once `coordinator` is held, keeps it while it waits for
    /// `db` and while it writes the session there, and lets go of it before it installs the
    /// session. That is the coordinator, wallet, db order, with no gap between the check and the
    /// written session for a freeze to land in, and no wallet held across the install.
    #[test]
    fn a_signing_start_holds_the_wallet_from_the_check_until_the_session_is_written() {
        let signer = TestSigner::new(NETWORK);
        let w = TestWallet::with_key(signer.master_appkey);
        let unsigned_tx = unsigned_tx_spending(&w, w.fund(3, 500_000));
        let wallet = &w.super_wallet.inner;
        let at_db_writes = wallet_at_each_db_write(&signer.coordinator, wallet.clone());
        let key_id = signer.master_appkey.key_id();
        let at_signals = wallet_at_each_signal(&signer.coordinator, key_id, wallet.clone());

        let observed = start_between_locks(&signer, &w.super_wallet, &unsigned_tx);

        assert!(
            observed.free_while_waiting_for_coordinator,
            "took the wallet before coordinator"
        );
        assert!(
            observed.held_while_waiting_for_db,
            "did not hold the wallet while waiting for db"
        );
        let session_id = observed.started.expect("core accepts the session");
        let staged = signer
            .coordinator
            .0
            .inner()
            .active_signing_sessions_by_ssid()
            .contains_key(&session_id);
        assert!(staged, "the session is staged");
        let at_db_writes = at_db_writes.lock().unwrap().clone();
        assert!(
            !at_db_writes.is_empty() && at_db_writes.iter().all(|held| *held),
            "let go of the wallet before writing the session: {at_db_writes:?}"
        );
        let at_signals = at_signals.lock().unwrap().clone();
        assert!(
            !at_signals.is_empty() && at_signals.iter().all(|free| *free),
            "held the wallet while installing the session: {at_signals:?}"
        );
    }

    /// A wallet loaded afresh tracks a key only once something reads it, and a PSBT can be the
    /// first thing that does. Reading one starts tracking its key, or the signing start that
    /// follows would refuse a valid PSBT as one that does not spend from this wallet.
    #[test]
    fn a_psbt_read_by_a_freshly_loaded_wallet_can_start_signing() {
        let signer = TestSigner::new(NETWORK);
        let mut w = TestWallet::with_key(signer.master_appkey);
        let coin = w.fund(3, 500_000);
        let psbt = w.psbt_spending(coin, 3, 500_000);
        w.reload();
        let tracked = |w: &TestWallet| {
            w.super_wallet
                .inner
                .lock()
                .unwrap()
                .tracks_key(signer.master_appkey)
        };
        assert!(!tracked(&w), "nothing has read the key since the reload");

        let unsigned_tx = w
            .super_wallet
            .psbt_to_unsigned_tx(&psbt, signer.master_appkey, &mut TestWallet::no_signers())
            .unwrap();
        let started = signer.coordinator.start_signing_tx(
            signer.access_structure_ref,
            &unsigned_tx,
            &w.super_wallet,
            vec![signer.device_id],
        );
        assert!(started.is_ok(), "got: {:?}", started.err());
    }

    /// A replacement committed before the original's change was frozen must still be refused when
    /// signing starts, naming the frozen coin and staging no session.
    #[test]
    fn signing_does_not_start_on_a_fee_bump_whose_original_pays_a_frozen_coin() {
        let coordinator = coordinator();
        let w = TestWallet::new();
        let coin = w.fund(3, 500_000);
        let original = w.broadcast_spend(coin, 0, 399_500, 100_000);
        let change = OutPoint::new(original, 0);
        let replacement = {
            let mut wallet = w.super_wallet.inner.lock().unwrap();
            let plan = wallet
                .plan_increase_fee(w.master_appkey, original, 10.0, None, TxSource::Send)
                .unwrap();
            let template = wallet.commit_fee_bump(&plan, []).unwrap();
            UnsignedTx::new(template, w.master_appkey).unwrap()
        };
        let check = |w: &TestWallet| {
            refuse_frozen_inputs(w.super_wallet.inner.lock().unwrap(), &replacement).map(drop)
        };
        check(&w).expect("nothing is frozen yet");

        w.set_frozen(change, true);
        let err = check(&w).expect_err("the original's change is frozen now");
        assert!(
            err.to_string().starts_with(
                "This transaction would replace a transaction that pays the frozen coin of \
                 399,500 sats at "
            ),
            "got: {err}"
        );
        assert!(
            err.to_string()
                .ends_with("To sign this transaction, unfreeze the coin on the Coins page."),
            "got: {err}"
        );

        let start_err = coordinator
            .start_signing_tx(
                made_up_access_structure(&w),
                &replacement,
                &w.super_wallet,
                vec![],
            )
            .err()
            .expect("starting a replacement that ends a freeze must fail");
        assert_eq!(start_err.to_string(), err.to_string());
        assert_eq!(coordinator.0.inner().active_signing_sessions().count(), 0);

        w.set_frozen(change, false);
        check(&w).expect("the replacement passes once the coin is unfrozen");
    }

    /// An RBF PSBT imported from another wallet before a freeze must also be refused when signing
    /// starts, and a frozen coin paid by a pending descendant of the replaced transaction counts
    /// as well.
    #[test]
    fn signing_does_not_start_on_an_rbf_psbt_replacing_a_frozen_coin_or_descendant() {
        let w = TestWallet::new();
        let coin = w.fund(3, 500_000);
        let original = w.broadcast_spend(coin, 0, 399_500, 100_000);
        let orig_change = OutPoint::new(original, 0);
        let child = w.broadcast_spend(orig_change, 1, 299_000, 100_000);
        let child_change = OutPoint::new(child, 0);
        let replacement = unsigned_tx_spending(&w, coin);
        let check = |w: &TestWallet| {
            refuse_frozen_inputs(w.super_wallet.inner.lock().unwrap(), &replacement).map(drop)
        };
        check(&w).expect("nothing is frozen yet");

        w.set_frozen(child_change, true);
        let err = check(&w).expect_err("replacing the original drops the child and its freeze");
        assert!(
            err.to_string().starts_with(
                "This transaction would replace a transaction that pays the frozen coin of \
                 299,000 sats at "
            ),
            "got: {err}"
        );

        w.set_frozen(child_change, false);
        check(&w).expect("the replacement passes once the descendant's coin is unfrozen");
    }

    /// Re-signing the exact transaction that already pays a frozen coin keeps the same txid and
    /// does not replace that coin.
    #[test]
    fn signing_allows_the_same_transaction_when_its_output_is_frozen() {
        let w = TestWallet::new();
        let coin = w.fund(3, 500_000);
        let unsigned_tx = unsigned_tx_spending(&w, coin);
        let tx = unsigned_tx.template_tx.to_rust_bitcoin_tx();
        let output = OutPoint::new(tx.compute_txid(), 0);
        w.super_wallet.inner.lock().unwrap().broadcast_success(tx);
        w.set_frozen(output, true);

        refuse_frozen_inputs(w.super_wallet.inner.lock().unwrap(), &unsigned_tx)
            .expect("the same transaction does not replace itself");
    }
}
