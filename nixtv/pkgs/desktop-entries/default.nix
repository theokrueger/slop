# Extra .desktop entries so terminal apps show up in the Plasma Bigscreen
# launcher (it lists installed .desktop files). Alacritty, VLC and Nuvio ship
# their own.
{
  stdenv,
  alacritty,
  pulsemixer,
  qw,
}:
stdenv.mkDerivation {
  pname = "nixtv-desktop-entries";
  version = "1";

  dontUnpack = true;

  installPhase = ''
    runHook preInstall
    mkdir -p $out/share/applications

    cat > $out/share/applications/qw.desktop <<EOF
    [Desktop Entry]
    Type=Application
    Name=qw
    Comment=Coding harness
    Exec=${alacritty}/bin/alacritty --title qw -e ${qw}/bin/qw
    Icon=utilities-terminal
    Terminal=false
    Categories=Development;Utility;
    StartupNotify=true
    EOF

    cat > $out/share/applications/pulsemixer.desktop <<EOF
    [Desktop Entry]
    Type=Application
    Name=PulseMixer
    Comment=Audio mixer (TUI)
    Exec=${alacritty}/bin/alacritty --title pulsemixer -e ${pulsemixer}/bin/pulsemixer
    Icon=audio-volume-high
    Terminal=false
    Categories=AudioVideo;Audio;Mixer;
    StartupNotify=true
    EOF

    runHook postInstall
  '';
}
