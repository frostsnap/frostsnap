use crate::{
    device::DeviceSecretDerivation,
    message::signing::DeviceSigning,
    nonce_stream::{CoordNonceStreamState, NonceStreamId, NonceStreamSegment},
    SignSessionId, Versioned,
};
use alloc::vec::Vec;
use chacha20::{
    cipher::{KeyIvInit, StreamCipher},
    ChaCha20,
};
use rand_core::RngCore;
use schnorr_fun::{
    binonce,
    frost::{NonceKeyPair, PairedSecretShare, PartySignSession, SignatureShare},
    fun::prelude::*,
};

/// A job that generates nonces incrementally, can be polled for work
#[derive(Clone, Debug)]
pub struct NonceJob {
    pub stream_id: NonceStreamId,
    seed_material: RatchetSeedMaterial,
    index: u32,
    target_index: u32,
    nonces: Vec<binonce::Nonce>,
    skip_to: u32,
}

impl NonceJob {
    /// Do one unit of work - generate a single binonce
    pub fn do_work(&mut self, device_hmac: &mut impl DeviceSecretDerivation) -> bool {
        if self.index >= self.target_index {
            return true;
        }

        let current_index = self.index;

        // Derive actual nonce seed from material AND eFuse HMAC
        let actual_seed_bytes =
            device_hmac.derive_nonce_seed(self.stream_id, current_index, &self.seed_material);
        let actual_seed = ChaChaSeed::from_bytes(actual_seed_bytes);

        let mut chacha_nonce = [0u8; 12];
        chacha_nonce[0..core::mem::size_of_val(&current_index)]
            .copy_from_slice(current_index.to_le_bytes().as_ref());
        let mut chacha = ChaCha20::new(actual_seed.as_bytes().into(), &chacha_nonce.into());

        // Generate the next seed material (ratchet forward)
        let mut next_seed_material = [0u8; 32];
        chacha.apply_keystream(&mut next_seed_material);

        let mut secret_nonce_bytes = [0u8; 64];
        chacha.apply_keystream(&mut secret_nonce_bytes);
        let secret_nonce = binonce::SecretNonce::from_bytes(secret_nonce_bytes)
            .expect("computationally unreachable");

        // Update state for next iteration
        self.seed_material = next_seed_material;
        self.index += 1;

        // NOTE: This guard means that some do_work calls will go much faster
        // than others but that's ok. The point of do_work is create an upper
        // bound on how much work can be done at a time.
        if current_index >= self.skip_to {
            self.nonces
                .push(NonceKeyPair::from_secret(secret_nonce).public());
        }

        self.index >= self.target_index
    }

    /// Run the task synchronously until completion
    pub fn run_until_finished(&mut self, device_hmac: &mut impl DeviceSecretDerivation) {
        while !self.do_work(device_hmac) {}
    }

    /// Convert completed task into a NonceStreamSegment
    pub fn into_segment(self) -> NonceStreamSegment {
        assert!(
            self.index >= self.target_index,
            "into_segment called on unfinished NonceJob (generated {}/{} nonces)",
            self.index - self.skip_to,
            self.target_index - self.skip_to
        );
        NonceStreamSegment {
            stream_id: self.stream_id,
            index: self.skip_to,
            nonces: self.nonces.into(),
        }
    }
}

/// A batch of nonce generation jobs that will produce a single NonceResponse
#[derive(Clone, Debug)]
pub struct NonceJobBatch {
    tasks: Vec<NonceJob>,
    current_task_index: usize,
    /// The id of the request the batch answers, if it had one
    request_id: Option<u64>,
}

impl NonceJobBatch {
    pub fn new(tasks: Vec<NonceJob>, request_id: Option<u64>) -> Self {
        Self {
            tasks,
            current_task_index: 0,
            request_id,
        }
    }

    /// Do one unit of work - generate a single nonce from the current task
    pub fn do_work(&mut self, device_hmac: &mut impl DeviceSecretDerivation) -> bool {
        if let Some(task) = self.tasks.get_mut(self.current_task_index) {
            if task.do_work(device_hmac) {
                // Current task finished, move to next
                self.current_task_index += 1;
            }
        }
        // Return true when ALL tasks are complete
        self.current_task_index >= self.tasks.len()
    }

    /// Run all tasks synchronously until completion
    pub fn run_until_finished(&mut self, device_hmac: &mut impl DeviceSecretDerivation) {
        while !self.do_work(device_hmac) {}
    }

