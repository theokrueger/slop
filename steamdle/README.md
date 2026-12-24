# steamdle

A Rust TUI that lists your installed Steam games and lets you pick one to show as
**currently playing** — without launching it.

It works with the Steam client you already have running: no account name, no password, no
refresh token, no second Steam connection.

```
 steamdle · 55/55 games · playing: Counter-Strike 2
      APPID  GAME                                                            SIZE  LAST PLAYED
▶       730  Counter-Strike 2                                               66.3 GB   2026-12-22
    2379780  Balatro                                                        63.6 MB   2026-11-17
     620980  Beat Saber                                                      1.7 GB   2026-09-28
       4000  Garry's Mod                                                     6.7 GB   2026-06-07
     546560  Half-Life: Alyx                                                68.1 GB   2026-09-28
        440  Team Fortress 2                                               30.2 GB   2026-12-23
     438100  VRChat                                                         1.1 GB   2026-09-28

 Counter-Strike 2 is shown as in-game to your friends
 ↑↓/jk move · enter play · s stop · / filter · r reload · q quit
```

## How it works

Steam never lets a game log in by itself. A game loads the Steamworks API
(`libsteam_api.so`), reads its own AppID from `steam_appid.txt` and calls `SteamAPI_Init()`;
the *running* Steam client sees the process, marks that app as running and tells your friends
you're in-game. When the process exits, the status goes away.

steamdle does exactly that, which is the same thing `steam -applaunch` would end up doing —
minus the game:

1. The picker spawns a small helper (itself, with `--hold <appid>`).
2. The helper writes `steam_appid.txt` into a temp dir, loads a `libsteam_api.so` from your
   Steam installation (Proton builds first, then the games' own copies) and calls
   `SteamAPI_Init()`.
3. Steam logs `Adding process <pid> for gameID <appid>` — you are now in-game.
4. When you press `s`, pick another game, quit, or the picker is killed, the helper shuts
   down and Steam logs `Removing process ...`.

Playtime can tick up while you're "playing", and Steam's game recording may briefly react —
it is, as far as Steam is concerned, a real launch.

## Build & run

```sh
cargo build --release
./target/release/steamdle

# or
cargo install --path .
steamdle
```

Rust 1.85+ (edition 2024). Dependencies: `ratatui` + `crossterm` for the UI, `libloading`
for the Steamworks library. No async runtime.

## Usage

```sh
steamdle                      # interactive picker (default)
steamdle --list               # print installed games and exit
steamdle --list --all         # ... including Proton/runtimes/SteamVR
steamdle --list --json        # machine readable
steamdle --play 440           # mark a game as played, stays until Ctrl+C
steamdle --play counter       # ... by (partial) name; must be unambiguous
steamdle --dry-run            # try the UI without touching Steam
```

### Picker keys

| key | action |
| --- | --- |
| `↑` `↓` / `j` `k` | move |
| `enter` | show yourself as playing the selected game |
| `s` | stop playing (clear the status) |
| `/` | filter by name or AppID, `enter` accepts, `esc` cancels |
| `r` | re-scan the library folders |
| `q` / `Ctrl+C` | quit (clears your in-game status) |

## Good to know

- **Steam has to be running.** If it isn't, steamdle says so instead of doing anything weird.
- **The status lasts as long as the program runs** — Steam drops it when the helper exits,
  which also happens if you press "Stop" in the Steam client itself. Keep steamdle in
  `tmux`/`screen` or `nohup steamdle --play 440 &` if you want it to stick around.
- Picking another game simply replaces the helper, so switching is instant.
- Only fully installed games are listed; Proton builds, Steam Linux Runtimes, SteamVR and
  friends are hidden unless you pass `--all`.
- Games on other drives are found through `steamapps/libraryfolders.vdf`. Override the Steam
  folder with `--steam-dir <path>` or `$STEAM_DIR`.
- The Steamworks library is located automatically; pick one explicitly with
  `--api-lib <path>` or `$STEAMDL_API_LIB` if you have an unusual setup.

## Layout

```
src/main.rs      CLI: args, --list/--play, the picker loop
src/tui.rs       the ratatui app: state, key handling, drawing
src/presence.rs  spawning/stopping the helper process that holds the in-game status
src/steamapi.rs  locating and loading the Steamworks API (libsteam_api.so)
src/library.rs   finds Steam, reads libraryfolders.vdf + appmanifest_*.acf
src/vdf.rs       small text-KeyValues parser
src/signals.rs   SIGINT/SIGTERM flag, so the terminal is restored properly
```

## Tests

```sh
cargo test
```
