#!/usr/bin/env python3
"""Toggle the Plasma on-screen keyboard with a game controller button.

Nuvio (and other non-Qt/non-GTK apps) never ask for a virtual keyboard, so the
on-screen keyboard only shows up for apps that speak the Wayland text-input
protocol. This watches the raw evdev gamepad devices and flips kwin's
VirtualKeyboard on/off when the button (default: Y) is pressed.

Tunables (environment):
  NIXTV_VK_PAD_BUTTON  y (default), x, a, b, l1, r1, start, select, guide
  NIXTV_VK_PAD_DEVICE  device glob to watch (default: /dev/input/event*)
"""

import glob
import os
import select
import struct
import subprocess
import sys

EV_KEY = 1
EVENT_FMT = "llHHi"
EVENT_SIZE = struct.calcsize(EVENT_FMT)

# linux/input-event-codes.h (Xbox/evdev naming: BTN_SOUTH=A, BTN_EAST=B,
# BTN_NORTH=X, BTN_WEST=Y)
BUTTONS = {
    "a": 0x130,  # BTN_SOUTH
    "b": 0x131,  # BTN_EAST
    "x": 0x133,  # BTN_NORTH
    "y": 0x134,  # BTN_WEST
    "l1": 0x136,  # BTN_TL
    "r1": 0x137,  # BTN_TR
    "select": 0x13A,  # BTN_SELECT
    "start": 0x13B,  # BTN_START
    "guide": 0x13C,  # BTN_MODE
}

KWIN = [
    "gdbus",
    "call",
    "--session",
    "--dest",
    "org.kde.KWin",
    "--object-path",
    "/VirtualKeyboard",
]


def gdbus(*args):
    try:
        return subprocess.run(
            [*KWIN, *args], capture_output=True, text=True, timeout=5
        ).stdout
    except (OSError, subprocess.SubprocessError):
        return ""


def panel_visible():
    return "true" in gdbus(
        "--method",
        "org.freedesktop.DBus.Properties.Get",
        "org.kde.kwin.VirtualKeyboard",
        "visible",
    )


def show():
    # same call Plasma's "show on-screen keyboard" buttons make; works even
    # when no text field has focus (kwin then fakes key events for the app)
    gdbus("--method", "org.kde.kwin.VirtualKeyboard.forceActivate")


def hide():
    # kwin's VirtualKeyboard DBus interface has no hide(); clearing "active"
    # goes through InputMethod::setActive(false) which hides the panel.
    gdbus(
        "--method",
        "org.freedesktop.DBus.Properties.Set",
        "org.kde.kwin.VirtualKeyboard",
        "active",
        "<false>",
    )


def toggle():
    if panel_visible():
        hide()
    else:
        show()


def open_devices(fds, pattern):
    for path in sorted(glob.glob(pattern)):
        if any(p == path for p in fds.values()):
            continue
        try:
            fds[os.open(path, os.O_RDONLY | os.O_NONBLOCK)] = path
        except OSError:
            pass


def main():
    name = os.environ.get("NIXTV_VK_PAD_BUTTON", "y").lower()
    if name not in BUTTONS:
        print(
            f"pad-vk-toggle: unknown button {name!r} (known: {', '.join(sorted(BUTTONS))})",
            file=sys.stderr,
        )
        return 2
    code = BUTTONS[name]
    pattern = os.environ.get("NIXTV_VK_PAD_DEVICE", "/dev/input/event*")

    fds = {}
    open_devices(fds, pattern)
    print(
        f"pad-vk-toggle: watching {len(fds)} input device(s) for {name} ({code:#x})",
        flush=True,
    )

    while True:
        try:
            readable, _, _ = select.select(list(fds), [], [], 5.0)
        except InterruptedError:
            continue
        if not readable:
            # controllers plugged in later
            open_devices(fds, pattern)
            continue

        for fd in readable:
            try:
                data = os.read(fd, EVENT_SIZE * 64)
            except OSError:
                # device went away
                fds.pop(fd, None)
                try:
                    os.close(fd)
                except OSError:
                    pass
                continue
            if not data:
                fds.pop(fd, None)
                try:
                    os.close(fd)
                except OSError:
                    pass
                continue
            for i in range(0, len(data) - EVENT_SIZE + 1, EVENT_SIZE):
                _, _, etype, ecode, value = struct.unpack(
                    EVENT_FMT, data[i : i + EVENT_SIZE]
                )
                if etype == EV_KEY and ecode == code and value == 1:
                    toggle()


if __name__ == "__main__":
    sys.exit(main())
