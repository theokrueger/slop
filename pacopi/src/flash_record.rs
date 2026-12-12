//! On-flash record format and A/B selection, independent of the RP2350.

use crate::bank::{BANK_BYTES, Bank, MAGIC as BANK_MAGIC, crc32};

pub(super) const PAGE_BYTES: usize = 256;
pub(super) const SLOT_BYTES: usize = 4096;
const LEGACY_BANK_END: usize = 4 + BANK_BYTES;
const BANK_OFFSET: usize = 8;
const BANK_END: usize = BANK_OFFSET + BANK_BYTES;
const CRC_END: usize = BANK_END + 4;
pub(super) const PROGRAM_BYTES: usize = CRC_END.next_multiple_of(PAGE_BYTES);
pub(super) const LEGACY_SEAL_OFFSET: usize = LEGACY_BANK_END.next_multiple_of(PAGE_BYTES);
pub(super) const LEGACY_SEAL_BYTES: usize = 8;

// At the same offset as the legacy bank magic. Neither bit pattern can be
// turned into the other by a torn program (1 -> 0) or erase (0 -> 1).
const RECORD_MAGIC: [u8; 4] = *b"ABR1";
const _: () = {
    let mask = u32::from_le_bytes(RECORD_MAGIC) & u32::from_le_bytes(BANK_MAGIC);
    assert!(mask != u32::from_le_bytes(RECORD_MAGIC) && mask != u32::from_le_bytes(BANK_MAGIC));
    assert!(PROGRAM_BYTES <= SLOT_BYTES);
    assert!(LEGACY_SEAL_OFFSET + PAGE_BYTES <= SLOT_BYTES);
};

