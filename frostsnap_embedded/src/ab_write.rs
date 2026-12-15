use crate::FlashPartition;
use embedded_storage::nor_flash::{MultiwriteNorFlash, NorFlash};
pub const ABWRITE_BINCODE_CONFIG: bincode::config::Configuration<
    bincode::config::LittleEndian,
    bincode::config::Fixint,
    bincode::config::NoLimit,
> = bincode::config::standard().with_fixed_int_encoding();

/// Manages two writable sectors of persistent storage such that we make sure the state of the system we're managing is never lost.
/// The new state is first written, if that succeeds we finally write over the previous state.
#[derive(Clone, Debug)]
pub struct AbSlot<'a, S> {
    slots: [Slot<'a, S>; 2],
}

impl<'a, S: NorFlash> AbSlot<'a, S> {
    pub fn new(mut partition: FlashPartition<'a, S>) -> Self {
        assert!(partition.n_sectors() >= 2);
        assert_eq!(
            partition.n_sectors() % 2,
            0,
            "ab-write partition sector size must be divisible by 2"
        );
        let slot_size = partition.n_sectors() / 2;
        let b_slot = Slot {
            flash: partition.split_off_end(slot_size),
        };
        let a_slot = Slot { flash: partition };

        Self {
            slots: [a_slot, b_slot],
        }
    }

    pub fn write<T>(&self, value: &T)
    where
        T: bincode::Encode,
    {
        let (next_slot, next_index) = match self.current_slot_and_index() {
            Some((current_slot, current_index)) => {
                let next_slot = (current_slot + 1) % 2;
                let next_index = current_index + 1;
                if next_index == u32::MAX {
                    panic!("slot has been written too many times");
                }
                (next_slot, next_index)
            }
            None => (0, 0),
        };

        let slot_value = SlotValue {
            index: next_index,
            value,
        };
        let other_slot = (next_slot + 1) % 2;
        self.slots[next_slot].write(slot_value);
        self.slots[other_slot].write(slot_value);
    }

    /// Erases both slots and writes `value` as the first value. For slots that hold nothing
    /// readable but may hold anything else: an erase cut short can leave a slot with any index,
    /// even one that [`write`](Self::write) can't go past.
    pub fn write_fresh<T>(&self, value: &T)
    where
        T: bincode::Encode,
    {
        self.erase_slots();
        self.write(value);
    }

    fn erase_slots(&self) {
        for slot in &self.slots {
            slot.flash.erase_all().expect("must erase");
        }
    }

    pub fn read<T: bincode::Decode<()>>(&self) -> Option<T> {
        let current_slot = self.current_slot_and_index().map_or(0, |(slot, _)| slot);
        let slot_value = self.slots[current_slot].read();
        slot_value.map(|slot_value| slot_value.value)
    }

    /// Picks the slot holding the newest write and its index. Both the read and
    /// write paths rely on this single source of truth: keeping the selection
    /// logic in one place is what stops the two paths from disagreeing about
    /// which slot is current (a disagreement is how a nonce index gets reused).
    fn current_slot_and_index(&self) -> Option<(usize, u32)> {
        let a_index = self.slots[0].read_index();
        let b_index = self.slots[1].read_index();
        // `Option` ranks `None` below every `Some`, so an empty slot is older
        // than any written one — otherwise a crash mid-erase would make us
        // forget the index held in the surviving slot and reuse it.
        if b_index > a_index {
            Some((1, b_index?))
        } else {
            Some((0, a_index?))
        }
    }
}

