# Gamepad button -> on-screen keyboard toggle (see pad-vk-toggle.py).
{
  lib,
  stdenv,
  python3,
  glib,
  makeWrapper,
}:
stdenv.mkDerivation {
  pname = "nixtv-pad-vk-toggle";
  version = "1";

  dontUnpack = true;

  nativeBuildInputs = [ makeWrapper ];

  installPhase = ''
    runHook preInstall
    install -Dm644 ${./pad-vk-toggle.py} $out/libexec/nixtv-pad-vk-toggle.py
    makeWrapper ${python3}/bin/python3 $out/bin/nixtv-pad-vk-toggle \
      --add-flags $out/libexec/nixtv-pad-vk-toggle.py \
      --prefix PATH : ${lib.makeBinPath [ glib ]}
    runHook postInstall
  '';

  meta.mainProgram = "nixtv-pad-vk-toggle";
}
