#!/usr/bin/env python3
"""Audit the panel against the firmware.

The board (`hw/netlist.py` -> `hw/gen_pcb.py`) and the firmware (`src/`) are two
descriptions of the same instrument, written from opposite ends: the board says
which pad of which part carries which net, the firmware says which GPIO, mux
channel or matrix position it expects each control on.  Nothing in either one
catches a disagreement, and a disagreement is silent - a slider that moves the
wrong parameter still moves something.

This script joins them.  It parses the firmware's constants (the pin map, the
mux channel map, the button and key order, the lamp channels, the I2C
addresses), reads the board's netlist, and applies the datasheet pinouts that
sit between them.  Every check is a claim about one component, so a failure
names the part and the two sides that disagree:

    python3 hw/audit.py           # 0 when every check passes

The checks are deliberately independent of the placement: they would pass on
any board with the same netlist. One check guards the BOM selection instead:
the power toggle must be a 2-position ON-ON DPDT, because the PCB wires only
its outer throws.
"""

from __future__ import annotations

import re
import sys
from importlib import import_module
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parent
sys.path.insert(0, str(HERE))

netlist = import_module("netlist")
silkscreen = import_module("silkscreen")

SRC = ROOT / "src"

# ---------------------------------------------------------------------------
# The parts' pinouts, from the datasheets in hw/datasheets.
# ---------------------------------------------------------------------------

# CD74HC4067 SSOP-24: pin 9 is I0, pin 8 is I1, ... pin 2 is I7, pin 23 is I8
# ... pin 16 is I15; pin 1 is the common.
MUX_CHANNEL_PAD = {0: "9", 1: "8", 2: "7", 3: "6", 4: "5", 5: "4", 6: "3",
                   7: "2", 8: "23", 9: "22", 10: "21", 11: "20", 12: "19",
                   13: "18", 14: "17", 15: "16"}

# TLC59116 TSSOP-28: OUT0..OUT3 = 6,7,8,9; OUT4..OUT7 = 11,12,13,14;
# OUT8..OUT15 = 15,16,17,18,20,21,22,23.
TLC_OUT_PAD = ["6", "7", "8", "9", "11", "12", "13", "14",
               "15", "16", "17", "18", "20", "21", "22", "23"]
TLC_ADDRESS_PADS = ["2", "3", "4", "5"]  # A0..A3

# Raspberry Pi Pico 2: the pad number is the pin number on the module, so map
# the pins that carry a GPIO to their GPIO number.
PICO_GPIO = {
    "1": 0, "2": 1, "4": 2, "5": 3, "6": 4, "7": 5, "9": 6, "10": 7,
    "11": 8, "12": 9, "14": 10, "15": 11, "16": 12, "17": 13, "19": 14,
    "20": 15, "21": 16, "22": 17, "24": 18, "25": 19, "26": 20, "27": 21,
    "29": 22, "30": "RUN", "31": 26, "32": 27, "34": 28, "35": "ADC_VREF",
    "36": "3V3_OUT", "37": "3V3_EN", "39": "VSYS", "40": "VBUS",
}

MX_REFS = [f"SW{i}" for i in range(1, 56)]


def net(ref: str, pad: str) -> str:
    return netlist.PIN_NET.get(f"{ref}.{pad}", "")


def camel_to_screaming(name: str) -> str:
    """`VcoRange` -> `VCO_RANGE`, `BendVco` -> `BEND_VCO`."""
    return re.sub(r"(?<!^)(?=[A-Z])", "_", name).upper()


# ---------------------------------------------------------------------------
# Firmware parsing
# ---------------------------------------------------------------------------

def rust(path: Path) -> str:
    return path.read_text()


def parse_matrix_pins() -> dict[str, int | list[int]]:
    text = rust(SRC / "main.rs")
    match = re.search(r"let matrix = MatrixPins \{(.*?)\n    \};", text, re.DOTALL)
    if not match:
        raise SystemExit("audit: no MatrixPins block in src/main.rs")
    block = match.group(1)
    pins: dict[str, int | list[int]] = {}
    for key in ("rows", "cols", "select"):
        body = re.search(rf"{key}:\s*\[([^\]]*)\]", block)
        if body:
            pins[key] = [int(v) for v in re.findall(r"\d+", body.group(1))]
    for key in ("enable",):
        body = re.search(rf"{key}:\s*(\d+)", block)
        if body:
            pins[key] = int(body.group(1))
    for key in ("rows", "cols", "select", "enable"):
        if key not in pins:
            raise SystemExit(f"audit: MatrixPins has no {key}")
    return pins