impl<S: MultiwriteNorFlash> AbSlot<'_, S> {
    /// Makes the value unreadable in place, without erasing anything: `read` finds nothing from
    /// the first write on. It zeroes the first word of the current slot's value, then the other
    /// slot's. NOR flash clears bits without an erase, so each is a single word write, and the
    /// slots keep their indexes, so `read` still picks the current one but can no longer decode
    /// it.
    ///
    /// Erasing the slots one after the other instead would let `read` pick the copy in the other
    /// slot once the first is gone. Erasing them straight after this isn't safe either: an erase
    /// cut short leaves its sector undefined, which can set the bits of a zeroed start back and
    /// raise the index. So the zeroed slots stay as they are, the record that the value is going,
    /// until whatever the value guards is gone too. [`wipe`] erases them last.
    ///
    /// Only a `T` whose encoding can't start with a zero word stops decoding. A value led by
    /// [`MagicBytes`](frostsnap_comms::MagicBytes) meets that.
    pub fn invalidate(&self) {
        let current = self.current_slot_and_index().map_or(0, |(slot, _)| slot);
        self.slots[current].zero_value_head();
        self.slots[(current + 1) % 2].zero_value_head();
    }
}

/// How far [`wipe`] has got.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WipeStep {
    /// The header can't be read, and stays that way until the data is gone.
    HeaderInvalidated,
    /// This many of the data's sectors are erased.
    DataErased(u32),
}

/// Erases `data` and the `header` in front of it in an order where no power cut, and no erase it
/// cuts short, leaves a readable header over data that isn't erased.
///
/// 1. [`AbSlot::invalidate`] the header. This is the commit point: from its first write on the
///    header can't be read.
/// 2. Erase the data, `chunk_sectors` at a time.
/// 3. Erase the header's slots, now that there's nothing left for a header to open. An erase cut
///    short that brings one back leaves a header over empty data.
///
/// It relies on whoever boots next treating a missing header over data that isn't empty as a wipe
/// to finish, and a missing one over empty data as nothing to keep, starting the new header with
/// [`AbSlot::write_fresh`]: a torn erase of the header can leave anything in its slots. `step`
/// hears as each stage is done.
pub fn wipe<S: MultiwriteNorFlash>(
    header: &AbSlot<'_, S>,
    data: &FlashPartition<'_, S>,
    chunk_sectors: u32,
    mut step: impl FnMut(WipeStep),
) {
    header.invalidate();
    step(WipeStep::HeaderInvalidated);
    let n_sectors = data.n_sectors();
    let mut erased = 0;
    while erased < n_sectors {
        let count = chunk_sectors.min(n_sectors - erased);
        data.erase_sectors(erased, count).expect("must erase");
        erased += count;
        step(WipeStep::DataErased(erased));
    }
    header.erase_slots();
}

#[derive(Clone, Debug)]
struct Slot<'a, S> {
    flash: FlashPartition<'a, S>,
}

impl<S: NorFlash> Slot<'_, S> {
    // TODO: justify no error type here
    pub fn read<T: bincode::Decode<()>>(&self) -> Option<SlotValue<T>> {
        let value = bincode::decode_from_reader::<SlotValue<T>, _, _>(
            self.flash.bincode_reader(),
            ABWRITE_BINCODE_CONFIG,
        )
        .ok()?;

        if value.index == u32::MAX {
            None
        } else {
            Some(value)
        }
    }

    pub fn write<T: bincode::Encode>(&self, value: SlotValue<T>) {
        self.flash.erase_all().expect("must erase");
        let mut writer = self.flash.bincode_writer_remember_to_flush::<256>();
        bincode::encode_into_writer(&value, &mut writer, ABWRITE_BINCODE_CONFIG)
            .expect("will encode");
        writer.flush().expect("will flush all writes");
    }

    /// Clears the first word of the value, leaving the index before it untouched.
    fn zero_value_head(&self)
    where
        S: MultiwriteNorFlash,
    {
        self.flash
            .nor_write(SLOT_INDEX_LEN, &ZERO_WORD)
            .expect("must write");
    }

    fn read_index(&self) -> Option<u32> {
        let index = bincode::decode_from_reader::<u32, _, _>(
            self.flash.bincode_reader(),
            ABWRITE_BINCODE_CONFIG,
        )
        .expect("should always be able to read an int");

        if index == u32::MAX {
            None
        } else {
            Some(index)
        }
    }
}

