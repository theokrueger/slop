//! A stored step sequence: 16 sixteenth-note steps, one track per instrument.
//!
//! The SH-101 stores up to 100 steps of one track with rests and ties. Here the
//! same idea is a fixed-size 16-step track, which keeps the value small enough
//! to serialise into the patch bank without an allocator.
//!
//! Notes are stored as MIDI note numbers so a track can be transposed by the
//! panel's transpose controls without touching the stored data. A rest is
//! [`Step::REST`]; a tie holds the previous note through the next step.

/// Steps per track.
pub const SEQ_STEPS: usize = 16;

/// Flags on a step.
pub const STEP_TIE: u8 = 1 << 0;
pub const STEP_ACCENT: u8 = 1 << 1;

/// One stored step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Step {
    /// MIDI note, or [`Step::REST`].
    pub note: u8,
    /// [`STEP_TIE`] / [`STEP_ACCENT`] bits.
    pub flags: u8,
}

impl Default for Step {
    fn default() -> Self {
        Self::rest()
    }
}

impl Step {
    /// The "no note" marker.
    pub const REST: u8 = 0xFF;

    pub const fn rest() -> Self {
        Self {
            note: Self::REST,
            flags: 0,
        }
    }

    pub const fn note(note: u8) -> Self {
        Self { note, flags: 0 }
    }

    pub const fn is_rest(self) -> bool {
        self.note == Self::REST
    }

    pub const fn tie(self) -> bool {
        self.flags & STEP_TIE != 0
    }

    pub const fn accent(self) -> bool {
        self.flags & STEP_ACCENT != 0
    }

    pub fn set_tie(&mut self, on: bool) {
        if on {
            self.flags |= STEP_TIE;
        } else {
            self.flags &= !STEP_TIE;
        }
    }

    pub fn set_accent(&mut self, on: bool) {
        if on {
            self.flags |= STEP_ACCENT;
        } else {
            self.flags &= !STEP_ACCENT;
        }
    }
}

/// One instrument's sequence.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Sequence {
    pub steps: [Step; SEQ_STEPS],
    /// Loop length, 1..=64.
    pub length: u8,
    /// Gate time as a fraction of a step, `0.05..=1.0`.
    pub gate: f32,
}

impl Default for Sequence {
    fn default() -> Self {
        Self {
            steps: [Step::rest(); SEQ_STEPS],
            length: 16,
            gate: 0.5,
        }
    }
}

impl Sequence {
    pub fn new() -> Self {
        Self::default()
    }

    /// Clamp a step index into the stored range.
    pub const fn clamp_index(index: usize) -> usize {
        if index >= SEQ_STEPS {
            SEQ_STEPS - 1
        } else {
            index
        }
    }

    pub fn get(&self, index: usize) -> Step {
        self.steps[Self::clamp_index(index)]
    }

    pub fn set(&mut self, index: usize, step: Step) {
        self.steps[Self::clamp_index(index)] = step;
    }

    pub fn set_note(&mut self, index: usize, note: u8) {
        self.steps[Self::clamp_index(index)] = Step::note(note);
    }

    pub fn set_rest(&mut self, index: usize) {
        self.steps[Self::clamp_index(index)] = Step::rest();
    }

    pub fn clear(&mut self) {
        self.steps = [Step::rest(); SEQ_STEPS];
    }

    /// Effective loop length, always 1..=64.
    pub fn loop_len(&self) -> usize {
        usize::from(self.length.clamp(1, SEQ_STEPS as u8))
    }

    /// Number of sounding steps.
    pub fn note_count(&self) -> usize {
        self.steps[..self.loop_len()]
            .iter()
            .filter(|step| !step.is_rest())
            .count()
    }

    /// Serialise to 40 bytes: 16 * (note, flags), length, gate, padding.
    pub fn to_bytes(&self) -> [u8; 40] {
        let mut out = [0u8; 40];
        for (i, step) in self.steps.iter().enumerate() {
            out[i * 2] = step.note;
            out[i * 2 + 1] = step.flags;
        }
        out[32] = self.length.clamp(1, SEQ_STEPS as u8);
        let gate = if self.gate.is_finite() {
            self.gate.clamp(0.05, 1.0)
        } else {
            Self::default().gate
        };
        out[33..37].copy_from_slice(&gate.to_bits().to_le_bytes());
        out
    }

