# qw - the terminal coding harness from this repo: ../../../qw == <repo>/qw
# (it lives next to nixtv/, i.e. outside this flake directory - see the
# README note about needing --impure / moving it in).
{
  lib,
  rustPlatform,
  pkg-config,
  oniguruma,
}:
rustPlatform.buildRustPackage {
  pname = "qw";
  version = "0.1.0";

  # builtins.path gives the crate its own store path so that editing anything
  # else in this repo does not change the hash and force a rebuild.
  src = builtins.path {
    path = ../../../qw;
    name = "qw-src";
  };

  # importCargoLock takes the crate hashes straight from Cargo.lock, so there is
  # no cargoHash to maintain by hand.
  cargoLock.lockFile = ../../../qw/Cargo.lock;

  # The test suite talks to real providers and clipboards; not for build time.
  doCheck = false;

  # syntect's onig backend (via two-face) wants the system oniguruma.
  nativeBuildInputs = [ pkg-config ];
  buildInputs = [ oniguruma ];

  meta = {
    description = "ultraminimal coding harness";
    mainProgram = "qw";
    platforms = lib.platforms.linux;
  };
}