/// Bytes the index takes at the start of a slot, under [`ABWRITE_BINCODE_CONFIG`]'s fixed-width
/// integers.
const SLOT_INDEX_LEN: u32 = core::mem::size_of::<u32>() as u32;

/// One flash word, the smallest write, with every bit cleared.
const ZERO_WORD: [u8; 4] = [0; 4];

#[derive(Clone, Copy, Debug, bincode::Encode, bincode::Decode)]
struct SlotValue<T> {
    // the Sector with the newest index is chosen
    index: u32,
    value: T,
}

#[cfg(test)]
mod test {
    use super::*;
    use crate::test::TestNorFlash;
    use alloc::{boxed::Box, vec::Vec};
    use core::cell::RefCell;
    use embedded_storage::nor_flash;
    use frostsnap_comms::{HasMagicBytes, MagicBytes, MAGIC_BYTES_LEN};

    /// The highest index actually committed to flash, or `None` if both slots
    /// are empty. `Option<u32>` orders `None` below every `Some`, so this is
    /// exactly the value the recovery logic is supposed to track.
    fn committed_index<S: NorFlash>(ab: &AbSlot<'_, S>) -> Option<u32> {
        ab.slots[0]
            .read_index()
            .into_iter()
            .chain(ab.slots[1].read_index())
            .max()
    }

    #[test]
    fn write_roundtrip_advances_index() {
        let flash = RefCell::new(TestNorFlash::new());
        let ab = AbSlot::new(FlashPartition::new(&flash, 0, 2, "ab-test"));

        ab.write(&100u32);
        assert_eq!(ab.read::<u32>(), Some(100));
        assert_eq!(committed_index(&ab), Some(0));

        ab.write(&200u32);
        assert_eq!(ab.read::<u32>(), Some(200));
        assert_eq!(committed_index(&ab), Some(1));
    }

    /// After an interrupted write the two slots end up at different indexes. A
    /// subsequent completed write must advance past the highest index ever
    /// committed and never reuse one — reusing an index here means reusing a
    /// nonce, which leaks the secret share. Run for both orientations so the
    /// test fails whichever slot the recovery logic is blind to.
    #[test]
    fn completed_write_after_torn_write_never_reuses_index() {
        for newer_slot in [0, 1] {
            let flash = RefCell::new(TestNorFlash::new());
            let ab = AbSlot::new(FlashPartition::new(&flash, 0, 2, "ab-test"));

            ab.write(&100u32);
            ab.write(&200u32);

            // Power loss part way through writing 300: only one slot got the
            // new value, leaving the slots at different indexes. `write()` must
            // consult *both* slots to discover the true newest index.
            ab.slots[newer_slot].write(SlotValue {
                index: 2,
                value: &300u32,
            });

            assert_eq!(committed_index(&ab), Some(2));
            assert_eq!(ab.read::<u32>(), Some(300));

            ab.write(&400u32);

            assert_eq!(ab.read::<u32>(), Some(400));
            assert!(
                committed_index(&ab) > Some(2),
                "completed write reused index 2 (torn write left slot {newer_slot} newer)"
            );
        }
    }

    /// A crash can land after a slot is erased but before it is rewritten,
    /// leaving it empty while the other slot still holds the committed value.
    /// Recovery must keep the surviving value and must not reset the index to
    /// 0: a reset would give the next write a lower index than the stale slot,
    /// so a later interrupted write could win with old data still in place.
    #[test]
    fn recovers_when_one_slot_is_empty() {
        for empty_slot in [0, 1] {
            let flash = RefCell::new(TestNorFlash::new());
            let ab = AbSlot::new(FlashPartition::new(&flash, 0, 2, "ab-test"));

            ab.write(&100u32);
            ab.write(&200u32);

            ab.slots[empty_slot].flash.erase_all().unwrap();

            assert_eq!(committed_index(&ab), Some(1));
            assert_eq!(ab.read::<u32>(), Some(200));

            ab.write(&300u32);

            assert_eq!(ab.read::<u32>(), Some(300));
            assert!(
                committed_index(&ab) > Some(1),
                "recovery from empty slot {empty_slot} reset the index instead of advancing it"
            );
        }
    }