def parse_adc_pins() -> dict[str, int]:
    text = rust(SRC / "main.rs")
    return {name: int(gpio) for name, gpio in re.findall(
        r"(adc_\w+): \w+ = AdcPin::new\(pins\.gpio(\d+)", text)}


def parse_mux_map() -> list[list[str]]:
    text = rust(SRC / "input" / "rp2350_input" / "mod.rs")
    match = re.search(r"pub const MUX_MAP: \[\[KnobId; 16\]; 2\] = \[(.*?)\n\];",
                      text, re.DOTALL)
    if not match:
        raise SystemExit("audit: no MUX_MAP in rp2350_input/mod.rs")
    banks = re.findall(r"\[((?:\s*KnobId::\w+,?)+\s*)\]", match.group(1))
    return [re.findall(r"KnobId::(\w+)", bank) for bank in banks]


def parse_knob_nets() -> dict[str, str]:
    """Which net each `KnobId` is read from, by name, from the netlist."""
    nets = {camel_to_screaming(n): n for n in [
        "VcoRange", "VcoTune", "PulseWidth", "PwmMode", "PwmDepth",
        "PulseLevel", "SawLevel", "SubLevel", "SubWave", "NoiseLevel",
        "Cutoff", "Resonance", "EnvDepth", "ModDepth", "KeyFollow", "Hpf",
        "VcaMode", "Attack", "Decay", "Sustain", "Release", "EnvTrig",
        "LfoRate", "LfoWave", "LfoPitch", "Volume", "Portamento",
        "PortaMode", "BendVco", "BendVcf", "BendX", "BendY",
    ]}
    nets["Master"] = "MASTER"
    nets["Bpm"] = "BPM"
    # The two bend axes drop the underscore in the netlist's names.
    nets["BendX"] = "BENDX"
    nets["BendY"] = "BENDY"
    return nets


def parse_button_order() -> list[tuple[str, str]]:
    """`ButtonId` in index order: (group, variant)."""
    text = rust(SRC / "input" / "panel.rs")
    match = re.search(r"pub enum ButtonId \{(.*?)\n    \}", text, re.DOTALL)
    if not match:
        raise SystemExit("audit: no ButtonId enum in panel.rs")
    order: list[tuple[str, str]] = []
    for group, body in re.findall(r"(\w+) \{(.*?)\}", match.group(1), re.DOTALL):
        order += [(group, name) for name in re.findall(r"(\w+)\s*=", body)]
    return order


def parse_rust_list(name: str, path: Path) -> list[str]:
    text = rust(path)
    match = re.search(rf"pub const {name}: \[[^\]]*\] = \[(.*?)\];", text, re.DOTALL)
    if not match:
        raise SystemExit(f"audit: no {name} in {path}")
    return re.findall(r'"([^"]+)"', match.group(1))


def parse_led_channels() -> dict[str, int]:
    text = rust(SRC / "lamps.rs")
    return {name: int(channel) for name, channel in re.findall(
        r"const CH_(\w+): usize = (\d+);", text)}


def parse_tlc_addresses() -> dict[str, int]:
    text = rust(SRC / "leds.rs")
    return {name: int(addr, 16) for name, addr in re.findall(
        r"const ADDR_(\w+): u8 = (0x[0-9A-Fa-f]+);", text)}


# ---------------------------------------------------------------------------
# Board joins
# ---------------------------------------------------------------------------

def pico_gpio_nets() -> dict[int | str, str]:
    """GPIO (or `RUN`, `VSYS`, ...) -> net on the Pico 2's pads."""
    found = {}
    for pad, key in PICO_GPIO.items():
        found[key] = net("U8", pad)
    return found


def mux_channel(ref: str) -> dict[int, str]:
    return {channel: net(ref, pad) for channel, pad in MUX_CHANNEL_PAD.items()}


def cell(row_net: str, series_net: str) -> tuple[int, int] | None:
    """The (row, column) a switch throw drives, through its series diode."""
    row = re.fullmatch(r"ROW(\d)", row_net)
    if row is None:
        return None
    for diode in (f"D{i}" for i in range(1, 58)):
        if net(diode, "1") != series_net:
            continue
        column = re.fullmatch(r"COL(\d)", net(diode, "2"))
        if column is not None:
            return int(row.group(1)), int(column.group(1))
    return None


