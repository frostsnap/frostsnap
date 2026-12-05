use super::signing::*;
use super::*;
use crate::message::EncodedSignature;
use crate::nonce_stream::CoordNonceStreamState;
use crate::sign_task::SignTaskError;
use crate::DeviceId;
use core::fmt;
use schnorr_fun::frost::{self, SignatureShare};
use schnorr_fun::Schnorr;
use sha2::Sha256;

// ============================================================================
// State
// ============================================================================

#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    pub(super) remote_sign_sessions: BTreeMap<(RemoteSignSessionId, DeviceId), RemoteSignSession>,
    /// Transactions this coordinator proposed for remote signing, keyed by the proposal's id.
    /// A proposal holds its change index and coins from the moment it's built, before anyone
    /// offers to sign it.
    pub(super) remote_proposals: BTreeMap<RemoteSignSessionId, RemoteProposal>,
    /// Proposals whose signing request hasn't started to go out, which only the composer that
    /// built them could still send. Every other proposal's request may have reached a relay,
    /// including one from a build that kept no drafts, so its hold stays until the request is
    /// cancelled or the transaction is out.
    pub(super) draft_proposals: BTreeSet<RemoteSignSessionId>,
}

/// A transaction this coordinator asked the group to sign.
#[derive(Debug, Clone, PartialEq, bincode::Encode, bincode::Decode)]
pub struct RemoteProposal {
    pub access_structure_ref: AccessStructureRef,
    pub sign_task: crate::WireSignTask,
}

impl State {
    pub fn apply_mutation(
        &mut self,
        mutation: RemoteSigningMutation,
    ) -> Option<RemoteSigningMutation> {
        match mutation {
            RemoteSigningMutation::NewRemoteSignSession {
                id,
                device_id,
                ref session,
            } => {
                self.remote_sign_sessions
                    .insert((id, device_id), session.clone());
            }
            RemoteSigningMutation::UseRemoteSignSession {
                id,
                device_id,
                ref sign_session_id,
                ref active,
            } => {
                let session = self.remote_sign_sessions.get_mut(&(id, device_id))?;
                if !matches!(session.status, RemoteSignStatus::Open) {
                    return None;
                }
                session.status = RemoteSignStatus::Used {
                    sign_session_id: *sign_session_id,
                    active: active.clone(),
                };
            }
            RemoteSigningMutation::CompleteSigning {
                id,
                device_id,
                ref shares,
            } => {
                let session = self.remote_sign_sessions.get_mut(&(id, device_id))?;
                let sign_session_id = match &session.status {
                    RemoteSignStatus::Used {
                        sign_session_id, ..
                    } => *sign_session_id,
                    _ => return None,
                };
                session.status = RemoteSignStatus::Completed {
                    sign_session_id,
                    shares: shares.clone(),
                };
            }
            RemoteSigningMutation::CancelRemoteSignSession { id } => {
                let before = self.remote_sign_sessions.len();
                self.remote_sign_sessions.retain(|(rid, _), _| *rid != id);
                // Cancels also arrive for requests we never offered on. Logging those would
                // leave rows tied to no key, which no key deletion ever prunes.
                if self.remote_sign_sessions.len() == before {
                    return None;
                }
            }
            RemoteSigningMutation::CancelRemoteSignDevice { id, device_id } => {
                self.remote_sign_sessions.remove(&(id, device_id))?;
            }
            RemoteSigningMutation::NewRemoteProposal { id, ref proposal } => {
                if self.remote_proposals.get(&id) == Some(proposal) {
                    return None;
                }
                self.remote_proposals.insert(id, proposal.clone());
            }
            RemoteSigningMutation::ForgetRemoteProposal { id } => {
                self.remote_proposals.remove(&id)?;
                self.draft_proposals.remove(&id);
            }
            RemoteSigningMutation::PublishingRemoteProposal { id } => {
                if !self.draft_proposals.remove(&id) {
                    return None;
                }
            }
            RemoteSigningMutation::DraftRemoteProposal { id } => {
                if !self.remote_proposals.contains_key(&id) || !self.draft_proposals.insert(id) {
                    return None;
                }
            }
        }
        Some(mutation)
    }

    /// The `ConsumeNonces` that spends the nonces an `Open` reservation holds for its device.
    pub(crate) fn reservation_consumption(
        &self,
        id: RemoteSignSessionId,
        device_id: DeviceId,
    ) -> Option<super::SigningMutation> {
        let session = self.remote_sign_sessions.get(&(id, device_id))?;
        if !matches!(session.status, RemoteSignStatus::Open) {
            return None;
        }
        Some(super::SigningMutation::ConsumeNonces {
            device_id,
            stream_id: session.nonce_state.stream_id,
            up_to_but_not_including: session
                .nonce_state
                .index
                .checked_add(session.binonces.len() as u32)?,
        })
    }

    pub fn all_used_nonce_streams(&self) -> BTreeSet<crate::nonce_stream::NonceStreamId> {
        self.remote_sign_sessions
            .values()
            // A completed session's nonces were consumed when it was used, so its stream is free.
            .filter(|r| !matches!(r.status, RemoteSignStatus::Completed { .. }))
            .map(|r| r.nonce_state.stream_id)
            .collect()
    }

