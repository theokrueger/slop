//! Keeps an app registered with the local Steam client as "playing".
//!
//! The Steamworks API remembers the app ID it was initialised with for the lifetime of the
//! process, so switching games means starting a fresh process. That is what the `--hold`
//! helper mode is: a process that says "app N is running" to the running Steam client and
//! sits there until the picker goes away (stdin closes) or it is asked to stop.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, ExitCode, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, bail};

use crate::signals;
use crate::steamapi::{self, SteamApi};

const READY_TIMEOUT: Duration = Duration::from_secs(15);

enum Started {
    Running(Holder),
    /// The candidate library could not be used (wrong architecture, not the Steamworks API).
    LoadFailed(String),
    /// The library worked, but Steam said no (or isn't running).
    Refused(String),
}

struct Holder {
    child: Child,
    /// Closing this makes the helper shut down.
    stdin: Option<ChildStdin>,
    stderr: Arc<Mutex<String>>,
}

impl Holder {
    fn spawn(exe: &Path, api_lib: &Path, appid: u32) -> Started {
        let mut child = match Command::new(exe)
            .arg("--hold")
            .arg(appid.to_string())
            .arg("--api-lib")
            .arg(api_lib)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                return Started::Refused(format!("couldn't start the helper process: {err}"));
            }
        };

        let stdin = child.stdin.take();
        let stdout = child.stdout.take().expect("piped stdout");
        let stderr = child.stderr.take().expect("piped stderr");

        let stderr_text = Arc::new(Mutex::new(String::new()));
        {
            let sink = Arc::clone(&stderr_text);
            thread::spawn(move || {
                let mut text = String::new();
                let _ = BufReader::new(stderr).read_to_string(&mut text);
                if let Ok(mut slot) = sink.lock() {
                    *slot = text;
                }
            });
        }

        // The helper prints exactly one line ("ready") once Steam has accepted it.
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            let mut line = String::new();
            let _ = BufReader::new(stdout).read_line(&mut line);
            let _ = tx.send(line);
        });

        match rx.recv_timeout(READY_TIMEOUT) {
            Ok(line) if line.trim() == "ready" => Started::Running(Holder {
                child,
                stdin,
                stderr: stderr_text,
            }),
            Ok(_) => {
                // The helper exited before it was ready; its exit code says why.
                let status = child.wait().map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
                // Give the stderr reader a moment to finish.
                thread::sleep(Duration::from_millis(50));
                let text = stderr_message(&stderr_text);
                if status == steamapi::EXIT_LOAD_FAILED {
                    Started::LoadFailed(text)
                } else {
                    Started::Refused(text)
                }
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                Started::Refused("the helper process did not answer in time".to_string())
            }
        }
    }

    fn stop(&mut self) {
        // Closing stdin is the polite request; the helper calls SteamAPI_Shutdown and exits.
        self.stdin.take();
        for _ in 0..40 {
            match self.child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => thread::sleep(Duration::from_millis(50)),
                Err(_) => break,
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn stderr_message(stderr: &Arc<Mutex<String>>) -> String {
    let text = stderr.lock().map(|slot| slot.clone()).unwrap_or_default();
    let trimmed = text.trim();
    if trimmed.is_empty() {
        "the Steam helper exited unexpectedly".to_string()
    } else {
        trimmed.lines().last().unwrap_or(trimmed).to_string()
    }
}

/// What the picker (or `--play`) uses to mark games as being played.
pub struct Presence {
    steam_root: PathBuf,
    api_lib: Option<PathBuf>,
    dry_run: bool,
    appid: Option<u32>,
    holder: Option<Holder>,
}

impl Presence {
    pub fn new(steam_root: PathBuf, api_lib: Option<PathBuf>, dry_run: bool) -> Self {
        Presence {
            steam_root,
            api_lib,
            dry_run,
            appid: None,
            holder: None,
        }
    }

    /// The app we are currently telling Steam we are playing.
    pub fn playing(&self) -> Option<u32> {
        self.appid
    }

    /// Mark `appid` as being played. Replaces whatever was playing before.
    pub fn play(&mut self, appid: u32) -> Result<()> {
        self.stop();

        if self.dry_run {
            self.appid = Some(appid);
            return Ok(());
        }

        let exe = std::env::current_exe().context("finding our own executable")?;
        let candidates =
            steamapi::api_library_candidates(&self.steam_root, self.api_lib.as_deref());
        if candidates.is_empty() {
            bail!(
                "couldn't find a Steamworks library (libsteam_api.so) to talk to the Steam client.\n\
                 Install a Proton runtime or point STEAMDL_API_LIB at a 64-bit libsteam_api.so."
            );
        }

        let mut refusal = None;
        let mut load_error = None;
        for candidate in candidates {
            match Holder::spawn(&exe, &candidate, appid) {
                Started::Running(holder) => {
                    self.holder = Some(holder);
                    self.appid = Some(appid);
                    return Ok(());
                }
                Started::Refused(message) => {
                    // The first library that loads is the one to use; don't try the rest.
                    refusal = Some(message);
                    break;
                }
                Started::LoadFailed(message) => {
                    // e.g. a 32-bit copy shipped by some game - try the next candidate
                    load_error = Some(message);
                }
            }
        }

        Err(anyhow!(refusal.or(load_error).unwrap_or_else(|| {
            "couldn't talk to the Steam client".to_string()
        })))
    }

    /// Stop being in-game.
    pub fn stop(&mut self) {
        if let Some(mut holder) = self.holder.take() {
            holder.stop();
        }
        self.appid = None;
    }

    /// Did the helper go away on its own (Steam closed it, crash, ...)?
    /// Returns the app ID that stopped being played plus anything it printed on the way out.
    pub fn poll(&mut self) -> Option<(u32, String)> {
        let exited = match self.holder.as_mut() {
            Some(holder) => matches!(holder.child.try_wait(), Ok(Some(_))),
            None => false,
        };
        if exited {
            let note = self
                .holder
                .take()
                .map(|holder| stderr_message(&holder.stderr))
                .unwrap_or_default();
            let appid = self.appid.take()?;
            return Some((appid, note));
        }
        None
    }
}

impl Drop for Presence {
    fn drop(&mut self) {
        self.stop();
    }
}

/// Entry point for the `--hold <appid>` helper process.
///
/// Loads the Steamworks API, tells the running Steam client that this process is the game,
/// then idles until stdin is closed (parent exited) or a signal arrives.
pub fn hold_main(appid: u32, api_lib: Option<PathBuf>) -> ExitCode {
    let Some(api_lib) = api_lib else {
        eprintln!("no Steamworks library given (--api-lib)");
        return ExitCode::from(steamapi::EXIT_LOAD_FAILED as u8);
    };

    // The API reads the app ID from `steam_appid.txt` in the working directory.
    let workdir = std::env::temp_dir().join(format!("steamdle-hold-{}", std::process::id()));
    if let Err(err) = setup_appid_file(&workdir, appid) {
        eprintln!("couldn't prepare {}: {err}", workdir.display());
        return ExitCode::from(steamapi::EXIT_SETUP_FAILED as u8);
    }
    if let Err(err) = std::env::set_current_dir(&workdir) {
        eprintln!("couldn't switch to {}: {err}", workdir.display());
        return ExitCode::from(steamapi::EXIT_SETUP_FAILED as u8);
    }

    let api = match SteamApi::load(&api_lib) {
        Ok(api) => api,
        Err(err) => {
            eprintln!("{err:#}");
            let _ = std::fs::remove_dir_all(&workdir);
            return ExitCode::from(steamapi::EXIT_LOAD_FAILED as u8);
        }
    };

    if !api.is_steam_running() {
        eprintln!("Steam is not running");
        let _ = std::fs::remove_dir_all(&workdir);
        return ExitCode::from(steamapi::EXIT_STEAM_NOT_RUNNING as u8);
    }

    if !api.init() {
        eprintln!(
            "Steam refused to start app {appid} (is it installed and owned by the logged in account?)"
        );
        let _ = std::fs::remove_dir_all(&workdir);
        return ExitCode::from(steamapi::EXIT_INIT_FAILED as u8);
    }

    // Tell the parent we're registered with Steam.
    println!("ready");
    let _ = std::io::stdout().flush();

    signals::install();
    let closed = Arc::new(AtomicBool::new(false));
    {
        let closed = Arc::clone(&closed);
        thread::spawn(move || {
            // Returns once the parent closes the pipe (or dies).
            let mut buffer = [0u8; 64];
            let mut stdin = std::io::stdin();
            while matches!(stdin.read(&mut buffer), Ok(n) if n > 0) {}
            closed.store(true, Ordering::SeqCst);
        });
    }

    while !closed.load(Ordering::SeqCst) && !signals::stop_requested() {
        api.run_callbacks();
        thread::sleep(Duration::from_millis(100));
    }

    api.shutdown();
    let _ = std::fs::remove_dir_all(&workdir);
    ExitCode::SUCCESS
}

fn setup_appid_file(dir: &Path, appid: u32) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    std::fs::write(dir.join("steam_appid.txt"), format!("{appid}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn dry_run_remembers_what_it_was_asked_to_play() {
        let mut presence = Presence::new(PathBuf::from("/nonexistent"), None, true);
        assert_eq!(presence.playing(), None);

        presence.play(440).unwrap();
        assert_eq!(presence.playing(), Some(440));
        assert!(presence.poll().is_none());

        presence.play(730).unwrap(); // switching games
        assert_eq!(presence.playing(), Some(730));

        presence.stop();
        assert_eq!(presence.playing(), None);
    }

    #[test]
    fn finds_steamworks_libraries_in_proton_builds_and_games() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("Steam");
        let game_lib = base.path().join("games");

        let touch = |path: PathBuf| {
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, b"not really an ELF").unwrap();
        };

        touch(root.join("compatibilitytools.d/GE-Proton9-26/files/lib64/libsteam_api.so"));
        touch(root.join("steamapps/common/Team Fortress 2/bin/linux64/libsteam_api.so"));
        touch(game_lib.join("steamapps/common/Balatro/linux64/libsteam_api.so"));

        fs::create_dir_all(root.join("steamapps")).unwrap();
        fs::write(
            root.join("steamapps/libraryfolders.vdf"),
            format!(
                "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n}}\n",
                root.display(),
                game_lib.display()
            ),
        )
        .unwrap();

        let candidates = steamapi::api_library_candidates(&root, None);
        let names: Vec<String> = candidates
            .iter()
            .map(|path| {
                path.strip_prefix(base.path())
                    .unwrap()
                    .display()
                    .to_string()
            })
            .collect();

        assert!(
            names.iter().any(|name| name.contains("GE-Proton9-26")),
            "{names:?}"
        );
        assert!(
            names
                .iter()
                .any(|name| name.contains("Team Fortress 2/bin/linux64")),
            "{names:?}"
        );
        assert!(
            names.iter().any(|name| name.contains("Balatro/linux64")),
            "{names:?}"
        );
        // Proton builds come first so a game's copy is only a fallback.
        assert!(names[0].contains("GE-Proton"), "{names:?}");

        // An explicit --api-lib wins.
        let explicit = base.path().join("custom.so");
        touch(explicit.clone());
        let with_extra = steamapi::api_library_candidates(&root, Some(&explicit));
        assert_eq!(with_extra[0], explicit);
    }

    #[test]
    fn missing_library_is_reported_not_panicked() {
        let base = tempfile::tempdir().unwrap();
        let mut presence =
            Presence::new(base.path().to_path_buf(), None, false /* for real */);
        let err = presence.play(440).unwrap_err().to_string();
        assert!(err.contains("libsteam_api.so"), "unexpected error: {err}");
        assert_eq!(presence.playing(), None);
    }
}
