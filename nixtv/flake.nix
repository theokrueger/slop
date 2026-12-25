{
  description = "slop / nixtv: NixOS TV image (Plasma Bigscreen + VLC + Nuvio + qw)";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      system = "x86_64-linux";

      pkgs = import nixpkgs { inherit system; };

      # Overlay so the NixOS modules can just say `pkgs.nuvio`, `pkgs.qw`, ...
      overlays = [
        (final: _prev: {
          nuvio = final.callPackage ./pkgs/nuvio { };
          qw = final.callPackage ./pkgs/qw { };
          nixtv-theme = final.callPackage ./pkgs/theme { };
          nixtv-bigscreen = final.callPackage ./pkgs/bigscreen {
            plasma-bigscreen = final.kdePackages.plasma-bigscreen;
          };
          nixtv-desktop-entries = final.callPackage ./pkgs/desktop-entries { };
          nixtv-pad-vk-toggle = final.callPackage ./pkgs/pad-vk-toggle { };
        })
      ];

      nixtv = nixpkgs.lib.nixosSystem {
        inherit system;
        specialArgs = {
          # the repo tree itself: baked into /etc/nixtv on the device
          nixtv-source = self;
        };
        modules = [
          { nixpkgs.overlays = overlays; }
          ./modules/base.nix
          ./modules/bigscreen.nix
          ./modules/media.nix
          ./modules/firefox.nix
          ./modules/apps.nix
          ./modules/nuvio.nix
          ./modules/source.nix
          ./modules/image.nix
        ];
      };
    in
    {
      nixosConfigurations.nixtv = nixtv;

      packages.${system} = {
        # What you flash: result/nixtv.img.gz  (gzip -dc | dd ...)
        default = self.packages.${system}.nixtv-image;
        nixtv-image = nixtv.config.system.build.nixtvImageGz;
        # The same thing uncompressed (~15 GB), for local VM testing
        nixtv-image-raw = nixtv.config.system.build.nixtvImage;
        nuvio = pkgs.callPackage ./pkgs/nuvio { };
        qw = pkgs.callPackage ./pkgs/qw { };
      };
    };
}
