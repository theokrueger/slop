MEMORY {
    /*
     * RP2350 external (QSPI) flash. 4 MiB is what the **Pico 2** has fitted;
     * reduce this for a board with less, or for a partition table (A/B updates)
     * that reserves space at the top of flash.
     */
    /*
     * The top 8 KiB are reserved for the two patch-bank slots (see
     * src/flash_store.rs), so the linked image is limited to 4088 KiB.
     */
    FLASH : ORIGIN = 0x10000000, LENGTH = 4088K
    /*
     * RAM: 8 banks (SRAM0-SRAM7) on a striped mapping, which spreads load
     * across the banks evenly. This is the Pico 2's full 512 KiB working map.
     * The other 8 KiB of the chip's 520 KiB are the scratch banks at
     * 0x20080000 / 0x20081000, left out on purpose (bootrom/SDK convention).
     */
    RAM : ORIGIN = 0x20000000, LENGTH = 512K
}

SECTIONS {
    /* ### Boot ROM info
     *
     * Placed right after .vector_table so it stays within the first 4 KiB of
     * flash, where the Boot ROM (and picotool) look for it.
     */
    .start_block : ALIGN(4)
    {
        __start_block_addr = .;
        KEEP(*(.start_block));
        KEEP(*(.boot_info));
    } > FLASH

} INSERT AFTER .vector_table;

/* move .text to start /after/ the boot info */
_stext = ADDR(.start_block) + SIZEOF(.start_block);

SECTIONS {
    /* ### Picotool 'Binary Info' entries, referenced from the start block. */
    .bi_entries : ALIGN(4)
    {
        __bi_entries_start = .;
        KEEP(*(.bi_entries));
        . = ALIGN(4);
        __bi_entries_end = .;
    } > FLASH
} INSERT AFTER .text;

SECTIONS {
    /* ### Boot ROM extra info, last so it can carry a signature. */
    .end_block : ALIGN(4)
    {
        __end_block_addr = .;
        KEEP(*(.end_block));
    } > FLASH

} INSERT AFTER .uninit;

/* The inserted FLASH section moves `.`; anchor these Cortex-M-RT RAM
 * boundaries to the aligned end of .uninit instead. */
__sheap = __euninit;
_stack_end = __euninit;

PROVIDE(start_to_end = __end_block_addr - __start_block_addr);
PROVIDE(end_to_start = __start_block_addr - __end_block_addr);
