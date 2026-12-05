use super::{
    keys::BeginKeygen, BroadcastPayload, CoordinatorSend, CoordinatorToUserKeyGenMessage,
    CoordinatorToUserMessage, KeyPurpose,
};
use crate::{
    message::{
        keygen::{self, Keygen},
        KeyGenAck, KeyGenResponse,
    },
    ActionError, DeviceId, Error, KeygenId, SessionHash,
};
use alloc::{
    boxed::Box,
    collections::{BTreeMap, BTreeSet},
    format,
    string::{String, ToString},
    vec,
    vec::Vec,
};
use schnorr_fun::frost::ShareIndex;
use schnorr_fun::{
    frost::{
        chilldkg::{
            certpedpop::{self, vrf_cert},
            encpedpop, simplepedpop,
        },
        SharedKey,
    },
    fun::KeyPair,
};
use sha2::Sha256;

const MSG_KIND: &str = "remote_keygen";

/// Most early messages of one kind buffered from one sender for later phases of a keygen. A
/// party sends one of each kind, and the second slot leaves room for a stray copy. One sender
/// can never crowd out the others.
const MAX_BUFFERED_PER_SENDER_AND_KIND: usize = 2;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct State {
    pub(super) active_keygens: BTreeMap<KeygenId, RemoteKeygenState>,
}

impl State {
    pub fn clear_tmp_data(&mut self) {
        self.active_keygens.clear();
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) struct RemoteKeygenState {
    pub devices_in_order: Vec<DeviceId>,
    pub local_devices: BTreeSet<DeviceId>,
    pub pending_key_name: String,
    pub purpose: KeyPurpose,
    pub keygen_id: KeygenId,
    buffered: Vec<RemoteKeygenMessage>,
    pub phase: RemoteKeygenPhase,
}

impl RemoteKeygenState {
    pub fn new(
        devices_in_order: Vec<DeviceId>,
        local_devices: BTreeSet<DeviceId>,
        pending_key_name: String,
        purpose: KeyPurpose,
        keygen_id: KeygenId,
        phase: RemoteKeygenPhase,
    ) -> Self {
        Self {
            devices_in_order,
            local_devices,
            pending_key_name,
            purpose,
            keygen_id,
            buffered: vec![],
            phase,
        }
    }