    /// What an erase that loses power part way through leaves in its sector. Flash makes no
    /// promise about it, and erasing only sets bits, so the tests try the outcomes worst for a
    /// wipe.
    #[derive(Clone, Copy, Debug)]
    enum TornErase {
        /// The sector is as it was.
        Untouched,
        /// These bits of the index came up, and the rest of the sector is as it was. A higher
        /// index can make `read` pick the slot.
        IndexBitsSet(u32),
        /// Every bit the sector had before the wipe started came back, and these bits of the index
        /// came up as well: a zeroed value is whole again, in the slot `read` picks.
        Restored { index_bits: u32 },
    }

    const TORN_ERASES: [TornErase; 5] = [
        TornErase::Untouched,
        TornErase::IndexBitsSet(0b10),
        TornErase::IndexBitsSet(0x7fff_fff0),
        // The highest index there can be, as `u32::MAX` means an empty slot: nothing can be
        // written after it.
        TornErase::IndexBitsSet(u32::MAX - 1),
        TornErase::Restored { index_bits: 0b10 },
    ];

    /// Where the power is at for the next flash operation.
    enum Power {
        On,
        Failing,
        Off,
    }

    /// Flash that loses power after `ops_left` erases and writes. The operation the power fails
    /// during is torn: an erase as `torn_erase` says, a write not at all. Every later one is
    /// dropped.
    struct PowerCutFlash {
        flash: TestNorFlash,
        /// The contents before the wipe, which [`TornErase::Restored`] brings back.
        before: Box<[u8; 4096 * 4]>,
        ops_left: usize,
        torn_erase: TornErase,
        failed: bool,
    }

    impl PowerCutFlash {
        fn new() -> Self {
            let flash = TestNorFlash::new();
            Self {
                before: flash.0.clone(),
                flash,
                ops_left: usize::MAX,
                torn_erase: TornErase::Untouched,
                failed: false,
            }
        }

        fn remember_before(&mut self) {
            self.before = self.flash.0.clone();
        }

        fn cut_after(&mut self, ops: usize, torn_erase: TornErase) {
            self.ops_left = ops;
            self.torn_erase = torn_erase;
        }

        fn restore_power(&mut self) {
            self.ops_left = usize::MAX;
            self.failed = false;
        }

        fn next_op(&mut self) -> Power {
            if self.ops_left > 0 {
                self.ops_left -= 1;
                Power::On
            } else if !self.failed {
                self.failed = true;
                Power::Failing
            } else {
                Power::Off
            }
        }

        fn tear_erase(&mut self, from: u32, to: u32) {
            let (from, to) = (from as usize, to as usize);
            let index_bits = match self.torn_erase {
                TornErase::Untouched => return,
                TornErase::IndexBitsSet(bits) => bits,
                TornErase::Restored { index_bits } => {
                    for (byte, before) in self.flash.0[from..to]
                        .iter_mut()
                        .zip(&self.before[from..to])
                    {
                        *byte |= before;
                    }
                    index_bits
                }
            };
            let index = &mut self.flash.0[from..from + SLOT_INDEX_LEN as usize];
            for (byte, bits) in index.iter_mut().zip(index_bits.to_le_bytes()) {
                *byte |= bits;
            }
        }
    }

    impl nor_flash::ErrorType for PowerCutFlash {
        type Error = core::convert::Infallible;
    }

    impl nor_flash::ReadNorFlash for PowerCutFlash {
        const READ_SIZE: usize = TestNorFlash::READ_SIZE;

        fn read(&mut self, offset: u32, bytes: &mut [u8]) -> Result<(), Self::Error> {
            self.flash.read(offset, bytes)
        }

        fn capacity(&self) -> usize {
            self.flash.capacity()
        }
    }