/// A legacy generation was not covered by its bank CRC. Before erasing the
/// other sector for the first time, seal the chosen generation in the first
/// page the old firmware never programmed. This prevents a torn erase from
/// making the older legacy bank look newer by setting bits in its generation.
pub(super) fn legacy_seal(generation: u32) -> [u8; LEGACY_SEAL_BYTES] {
    let mut bytes = *b"ABL1\xff\xff\xff\xff";
    bytes[4..].copy_from_slice(&(!generation).to_le_bytes());
    bytes
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Slot {
    A,
    B,
}

impl Slot {
    pub(super) fn other(self) -> Self {
        match self {
            Self::A => Self::B,
            Self::B => Self::A,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum Format {
    Legacy,
    SealedLegacy,
    Current,
}

pub(super) struct Record {
    pub(super) generation: u32,
    pub(super) bank: Bank,
    pub(super) format: Format,
}

impl Record {
    /// Generation, format marker, bank image, CRC of those fields, FF padding.
    pub(super) fn encode(generation: u32, bank: &Bank) -> [u8; PROGRAM_BYTES] {
        let mut bytes = [0xff; PROGRAM_BYTES];
        bytes[..4].copy_from_slice(&generation.to_le_bytes());
        bytes[4..BANK_OFFSET].copy_from_slice(&RECORD_MAGIC);
        bytes[BANK_OFFSET..BANK_END].copy_from_slice(&bank.to_bytes());
        let crc = crc32(&bytes[..BANK_END]);
        bytes[BANK_END..CRC_END].copy_from_slice(&crc.to_le_bytes());
        bytes
    }

    pub(super) fn decode(
        bytes: &[u8; PROGRAM_BYTES],
        seal: [u8; LEGACY_SEAL_BYTES],
    ) -> Option<Self> {
        let generation = u32::from_le_bytes(bytes[..4].try_into().ok()?);
        let (bank, format) = if bytes[4..BANK_OFFSET] == RECORD_MAGIC {
            let crc = u32::from_le_bytes(bytes[BANK_END..CRC_END].try_into().ok()?);
            if crc != crc32(&bytes[..BANK_END]) {
                return None;
            }
            (
                Bank::from_bytes(&bytes[BANK_OFFSET..BANK_END])?,
                Format::Current,
            )
        } else if bytes[4..BANK_OFFSET] == BANK_MAGIC
            && bytes[LEGACY_BANK_END..LEGACY_SEAL_OFFSET]
                .iter()
                .all(|&byte| byte == 0xff)
        {
            let format = if seal == legacy_seal(generation) {
                Format::SealedLegacy
            } else {
                Format::Legacy
            };
            (Bank::from_bytes(&bytes[4..LEGACY_BANK_END])?, format)
        } else {
            return None;
        };
        Some(Self {
            generation,
            bank,
            format,
        })
    }
}

/// Shared by load and save: keep the same slot that boot would load. A current
/// record wins over migration data; a sealed legacy record wins over an
/// unsealed one. Within a format, use wrapping serial-number order. A wins
/// both exact ties and the ambiguous half-range case.
pub(super) fn newest(a: Option<Record>, b: Option<Record>) -> Option<(Slot, Record)> {
    match (a, b) {
        (Some(a), Some(b)) => {
            let distance = b.generation.wrapping_sub(a.generation);
            if b.format > a.format || (b.format == a.format && (1..0x8000_0000).contains(&distance))
            {
                Some((Slot::B, b))
            } else {
                Some((Slot::A, a))
            }
        }
        (Some(a), None) => Some((Slot::A, a)),
        (None, Some(b)) => Some((Slot::B, b)),
        (None, None) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NO_SEAL: [u8; LEGACY_SEAL_BYTES] = [0xff; LEGACY_SEAL_BYTES];

    fn legacy(generation: u32, bank: &Bank) -> [u8; PROGRAM_BYTES] {
        let mut image = [0xff; PROGRAM_BYTES];
        image[..4].copy_from_slice(&generation.to_le_bytes());
        image[4..LEGACY_BANK_END].copy_from_slice(&bank.to_bytes());
        image
    }

    #[test]
    fn round_trip_and_crc_cover_generation_format_and_whole_bank() {
        let bank = Bank::factory();
        let image = Record::encode(u32::MAX, &bank);
        let record = Record::decode(&image, NO_SEAL).unwrap();
        assert_eq!(record.bank, bank);
        assert_eq!(record.generation, u32::MAX);
        assert_eq!(record.format, Format::Current);
        for offset in [0, 4, BANK_OFFSET + 16, BANK_END - 1, BANK_END] {
            let mut bad = image;
            bad[offset] ^= 1;
            assert!(Record::decode(&bad, NO_SEAL).is_none(), "offset {offset}");
        }
        let mut bad = image;
        bad[4..BANK_OFFSET].copy_from_slice(&BANK_MAGIC);
        assert!(Record::decode(&bad, NO_SEAL).is_none());
    }

    #[test]
    fn wrapping_order_and_ties_use_the_same_winner_for_load_and_save() {
        for (a, b, winner) in [
            (10, 11, Slot::B),
            (10, 9, Slot::A),
            (10, 10, Slot::A),
            (0, 0x8000_0000, Slot::A),
            (0x8000_0000, 0, Slot::A),
            (u32::MAX, 0, Slot::B),
            (0, u32::MAX, Slot::A),
        ] {
            let a = Record::decode(&Record::encode(a, &Bank::blank()), NO_SEAL);
            let b = Record::decode(&Record::encode(b, &Bank::factory()), NO_SEAL);
            let (active, record) = newest(a, b).unwrap();
            assert_eq!(active, winner);
            match winner {
                Slot::A => {
                    assert_eq!(record.bank, Bank::blank());
                    assert_eq!(active.other(), Slot::B);
                }
                Slot::B => {
                    assert_eq!(record.bank, Bank::factory());
                    assert_eq!(active.other(), Slot::A);
                }
            }
        }
    }

    #[test]
    fn a_torn_program_or_erase_leaves_the_other_record_active() {
        let prior = Record::encode(2, &Bank::factory());
        let newer = Record::encode(3, &Bank::blank());
        let crc_only = {
            let mut image = [0xff; PROGRAM_BYTES];
            image[BANK_END..CRC_END].copy_from_slice(&newer[BANK_END..CRC_END]);
            image
        };
        for bad in [[0xff; PROGRAM_BYTES], crc_only]
            .into_iter()
            .chain((0..CRC_END).map(|cut| {
                let mut image = newer;
                image[cut..].fill(0xff);
                image
            }))
            .chain([{
                let mut image = Record::encode(1, &Bank::blank());
                // Torn erase of only old generation bits would promote 1 to 5.
                image[0] |= 4;
                image
            }])
        {
            assert!(Record::decode(&bad, NO_SEAL).is_none());
            let (active, record) = newest(
                Record::decode(&bad, NO_SEAL),
                Record::decode(&prior, NO_SEAL),
            )
            .unwrap();
            assert_eq!(active, Slot::B);
            assert_eq!(record.generation, 2);
        }
    }

    #[test]
    fn migrate_legacy_without_allowing_a_torn_erase_to_promote_it() {
        let mut old = legacy(1, &Bank::blank());
        let active = legacy(2, &Bank::factory());
        let seal = legacy_seal(2);
        for cut in 0..=seal.len() {
            // A torn seal is harmless; both banks are untouched at this point.
            let mut partial = NO_SEAL;
            partial[..cut].copy_from_slice(&seal[..cut]);
            let selected = newest(
                Record::decode(&old, NO_SEAL),
                Record::decode(&active, partial),
            );
            assert_eq!(selected.unwrap().0, Slot::B);
        }

        old[0] |= 4; // Only the older generation was partially erased (1 -> 5).
        let (slot, record) =
            newest(Record::decode(&old, NO_SEAL), Record::decode(&active, seal)).unwrap();
        assert_eq!(slot, Slot::B);
        assert_eq!(record.bank, Bank::factory());
        assert_eq!(record.format, Format::SealedLegacy);

        let current = Record::encode(3, &Bank::blank());
        let (slot, record) = newest(
            Record::decode(&current, NO_SEAL),
            Record::decode(&active, seal),
        )
        .unwrap();
        assert_eq!(slot, Slot::A);
        assert_eq!(record.format, Format::Current);
    }
}
