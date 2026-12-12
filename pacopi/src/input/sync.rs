//! Decode the PIO's ordered stream of clock/reset pin changes.

use crate::state::EXTERNAL_TIMEOUT_TICKS;

pub const SAMPLE_CYCLES: u32 = 12;
const LEVEL_MASK: u32 = 3;
const TIME_MASK: u32 = u32::MAX >> 2;

#[derive(Default, Debug, PartialEq, Eq)]
pub struct Edges {
    pub clock: bool,
    pub reset: bool,
    /// Control ticks since the preceding clock edge, or zero if unknown.
    pub period: u32,
}

#[derive(Default)]
pub struct Capture {
    levels: Option<u32>,
    last_clock: Option<(u32, u64)>,
}

impl Capture {
    /// Two low bits are GP21/GP22; the upper 30 count PIO sample loops.
    pub fn observe(&mut self, word: u32, tick: u64, samples_per_tick: u32) -> Edges {
        let levels = word & LEVEL_MASK;
        let Some(previous) = self.levels.replace(levels) else {
            // First word reports the initial pin levels, not an edge.
            return Edges::default();
        };
        let rising = levels & !previous;
        let clock = rising & 1 != 0;
        let mut period = 0;
        if clock {
            let stamp = word >> 2;
            if let Some((last_stamp, last_tick)) = self.last_clock.replace((stamp, tick)) {
                let counts = stamp.wrapping_sub(last_stamp) & TIME_MASK;
                let measured = counts.div_ceil(samples_per_tick);
                let timeout = u32::from(EXTERNAL_TIMEOUT_TICKS);
                if tick - last_tick <= u64::from(timeout) && (1..=timeout).contains(&measured) {
                    period = measured;
                }
            }
        }
        Edges {
            clock,
            reset: rising & 2 != 0,
            period,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLES_PER_TICK: u32 = 12_500;

    fn observe(capture: &mut Capture, stamp: u32, levels: u32, tick: u64) -> Edges {
        capture.observe(stamp << 2 | levels, tick, SAMPLES_PER_TICK)
    }

    #[test]
    fn captures_clock_and_reset_in_wire_order() {
        let mut capture = Capture::default();
        assert_eq!(observe(&mut capture, 0, 2, 0), Edges::default());
        assert_eq!(observe(&mut capture, 1, 0, 1), Edges::default());
        let clock = observe(&mut capture, 2, 1, 1);
        let reset = observe(&mut capture, 3, 3, 1);
        assert!(clock.clock && !clock.reset && clock.period == 0);
        assert!(reset.reset && !reset.clock);
        assert_eq!(observe(&mut capture, 4, 0, 2), Edges::default());
        let simultaneous = observe(&mut capture, 5, 3, 2);
        assert!(simultaneous.clock && simultaneous.reset);
    }

    #[test]
    fn period_wraps_but_does_not_reuse_history_after_timeout() {
        let mut capture = Capture::default();
        observe(&mut capture, 0, 0, 0);
        let first = TIME_MASK - 9;
        assert_eq!(observe(&mut capture, first, 1, 9).period, 0);
        observe(&mut capture, first + 1, 0, 10);
        assert_eq!(
            observe(&mut capture, 2 * SAMPLES_PER_TICK - 10, 1, 11).period,
            2
        );
        observe(&mut capture, 2 * SAMPLES_PER_TICK, 0, 12);
        assert_eq!(
            observe(&mut capture, 3 * SAMPLES_PER_TICK, 1, 90_000).period,
            0
        );
    }
}