    impl nor_flash::NorFlash for PowerCutFlash {
        const WRITE_SIZE: usize = TestNorFlash::WRITE_SIZE;
        const ERASE_SIZE: usize = TestNorFlash::ERASE_SIZE;

        fn erase(&mut self, from: u32, to: u32) -> Result<(), Self::Error> {
            match self.next_op() {
                Power::On => self.flash.erase(from, to)?,
                Power::Failing => self.tear_erase(from, to),
                Power::Off => {}
            }
            Ok(())
        }

        fn write(&mut self, offset: u32, bytes: &[u8]) -> Result<(), Self::Error> {
            if let Power::On = self.next_op() {
                self.flash.write(offset, bytes)?;
            }
            Ok(())
        }
    }

    impl nor_flash::MultiwriteNorFlash for PowerCutFlash {}

    struct TestMagicBytes;
    impl HasMagicBytes for TestMagicBytes {
        const MAGIC_BYTES: [u8; MAGIC_BYTES_LEN] = *b"abtest0";
        const VERSION_SIGNAL: frostsnap_comms::MagicBytesVersion = 0;
    }

    /// Led by magic bytes, like the device header.
    #[derive(bincode::Encode, bincode::Decode)]
    struct Led {
        magic_bytes: MagicBytes<TestMagicBytes>,
        body: u32,
    }

    fn led(body: u32) -> Led {
        Led {
            magic_bytes: MagicBytes::default(),
            body,
        }
    }