    /// Drop every session whose `key_id` matches. Every mutation of these sessions is tied to
    /// the key, so apps prune them from the log on `DeleteKey`; dropping them here keeps the
    /// live coordinator equal to a replay. Exposed nonces are already consumed by the untied
    /// `ConsumeNonces` emitted when the sign request was built, so nothing is lost.
    pub fn clear_up_key_deletion(&mut self, key_id: crate::KeyId) {
        self.remote_sign_sessions
            .retain(|_, session| session.access_structure_ref.key_id != key_id);
        self.remote_proposals
            .retain(|_, proposal| proposal.access_structure_ref.key_id != key_id);
        let remote_proposals = &self.remote_proposals;
        self.draft_proposals
            .retain(|id| remote_proposals.contains_key(id));
    }

    /// Every sign task this coordinator holds for remote signing: the ones it offered to sign
    /// and the ones it proposed.
    pub(super) fn sign_tasks(&self) -> impl Iterator<Item = &crate::WireSignTask> + '_ {
        self.remote_sign_sessions
            .values()
            .map(|session| &session.sign_task)
            .chain(self.remote_proposals.values().map(|p| &p.sign_task))
    }
}

// ============================================================================
// Mutations
// ============================================================================

#[derive(Debug, Clone, PartialEq, bincode::Encode, bincode::Decode, frostsnap_macros::Kind)]
pub enum RemoteSigningMutation {
    /// A new reservation with binonces has been created for a single device.
    /// Status starts as `Open`.
    NewRemoteSignSession {
        id: RemoteSignSessionId,
        device_id: DeviceId,
        session: RemoteSignSession,
    },
    /// The device sign request has been emitted. Status `Open` → `Used`, and
    /// the FROST verification context (`ActiveSignSession`) + `SignSessionId`
    /// are stored on the session so that:
    ///   * a subsequent retry of `sign_with_nonce_reservation` can reproduce
    ///     the same `RequestDeviceSign` without rebuilding state;
    ///   * an inbound signature share can be verified even across app restarts.
    UseRemoteSignSession {
        id: RemoteSignSessionId,
        device_id: DeviceId,
        sign_session_id: SignSessionId,
        active: ActiveSignSession,
    },
    /// Device returned its signature share. Status `Used` →
    /// `Completed { sign_session_id, shares }`. The nonces were already consumed by the
    /// `ConsumeNonces` emitted when the sign request was built.
    CompleteSigning {
        id: RemoteSignSessionId,
        device_id: DeviceId,
        shares: ParticipantSignatureShares,
    },
    /// Remove every entry matching `id`. Nonces of a `Used` entry were consumed by the
    /// `ConsumeNonces` emitted when its sign request was built; an `Open` entry never exposed
    /// any, so its reservation is simply released.
    CancelRemoteSignSession { id: RemoteSignSessionId },
    /// Remove one device's entry, the same way [`Self::CancelRemoteSignSession`] removes every
    /// device's entry, so a device whose offer failed or was declined frees its nonce stream
    /// without touching the other devices' offers.
    CancelRemoteSignDevice {
        id: RemoteSignSessionId,
        device_id: DeviceId,
    },
    /// This coordinator proposed a transaction for remote signing.
    NewRemoteProposal {
        id: RemoteSignSessionId,
        proposal: RemoteProposal,
    },
    /// The proposal was cancelled, broadcast or abandoned, so it holds nothing anymore.
    ForgetRemoteProposal { id: RemoteSignSessionId },
    /// The proposal's signing request is about to go out, so the proposal is no longer a draft.
    PublishingRemoteProposal { id: RemoteSignSessionId },
    /// A proposal just built, whose signing request hasn't started to go out.
    DraftRemoteProposal { id: RemoteSignSessionId },
}

impl RemoteSigningMutation {
    pub fn tied_to_key(&self, coord: &super::FrostCoordinator) -> Option<crate::KeyId> {
        match self {
            RemoteSigningMutation::NewRemoteSignSession { session, .. } => {
                Some(session.access_structure_ref.key_id)
            }
            RemoteSigningMutation::UseRemoteSignSession { active, .. } => Some(active.key_id),
            RemoteSigningMutation::CompleteSigning { id, device_id, .. } => coord
                .remote_signing
                .remote_sign_sessions
                .get(&(*id, *device_id))
                .map(|s| s.access_structure_ref.key_id),
            RemoteSigningMutation::CancelRemoteSignSession { id } => coord
                .remote_signing
                .remote_sign_sessions
                .iter()
                .find(|((sid, _), _)| sid == id)
                .map(|(_, s)| s.access_structure_ref.key_id),
            RemoteSigningMutation::CancelRemoteSignDevice { id, device_id } => coord
                .remote_signing
                .remote_sign_sessions
                .get(&(*id, *device_id))
                .map(|s| s.access_structure_ref.key_id),
            RemoteSigningMutation::NewRemoteProposal { proposal, .. } => {
                Some(proposal.access_structure_ref.key_id)
            }
            RemoteSigningMutation::ForgetRemoteProposal { id }
            | RemoteSigningMutation::PublishingRemoteProposal { id }
            | RemoteSigningMutation::DraftRemoteProposal { id } => coord
                .remote_signing
                .remote_proposals
                .get(id)
                .map(|p| p.access_structure_ref.key_id),
        }
    }
}

/// Identifier for a remote signing session, chosen by the caller (for example the id of the
/// sign request it answers).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RemoteSignSessionId(pub [u8; 32]);

