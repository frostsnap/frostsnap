use embedded_storage::nor_flash::{MultiwriteNorFlash, NorFlash};
use frostsnap_comms::{HasMagicBytes, MagicBytes, MAGIC_BYTES_LEN};
use frostsnap_core::schnorr_fun::fun::{KeyPair, Scalar};
use frostsnap_embedded::{AbSlot, FlashPartition, WipeStep};

use frostsnap_core::device::DevicePrf;

#[derive(Debug, Clone, bincode::Encode, bincode::Decode)]
pub struct HeaderMagicBytes;
impl HasMagicBytes for HeaderMagicBytes {
    const MAGIC_BYTES: [u8; MAGIC_BYTES_LEN] = *b"fshead0";
    const VERSION_SIGNAL: frostsnap_comms::MagicBytesVersion = 0;
}

#[derive(Debug, Clone, bincode::Encode, bincode::Decode)]
pub struct Header {
    pub magic_bytes: MagicBytes<HeaderMagicBytes>,
    pub body: HeaderBody,
}

impl Header {
    pub fn device_keypair(&self, prf: &mut impl DevicePrf) -> KeyPair {
        KeyPair::new(match self.body {
            HeaderBody::V0 { device_id_seed } => {
                let secret_scalar_bytes =
                    prf.prf_domain("frostsnap-device-keypair", &device_id_seed);
                Scalar::from_slice_mod_order(&secret_scalar_bytes)
                    .expect("just got 32 bytes from fixed entropy hash")
                    .non_zero()
                    .expect("built using random bytes")
            }
        })
    }
}

#[derive(Debug, Clone, bincode::Encode, bincode::Decode)]
pub enum HeaderBody {
    V0 { device_id_seed: [u8; 32] },
}

impl Header {
    pub fn new(device_id_seed: [u8; 32]) -> Self {
        Header {
            magic_bytes: Default::default(),
            body: HeaderBody::V0 { device_id_seed },
        }
    }

    pub fn init(rng: &mut impl rand_core::RngCore) -> Self {
        let mut device_id_seed = [0u8; 32];
        rng.fill_bytes(&mut device_id_seed);
        Header::new(device_id_seed)
    }
}

/// Number of sectors at the front of NVS holding the header's A and B slots.
pub const HEADER_SECTORS: u32 = 2;

pub struct FlashHeader<'a, S> {
    ab: AbSlot<'a, S>,
}

impl<'a, S: NorFlash> FlashHeader<'a, S> {
    pub fn new(mut flash: FlashPartition<'a, S>) -> Self {
        flash.tag = "header";
        let ab = AbSlot::new(flash);
        Self { ab }
    }

    pub fn read_header(&self) -> Option<Header> {
        self.ab.read()
    }

    pub fn write_header(&self, header: &Header) {
        self.ab.write(header)
    }

    /// Writes a new header over slots that hold no readable one. It starts them from blank: an
    /// erase cut short can leave anything there, even an index nothing can be written after.
    pub fn init(&self, rng: &mut impl rand_core::RngCore) -> Header {
        let header = Header::init(rng);
        self.ab.write_fresh(&header);
        header
    }
}

impl<'a, S: MultiwriteNorFlash> FlashHeader<'a, S> {
    /// Makes the header unreadable without erasing it, see [`AbSlot::invalidate`], which needs the
    /// header's leading magic bytes. Boot treats a missing header over non-empty NVS as an erase
    /// cut short and finishes it, so from the first flash write on the device can't come back with
    /// its old identity and shares.
    pub fn invalidate(&self) {
        self.ab.invalidate()
    }

    /// Erases `nvs`, the rest of NVS behind the header, and then the header, in the order
    /// [`frostsnap_embedded::wipe`] explains.
    pub fn wipe(
        &self,
        nvs: &FlashPartition<'a, S>,
        chunk_sectors: u32,
        step: impl FnMut(WipeStep),
    ) {
        frostsnap_embedded::wipe(&self.ab, nvs, chunk_sectors, step)
    }
}
