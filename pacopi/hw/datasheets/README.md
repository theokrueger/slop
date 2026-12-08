# pacopi datasheets

Manufacturer datasheets for every non-passive part on `hw/kicad/pacopi.kicad_pcb`
(plus the PTA2043 potentiometers). Resistors and capacitors are not archived here —
they are generic YAGEO CFR-25 and radial-ceramic/electrolytic series parts
(see `hw/BOM.csv`). Fetched 2026-11-28/29 from vendor sites; the SW65, J3 and
OLED selections were checked 2026-12-01. Re-check revision letters before
ordering or layout changes.

| File | MPN | Refs | Source |
| --- | --- | --- | --- |
| `SC1631_RaspberryPi_Pico2.pdf` | SC1631 (Raspberry Pi Pico 2, RP2350A) | U8 | https://datasheets.raspberrypi.com/pico/pico-2-datasheet.pdf |
| `TLC59116IPWR_TI_LED-driver.pdf` | TLC59116IPWR (SLDS157E) | U1, U2 | https://www.ti.com/lit/ds/symlink/tlc59116.pdf |
| `SN74HC138N_TI_3-to-8-decoder.pdf` | SN74HC138N (SCLS107G) | U3 | https://www.ti.com/lit/ds/symlink/sn74hc138.pdf |
| `MCP4921-E-P_Microchip_DAC.pdf` | MCP4921-E/P (DS21897) | U4 | https://ww1.microchip.com/downloads/en/DeviceDoc/21897b.pdf |
| `MCP6002-I-P_Microchip_opamp.pdf` | MCP6002-I/P (DS20001733L) | U5 | https://ww1.microchip.com/downloads/en/devicedoc/mcp6001-1r-1u-2-4-1-mhz-low-power-op-amp-ds20001733l.pdf |
| `CD74HC4067SM96_TI_analog-mux.pdf` | CD74HC4067SM96 (SCHS209D) | U6, U7, U12 | https://www.ti.com/lit/ds/symlink/cd74hc4067.pdf |
| `SJ1-3525N_series_SameSky_35mm-stereo-jack.pdf` | SJ1-3525N (SJ1-352XN series) | J1 | https://www.sameskydevices.com/product/resource/sj1-352xn.pdf |
| `Sullins_PPPC-series_.100-female-header.pdf` | PPPC041LFBN-RC, PPPC201LFBN-RC | U8 socket (2x), DS1 socket | https://sullinscorp.com/catalogs/101_PAGE114-115_.100_FEMALE_HDR.pdf |
| `Sullins_PREC-series_.100-male-header.pdf` | PREC020SAAN-RC | U8 header (2x) | https://www.sullinscorp.com/catalogs/77_PAGE108-109_.100_MALE_HDR.pdf |
| `PTA2043-2015DPB103_Bourns_slide-pot.pdf` | PTA2043-2015DPB103 (PTA series) | RV1-RV32 | https://www.bourns.com/docs/Product-Datasheets/PTA.pdf |
| `MX2A-L1NN_Cherry_MX2A-RED.pdf` | MX2A-L1NN | SW1-SW55 | https://cdn.sparkfun.com/assets/a/9/b/6/2/MX2A_RED-Datasheet-EN_US.pdf |
| `7201MD9ABE_CK_7000-series-DPDT.pdf` | 7201MD9ABE (7000 series; 6-pin terminal reference only) | SW65 | https://media.digikey.com/pdf/Data%20Sheets/C%26K/7000_Series_Mini_Toggle_Rev_Oct_2003.pdf |
| `OS103012MU1QP1_CK_OS-series-SP3T.pdf` | OS103012MU1QP1 (OS series) | SW66 | https://www.farnell.com/datasheets/1839844.pdf |
| `5KJXV05_ALPS_thumb-joystick.pdf` | ALPS 5KJXV05 (SparkFun COM-09032 bare stick) | J3 | https://community.sparkfun.com/t/datasheet-pinout-for-joystick-com-09032/68091 |
| `Adafruit-512_analog-thumb-joystick.pdf` | Adafruit 512 kit (alternative source, no mechanical drawing) | J3 | https://media.digikey.com/pdf/Data%20Sheets/Adafruit%20PDFs/512_Web.pdf |
| `SN74LVC1G04DBVR_TI_inverter.pdf` | SN74LVC1G04DBVR (SCES214AF) | U9 | https://www.ti.com/lit/ds/symlink/sn74lvc1g04.pdf |
| `MCP1700-3302E-TO_Microchip_LDO.pdf` | MCP1700-3302E/TO (DS20001826E) | U10 | https://ww1.microchip.com/downloads/en/DeviceDoc/MCP1700-Low-Quiescent-Current-LDO-20001826E.pdf |
| `LM386N-1-NOPB_TI_audio-amp.pdf` | LM386N-1/NOPB (SNAS545D) | U11 | https://www.ti.com/lit/ds/symlink/lm386.pdf |
| `AO3401A_AOS_P-mosfet.pdf` | AO3401A | Q1 | https://www.aosmd.com/pdfs/datasheet/AO3401A.pdf |
| `SSD1306_Solomon-Systech.pdf` | SSD1306 controller (Rev 1.1) | DS1 | https://cdn-shop.adafruit.com/datasheets/SSD1306.pdf |

Not archived: `1N4148` (D1-D57) and `WP7113YD` (LED1-LED16, LED27-LED30) —
passives, per the same rule that excludes R and C.

SW65 must be a **2-position ON-ON DPDT with PC terminals**: the BOM specifies
`MTS-202-A2`; TME's NINIGI `TSM202A2` and Electrokit's `MTS-202-A2` are the
orderable equivalents. The archived C&K 7201 sheet is a 3-position ON-NONE-ON
and is kept only for the six-pin terminal layout; its centre leaves both poles
open, so it must not be fitted in the power position.

The sync jack `J4` is a **PJ-320D** 3.5 mm SMD jack (SHOU HAN, LCSC
`C431535`); `U13` is the **SN74LVC2G17DBVR** dual Schmitt buffer (TI). Tip is
clock, ring is reset, sleeve is ground; the second ring contact is open.

The SSD1306 module `DS1` is a top-right 0.96" 128x64 I2C module on the 3V3
I2C0 bus with U1/U2 (the TLC59116 drivers, 0x60/0x61; the OLED sits at 0x3C).
It has a 4-pin header: **1 VCC, 2 GND, 3 SCL, 4 SDA**. The BOM's
`D096-12864-I2C-VG-WH` (HESTORE) is VCC-first and 27.3 × 27.8 × 3.7 mm; the
Addicore `AD304` with **Pinout A** is a US alternate. A GND-first module will
not work.

The J3 thumbstick's pad numbers are the project's, not the drawing's: the ALPS
sheet numbers each 10 k potentiometer 1/2/3 and the push switch SW, while
`pacopi:Joystick_PS2_Thumb` numbers 1-3 = V pot (1 V+, 2 wiper, 3 V−), 4-6 =
H pot, 7-8 = switch, and puts the four frame tabs in 1.4 mm non-plated holes.
The pot-to-axis assignment and the polarity of `POT_BENDX`/`POT_BENDY` follow
from the part's own orientation and can only be confirmed on a built stick; if
an axis comes out transposed, U7 pads 16/17 are the two mux inputs to swap.
