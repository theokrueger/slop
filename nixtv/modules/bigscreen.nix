# Plasma Bigscreen as the only session, autologin, no screen lock,
# Flamingo look-and-feel.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  plasmaKeyboard = pkgs.writeShellScript "plasma-keyboard-im" ''
    # see "part 3" below: keep the VK's own Qt input context
    unset QT_IM_MODULES
    export QT_IM_MODULE=qtvirtualkeyboard
    exec ${pkgs.kdePackages.plasma-keyboard}/bin/plasma-keyboard "$@"
  '';

  keyboardDesktop = pkgs.writeText "org.kde.plasma.keyboard.desktop" ''
    [Desktop Entry]
    Type=Application
    Name=Plasma Keyboard
    Exec=${plasmaKeyboard}
    X-KDE-Wayland-VirtualKeyboard=true
    Icon=input-keyboard-virtual
    NoDisplay=true
  '';

  # see "part 4" below
  vkAutoshow = pkgs.writeShellApplication {
    name = "nixtv-vk-autoshow";
    runtimeInputs = [ pkgs.glib ];
    text = ''
      force_activate() {
        gdbus call --session --dest org.kde.KWin --object-path /VirtualKeyboard \
          --method org.kde.kwin.VirtualKeyboard.forceActivate >/dev/null
      }

      is_active() {
        gdbus call --session --dest org.kde.KWin --object-path /VirtualKeyboard \
          --method org.freedesktop.DBus.Properties.Get org.kde.kwin.VirtualKeyboard active 2>/dev/null |
          grep -q true
      }

      # kwin reports `active` (a text field has focus) but leaves the panel
      # hidden; forceActivate is what actually shows it. kwin emits its own
      # activeChanged signal (not PropertiesChanged) when focus comes and goes.
      if is_active; then force_activate; fi

      gdbus monitor --session --dest org.kde.KWin --object-path /VirtualKeyboard |
        while IFS= read -r line; do
          case "$line" in
            *org.kde.kwin.VirtualKeyboard.activeChanged*)
              if is_active; then force_activate; fi
              ;;
          esac
        done
    '';
  };
