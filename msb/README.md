# oruga MSBMSBMSB

RP2040 firmware that turns a Waveshare **RP2040-Zero** (or another native-USB
RP2040 board) into a three-button USB HID keyboard.

- **Button 1** picks a random quote from quote list 1 and types it in full.
- **Button 2** picks a random quote from quote list 2 and types it in full.
- **Enter** is pressed once the press queue is empty, so pressing both quote
  buttons together types both quotes and then a single Enter.
- **Button 3** sends **Left Ctrl + C** to the host and locks out Buttons 1 and 2
  while it is pressed.

Every button produces exactly one action per physical press. Holding a button
down does not repeat it. The keyboard enumerates with USB ID
**`03a8:a670`** and product name **`oruga MSBMSBMSB`**.

## Wiring

The firmware uses the RP2040's internal pull-ups, so the buttons are wired
active-low: one side of each normally-open switch goes to the GPIO, and the
other side goes to **GND**. Do not connect the buttons to 3V3.

| Button | Action | RP2040-Zero pad | Waveshare P1 header pin |
| --- | --- | --- | --- |
| 1 | Type quote list 1 + Enter | **GP2** | P1-3 |
| 2 | Type quote list 2 + Enter | **GP3** | P1-4 |
| 3 | Send Left Ctrl + C | **GP4** | P1-5 |
| Common | Ground | **GND** | P1-22 (edge) or P3-5 (underside pad) |

```text
RP2040-Zero                           Normally-open push buttons

GP2  (P1-3)  --------------------------o/ o-----+
GP3  (P1-4)  --------------------------o/ o-----+---- GND
GP4  (P1-5)  --------------------------o/ o-----+   (P1-22 edge or P3-5 pad)
```

Go by the GPIO labels printed on the RP2040-Zero. In Waveshare's schematic and
in `hardware/msb.kicad_sch`, P1-1 through P1-23 are the 23 pads around the board
edge, with P1-3 = GP2, P1-4 = GP3, P1-5 = GP4, P1-22 = GND, and P1-23 = VSYS.
P2-1 through P2-5 (GP17-GP21) and P3-1 through P3-5 (GP22-GP25 and GND) are the
underside solder pads. If counting the edge pads physically from the VSYS/5V
end, GP4 / GP3 / GP2 are positions 19 / 20 / 21 and GND is position 2. On a
full-size Raspberry Pi Pico, the same signals are GP2 / GP3 / GP4 on header
pins 4 / 5 / 6.

Each switch has its own GPIO, so this is **not** a key matrix:

- **Pull-up resistors:** none needed externally. `gpio_pull_up()` is enabled on
  GP2, GP3, and GP4. The internal pull-ups hold a released button high; the
  switch pulls the pin to GND when pressed.
- **Diodes:** none needed. Diodes are for preventing ghosting in a matrix, and
  there is no matrix here.
- **Series resistors:** not required for short wires. If you are wiring panel
  buttons with long cables, an optional 330 ohm to 1 kohm resistor in series
  between the GPIO and the switch is harmless.
- **Optional debounce capacitor:** each switch can have a 100 nF capacitor
  across it (GPIO to GND) for extra noise immunity. Firmware debouncing is
  already enabled, so this is optional.

Do not use an external pull-down, and do not wire a button to 3V3: the firmware
looks for a high-to-low transition (pressed = GND). Avoid repurposing GP2-GP4;
the RP2040-Zero's own BOOT and RESET buttons are separate and continue to be
used for flashing. Power the board through its USB-C port.

## Schematic

The KiCad schematic for the RP2040-Zero and the three buttons is in
[`hardware/`](hardware/):

- `hardware/msb.kicad_pro` - KiCad project
- `hardware/msb.kicad_sch` - main schematic
- `hardware/msb.kicad_sym` - local `RP2040-Zero` module symbol
- `hardware/sym-lib-table` - project symbol library table
- `hardware/msb-schematic.pdf` - rendered schematic for quick viewing

Open `hardware/msb.kicad_pro` or `hardware/msb.kicad_sch` in KiCad (checked
with KiCad 10.0.5; ERC reports zero violations). The schematic shows:

- U1 as the complete RP2040-Zero module: P1 edge header (23 pins) plus P2/P3
  underside pads.
- SW1 from GP2 (P1-3) to GND for quote list 1 + Enter.
- SW2 from GP3 (P1-4) to GND for quote list 2 + Enter.
- SW3 from GP4 (P1-5) to GND for Left Ctrl + C.
- A common GND bus for the three button commons, tied to both the P1-22 edge
  GND and the P3-5 underside GND pad.
- No external pull-ups, series resistors, or diodes. A `PWR_FLAG` is attached
  to GND for ERC only; it is not a physical component.
- Unused module pins marked with no-connect flags. The switch footprints are
  set to `Button_Switch_THT:SW_PUSH_6mm_H5mm` as a reasonable default; change
  them if using different buttons.

## Button behavior

- Each GPIO is sampled every 1 ms. A press is accepted only after the input has
  been stable in the pressed state for 20 ms, and the release must be stable
  for 20 ms before the next press is seen. This is a contact-bounce filter, not
  a hold time: a quick tap registers as long as it lasts about 20 ms.
- An action is generated only on the debounced released-to-pressed transition.
  The button must be released and pressed again to generate the next action, so
  holding a button for any length of time still produces just one action.
- A button held while the board powers up is ignored until it is released and
  pressed again.