crate::impl_display_debug_serialize! {
    fn to_bytes(value: &RemoteSignSessionId) -> [u8;32] {
        value.0
    }
}

crate::impl_fromstr_deserialize! {
    name => "remote sign session id",
    fn from_bytes(bytes: [u8;32]) -> RemoteSignSessionId {
        RemoteSignSessionId(bytes)
    }
}

impl RemoteSignSessionId {
    pub fn new(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn from_binonces(binonces: &[schnorr_fun::binonce::Nonce]) -> Self {
        use sha2::{Digest, Sha256};
        let bytes = bincode::encode_to_vec(binonces, bincode::config::standard())
            .expect("binonce encoding can't fail");
        Self(Sha256::new().chain_update(bytes).finalize().into())
    }
}

/// A remote signing session for a single local device. Persisted; carries
/// enough state across all three lifecycle phases to rebuild a
/// `RequestDeviceSign` (retry) or verify an incoming signature share even
/// after a restart.
///
/// The fields `access_structure_ref` and `sign_task` are committed at
/// `offer_to_sign` time and are immutable for the life of the session. Any
/// subsequent `offer_to_sign` for the same `(RemoteSignSessionId, DeviceId)`
/// must re-supply matching values — otherwise the coordinator rejects the
/// call with `StartSignError::ConflictingRemoteSignSession`. That lets later
/// calls (`sign_with_nonce_reservation`, `recv_remote_signature_share`,
/// `clear_up_key_deletion`) act on the session without the caller
/// re-specifying context that's already known at offer time.
#[derive(Debug, Clone, PartialEq, bincode::Encode, bincode::Decode)]
pub struct RemoteSignSession {
    pub access_structure_ref: AccessStructureRef,
    pub sign_task: crate::WireSignTask,
    pub binonces: Vec<schnorr_fun::binonce::Nonce>,
    pub nonce_state: CoordNonceStreamState,
    pub status: RemoteSignStatus,
}

#[allow(clippy::large_enum_variant)]
#[derive(Debug, Clone, PartialEq, bincode::Encode, bincode::Decode)]
pub enum RemoteSignStatus {
    /// Reservation created. Its nonce stream is held back from other signing sessions, but
    /// the binonces were never handed to the device.
    Open,
    /// Sign request emitted to the device. Carries the FROST verification
    /// context and session id.
    Used {
        sign_session_id: SignSessionId,
        active: ActiveSignSession,
    },
    /// Signature share received and cached; local_nonces have been consumed.
    Completed {
        sign_session_id: SignSessionId,
        shares: ParticipantSignatureShares,
    },
}

/// True when `all_binonces` carries exactly the binonces `session` reserved, under the share
/// index of `device_id`. Signing against any other set would spend the reserved nonces on a
/// share that can never verify.
fn binonces_include_reservation(
    access_structure: &CoordAccessStructure,
    device_id: DeviceId,
    session: &RemoteSignSession,
    all_binonces: &[ParticipantBinonces],
) -> bool {
    let Some(share_index) = access_structure
        .device_to_share_indicies()
        .get(&device_id)
        .copied()
    else {
        return false;
    };
    all_binonces
        .iter()
        .any(|p| p.share_index == share_index && p.binonces == session.binonces)
}

/// Result of `offer_to_sign`.
#[derive(Debug, Clone)]
pub struct SignOffer {
    pub id: RemoteSignSessionId,
    pub device_id: DeviceId,
    pub participant_binonces: ParticipantBinonces,
}

impl FrostCoordinator {
    /// Reserve binonces for a remote signing session. The `(access_structure_ref, sign_task)`
    /// pair is committed at this point — the resulting row can only be used to sign that
    /// exact task under that exact access structure. If a session already exists for
    /// `(id, device_id)`:
    ///   * matching `access_structure_ref` + `sign_task` → returns idempotently (same binonces).
    ///   * any mismatch → `StartSignError::ConflictingRemoteSignSession`.
    ///
    /// The number of binonces to reserve is derived from the sign task — one
    /// per sig-hash item. `sign_task` is also checked against the key's
    /// purpose and master appkey up front so invalid tasks fail here rather
    /// than at sign time.
    pub fn offer_to_sign(
        &mut self,
        id: RemoteSignSessionId,
        access_structure_ref: AccessStructureRef,
        sign_task: crate::WireSignTask,
        device_id: DeviceId,
    ) -> Result<SignOffer, StartSignError> {
        let access_structure = self
            .get_access_structure(access_structure_ref)
            .ok_or(StartSignError::NoSuchAccessStructure)?;
        let share_index = *access_structure
            .device_to_share_indicies()
            .get(&device_id)
            .ok_or(StartSignError::DeviceNotPartOfKey { device_id })?;

        let key_data =
            self.keys
                .get(&access_structure_ref.key_id)
                .ok_or(StartSignError::UnknownKey {
                    key_id: access_structure_ref.key_id,
                })?;
        let checked = sign_task
            .clone()
            .check(key_data.complete_key.master_appkey, key_data.purpose)
            .map_err(StartSignError::SignTask)?;
        let n_signatures = checked.sign_items().len();

        if let Some(existing) = self
            .remote_signing
            .remote_sign_sessions
            .get(&(id, device_id))
        {
            if existing.access_structure_ref != access_structure_ref
                || existing.sign_task != sign_task
            {
                return Err(StartSignError::ConflictingRemoteSignSession);
            }
            return Ok(SignOffer {
                id,
                device_id,
                participant_binonces: ParticipantBinonces {
                    share_index,
                    binonces: existing.binonces.clone(),
                },
            });
        }

        let local_nonces_map = self
            .nonce_cache
            .new_signing_session(
                &[device_id].into_iter().collect(),
                n_signatures,
                &self.all_used_nonce_streams(),
            )
            .map_err(StartSignError::NotEnoughNoncesForDevice)?;

        let nonce_sub_segment = local_nonces_map
            .into_values()
            .next()
            .expect("we asked for one");
        let binonces: Vec<schnorr_fun::binonce::Nonce> =
            nonce_sub_segment.segment.nonces.iter().copied().collect();

        let session = RemoteSignSession {
            access_structure_ref,
            sign_task,
            binonces: binonces.clone(),
            nonce_state: nonce_sub_segment.coord_nonce_state(),
            status: RemoteSignStatus::Open,
        };

        self.mutate(Mutation::RemoteSigning(
            RemoteSigningMutation::NewRemoteSignSession {
                id,
                device_id,
                session,
            },
        ));

        Ok(SignOffer {
            id,
            device_id,
            participant_binonces: ParticipantBinonces {
                share_index,
                binonces,
            },
        })
    }

