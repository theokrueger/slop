# Nuvio Desktop (https://nuvio.tv) - a GPLv3 media player.
# Upstream only ships a .deb/.rpm/.AppImage/Flatpak for Linux, so we unpack the
# .deb and re-point its bundled JVM/jpackage tree at nixpkgs libraries.
{
  lib,
  stdenv,
  fetchurl,
  binutils,
  zstd,
  autoPatchelfHook,
  makeWrapper,
  # libs linked by the launcher, the JBR runtime and the bundled native helpers
  alsa-lib,
  brotli,
  bzip2,
  cairo,
  expat,
  fontconfig,
  freetype,
  gdk-pixbuf,
  glib,
  glib-networking,
  gsettings-desktop-schemas,
  gtk3,
  harfbuzz,
  libGL,
  libX11,
  libXcomposite,
  libXcursor,
  libXdamage,
  libXext,
  libXi,
  libXinerama,
  libXrandr,
  libXrender,
  libXtst,
  libdrm,
  libgbm,
  libpng,
  libpulseaudio,
  mpv,
  webkitgtk_4_1,
  xdg-utils,
  zlib,
  gst_all_1,
}:

stdenv.mkDerivation (finalAttrs: {
  pname = "nuvio";
  version = "0.1.45-beta";

  src = fetchurl {
    url = "https://github.com/NuvioMedia/NuvioDesktop/releases/download/${finalAttrs.version}/Nuvio-Linux-x86_64-${finalAttrs.version}.deb";
    hash = "sha256-P45sCII6v7EpXZ0F6siwS6gW6KDOqD3bTsC8Ujt/zj8=";
  };

  nativeBuildInputs = [
    binutils
    zstd
    autoPatchelfHook
    makeWrapper
  ];

  buildInputs = [
    alsa-lib
    brotli
    bzip2
    cairo
    expat
    fontconfig
    freetype
    gdk-pixbuf
    glib
    glib-networking
    gtk3
    harfbuzz
    libGL
    libX11
    libXcomposite
    libXcursor
    libXdamage
    libXext
    libXi
    libXinerama
    libXrandr
    libXrender
    libXtst
    libdrm
    libgbm
    libpng
    libpulseaudio
    mpv
    webkitgtk_4_1
    zlib
    gst_all_1.gstreamer
    gst_all_1.gst-plugins-base
    stdenv.cc.cc.lib
  ];

  # .deb = ar archive with zstd-compressed control/data tarballs (dpkg internals,
  # no need for dpkg itself).
  unpackPhase = ''
    runHook preUnpack
    mkdir source
    (
      cd source
      ar x "$src"
      zstd -dc data.tar.zst | tar -x --no-same-owner --no-same-permissions
    )
    runHook postUnpack
  '';

  sourceRoot = "source";

  dontConfigure = true;
  dontBuild = true;

  installPhase = ''
    runHook preInstall

    mkdir -p $out/opt $out/bin $out/share/applications
    cp -r opt/nuvio $out/opt/nuvio
    chmod +x $out/opt/nuvio/bin/Nuvio

    install -Dm644 opt/nuvio/lib/Nuvio.png \
      $out/share/icons/hicolor/256x256/apps/nuvio.png
    install -Dm644 ${./nuvio.desktop} $out/share/applications/nuvio.desktop

    # The app loads libmpv (playback), webkit2gtk (sign-in/web views) and
    # gstreamer (media previews) through dlopen() from native libraries that are
    # extracted out of its jars at runtime, so RPATH cannot help there: hand it
    # an explicit LD_LIBRARY_PATH. The jpackage launcher locates the rest of its
    # tree through /proc/self/exe, which is why $out/opt/nuvio is left as-is.
    makeWrapper $out/opt/nuvio/bin/Nuvio $out/bin/nuvio \
      --prefix LD_LIBRARY_PATH : "${
        lib.makeLibraryPath [
          alsa-lib
          cairo
          fontconfig
          freetype
          gdk-pixbuf
          glib
          glib-networking
          gtk3
          libGL
          libX11
          libXcomposite
          libXext
          libXi
          libXrender
          libXtst
          libgbm
          libpng
          libpulseaudio
          mpv
          webkitgtk_4_1
          zlib
          gst_all_1.gstreamer
          gst_all_1.gst-plugins-base
          gst_all_1.gst-plugins-good
          gst_all_1.gst-plugins-bad
          gst_all_1.gst-libav
          # libstdc++ / libgcc_s for the .so files JNA unpacks out of the jars
          stdenv.cc.cc.lib
        ]
      }" \
      --prefix GST_PLUGIN_SYSTEM_PATH_1_0 : "${
        lib.makeSearchPathOutput "out" "lib/gstreamer-1.0" [
          gst_all_1.gst-plugins-base
          gst_all_1.gst-plugins-good
          gst_all_1.gst-plugins-bad
          gst_all_1.gst-libav
          gst_all_1.gst-plugins-ugly
        ]
      }" \
      --prefix GI_TYPELIB_PATH : "${
        lib.makeSearchPath "lib/girepository-1.0" [
          gtk3
          webkitgtk_4_1
          glib
          harfbuzz
          gdk-pixbuf
        ]
      }" \
      --prefix XDG_DATA_DIRS : "${
        lib.makeSearchPath "share" [
          gtk3
          gsettings-desktop-schemas
          webkitgtk_4_1
        ]
      }" \
      --prefix PATH : "${lib.makeBinPath [ xdg-utils ]}" \
      --set-default WEBKIT_DISABLE_DMABUF_RENDERER 1

    runHook postInstall
  '';

  meta = {
    description = "Free and open source media player for your library (desktop build)";
    homepage = "https://nuvio.tv";
    license = lib.licenses.gpl3Only;
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
    mainProgram = "nuvio";
    platforms = [ "x86_64-linux" ];
  };
})
