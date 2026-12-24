//! steamdle — pick an installed Steam game and show yourself as playing it, without
//! launching it. Works with the Steam client you already have running.

mod library;
mod presence;
mod signals;
mod steamapi;
mod tui;
mod vdf;

use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use ratatui::crossterm::event::{self, Event, KeyEventKind};

use library::InstalledApp;
use presence::Presence;
use tui::App;

const USAGE: &str = "\
steamdle — show yourself as in-game in any installed Steam game

Usage:
  steamdle                     full-screen picker (default)
  steamdle --list              print installed games and exit
  steamdle --play <appid|name> mark a game as being played until Ctrl+C

Options:
  -l, --list             list installed games
      --json             print the list as JSON (implies --list)
  -a, --all              include tools/runtimes (Proton, Steam Linux Runtime, SteamVR, ...)
  -p, --play <game>      AppID or (part of) a game name
  -n, --dry-run          don't register anything with Steam (just try out the UI)
      --steam-dir <dir>  Steam installation (default: auto-detected)
      --api-lib <path>   libsteam_api.so to use (default: found automatically)
  -h, --help             show this help
  -v, --version          show version

Inside the picker:
  ↑/↓ or j/k   move            enter   show yourself as playing that game
  /            filter          s       stop playing
  r            reload list     q       quit (also clears your in-game status)

steamdle talks to the Steam client that is already running on this machine, the same way a
game does: it loads the Steamworks API and registers itself as the selected app. No Steam
account, password or second login is involved. Your friends see you as in-game while it runs.
";

#[derive(Default)]
struct Args {
    list: bool,
    json: bool,
    all: bool,
    play: Option<String>,
    hold: Option<u32>,
    dry_run: bool,
    api_lib: Option<PathBuf>,
    steam_dir: Option<PathBuf>,
    help: bool,
    version: bool,
}

fn parse_args() -> Result<Args> {
    let mut args = Args::default();
    let mut argv = std::env::args().skip(1);

    while let Some(arg) = argv.next() {
        let mut value = |name: &str| -> Result<String> {
            argv.next().with_context(|| format!("{name} needs a value"))
        };
        match arg.as_str() {
            "-l" | "--list" => args.list = true,
            "--json" => args.json = true,
            "-a" | "--all" => args.all = true,
            "-n" | "--dry-run" => args.dry_run = true,
            "-h" | "--help" => args.help = true,
            "-v" | "--version" => args.version = true,
            "--steam-dir" => args.steam_dir = Some(PathBuf::from(value(&arg)?)),
            "--api-lib" => args.api_lib = Some(PathBuf::from(value(&arg)?)),
            "-p" | "--play" => args.play = Some(value(&arg)?),
            // Internal: the helper process that holds the in-game status.
            "--hold" => args.hold = Some(value(&arg)?.parse().context("--hold wants an AppID")?),
            other => {
                if let Some(v) = other.strip_prefix("--play=") {
                    args.play = Some(v.to_string());
                } else if let Some(v) = other.strip_prefix("--steam-dir=") {
                    args.steam_dir = Some(PathBuf::from(v));
                } else if let Some(v) = other.strip_prefix("--api-lib=") {
                    args.api_lib = Some(PathBuf::from(v));
                } else if let Some(v) = other.strip_prefix("--hold=") {
                    args.hold = Some(v.parse().context("--hold wants an AppID")?);
                } else {
                    bail!("unknown option {other}\n\nTry: steamdle --help");
                }
            }
        }
    }
    Ok(args)
}

fn print_list(apps: &[InstalledApp], as_json: bool) -> Result<()> {
    let stdout = std::io::stdout();
    let mut out = stdout.lock();

    if as_json {
        #[derive(serde::Serialize)]
        #[serde(rename_all = "camelCase")]
        struct JsonApp<'a> {
            appid: u32,
            name: &'a str,
            size_bytes: u64,
            last_played: Option<u64>,
            library: String,
            tool: bool,
        }

        let json: Vec<JsonApp> = apps
            .iter()
            .map(|app| JsonApp {
                appid: app.appid,
                name: &app.name,
                size_bytes: app.size_bytes,
                last_played: app.last_played,
                library: app.library.display().to_string(),
                tool: app.is_tool,
            })
            .collect();
        writeln!(out, "{}", serde_json::to_string_pretty(&json)?)?;
        return Ok(());
    }

    if apps.is_empty() {
        writeln!(out, "No installed games found.")?;
        return Ok(());
    }

    let name_width = apps
        .iter()
        .map(|app| app.name.chars().count())
        .max()
        .unwrap_or(0)
        .clamp(4, 48);
    writeln!(
        out,
        "  {:>7}  {:<name_width$}  {:>9}  {:>11}",
        "APPID",
        "GAME",
        "SIZE",
        "LAST PLAYED",
        name_width = name_width
    )?;
    for app in apps {
        let name: String = app.name.chars().take(name_width).collect();
        writeln!(
            out,
            "  {:>7}  {:<name_width$}  {:>9}  {:>11}",
            app.appid,
            name,
            library::format_size(app.size_bytes),
            library::format_date(app.last_played.unwrap_or(0)),
            name_width = name_width
        )?;
    }
    writeln!(
        out,
        "\n{} game{}",
        apps.len(),
        if apps.len() == 1 { "" } else { "s" }
    )?;
    Ok(())
}