    /// True while the nonce stream still starts at the reservation, so none of its nonces
    /// have gone to the device. A log cut off between `ConsumeNonces` and
    /// `UseRemoteSignSession` leaves an `Open` reservation whose nonces are already spent.
    fn reserved_nonces_unspent(&self, device_id: DeviceId, session: &RemoteSignSession) -> bool {
        self.nonce_cache
            .stream_start(device_id, session.nonce_state.stream_id)
            .is_some_and(|start| start <= session.nonce_state.index)
    }

    pub fn cancel_remote_sign_session(&mut self, id: RemoteSignSessionId) {
        self.mutate(Mutation::RemoteSigning(
            RemoteSigningMutation::CancelRemoteSignSession { id },
        ));
    }

    /// Releases one device's reservation for `id` and leaves the other devices' alone.
    pub fn cancel_remote_sign_device(&mut self, id: RemoteSignSessionId, device_id: DeviceId) {
        self.mutate(Mutation::RemoteSigning(
            RemoteSigningMutation::CancelRemoteSignDevice { id, device_id },
        ));
    }

    /// Records a transaction this coordinator proposed for remote signing, so its change index
    /// and coins stay reserved until [`Self::forget_remote_proposal`].
    pub fn propose_remote_sign(
        &mut self,
        id: RemoteSignSessionId,
        access_structure_ref: AccessStructureRef,
        sign_task: crate::WireSignTask,
    ) {
        // Proposing the same transaction again leaves a proposal whose request went out alone.
        let new = !self.remote_signing.remote_proposals.contains_key(&id);
        self.mutate(Mutation::RemoteSigning(
            RemoteSigningMutation::NewRemoteProposal {
                id,
                proposal: RemoteProposal {
                    access_structure_ref,
                    sign_task,
                },
            },
        ));
        if new {
            self.mutate(Mutation::RemoteSigning(
                RemoteSigningMutation::DraftRemoteProposal { id },
            ));
        }
    }

    pub fn forget_remote_proposal(&mut self, id: RemoteSignSessionId) {
        self.mutate(Mutation::RemoteSigning(
            RemoteSigningMutation::ForgetRemoteProposal { id },
        ));
    }

    /// Records that the proposal's signing request is about to go out. From here on the request
    /// may reach a relay even if the app dies or the send seems to fail, so
    /// [`Self::forget_draft_remote_proposals`] keeps the proposal.
    pub fn start_publishing_remote_proposal(&mut self, id: RemoteSignSessionId) {
        self.mutate(Mutation::RemoteSigning(
            RemoteSigningMutation::PublishingRemoteProposal { id },
        ));
    }

    /// Lets go of every proposal still marked as a draft. Apps call this as they start, when no
    /// composer holds a send yet, so each draft was left behind by an app that stopped between
    /// building the send and sending its request. A proposal from a build that kept no drafts
    /// stays, since its request may be in the channel.
    pub fn forget_draft_remote_proposals(&mut self) {
        let drafts: Vec<RemoteSignSessionId> = self
            .remote_signing
            .draft_proposals
            .iter()
            .copied()
            .collect();
        for id in drafts {
            self.forget_remote_proposal(id);
        }
    }

    /// Drops every remote reservation and proposal whose transaction is `txid`. Once the
    /// transaction is broadcast or seen on chain, none of them can be used again, and dropping
    /// them frees their nonce streams and change indices and keeps the log from growing.
    pub fn forget_remote_signing_for_tx(&mut self, txid: bitcoin::Txid) {
        let signs_txid = |task: &crate::WireSignTask| matches!(task, crate::WireSignTask::BitcoinTransaction(t) if t.txid() == txid);
        let sessions: BTreeSet<(RemoteSignSessionId, DeviceId)> = self
            .remote_signing
            .remote_sign_sessions
            .iter()
            .filter(|(_, session)| signs_txid(&session.sign_task))
            .map(|(key, _)| *key)
            .collect();
        for (id, device_id) in sessions {
            self.cancel_remote_sign_device(id, device_id);
        }
        let proposals: Vec<RemoteSignSessionId> = self
            .remote_signing
            .remote_proposals
            .iter()
            .filter(|(_, proposal)| signs_txid(&proposal.sign_task))
            .map(|(id, _)| *id)
            .collect();
        for id in proposals {
            self.forget_remote_proposal(id);
        }
    }

