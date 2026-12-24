//! Finding the Steam installation and the games installed in it.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

use crate::vdf::{self, Vdf};

/// Apps that live in `steamapps/` but are not really games.
const TOOL_APPIDS: &[u32] = &[
    228980,  // Steamworks Common Redistributables
    250820,  // SteamVR
    3086180, // Proton Voice Files
    4690330, // Legacy Steam Runtime
    1070560, // Steam Linux Runtime 1.0 (scout)
    1161040, // Proton BattlEye Runtime
    1391110, // Steam Linux Runtime 2.0 (soldier)
    1628350, // Steam Linux Runtime 3.0 (sniper)
    2180100, // Proton Hotfix
    2805730, // Proton 9.0
    3658110, // Proton 10.0
    4183110, // Steam Linux Runtime 4.0
    1887720, // Proton 7.0
    1493710, // Proton Experimental
    1826330, // Proton EasyAntiCheat Runtime
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledApp {
    pub appid: u32,
    pub name: String,
    pub size_bytes: u64,
    pub last_played: Option<u64>,
    pub library: PathBuf,
    pub is_tool: bool,
}

/// Does this app look like a runtime/tool rather than a game?
pub fn is_tool(name: &str, appid: u32) -> bool {
    if TOOL_APPIDS.contains(&appid) {
        return true;
    }
    let lower = name.to_ascii_lowercase();
    let prefixes = [
        "steam linux runtime",
        "legacy steam runtime",
        "steamworks common redistributables",
        "steamvr",
        "steam play",
    ];
    if prefixes.iter().any(|p| lower.starts_with(p)) {
        return true;
    }
    if let Some(rest) = lower.strip_prefix("proton ") {
        return rest.starts_with("experimental")
            || rest.starts_with("hotfix")
            || rest.starts_with("next")
            || rest.starts_with("voice files")
            || rest.starts_with("battleye")
            || rest.starts_with("easyanticheat")
            || rest.chars().next().is_some_and(|c| c.is_ascii_digit());
    }
    false
}

/// Locate the Steam installation (the folder that contains `steamapps/`).
pub fn find_steam_root(explicit: Option<&Path>) -> Option<PathBuf> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(dir) = explicit {
        candidates.push(dir.to_path_buf());
    }
    if let Ok(dir) = std::env::var("STEAM_DIR")
        && !dir.is_empty()
    {
        candidates.push(PathBuf::from(dir));
    }
    if cfg!(target_os = "windows") {
        candidates.push(PathBuf::from(r"C:\Program Files (x86)\Steam"));
        candidates.push(PathBuf::from(r"C:\Program Files\Steam"));
    } else if cfg!(target_os = "macos")
        && let Some(home) = dirs::home_dir()
    {
        candidates.push(home.join("Library/Application Support/Steam"));
    }
    if let Some(home) = dirs::home_dir() {
        candidates.push(home.join(".steam/steam"));
        candidates.push(home.join(".steam/root"));
        candidates.push(home.join(".local/share/Steam"));
        candidates.push(home.join(".var/app/com.valvesoftware.Steam/.local/share/Steam"));
        candidates.push(home.join(".steam/debian-installation"));
    }

    candidates
        .into_iter()
        .find(|dir| dir.join("steamapps").join("libraryfolders.vdf").is_file())
        .map(|dir| fs::canonicalize(&dir).unwrap_or(dir))
}

/// Every library folder: the main installation plus any extra ones.
pub fn library_paths(steam_root: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = vec![steam_root.to_path_buf()];

    let libraryfolders = steam_root.join("steamapps").join("libraryfolders.vdf");
    if let Ok(text) = fs::read_to_string(&libraryfolders) {
        let parsed = vdf::parse(&text);
        if let Some(folders) = parsed.get("libraryfolders").and_then(Vdf::entries) {
            for value in folders.values() {
                match value {
                    // Old format: "1" "/path/to/library"
                    Vdf::Str(path) => found.push(PathBuf::from(path)),
                    Vdf::Block(_) => {
                        if let Some(path) = value.get("path").and_then(Vdf::as_str) {
                            found.push(PathBuf::from(path));
                        }
                    }
                }
            }
        }
    }

    // ~/.steam/steam is usually a symlink, so de-dupe on the canonical path.
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for path in found {
        let canonical = fs::canonicalize(&path).unwrap_or_else(|_| path.clone());
        if seen.insert(canonical.clone()) {
            unique.push(canonical);
        }
    }
    unique
}