def matrix_bits() -> dict[int, tuple[str, str]]:
    """bit -> (ref, pad) for every populated matrix position."""
    bits: dict[int, tuple[str, str]] = {}
    for ref in MX_REFS:
        found = cell(net(ref, "1"), net(ref, "2"))
        if found is not None:
            bits[found[0] * 8 + found[1]] = (ref, "2")
    for pad in ("1", "4"):
        found = cell(net("SW66", "2"), net("SW66", pad))
        if found is not None:
            bits[found[0] * 8 + found[1]] = ("SW66", pad)
    return bits


# ---------------------------------------------------------------------------
# Checks
# ---------------------------------------------------------------------------

def check_pin_map() -> list[str]:
    """Every GPIO the firmware configures carries the net it expects."""
    problems = []
    pins = parse_matrix_pins()
    adc = parse_adc_pins()
    gpio = pico_gpio_nets()

    def row(key: str) -> list[int]:
        value = pins[key]
        if not isinstance(value, list):
            raise SystemExit(f"audit: MatrixPins.{key} is not a list")
        return value

    def one(key: str) -> int:
        value = pins[key]
        if not isinstance(value, int):
            raise SystemExit(f"audit: MatrixPins.{key} is not a number")
        return value

    want: dict[int | str, str] = {}
    for index, pin in enumerate(row("rows")):
        want[pin] = f"ROW_SEL_{'ABC'[index]}"
    for index, pin in enumerate(row("cols")):
        want[pin] = f"COL{index}"
    for index, pin in enumerate(row("select")):
        want[pin] = f"MUX_S{index}"
    want[one("enable")] = "MUX_EN_A"
    want[21] = "SYNC_CLOCK"
    want[22] = "SYNC_RESET"
    want[adc["adc_a"]] = "MUX_A_OUT"
    want[adc["adc_b"]] = "MUX_B_OUT"
    want[adc["adc_master"]] = "MUX_C_OUT"
    want["RUN"] = "RUN"
    want["VSYS"] = "VSYS"
    # The Pico's own I2C0 and SPI0 pins, in the order the firmware uses them.
    want[16] = "I2C_SDA"
    want[17] = "I2C_SCL"
    want[18] = "SPI_SCK"
    want[19] = "SPI_MOSI"
    want[20] = "DAC_CS"

    for key, expected in sorted(want.items(), key=lambda kv: str(kv[0])):
        actual = gpio.get(key, "")
        if actual != expected:
            problems.append(
                f"U8 pad for {key} ({expected}) is on net '{actual}'")
    # And nothing else on the left row may be a signal: the firmware's pin map
    # has to cover every pad it uses.
    for pin, gpio_number in PICO_GPIO.items():
        if not isinstance(gpio_number, int):
            continue
        if gpio_number in want or net("U8", pin) in ("", "GND"):
            continue
        problems.append(
            f"U8.{pin} (GP{gpio_number}) is on net "
            f"'{net('U8', pin)}' but the firmware does not drive it")
    return problems


def check_mux_channels() -> list[str]:
    """MUX_MAP's channel order is the board's channel order."""
    problems = []
    names = parse_knob_nets()
    mux_map = parse_mux_map()
    for bank, ref in ((0, "U6"), (1, "U7")):
        channels = mux_channel(ref)
        for channel, knob in enumerate(mux_map[bank]):
            actual = channels[channel]
            stem = names.get(knob, camel_to_screaming(knob))
            if not actual.endswith(stem):
                problems.append(
                    f"{ref} channel {channel} ({knob}): net '{actual}' "
                    f"does not end in {stem}")
    # Bank C is read by `read_aux`, master first, then BPM.
    bank_c = mux_channel("U12")
    for channel, expected in ((0, "MASTER_VOL"), (1, "BPM_VOL"),
                              (2, "BEND_LFO")):
        if bank_c[channel] != expected:
            problems.append(
                f"U12 channel {channel}: net '{bank_c[channel]}', "
                f"expected {expected}")
    if len(mux_map) != 2 or any(len(bank) != 16 for bank in mux_map):
        problems.append(f"MUX_MAP shape is {[len(b) for b in mux_map]}, not 2x16")
    return problems