    /// Does this `(id, device_id)` reservation exist and is it ready to
    /// sign the given `all_binonces`? Returns false if no reservation
    /// exists, the session has already completed, or a retry's binonces
    /// produce a different `SignSessionId` than the stored `Used` state.
    pub fn can_sign_with_nonce_reservation(
        &self,
        all_binonces: &[ParticipantBinonces],
        randomness: &RemoteSignRandomness,
        id: RemoteSignSessionId,
        device_id: DeviceId,
    ) -> bool {
        let Some(session) = self
            .remote_signing
            .remote_sign_sessions
            .get(&(id, device_id))
        else {
            return false;
        };

        let Some(key_data) = self.keys.get(&session.access_structure_ref.key_id) else {
            return false;
        };
        let Some(access_structure) = key_data
            .complete_key
            .access_structures
            .get(&session.access_structure_ref.access_structure_id)
        else {
            return false;
        };
        if all_binonces.len() < access_structure.threshold() as usize {
            return false;
        }
        let Ok(group_request) = GroupSignReq::from_binonces(
            session.sign_task.clone(),
            session.access_structure_ref.access_structure_id,
            all_binonces,
            randomness,
        ) else {
            return false;
        };
        if group_request.agg_nonces.len() != session.binonces.len() {
            return false;
        }
        if !binonces_include_reservation(access_structure, device_id, session, all_binonces) {
            return false;
        }

        match &session.status {
            RemoteSignStatus::Open => self.reserved_nonces_unspent(device_id, session),
            RemoteSignStatus::Used {
                sign_session_id, ..
            } => group_request.session_id() == *sign_session_id,
            RemoteSignStatus::Completed { .. } => false,
        }
    }

    /// Transition an `Open` row to `Used` (or reuse an existing `Used`), and
    /// produce the `RequestDeviceSign` to hand the device. The access
    /// structure and sign task are looked up from the stored session — the
    /// caller doesn't re-supply them. `all_binonces` is the session-wide
    /// participant binonce set (only known after RoundConfirmed).
    pub fn sign_with_nonce_reservation(
        &mut self,
        id: RemoteSignSessionId,
        device_id: DeviceId,
        all_binonces: &[ParticipantBinonces],
        randomness: &RemoteSignRandomness,
        encryption_key: SymmetricKey,
    ) -> Result<RequestDeviceSign, StartSignError> {
        let remote_session = self
            .remote_signing
            .remote_sign_sessions
            .get(&(id, device_id))
            .ok_or(StartSignError::NoSuchRemoteSignSession)?
            .clone();

        let AccessStructureRef {
            key_id,
            access_structure_id,
        } = remote_session.access_structure_ref;

        let key_data = self
            .keys
            .get(&key_id)
            .ok_or(StartSignError::UnknownKey { key_id })?
            .clone();

        let access_structure = key_data
            .complete_key
            .access_structures
            .get(&access_structure_id)
            .ok_or(StartSignError::NoSuchAccessStructure)?;

        let signing_key = super::KeyContext {
            app_shared_key: access_structure.app_shared_key(),
            purpose: key_data.purpose,
        };

        let threshold = access_structure.threshold();
        if all_binonces.len() < threshold as usize {
            return Err(StartSignError::NotEnoughDevicesSelected {
                selected: all_binonces.len(),
                threshold,
            });
        }

        let group_request = GroupSignReq::from_binonces(
            remote_session.sign_task.clone(),
            access_structure_id,
            all_binonces,
            randomness,
        )
        .map_err(StartSignError::InvalidBinonces)?;
        if group_request.agg_nonces.len() != remote_session.binonces.len() {
            return Err(StartSignError::InvalidBinonces(
                FromBinoncesError::MismatchedBinonceCount {
                    expected: remote_session.binonces.len(),
                    got: group_request.agg_nonces.len(),
                },
            ));
        }
        let session_id = group_request.session_id();

        // Before any mutation: the device's share may have been deleted since it offered.
        let (rootkey, coord_share_decryption_contrib) = key_data
            .complete_key
            .coord_share_decryption_contrib(access_structure_id, device_id, encryption_key)
            .ok_or(StartSignError::CouldntDecryptRootKey)?;
        if !binonces_include_reservation(access_structure, device_id, &remote_session, all_binonces)
        {
            return Err(StartSignError::ReservationNotInSession);
        }

        let local_nonces_for_device = match &remote_session.status {
            RemoteSignStatus::Open => {
                if !self.reserved_nonces_unspent(device_id, &remote_session) {
                    return Err(StartSignError::ReservationNoncesSpent);
                }
                let sessions = build_sign_sessions(
                    &remote_session.sign_task,
                    &signing_key,
                    all_binonces,
                    randomness,
                )
                .map_err(|e| match e {
                    BuildSignSessionsError::SignTask(e) => StartSignError::SignTask(e),
                    BuildSignSessionsError::NotEnoughShares { got, threshold } => {
                        StartSignError::NotEnoughDevicesSelected {
                            selected: got,
                            threshold: threshold as u16,
                        }
                    }
                    BuildSignSessionsError::InvalidBinonces(e) => {
                        StartSignError::InvalidBinonces(e)
                    }
                })?;
                let local_nonces = BTreeMap::from([(device_id, remote_session.nonce_state)]);
                let active = ActiveSignSession {
                    progress: sessions,
                    init: StartSign {
                        local_nonces,
                        group_request: group_request.clone(),
                    },
                    key_id,
                    sent_req_to_device: [device_id].into_iter().collect(),
                };

                // ConsumeNonces goes first, as in local signing. Apps write both rows in one
                // transaction, and if a log still ends between them the reservation stays
                // Open with spent nonces, which the check above refuses.
                self.mutate(Mutation::Signing(super::SigningMutation::ConsumeNonces {
                    device_id,
                    stream_id: remote_session.nonce_state.stream_id,
                    up_to_but_not_including: remote_session
                        .nonce_state
                        .index
                        .checked_add(remote_session.binonces.len() as u32)
                        .expect("no overflow"),
                }));
                self.mutate(Mutation::RemoteSigning(
                    RemoteSigningMutation::UseRemoteSignSession {
                        id,
                        device_id,
                        sign_session_id: session_id,
                        active,
                    },
                ));

                remote_session.nonce_state
            }
            RemoteSignStatus::Used {
                sign_session_id: existing,
                active,
            } => {
                // Idempotent retry: must be the same sign session.
                if *existing != session_id {
                    return Err(StartSignError::NoSuchRemoteSignSession);
                }
                *active
                    .init
                    .local_nonces
                    .get(&device_id)
                    .ok_or(StartSignError::NoSuchRemoteSignSession)?
            }
            RemoteSignStatus::Completed { .. } => {
                return Err(StartSignError::NoSuchRemoteSignSession);
            }
        };

        Ok(RequestDeviceSign {
            device_id,
            request_sign: RequestSign {
                group_sign_req: group_request,
                device_sign_req: DeviceSignReq {
                    nonces: local_nonces_for_device,
                    rootkey,
                    coord_share_decryption_contrib,
                },
            },
        })
    }

