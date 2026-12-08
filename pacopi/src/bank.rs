//! The stored instrument bank: the patch, its sequence and global settings.
//!
//! The bank is a fixed-size, versioned, CRC-protected byte image. That is the
//! whole persistence contract: the simulator writes it to `pacopi.bank`, the
//! firmware writes it to a flash sector pair, and neither needs `std`, a
//! filesystem, or a serialisation crate. A corrupt image is rejected rather than
//! partially applied, so a power failure mid-save cannot leave the instrument in
//! a half-loaded state.

use crate::dsp::MAX_VOICES;
use crate::params::{PARAM_COUNT, ParamId, Patch};
use crate::sequence::Sequence;

/// Bytes in one serialised bank (five flash program pages, generous padding).
pub const BANK_BYTES: usize = 1280;

/// Magic at the start of the image.
pub const MAGIC: [u8; 4] = *b"PCPB";

/// Current format version.
pub const VERSION: u16 = 1;

/// Global clock range, in beats per minute.
pub const BPM_MIN: f32 = 40.0;
pub const BPM_MAX: f32 = 240.0;
pub const BPM_DEFAULT: f32 = 120.0;

const HEADER_LEN: usize = 16;
const PATCH_LEN: usize = PARAM_COUNT * 4;
const SEQUENCE_LEN: usize = 40;
const GLOBAL_LEN: usize = 16;
const PAYLOAD_LEN: usize = MAX_VOICES * PATCH_LEN + MAX_VOICES * SEQUENCE_LEN + GLOBAL_LEN;

/// Settings shared by every instrument in the bank.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct GlobalSettings {
    /// Master output level, `0..1`.
    pub master_volume: f32,
    /// 0 = up, 1 = down, 2 = up/down, 3 = random.
    pub arp_mode: u8,
    /// 1..=4 octaves.
    pub arp_octaves: u8,
    /// 0 = low, 1 = middle, 2 = high (the SH-101's L/M/H switch).
    pub transpose: u8,
    /// Key transpose in semitones, 0..=11.
    pub key_transpose: u8,
    /// Global tempo, 40..=240 BPM.
    pub bpm: f32,
    /// Sequencer clock multiplier: steps per beat, 1..=8.
    pub seq_division: u8,
    /// USB MIDI channel, 1..=16.
    pub midi_channel: u8,
}

impl Default for GlobalSettings {
    fn default() -> Self {
        Self {
            master_volume: 0.8,
            arp_mode: 0,
            arp_octaves: 1,
            transpose: 1,
            key_transpose: 0,
            bpm: BPM_DEFAULT,
            seq_division: 4,
            midi_channel: 1,
        }
    }
}

impl GlobalSettings {
    fn sanitize(self) -> Self {
        Self {
            master_volume: if self.master_volume.is_finite() {
                self.master_volume.clamp(0.0, 1.0)
            } else {
                0.8
            },
            arp_mode: self.arp_mode.min(3),
            arp_octaves: self.arp_octaves.clamp(1, 4),
            transpose: self.transpose.min(2),
            key_transpose: self.key_transpose % 12,
            bpm: if self.bpm.is_finite() && self.bpm > 0.0 {
                self.bpm.clamp(BPM_MIN, BPM_MAX)
            } else {
                BPM_DEFAULT
            },
            seq_division: self.seq_division.clamp(1, 8),
            midi_channel: self.midi_channel.clamp(1, 16),
        }
    }
}

/// The complete stored instrument.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Bank {
    pub patches: [Patch; MAX_VOICES],
    pub sequences: [Sequence; MAX_VOICES],
    pub global: GlobalSettings,
}

impl Default for Bank {
    fn default() -> Self {
        Self {
            patches: [Patch::default(); MAX_VOICES],
            sequences: [Sequence::default(); MAX_VOICES],
            global: GlobalSettings::default(),
        }
    }
}

impl Bank {
    /// A blank bank: the init patch and an empty sequence.
    pub fn blank() -> Self {
        Self::default()
    }

    /// The power-on bank: one contrasting patch and sequence, so the
    /// instrument makes music the moment it boots.
    pub fn factory() -> Self {
        let mut bank = Self::default();

        // ---- I1: acid bass -------------------------------------------------
        let mut bass = Patch::init();
        bass.set(ParamId::SawLevel, 1.0);
        bass.set(ParamId::PulseLevel, 0.55);
        bass.set(ParamId::SubLevel, 0.75);
        bass.set(ParamId::SubWave, 1.0 / 3.0); // 2 OCT SQ
        bass.set_mapped(ParamId::Cutoff, 260.0);
        bass.set(ParamId::Resonance, 0.45);
        bass.set(ParamId::EnvDepth, 0.72);
        bass.set_mapped(ParamId::Decay, 0.22);
        bass.set(ParamId::Sustain, 0.18);
        bass.set_mapped(ParamId::Release, 0.12);
        bass.set(ParamId::KeyFollow, 0.35);
        bass.set(ParamId::Volume, 0.95);
        bass.set(ParamId::VcoRange, 0.0); // 16'
        bank.patches[0] = bass;
        bank.sequences[0] = sequence_of(&[
            (0, 41),
            (1, 41),
            (2, 48),
            (3, 41),
            (4, 44),
            (5, 41),
            (6, 46),
            (7, 48),
            (8, 41),
            (9, 41),
            (10, 48),
            (11, 51),
            (12, 44),
            (13, 43),
            (14, 46),
            (15, 48),
        ]);

        bank.global = GlobalSettings::default();
        bank
    }

