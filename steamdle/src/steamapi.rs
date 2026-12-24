//! Talking to the *running* Steam client the same way a game does.
//!
//! A game never logs in by itself: it loads the Steamworks API (`libsteam_api.so`), reads
//! its own app ID from `steam_appid.txt` and calls `SteamAPI_Init()`. The Steam client sees
//! the process, marks that app as running and shows you as in-game. When the process exits
//! (or calls `SteamAPI_Shutdown`) the status goes away again.
//!
//! That is exactly what we do here — no Steam account, password, token or second connection.

use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

/// Exit codes the helper process uses to tell the parent what went wrong.
pub const EXIT_SETUP_FAILED: i32 = 10;
pub const EXIT_LOAD_FAILED: i32 = 11;
pub const EXIT_STEAM_NOT_RUNNING: i32 = 12;
pub const EXIT_INIT_FAILED: i32 = 13;

/// Where to look for a 64-bit `libsteam_api.so`: Proton/runtime builds first (they are not
/// tied to one game), then Steam's own directories, then whatever the installed games ship.
pub fn api_library_candidates(steam_root: &Path, extra: Option<&Path>) -> Vec<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();

    if let Some(path) = extra {
        candidates.push(path.to_path_buf());
    }
    if let Ok(path) = std::env::var("STEAMDL_API_LIB")
        && !path.is_empty()
    {
        candidates.push(PathBuf::from(path));
    }

    let push = |path: PathBuf, out: &mut Vec<PathBuf>| {
        if path.is_file() && !out.contains(&path) {
            out.push(path);
        }
    };

    // Compatibility tools (GE-Proton, Proton-*, ...).
    for dir in [
        steam_root.join("compatibilitytools.d"),
        steam_root.join("steamapps/common"),
    ] {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        let mut dirs: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        dirs.sort();
        for tool in dirs {
            for rel in [
                "files/lib64/libsteam_api.so",
                "files/lib/libsteam_api.so",
                "lib64/libsteam_api.so",
            ] {
                push(tool.join(rel), &mut candidates);
            }
        }
    }

    // Steam's own runtime directories.
    for rel in [
        "linux64/libsteam_api.so",
        "steamrt64/libsteam_api.so",
        "ubuntu12_32/steam-runtime/amd64/usr/lib/x86_64-linux-gnu/libsteam_api.so",
    ] {
        push(steam_root.join(rel), &mut candidates);
    }

    // Anything the installed games ship.
    let mut libraries = crate::library::library_paths(steam_root);
    libraries.sort();
    for library in libraries {
        let common = library.join("steamapps/common");
        let Ok(entries) = fs::read_dir(&common) else {
            continue;
        };
        let mut games: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
        games.sort();
        for game in games {
            for rel in [
                "libsteam_api.so",
                "bin/linux64/libsteam_api.so",
                "linux64/libsteam_api.so",
                "lib64/libsteam_api.so",
                "x86_64/libsteam_api.so",
                "lib/libsteam_api.so",
                "bin/libsteam_api.so",
            ] {
                push(game.join(rel), &mut candidates);
            }
        }
    }

    candidates
}

/// The handful of Steamworks functions we need.
pub struct SteamApi {
    _library: libloading::Library,
    init: unsafe extern "C" fn() -> bool,
    shutdown: unsafe extern "C" fn(),
    run_callbacks: unsafe extern "C" fn(),
    is_steam_running: unsafe extern "C" fn() -> bool,
}

impl SteamApi {
    pub fn load(path: &Path) -> Result<Self> {
        let library = unsafe { libloading::Library::new(path) }
            .with_context(|| format!("loading {}", path.display()))?;
        unsafe {
            let init = *library
                .get::<unsafe extern "C" fn() -> bool>(b"SteamAPI_Init\0")
                .context("no SteamAPI_Init in that library")?;
            let shutdown = *library
                .get::<unsafe extern "C" fn()>(b"SteamAPI_Shutdown\0")
                .context("no SteamAPI_Shutdown in that library")?;
            let run_callbacks = *library
                .get::<unsafe extern "C" fn()>(b"SteamAPI_RunCallbacks\0")
                .context("no SteamAPI_RunCallbacks in that library")?;
            let is_steam_running = *library
                .get::<unsafe extern "C" fn() -> bool>(b"SteamAPI_IsSteamRunning\0")
                .context("no SteamAPI_IsSteamRunning in that library")?;
            Ok(SteamApi {
                _library: library,
                init,
                shutdown,
                run_callbacks,
                is_steam_running,
            })
        }
    }

    pub fn is_steam_running(&self) -> bool {
        unsafe { (self.is_steam_running)() }
    }

    /// Registers this process with the running Steam client as "app <steam_appid.txt> is
    /// playing". Returns false if Steam refuses (not owned, not installed, ...).
    pub fn init(&self) -> bool {
        unsafe { (self.init)() }
    }

    /// Keeps the pipe to Steam alive; has to be called regularly.
    pub fn run_callbacks(&self) {
        unsafe { (self.run_callbacks)() }
    }

    pub fn shutdown(&self) {
        unsafe { (self.shutdown)() }
    }
}