    /// Dispatch a `DeviceSigning::SignatureShare` whose `SignSessionId` was
    /// not found in `active_signing_sessions`. Handles both the share
    /// processing and the optional nonce-replenishment piggybacked in the
    /// same message, so the coordinator-side switch arm only has to detect
    /// the remote case and hand off.
    pub(super) fn receive_device_signature_share(
        &mut self,
        from: DeviceId,
        session_id: SignSessionId,
        signature_shares: &[SignatureShare],
        replenish_nonces: Option<&crate::nonce_stream::NonceStreamSegment>,
        message_kind: &'static str,
    ) -> MessageResult<Vec<CoordinatorSend>> {
        let outgoing =
            self.recv_remote_signature_share(from, session_id, signature_shares, message_kind)?;
        if let Some(replenish_nonces) = replenish_nonces {
            self.mutate(super::Mutation::Signing(
                super::SigningMutation::NewNonces {
                    device_id: from,
                    nonce_segment: replenish_nonces.clone(),
                },
            ));
        }
        Ok(outgoing)
    }

    /// Handle a signature share arriving for a remote sign session. Called by
    /// `receive_device_signature_share` once we've decided this is a remote
    /// session. Finds the matching `Used` session by `SignSessionId`,
    /// verifies the share against its stored FROST context, emits a
    /// `CompleteSigning` mutation and a `GotShare` to-user message.
    pub fn recv_remote_signature_share(
        &mut self,
        from: DeviceId,
        session_id: SignSessionId,
        signature_shares: &[SignatureShare],
        message_kind: &'static str,
    ) -> MessageResult<Vec<CoordinatorSend>> {
        // Every local device in one remote session shares its `SignSessionId`, so the device
        // picks the row.
        let ((remote_sign_session_id, _), active) = self
            .remote_signing
            .remote_sign_sessions
            .iter()
            .find_map(|(key, session)| match &session.status {
                RemoteSignStatus::Used {
                    sign_session_id: sid,
                    active,
                } if *sid == session_id && key.1 == from => Some((*key, active.clone())),
                _ => None,
            })
            .ok_or_else(|| {
                Error::coordinator_invalid_message(message_kind, "no such signing session")
            })?;

        let sessions = &active.progress;
        let n_signatures = sessions.len();
        let access_structure_ref = active.access_structure_ref();
        let access_structure = self
            .get_access_structure(access_structure_ref)
            .expect("session exists so access structure exists");

        let signer_index = access_structure.device_to_share_index.get(&from).ok_or(
            Error::coordinator_invalid_message(
                message_kind,
                "got shares from signer who was not part of the access structure",
            ),
        )?;

        if signature_shares.len() != n_signatures {
            return Err(Error::coordinator_invalid_message(
                message_kind,
                format!(
                    "signer did not provide the right number of signature shares. Got {}, expected {}",
                    signature_shares.len(),
                    sessions.len()
                ),
            ));
        }

        for (session_progress, signature_share) in sessions.iter().zip(signature_shares) {
            let session = &session_progress.sign_session;
            let xonly_frost_key = &session_progress.tweaked_frost_key();
            if !session.parties().contains(signer_index) {
                return Err(Error::coordinator_invalid_message(
                    message_kind,
                    "Signer was not a participant for this session",
                ));
            }

            if session
                .verify_signature_share(
                    xonly_frost_key.verification_share(*signer_index),
                    *signature_share,
                )
                .is_err()
            {
                return Err(Error::coordinator_invalid_message(
                    message_kind,
                    format!(
                        "Invalid signature share under key {}",
                        xonly_frost_key.public_key()
                    ),
                ));
            }
        }

        let participant_shares = ParticipantSignatureShares {
            share_index: *signer_index,
            signature_shares: signature_shares.to_vec(),
        };

        self.mutate(Mutation::RemoteSigning(
            RemoteSigningMutation::CompleteSigning {
                id: remote_sign_session_id,
                device_id: from,
                shares: participant_shares.clone(),
            },
        ));

        Ok(vec![CoordinatorSend::ToUser(
            CoordinatorToUserMessage::Signing(CoordinatorToUserSigningMessage::GotShare {
                session_id,
                from,
                shares: participant_shares,
            }),
        )])
    }