/// All installed apps, newest-friendly sorted by name.
pub fn installed_apps(steam_root: &Path, include_tools: bool) -> Vec<InstalledApp> {
    let mut apps: Vec<InstalledApp> = Vec::new();
    let mut seen: HashSet<u32> = HashSet::new();

    for library in library_paths(steam_root) {
        let steamapps = library.join("steamapps");
        let Ok(entries) = fs::read_dir(&steamapps) else {
            continue;
        };

        for entry in entries.flatten() {
            let file_name = entry.file_name();
            let file_name = file_name.to_string_lossy();
            let Some(appid_from_name) = file_name
                .strip_prefix("appmanifest_")
                .and_then(|rest| rest.strip_suffix(".acf"))
                .and_then(|digits| digits.parse::<u32>().ok())
            else {
                continue;
            };

            let Ok(text) = fs::read_to_string(entry.path()) else {
                continue;
            };
            let parsed = vdf::parse(&text);
            let Some(state) = parsed.get("AppState") else {
                continue;
            };

            let appid = state
                .get("appid")
                .and_then(Vdf::as_u64)
                .map(|v| v as u32)
                .unwrap_or(appid_from_name);
            if !seen.insert(appid) {
                continue;
            }

            let name = state
                .get("name")
                .and_then(Vdf::as_str)
                .unwrap_or_default()
                .trim()
                .to_string();
            if name.is_empty() {
                continue;
            }

            // StateFlags bit 4 (0x4) = fully installed.
            let state_flags = state.get("StateFlags").and_then(Vdf::as_u64).unwrap_or(0);
            if state_flags & 4 == 0 {
                continue;
            }

            let mut size_bytes = state.get("SizeOnDisk").and_then(Vdf::as_u64).unwrap_or(0);
            if size_bytes == 0 {
                // Older manifests have no SizeOnDisk; add up the installed depots.
                if let Some(depots) = state.get("InstalledDepots").and_then(Vdf::entries) {
                    size_bytes = depots
                        .values()
                        .filter_map(|depot| depot.get("size").and_then(Vdf::as_u64))
                        .sum();
                }
            }

            apps.push(InstalledApp {
                appid,
                is_tool: is_tool(&name, appid),
                name,
                size_bytes,
                last_played: state
                    .get("LastPlayed")
                    .and_then(Vdf::as_u64)
                    .filter(|v| *v > 0),
                library: library.clone(),
            });
        }
    }

    apps.retain(|app| include_tools || !app.is_tool);
    apps.sort_by(|a, b| {
        a.name
            .to_lowercase()
            .cmp(&b.name.to_lowercase())
            .then(a.appid.cmp(&b.appid))
    });
    apps
}

/// "63.6 MB", "1.2 GB", ... or "—" when the size is unknown.
pub fn format_size(bytes: u64) -> String {
    if bytes == 0 {
        return "—".to_string();
    }
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 || value >= 100.0 {
        format!("{:.0} {}", value, UNITS[unit])
    } else {
        format!("{:.1} {}", value, UNITS[unit])
    }
}

