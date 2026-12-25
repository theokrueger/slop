# Nixtv Flamingo: KDE colour scheme, wallpaper, terminal colours - all taken
# from the palette of nixtv/bg.jpg.
{
  stdenv,
  bgImage ? ../../bg.jpg,
}:
stdenv.mkDerivation {
  pname = "nixtv-theme";
  version = "1";

  dontUnpack = true;

  installPhase = ''
    runHook preInstall
    install -Dm644 ${./flamingo.colors} $out/share/color-schemes/NixtvFlamingo.colors
    install -Dm644 ${bgImage} $out/share/backgrounds/nixtv/bg.jpg
    install -Dm644 ${./alacritty.toml} $out/share/nixtv/alacritty.toml
    runHook postInstall
  '';
}