in
{
  services.desktopManager.plasma6.enable = true;

  # Stuff the plasma6 module turns on by default that a TV box has no use for.
  programs.kde-pim.enable = lib.mkForce false; # kmail/akonadi/korganizer/... several GB
  services.orca.enable = lib.mkForce false; # screen reader
  services.geoclue2.enable = lib.mkForce false; # location service
  services.fwupd.enable = lib.mkForce false; # firmware updates

  # Desktop apps that make no sense on a TV and only bloat the image.
  environment.plasma6.excludePackages = with pkgs.kdePackages; [
    ark
    aurorae
    baloo-widgets
    discover
    dolphin
    dolphin-plugins
    elisa
    ffmpegthumbs
    gwenview
    kate
    khelpcenter
    krdp
    ktexteditor
    okular
    plasma-browser-integration
    plasma-workspace-wallpapers
    spectacle
  ];

  services.displayManager = {
    sddm.enable = true;
    # "plasma-bigscreen-wayland" comes from the package below.
    defaultSession = "plasma-bigscreen-wayland";
    autoLogin = {
      enable = true;
      user = "media";
    };
    # nixtv-bigscreen == plasma-bigscreen with Flamingo defaults patched in.
    sessionPackages = [ pkgs.nixtv-bigscreen ];
  };

  # sessionPackages only installs the session .desktop file; the helper
  # binaries (plasma-bigscreen-common-env, envmanager, ...) have to be on PATH.
  environment.systemPackages = [
    pkgs.nixtv-bigscreen
    pkgs.nixtv-theme
  ];

  # Battery indicator in the Bigscreen home screen.
  services.upower.enable = true;

  # The Bigscreen homescreen hard-imports org.kde.kdeconnect (QML module from
  # kdeconnect-kde) and dies without it - and a paired phone makes a decent
  # remote, so enable it rather than just shipping the package.
  programs.kdeconnect.enable = true;

  # Never lock, and never lock again after suspend/resume.
  environment.etc."xdg/kscreenlockerrc".text = ''
    [Daemon]
    Autolock=false
    Timeout=0
    Lock=false
    LockOnResume=false
    LockGrace=0
  '';

  # Plasma's power manager defaults are actively hostile to a TV box: it dims
  # after 5 min, blanks the display after 10 min, suspends after 15 min idle and
  # suspends when the lid is closed. Turn all of that off (same for every
  # power profile, so it does not matter whether the brick is plugged in).
  environment.etc."xdg/powerdevilrc".text =
    lib.concatStringsSep "\n" (
      lib.concatMap (
        profile:
        [
          "[${profile}][Display]"
          "DimDisplayWhenIdle=false"
          "DimDisplayIdleTimeoutSec=0"
          "TurnOffDisplayWhenIdle=false"
          "TurnOffDisplayIdleTimeoutSec=0"
          "LockBeforeTurnOffDisplay=false"
          ""
          "[${profile}][SuspendAndShutdown]"
          "AutoSuspendAction=0"
          "AutoSuspendIdleTimeoutSec=0"
          "LidAction=0"
          ""
        ]
      ) [ "AC" "Battery" "LowBattery" ]
    );

  # On-screen keyboard, part 2: Qt >= 6.9 picks its input context from
  # QT_IM_MODULES (a ';'-separated priority list). "wayland" = use the
  # compositor's text-input protocol, which is what makes kwin show
  # plasma-keyboard's panel. Do *not* put qtvirtualkeyboard in there: that makes
  # every Qt app load the client-side VK panel, which is unsupported on Wayland
  # and fights kwin's panel (the keyboard then flashes in and out in every
  # text field, and the focused text field loses focus).
  environment.sessionVariables.QT_IM_MODULES = "wayland";

  # On-screen keyboard, part 1: plasma-bigscreen's envmanager points kwin at
  # /usr/share/applications/org.kde.plasma.keyboard.desktop, which does not
  # exist on NixOS (the desktop file lives in the store). Without it kwin just
  # never starts the virtual keyboard.
  #
  # On-screen keyboard, part 3: kwin starts the input method from that desktop
  # file's Exec line. plasma-keyboard draws keys with Qt Virtual Keyboard's
  # in-process input context (it sets QT_IM_MODULE=qtvirtualkeyboard for
  # itself), but QT_IM_MODULES - which we set to "wayland" for every client -
  # takes precedence over QT_IM_MODULE in Qt. Left alone, plasma-keyboard would
  # become a plain text-input client and log "input method is not set" for
  # every key it draws. So the keyboard is started through a wrapper that drops
  # QT_IM_MODULES again.
  systemd.tmpfiles.rules = [
    "d /usr/share/applications 0755 root root -"
    "L+ /usr/share/applications/org.kde.plasma.keyboard.desktop - - - - ${keyboardDesktop}"
  ];

  # On-screen keyboard, part 4: kwin 6.8 only auto-shows the panel for ancient
  # text-input-v3 v1 clients. Modern Qt speaks text-input-v2/v3 and never sends
  # show_input_panel on focus, so kwin reports `active=true` (the search field
  # has focus) but keeps the panel hidden. Mirror the VirtualKeyboard DBus
  # "active" property into forceActivate(), which is what the "show keyboard"
  # buttons in Plasma do. kwin still hides the panel itself when the text field
  # loses focus (setActive(false) -> hide()).
  # Gamepad button (Y) toggles the on-screen keyboard. Nuvio and friends never
  # ask for a virtual keyboard (they are not Qt/GTK Wayland clients), so there
  # has to be a manual way to bring it up.
  systemd.user.services.nixtv-pad-vk-toggle = {
    description = "Toggle the on-screen keyboard with a gamepad button (Y)";
    wantedBy = [ "plasma-workspace.target" ];
    partOf = [ "plasma-workspace.target" ];
    serviceConfig = {
      Type = "simple";
      ExecStart = "${pkgs.nixtv-pad-vk-toggle}/bin/nixtv-pad-vk-toggle";
      Restart = "always";
      RestartSec = 2;
    };
  };

  # nixtv-pad-vk-toggle holds the gamepad devices open to watch for Y; bigscreen's
  # input handler treats "somebody else has the gamepad open" as "a game is
  # using it" and would stop translating the pad to key presses. We want both.
  environment.etc."xdg/plasma-bigscreen-inputhandlerrc".text = ''
    [General]
    AutoSuppressInput=false
  '';

  systemd.user.services.nixtv-vk-autoshow = {
    description = "Show the on-screen keyboard when a text field gets focus";
    wantedBy = [ "plasma-workspace.target" ];
    partOf = [ "plasma-workspace.target" ];
    serviceConfig = {
      Type = "simple";
      ExecStart = "${vkAutoshow}/bin/nixtv-vk-autoshow";
      Restart = "always";
      RestartSec = 2;
    };
  };
}
