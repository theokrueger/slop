# The nixtv sources live on the box (/etc/nixtv) so the system can be rebuilt or
# updated in place, plus update.sh to do it.
{
  config,
  lib,
  pkgs,
  nixtv-source,
  ...
}:

let
  sourceDir = "/etc/nixtv";

  update = pkgs.writeShellApplication {
    name = "update.sh";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.nix
      pkgs.nixos-rebuild
    ];
    text = ''
      # rebuild/update this box in place; see --help

      src="''${NIXTV_SRC:-/etc/nixtv}"
      upgrade=0

      usage() {
        cat <<'USAGE'
      update.sh - rebuild/update this nixtv box in place (keeps /home, /etc).

        update.sh                    rebuild from /etc/nixtv (no new nixpkgs)
        update.sh --upgrade          nix flake update first, then rebuild
        update.sh --src DIR|FLAKE    rebuild from another source, e.g. a
                                     checkout or github:user/slop
        update.sh --help             this text

      Must be run as root.
      USAGE
      }

      while [ "$#" -gt 0 ]; do
        case "$1" in
          -u|--upgrade) upgrade=1; shift ;;
          -s|--src) src="''${2:?--src needs an argument}"; shift 2 ;;
          -h|--help) usage; exit 0 ;;
          *) echo "update.sh: unknown argument '$1'" >&2; usage >&2; exit 2 ;;
        esac
      done

      if [ "$(id -u)" -ne 0 ]; then
        echo "update.sh: must be run as root (sudo update.sh ...)" >&2
        exit 1
      fi

      if [ -d "$src" ] && [ ! -e "$src/flake.nix" ]; then
        echo "update.sh: $src has no flake.nix" >&2
        exit 1
      fi

      if [ "$upgrade" -eq 1 ]; then
        echo "==> nix flake update ($src)"
        nix flake update --flake "$src"
      fi

      echo "==> nixos-rebuild switch --flake $src#nixtv"
      exec nixos-rebuild switch --flake "$src#nixtv"
    '';
  };
in
{
  # Seed /etc/nixtv on first boot (writable, so `nix flake update` works there).
  # Later changes are left alone.
  systemd.services.nixtv-source-seed = {
    description = "Copy the nixtv sources to ${sourceDir}";
    wantedBy = [ "multi-user.target" ];
    before = [ "display-manager.service" ];
    unitConfig.ConditionPathExists = "!${sourceDir}/flake.nix";
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
    };
    script = ''
      mkdir -p ${sourceDir}
      cp -r ${nixtv-source}/. ${sourceDir}/
      chmod -R u+w ${sourceDir}
    '';
  };

  environment.systemPackages = [ update ];

  # `nixos-rebuild` from a copy of the tree works without git.
  environment.etc."nixtv-source.txt".text = ''
    Sources:   ${sourceDir}
    Rebuild:   sudo update.sh
    Upgrade:   sudo update.sh --upgrade   (bumps nixpkgs in flake.lock)
    Built from: ${nixtv-source}
  '';
}