def check_keybed() -> list[str]:
    """KEY_NAMES order is the matrix's key order, and the notes are labelled."""
    problems = []
    names = parse_rust_list("KEY_NAMES", SRC / "input" / "panel.rs")
    if names != silkscreen.KEYS:
        problems.append("KEY_NAMES and silkscreen.KEYS differ")
    if len(names) != 32:
        problems.append(f"KEY_NAMES has {len(names)} keys, not 32")
    bits = matrix_bits()
    for index, name in enumerate(names):
        entry = bits.get(index)
        if entry is None:
            problems.append(f"key {index} ({name}) has no matrix position")
            continue
        ref = entry[0]
        label = silkscreen.FUNCTIONS.get(ref)
        if label != name:
            problems.append(
                f"key {index}: firmware says {name}, board labels {ref} '{label}'")
    return problems


def check_buttons() -> list[str]:
    """The button order is the matrix order, labels and all."""
    problems = []
    order = parse_button_order()
    if len(order) != 57:
        problems.append(f"ButtonId has {len(order)} entries, not 57")
    bits = matrix_bits()

    # The nine instrument buttons, in the enum's order, with the panel label
    # each one has to carry.
    instrument = [name for group, name in order if group == "Instrument"]
    expected = {
        "Save": "SAVE", "Load": "LOAD", "Play": "PLAY", "Arp": "ARP",
        "Hold": "HOLD", "Transpose": "TRANSPOSE", "SeqClear": "CLEAR",
    }
    for name in instrument:
        index = 48 + instrument.index(name)
        entry = bits.get(index)
        if entry is None:
            problems.append(f"button {name} has no matrix position")
            continue
        ref, pad = entry
        if name in expected:
            label = silkscreen.FUNCTIONS.get(ref)
            if label != expected[name]:
                problems.append(
                    f"button {name} (bit {index}) is {ref} '{label}'")
        elif name == "OctaveUp":
            if (ref, pad) != ("SW66", "4"):
                problems.append(
                    "octave up is not the SW66 top throw "
                    f"(it is {ref}.{pad})")
        elif name == "OctaveDown":
            if (ref, pad) != ("SW66", "1"):
                problems.append(
                    "octave down is not the SW66 bottom throw "
                    f"(it is {ref}.{pad})")

    # Sequencer steps: bit 32..47 are SW33..SW48, labelled STEP 1..16.
    for index in range(16):
        entry = bits.get(32 + index)
        label = silkscreen.FUNCTIONS.get(entry[0]) if entry else None
        if label != f"STEP {index + 1}":
            problems.append(
                f"step {index + 1}: bit {32 + index} is {entry} '{label}'")
    return problems


def check_pot_direction() -> list[str]:
    """A slider has to read low at the player end and high at the far end."""
    problems = []
    for ref in silkscreen.CHANNEL_REFS:
        if not ref.startswith("RV"):
            continue
        near, far = net(ref, "1"), net(ref, "3")
        if near != "GND" or far != "+3V3":
            problems.append(
                f"{ref}: pad 1 (player end) on '{near}', pad 3 on '{far}' "
                "- the slider would read backwards")
    for ref in sorted(silkscreen.SELECTOR_PARTS):
        near, far = net(ref, "1"), net(ref, "4")
        if near != "GND" or far != "+3V3":
            problems.append(
                f"{ref}: throw 1 (player end) on '{near}', throw 4 on '{far}'")
    return problems


def check_lamps() -> list[str]:
    """The lamp channels the firmware writes are the lamps the board has."""
    problems = []
    channels = parse_led_channels()
    step_labels = {
        "PLAY": 27, "ARP": 28, "HOLD": 29, "TRANSPOSE": 30,
    }
    for name, channel in channels.items():
        if name not in step_labels:
            problems.append(f"lamps.rs has an unknown channel {name}")
            continue
        ref = f"LED{step_labels[name]}"
        label = silkscreen.FUNCTIONS.get(ref)
        if label != name:
            problems.append(f"{ref} is labelled '{label}', not {name}")
        driver_net = net("U2", TLC_OUT_PAD[channel])
        lamp_net = net(ref, "1")
        if driver_net != lamp_net:
            problems.append(
                f"U2 OUT{channel} is net '{driver_net}', "
                f"but {ref} ({name}) cathode is '{lamp_net}'")
    # Step lamps: OUT0..15 -> LED1..16 in order.
    for channel in range(16):
        pad = TLC_OUT_PAD[channel]
        expected = f"LED_STEP{channel}"
        if net("U1", pad) != expected:
            problems.append(
                f"U1 OUT{channel} is net '{net('U1', pad)}', not {expected}")
        ref = f"LED{channel + 1}"
        if silkscreen.FUNCTIONS.get(ref) != f"STEP {channel + 1}":
            problems.append(f"{ref} is not labelled STEP {channel + 1}")
    return problems