    /// Serialise the whole bank to its fixed-size image.
    pub fn to_bytes(&self) -> [u8; BANK_BYTES] {
        let mut out = [0u8; BANK_BYTES];
        out[0..4].copy_from_slice(&MAGIC);
        out[4..6].copy_from_slice(&VERSION.to_le_bytes());
        out[6..8].copy_from_slice(&(PAYLOAD_LEN as u16).to_le_bytes());

        let mut at = HEADER_LEN;
        for patch in &self.patches {
            for value in &patch.values {
                out[at..at + 4].copy_from_slice(&value.to_bits().to_le_bytes());
                at += 4;
            }
        }
        for sequence in &self.sequences {
            out[at..at + SEQUENCE_LEN].copy_from_slice(&sequence.to_bytes());
            at += SEQUENCE_LEN;
        }
        let g = self.global.sanitize();
        out[at..at + 4].copy_from_slice(&g.master_volume.to_bits().to_le_bytes());
        out[at + 4] = g.arp_mode;
        out[at + 5] = g.arp_octaves;
        out[at + 6] = g.transpose;
        out[at + 7] = g.key_transpose;
        out[at + 8] = g.seq_division;
        out[at + 9] = g.midi_channel;
        out[at + 10..at + 14].copy_from_slice(&g.bpm.to_bits().to_le_bytes());
        at += GLOBAL_LEN;
        debug_assert_eq!(at, HEADER_LEN + PAYLOAD_LEN);

        let crc = crc32(&out[HEADER_LEN..HEADER_LEN + PAYLOAD_LEN]);
        out[8..12].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Parse a bank image. Returns `None` for wrong magic, wrong version,
    /// truncated payload, non-finite values or a CRC mismatch.
    pub fn from_bytes(bytes: &[u8]) -> Option<Self> {
        if bytes.len() < HEADER_LEN + PAYLOAD_LEN {
            return None;
        }
        if bytes[0..4] != MAGIC {
            return None;
        }
        let version = u16::from_le_bytes(bytes[4..6].try_into().ok()?);
        if version != VERSION {
            return None;
        }
        let payload_len = usize::from(u16::from_le_bytes(bytes[6..8].try_into().ok()?));
        if payload_len != PAYLOAD_LEN {
            return None;
        }
        let crc = u32::from_le_bytes(bytes[8..12].try_into().ok()?);
        if crc != crc32(&bytes[HEADER_LEN..HEADER_LEN + PAYLOAD_LEN]) {
            return None;
        }

        let mut at = HEADER_LEN;
        let mut patches = [Patch::init(); MAX_VOICES];
        for patch in &mut patches {
            for value in &mut patch.values {
                let bits = u32::from_le_bytes(bytes[at..at + 4].try_into().ok()?);
                let parsed = f32::from_bits(bits);
                if !parsed.is_finite() || !(0.0..=1.0).contains(&parsed) {
                    return None;
                }
                *value = parsed;
                at += 4;
            }
        }

        let mut sequences = [Sequence::new(); MAX_VOICES];
        for sequence in &mut sequences {
            let slice: [u8; SEQUENCE_LEN] = bytes[at..at + SEQUENCE_LEN].try_into().ok()?;
            *sequence = Sequence::from_bytes(&slice)?;
            at += SEQUENCE_LEN;
        }

        let master = f32::from_bits(u32::from_le_bytes(bytes[at..at + 4].try_into().ok()?));
        let global = GlobalSettings {
            master_volume: master,
            arp_mode: bytes[at + 4],
            arp_octaves: bytes[at + 5],
            transpose: bytes[at + 6],
            key_transpose: bytes[at + 7],
            bpm: f32::from_bits(u32::from_le_bytes(bytes[at + 10..at + 14].try_into().ok()?)),
            seq_division: bytes[at + 8],
            midi_channel: bytes[at + 9],
        }
        .sanitize();
        at += GLOBAL_LEN;
        debug_assert_eq!(at, HEADER_LEN + PAYLOAD_LEN);

        Some(Self {
            patches,
            sequences,
            global,
        })
    }
}

/// Build a 16-step sequence from `(step, midi note)` pairs.
fn sequence_of(notes: &[(usize, u8)]) -> Sequence {
    let mut sequence = Sequence::new();
    sequence.length = 16;
    sequence.gate = 0.55;
    for &(step, note) in notes {
        sequence.set_note(step, note);
    }
    sequence
}

/// CRC-32 (IEEE 802.3), bitwise, no table and no allocation.
pub fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;
    use crate::sequence::Step;

