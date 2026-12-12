//! Power-fail-safe patch/sequence storage on the single-core Pico 2 firmware.
//!
//! Two 4 KiB sectors at the top of the 4 MiB flash hold A/B copies of the bank.
//! The same selection rule is used for loading and for deciding which sector
//! to erase: a failed save leaves the selected copy intact.

use core::mem::MaybeUninit;
use cortex_m::{asm, interrupt};
use rp235x_hal::{pac, rom_data};

use crate::bank::Bank;

#[path = "flash_record.rs"]
mod flash_record;
use flash_record::{
    Format, LEGACY_SEAL_BYTES, LEGACY_SEAL_OFFSET, PAGE_BYTES, PROGRAM_BYTES, Record, Slot,
    legacy_seal, newest,
};

/// One flash erase sector.
pub const SLOT_BYTES: usize = flash_record::SLOT_BYTES;

/// Two 4 KiB slots at the top of the Pico 2's 4 MiB flash.
pub const SLOT_A: u32 = 0x103F_E000;
pub const SLOT_B: u32 = 0x103F_F000;

impl Slot {
    fn address(self) -> u32 {
        match self {
            Self::A => SLOT_A,
            Self::B => SLOT_B,
        }
    }

    fn seal_address(self) -> u32 {
        self.address() + LEGACY_SEAL_OFFSET as u32
    }
}

fn read_slot(slot: Slot) -> Option<Record> {
    let mut image = [0; PROGRAM_BYTES];
    let mut seal = [0; LEGACY_SEAL_BYTES];
    unsafe {
        core::ptr::copy_nonoverlapping(
            slot.address() as *const u8,
            image.as_mut_ptr(),
            image.len(),
        );
        core::ptr::copy_nonoverlapping(
            slot.seal_address() as *const u8,
            seal.as_mut_ptr(),
            seal.len(),
        );
    }
    Record::decode(&image, seal)
}

fn active_slot() -> Option<(Slot, Record)> {
    newest(read_slot(Slot::A), read_slot(Slot::B))
}

/// Load the newest valid bank, or `None` if both slots are blank/corrupt.
pub fn load() -> Option<Bank> {
    active_slot().map(|(_, record)| record.bank)
}

// RP2350 CFLASH flags: secure access, storage address space (the address
// still includes XIP_BASE), with operation 0 = erase or 1 = program.
const ERASE_FLAGS: u32 = 0x0000_0100;
const PROGRAM_FLAGS: u32 = 0x0001_0100;

type FlashRoutine = unsafe extern "C" fn();

struct FlashRom {
    connect: FlashRoutine,
    exit_xip: FlashRoutine,
    op: unsafe extern "C" fn(u32, u32, u32, *mut u8) -> i32,
    flush: FlashRoutine,
}

/// The only routine entered while XIP may be unavailable. Its callees are
/// pre-resolved ROM entries and the copy of the boot XIP setup in SRAM.
/// Cortex-M-RT copies `.data.*` into SRAM at reset.
#[inline(never)]
#[unsafe(link_section = ".data.flash_op_in_sram")]
unsafe fn flash_op_in_sram(
    rom: &FlashRom,
    restore_xip: FlashRoutine,
    flags: u32,
    address: u32,
    len: u32,
    buffer: *mut u8,
) -> bool {
    // The SDK preserves pad controls across connect/exit. The Pico 2 has no
    // secondary QSPI/PSRAM device whose QMI configuration needs saving.
    let pads = pac::PADS_QSPI::ptr()
        .cast_mut()
        .cast::<u32>()
        .wrapping_add(1);
    let mut saved_pads = [0; 6];
    for (i, saved) in saved_pads.iter_mut().enumerate() {
        *saved = unsafe { pads.add(i).read_volatile() };
    }

    unsafe {
        (rom.connect)();
        (rom.exit_xip)();
        let rc = (rom.op)(flags, address, len, buffer);
        // Even on a ROM error, restore the boot-time mode before returning
        // to flash and make any changes visible through XIP.
        (rom.flush)();
        restore_xip();
        for (i, saved) in saved_pads.into_iter().enumerate() {
            pads.add(i).write_volatile(saved);
        }
        rc == 0
    }
}