def check_addresses() -> list[str]:
    """The TLC59116 hardware addresses match the I2C addresses in use."""
    problems = []
    addresses = parse_tlc_addresses()
    expected = {"STEPS": ("U1", 0x60), "STATUS": ("U2", 0x61)}
    for name, (ref, address) in expected.items():
        if addresses.get(name) != address:
            problems.append(
                f"leds.rs ADDR_{name} is {addresses.get(name)}, expected {address:#04x}")
        strap = 0
        for bit, pad in enumerate(TLC_ADDRESS_PADS):
            if net(ref, pad) == "+3V3":
                strap |= 1 << bit
            elif net(ref, pad) != "GND":
                problems.append(
                    f"{ref} A{bit} (pad {pad}) is '{net(ref, pad)}', "
                    "not a supply")
        base = 0x60
        if base + strap != address:
            problems.append(
                f"{ref} strapping gives {base + strap:#04x}, "
                f"firmware uses {address:#04x}")
    return problems


def check_outputs() -> list[str]:
    """Each IC's supply and ground pins are on the rails its datasheet needs."""
    problems = []
    supplies = {
        # ref: (VCC/VDD pads, expected net, GND pads)
        "U3": (["16"], "+3V3", ["8"]),
        "U4": (["1", "6"], "+3V3", ["7"]),  # VDD and VREF
        "U5": (["8"], "+3V3", ["4"]),
        "U11": (["6"], "+5V", ["4"]),
        "U6": (["24"], "+3V3", ["12"]),
        "U7": (["24"], "+3V3", ["12"]),
        "U12": (["24"], "+3V3", ["12"]),
        "U1": (["28"], "+3V3", ["10", "19", "24"]),
        "U2": (["28"], "+3V3", ["10", "19", "24"]),
        "U10": (["2"], "+5V", ["1"]),
        "U13": (["5"], "+3V3", ["2"]),
    }
    for ref, (vcc, rail, gnd) in supplies.items():
        for pad in vcc:
            if net(ref, pad) != rail:
                problems.append(f"{ref}.{pad} is '{net(ref, pad)}', not {rail}")
        for pad in gnd:
            if net(ref, pad) != "GND":
                problems.append(f"{ref}.{pad} is '{net(ref, pad)}', not GND")
    # Two pins in the same package must not share a signal net.
    for ref in ("U1", "U2", "U6", "U7", "U12", "U4", "U3"):
        seen: dict[str, str] = {}
        for pad, name in netlist.PIN_NET.items():
            part, _, pad_number = pad.rpartition(".")
            if part != ref or name in ("GND", "+3V3", "+5V"):
                continue
            if name in seen:
                problems.append(
                    f"{ref}: pads {seen[name]} and {pad_number} share net {name}")
            seen[name] = pad_number
    return problems


def check_joystick() -> list[str]:
    """The bender's two wipers go to the two ADC channels the firmware reads."""
    problems = []
    # MUX_MAP bank B channels 14 and 15 are the two bend axes.
    bank_b = mux_channel("U7")
    for channel, knob in ((14, "BendX"), (15, "BendY")):
        axis = "POT_BENDX" if knob == "BendX" else "POT_BENDY"
        if bank_b[channel] != axis:
            problems.append(
                f"U7 channel {channel} is '{bank_b[channel]}', not {axis}")
    pad_x = [p for p in ("2", "5") if net("J3", p) == "POT_BENDX"]
    pad_y = [p for p in ("2", "5") if net("J3", p) == "POT_BENDY"]
    if not pad_x or not pad_y:
        problems.append(
            "the joystick's wipers are not on POT_BENDX/POT_BENDY")
    # Both rails: +3V3 on the pot's V+ ends, GND on the others.
    rails = {pad: net("J3", pad) for pad in ("1", "3", "4", "6")}
    want = {"1": "+3V3", "3": "GND", "4": "+3V3", "6": "GND"}
    for pad, expected in want.items():
        if rails[pad] != expected:
            problems.append(f"J3.{pad} is '{rails[pad]}', not {expected}")
    if net("J3", "7") != "BEND_LFO" or net("J3", "8") != "GND":
        problems.append(
            f"J3 push switch is {net('J3', '7')}/{net('J3', '8')}, "
            "expected BEND_LFO/GND")
    if (net("U12", "7") != "BEND_LFO"
            or net("R37", "1") != "BEND_LFO"
            or net("R37", "2") != "+3V3"):
        problems.append("the bender push is not on U12.C2 with an R37 pull-up")
    return problems


