//! pacopi — instrument logic shared by the RP2350 firmware and its host simulator.
//!
//! The crate is split so that everything except the two edges is target-agnostic:
//!
//! ```text
//!   input  ──►  state  ──►  output
//!  (edge)      (pure)      (edge)
//! ```
//!
//! * [`state`] holds the panel, patch, key, sequencer and arpeggiator state.
//!   It is identical on every target.
//! * [`input`] and [`output`] are the edges: a trait plus one backend per
//!   target, chosen by cargo feature — `rp2350` (default, real hardware) or
//!   `sim` (host, no HAL, no flashing).
//!
//! The lib is `no_std` either way. The simulator's HTTP server is the one piece
//! that needs `std`, so it is compiled only for the host with the `sim` feature
//! (`extern crate std` below): firmware builds never see it.

#![no_std]

// Pull `std` in for the host simulator only.
#[cfg(all(feature = "sim", not(target_os = "none")))]
extern crate std;

pub mod bank;
#[cfg(any(feature = "rp2350", test))]
mod display;
pub mod dsp;
#[cfg(all(test, not(feature = "rp2350")))]
mod flash_record;
#[cfg(feature = "rp2350")]
pub mod flash_store;
pub mod input;
pub mod lamps;
#[cfg(any(feature = "rp2350", test))]
mod leds;
pub mod output;
#[cfg(any(feature = "rp2350", test))]
pub mod panel_i2c;
pub mod params;
pub mod sequence;
#[cfg(all(feature = "sim", not(target_os = "none")))]
pub mod sim;
pub mod state;