    /// Holds a message for a later phase, unless its sender already fills its share of the
    /// buffer for that kind of message.
    fn buffer_early(&mut self, msg: RemoteKeygenMessage) {
        let kind = core::mem::discriminant(&msg.payload);
        let held = self
            .buffered
            .iter()
            .filter(|m| m.from == msg.from && core::mem::discriminant(&m.payload) == kind)
            .count();
        if held < MAX_BUFFERED_PER_SENDER_AND_KIND {
            self.buffered.push(msg);
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum RemoteKeygenPhase {
    WaitingForInputs {
        input_aggregator: certpedpop::Coordinator,
        coordinator_ids: Vec<DeviceId>,
        contributer: Box<certpedpop::Contributor<certpedpop::AuxContributor>>,
        my_keypair: KeyPair,
    },
    WaitingForCertificates {
        certifier: certpedpop::Certifier<vrf_cert::VrfCertScheme<Sha256>>,
    },
    WaitingForAcks {
        certified_keygen: certpedpop::CertifiedKeygen<vrf_cert::CertVrfProof>,
        acks: BTreeSet<DeviceId>,
    },
    NeedsFinalize {
        root_shared_key: SharedKey,
        device_to_share_index: BTreeMap<DeviceId, ShareIndex>,
    },
    #[doc(hidden)]
    Transitioning,
}

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteKeygenMessage {
    pub from: DeviceId,
    pub payload: RemoteKeygenPayload,
}

#[derive(Clone, Debug, PartialEq, bincode::Encode, bincode::Decode)]
pub enum RemoteKeygenPayload {
    Input(certpedpop::KeygenInput),
    Certification(vrf_cert::CertVrfProof),
    Ack(SessionHash),
}

fn err(reason: impl ToString) -> Error {
    Error::coordinator_invalid_message(MSG_KIND, reason)
}

fn resolve_party(
    coordinator_ids: &[DeviceId],
    devices_in_order: &[DeviceId],
    from: DeviceId,
) -> Result<(certpedpop::Party, bool), Error> {
    if let Some(coord_index) = coordinator_ids.iter().position(|id| *id == from) {
        return Ok((certpedpop::Party::AuxContributor(coord_index as u32), false));
    }
    if let Some(receiver_index) = devices_in_order.iter().position(|d| *d == from) {
        return Ok((certpedpop::Party::Receiver(receiver_index as u32), true));
    }
    Err(err("sender not part of this keygen"))
}

fn process_remote_keygen_msg(
    state: &mut RemoteKeygenState,
    keygen_id: KeygenId,
    msg: RemoteKeygenMessage,
    keygen_fingerprint: schnorr_fun::frost::Fingerprint,
) -> Result<Vec<CoordinatorSend>, Error> {
    let RemoteKeygenMessage { from, payload } = msg;

    match payload {
        RemoteKeygenPayload::Input(input) => {
            let RemoteKeygenPhase::WaitingForInputs {
                ref mut input_aggregator,
                ref coordinator_ids,
                ..
            } = state.phase
            else {
                return Ok(vec![]);
            };

            let (party, is_device) = resolve_party(coordinator_ids, &state.devices_in_order, from)?;

            match input_aggregator.add_input(
                &schnorr_fun::Schnorr::<Sha256>::verify_only(),
                party,
                input,
            ) {
                Ok(()) => {}
                Err(encpedpop::AddInputError::Inner(
                    simplepedpop::AddInputError::DuplicateInput { .. },
                )) => {
                    return Ok(vec![]);
                }
                Err(e) => return Err(err(format!("failed to add input: {e}"))),
            }

            let mut outgoing = vec![];
            if is_device {
                outgoing.push(CoordinatorSend::ToUser(CoordinatorToUserMessage::KeyGen {
                    keygen_id,
                    inner: CoordinatorToUserKeyGenMessage::ReceivedShares { from },
                }));
            }

            if input_aggregator.is_finished() {
                let RemoteKeygenPhase::WaitingForInputs {
                    input_aggregator,
                    contributer,
                    my_keypair,
                    ..
                } = core::mem::replace(&mut state.phase, RemoteKeygenPhase::Transitioning)
                else {
                    unreachable!()
                };

                let agg_input = input_aggregator
                    .finish_with_fingerprint::<Sha256>(keygen_fingerprint)
                    .expect("input aggregator just reported finished");

                let cert_scheme = vrf_cert::VrfCertScheme::<Sha256>::new(
                    crate::message::keygen::VRF_CERT_SCHEME_ID,
                );

                let my_pk = my_keypair.public_key();
                let my_device_id = DeviceId(my_pk.to_bytes());
                let schnorr = schnorr_fun::new_with_deterministic_nonces::<Sha256>();
                let (verified, sig) = contributer
                    .verify_agg_input(&schnorr, &cert_scheme, agg_input.clone(), &my_keypair)
                    .expect("will be able to certify agg_input we created");

                let mut certifier = certpedpop::Certifier::new(cert_scheme, verified);

                certifier
                    .receive_certificate(my_pk, sig.clone())
                    .expect("will be able to verify our own certificate");

                outgoing.push(CoordinatorSend::ToDevice {
                    destinations: state.local_devices.clone(),
                    message: Keygen::CertifyPlease {
                        keygen_id,
                        agg_input,
                    }
                    .into(),
                });

                outgoing.push(CoordinatorSend::Broadcast {
                    channel: state.keygen_id,
                    from: my_device_id,
                    payload: BroadcastPayload::RemoteKeygen(RemoteKeygenPayload::Certification(
                        sig,
                    )),
                });

                state.phase = RemoteKeygenPhase::WaitingForCertificates { certifier };
            }

            Ok(outgoing)
        }
        RemoteKeygenPayload::Certification(vrf_cert) => {
            let RemoteKeygenPhase::WaitingForCertificates {
                ref mut certifier, ..
            } = state.phase
            else {
                if let RemoteKeygenPhase::WaitingForInputs {
                    ref coordinator_ids,
                    ..
                } = state.phase
                {
                    let is_known_party =
                        coordinator_ids.contains(&from) || state.devices_in_order.contains(&from);
                    if is_known_party {
                        state.buffer_early(RemoteKeygenMessage {
                            from,
                            payload: RemoteKeygenPayload::Certification(vrf_cert),
                        });
                    }
                }
                return Ok(vec![]);
            };

            let from_pk = from
                .try_pubkey()
                .ok_or_else(|| err("invalid sender device id"))?;
            certifier
                .receive_certificate(from_pk, vrf_cert)
                .map_err(|_| err("invalid VRF proof received"))?;

            let mut outgoing = vec![];

            if certifier.is_finished() {
                let RemoteKeygenPhase::WaitingForCertificates { certifier, .. } =
                    core::mem::replace(&mut state.phase, RemoteKeygenPhase::Transitioning)
                else {
                    unreachable!()
                };

                let certified_keygen = certifier.finish().expect("just checked is_finished");
                let session_hash = SessionHash::from_certified_keygen(&certified_keygen);

                let certificate = certified_keygen
                    .certificate()
                    .iter()
                    .map(|(pk, c)| (*pk, c.clone()))
                    .collect();

                outgoing.extend([
                    CoordinatorSend::ToDevice {
                        destinations: state.local_devices.clone(),
                        message: Keygen::Check {
                            keygen_id,
                            certificate,
                        }
                        .into(),
                    },
                    CoordinatorSend::ToUser(CoordinatorToUserMessage::KeyGen {
                        keygen_id,
                        inner: CoordinatorToUserKeyGenMessage::CheckKeyGen { session_hash },
                    }),
                ]);

                if state.local_devices.is_empty() {
                    state.phase = needs_finalize(&certified_keygen, &state.devices_in_order);
                } else {
                    state.phase = RemoteKeygenPhase::WaitingForAcks {
                        certified_keygen,
                        acks: Default::default(),
                    };
                }
            }

            Ok(outgoing)
        }
        RemoteKeygenPayload::Ack(session_hash) => {
            let RemoteKeygenPhase::WaitingForAcks {
                ref certified_keygen,
                ref mut acks,
            } = state.phase
            else {
                let is_future_phase = matches!(
                    state.phase,
                    RemoteKeygenPhase::WaitingForInputs { .. }
                        | RemoteKeygenPhase::WaitingForCertificates { .. }
                );
                if is_future_phase && state.devices_in_order.contains(&from) {
                    state.buffer_early(RemoteKeygenMessage {
                        from,
                        payload: RemoteKeygenPayload::Ack(session_hash),
                    });
                }
                return Ok(vec![]);
            };

            let expected_hash = SessionHash::from_certified_keygen(certified_keygen);
            if session_hash != expected_hash {
                return Err(err("device acked wrong session hash"));
            }

            if !state.devices_in_order.contains(&from) {
                return Err(err("ack from unknown device"));
            }

            if !acks.insert(from) {
                return Ok(vec![]);
            }
            let all_acks_received = acks.len() == state.devices_in_order.len();

            let outgoing = vec![CoordinatorSend::ToUser(CoordinatorToUserMessage::KeyGen {
                keygen_id,
                inner: CoordinatorToUserKeyGenMessage::KeyGenAck {
                    from,
                    all_acks_received,
                },
            })];

            if all_acks_received {
                state.phase = needs_finalize(certified_keygen, &state.devices_in_order);
            }

            Ok(outgoing)
        }
    }
}

/// Takes each device's share index from the keygen's receiver keys, as local keygen does.
fn needs_finalize(
    certified_keygen: &certpedpop::CertifiedKeygen<vrf_cert::CertVrfProof>,
    devices_in_order: &[DeviceId],
) -> RemoteKeygenPhase {
    let verified_agg_input = certified_keygen.verified_agg_input();
    assert_eq!(
        verified_agg_input.n_receivers(),
        devices_in_order.len(),
        "chilldkg receiver count must match devices_in_order"
    );
    let device_to_share_index = devices_in_order
        .iter()
        .zip(verified_agg_input.receiver_keys())
        .map(|(device, (share_index, receiver_key))| {
            // `begin_remote_keygen` refused any id that isn't a point, and `pubkey` would hide one
            // behind a fallback key.
            assert_eq!(
                device.try_pubkey(),
                Some(receiver_key),
                "device order must match keygen receiver order"
            );
            (*device, share_index)
        })
        .collect();
    RemoteKeygenPhase::NeedsFinalize {
        root_shared_key: verified_agg_input
            .shared_key()
            .non_zero()
            .expect("can't be zero, we contributed to it"),
        device_to_share_index,
    }
}

impl super::FrostCoordinator {
    /// Insert a key + master access structure obtained from outside the
    /// local keygen flow (e.g. handed off after a remote-coordinated
    /// keygen completes elsewhere). Wraps `mutate_new_key` with an empty
    /// device→share-index map because we are not the share holder.
    pub fn add_key_and_access_structure(
        &mut self,
        key_name: alloc::string::String,
        root_shared_key: SharedKey,
        purpose: super::KeyPurpose,
        encryption_key: crate::SymmetricKey,
        rng: &mut impl rand_core::RngCore,
    ) -> crate::AccessStructureRef {
        self.mutate_new_key(
            key_name,
            root_shared_key,
            BTreeMap::new(),
            encryption_key,
            purpose,
            rng,
        )
    }

    pub fn begin_remote_keygen(
        &mut self,
        begin_keygen: BeginKeygen,
        coordinator_ids: &[DeviceId],
        local_devices: &BTreeSet<DeviceId>,
        my_keypair: KeyPair,
        rng: &mut impl rand_core::RngCore,
    ) -> Result<impl IntoIterator<Item = CoordinatorSend>, ActionError> {
        let keygen_id = begin_keygen.keygen_id;

        if self.pending_keygens.contains_key(&keygen_id)
            || self.remote_keygen.active_keygens.contains_key(&keygen_id)
        {
            return Err(ActionError::StateInconsistent(
                "keygen with that id already in progress".into(),
            ));
        }

        let BeginKeygen {
            threshold,
            key_name,
            purpose,
            keygen_id,
            devices_in_order,
        } = begin_keygen;

        let n_devices = devices_in_order.len();
        if threshold == 0 || n_devices < threshold as usize {
            return Err(ActionError::StateInconsistent(format!(
                "invalid threshold {threshold} for {n_devices} devices",
            )));
        }

        let mut seen_ids = BTreeSet::new();
        let mut coordinator_public_keys = Vec::with_capacity(coordinator_ids.len());
        for id in coordinator_ids {
            let pk = id.try_pubkey().ok_or_else(|| {
                ActionError::StateInconsistent("invalid coordinator device id".into())
            })?;
            if !seen_ids.insert(*id) {
                return Err(ActionError::StateInconsistent(
                    "duplicate coordinator device id".into(),
                ));
            }
            coordinator_public_keys.push(pk);
        }

        let mut receiver_keys = Vec::with_capacity(n_devices);
        for id in &devices_in_order {
            let pk = id.try_pubkey().ok_or_else(|| {
                ActionError::StateInconsistent("invalid receiver device id".into())
            })?;
            if !seen_ids.insert(*id) {
                return Err(ActionError::StateInconsistent(
                    "duplicate or colliding device id".into(),
                ));
            }
            receiver_keys.push(pk);
        }

        if !local_devices.iter().all(|d| devices_in_order.contains(d)) {
            return Err(ActionError::StateInconsistent(
                "local device not part of the keygen".into(),
            ));
        }

        let my_device_id = DeviceId(my_keypair.public_key().to_bytes());
        let my_coordinator_index = coordinator_ids
            .iter()
            .position(|id| *id == my_device_id)
            .ok_or_else(|| {
                ActionError::StateInconsistent(
                    "my_keypair must correspond to an id in coordinator_ids".into(),
                )
            })? as u32;
        let schnorr = schnorr_fun::new_with_deterministic_nonces::<Sha256>();
        let mut input_aggregator = certpedpop::Coordinator::new(
            threshold.into(),
            coordinator_public_keys.len() as u32,
            receiver_keys.len() as u32,
        );
        let (contributer, input) =
            certpedpop::Contributor::<certpedpop::AuxContributor>::gen_keygen_input(
                &schnorr,
                threshold.into(),
                &coordinator_public_keys,
                &receiver_keys,
                my_coordinator_index,
                rng,
            )
            .map_err(|e| ActionError::StateInconsistent(format!("gen_keygen_input failed: {e}")))?;
        input_aggregator
            .add_input(
                &schnorr,
                certpedpop::Party::AuxContributor(my_coordinator_index),
                input.clone(),
            )
            .expect("we just generated the input");

        self.remote_keygen.active_keygens.insert(
            keygen_id,
            RemoteKeygenState::new(
                devices_in_order.clone(),
                local_devices.clone(),
                key_name.clone(),
                purpose,
                keygen_id,
                RemoteKeygenPhase::WaitingForInputs {
                    input_aggregator,
                    coordinator_ids: coordinator_ids.to_vec(),
                    contributer: Box::new(contributer),
                    my_keypair,
                },
            ),
        );

        let begin_message = keygen::Begin {
            devices: devices_in_order,
            threshold,
            key_name,
            purpose,
            keygen_id,
            coordinator_public_keys,
        };

        Ok(vec![
            CoordinatorSend::ToDevice {
                destinations: local_devices.clone(),
                message: begin_message.into(),
            },
            CoordinatorSend::Broadcast {
                channel: keygen_id,
                from: my_device_id,
                payload: BroadcastPayload::RemoteKeygen(RemoteKeygenPayload::Input(input)),
            },
        ])
    }

    pub(super) fn is_remote_keygen_active(&self, keygen_id: KeygenId) -> bool {
        self.remote_keygen.active_keygens.contains_key(&keygen_id)
    }

    pub(super) fn receive_device_keygen_response(
        &mut self,
        from: DeviceId,
        response: KeyGenResponse,
    ) -> crate::MessageResult<Vec<CoordinatorSend>> {
        let keygen_id = response.keygen_id;
        let payload = RemoteKeygenPayload::Input(*response.input);
        let mut outgoing = self.apply_keygen_message(
            keygen_id,
            RemoteKeygenMessage {
                from,
                payload: payload.clone(),
            },
        )?;
        outgoing.push(CoordinatorSend::Broadcast {
            channel: keygen_id,
            from,
            payload: BroadcastPayload::RemoteKeygen(payload),
        });
        Ok(outgoing)
    }

    pub(super) fn receive_device_keygen_certify(
        &mut self,
        from: DeviceId,
        keygen_id: KeygenId,
        vrf_cert: vrf_cert::CertVrfProof,
    ) -> crate::MessageResult<Vec<CoordinatorSend>> {
        let payload = RemoteKeygenPayload::Certification(vrf_cert);
        let mut outgoing = self.apply_keygen_message(
            keygen_id,
            RemoteKeygenMessage {
                from,
                payload: payload.clone(),
            },
        )?;
        outgoing.push(CoordinatorSend::Broadcast {
            channel: keygen_id,
            from,
            payload: BroadcastPayload::RemoteKeygen(payload),
        });
        Ok(outgoing)
    }

    pub(super) fn receive_device_keygen_ack(
        &mut self,
        from: DeviceId,
        ack: KeyGenAck,
    ) -> crate::MessageResult<Vec<CoordinatorSend>> {
        let keygen_id = ack.keygen_id;
        let payload = RemoteKeygenPayload::Ack(ack.ack_session_hash);
        let mut outgoing = self.apply_keygen_message(
            keygen_id,
            RemoteKeygenMessage {
                from,
                payload: payload.clone(),
            },
        )?;
        outgoing.push(CoordinatorSend::Broadcast {
            channel: keygen_id,
            from,
            payload: BroadcastPayload::RemoteKeygen(payload),
        });
        Ok(outgoing)
    }

    pub fn cancel_remote_keygen(&mut self, keygen_id: KeygenId) {
        let _ = self.remote_keygen.active_keygens.remove(&keygen_id);
    }

    pub fn apply_keygen_message(
        &mut self,
        keygen_id: KeygenId,
        msg: RemoteKeygenMessage,
    ) -> crate::MessageResult<Vec<CoordinatorSend>> {
        let Some(state) = self.remote_keygen.active_keygens.get_mut(&keygen_id) else {
            return Ok(vec![]);
        };

        let mut phase_tag = core::mem::discriminant(&state.phase);
        let mut outgoing =
            process_remote_keygen_msg(state, keygen_id, msg, self.keygen_fingerprint)?;

        while core::mem::discriminant(&state.phase) != phase_tag && !state.buffered.is_empty() {
            phase_tag = core::mem::discriminant(&state.phase);
            let mut buffered = core::mem::take(&mut state.buffered).into_iter();
            while let Some(msg) = buffered.next() {
                let tag = core::mem::discriminant(&state.phase);
                match process_remote_keygen_msg(state, keygen_id, msg, self.keygen_fingerprint) {
                    Ok(extra) => outgoing.extend(extra),
                    // Drop invalid buffered messages rather than aborting: the triggering
                    // message already mutated `state.phase` and queued `outgoing`, so
                    // returning `Err` here would discard those sends and deadlock DKG.
                    Err(_) => continue,
                }
                if core::mem::discriminant(&state.phase) != tag {
                    state.buffered.extend(buffered);
                    break;
                }
            }
        }

        Ok(outgoing)
    }

    pub fn finalize_remote_keygen(
        &mut self,
        keygen_id: KeygenId,
        encryption_key: crate::SymmetricKey,
        rng: &mut impl rand_core::RngCore,
    ) -> Result<super::SendFinalizeKeygen, ActionError> {
        let state = self
            .remote_keygen
            .active_keygens
            .remove(&keygen_id)
            .ok_or_else(|| ActionError::StateInconsistent("no such remote keygen".into()))?;
        let RemoteKeygenPhase::NeedsFinalize {
            root_shared_key,
            device_to_share_index,
        } = state.phase
        else {
            self.remote_keygen.active_keygens.insert(keygen_id, state);
            return Err(ActionError::StateInconsistent(
                "remote keygen not ready to finalize".into(),
            ));
        };

        // Record shares only for our own devices. We don't hold the other coordinators'
        // encrypted shares, and claiming we do would mislead signing, recovery and backup.
        let local_share_indices = device_to_share_index
            .iter()
            .filter(|(device_id, _)| state.local_devices.contains(device_id))
            .map(|(device_id, share_index)| (*device_id, *share_index))
            .collect();
        let access_structure_ref = self.mutate_new_key(
            state.pending_key_name,
            root_shared_key,
            local_share_indices,
            encryption_key,
            state.purpose,
            rng,
        );

        Ok(super::SendFinalizeKeygen {
            local_devices: state.local_devices.iter().copied().collect(),
            access_structure_ref,
            keygen_id,
            device_to_share_index,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(byte: u8) -> DeviceId {
        DeviceId([byte; 33])
    }

    fn ack(from: DeviceId, byte: u8) -> RemoteKeygenMessage {
        RemoteKeygenMessage {
            from,
            payload: RemoteKeygenPayload::Ack(SessionHash([byte; 32])),
        }
    }

    #[test]
    fn early_buffer_holds_two_messages_of_a_kind_per_sender() {
        let (flooder, other) = (device(1), device(2));
        let mut state = RemoteKeygenState::new(
            vec![flooder, other],
            BTreeSet::new(),
            "buffer".into(),
            KeyPurpose::Test,
            KeygenId([0; 16]),
            RemoteKeygenPhase::Transitioning,
        );
        for byte in 0..10 {
            state.buffer_early(ack(flooder, byte));
        }
        state.buffer_early(ack(other, 0xAA));

        let from = |sender| state.buffered.iter().filter(|m| m.from == sender).count();
        assert_eq!(from(flooder), MAX_BUFFERED_PER_SENDER_AND_KIND);
        assert_eq!(from(other), 1);
        // The flooder's first two acks stay and later ones are dropped.
        assert_eq!(state.buffered[..2], [ack(flooder, 0), ack(flooder, 1)]);
    }
}
