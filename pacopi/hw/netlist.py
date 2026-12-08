"""The board netlist: every net, and the pads on it.

This is the connectivity half of the board definition; `hw/gen_pcb.py` stamps
it onto footprints and `hw/gen_sch.py` reads it back off the board. Bare
switch throws, unused mux channels and unused Pico pins carry no net instead
of a one-pad one.

Names are the firmware's: `MUX_S0..S3`, `COL0..COL7`, `ROW0..ROW7`,
`POT_<function>`, `LED_STEP<n>`, `LED_STAT<n>`, `+3V3`, `+5V`, `GND`.  Every
name is a net label in the schematic, so a route has the same name on both.

    from netlist import NETS

    NETS["GND"]        # -> [("C2", "2"), ("C3", "2"), ...]
"""

from __future__ import annotations

# net -> "REF.PAD REF.PAD ..." (sorted by reference, then pad number).
NETS_RAW: dict[str, str] = {
    "+3V3": (
        "C9.1 C10.1 C11.1 C12.1 C13.1 C14.1 C15.1 C16.1 C17.1 C18.1 C19.1 C20.1 C21.1 C22.1 "
        "C26.1 C27.1 C28.1 C34.1 C35.1 J3.1 J3.4 R1.2 R2.2 R3.2 R4.2 R10.1 R12.2 R13.2 R18.2 R19.2 R20.2 "
        "R21.2 R33.1 R37.2 RV1.3 RV2.3 RV3.3 RV5.3 RV6.3 RV7.3 RV8.3 RV10.3 RV11.3 RV12.3 "
        "RV13.3 RV14.3 RV15.3 RV16.3 RV18.3 RV19.3 RV20.3 RV21.3 RV23.3 "
        "RV25.3 RV26.3 RV27.3 RV29.3 RV30.3 RV31.3 RV32.3 U1.25 U1.28 U2.2 U2.25 U2.28 "
        "U3.6 U3.16 U4.1 U4.6 U5.8 U6.24 U7.24 U8.35 U9.5 U10.3 U12.24 U13.5 DS1.1 SW67.4 SW68.4 SW69.4 SW70.4 SW71.4 SW72.4 "
    ),
    "+5V": (
        "C7.1 C8.1 C25.1 C31.1 LED1.2 LED2.2 LED3.2 LED4.2 LED5.2 LED6.2 LED7.2 LED8.2 LED9.2 "
        "LED10.2 LED11.2 LED12.2 LED13.2 LED14.2 LED15.2 LED16.2 "
        "LED27.2 LED28.2 LED29.2 LED30.2 Q1.3 U10.2 U11.6 "
    ),
    "AUDIO_AC": "C5.2 R14.1",
    "AUDIO_F1": "C2.1 R8.2 R9.1",
    "AUDIO_F2": "C3.1 R9.2 U5.3",
    "AUDIO_HP": "C30.2 R35.1 R36.1",
    "AUDIO_HPR": "J1.R R36.2",
    "AUDIO_HPT": "J1.T R35.2",
    "AUDIO_IN": "C1.2 R7.1 R8.1",
    "AUDIO_OUT": "C5.1 U5.1 U5.2",
    "BEND_LFO": "J3.7 U12.7 R37.1",
    "BIAS": "C6.1 R7.2 U5.6 U5.7",
    "BIAS_DIV": "C4.1 R10.2 R11.1 U5.5",
    "BPM_VOL": "RV32.2 U12.8",
    "COL0": "D1.2 D9.2 D17.2 D25.2 D33.2 D41.2 D49.2 D57.2 R1.1 U8.5",
    "COL1": "D2.2 D10.2 D18.2 D26.2 D34.2 D42.2 D50.2 R2.1 U8.6",
    "COL2": "D3.2 D11.2 D19.2 D27.2 D35.2 D43.2 D51.2 R12.1 U8.7",
    "COL3": "D4.2 D12.2 D20.2 D28.2 D36.2 D44.2 D52.2 R13.1 U8.9",
    "COL4": "D5.2 D13.2 D21.2 D29.2 D37.2 D45.2 D53.2 R18.1 U8.10",
    "COL5": "D6.2 D14.2 D22.2 D30.2 D38.2 D46.2 D54.2 R19.1 U8.11",
    "COL6": "D7.2 D15.2 D23.2 D31.2 D39.2 D47.2 D55.2 R20.1 U8.12",
    "COL7": "D8.2 D16.2 D24.2 D32.2 D40.2 D48.2 D56.2 R21.1 U8.14",
    "DAC_CS": "U4.2 U8.26",
    "DAC_OUT": "C1.1 U4.8",
    "GATE": "Q1.1 R17.2 SW65.1",
    "GND": (
        "C2.2 C3.2 C4.2 C6.2 C7.2 C8.2 C9.2 C10.2 C11.2 C12.2 C13.2 C14.2 C15.2 C16.2 C17.2 "
        "C18.2 C19.2 C20.2 C21.2 C22.2 C23.2 C24.2 C25.2 C26.2 C27.2 C28.2 C29.2 C31.2 C32.2 C33.2 "
        "C34.2 C35.2 C36.2 C37.2 J1.S J3.3 J3.6 J3.8 J4.S R5.2 R6.2 R11.2 R15.2 R34.2 R40.2 R41.2 "
        "RV1.1 RV2.1 RV3.1 RV5.1 RV6.1 RV7.1 RV8.1 "
        "RV10.1 RV11.1 RV12.1 RV13.1 RV14.1 RV15.1 RV16.1 RV18.1 RV19.1 RV20.1 "
        "RV21.1 RV23.1 RV25.1 RV26.1 RV27.1 RV29.1 RV30.1 RV31.1 RV32.1 "
        "SW65.2 SW65.6 SW67.1 SW68.1 SW69.1 SW69.3 SW70.1 SW71.1 SW72.1 U1.2 U1.3 U1.4 U1.5 U1.10 U1.19 U1.24 U2.3 U2.4 U2.5 U2.10 U2.19 U2.24 "
        "U3.4 U3.5 U3.8 U4.5 U4.7 U5.4 U6.12 U7.12 U8.3 U8.8 U8.13 U8.18 U8.23 U8.28 U8.33 "
        "U8.38 U9.3 U10.1 U11.2 U11.4 U12.12 U12.15 U13.2 DS1.2 "
    ),
    "I2C_SCL": "R4.1 U1.26 U2.26 U8.22 DS1.3",
    "I2C_SDA": "R3.1 U1.27 U2.27 U8.21 DS1.4",
    "LED_STAT10": "LED27.1 U2.17",
    "LED_STAT11": "LED28.1 U2.18",
    "LED_STAT12": "LED29.1 U2.20",
    "LED_STAT13": "LED30.1 U2.21",
    "LED_STEP0": "LED1.1 U1.6",
    "LED_STEP1": "LED2.1 U1.7",
    "LED_STEP10": "LED11.1 U1.17",
    "LED_STEP11": "LED12.1 U1.18",
    "LED_STEP12": "LED13.1 U1.20",
    "LED_STEP13": "LED14.1 U1.21",
    "LED_STEP14": "LED15.1 U1.22",
    "LED_STEP15": "LED16.1 U1.23",
    "LED_STEP2": "LED3.1 U1.8",
    "LED_STEP3": "LED4.1 U1.9",
    "LED_STEP4": "LED5.1 U1.11",
    "LED_STEP5": "LED6.1 U1.12",
    "LED_STEP6": "LED7.1 U1.13",
    "LED_STEP7": "LED8.1 U1.14",
    "LED_STEP8": "LED9.1 U1.15",
    "LED_STEP9": "LED10.1 U1.16",
    "LM_BYP": "C32.1 U11.7",
    "LM_IN": "R14.2 R15.1 U11.3",
    "LM_OUT": "C30.1 R16.1 U11.5",
    "MASTER_VOL": "RV31.2 U12.9",
    "MUX_A_OUT": "C23.1 U6.1 U8.31",
    "MUX_B_OUT": "C24.1 U7.1 U8.32",
    "MUX_C_OUT": "C29.1 U8.34 U12.1",
    "MUX_EN_A": "U6.15 U8.20 U9.2",
    "MUX_EN_B": "U7.15 U9.4",
    "MUX_S0": "U6.10 U7.10 U8.15 U12.10",
    "MUX_S1": "U6.11 U7.11 U8.16 U12.11",
    "MUX_S2": "U6.14 U7.14 U8.17 U12.14",
    "MUX_S3": "U6.13 U7.13 U8.19 U12.13",
    "SEL_MID": "R33.2 R34.1 SW67.3 SW68.3 SW70.3 SW71.3 SW72.3",
    "SYNC_CLOCK": "U13.6 U8.27",
    "SYNC_CLOCK_IN": "C36.1 R38.2 R40.1 U13.1",
    "SYNC_CLOCK_RAW": "J4.T R38.1",
    "SYNC_RESET": "U13.4 U8.29",
    "SYNC_RESET_IN": "C37.1 R39.2 R41.1 U13.3",
    "SYNC_RESET_RAW": "J4.R1 R39.1",
    "POT_ATTACK": "RV18.2 U7.8",
    "POT_BENDX": "J3.5 U7.17",
    "POT_BENDY": "J3.2 U7.16",
    "POT_BEND_VCF": "RV30.2 U7.18",
    "POT_BEND_VCO": "RV29.2 U7.19",
    "POT_CUTOFF": "RV11.2 U6.21",
    "POT_DECAY": "RV19.2 U7.7",
    "POT_ENV_DEPTH": "RV13.2 U6.19",
    "SEL_ENV_TRIG": "SW70.2 U7.4",
    "POT_HPF": "RV16.2 U6.16",
    "POT_KEY_FOLLOW": "RV15.2 U6.17",
    "POT_LFO_PITCH": "RV25.2 U7.23",
    "POT_LFO_RATE": "RV23.2 U7.3",
    "SEL_LFO_WAVE": "SW71.2 U7.2",
    "POT_MOD_DEPTH": "RV14.2 U6.18",
    "POT_NOISE_LEVEL": "RV10.2 U6.22",
    "POT_PORTAMENTO": "RV27.2 U7.21",
    "SEL_PORTA_MODE": "SW72.2 U7.20",
    "POT_PULSE_LEVEL": "RV6.2 U6.4",
    "POT_PULSE_WIDTH": "RV3.2 U6.7",
    "POT_PWM_DEPTH": "RV5.2 U6.5",
    "SEL_PWM_MODE": "SW67.2 U6.6",
    "POT_RELEASE": "RV21.2 U7.5",
    "POT_RESONANCE": "RV12.2 U6.20",
    "POT_SAW_LEVEL": "RV7.2 U6.3",
    "POT_SUB_LEVEL": "RV8.2 U6.2",
    "SEL_SUB_WAVE": "SW68.2 U6.23",
    "POT_SUSTAIN": "RV20.2 U7.6",
    "SEL_VCA_MODE": "SW69.2 U7.9",
    "POT_VCO_RANGE": "RV1.2 U6.9",
    "POT_VCO_TUNE": "RV2.2 U6.8",
    "POT_VOLUME": "RV26.2 U7.22",
    "ROW0": "SW1.1 SW2.1 SW3.1 SW4.1 SW5.1 SW6.1 SW7.1 SW8.1 U3.15",
    "ROW1": "SW9.1 SW10.1 SW11.1 SW12.1 SW13.1 SW14.1 SW15.1 SW16.1 U3.14",
    "ROW2": "SW17.1 SW18.1 SW19.1 SW20.1 SW21.1 SW22.1 SW23.1 SW24.1 U3.13",
    "ROW3": "SW25.1 SW26.1 SW27.1 SW28.1 SW29.1 SW30.1 SW31.1 SW32.1 U3.12",
    "ROW4": "SW33.1 SW34.1 SW35.1 SW36.1 SW37.1 SW38.1 SW39.1 SW40.1 U3.11",
    "ROW5": "SW41.1 SW42.1 SW43.1 SW44.1 SW45.1 SW46.1 SW47.1 SW48.1 U3.10",
    "ROW6": "SW49.1 SW50.1 SW51.1 SW52.1 SW53.1 SW54.1 SW66.2 U3.9",
    "ROW7": "SW55.1 U3.7",
    "ROW_SEL_A": "U3.1 U8.1",
    "ROW_SEL_B": "U3.2 U8.2",
    "ROW_SEL_C": "U3.3 U8.4",
    "RUN": "SW65.5 U8.30",
    "SPI_MOSI": "U4.4 U8.25",
    "SPI_SCK": "U4.3 U8.24",
    "STAT_REXT": "R6.1 U2.1",
    "STEP_REXT": "R5.1 U1.1",
    "SW0": "D1.1 SW1.2",
    "SW1": "D2.1 SW2.2",
    "SW10": "D11.1 SW11.2",
    "SW11": "D12.1 SW12.2",
    "SW12": "D13.1 SW13.2",
    "SW13": "D14.1 SW14.2",
    "SW14": "D15.1 SW15.2",
    "SW15": "D16.1 SW16.2",
    "SW16": "D17.1 SW17.2",
    "SW17": "D18.1 SW18.2",
    "SW18": "D19.1 SW19.2",
    "SW19": "D20.1 SW20.2",
    "SW2": "D3.1 SW3.2",
    "SW20": "D21.1 SW21.2",
    "SW21": "D22.1 SW22.2",
    "SW22": "D23.1 SW23.2",
    "SW23": "D24.1 SW24.2",
    "SW24": "D25.1 SW25.2",
    "SW25": "D26.1 SW26.2",
    "SW26": "D27.1 SW27.2",
    "SW27": "D28.1 SW28.2",
    "SW28": "D29.1 SW29.2",
    "SW29": "D30.1 SW30.2",
    "SW3": "D4.1 SW4.2",
    "SW30": "D31.1 SW31.2",
    "SW31": "D32.1 SW32.2",
    "SW32": "D33.1 SW33.2",
    "SW33": "D34.1 SW34.2",
    "SW34": "D35.1 SW35.2",
    "SW35": "D36.1 SW36.2",
    "SW36": "D37.1 SW37.2",
    "SW37": "D38.1 SW38.2",
    "SW38": "D39.1 SW39.2",
    "SW39": "D40.1 SW40.2",
    "SW4": "D5.1 SW5.2",
    "SW40": "D41.1 SW41.2",
    "SW41": "D42.1 SW42.2",
    "SW42": "D43.1 SW43.2",
    "SW43": "D44.1 SW44.2",
    "SW44": "D45.1 SW45.2",
    "SW45": "D46.1 SW46.2",
    "SW46": "D47.1 SW47.2",
    "SW47": "D48.1 SW48.2",
    "SW48": "D49.1 SW49.2",
    "SW49": "D50.1 SW50.2",
    "SW5": "D6.1 SW6.2",
    "SW50": "D51.1 SW51.2",
    "SW51": "D52.1 SW52.2",
    "SW52": "D53.1 SW53.2",
    "SW53": "D54.1 SW54.2",
    "SW54": "D55.1 SW66.4",
    "SW55": "D56.1 SW66.1",
    "SW56": "D57.1 SW55.2",
    "SW6": "D7.1 SW7.2",
    "SW7": "D8.1 SW8.2",
    "SW8": "D9.1 SW9.2",
    "SW9": "D10.1 SW10.2",
    "VSYS": "Q1.2 R17.1 U8.39",
    "ZOBEL": "C33.1 R16.2",
}



def pins(net: str) -> list[tuple[str, str]]:
    """The `(reference, pad)` pairs on `net`."""
    ref_pad = []
    for pin in NETS_RAW[net].split():
        ref, _, pad = pin.rpartition(".")
        ref_pad.append((ref, pad))
    return ref_pad


# ref.pad -> net, the inverse: what `hw/gen_pcb.py` needs to stamp a pad.
PIN_NET: dict[str, str] = {
    pin: net for net, raw in NETS_RAW.items() for pin in raw.split()
}

# The nets a pad carries, so `gen_pcb.py` can check it placed every one.
NETS: dict[str, list[tuple[str, str]]] = {
    net: pins(net) for net in NETS_RAW
}