    pub fn get_remote_sign_session(
        &self,
        id: RemoteSignSessionId,
        device_id: DeviceId,
    ) -> Option<&RemoteSignSession> {
        self.remote_signing
            .remote_sign_sessions
            .get(&(id, device_id))
    }

    /// All reservations that share a `RemoteSignSessionId` (across different
    /// devices). All entries under the same id must carry identical
    /// `access_structure_ref` and `sign_task` — `offer_to_sign` enforces
    /// that invariant on every insert.
    pub fn remote_sign_sessions_by_id(
        &self,
        id: RemoteSignSessionId,
    ) -> impl Iterator<Item = (DeviceId, &RemoteSignSession)> + '_ {
        self.remote_signing
            .remote_sign_sessions
            .iter()
            .filter(move |((rid, _), _)| *rid == id)
            .map(|((_, device_id), session)| (*device_id, session))
    }

    /// Returns every completed signature share cached under this
    /// `RemoteSignSessionId`, keyed by the device that produced it. Empty if
    /// no device has completed yet (or the session never existed).
    pub fn get_completed_signature_shares(
        &self,
        id: RemoteSignSessionId,
    ) -> BTreeMap<DeviceId, ParticipantSignatureShares> {
        self.remote_signing
            .remote_sign_sessions
            .iter()
            .filter(|((rid, _), _)| *rid == id)
            .filter_map(|((_, device_id), session)| match &session.status {
                RemoteSignStatus::Completed { shares, .. } => Some((*device_id, shares.clone())),
                _ => None,
            })
            .collect()
    }

    /// True when a device already signed `id`, or began to, in a round other than the one
    /// `all_binonces` and `randomness` describe. Its nonces went to that other round, so this
    /// round can't get a share from the device, and the share it made doesn't verify here. An
    /// `Open` reservation whose nonces are spent counts too: a log cut between `ConsumeNonces`
    /// and `UseRemoteSignSession` leaves no record of the round, and the device can sign none.
    pub fn signed_another_round(
        &self,
        id: RemoteSignSessionId,
        all_binonces: &[ParticipantBinonces],
        randomness: &RemoteSignRandomness,
    ) -> bool {
        self.remote_sign_sessions_by_id(id)
            .any(|(device_id, session)| {
                let signed_round = match &session.status {
                    RemoteSignStatus::Open => {
                        return !self.reserved_nonces_unspent(device_id, session)
                    }
                    RemoteSignStatus::Used {
                        sign_session_id, ..
                    }
                    | RemoteSignStatus::Completed {
                        sign_session_id, ..
                    } => *sign_session_id,
                };
                let this_round = GroupSignReq::from_binonces(
                    session.sign_task.clone(),
                    session.access_structure_ref.access_structure_id,
                    all_binonces,
                    randomness,
                );
                !matches!(this_round, Ok(round) if round.session_id() == signed_round)
            })
    }
}

#[derive(Debug, Clone)]
pub enum CombineSignatureError {
    SignTask(SignTaskError),
    InvalidBinonces(FromBinoncesError),
    NotEnoughShares { got: usize, threshold: usize },
    WrongNumberOfShares { got: usize, expected: usize },
    SharesDontMatchSigners,
    InvalidShare,
}