    /// Puts an [`AbSlot`] holding `led(7)` into one of the states a wipe can start from.
    type Setup = fn(&AbSlot<'_, PowerCutFlash>);

    /// The slot states a header can be in when a wipe starts: both copies equal after a completed
    /// write, either one newer after a torn write, or only one left after a torn erase.
    fn start_states() -> [(&'static str, Setup); 5] {
        [
            ("both slots equal", |ab| ab.write(&led(7))),
            ("slot A newer", |ab| {
                ab.write(&led(6));
                ab.slots[0].write(SlotValue {
                    index: 1,
                    value: led(7),
                });
            }),
            ("slot B newer", |ab| {
                ab.write(&led(6));
                ab.slots[1].write(SlotValue {
                    index: 1,
                    value: led(7),
                });
            }),
            ("only slot A", |ab| {
                ab.write(&led(7));
                ab.slots[1].flash.erase_all().unwrap();
            }),
            ("only slot B", |ab| {
                ab.write(&led(7));
                ab.slots[0].flash.erase_all().unwrap();
            }),
        ]
    }

    /// A header in the first two sectors with data, which a wipe has to get rid of, behind it.
    fn header_and_data(
        flash: &RefCell<PowerCutFlash>,
    ) -> (AbSlot<'_, PowerCutFlash>, FlashPartition<'_, PowerCutFlash>) {
        let header = AbSlot::new(FlashPartition::new(flash, 0, 2, "header"));
        let data = FlashPartition::new(flash, 2, 2, "data");
        (header, data)
    }

    fn start(setup: Setup) -> RefCell<PowerCutFlash> {
        let flash = RefCell::new(PowerCutFlash::new());
        let (header, data) = header_and_data(&flash);
        setup(&header);
        for sector in 0..data.n_sectors() {
            data.nor_write(sector * 4096, b"keys").unwrap();
        }
        flash.borrow_mut().remember_before();
        flash
    }

    /// Wipe one sector at a time, so a cut can land between data sectors.
    const CHUNK_SECTORS: u32 = 1;
    /// Two header writes, two data erases, two header erases.
    const WIPE_OPS: usize = 6;

    #[test]
    fn invalidate_leaves_nothing_readable_after_any_power_cut() {
        for (name, setup) in start_states() {
            // A zero write for each slot.
            for cut_after in 0..=2 {
                let flash = start(setup);
                let (header, _) = header_and_data(&flash);

                flash
                    .borrow_mut()
                    .cut_after(cut_after, TornErase::Untouched);
                header.invalidate();
                flash.borrow_mut().restore_power();

                let read = header.read::<Led>().map(|led| led.body);
                if cut_after == 0 {
                    assert_eq!(read, Some(7), "{name}: nothing ran yet");
                } else {
                    assert_eq!(read, None, "{name}: readable after a cut at op {cut_after}");
                }
            }
        }
    }

    #[test]
    fn completed_wipe_leaves_everything_blank() {
        for (name, setup) in start_states() {
            let flash = start(setup);
            let (header, data) = header_and_data(&flash);
            let mut steps = vec![];
            wipe(&header, &data, CHUNK_SECTORS, |step| steps.push(step));
            assert!(
                FlashPartition::new(&flash, 0, 4, "all").is_empty().unwrap(),
                "{name}"
            );
            assert_eq!(
                steps,
                [
                    WipeStep::HeaderInvalidated,
                    WipeStep::DataErased(1),
                    WipeStep::DataErased(2)
                ],
                "{name}"
            );
        }
    }

    /// What a device makes of its flash when it boots, the way the device does it.
    #[derive(Debug, PartialEq)]
    enum Boot {
        /// A readable header over data: it comes back with its old identity and keys.
        HeaderOverData,
        /// A readable header over nothing: its old identity, but no keys.
        HeaderOverNothing,
        /// No header and no data: it starts over with a new header, which reads back.
        NewHeader,
    }

    /// Boots until the device settles, finishing any wipe it finds cut short, with the power
    /// failing again during the first such resume if `resume_cut` says so.
    fn boot(flash: &RefCell<PowerCutFlash>, mut resume_cut: Option<(usize, TornErase)>) -> Boot {
        let (header, data) = header_and_data(flash);
        loop {
            let data_empty = data.is_empty().unwrap();
            match (header.read::<Led>(), data_empty) {
                (Some(_), false) => return Boot::HeaderOverData,
                (Some(_), true) => return Boot::HeaderOverNothing,
                (None, false) => {
                    if let Some((ops, torn_erase)) = resume_cut.take() {
                        flash.borrow_mut().cut_after(ops, torn_erase);
                    }
                    wipe(&header, &data, CHUNK_SECTORS, |_| {});
                    flash.borrow_mut().restore_power();
                }
                (None, true) => {
                    header.write_fresh(&led(9));
                    let body = header.read::<Led>().map(|led| led.body);
                    assert_eq!(body, Some(9), "the new header must read back");
                    return Boot::NewHeader;
                }
            }
        }
    }

    /// Once a wipe has made its first write, the device must never boot with a readable header
    /// over its old data, wherever the power fails, during the wipe or again while the next boot
    /// finishes it, and whatever an erase the cut tears leaves behind. It must always get to a
    /// header it can use: its old one over nothing, or a new one.
    #[test]
    fn no_power_cut_leaves_a_readable_header_over_data() {
        let resume_cuts = core::iter::once(None).chain(
            (0..=WIPE_OPS).flat_map(|ops| TORN_ERASES.map(|torn_erase| Some((ops, torn_erase)))),
        );
        let resume_cuts: Vec<_> = resume_cuts.collect();
        for (name, setup) in start_states() {
            for torn_erase in TORN_ERASES {
                for cut_after in 1..=WIPE_OPS {
                    for &resume_cut in &resume_cuts {
                        let flash = start(setup);
                        let (header, data) = header_and_data(&flash);

                        flash.borrow_mut().cut_after(cut_after, torn_erase);
                        wipe(&header, &data, CHUNK_SECTORS, |_| {});
                        flash.borrow_mut().restore_power();

                        assert_ne!(
                            boot(&flash, resume_cut),
                            Boot::HeaderOverData,
                            "{name}, cut after op {cut_after} tearing {torn_erase:?}, \
                             then during the resume: {resume_cut:?}"
                        );
                    }
                }
            }
        }
    }
}