    /// Convert completed batch into NonceStreamSegments
    pub fn into_segments(self) -> Vec<NonceStreamSegment> {
        assert!(
            self.current_task_index >= self.tasks.len(),
            "into_segments called on unfinished NonceJobBatch ({}/{} tasks complete)",
            self.current_task_index,
            self.tasks.len()
        );
        self.tasks.into_iter().map(|t| t.into_segment()).collect()
    }

    /// The answer to the request, once the batch is complete. It echoes the request's id.
    pub fn into_response(self) -> DeviceSigning {
        DeviceSigning::nonce_response(self.request_id, self.into_segments())
    }
}

/// Raw seed material that gets ratcheted forward and stored between uses.
/// This is passed through HMAC to derive the actual ChaChaSeed.
pub type RatchetSeedMaterial = [u8; 32];

#[derive(bincode::Encode, bincode::Decode, Copy, Clone, Debug, PartialEq)]
pub struct ChaChaSeed([u8; 32]);

impl ChaChaSeed {
    pub fn new(rng: &mut impl RngCore) -> Self {
        let mut seed = [0u8; 32];
        rng.fill_bytes(&mut seed);
        Self(seed)
    }

    /// Only for deserialization or when we ratchet up
    pub fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

#[derive(Clone, Debug, PartialEq, bincode::Encode, bincode::Decode)]
pub struct SecretNonceSlot {
    pub index: u32,
    pub nonce_stream_id: NonceStreamId,
    pub ratchet_prg_seed_material: RatchetSeedMaterial,
    /// for clearing slots based on least recently used
    pub last_used: u32,
    pub signing_state: Option<SigningState>,
}

#[derive(Clone, Debug, PartialEq, bincode::Encode, bincode::Decode)]
pub struct SigningState {
    pub session_id: SignSessionId,
    pub signature_shares: Vec<SignatureShare>,
}

pub trait NonceStreamSlot {
    fn read_slot_versioned(&mut self) -> Option<Versioned<SecretNonceSlot>>;
    fn write_slot_versioned(&mut self, value: Versioned<&SecretNonceSlot>);
    fn read_slot(&mut self) -> Option<SecretNonceSlot> {
        match self.read_slot_versioned()? {
            Versioned::V0(v) => Some(v),
        }
    }

    fn write_slot(&mut self, value: &SecretNonceSlot) {
        self.write_slot_versioned(Versioned::V0(value))
    }

    fn initialize(&mut self, stream_id: NonceStreamId, last_used: u32, rng: &mut impl RngCore) {
        let mut ratchet_prg_seed_material: RatchetSeedMaterial = [0u8; 32];
        rng.fill_bytes(&mut ratchet_prg_seed_material);
        let value = SecretNonceSlot {
            index: 0,
            nonce_stream_id: stream_id,
            ratchet_prg_seed_material,
            last_used,
            signing_state: None,
        };
        self.write_slot(&value);
    }

    fn reconcile_coord_nonce_stream_state(
        &mut self,
        state: CoordNonceStreamState,
        nonce_batch_size: u32,
    ) -> Option<NonceJob> {
        let value = self.read_slot()?;
        let our_index = value.index;
        if our_index > state.index || state.remaining < nonce_batch_size {
            // Never hand out nonces below the coordinator's index. If we're behind it our slot may
            // have been rolled back after we signed with them, and they'd be reused.
            let start = our_index.max(state.index);
            // The coordinator's index is untrusted. Too near the end of the stream there's no room
            // for a batch, and making one would panic.
            value.are_nonces_available(start, nonce_batch_size).ok()?;
            Some(value.nonce_task(Some(start), nonce_batch_size as usize))
        } else {
            None
        }
    }

    fn nonce_stream_id(&mut self) -> Option<NonceStreamId> {
        self.read_slot().map(|value| value.nonce_stream_id)
    }