fn flash_matches(address: u32, expected: &[u8]) -> bool {
    expected
        .iter()
        .enumerate()
        .all(|(i, &byte)| unsafe { (address as *const u8).add(i).read_volatile() == byte })
}

fn flash_sector_erased(address: u32) -> bool {
    (0..SLOT_BYTES / 4)
        .all(|i| unsafe { (address as *const u32).add(i).read_volatile() == u32::MAX })
}

/// Save `bank` to the inactive slot. Returns `true` only after read-back.
pub fn save(bank: &Bank) -> bool {
    let (target, generation, seal) = match active_slot() {
        Some((slot, record)) => (
            slot.other(),
            record.generation.wrapping_add(1),
            (record.format == Format::Legacy).then(|| (slot, legacy_seal(record.generation))),
        ),
        None => (Slot::A, 1, None),
    };
    let mut image = Record::encode(generation, bank);
    if Record::decode(&image, [0xff; LEGACY_SEAL_BYTES]).is_none() {
        return false;
    }

    let rom = FlashRom {
        connect: rom_data::connect_internal_flash::ptr(),
        exit_xip: rom_data::flash_exit_xip::ptr(),
        op: rom_data::flash_op::ptr(),
        flush: rom_data::flash_flush_cache::ptr(),
    };
    interrupt::free(|_| {
        // Match the SDK's BOOTROM_LOCK_FLASH_OP (boot lock 1). The HAL's raw
        // FO binding does not acquire it. Try even when ROM checks are off;
        // if held elsewhere, do not touch the QSPI or release their lock.
        let lock = unsafe { &*pac::BOOTRAM::ptr() }.bootlock1();
        if lock.read().bits() == 0 {
            return false;
        }
        asm::dmb();

        // RP2350 Pico SDK `flash_init_boot2_copyout`: 64 words starting at
        // BOOTRAM_BASE (offset zero), called from SRAM with the Thumb bit set.
        let mut setup = MaybeUninit::<[u32; 64]>::uninit();
        let dst = setup.as_mut_ptr().cast::<u32>();
        let src = pac::BOOTRAM::ptr().cast::<u32>();
        for i in 0..64 {
            unsafe { dst.add(i).write(src.add(i).read_volatile()) };
        }
        asm::dsb();
        asm::isb();
        let restore_xip: FlashRoutine = unsafe { core::mem::transmute(dst.cast::<u8>().add(1)) };

        let success = (|| {
            let op = |flags, address, len, buffer| unsafe {
                flash_op_in_sram(&rom, restore_xip, flags, address, len, buffer)
            };
            if let Some((slot, seal)) = seal {
                // Only program the unused page, without erasing or touching
                // the legacy record itself. Verify it before erasing anything.
                let address = slot.seal_address();
                let mut page = [0xff; PAGE_BYTES];
                page[..LEGACY_SEAL_BYTES].copy_from_slice(&seal);
                if !op(PROGRAM_FLAGS, address, PAGE_BYTES as u32, page.as_mut_ptr())
                    || !flash_matches(address, &page)
                {
                    return false;
                }
            }
            let address = target.address();
            op(
                ERASE_FLAGS,
                address,
                SLOT_BYTES as u32,
                core::ptr::null_mut(),
            ) && flash_sector_erased(address)
                && op(
                    PROGRAM_FLAGS,
                    address,
                    PROGRAM_BYTES as u32,
                    image.as_mut_ptr(),
                )
                && flash_matches(address, &image)
        })();

        asm::dmb();
        unsafe { lock.write_with_zero(|w| w.bits(0)) };
        success
    })
}
