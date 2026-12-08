# pacopi SH-ONE BOM

Indicative 1-off USD prices, retrieved 2026-11-28; the switch, OLED and feet sources were checked 2026-12-01. Prices/stock change; check links. Micro-USB 5 V input is the Pico 2 module’s own port. Patch pots are PTA2043 20 mm slide pots; the six discrete inputs are three-position (five) or two-position (one) switches. All other passives are through-hole. SMD: two TLC59116, three muxes, one 1G04, one 2G17, one AO3401, the sync jack and its 0603 network. The PCB is placed and routed (`hw/gen_pcb.py`, `hw/route.py`); the case is not designed, so it is not costed here.

| # | Refs | Qty | Part | MPN | Vendor | Unit | Link | Notes |
| ---: | --- | ---: | --- | --- | --- | ---: | --- | --- |
| 1 | U8 | 1 | Raspberry Pi Pico 2 (SC1631) | SC1631 | DigiKey | $6.12 | [buy](https://www.digikey.com/en/products/detail/raspberry-pi/SC1631/24627136) | RP2350A, 4 MB flash, 2x20 headers |
| 2 | U1,U2 | 2 | TLC59116 16-ch I2C LED driver | TLC59116IPWR | DigiKey | $2.67 | [buy](https://www.digikey.com/en/products/detail/texas-instruments/TLC59116IPWR/1835675) | 0.65 mm TSSOP, drag-solder |
| 3 | U3 | 1 | 74HC138 3-to-8 decoder | SN74HC138N | DigiKey | $1.39 | [buy](https://www.digikey.com/en/products/detail/texas-instruments/SN74HC138N/277221) | keyboard row decoder |
| 4 | U4 | 1 | MCP4921 12-bit SPI DAC | MCP4921-E/P | DigiKey | $2.81 | [buy](https://www.digikey.com/en/products/detail/microchip-technology/MCP4921-E-P/716280) | audio output |
| 5 | U5 | 1 | MCP6002 dual op-amp | MCP6002-I/P | DigiKey | $0.48 | [buy](https://www.digikey.com/en/products/detail/microchip-technology/MCP6002-I-P/500875) | DAC filter + bias buffer |
| 6 | U6,U7,U12 | 3 | CD74HC4067 16:1 analog mux | CD74HC4067SM96 | DigiKey | $0.65 | [buy](https://www.digikey.com/en/products/detail/texas-instruments/CD74HC4067SM96/390310) | 24 patch pots + 6 selectors + 2 bender axes + master/BPM |
| 7 | RV1-RV3,RV5-RV8,RV10-RV16,RV18-RV21,RV23,RV25-RV27,RV29-RV32 | 26 | 10k linear 20 mm slide potentiometer | PTA2043-2015DPB103 | DigiKey | $1.71 | [buy](https://www.digikey.com/en/products/detail/bourns-inc/PTA2043-2015DPB103/3781179) | 20 mm travel, 35 mm body (24 patch + master + BPM; VCO range remains continuous) |
| 8 | SW1-SW55 | 55 | Cherry MX2A-L1NN linear switch | MX2A-L1NN | mechanicalkeyboards.com | $0.4 | [buy](https://mechanicalkeyboards.com/products/cherry-mx2a-red-45g-linear) | 32 keys + 16 steps + 6 transport + clear |
| 9 | SW66 | 1 | SP3T octave switch | OS103012MU1QP1 | DigiKey | $1.71 | [buy](https://www.digikey.com/en/products/result?keywords=OS103012MU1QP1) | -1/0/+1 octave |
| 9b | SW67,SW68,SW69,SW70,SW71,SW72 | 6 | SP3T slide selector, vertical | OS103012MU1QP1 | DigiKey | $1.71 | [buy](https://www.digikey.com/en/products/result?keywords=OS103012MU1QP1) | PWM mode, sub wave, VCA mode, env trig, LFO wave, porta mode; same part as octave, rotated 90° |
| 10 | LED1-LED16, LED27-LED30 | 20 | 3 mm yellow diffused LED | WP7113YD | DigiKey | $0.32 | [buy](https://www.digikey.com/en/products/result?keywords=WP7113YD) | 16 step + 4 status; milky diffused lens |
| 11 | D1-D57 | 57 | 1N4148 switching diode, THT | 1N4148 | DigiKey | $0.1 | [buy](https://www.digikey.com/en/products/detail/onsemi/1N4148/458603) | matrix anti-ghosting; hand-solderable |
| 12 | R3,R4 | 2 | 4.7k 1/4 W resistor | CFR-25JB-52-4K7 | DigiKey | $0.1 | [buy](https://www.digikey.com/en/products/detail/yageo/CFR-25JB-52-4K7/1846) | I2C pull-ups |
| 13 | R5,R6 | 2 | 3.3k 1/4 W resistor | CFR-25JB-52-3K3 | DigiKey | $0.1 | [buy](https://www.digikey.com/en/products/result?keywords=CFR-25JB-52-3K3) | TLC Rext, ~5.7 mA/LED |
| 14 | R7-R11,R14 | 6 | 10k 1/4 W resistor | CFR-25JB-52-10K | DigiKey | $0.1 | [buy](https://www.digikey.com/en/products/detail/yageo/CFR-25JB-52-10K/338) | audio filter/bias/amp |
| 14b | R1,R2,R12,R13,R18-R21 | 8 | 10k 1/4 W resistor | CFR-25JB-52-10K | DigiKey | $0.1 | [buy](https://www.digikey.com/en/products/detail/yageo/CFR-25JB-52-10K/338) | matrix column pull-ups |
| 14c | R33,R34 | 2 | 10k 1/4 W resistor | CFR-25JB-52-10K | DigiKey | $0.1 | [buy](https://www.digikey.com/en/products/detail/yageo/CFR-25JB-52-10K/338) | selector 1.65 V middle rail |
| 15 | R15 | 1 | 510 R 1/4 W resistor | CFR-25JB-52-510R | DigiKey | $0.10 | [buy](https://www.digikey.com/en/products/result?keywords=CFR-25JB-52-510R) | LM386 input divider: sets full scale inside the amplifier's 5 V swing |
| 15b | R35,R36 | 2 | 22 R 1/4 W resistor | CFR-25JB-52-22R | DigiKey | $0.10 | [buy](https://www.digikey.com/en/products/result?keywords=CFR-25JB-52-22R) | audio jack series resistors, one per contact |
| 16 | R16 | 1 | 10R 1/4 W resistor | CFR-25JB-52-10R | DigiKey | $0.10 | [buy](https://www.digikey.com/en/products/result?keywords=CFR-25JB-52-10R) | LM386 Zobel |
| 17 | R17,R37 | 2 | 100k 1/4 W resistor | CFR-25JB-52-100K | DigiKey | $0.10 | [buy](https://www.digikey.com/en/products/detail/yageo/CFR-25JB-52-100K/245) | P-FET gate pull-up; bender-push pull-up at mux C2 |
| 18 | C1,C25,C26 | 3 | 1 uF ceramic capacitor | K105K20X7RF5UH5 | DigiKey | $0.2 | [buy](https://www.digikey.com/en/products/result?keywords=K105K20X7RF5UH5) | DAC coupling + LDO input/output |
| 19 | C2,C3 | 2 | 1 nF ceramic capacitor | K102K15X7RF5UH5 | DigiKey | $0.1 | [buy](https://www.digikey.com/en/products/result?keywords=K102K15X7RF5UH5) | audio filters |
| 20 | C23,C24,C29 | 3 | 100 pF ceramic capacitor | K101K15X7RF5UH5 | DigiKey | $0.1 | [buy](https://www.digikey.com/en/products/result?keywords=K101K15X7RF5UH5) | one mux settling cap per ADC bank |
| 21 | C4,C5,C7-C10,C32 | 7 | 10 uF / 100 uF electrolytic | UVR1E100MDD / UVR1E101MED | DigiKey | $0.25 | [buy](https://www.digikey.com/en/products/result?keywords=UVR1E100MDD) | bias/bulk/LM386 bypass; **C6 is DNP** |
| 22 | C11-C22,C27,C28,C31,C33,C34 | 17 | 100 nF ceramic capacitor | K104K15X7RF5UH5 | DigiKey | $0.1 | [buy](https://www.digikey.com/en/products/result?keywords=K104K15X7RF5UH5) | IC decoupling |
| 23 | J1 | 1 | 3.5 mm stereo jack | SJ1-3525N | DigiKey | $1.29 | [buy](https://www.digikey.com/en/products/result?keywords=SJ1-3525N) | audio output |
| 25 | U8 socket | 2 | 1x20 2.54 mm female socket | PPPC201LFBN-RC | DigiKey | $1.72 | [buy](https://www.digikey.com/en/products/detail/sullins-connector-solutions/PPPC201LFBN-RC/810192) | two strips 17.78 mm apart under the Pico |
| 26 | U8 header | 2 | 1x20 2.54 mm male header | PREC020SAAN-RC | DigiKey | $0.45 | [buy](https://www.digikey.com/en/products/result?keywords=PREC020SAAN-RC) | solder to the Pico |
| 27 | J3 | 1 | PS2-style 2-axis thumb joystick, bare stick | COM-09032 | SparkFun | $2.50 | [buy](https://www.sparkfun.com/products/9032) | pitch + filter bend, push = bender LFO; soldered flat, stick through a 14 mm panel hole |
| 28 | C30 | 1 | 220 uF electrolytic capacitor | UVR1E221MPD | DigiKey | $0.30 | [buy](https://www.digikey.com/en/products/result?keywords=UVR1E221MPD) | LM386 output coupling |
| 29 | U9 | 1 | 74LVC1G04 inverter | SN74LVC1G04DBVR | DigiKey | $0.15 | [buy](https://www.digikey.com/en/products/detail/texas-instruments/SN74LVC1G04DBVR/385716) | mux bank B enable |
| 30 | U10 | 1 | MCP1700-3302 3.3 V LDO | MCP1700-3302E/TO | DigiKey | $0.50 | [buy](https://www.digikey.com/en/products/detail/microchip-technology/MCP1700-3302E-TO/652680) | 5 V to 3.3 V for peripherals |
| 31 | U11 | 1 | LM386N-1 headphone amp | LM386N-1/NOPB | DigiKey | $1.18 | [buy](https://www.digikey.com/en/products/detail/texas-instruments/LM386N-1-NOPB/6284) | 5 V mono headphone driver |
| 32 | Q1 | 1 | AO3401A P-MOSFET | AO3401A | DigiKey | $0.52 | [buy](https://www.digikey.com/en/products/detail/alpha-omega-semiconductor-inc/AO3401A/1855773) | power-switch pass element |
| 33 | SW65 | 1 | DPDT panel toggle, PC pins, 6.35 mm bushing, **2-position ON-ON** | MTS-202-A2 | TME | $1.25 | [buy](https://www.tme.eu/en/details/tsm202a2/toggle-switches/ninigi/) | PC terminals; gate + RUN. TME sells the equivalent NINIGI `TSM202A2`; Electrokit lists the exact `MTS-202-A2`. A 3-position ON-NONE-ON part leaves RUN released in the centre and must not be fitted. |
| 34 | - | 1 | 5 V 1 A USB supply + micro-USB cable | - | local | $8.0 | [buy](-) | power |
| 35 | DS1 | 1 | 0.96" 128x64 I2C OLED, 4-pin | D096-12864-I2C-VG-WH | HESTORE | $2.90 | [buy](https://www.hestore.eu/en/prod_10047953.html) | **Pinout A only: 1 VCC, 2 GND, 3 SCL, 4 SDA**; 27.3 × 27.8 × 3.7 mm; I²C 0x3C. US alternate: Addicore `AD304` with **Pinout A** selected. A GND-first module will not work. |
| 36 | DS1 socket | 1 | 1x4 2.54 mm female socket | PPPC041LFBN-RC | DigiKey | $0.35 | [buy](https://www.digikey.com/en/products/result?keywords=PPPC041LFBN-RC) | 4-pin I2C display header |
| 37 | H1-H7 | 7 | Self-adhesive bumper foot, Ø8.0 × 2.8 mm | 3M SJ-5076 | Amazon | $0.27 | [buy](https://www.amazon.de/dp/B08ZDTK9WF) | 56-pack, short cylindrical black feet; 8.0 mm fits inside the 10 mm silk ring on the back. US alternate: Amazon `B007Z70X76` or DigiKey `SJ-5076`. Do not substitute SJ-5003 (11.2 mm × 5 mm). |
| 38 | J4 | 1 | 3.5 mm stereo sync jack, SMD | PJ-320D | LCSC | $0.20 | [buy](https://www.lcsc.com/product-detail/C431535.html) | SHOU HAN. Tip = clock, ring = reset, sleeve = GND; R2 unused. 1 pulse per step. |
| 39 | U13 | 1 | dual Schmitt-trigger buffer | SN74LVC2G17DBVR | DigiKey | $0.24 | [buy](https://www.digikey.com/en/products/detail/texas-instruments/SN74LVC2G17DBVR/479735) | Texas Instruments. 5 V-tolerant inputs, 3.3 V outputs; clock on 1A/1Y, reset on 2A/2Y |
| 40 | R38,R39 | 2 | 1k 0603 resistor | RC0603FR-071KL | DigiKey | $0.02 | [buy](https://www.digikey.com/en/products/result?keywords=RC0603FR-071KL) | YAGEO; sync input series |
| 41 | R40,R41 | 2 | 100k 0603 resistor | RC0603FR-07100KL | DigiKey | $0.02 | [buy](https://www.digikey.com/en/products/result?keywords=RC0603FR-07100KL) | YAGEO; sync input pull-downs |
| 42 | C35,C36,C37 | 3 | 100 nF 0603 capacitor | CC0603KRX7R9BB104 | DigiKey | $0.02 | [buy](https://www.digikey.com/en/products/result?keywords=CC0603KRX7R9BB104) | YAGEO; sync filtering and buffer decoupling |

**Total: ~$150 in parts.** The PCB and case are not costed here; the case will add to this total.

For turnkey assembly, run `python3 hw/export_fab.py`; see
[`assembly/README.md`](assembly/README.md). That package excludes `SW1`–`SW55`
and the Pico 2, leaves `C6` DNP, places the Pico/OLED sockets, and ships the
OLED module, Pico headers and feet loose.

**C6 is deliberately not populated.** The MCP6002 bias buffer drives C6
directly, and Microchip recommends a series resistor for capacitive loads
above ~100 pF at unity gain (MCP6002 datasheet §4.3). C4 already filters the
buffered divider. If output bias filtering is needed, fit C6 only with a
series isolation resistor after bench verification.

## Vendor summary

| Vendor | What |
|---|---|
| DigiKey | ICs, 26 slide pots + 6 selectors, LEDs, diodes, passives, connectors, Pico 2 |
| mechanicalkeyboards.com | 55 Cherry MX2A switches |
| SparkFun | PS2-style thumb joystick (COM-09032) |
| HESTORE | VCC-first 0.96" OLED module (`D096-12864-I2C-VG-WH`) |
| TME | 2-position PC-mount power toggle (`TSM202A2`) |
| Amazon | 3M SJ-5076 8 mm adhesive feet (56-pack) |
| LCSC | `PJ-320D` sync jack |
| local | 5 V 1 A USB supply + micro-USB cable |

## Power budget

| Rail | Load | Worst | Typical |
|---|---|---:|---:|
| +5 V always on | Pico 2 at 200 MHz + USB | 100 mA | 70 mA |
| +5 V switched | 20 LEDs at 5.7 mA | 115 mA | 40 mA |
| +5 V switched | LM386 | 100 mA | 8 mA |
| +3V3 LDO | TLCs, DAC, op-amp, muxes, 26 pots, 6 selectors, OLED | 65 mA | 55 mA |
| **Input** | | **~400 mA / 2.0 W** | **~175 mA / 0.9 W** |

The panel's 3V3 rail is the one on a regulator: a **MCP1700-3302E/TO** (U10) fed
from `+5V` (about 4.7 V, the Pico's VSYS after its input diode). Its worst case
of ~65 mA against 250 mA rated leaves 3.8x headroom, and (4.7 − 3.3) V × 65 mA =
91 mW in a TO-92 (≈160 °C/W) is a 15 °C rise, so no heatsink and **no second
regulator are needed**. `+5V` itself is the Pico 2's micro-USB input through the
power switch, so it is limited only by the 1 A supply: ~400 mA worst case
leaves 2.5x. The one thing to watch is that the 20 LEDs (115 mA) and the LM386
(100 mA peak) both hang off `+5V` while the logic sits behind the LDO, so a
brown-out shows up as dim LEDs before anything on 3V3 misbehaves.