    fn sign_guaranteeing_nonces_destroyed(
        &mut self,
        session_id: SignSessionId,
        coord_nonce_state: CoordNonceStreamState,
        last_used: u32,
        sessions: impl IntoIterator<Item = (PairedSecretShare<EvenY>, PartySignSession)>,
        device_hmac: &mut impl DeviceSecretDerivation,
        nonce_batch_size: u32,
    ) -> Result<(Vec<SignatureShare>, Option<NonceJob>), NoncesUnavailable> {
        let slot_value = self
            .read_slot()
            .expect("cannot sign with uninitialized slot");
        assert_eq!(
            coord_nonce_state.stream_id, slot_value.nonce_stream_id,
            "wrong stream id"
        );

        // Check if we have cached signatures for this session first
        let with_signatures = match &slot_value.signing_state {
            Some(SigningState {
                session_id: saved_session_id,
                ..
            }) if *saved_session_id == session_id => {
                // We've already got the signatures for this session on flash so we don't need to
                // sign. But this doesn't mean we don't need to write it to flash again. We don't
                // know that the previous state was erased. So we may redundantly rewrite it but
                // that's ok.
                slot_value
            }
            _ => {
                // Only check nonce availability if we're not using cached signatures
                if coord_nonce_state.index < slot_value.index {
                    return Err(NoncesUnavailable::IndexUsed {
                        current: slot_value.index,
                        requested: coord_nonce_state.index,
                    });
                }
                let mut nonce_iter = slot_value
                    .iter_secret_nonces(device_hmac)
                    .skip((coord_nonce_state.index - slot_value.index) as usize);
                let mut signature_shares = vec![];
                let mut next_prg_state: Option<(u32, RatchetSeedMaterial)> = None;

                for (secret_share, session) in sessions.into_iter() {
                    let (current_index, secret_nonce, next_seed_material) = nonce_iter
                        .next()
                        .expect("tried to sign with nonces out of range");
                    let next_index = current_index + 1;
                    next_prg_state = Some((next_index, next_seed_material));
                    let signature_share = session.sign(&secret_share, secret_nonce);
                    // TODO: verify the signature share as a sanity check
                    signature_shares.push(signature_share);
                }

                if signature_shares.is_empty() {
                    panic!("sign sessions must not be empty");
                }

                let (next_index, next_prg_seed_material) = next_prg_state.unwrap();
                SecretNonceSlot {
                    nonce_stream_id: slot_value.nonce_stream_id,
                    index: next_index,
                    last_used,
                    ratchet_prg_seed_material: next_prg_seed_material,
                    signing_state: Some(SigningState {
                        session_id,
                        signature_shares,
                    }),
                }
            }
        };

        self.write_slot(&with_signatures);

        // XXX Read the slot back in to be 100% certain it was written
        let read_back_state = self.read_slot().expect("guaranteed");

        assert_eq!(
            read_back_state, with_signatures,
            "signature shares should have been read the same as written"
        );

        let signature_shares = read_back_state
            .signing_state
            .expect("guaranteed")
            .signature_shares;

        let replenishment =
            self.reconcile_coord_nonce_stream_state(coord_nonce_state, nonce_batch_size);
        Ok((signature_shares, replenishment))
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct AbSlots<S> {
    slots: Vec<S>,
    last_used: u32,
}

impl<S: NonceStreamSlot> AbSlots<S> {
    pub fn new(mut slots: Vec<S>) -> Self {
        let last_used = slots
            .iter_mut()
            .filter_map(|slot| slot.read_slot().map(|v| v.last_used))
            .max()
            .unwrap_or(0);
        Self {
            slots: slots.into_iter().collect(),
            last_used,
        }
    }

    pub fn sign_guaranteeing_nonces_destroyed(
        &mut self,
        session_id: SignSessionId,
        coord_nonce_state: CoordNonceStreamState,
        sessions: impl IntoIterator<Item = (PairedSecretShare<EvenY>, PartySignSession)>,
        device_hmac: &mut impl DeviceSecretDerivation,
        nonce_batch_size: u32,
    ) -> Result<(Vec<SignatureShare>, Option<NonceJob>), NoncesUnavailable> {
        let last_used = self.last_used + 1;
        let slot = self
            .get(coord_nonce_state.stream_id)
            .ok_or(NoncesUnavailable::Overflow)?; // Using Overflow as a placeholder for "stream not found"
        let out = slot.sign_guaranteeing_nonces_destroyed(
            session_id,
            coord_nonce_state,
            last_used,
            sessions,
            device_hmac,
            nonce_batch_size,
        )?;
        self.last_used = last_used;
        Ok(out)
    }

    fn increment_last_used(&mut self) -> u32 {
        self.last_used += 1;
        self.last_used
    }

    pub fn get_or_create(&mut self, stream_id: NonceStreamId, rng: &mut impl RngCore) -> &mut S {
        // the algorithm is to find the first empty slot or to choose the one with the lowest `last_used`
        let mut i = 0;
        let mut lowest_last_used = u32::MAX;
        let mut idx_lowest_last_used = 0;
        let last_used = self.increment_last_used();
        let found = loop {
            if i >= self.slots.len() {
                break None;
            }
            let ab_slot = &mut self.slots[i];
            let value = ab_slot.read_slot();
            match value {
                Some(value) => {
                    if value.nonce_stream_id == stream_id {
                        break Some(i);
                    } else if value.last_used < lowest_last_used {
                        idx_lowest_last_used = i;
                        lowest_last_used = value.last_used;
                    }
                }
                None => {
                    ab_slot.initialize(stream_id, last_used, rng);
                    break Some(i);
                }
            }
            i += 1;
        };

        match found {
            Some(i) => &mut self.slots[i],
            None => {
                let ab_slot = &mut self.slots[idx_lowest_last_used];
                ab_slot.initialize(stream_id, last_used, rng);
                ab_slot
            }
        }
    }

    pub fn get(&mut self, stream_id: NonceStreamId) -> Option<&mut S> {
        //XXX: clippy is wrong about this
        #[allow(clippy::manual_find)]
        for slot in &mut self.slots {
            if slot.nonce_stream_id() == Some(stream_id) {
                return Some(slot);
            }
        }
        None
    }

    pub fn all_stream_ids(&mut self) -> impl Iterator<Item = NonceStreamId> + '_ {
        self.slots
            .iter_mut()
            .filter_map(|slot| slot.nonce_stream_id())
    }

    pub fn total_slots(&self) -> usize {
        self.slots.len()
    }
}

impl SecretNonceSlot {
    fn iter_secret_nonces<'a>(
        &'a self,
        device_hmac: &'a mut impl DeviceSecretDerivation,
    ) -> impl Iterator<Item = (u32, binonce::SecretNonce, RatchetSeedMaterial)> + 'a {
        let mut seed_material = self.ratchet_prg_seed_material;
        let mut index = self.index;

