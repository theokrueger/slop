# plasma-bigscreen, with the look-and-feel defaults patched so the session comes
# up with the Flamingo theme + bg.jpg instead of stock BreezeDark + "Next".
# (The installed package is only ~8 MB, so it is copied for real - KPackage and
# the QML loader refuse symlinks pointing outside the package dir. Nothing gets
# rebuilt, only `contents/defaults` is replaced; it cannot be shipped as a
# separate package because NixOS profiles reject two packages owning the same
# path.)
{
  pkgs,
  plasma-bigscreen,
  nixtv-theme,
}:
let
  defaults = pkgs.writeText "org.kde.plasma.bigscreen-defaults" ''
    # Patched by nixtv: Flamingo colour scheme + wallpaper.
    [kdeglobals][KDE]
    widgetStyle=Breeze

    [kdeglobals][General]
    ColorScheme=NixtvFlamingo
    AccentColor=182,52,106

    [kdeglobals][Icons]
    Theme=breeze

    [plasmarc][Theme]
    name=default

    [Wallpaper]
    Image=${nixtv-theme}/share/backgrounds/nixtv/bg.jpg

    [kcminputrc][Mouse]
    cursorTheme=breeze_cursors

    [kwinrc][org.kde.kdecoration2]
    library=org.kde.breeze
    theme=Breeze

    [KSplash]
    Theme=org.kde.plasma.bigscreen
  '';

  # The stock layout script points the desktop at a slideshow of
  # /usr/share/wallpapers (which does not exist on NixOS): use bg.jpg instead.
  layout = pkgs.writeText "org.kde.plasma.bigscreen-layout.js" ''
    /*
        SPDX-FileCopyrightText: 2020 Marco Martin <mart@kde.org>
        SPDX-FileCopyrightText: 2025 Seshan Ravikumar <seshan@sineware.ca>
        SPDX-License-Identifier: LGPL-2.1-or-later

        Patched by nixtv: single Flamingo wallpaper instead of the slideshow.
    */
    var desktopsArray = desktopsForActivity(currentActivity());
    for (var j = 0; j < desktopsArray.length; j++) {
        var desk = desktopsArray[j];
        desk.wallpaperPlugin = "org.kde.image";

        desk.currentConfigGroup = new Array("Wallpaper", "org.kde.image", "General");
        desk.writeConfig("Image", "${nixtv-theme}/share/backgrounds/nixtv/bg.jpg");
        desk.writeConfig("FillMode", 2);

        if (j == 0) {
            // Add meta to home default shortcut
            desk.currentConfigGroup = new Array("Shortcuts");
            desk.writeConfig("global", "Meta+F1")
        }
    }
  '';
in
pkgs.stdenv.mkDerivation {
  pname = "plasma-bigscreen-nixtv";
  version = plasma-bigscreen.version;

  dontUnpack = true;

  buildCommand = ''
    mkdir -p $out
    cp -r ${plasma-bigscreen}/. $out/
    chmod -R u+w $out

    defaults=$out/share/plasma/look-and-feel/org.kde.plasma.bigscreen/contents/defaults
    rm -f "$defaults"
    install -Dm644 ${defaults} "$defaults"

    install -Dm644 ${layout} \
      $out/share/plasma/look-and-feel/org.kde.plasma.bigscreen/contents/layouts/org.kde.plasma.bigscreen-layout.js

    # The search/tasks overlay is a layer-shell window on the "overlay" layer,
    # which is the same layer kwin puts the on-screen keyboard panel in - being
    # the focused window it ends up on top, dimming and swallowing the keyboard.
    # One layer lower (top = above normal windows) keeps the overlay fullscreen
    # but lets the keyboard sit on top of it.
    sed -i 's/LayerShell.Window.layer: LayerShell.Window.LayerOverlay/LayerShell.Window.layer: LayerShell.Window.LayerTop/' \
      $out/share/plasma/plasmoids/org.kde.bigscreen.homescreen/contents/ui/homeoverlay/HomeOverlayWindow.qml
  '';

  passthru.providedSessions = [ "plasma-bigscreen-wayland" ];

  meta = plasma-bigscreen.meta or { };
}