def check_pin_functions() -> list[str]:
    """Every signal pin is on the net its datasheet pin table names.

    `check_pin_map` proves the Pico's pads carry the firmware's nets and
    `check_outputs`/`check_addresses` the supplies; this table covers what is
    left: each IC's, connector's and switch's signal pins, and the pins the
    datasheet leaves open (gain, NC, spare throws).  The numbers are the
    packaged pins from `hw/datasheets`, so a transposed pin is named.
    """
    problems: list[str] = []
    want: dict[str, dict[str, str]] = {
        # 74HC138: A/B/C are the row index, LSB first; G1 high, G2A/G2B low;
        # Y0..Y7 (pins 15..7) drive ROW0..ROW7.
        "U3": {"1": "ROW_SEL_A", "2": "ROW_SEL_B", "3": "ROW_SEL_C",
               "6": "+3V3", "15": "ROW0", "14": "ROW1", "13": "ROW2",
               "12": "ROW3", "11": "ROW4", "10": "ROW5", "9": "ROW6",
               "7": "ROW7"},
        # MCP4921: LDAC low (latch on CS), VREF at the rail.
        "U4": {"2": "DAC_CS", "3": "SPI_SCK", "4": "SPI_MOSI", "5": "GND",
               "6": "+3V3", "8": "DAC_OUT"},
        # MCP6002: A buffers the filter, B the 1.65 V mid-rail.
        "U5": {"1": "AUDIO_OUT", "2": "AUDIO_OUT", "3": "AUDIO_F2",
               "5": "BIAS_DIV", "6": "BIAS", "7": "BIAS"},
        # LM386: inverting input grounded, output, bypass, supply.
        "U11": {"2": "GND", "3": "LM_IN", "5": "LM_OUT", "7": "LM_BYP"},
        # 74LVC1G04 (DBV): A on 2, Y on 4; pin 1 is NC, not A.
        "U9": {"2": "MUX_EN_A", "4": "MUX_EN_B"},
        # 74LVC2G17: clock on 1A/1Y, reset on 2A/2Y.
        "U13": {"1": "SYNC_CLOCK_IN", "3": "SYNC_RESET_IN",
                "4": "SYNC_RESET", "6": "SYNC_CLOCK"},
        # Sync jack: tip clock, ring reset, sleeve ground; the second ring
        # contact is unused.
        "J4": {"T": "SYNC_CLOCK_RAW", "R1": "SYNC_RESET_RAW", "S": "GND"},
        # MCP1700 TO-92: 2 VIN, 3 VOUT (not the SOT-23 order).
        "U10": {"2": "+5V", "3": "+3V3"},
        # AO3401A: gate, source at the input, drain at the load.
        "Q1": {"1": "GATE", "2": "VSYS", "3": "+5V"},
        # Jack: the tip is the output node, the ring reaches it through its
        # own series resistor, the sleeve is ground. The two contacts must not
        # share a net (see `check_jack`).
        "J1": {"T": "AUDIO_HPT", "R": "AUDIO_HPR", "S": "GND"},
        # This OLED module is VCC-first; a GND-first module is incompatible.
        "DS1": {"1": "+3V3", "2": "GND", "3": "I2C_SCL", "4": "I2C_SDA"},
        # Power toggle: pole A (common 2) gates Q1, pole B (common 5) holds
        # RUN low; throws 1 and 6 are opposite throws of the 2-position ON-ON
        # part. A 3-position ON-NONE-ON part must not be fitted: its centre
        # leaves both poles open and RUN released.
        "SW65": {"1": "GATE", "2": "GND", "5": "RUN", "6": "GND"},
        # Octave SP3T: common on 2, -1 on 1, +1 on 4, centre open.
        "SW66": {"1": "SW55", "2": "ROW6", "4": "SW54"},
        # Pico 2: AGND on 33 and ADC_VREF on 35 (pin 36 is 3V3, not 35).
        "U8": {"33": "GND", "35": "+3V3"},
    }
    for ref, pads in want.items():
        for pad, expected in pads.items():
            if net(ref, pad) != expected:
                problems.append(
                    f"{ref}.{pad} is '{net(ref, pad)}', expected {expected}")

    open_pads = {
        "U11": ["1", "8"],          # gain pins: open = gain 20
        "U9": ["1"],                # no connection on the DBV package
        "U8": ["36", "37", "40"],   # 3V3 out, 3V3_EN, VBUS
        "J1": ["TN", "RN"],         # normal contacts unused
        "J4": ["R2"],               # unused second ring contact
        "SW65": ["3", "4"],         # unused opposite throws
        "SW66": ["3"],              # centre detent: no transpose
    }
    for ref, pads in open_pads.items():
        for pad in pads:
            if net(ref, pad):
                problems.append(
                    f"{ref}.{pad} is '{net(ref, pad)}', expected open")

    return problems