- `REPEAT_MS` in `src/main.c` is dead time for one button after a press is
  accepted. It is `0`, so every bounce-free press counts no matter how fast the
  same button is tapped again; raise it (250 was tried, and it made ordinary
  taps disappear) if a fast re-press should be swallowed as one press.
- Presses are put in a 10-entry FIFO queue. If a quote button is pressed while
  a quote is still being typed, that action runs after the current one finishes.
  If more than 10 presses are pending, the newest presses are dropped. The same
  button can be pressed repeatedly: every accepted press adds one more input
  from that button's list, and the press that arrives does not cancel the ones
  already queued.
- **One Enter per batch:** when a quote finishes while presses are still queued,
  its Enter is held back so the queued quotes are typed on the same line first.
  The Enter is sent as soon as the queue is empty (and no action is in flight),
  so pressing Buttons 1 and 2 together types both quotes and then one Enter.
  The lockout below cancels a held-back Enter along with the queued presses.
- **Space between queued quotes:** a single space is typed between two queued
  quotes, so a batch reads `quote one. quote two.` instead of running together.
  The space is not added before a queued Button 3 press, and there is no space
  before the final Enter.
- **Button 3 is an override/lockout:** while SW3 is held down, SW1 and SW2 do
  nothing. Pressing SW3 cancels any quote currently being typed, discards
  queued quote presses, sends one Ctrl+C, and keeps SW1/SW2 disabled until SW3
  is released. A quote button held through the lockout does not fire later; it
  must be released and pressed again after SW3 is released.
- Quote selection is random within the selected list. The same list will not
  pick its immediately previous quote twice in a row (unless the list has only
  one entry).
- Quote characters are sent as key-down, 8 ms hold, key-up, 8 ms gap. After the
  last character, the firmware sends Enter (key-down, hold, key-up), unless
  more presses are queued; see the Enter-delay bullet above.
- Button 3 sends a keyboard report with Left Ctrl and C held together, then a
  release report.
- The keymap sends standard US-layout HID usage codes. The host should be using
  a US (or compatible) keyboard layout for punctuation to match the quotes.

## USB identity

| Field | Value |
| --- | --- |
| VID | `0x03A8` |
| PID | `0xA670` |
| Manufacturer string | `oruga` |
| Product string | `oruga MSBMSBMSB` |
| Serial string | `MSBMSBMSB` |
| Device class | HID keyboard, boot protocol compatible |
| Report | 8-byte boot keyboard report (6-key rollover) |
| Endpoint | EP1 IN, interrupt, 8 bytes, 1 ms polling interval |
| Power | Bus powered, 100 mA maximum |

The descriptors live in `src/usb_descriptors.c`; the VID/PID and strings are in
`include/usb_descriptors.h`.

## Editing the quotes

Edit `include/quotes.h`:

- `quotes_button_1[]` is the list used by Button 1.
- `quotes_button_2[]` is the list used by Button 2.

Keep quotes as single-line ASCII text. Letters, digits, spaces, and normal
US-keyboard punctuation are supported, along with embedded `\n` and `\t`.
Non-ASCII bytes are skipped while typing. Keep both lists non-empty.

## Build

Requirements:

- Raspberry Pi Pico SDK (tested with **2.2.0** and **2.3.1**) with its
  TinyUSB submodule initialized
- `arm-none-eabi-gcc` on `PATH` (tested with Arm GNU Toolchain 14.2.1)
- CMake 3.13 or newer
- Ninja or Make

```sh
# Example SDK checkout; the TinyUSB submodule is required.
git clone --depth 1 --branch 2.3.1 \
    --recurse-submodules --shallow-submodules \
    https://github.com/raspberrypi/pico-sdk.git ~/pico-sdk

export PICO_SDK_PATH=~/pico-sdk

cmake -S . -B build -G Ninja -DPICO_BOARD=pico
cmake --build build -j
```

If your SDK was cloned without submodules, run:

```sh
git -C "$PICO_SDK_PATH" submodule update --init
```

The build produces `build/oruga_msb.uf2` (plus `.elf`, `.bin`, and `.hex`).
`pico` is the correct generic RP2040 board target for the RP2040-Zero (the
firmware uses no Pico-specific peripherals); pass `-DPICO_BOARD=...` for another
board definition if needed.

## Flash

1. Unplug the board.
2. Hold **BOOT**, press and release **RESET**, then release **BOOT**. (On a
   full-size Pico, hold BOOTSEL while connecting USB instead.) A drive named
   `RPI-RP2` appears.
3. Copy `build/oruga_msb.uf2` to that drive. The board reboots and enumerates
   as the keyboard.

With `picotool` installed, you can also boot the board into BOOTSEL mode and
run `picotool load -x build/oruga_msb.uf2`.

## Check it

On Linux:

```sh
lsusb -d 03a8:a670 -v | grep -E 'idVendor|idProduct|iProduct|iManufacturer'
```

The product should read `oruga MSBMSBMSB`. Open a text editor and press
Buttons 1 and 2; each press should type one quote and a newline. To check
Button 3, run `sleep 60` in a terminal and press it; the sleep command should
be interrupted (Ctrl+C).

## Source layout

- `src/main.c` - button scanning/debouncing, event queue, quote selection, and
  HID typing state machine
- `src/keymap.c`, `include/keymap.h` - ASCII to USB HID keycode translation
- `src/usb_descriptors.c`, `include/usb_descriptors.h` - USB/HID descriptors and
  identity strings
- `include/quotes.h` - editable quote lists
- `include/tusb_config.h` - TinyUSB device configuration
- `CMakeLists.txt`, `pico_sdk_import.cmake` - Pico SDK build