impl fmt::Display for CombineSignatureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            CombineSignatureError::SignTask(e) => write!(f, "{e}"),
            CombineSignatureError::InvalidBinonces(e) => write!(f, "invalid binonces: {e}"),
            CombineSignatureError::NotEnoughShares { got, threshold } => {
                write!(f, "not enough shares: got {got}, need {threshold}")
            }
            CombineSignatureError::WrongNumberOfShares { got, expected } => {
                write!(f, "wrong number of shares: got {got}, expected {expected}")
            }
            CombineSignatureError::SharesDontMatchSigners => {
                write!(f, "signature shares don't match the session's signers")
            }
            CombineSignatureError::InvalidShare => write!(f, "invalid signature share"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for CombineSignatureError {}

enum BuildSignSessionsError {
    SignTask(SignTaskError),
    NotEnoughShares { got: usize, threshold: usize },
    InvalidBinonces(FromBinoncesError),
}

fn build_sign_sessions(
    sign_task: &crate::WireSignTask,
    signing_key: &super::KeyContext,
    all_binonces: &[ParticipantBinonces],
    randomness: &RemoteSignRandomness,
) -> Result<Vec<SignSessionProgress>, BuildSignSessionsError> {
    let checked_sign_task = sign_task
        .clone()
        .check(signing_key.master_appkey(), signing_key.purpose)
        .map_err(BuildSignSessionsError::SignTask)?;
    let sign_items = checked_sign_task.sign_items();

    if all_binonces.is_empty() {
        return Err(BuildSignSessionsError::InvalidBinonces(
            FromBinoncesError::EmptyParticipants,
        ));
    }
    if sign_items.is_empty() {
        return Err(BuildSignSessionsError::InvalidBinonces(
            FromBinoncesError::EmptyBinonces,
        ));
    }
    let mut seen_parties = BTreeSet::new();
    for p in all_binonces {
        if !seen_parties.insert(p.share_index) {
            return Err(BuildSignSessionsError::InvalidBinonces(
                FromBinoncesError::DuplicateShareIndex(p.share_index),
            ));
        }
        if p.binonces.len() != sign_items.len() {
            return Err(BuildSignSessionsError::InvalidBinonces(
                FromBinoncesError::MismatchedBinonceCount {
                    expected: sign_items.len(),
                    got: p.binonces.len(),
                },
            ));
        }
    }
    let threshold = signing_key.app_shared_key.key.threshold();
    if seen_parties.len() < threshold {
        return Err(BuildSignSessionsError::NotEnoughShares {
            got: seen_parties.len(),
            threshold,
        });
    }

    let frost = frost::new_without_nonce_generation::<Sha256>();

    Ok(sign_items
        .iter()
        .enumerate()
        .map(|(i, sign_item)| {
            let indexed_local_nonces = all_binonces
                .iter()
                .map(|p| (p.share_index, p.binonces[i]))
                .collect();

            SignSessionProgress::new(
                &frost,
                signing_key.app_shared_key.clone(),
                sign_item.clone(),
                indexed_local_nonces,
                &mut randomness.rng_for(all_binonces, i),
            )
        })
        .collect())
}

pub fn verify_signature_shares(
    sign_task: &crate::WireSignTask,
    signing_key: &super::KeyContext,
    all_binonces: &[ParticipantBinonces],
    randomness: &RemoteSignRandomness,
    shares: &ParticipantSignatureShares,
) -> bool {
    let sessions = match build_sign_sessions(sign_task, signing_key, all_binonces, randomness) {
        Ok(s) => s,
        Err(_) => return false,
    };

    if shares.signature_shares.len() != sessions.len() {
        return false;
    }

    for (session, signature_share) in sessions.iter().zip(&shares.signature_shares) {
        let xonly_frost_key = session.tweaked_frost_key();
        if session
            .sign_session
            .verify_signature_share(
                xonly_frost_key.verification_share(shares.share_index),
                *signature_share,
            )
            .is_err()
        {
            return false;
        }
    }

    true
}

pub fn combine_signatures(
    sign_task: crate::WireSignTask,
    signing_key: &super::KeyContext,
    all_binonces: &[ParticipantBinonces],
    randomness: &RemoteSignRandomness,
    all_shares: &[&ParticipantSignatureShares],
) -> Result<Vec<EncodedSignature>, CombineSignatureError> {
    let sessions = build_sign_sessions(&sign_task, signing_key, all_binonces, randomness).map_err(
        |e| match e {
            BuildSignSessionsError::SignTask(e) => CombineSignatureError::SignTask(e),
            BuildSignSessionsError::NotEnoughShares { got, threshold } => {
                CombineSignatureError::NotEnoughShares { got, threshold }
            }
            BuildSignSessionsError::InvalidBinonces(e) => CombineSignatureError::InvalidBinonces(e),
        },
    )?;
    let n_signatures = sessions.len();

    // Every signer's nonce is in the aggregate nonce, so a missing or repeated signer makes the
    // combined signature invalid even when each share verifies.
    let signers: BTreeSet<_> = all_binonces.iter().map(|b| b.share_index).collect();
    let mut share_indices = BTreeSet::new();
    if !all_shares
        .iter()
        .all(|s| share_indices.insert(s.share_index))
        || share_indices != signers
    {
        return Err(CombineSignatureError::SharesDontMatchSigners);
    }

    let threshold = signing_key.app_shared_key.key.threshold();
    if all_shares.len() < threshold {
        return Err(CombineSignatureError::NotEnoughShares {
            got: all_shares.len(),
            threshold,
        });
    }

    for shares in all_shares {
        if shares.signature_shares.len() != n_signatures {
            return Err(CombineSignatureError::WrongNumberOfShares {
                got: shares.signature_shares.len(),
                expected: n_signatures,
            });
        }

        for (session, signature_share) in sessions.iter().zip(&shares.signature_shares) {
            let xonly_frost_key = session.tweaked_frost_key();
            if session
                .sign_session
                .verify_signature_share(
                    xonly_frost_key.verification_share(shares.share_index),
                    *signature_share,
                )
                .is_err()
            {
                return Err(CombineSignatureError::InvalidShare);
            }
        }
    }

    let schnorr = Schnorr::<Sha256, _>::verify_only();
    let signatures = sessions
        .iter()
        .enumerate()
        .map(|(i, session)| {
            let shares = all_shares.iter().map(|p| p.signature_shares[i]);
            let sig = session.sign_session.combine_signature_shares(shares);
            assert!(
                session.verify_final_signature(&schnorr, &sig),
                "verified shares so combined signature must be valid"
            );
            EncodedSignature::new(sig)
        })
        .collect();

    Ok(signatures)
}
