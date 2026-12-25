# nixtv

A NixOS image for an old x86_64 laptop that turns it into a TV box:

| what | how |
| --- | --- |
| **Plasma Bigscreen** | Wayland session, SDDM autologin as `media`, never locks (also not on resume), no lid suspend, on-screen keyboard |
| **Flamingo theme** | colour scheme + wallpaper + terminal colours taken from `nixtv/bg.jpg` |
| **VLC** | plus mpv, ffmpeg, yt-dlp, full codec set, VA-API hardware decode |
| **Nuvio** | Nuvio Desktop 0.1.45-beta from [nuvio.tv](https://nuvio.tv) (`nixtv/pkgs/nuvio`) |
| **Firefox** | default browser, DuckDuckGo as search engine (policy) |
| **alacritty** | terminal, shows up in the Bigscreen launcher |
| **qw** | the coding harness from `../qw` in this repo (`nixtv/qw` is a symlink to it), with a desktop entry that runs it in alacritty |
| **pulsemixer** | CLI mixer, with a desktop entry that runs it in alacritty |
| **bluetooth** | bluez + bluedevil/KCM (Bigscreen → Settings → Bluetooth) |
| **ssh / avahi** | `ssh media@nixtv.local`, NetworkManager for Wi-Fi |
| **sources on device** | the whole repo tree is copied to `/etc/nixtv`, plus `update.sh` on PATH |

Hardware target: 8th gen Intel laptop (Coffee Lake / Kaby Lake-R).
It is tailored for that: `intel-media-driver` (iHD) VA-API decode, `LIBVA_DRIVER_NAME=iHD`,
Intel microcode + `linux-firmware` (i915 GuC/HuC, iwlwifi), `thermald`, and the
lid switch forced to "ignore" so closing the lid does not suspend the box.

## BROKEN: `qw` lives outside the flake (fix before the next rebuild)

The flake is here (`nixtv/flake.nix`) but the `qw` crate is still at `../qw`,
i.e. outside the flake directory. Nix copies a flake's directory into the store
and evaluates in pure mode, so anything outside that copy is unreachable:
`pkgs/qw` (which reads `../../../qw`) and `modules/apps.nix` (which reads
`../../qw/qw.toml`) fail with "access to absolute path ... is forbidden in pure
eval mode" / path-not-found, and nothing can be built until it is sorted out.

Fix before the next rebuild, one of:

1. move or copy the crate in: `mv ../qw ./qw` (paths already point at
   `../../../qw` from `pkgs/qw`, change those to `../../qw` and
   `modules/apps.nix` to `../qw/qw.toml`);
2. or put the flake back at the repo root (that layout built and booted fine):
   `mv flake.nix flake.lock .gitignore ..`, then `./nixtv/*` and `./qw` in
   `flake.nix`, `../../qw` again in `pkgs/qw`, `../../qw/qw.toml` stays as is;
3. or build with `nix build --impure .#nixtv-image` locally — works, but
   `update.sh` on the device can't do that, so not a real fix.

Everything else (modules, the other packages, the image build) is unaffected;
only `qw` resolution is.

## Build

The flake lives here: `nixtv/flake.nix` + `nixtv/flake.lock`.
See the `qw` warning above first - as it stands the build needs `--impure`
because the `qw` crate sits at `../qw`.

```sh
git add nixtv              # flakes only see files git knows about
nix build .#nixtv-image
```

That produces `result/nixtv.img.gz` (the raw image is ~15 GB, the .gz a few GB;
`nix build .#nixtv-image-raw` gives the uncompressed one).
Building needs `x86_64-linux` with KVM (`/dev/kvm`); the image is assembled in a VM,
so without KVM it works but is slow.

## Flash

The image is a hybrid GPT image: it boots on **both** BIOS and UEFI machines
(GRUB is installed into a `bios_grub` partition *and* as `/EFI/BOOT/BOOTX64.EFI`
on the ESP, so no NVRAM entry is needed). Writing it **wipes the whole disk**.

```sh
lsblk -o NAME,SIZE,MODEL        # find the target disk, e.g. /dev/sda  (NOT /dev/sda1)
gzip -dc result/nixtv.img.gz | sudo dd of=/dev/sda bs=8M conv=fsync status=progress
sync
```

(or `gunzip result/nixtv.img.gz` first and `dd if=result/nixtv.img ...`)

On first boot the root partition and its ext4 filesystem grow to fill the disk
(`boot.growPartition` + `autoResize`), so the image can be flashed to any disk
that is at least as big as the image. Both boot paths were tested in QEMU
(SeaBIOS and OVMF).

## First boot

* SDDM logs in as `media` automatically and starts Plasma Bigscreen.
* The launcher grid lists **Nuvio**, **VLC**, **Alacritty**, **qw**, **PulseMixer**
  (Bigscreen lists every installed `.desktop` entry).
* Login: user `media`, password `1234` — change it with `passwd`.
* SSH: `ssh media@nixtv.local` (avahi/mDNS) or by IP. `media` is in `wheel`.
* Wi-Fi: Bigscreen → Settings → Network, or over ssh:
  `nmcli device wifi connect "SSID" password "PASSWORD"`.

## Updating on the box

The flake tree the image was built from is copied to `/etc/nixtv` on first boot,
and `update.sh` is on PATH:

```sh
sudo update.sh              # rebuild from /etc/nixtv as-is (same nixpkgs pin)
sudo update.sh --upgrade    # nix flake update first (new nixpkgs) + rebuild
sudo update.sh --src /path/to/nixtv  # or another checkout / flake ref
```

`/etc/nixtv` is writable: edit it (e.g. bump Nuvio in
`nixtv/pkgs/nuvio/default.nix`) and run `sudo update.sh`. `/home` and the rest of
`/` are kept; only the NixOS system generation switches.

Common tweaks (edit, then rebuild):

| file | knob |
| --- | --- |
| `nixtv/modules/nuvio.nix` | `nixtv.nuvio.softwareRendering = true` if Nuvio's window is black / crashes on the old GPU |
| `nixtv/modules/bigscreen.nix` | `services.displayManager.autoLogin` (turn off to get an SDDM login screen), `defaultSession` (e.g. `"plasma"` for the normal desktop) |
| `nixtv/pkgs/nuvio/default.nix` | bump `version` + `hash` for a new Nuvio release (`nix-prefetch-url`) |
| `nixtv/modules/base.nix` | `time.timeZone`, `console.keyMap`, `services.xserver.xkb.layout` |

## Notes / troubleshooting

* `vainfo` (from `libva-utils`) should print an iHD/VA-API entry list on 8th gen
  Intel. VLC: *Tools → Preferences → Input/Codecs → Hardware-accelerated decoding
  = Automatic*; mpv reads `/etc/mpv/mpv.conf` (`hwdec=auto-safe`).
* Nuvio plays through libmpv and loads its native bits (`libmpv`, `webkit2gtk`,
  gstreamer) from the jars at runtime; the wrapper sets `LD_LIBRARY_PATH` etc.
  `nuvio` from a terminal shows the same logs as launching it from the launcher.
* Nuvio search from Bigscreen's search is **not** wired up: Nuvio Desktop
  0.1.45-beta ignores every command line argument except deep links
  (`nuvio://meta?type=...&id=...`, `nuvio://downloads`, `nuvio://party?code=`,
  `nuvio://addon?...`, `stremio:///detail/...`) and there is no search route.
  When upstream adds one, a KRunner/dbus runner would be the way in.
* On-screen keyboard (Plasma Keyboard): the whole chain is fiddly on
  KWin 6.8 + Qt 6.12 + NixOS and all of it lives in `modules/bigscreen.nix`:
  1. kwin's `InputMethod` setting points at
     `/usr/share/applications/org.kde.plasma.keyboard.desktop`, which does not
     exist on NixOS -> tmpfiles creates it.
  2. `QT_IM_MODULES=wayland` for every client: Qt >= 6.9 picks its input context
     from that list; `wayland` means "use the compositor's text-input
     protocol". Putting `qtvirtualkeyboard` there makes every Qt app load the
     unsupported client-side keyboard panel, which fights kwin's panel and
     flashes in and out of every text field.
  3. plasma-keyboard itself is started through a wrapper that unsets
     `QT_IM_MODULES` again - it needs Qt Virtual Keyboard's in-process input
     context (`QT_IM_MODULE=qtvirtualkeyboard`, which it sets for itself) or it
     logs "input method is not set" for every key it draws.
  4. kwin 6.8 only auto-shows the panel for text-input-v3 **v1** clients; Qt
     speaks v2, so kwin reports `active=true` but never shows the panel.
     `nixtv-vk-autoshow` (a user service) mirrors kwin's
     `org.kde.kwin.VirtualKeyboard.active` into `forceActivate()`. kwin itself
     still hides the panel when the text field loses focus.
  5. `pkgs/bigscreen` moves the Bigscreen search/tasks overlay from the
     layer-shell *overlay* layer to *top*, otherwise that focused fullscreen
     window sits on top of the keyboard and dims it.
  6. **Y on a game controller toggles the keyboard** (`nixtv-pad-vk-toggle`,
     `nixtv/pkgs/pad-vk-toggle`): it watches the evdev gamepads and calls
     kwin's `VirtualKeyboard.forceActivate` / clears `active` to hide again.
     `forceActivate` works with or without a text field, and when the focused
     app speaks no text-input protocol at all (Nuvio, anything on XWayland)
     kwin falls back to faking the key events, so the keyboard types into it
     anyway. Buttons: `NIXTV_VK_PAD_BUTTON` = `y` (default), `x`, `a`, `b`,
     `l1`, `r1`, `start`, `select`, `guide`. Because the toggle keeps the
     gamepad devices open, `/etc/xdg/plasma-bigscreen-inputhandlerrc` sets
     `AutoSuppressInput=false` so bigscreen's own controller->key translator
     keeps working alongside it.
* Bluetooth: `bluetoothctl` or Bigscreen → Settings → Bluetooth.
* On-screen keyboard on a controller-less box: `gdbus call --session \
  --dest org.kde.KWin --object-path /VirtualKeyboard --method \
  org.kde.kwin.VirtualKeyboard.forceActivate` shows it, and
  `gdbus call ... org.freedesktop.DBus.Properties.Set org.kde.kwin.VirtualKeyboard
  active '<false>'` hides it again (that is all the Y button does).
* `qw` gets a seeded `~/.config/qw/config.toml` (upstream default editor is
  `emacs -nw`, which is not installed, so it is set to `nano`). qw's own
  provider credentials live under `~/.local/share/qw`.
* Root password is not set; use `sudo -i` as `media`.
* Boot messages are verbose on purpose (handy on a TV); add `quiet` to
  `boot.kernelParams` if you prefer a silent boot.