        core::iter::from_fn(move || {
            if index == u32::MAX {
                return None;
            }

            let current_index = index;

            // Derive actual nonce seed from material AND eFuse HMAC
            let actual_seed_bytes =
                device_hmac.derive_nonce_seed(self.nonce_stream_id, current_index, &seed_material);
            let actual_seed = ChaChaSeed::from_bytes(actual_seed_bytes);

            let mut chacha_nonce = [0u8; 12];
            chacha_nonce[0..core::mem::size_of_val(&current_index)]
                .copy_from_slice(current_index.to_le_bytes().as_ref());
            let mut chacha = ChaCha20::new(actual_seed.as_bytes().into(), &chacha_nonce.into());

            // Generate the next seed material (ratchet forward)
            let mut next_seed_material = [0u8; 32];
            chacha.apply_keystream(&mut next_seed_material);

            let mut secret_nonce_bytes = [0u8; 64];
            chacha.apply_keystream(&mut secret_nonce_bytes);
            let secret_nonce = binonce::SecretNonce::from_bytes(secret_nonce_bytes)
                .expect("computationally unreachable");

            seed_material = next_seed_material;
            index += 1;

            Some((current_index, secret_nonce, next_seed_material))
        })
    }

    pub fn are_nonces_available(&self, index: u32, n: u32) -> Result<(), NoncesUnavailable> {
        let current = self.index;
        let requested = index;
        if requested < current {
            return Err(NoncesUnavailable::IndexUsed { current, requested });
        }
        if index.saturating_add(n) == u32::MAX {
            return Err(NoncesUnavailable::Overflow);
        }
        Ok(())
    }

    pub fn nonce_task(&self, start: Option<u32>, length: usize) -> NonceJob {
        let start = start.unwrap_or(self.index);
        if start < self.index {
            panic!("can't iterate erased nonces");
        }
        let last = start.saturating_add(length.try_into().expect("length not too big"));
        if last == u32::MAX {
            panic!("cannot have an index at u32::MAX");
        }

        NonceJob {
            stream_id: self.nonce_stream_id,
            seed_material: self.ratchet_prg_seed_material,
            // Start from the slot's current index, not the requested start
            // The task will skip forward as needed
            index: self.index,
            target_index: last,
            nonces: Vec::with_capacity(length),
            skip_to: start,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Default)]
pub struct MemoryNonceSlot {
    inner: Option<Versioned<SecretNonceSlot>>,
}

impl NonceStreamSlot for MemoryNonceSlot {
    fn read_slot_versioned(&mut self) -> Option<Versioned<SecretNonceSlot>> {
        self.inner.clone()
    }

