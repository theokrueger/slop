# Generic system plumbing: boot, network, audio, users.
# Hardware target: an old x86_64 laptop, specifically 8th gen Intel
# (Coffee Lake / Kaby Lake-R: UHD 620/630, iwlwifi, Intel HDA).
{
  config,
  lib,
  pkgs,
  ...
}:

{
  # ---------------------------------------------------------------- boot / firmware
  # linux-firmware: i915 GuC/HuC blobs, iwlwifi ucode, etc.
  hardware.enableRedistributableFirmware = true;

  # CPU microcode (8th gen Intel: fixes TSX/MDS/... errata)
  hardware.cpu.intel.updateMicrocode = lib.mkDefault true;
  hardware.cpu.amd.updateMicrocode = lib.mkDefault true;

  # Intel-specific laptop niceties: thermal daemon for the 15W U-series chips.
  services.thermald.enable = true;

  # Bluetooth (remotes, gamepads, headsets). bluedevil + bluez-qt + the
  # kcm_bluetooth module come in via the plasma6 module.
  hardware.bluetooth = {
    enable = true;
    powerOnBoot = true;
    settings.General = {
      # no console on a TV box, make the adapter easy to find/pair
      FastConnectable = true;
    };
  };

  # It is a TV box that happens to be a laptop: closing the lid must not sleep.
  services.logind.settings.Login = {
    HandleLidSwitch = "ignore";
    HandleLidSwitchExternalPower = "ignore";
    HandleLidSwitchDocked = "ignore";
  };

  # Keep the NixOS defaults (ahci/nvme/mmc_block, USB HID, ...) - the option is
  # a list, so mkAfter only adds to them - plus USB storage and virtio so the
  # same image also boots when dd'ed into a VM disk.
  boot.initrd.availableKernelModules = lib.mkAfter [
    "usb_storage"
    "uas"
    "virtio_blk"
    "virtio_pci"
    "virtio_scsi"
  ];

  # ---------------------------------------------------------------- locale
  time.timeZone = lib.mkDefault "UTC";
  i18n.defaultLocale = "en_US.UTF-8";
  console.keyMap = "us";
  services.xserver.xkb.layout = "us"; # used by the Plasma/Wayland session too

  # ---------------------------------------------------------------- networking
  networking.hostName = "nixtv";
  networking.networkmanager.enable = true;

  # Admin access: `ssh media@nixtv.local` (avahi is enabled below).
  services.openssh.enable = true;
  services.avahi = {
    enable = true;
    nssmdns4 = true; # resolve *.local
    openFirewall = true;
  };

  system.stateVersion = "27.05";

  # ---------------------------------------------------------------- users
  users.users.media = {
    isNormalUser = true;
    description = "TV / media user";
    extraGroups = [
      "audio"
      "video"
      "input"
      "render"
      "networkmanager"
      "wheel"
    ];
    initialPassword = "1234";
  };

  # ---------------------------------------------------------------- audio
  services.pipewire = {
    enable = true;
    alsa.enable = true;
    alsa.support32Bit = true;
    pulse.enable = true;
  };
  security.rtkit.enable = true;

  # ---------------------------------------------------------------- graphics / hw decode
  hardware.graphics = {
    enable = true;
    extraPackages = with pkgs; [
      # 8th gen Intel (Gen9.5) -> iHD is the VA-API driver that matters.
      intel-media-driver
      # fallback for older Gen7/Gen8 iGPUs, harmless elsewhere
      intel-vaapi-driver
      # VDPAU-on-VA-API shim (old VDPAU-only players)
      libvdpau-va-gl
      libva
    ];
  };

  # Pick iHD explicitly instead of relying on libva's heuristics.
  environment.sessionVariables = {
    LIBVA_DRIVER_NAME = "iHD";
  };

  # mpv defaults for the CLI player; harmless for libmpv users.
  environment.etc."mpv/mpv.conf".text = ''
    hwdec=auto-safe
    vo=gpu
    ytdl-format=bv*+ba/b
  '';

  # ---------------------------------------------------------------- nix
  nix.settings.experimental-features = [
    "nix-command"
    "flakes"
  ];
  nix.gc = {
    automatic = true;
    dates = "weekly";
    options = "--delete-older-than 30d";
  };

  # A TV box does not need 700 MB of man pages and the NixOS manual.
  documentation.enable = false;
  documentation.man.enable = false;

  services.journald.settings.Journal.SystemMaxUse = "200M";
}