/// Unix seconds -> "YYYY-MM-DD" in local time, or "—" when unknown.
pub fn format_date(unix_seconds: u64) -> String {
    if unix_seconds == 0 {
        return "—".to_string();
    }
    match chrono::DateTime::from_timestamp(unix_seconds as i64, 0) {
        Some(utc) => utc
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d")
            .to_string(),
        None => "—".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_manifest(dir: &Path, appid: u32, fields: &[(&str, &str)]) {
        fs::create_dir_all(dir).unwrap();
        let mut body = String::from("\"AppState\"\n{\n");
        for (key, value) in fields {
            body.push_str(&format!("\t\"{key}\"\t\t\"{value}\"\n"));
        }
        body.push_str("}\n");
        fs::write(dir.join(format!("appmanifest_{appid}.acf")), body).unwrap();
    }

    #[test]
    fn is_tool_recognises_runtimes_and_proton_builds() {
        assert!(is_tool("Steam Linux Runtime 3.0 (sniper)", 1));
        assert!(is_tool("Proton 10.0", 1));
        assert!(is_tool("Proton Experimental", 1));
        assert!(is_tool("Proton EasyAntiCheat Runtime", 1));
        assert!(is_tool("SteamVR", 1));
        assert!(is_tool("whatever", 250820)); // known tool appid
        assert!(!is_tool("Proton Bus Simulator", 1)); // a real game
        assert!(!is_tool("Balatro", 2379780));
    }

    #[test]
    fn reads_every_library_and_skips_tools_and_incomplete_installs() {
        let base = tempfile::tempdir().unwrap();
        let main = base.path().join("Steam");
        let second = base.path().join("games");
        fs::create_dir_all(main.join("steamapps")).unwrap();
        fs::write(
            main.join("steamapps/libraryfolders.vdf"),
            format!(
                "\"libraryfolders\"\n{{\n\t\"0\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t}}\n\t\"1\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n\t\t\"apps\"\n\t\t{{\n\t\t\t\"440\"\t\t\"1\"\n\t\t}}\n\t}}\n}}\n",
                main.display(),
                second.display()
            ),
        )
        .unwrap();

        write_manifest(
            &main.join("steamapps"),
            228980,
            &[
                ("name", "Steamworks Common Redistributables"),
                ("StateFlags", "4"),
                ("SizeOnDisk", "10"),
            ],
        );
        write_manifest(
            &main.join("steamapps"),
            730,
            &[
                ("name", "Counter-Strike 2"),
                ("StateFlags", "4"),
                ("SizeOnDisk", "100"),
                ("LastPlayed", "1700000000"),
            ],
        );
        write_manifest(
            &main.join("steamapps"),
            292730,
            &[
                ("name", "Half Installed Game"),
                ("StateFlags", "2"),
                ("SizeOnDisk", "5"),
            ],
        );
        write_manifest(
            &second.join("steamapps"),
            440,
            &[
                ("name", "Team Fortress 2"),
                ("StateFlags", "4"),
                ("SizeOnDisk", "50"),
            ],
        );
        write_manifest(
            &second.join("steamapps"),
            999,
            &[("name", ""), ("StateFlags", "4")],
        );

        let root = find_steam_root(Some(&main)).expect("steam root");
        assert_eq!(root, fs::canonicalize(&main).unwrap());
        assert_eq!(library_paths(&root).len(), 2);

        let games = installed_apps(&root, false);
        assert_eq!(
            games.iter().map(|g| g.appid).collect::<Vec<_>>(),
            vec![730, 440]
        );
        let cs2 = games.iter().find(|g| g.appid == 730).unwrap();
        assert_eq!(cs2.name, "Counter-Strike 2");
        assert_eq!(cs2.size_bytes, 100);
        assert_eq!(cs2.last_played, Some(1_700_000_000));
        assert_eq!(cs2.library, fs::canonicalize(&main).unwrap());
        assert!(!cs2.is_tool);

        let all = installed_apps(&root, true);
        assert_eq!(all.len(), 3);
        assert!(all.iter().any(|g| g.appid == 228980 && g.is_tool));
        assert!(
            !all.iter().any(|g| g.appid == 292730),
            "not fully installed -> hidden"
        );
    }

    #[test]
    fn falls_back_to_depot_sizes_when_size_on_disk_is_missing() {
        let base = tempfile::tempdir().unwrap();
        let root = base.path().join("Steam");
        fs::create_dir_all(root.join("steamapps")).unwrap();
        fs::write(
            root.join("steamapps/libraryfolders.vdf"),
            "\"libraryfolders\"\n{\n}\n",
        )
        .unwrap();
        fs::write(
            root.join("steamapps/appmanifest_620.acf"),
            "\"AppState\"\n{\n\t\"appid\"\t\t\"620\"\n\t\"name\"\t\t\"Portal 2\"\n\t\"StateFlags\"\t\t\"4\"\n\t\"InstalledDepots\"\n\t{\n\t\t\"621\"\n\t\t{\n\t\t\t\"size\"\t\t\"500\"\n\t\t}\n\t\t\"622\"\n\t\t{\n\t\t\t\"size\"\t\t\"700\"\n\t\t}\n\t}\n}\n",
        )
        .unwrap();

        let apps = installed_apps(&root, false);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].size_bytes, 1200);
    }

    #[test]
    fn formats_sizes_and_dates() {
        assert_eq!(format_size(0), "—");
        assert_eq!(format_size(66_662_933), "63.6 MB");
        assert_eq!(format_size(32_470_831_241), "30.2 GB");
        assert_eq!(format_date(0), "—");
        // Local-time rendering of 2023-11-14T22:13:20Z is either the 14th or 15th depending on TZ.
        let formatted = format_date(1_700_000_000);
        assert!(
            formatted == "2023-11-14" || formatted == "2023-11-15",
            "got {formatted}"
        );
    }

    #[test]
    fn explicit_path_wins_over_autodetection() {
        let base = tempfile::tempdir().unwrap();
        fs::create_dir_all(base.path().join("steamapps")).unwrap();
        fs::write(base.path().join("steamapps/libraryfolders.vdf"), "").unwrap();
        let root = find_steam_root(Some(base.path())).expect("explicit steam root");
        assert_eq!(root, fs::canonicalize(base.path()).unwrap());
    }

    #[test]
    fn reads_the_real_steam_install_on_this_machine_if_there_is_one() {
        let Some(root) = find_steam_root(None) else {
            return;
        };
        let apps = installed_apps(&root, false);
        assert!(apps.iter().all(|app| app.appid > 0 && !app.name.is_empty()));
        let mut sorted = apps.clone();
        sorted.sort_by_key(|a| a.name.to_lowercase());
        assert_eq!(apps, sorted, "apps come back sorted by name");
    }
}