    fn write_slot_versioned(&mut self, value: Versioned<&SecretNonceSlot>) {
        self.inner = Some(value.cloned())
    }
}

#[derive(Clone, Debug)]
pub enum NoncesUnavailable {
    IndexUsed { current: u32, requested: u32 },
    Overflow,
}

impl core::fmt::Display for NoncesUnavailable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            NoncesUnavailable::IndexUsed { current, requested } => {
                write!(
                    f,
                    "Attempt to reuse nonces! Current index: {current}. Requested: {requested}."
                )
            }
            NoncesUnavailable::Overflow => {
                write!(f, "nonces were requested beyond the final index")
            }
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for NoncesUnavailable {}

#[cfg(test)]
mod test {
    use super::*;
    use crate::device::DevicePrf;
    use sha2::{Digest, Sha256};

    const BATCH: u32 = 10;
    const STREAM_ID: NonceStreamId = NonceStreamId([1; 16]);

    struct Sha256Prf;

    impl DevicePrf for Sha256Prf {
        fn prf(&mut self, message: &[&[u8]]) -> [u8; 32] {
            let mut hash = Sha256::new();
            for part in message {
                hash.update(part);
            }
            hash.finalize().into()
        }
    }

    fn slot_at(index: u32) -> SecretNonceSlot {
        SecretNonceSlot {
            index,
            nonce_stream_id: STREAM_ID,
            ratchet_prg_seed_material: [2; 32],
            last_used: 0,
            signing_state: None,
        }
    }

    /// The job a slot at `our_index` answers the coordinator with.
    fn reconcile_job(our_index: u32, coord_index: u32, remaining: u32) -> Option<NonceJob> {
        let mut slot = MemoryNonceSlot::default();
        slot.write_slot(&slot_at(our_index));
        let state = CoordNonceStreamState {
            stream_id: STREAM_ID,
            index: coord_index,
            remaining,
        };
        slot.reconcile_coord_nonce_stream_state(state, BATCH)
    }

    /// The start and length of the segment a slot at `our_index` answers the coordinator with.
    fn reconcile(our_index: u32, coord_index: u32, remaining: u32) -> Option<(u32, u32)> {
        let mut job = reconcile_job(our_index, coord_index, remaining)?;
        job.run_until_finished(&mut Sha256Prf);
        let segment = job.into_segment();
        Some((segment.index, segment.nonces.len() as u32))
    }

    /// Our slot may have been rolled back after we signed with the nonces below the coordinator's
    /// index, so handing them out again would reuse them.
    #[test]
    fn a_device_behind_the_coordinator_never_hands_out_nonces_below_its_index() {
        assert_eq!(reconcile(10, 50, 0), Some((50, BATCH)));
        assert_eq!(reconcile(10, 50, BATCH - 1), Some((50, BATCH)));
        assert_eq!(reconcile(10, 50, BATCH), None);
    }

    /// The coordinator's index is untrusted, and no batch may reach the stream's last index.
    #[test]
    fn a_coordinator_index_at_the_end_of_the_stream_gets_no_nonces_rather_than_a_panic() {
        for coord_index in [u32::MAX - BATCH, u32::MAX - 1, u32::MAX] {
            assert!(reconcile_job(10, coord_index, 0).is_none());
        }
        // Not run: it would ratchet through nearly the whole stream.
        let last_batch = reconcile_job(10, u32::MAX - BATCH - 1, 0).expect("room for a batch");
        assert_eq!(last_batch.target_index, u32::MAX - 1);
    }

    #[test]
    fn a_device_ahead_of_the_coordinator_hands_out_a_batch_from_its_own_index() {
        assert_eq!(reconcile(50, 10, 0), Some((50, BATCH)));
        assert_eq!(reconcile(50, 10, BATCH), Some((50, BATCH)));
    }

    #[test]
    fn a_device_level_with_the_coordinator_tops_it_up_only_when_it_is_short() {
        assert_eq!(reconcile(10, 10, BATCH - 1), Some((10, BATCH)));
        assert_eq!(reconcile(10, 10, BATCH), None);
    }

    #[test]
    fn a_job_that_skips_ahead_makes_the_nonces_the_slot_signs_with() {
        let slot = slot_at(10);
        let mut job = slot.nonce_task(Some(50), 3);
        job.run_until_finished(&mut Sha256Prf);
        let made: Vec<_> = job.into_segment().nonces.into();

        let signs_with: Vec<_> = slot
            .iter_secret_nonces(&mut Sha256Prf)
            .skip(40)
            .take(3)
            .map(|(_, secret_nonce, _)| NonceKeyPair::from_secret(secret_nonce).public())
            .collect();
        assert_eq!(made, signs_with);
    }
}
