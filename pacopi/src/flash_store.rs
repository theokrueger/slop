//! Power-fail-safe patch/sequence storage in the RP2350's QSPI flash.
//!
//! Two 4 KiB sectors at the top of the 4 MiB flash hold two copies of the same
//! 1280-byte [`Bank`]. Each copy is prefixed with a generation counter; on boot
//! the valid copy with the higher generation wins, and on save the *other*
//! sector is erased and rewritten. A power failure during a save therefore
//! leaves the previous bank intact.
//!
//! The flash image is padded to six 256-byte pages because RP2350 flash
//! programming is page-granular. Erase/program go through the boot ROM's
//! `flash_op`, which handles the QMI/XIP dance; interrupts are disabled for the
//! duration because the DSP ISR must not execute from XIP while the QSPI is in
//! command mode.

use cortex_m::interrupt;
use rp235x_hal::rom_data;

use crate::bank::{BANK_BYTES, Bank};

/// Two 4 KiB slots at the top of the Pico 2's 4 MiB flash.
pub const SLOT_A: u32 = 0x103F_E000;
pub const SLOT_B: u32 = 0x103F_F000;

/// Generation counter (4 bytes) + bank image (1280 bytes).
const RECORD_LEN: usize = 4 + BANK_BYTES;

/// Flash program granularity.
const PAGE: usize = 256;

/// Rounded-up program size.
const PROGRAM_LEN: usize = 1536;

/// The image actually written: generation, bank, then 0xFF padding.
#[derive(Clone, Copy)]
struct Record {
    generation: u32,
    bytes: [u8; PROGRAM_LEN],
}

impl Record {
    fn new(generation: u32, bank: &Bank) -> Self {
        let mut bytes = [0xFFu8; PROGRAM_LEN];
        bytes[0..4].copy_from_slice(&generation.to_le_bytes());
        bytes[4..4 + BANK_BYTES].copy_from_slice(&bank.to_bytes());
        Self { generation, bytes }
    }

    fn bank(&self) -> Option<Bank> {
        Bank::from_bytes(&self.bytes[4..4 + BANK_BYTES])
    }
}

/// Read one slot directly through the XIP mapping. Safe for a 4 KiB aligned
/// region that is always present.
fn read_slot(address: u32) -> Option<Record> {
    let src = address as *const u8;
    let mut bytes = [0xFFu8; PROGRAM_LEN];
    unsafe {
        core::ptr::copy_nonoverlapping(src, bytes.as_mut_ptr(), PROGRAM_LEN);
    }
    let generation = u32::from_le_bytes(bytes[0..4].try_into().ok()?);
    let record = Record { generation, bytes };
    record.bank().map(|_| record)
}

/// Load the newest valid bank, or `None` if both slots are blank/corrupt.
pub fn load() -> Option<Bank> {
    let a = read_slot(SLOT_A);
    let b = read_slot(SLOT_B);
    match (a, b) {
        (Some(a), Some(b)) => {
            let newest = if a.generation >= b.generation { a } else { b };
            newest.bank()
        }
        (Some(a), None) => a.bank(),
        (None, Some(b)) => b.bank(),
        (None, None) => None,
    }
}

fn flash_op(flags: u32, address: u32, size: usize, buffer: &mut [u8]) -> i32 {
    unsafe { rom_data::flash_op(flags, address, size as u32, buffer.as_mut_ptr()) }
}

/// Choose the slot a save may erase, and the generation to write there.
///
/// The target is never the newest *valid* record. A power failure during a
/// previous program can leave a slot whose generation word made it to flash
/// but whose bank/CRC is incomplete; `generation_of`-style raw reads would
/// then treat that slot as newer and erase the only good copy. Validity comes
/// from [`read_slot`], so a partial slot is simply reused.
fn inactive_slot() -> (u32, u32) {
    let a = read_slot(SLOT_A);
    let b = read_slot(SLOT_B);
    let slot = match (a, b) {
        (Some(a), Some(b)) if a.generation > b.generation => SLOT_B,
        (Some(_), Some(_)) => SLOT_A,
        (Some(_), None) => SLOT_B,
        (None, Some(_)) => SLOT_A,
        (None, None) => SLOT_A,
    };
    let generation = [a.map(|r| r.generation), b.map(|r| r.generation)]
        .into_iter()
        .flatten()
        .max()
        .unwrap_or(0)
        .wrapping_add(1);
    (slot, generation)
}

/// Save `bank` to the inactive slot.
///
/// Returns `true` when the ROM reported success for both erase and program.
pub fn save(bank: &Bank) -> bool {
    let (slot, generation) = inactive_slot();
    let mut record = Record::new(generation, bank);

    interrupt::free(|_| {
        // Erase first; the ROM expects a 4 KiB-aligned address and size.
        let erase_flags = 0x0000_0100; // secure, erase, storage address space
        let mut dummy = [0u8; 1];
        let erase_rc = flash_op(erase_flags, slot, 4096, &mut dummy);
        if erase_rc != 0 {
            return false;
        }
        let program_flags = 0x0001_0100; // secure, program
        let program_rc = flash_op(program_flags, slot, PROGRAM_LEN, &mut record.bytes);
        unsafe {
            rom_data::flash_flush_cache();
        }
        program_rc == 0
    })
}

/// The number of bytes reserved for one slot, for tests and documentation.
pub const SLOT_BYTES: usize = 4096;

const _: () = assert!(RECORD_LEN <= SLOT_BYTES);
const _: () = assert!(PROGRAM_LEN.is_multiple_of(PAGE));
const _: () = assert!(PROGRAM_LEN >= RECORD_LEN);
