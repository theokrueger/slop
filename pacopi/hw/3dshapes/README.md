# Panel 3D bodies

Local STEP bodies use KiCad's model frame: X/Y follow the footprint's pad-1
axes with **Y pointing up**, and Z points away from the PCB. Footprint Y grows
downward, so geometry authored in footprint coordinates would be mirrored.
Keep model offsets at zero unless a footprint says otherwise.

- `cherry_mx_1u.step`: MX body for SW1–SW55.
- `keycap_1_5u_white.step`, `keycap_1u_black.step`, `keycap_1u_grey.step`:
  white, black and transport/step caps, centred on the MX stem.
- `bourns_pta2043.step`: 20 mm slide-pot body.
- `ck_os103012.step`: octave/mode selector body.
- `toggle_dpdt.step`: power-switch body.
- `adafruit_512_joystick.step`: bare thumbstick, without the Adafruit breakout.
- `ssd1306_096_i2c_4p.step`: 0.96-inch VCC-first OLED module
  (**1 VCC, 2 GND, 3 SCL, 4 SDA**).

Generate the three keycaps and toggle body with:

```sh
python3 hw/3dshapes/make_bodies.py
```

The generator writes planar-faced STEP solids directly and includes their
colours. Add material colours to the CAD-exported bodies with:

```sh
python3 hw/3dshapes/tint.py
```

Tinting adds STEP presentation entities without changing geometry. KiCad
library models retain their supplied materials.