    #[test]
    fn crc32_matches_known_vectors() {
        assert_eq!(crc32(b""), 0);
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b"pacopi"), crc32(b"pacopi"));
    }

    #[test]
    fn a_blank_bank_round_trips_exactly() {
        let bank = Bank::blank();
        let bytes = bank.to_bytes();
        let back = Bank::from_bytes(&bytes).unwrap();
        assert_eq!(back, bank);
        assert_eq!(back.patches[0], Patch::init());
        assert_eq!(back.global, GlobalSettings::default());
    }

    #[test]
    fn the_factory_bank_has_one_instrument_and_sequence() {
        let bank = Bank::factory();
        assert_eq!(bank.sequences[0].loop_len(), 16);
        assert!(bank.sequences[0].note_count() > 0);
        let back = Bank::from_bytes(&bank.to_bytes()).unwrap();
        assert_eq!(back, bank);
    }

    #[test]
    fn every_corruption_is_rejected() {
        let bytes = Bank::factory().to_bytes();

        let mut bad = bytes;
        bad[0] ^= 0xFF;
        assert!(Bank::from_bytes(&bad).is_none(), "magic");

        let mut bad = bytes;
        bad[100] ^= 0x01;
        assert!(Bank::from_bytes(&bad).is_none(), "crc");

        let mut bad = bytes;
        bad[4] = 0xFF;
        assert!(Bank::from_bytes(&bad).is_none(), "version");

        let mut bad = bytes;
        bad[6] = 0x00;
        bad[7] = 0x00;
        assert!(Bank::from_bytes(&bad).is_none(), "length");

        assert!(Bank::from_bytes(&bytes[..100]).is_none(), "truncated");
    }

    #[test]
    fn out_of_range_values_are_rejected_or_sanitized() {
        let mut bank = Bank::blank();
        bank.global.arp_octaves = 99;
        bank.global.midi_channel = 0;
        bank.global.master_volume = 4.0;
        let bytes = bank.to_bytes();
        let back = Bank::from_bytes(&bytes).unwrap();
        assert_eq!(back.global.arp_octaves, 4);
        assert_eq!(back.global.midi_channel, 1);
        assert_eq!(back.global.master_volume, 1.0);

        // A non-finite patch value is corrupt, not silently zeroed.
        let mut bytes = Bank::blank().to_bytes();
        bytes[HEADER_LEN..HEADER_LEN + 4].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
        // Fix the CRC so the non-finite check is the thing that rejects it.
        let crc = crc32(&bytes[HEADER_LEN..HEADER_LEN + PAYLOAD_LEN]);
        bytes[8..12].copy_from_slice(&crc.to_le_bytes());
        assert!(Bank::from_bytes(&bytes).is_none());
    }

    #[test]
    fn the_image_is_the_documented_size() {
        assert_eq!(Bank::factory().to_bytes().len(), BANK_BYTES);
        assert_eq!(HEADER_LEN + PAYLOAD_LEN, 192);
        assert_eq!(PAYLOAD_LEN, 120 + 40 + 16);
        // Spot-check a sequence's first note survives the image layout.
        let bank = Bank::factory();
        let bytes = bank.to_bytes();
        let at = HEADER_LEN + MAX_VOICES * PATCH_LEN;
        assert_eq!(bytes[at], bank.sequences[0].steps[0].note);
    }

    #[test]
    fn globally_shared_settings_are_validated() {
        let settings = GlobalSettings {
            master_volume: f32::INFINITY,
            arp_mode: 9,
            arp_octaves: 0,
            transpose: 9,
            key_transpose: 25,
            bpm: f32::NAN,
            seq_division: 0,
            midi_channel: 200,
        }
        .sanitize();
        assert_eq!(settings.master_volume, 0.8);
        assert_eq!(settings.arp_mode, 3);
        assert_eq!(settings.arp_octaves, 1);
        assert_eq!(settings.transpose, 2);
        assert_eq!(settings.key_transpose, 1);
        assert_eq!(settings.bpm, BPM_DEFAULT);
        assert_eq!(settings.seq_division, 1);
        assert_eq!(settings.midi_channel, 16);
    }

    #[test]
    fn unused_sequence_steps_are_rests() {
        for sequence in Bank::factory().sequences {
            for step in &sequence.steps[sequence.loop_len()..] {
                assert_eq!(*step, Step::rest());
            }
        }
    }
}
