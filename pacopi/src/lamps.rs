//! What each panel lamp shows, in the board's channel order.
//!
//! The two TLC59116s are wired by `hw/netlist.py`, so the channel order is a
//! property of the board, not of this firmware:
//!
//! | chip | address | OUT | lamp |
//! | --- | --- | --- | --- |
//! | 0 | `0x60` | 0..=15 | `STEP 1`..`STEP 16` |
//! | 1 | `0x61` | 10..=13 | `PLAY` `ARP` `HOLD` `TRANSPOSE` |
//!
//! The instrument-select/enable channels (`0..=7`), `SAVE` (`8`), `LOAD` (`9`),
//! `OCTAVE` (`14`) and `RECORD` (`15`) are not populated on the board. They
//! stay dark in the PWM bank so a future panel can use them without changing
//! this mapping.
//!
//! The mapping is a pure function of the engine state so it can be checked on
//! the host: `src/leds.rs` only does the I²C framing, and that half is the
//! only part that needs hardware.

use crate::sequence::Sequence;

/// One 16-channel PWM bank, one byte per lamp, 0 = off.
pub type Bank = [u8; 16];

/// Lamps one page of the step row shows: one per step button.
pub const PAGE_STEPS: usize = 16;

/// Brightness of the current sequencer step.
const STEP_CURRENT: u8 = 255;
/// Brightness of a step that holds the focused key.
const STEP_FOCUSED: u8 = 70;
/// Brightness of a step that holds another note.
const STEP_OCCUPIED: u8 = 30;

/// First populated transport channel (`PLAY`).
pub const CH_PLAY: usize = 10;
const CH_ARP: usize = 11;
const CH_HOLD: usize = 12;
const CH_TRANSPOSE: usize = 13;

/// A lamp lit at full brightness.
const FULL: u8 = 255;
const LOW: u8 = 60;
const MID: u8 = 140;

/// Everything the status lamps depend on, and nothing else.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Indicators {
    pub playing: bool,
    pub arp: bool,
    pub hold: bool,
    /// -1 = low, 0 = medium, +1 = high.
    pub transpose: i8,
}

/// The step row: occupied steps, with the focused key and playhead brighter.
pub fn steps(sequence: &Sequence, focus: u8, current: usize, playing: bool) -> Bank {
    let mut bank = [0; PAGE_STEPS];
    let loop_len = sequence.loop_len();
    for (slot, lamp) in bank.iter_mut().enumerate() {
        let step = sequence.get(slot);
        *lamp = if playing && slot == current {
            STEP_CURRENT
        } else if slot >= loop_len || step.is_rest() {
            0
        } else if step.note == focus {
            STEP_FOCUSED
        } else {
            STEP_OCCUPIED
        };
    }
    bank
}

/// The status row: temporary presses, latched performance state, and the one
/// lamp that shows the transpose switch.
pub fn status(indicators: &Indicators) -> Bank {
    let mut bank = [0; 16];

    // Channels 0..=9 (instrument selects/enables, SAVE and LOAD) and 15
    // (RECORD) have no populated lamps on the current panel; they stay dark.
    bank[CH_PLAY] = if indicators.playing { FULL } else { 0 };
    bank[CH_ARP] = if indicators.arp { FULL } else { 0 };
    bank[CH_HOLD] = if indicators.hold { FULL } else { 0 };
    bank[CH_TRANSPOSE] = match indicators.transpose {
        -1 => LOW,
        0 => MID,
        _ => FULL,
    };
    bank
}

const _: () = assert!(PAGE_STEPS == 16);

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::key_midi;

    const EVERYTHING_ON: Indicators = Indicators {
        playing: true,
        arp: true,
        hold: true,
        transpose: -1,
    };

    #[test]
    fn unpopulated_channels_stay_dark() {
        let bank = status(&EVERYTHING_ON);
        assert_eq!(&bank[..CH_PLAY], &[0; CH_PLAY]);
        assert_eq!(bank[15], 0);
    }

    #[test]
    fn transport_lamps_follow_the_panel() {
        // Transpose is a position switch, so it is lit even when nothing else
        // is happening; everything else is dark.
        let idle = status(&Indicators::default());
        assert_eq!(
            [idle[CH_PLAY], idle[CH_ARP], idle[CH_HOLD]],
            [0; 3],
            "nothing pressed, nothing latched, not playing"
        );

        let busy = status(&EVERYTHING_ON);
        assert_eq!(busy[CH_PLAY], FULL);
        assert_eq!(busy[CH_ARP], FULL);
        assert_eq!(busy[CH_HOLD], FULL);
        assert_eq!(busy[CH_TRANSPOSE], LOW, "transpose L");
    }

    #[test]
    fn transpose_shows_its_position() {
        let mut indicators = Indicators::default();
        assert_eq!(status(&indicators)[CH_TRANSPOSE], MID, "transpose M");

        indicators.transpose = 1;
        assert_eq!(status(&indicators)[CH_TRANSPOSE], FULL, "transpose H");
        indicators.transpose = -1;
        assert_eq!(status(&indicators)[CH_TRANSPOSE], LOW, "transpose L");
    }

    #[test]
    fn step_lamps_distinguish_focused_notes_other_notes_and_rests() {
        let mut sequence = Sequence::new();
        let focus = key_midi(2);
        sequence.set_note(0, focus);
        sequence.set_note(1, key_midi(3));

        let stopped = steps(&sequence, focus, 1, false);
        assert_eq!(stopped[0], STEP_FOCUSED);
        assert_eq!(stopped[1], STEP_OCCUPIED, "playhead is off while stopped");
        assert_eq!(&stopped[2..], &[0; PAGE_STEPS - 2], "rests");
        assert!(stopped[0] > stopped[1] && stopped[1] > stopped[2]);
    }

    #[test]
    fn playhead_is_full_on_focused_notes_other_notes_and_rests() {
        let mut sequence = Sequence::new();
        let focus = key_midi(2);
        sequence.set_note(0, focus);
        sequence.set_note(1, key_midi(3));

        for current in 0..3 {
            let mut expected = [0; PAGE_STEPS];
            expected[0] = STEP_FOCUSED;
            expected[1] = STEP_OCCUPIED;
            expected[current] = FULL;
            assert_eq!(steps(&sequence, focus, current, true), expected);
        }
    }

    #[test]
    fn steps_past_the_loop_are_dark() {
        let mut sequence = Sequence::new();
        let focus = key_midi(4);
        sequence.length = 2;
        sequence.set_note(1, focus);
        sequence.set_note(2, focus); // outside the loop
        sequence.set_note(3, key_midi(3)); // outside the loop, other key

        let bank = steps(&sequence, focus, 0, false);
        assert_eq!(bank[1], STEP_FOCUSED);
        assert_eq!(&bank[2..], &[0; PAGE_STEPS - 2]);
    }
}
