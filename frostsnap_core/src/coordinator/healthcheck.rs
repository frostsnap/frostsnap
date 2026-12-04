use super::*;
use crate::{
    device,
    message::health_check::{self, CoordinatorHealthCheck, DeviceHealthCheck, HealthCheckRequest},
};
use schnorr_fun::{binonce::NonceKeyPair, frost::CoordinatorSignSession, Message};

/// What the coordinator keeps, in memory only, to judge the reply to a health check it sent.
#[derive(Clone, Debug, PartialEq)]
pub struct LiveHealthCheck {
    session_id: SignSessionId,
    share_index: ShareIndex,
    stream_id: NonceStreamId,
    sign_session: CoordinatorSignSession,
    tweaked_key: SharedKey<EvenY>,
}

impl LiveHealthCheck {
    pub(super) fn stream_id(&self) -> NonceStreamId {
        self.stream_id
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HealthCheckOutcome {
    Healthy,
    /// The device answered, but its signature share doesn't verify against its share of the key.
    InvalidSignatureShare,
}

#[derive(Debug, Clone)]
pub enum HealthCheckError {
    UnknownKey {
        key_id: KeyId,
    },
    NotABitcoinKey,
    NoSuchAccessStructure,
    DeviceNotPartOfKey {
        device_id: DeviceId,
    },
    CouldntDecryptRootKey,
    NotEnoughNonces(NotEnoughNonces),
    /// The device has a check that hasn't been answered or cancelled.
    AlreadyLive,
}

impl fmt::Display for HealthCheckError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            HealthCheckError::UnknownKey { key_id } => write!(f, "unknown key {key_id}"),
            HealthCheckError::NotABitcoinKey => {
                write!(f, "health checks are only for bitcoin keys")
            }
            HealthCheckError::NoSuchAccessStructure => write!(f, "no such access structure"),
            HealthCheckError::DeviceNotPartOfKey { device_id } => {
                write!(f, "device {device_id} is not part of the access structure")
            }
            HealthCheckError::CouldntDecryptRootKey => write!(f, "couldn't decrypt the root key"),
            HealthCheckError::NotEnoughNonces(e) => e.fmt(f),
            HealthCheckError::AlreadyLive => {
                write!(f, "a health check is already running on this device")
            }
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for HealthCheckError {}

#[derive(Debug, Clone, PartialEq)]
pub struct RequestHealthCheck {
    pub device_id: DeviceId,
    pub request: HealthCheckRequest,
}

impl From<RequestHealthCheck> for CoordinatorSend {
    fn from(value: RequestHealthCheck) -> Self {
        CoordinatorSend::ToDevice {
            message: CoordinatorToDeviceMessage::HealthCheck(CoordinatorHealthCheck::Request(
                Box::new(value.request),
            )),
            destinations: [value.device_id].into(),
        }
    }
}

impl IntoIterator for RequestHealthCheck {
    type Item = CoordinatorSend;
    type IntoIter = core::iter::Once<CoordinatorSend>;

    fn into_iter(self) -> Self::IntoIter {
        core::iter::once(self.into())
    }
}

impl FrostCoordinator {
    /// Builds a health check for `device_id` and consumes the nonce it uses.
    ///
    /// The consumption is staged as a mutation: callers must persist staged mutations before the
    /// returned request reaches the device (e.g. via `Persisted::staged_mutate`).
    ///
    /// A device has one live check at a time: this fails with
    /// [`HealthCheckError::AlreadyLive`] until the last one is answered or cancelled.
    pub fn request_health_check(
        &mut self,
        device_id: DeviceId,
        access_structure_ref: AccessStructureRef,
        encryption_key: SymmetricKey,
        rng: &mut impl rand_core::RngCore,
    ) -> Result<RequestHealthCheck, HealthCheckError> {
        let AccessStructureRef {
            key_id,
            access_structure_id,
        } = access_structure_ref;
        if self.live_health_checks.contains_key(&device_id) {
            return Err(HealthCheckError::AlreadyLive);
        }
        let key = self
            .keys
            .get(&key_id)
            .ok_or(HealthCheckError::UnknownKey { key_id })?;
        if !matches!(key.purpose, KeyPurpose::Bitcoin(_)) {
            return Err(HealthCheckError::NotABitcoinKey);
        }
        let access_structure = key
            .get_access_structure(access_structure_id)
            .ok_or(HealthCheckError::NoSuchAccessStructure)?;
        let share_index = *access_structure
            .device_to_share_index
            .get(&device_id)
            .ok_or(HealthCheckError::DeviceNotPartOfKey { device_id })?;
        let (rootkey, coord_share_decryption_contrib) = key
            .complete_key
            .coord_share_decryption_contrib(access_structure_id, device_id, encryption_key)
            .ok_or(HealthCheckError::CouldntDecryptRootKey)?;

        let sub_segment = self
            .nonce_cache
            .new_signing_session(&[device_id].into(), 1, &self.locked_nonce_streams())
            .map_err(HealthCheckError::NotEnoughNonces)?
            .remove(&device_id)
            .expect("requested nonces for this device");
        let nonces = sub_segment.coord_nonce_state();

        let party_nonces =
            health_check::health_check_parties(share_index, access_structure.threshold())
                .into_iter()
                .map(|index| {
                    let nonce = if index == share_index {
                        sub_segment.segment.nonces[0]
                    } else {
                        NonceKeyPair::random(rng).public()
                    };
                    (index, nonce)
                })
                .collect();

        let tweaked_key =
            device::healthcheck::app_tweak().derive_xonly_key(&access_structure.app_shared_key);
        let sighash =
            device::healthcheck::sighash(access_structure.master_appkey(), access_structure_id);
        let sign_session = frost::new_without_nonce_generation::<Sha256>()
            .randomized_coordinator_sign_session(
                &tweaked_key,
                party_nonces,
                Message::raw(&sighash),
                rng,
            );

        let request = HealthCheckRequest {
            access_structure_ref,
            share_index,
            agg_nonce: sign_session.agg_binonce(),
            nonces,
            rootkey,
            coord_share_decryption_contrib,
        };
        let session_id = request.session_id();

        self.mutate(Mutation::Signing(SigningMutation::ConsumeNonces {
            device_id,
            stream_id: nonces.stream_id,
            up_to_but_not_including: nonces.index.checked_add(1).expect("no overflow"),
        }));
        self.live_health_checks.insert(
            device_id,
            LiveHealthCheck {
                session_id,
                share_index,
                stream_id: nonces.stream_id,
                sign_session,
                tweaked_key,
            },
        );

        Ok(RequestHealthCheck { device_id, request })
    }

    /// Ends the check `session_id` if it is still live on `device_id`, releasing its stream. Its
    /// nonce stays consumed, and a reply that still arrives is rejected.
    ///
    /// Takes the session so that whoever owned a check that has been answered can't end one
    /// started on the device since.
    pub fn cancel_health_check(&mut self, device_id: DeviceId, session_id: SignSessionId) {
        if self
            .live_health_checks
            .get(&device_id)
            .is_some_and(|check| check.session_id == session_id)
        {
            self.live_health_checks.remove(&device_id);
        }
    }

    pub(super) fn recv_health_check_message(
        &mut self,
        from: DeviceId,
        message: DeviceHealthCheck,
        message_kind: &'static str,
    ) -> MessageResult<Vec<CoordinatorSend>> {
        match message {
            DeviceHealthCheck::Share {
                session_id,
                signature_share,
                replenish_nonces,
            } => {
                if self
                    .live_health_checks
                    .get(&from)
                    .map(|check| check.session_id)
                    != Some(session_id)
                {
                    return Err(Error::coordinator_invalid_message(
                        message_kind,
                        "reply to a health check we don't have",
                    ));
                }
                let check = self.live_health_checks.remove(&from).expect("just checked");

                if let Some(segment) =
                    replenish_nonces.filter(|segment| segment.stream_id == check.stream_id)
                {
                    self.mutate(Mutation::Signing(SigningMutation::NewNonces {
                        device_id: from,
                        nonce_segment: segment,
                    }));
                }

                let outcome = match check.sign_session.verify_signature_share(
                    check.tweaked_key.verification_share(check.share_index),
                    signature_share,
                ) {
                    Ok(()) => HealthCheckOutcome::Healthy,
                    Err(_) => HealthCheckOutcome::InvalidSignatureShare,
                };

                Ok(vec![CoordinatorSend::ToUser(
                    CoordinatorToUserMessage::HealthCheck {
                        session_id,
                        outcome,
                    },
                )])
            }
        }
    }
}