def check_mux_pins() -> list[str]:
    """Each mux's common, enable and selects, and the six selector throws.

    The 4067's S0..S3 are pins 10/11/14/13 (not in pin order); the SP3T
    selector's common is pin 2 and its middle detent is pin 3.
    """
    problems = []
    for ref, out, enable in (("U6", "MUX_A_OUT", "MUX_EN_A"),
                             ("U7", "MUX_B_OUT", "MUX_EN_B"),
                             ("U12", "MUX_C_OUT", "GND")):
        for pad, expected in (("1", out), ("15", enable),
                              ("10", "MUX_S0"), ("11", "MUX_S1"),
                              ("14", "MUX_S2"), ("13", "MUX_S3")):
            if net(ref, pad) != expected:
                problems.append(
                    f"{ref}.{pad} is '{net(ref, pad)}', expected {expected}")
    for ref in sorted(silkscreen.SELECTOR_PARTS):
        if not net(ref, "2").startswith("SEL_"):
            problems.append(
                f"{ref}.2 (common) is '{net(ref, '2')}', not a SEL_ net")
        if net(ref, "1") != "GND" or net(ref, "4") != "+3V3":
            problems.append(
                f"{ref}: throws on '{net(ref, '1')}'/'{net(ref, '4')}', "
                "expected GND/+3V3")
        # The middle detent is pin 3; only VCA mode ties it low on purpose.
        if net(ref, "3") not in ("SEL_MID", "GND"):
            problems.append(
                f"{ref}.3 (middle) is '{net(ref, '3')}', expected SEL_MID")
    return problems


def check_polarity() -> list[str]:
    """The parts whose pad number fixes a direction: LEDs and matrix diodes."""
    problems = []
    # LEDs: pad 1 cathode (driver sink), pad 2 anode (+5V).
    for ref in [f"LED{i}" for i in [*range(1, 17), *range(27, 31)]]:
        if not net(ref, "1").startswith("LED_") or net(ref, "2") != "+5V":
            problems.append(
                f"{ref}: '{net(ref, '1')}'/'{net(ref, '2')}', "
                "expected cathode at the driver, anode at +5V")
    # Matrix diodes: pad 1 cathode at the switch, pad 2 anode at the column.
    for index in range(1, 58):
        ref = f"D{index}"
        if (not net(ref, "1").startswith("SW")
                or not net(ref, "2").startswith("COL")):
            problems.append(
                f"{ref}: '{net(ref, '1')}'/'{net(ref, '2')}', "
                "expected cathode at the switch, anode at the column")
    return problems


def check_tlc_pins() -> list[str]:
    """Both TLC59116s: 1 REXT, 25 RESET (tied high), 26 SCL, 27 SDA."""
    problems = []
    for ref in ("U1", "U2"):
        if not net(ref, "1").endswith("_REXT"):
            problems.append(f"{ref}.1 is '{net(ref, '1')}', not a REXT net")
        if net(ref, "25") != "+3V3":
            problems.append(
                f"{ref}.25 (RESET) is '{net(ref, '25')}', not +3V3")
        if net(ref, "26") != "I2C_SCL" or net(ref, "27") != "I2C_SDA":
            problems.append(
                f"{ref}: SCL/SDA on 26/27 are "
                f"'{net(ref, '26')}'/'{net(ref, '27')}'")
    return problems


def check_adc_filters() -> list[str]:
    """Each mux common has its settling cap on the ADC input."""
    problems = []
    for adc in ("MUX_A_OUT", "MUX_B_OUT", "MUX_C_OUT"):
        caps = [f"C{i}" for i in range(1, 35)
                if net(f"C{i}", "1") == adc and net(f"C{i}", "2") == "GND"]
        if not caps:
            problems.append(f"{adc} has no settling cap to GND")
    return problems


