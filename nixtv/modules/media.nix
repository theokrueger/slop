# Video playback: VLC (+codecs), mpv and the CLI audio mixer.
{ pkgs, ... }:

{
  environment.systemPackages = with pkgs; [
    # VLC from nixpkgs is built against ffmpeg 8 (h264/hevc/vp9/av1, x264/x265,
    # dav1d, libva for Intel VA-API, libplacebo), so all common codecs are in.
    vlc
    # mpv is also what Nuvio (libmpv) and VLC's hardware decode sit on top of.
    mpv
    ffmpeg
    yt-dlp
    libva-utils # vainfo, for checking VA-API decode
    # CLI mixer (also exposed as a desktop entry, see pkgs/desktop-entries)
    pulsemixer
  ];
}
