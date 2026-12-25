# Nuvio Desktop: https://nuvio.tv (app itself is packaged in pkgs/nuvio).
{
  config,
  lib,
  pkgs,
  ...
}:

let
  cfg = config.nixtv.nuvio;
in
{
  options.nixtv.nuvio.softwareRendering = lib.mkOption {
    type = lib.types.bool;
    default = false;
    description = ''
      Force Nuvio's Skiko renderer into software mode. Enable this if the
      window stays black or the app dies on a broken/old OpenGL driver.
    '';
  };

  config = {
    environment.systemPackages = [ pkgs.nuvio ];

    environment.sessionVariables = lib.mkIf cfg.softwareRendering {
      SKIKO_RENDER_API = "SOFTWARE";
    };

    # Let browsers/pages hand nuvio:// and stremio:// links to the app.
    xdg.mime.defaultApplications = {
      "x-scheme-handler/nuvio" = "nuvio.desktop";
      "x-scheme-handler/stremio" = "nuvio.desktop";
    };
  };
}