    /// Parse the 40-byte form. Returns `None` on an impossible length/gate.
    pub fn from_bytes(bytes: &[u8; 40]) -> Option<Self> {
        let mut sequence = Self::default();
        for i in 0..SEQ_STEPS {
            let note = bytes[i * 2];
            if note != Step::REST && note > 127 {
                return None;
            }
            sequence.steps[i] = Step {
                note,
                flags: bytes[i * 2 + 1],
            };
        }
        sequence.length = bytes[32].clamp(1, SEQ_STEPS as u8);
        sequence.gate = f32::from_bits(u32::from_le_bytes(bytes[33..37].try_into().ok()?));
        if !sequence.gate.is_finite() {
            return None;
        }
        sequence.gate = sequence.gate.clamp(0.05, 1.0);
        Some(sequence)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::*;

    #[test]
    fn a_new_sequence_is_sixteen_empty_steps() {
        let sequence = Sequence::new();
        assert_eq!(sequence.loop_len(), 16);
        assert_eq!(sequence.note_count(), 0);
        for i in 0..SEQ_STEPS {
            assert!(sequence.get(i).is_rest());
        }
    }

    #[test]
    fn notes_rests_ties_and_accents_are_independent() {
        let mut sequence = Sequence::new();
        sequence.set_note(3, 60);
        sequence.set_rest(5);
        let mut step = Step::note(64);
        step.set_tie(true);
        step.set_accent(true);
        sequence.set(7, step);

        assert_eq!(sequence.get(3).note, 60);
        assert!(sequence.get(5).is_rest());
        assert!(sequence.get(7).tie());
        assert!(sequence.get(7).accent());
        assert_eq!(sequence.note_count(), 2);
    }

    #[test]
    fn indices_clamp_instead_of_panicking() {
        let mut sequence = Sequence::new();
        sequence.set_note(999, 60);
        assert_eq!(sequence.get(999).note, 60);
        assert_eq!(sequence.length, 16);
        sequence.length = 0;
        assert_eq!(sequence.loop_len(), 1);
        sequence.length = 255;
        assert_eq!(sequence.loop_len(), SEQ_STEPS);
    }

    #[test]
    fn serialization_round_trips_every_field() {
        let mut sequence = Sequence::new();
        for i in 0..SEQ_STEPS {
            let mut step = Step::note(40 + (i % 40) as u8);
            step.set_tie(i % 3 == 0);
            step.set_accent(i % 5 == 0);
            sequence.set(i, step);
        }
        sequence.length = 16;
        sequence.gate = 0.73;

        let bytes = sequence.to_bytes();
        let back = Sequence::from_bytes(&bytes).unwrap();
        assert_eq!(back, sequence);
    }

    #[test]
    fn malformed_notes_are_rejected_and_length_gate_are_sanitized() {
        let mut bytes = Sequence::new().to_bytes();
        bytes[0] = 128;
        assert!(Sequence::from_bytes(&bytes).is_none());

        let mut sequence = Sequence::new();
        sequence.length = 0;
        sequence.gate = f32::NAN;
        let back = Sequence::from_bytes(&sequence.to_bytes()).unwrap();
        assert_eq!(back.length, 1);
        assert!((back.gate - Sequence::default().gate).abs() < 1e-6);
    }

    #[test]
    fn malformed_gate_is_rejected_and_clamped() {
        let mut bytes = Sequence::new().to_bytes();
        bytes[33..37].copy_from_slice(&f32::NAN.to_bits().to_le_bytes());
        assert!(Sequence::from_bytes(&bytes).is_none());

        let mut bytes = Sequence::new().to_bytes();
        bytes[33..37].copy_from_slice(&9.0f32.to_bits().to_le_bytes());
        assert_eq!(Sequence::from_bytes(&bytes).unwrap().gate, 1.0);
    }
}
