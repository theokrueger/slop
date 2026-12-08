//! Copies `memory.x` next to the linker scripts so `cortex-m-rt`'s `link.x`
//! can resolve the RP2350 memory map, and rebuilds when it changes.

use std::env;
use std::fs::File;
use std::io::Write;
use std::path::PathBuf;

fn main() {
    let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR not set"));
    println!("cargo:rustc-link-search={}", out.display());

    let memory_x = include_bytes!("memory.x");
    let mut f = File::create(out.join("memory.x")).expect("failed to write memory.x");
    f.write_all(memory_x).expect("failed to write memory.x");

    println!("cargo:rerun-if-changed=memory.x");
    println!("cargo:rerun-if-changed=build.rs");
}