fn resolve_app<'a>(apps: &'a [InstalledApp], query: &str) -> Result<&'a InstalledApp> {
    let query = query.trim();
    if let Ok(appid) = query.parse::<u32>()
        && let Some(app) = apps.iter().find(|app| app.appid == appid)
    {
        return Ok(app);
    }

    let lower = query.to_lowercase();
    if let Some(app) = apps.iter().find(|app| app.name.to_lowercase() == lower) {
        return Ok(app);
    }

    let matches: Vec<&InstalledApp> = apps
        .iter()
        .filter(|app| app.name.to_lowercase().contains(&lower))
        .collect();
    match matches.len() {
        1 => Ok(matches[0]),
        0 => bail!("no installed game matches \"{query}\". Try: steamdle --list"),
        _ => {
            let list: Vec<String> = matches
                .iter()
                .take(8)
                .map(|app| format!("  {:>7}  {}", app.appid, app.name))
                .collect();
            bail!(
                "\"{query}\" matches several games:\n{}\nUse the AppID or a longer name.",
                list.join("\n")
            );
        }
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(err) => {
            // `steamdle --list | head` should not print an error.
            if let Some(io_err) = err.root_cause().downcast_ref::<std::io::Error>()
                && io_err.kind() == std::io::ErrorKind::BrokenPipe
            {
                return ExitCode::SUCCESS;
            }
            eprintln!("steamdle: {err:#}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode> {
    let args = parse_args()?;

    if args.help {
        print!("{USAGE}");
        return Ok(ExitCode::SUCCESS);
    }
    if args.version {
        println!("steamdle {}", env!("CARGO_PKG_VERSION"));
        return Ok(ExitCode::SUCCESS);
    }

    // Internal helper mode: hold an in-game status for the parent picker.
    if let Some(appid) = args.hold {
        return Ok(presence::hold_main(appid, args.api_lib));
    }

    let steam_root = library::find_steam_root(args.steam_dir.as_deref()).context(
        "could not find a Steam installation.\nPass --steam-dir <path> (the folder containing steamapps/) or set $STEAM_DIR.",
    )?;
    let apps = library::installed_apps(&steam_root, args.all);

    if args.list || args.json {
        print_list(&apps, args.json)?;
        return Ok(ExitCode::SUCCESS);
    }

    if apps.is_empty() {
        bail!("no installed games found in {}", steam_root.display());
    }

    if args.play.is_none() && !std::io::stdin().is_terminal() {
        bail!("the picker needs a terminal. Use --list or --play <game> instead.");
    }

    let target = match &args.play {
        Some(query) => Some(resolve_app(&apps, query)?.clone()),
        None => None,
    };

    signals::install();
    let presence = Presence::new(steam_root.clone(), args.api_lib.clone(), args.dry_run);

    match target {
        Some(app) => run_play(app, presence),
        None => run_picker(apps, steam_root, args.all, args.dry_run, presence),
    }
}

/// `--play <game>`: mark it as played and sit there until Ctrl+C.
fn run_play(app: InstalledApp, mut presence: Presence) -> Result<ExitCode> {
    presence.play(app.appid)?;

    println!(
        "\nShowing you as in-game in {} (app {}).",
        app.name, app.appid
    );
    println!("Keep this running; press Ctrl+C to stop.\n");

    let mut exit = ExitCode::SUCCESS;
    while !signals::stop_requested() {
        std::thread::sleep(Duration::from_millis(100));
        if let Some((_, note)) = presence.poll() {
            eprintln!(
                "steamdle: Steam closed {}{}",
                app.name,
                if note.is_empty() {
                    String::new()
                } else {
                    format!(" ({note})")
                }
            );
            exit = ExitCode::FAILURE;
            break;
        }
    }

    presence.stop();
    if exit == ExitCode::SUCCESS {
        println!("\nStopped playing {}.", app.name);
    }
    Ok(exit)
}

/// The interactive picker.
fn run_picker(
    apps: Vec<InstalledApp>,
    steam_root: PathBuf,
    include_tools: bool,
    dry_run: bool,
    presence: Presence,
) -> Result<ExitCode> {
    let mut terminal = ratatui::init();
    let mut app = App::new(apps, steam_root, include_tools, dry_run, presence);

    let outcome: Result<()> = loop {
        terminal.draw(|frame| app.draw(frame))?;
        if app.should_quit || signals::stop_requested() {
            break Ok(());
        }

        if event::poll(Duration::from_millis(100))? {
            match event::read()? {
                Event::Key(key) if key.kind == KeyEventKind::Press => app.on_key(key),
                _ => {}
            }
        }
        app.tick();
    };

    let playing = app.playing_name().map(str::to_string);
    ratatui::restore();

    outcome?;
    if let Some(name) = playing {
        println!("Stopped playing {name}. You're no longer shown as in-game.");
    }
    Ok(ExitCode::SUCCESS)
}
