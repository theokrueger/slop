# Terminal + coding harness + the tweaks that make them work on a TV box.
{
  config,
  lib,
  pkgs,
  ...
}:

let
  # qw's bundled default theme is light blue; dress the seeded config in the
  # Flamingo palette (see nixtv/pkgs/theme/flamingo.colors).
  qwToml = builtins.readFile ../../qw/qw.toml;
  qwFlamingo = builtins.replaceStrings
    [
      ''editor = "emacs -nw"''
      ''bg = "#add8e6"''
      ''fg = "#000000"''
      ''accent = "#0000cd"''
      ''cursor = "#ff0000"''
      ''highlight = "#66cdaa"''
      ''fg_light = "#5f6b70"''
      ''tool_bg = "#b1e2b1"''
      ''user_bg = "#c0c0c0"''
      ''sys_bg = "#ceafce"''
      ''err_bg = "#edc8ce"''
      ''status_bg = "#eee8aa"''
      ''status_highlight = "#ff0000"''
      ''menu_selection = "#b5ffd1"''
      ''menu_command = "#b35caf"''
      ''line_highlight = "#00ffff"''
    ]
    [
      ''editor = "nano"''
      ''bg = "#FAD8DF"''
      ''fg = "#241B29"''
      ''accent = "#B6346A"''
      ''cursor = "#F2B93A"''
      ''highlight = "#F2B4C6"''
      ''fg_light = "#74698C"''
      ''tool_bg = "#F2E4EA"''
      ''user_bg = "#EB95AE"''
      ''sys_bg = "#E7C3D2"''
      ''err_bg = "#F5B4BF"''
      ''status_bg = "#F7E3B8"''
      ''status_highlight = "#B6346A"''
      ''menu_selection = "#F2B4C6"''
      ''menu_command = "#9A5177"''
      ''line_highlight = "#DB6C97"''
    ]
    qwToml;
in
{
  environment.systemPackages = with pkgs; [
    alacritty
    qw
    nixtv-desktop-entries
    nixtv-theme

    # what qw and manual debugging reach for at runtime
    python3 # MCP servers written in python
    git
    ripgrep
    fd
    wl-clipboard # image paste into qw under Wayland
    xclip # ... and under XWayland
    xdg-utils
    nano # qw's Ctrl+F editor (upstream default is emacs, which is not installed)
    vim
    tmux
    curl
    wget
    htop
    pciutils
    usbutils
    vulkan-tools
    pulseaudio # pactl/pacat for poking at PipeWire
  ];

  # Flamingo colours for alacritty (system-wide, users can still override in
  # ~/.config/alacritty/alacritty.toml).
  environment.etc."xdg/alacritty/alacritty.toml".source =
    "${pkgs.nixtv-theme}/share/nixtv/alacritty.toml";

  # Fresh `media` homes get a qw config with an editor that actually exists and
  # the Flamingo theme. (qw creates ~/.config/qw/config.toml from its bundled
  # default otherwise.)
  systemd.tmpfiles.rules = [
    # tmpfiles would create the parents as root, so spell them out first
    "d /home/media/.config 0755 media users - -"
    "d /home/media/.config/qw 0755 media users - -"
    "C /home/media/.config/qw/config.toml 0644 media users - ${
      pkgs.writeText "qw-config.toml" qwFlamingo
    }"
  ];
}
