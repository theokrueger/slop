# One raw disk image that boots on BIOS *and* UEFI machines.
# `nix build .#nixtv-image` -> result/nixtv.img, dd it onto the laptop disk.
{
  config,
  lib,
  pkgs,
  modulesPath,
  ...
}:

{
  # Partition layout written by make-disk-image's "hybrid" mode:
  #   p1  ESP (vfat, label ESP)   -> /boot
  #   p2  1 MiB bios_grub         -> GRUB core.img for legacy BIOS boot
  #   p3  ext4 (label nixos)      -> /
  fileSystems."/" = {
    device = "/dev/disk/by-label/nixos";
    fsType = "ext4";
    autoResize = true;
  };

  fileSystems."/boot" = {
    device = "/dev/disk/by-label/ESP";
    fsType = "vfat";
  };

  boot.loader.grub = {
    enable = true;
    # BIOS: core.img goes into the bios_grub partition of /dev/vda while building.
    # (The device name only matters during the image build.)
    device = "/dev/vda";
    efiSupport = true;
    # UEFI: write /EFI/BOOT/BOOTX64.EFI so firmware boots the disk without any
    # NVRAM entry - the image works when flashed to any disk of any machine.
    efiInstallAsRemovable = true;
  };
  boot.loader.timeout = lib.mkDefault 3;

  # First boot on the real disk: grow p3 and the ext4 filesystem to fill it.
  boot.growPartition = true;

  system.build.nixtvImage = import (modulesPath + "/../lib/make-disk-image.nix") {
    inherit lib config pkgs;
    name = "nixtv-image";
    baseName = "nixtv";
    format = "raw";
    partitionTableType = "hybrid";
    label = "nixos";
    # "auto" = closure size + additionalSpace, so the image stays as small as
    # possible; the root filesystem grows to the full disk on first boot.
    diskSize = "auto";
    additionalSpace = "1G";
    # no nixpkgs copy / no /etc/nixos inside the image
    copyChannel = false;
  };

  # What gets shipped: the same image, gzipped (that is what the 15 GB raw
  # image compresses down to a few GB when the free space is zeroes).
  system.build.nixtvImageGz = pkgs.runCommand "nixtv-image-gz"
    {
      nativeBuildInputs = [ pkgs.pigz ];
    }
    ''
      mkdir -p $out
      echo "compressing $(du -h ${config.system.build.nixtvImage}/nixtv.img | cut -f1) raw image"
      pigz -9 -n -c ${config.system.build.nixtvImage}/nixtv.img > $out/nixtv.img.gz
      ls -lh $out/nixtv.img.gz
    '';
}