def check_jack() -> list[str]:
    """Each jack contact reaches the amplifier through its own series part.

    A mono output on a stereo jack is normally wired to tip and ring alike, but
    a mono (TS) plug's sleeve spans the ring contact, so a shared net shorts
    the amplifier output to ground: silence, and the LM386 driving a short.
    Each contact therefore has its own series resistor, and the two meet only
    at the coupling capacitor.
    """
    problems = []
    if net("J1", "S") != "GND":
        problems.append(f"J1.S (sleeve) is '{net('J1', 'S')}', not GND")
    contacts = {contact: net("J1", contact) for contact in ("T", "R")}
    if contacts["T"] == contacts["R"]:
        problems.append(
            f"J1.T and J1.R are both '{contacts['T']}': a mono (TS) plug "
            "shorts the ring contact to the sleeve, which would short the "
            "amplifier output to ground")
    amp = None
    for contact, name in contacts.items():
        others = [pin for pin in netlist.NETS.get(name, []) if pin[0] != "J1"]
        series = [(ref, pad) for ref, pad in others if ref.startswith("R")]
        if len(series) != 1:
            problems.append(
                f"J1.{contact} ('{name}') has {len(series)} series resistors, "
                "expected 1")
            continue
        ref, pad = series[0]
        far = netlist.PIN_NET.get(f"{ref}.{'1' if pad == '2' else '2'}", "")
        if amp is None:
            amp = far
        elif far != amp:
            problems.append(
                f"J1.{contact} reaches '{far}' but the other contact "
                f"reaches '{amp}'")
    if amp is not None:
        # The node the two resistors meet on has to be the far side of the
        # amplifier's coupling capacitor, not the amplifier pin itself.
        coupled = []
        for ref, pad in netlist.NETS.get(amp, []):
            if not ref.startswith("C"):
                continue
            far = netlist.PIN_NET.get(f"{ref}.{'1' if pad == '2' else '2'}", "")
            if ("U11", "5") in netlist.NETS.get(far, []):
                coupled.append(ref)
        if not coupled:
            problems.append(
                f"the jack's series resistors meet on '{amp}', which is not "
                "AC-coupled to the amplifier output (U11.5)")
    return problems


def check_power_switch() -> list[str]:
    """SW65 must be a 2-position ON-ON DPDT, not a 3-position part.

    The PCB wires GATE to throw 1 and RUN to throw 6. Those are opposite
    throws of a 2-position DPDT: one position powers the panel and releases
    RUN, the other removes power and grounds RUN. A 3-position ON-NONE-ON
    part (C&K 7201, NKK M2022) has an open centre that removes panel power
    while leaving RUN released, so the Pico keeps running and drives the
    unpowered I2C/SPI/ADC parts.
    """
    import csv

    with (HERE / "BOM.csv").open(newline="") as handle:
        for row in csv.DictReader(handle):
            if row["Refs"] != "SW65":
                continue
            description = row["Description"].lower()
            if "2-position" not in description or "on-on" not in description:
                return [
                    f"SW65 is '{row['Description']}', not a 2-position ON-ON DPDT"
                ]
            return []
    return ["SW65 is not listed in hw/BOM.csv"]


CHECKS = [
    ("power switch", check_power_switch),
    ("pin map", check_pin_map),
    ("mux channels", check_mux_channels),
    ("keybed", check_keybed),
    ("buttons", check_buttons),
    ("slider direction", check_pot_direction),
    ("lamps", check_lamps),
    ("I2C addresses", check_addresses),
    ("supplies", check_outputs),
    ("bender", check_joystick),
    ("pin functions", check_pin_functions),
    ("mux and selector pins", check_mux_pins),
    ("LED and diode polarity", check_polarity),
    ("TLC59116 pins", check_tlc_pins),
    ("ADC filters", check_adc_filters),
    ("jack", check_jack),
]


def main() -> int:
    failed = 0
    for name, check in CHECKS:
        problems = check()
        if problems:
            failed += len(problems)
            print(f"FAIL {name}")
            for problem in problems:
                print(f"     {problem}")
        else:
            print(f"ok   {name}")
    if failed:
        print(f"\n{failed} problem(s)")
        return 1
    print("\nevery component agrees with the firmware")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
