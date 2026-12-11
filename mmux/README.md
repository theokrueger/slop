# mmux

A persistent, tmux-like TUI multiplexer for running agents.

mmux keeps PTYs, terminal state, and projects in a long-lived user daemon.
Closing the TUI never interrupts the agents, shells, or editors running inside
it, and several terminals can attach to the same session at once, each on its
own project and pane.

- One shared mmux session, like a tmux server. Running `mmux` attaches to the
  daemon started by the service; it never starts one itself.
- Multiple projects, each with its own working directory, pane layout, and
  project memory.
- Several attached clients work independently: each has its own project, focused
  pane, and UI screen, so one terminal can edit project A while another edits
  project B. Panes stay shared per project.
- A simple, minimal TUI rendered with ratatui. The daemon owns the screen and
  sends per-client terminal updates over a Unix socket, the way tmux does.
- Emacs-style `C-v` prefix for multiplexer commands; in a terminal pane,
  every other key goes to the terminal.
- Project memory is a plaintext vault exposed to agents through a stdio MCP
  server (`mmux mcp`).
- Optional pi integration check that warns when pi cannot see the memory MCP
  server. mmux never edits another program's configuration.

## Install and run

Requirements: Linux, Rust 1.88+, and a Unix account. Build with:

```sh
cargo build --release
install -Dm755 target/release/mmux ~/.cargo/bin/mmux
```

Then run:

```sh
mmux
```

If no daemon is listening, `mmux` starts one detached from the terminal and
connects. Work continues when the client exits or loses its connection.

To run mmux as a persistent user service:

```sh
./install.sh
# or, manually:
install -Dm644 mmux.service ~/.config/systemd/user/mmux.service
systemctl --user daemon-reload
systemctl --user enable --now mmux
loginctl enable-linger "$USER"   # keep it running across logout
```

The service sources `~/.environment` (the file your `~/.bashrc` also reads), so
panes inherit the same `EDITOR`, locale, Wayland and `PATH` settings as a
terminal shell without the cost of an interactive shell: no prompt setup, no
startup art, no job-control warnings in the journal. `~/.bashrc` itself is
not sourced because it is written for interactive use. The unit only adds
`TERM`/`COLORTERM` and `~/.pi/agent/bin`, which no shell file can supply for a
daemon.

The service and the CLI share one socket:
`$XDG_RUNTIME_DIR/mmux.sock` (or a per-user file under the temp directory).
Use `--socket` / `MMUX_SOCKET` when you need a different one. Both read the
default config file `~/.config/mmux.toml`; `--config` / `MMUX_CONFIG` points
them at another one.

### CLI

```sh
mmux                 # attach to the running daemon (same as mmux attach)
mmux attach          # same, spelled out
mmux daemon          # run the daemon in the foreground (used by the service)
mmux mem ...         # memory vault commands
mmux mcp             # memory MCP server on stdin/stdout
```

`--config PATH`, `--socket PATH`, and `--state-dir PATH` are global options and
also have `MMUX_CONFIG`, `MMUX_SOCKET`, and `MMUX_STATE_DIR` equivalents.

## Keys

`C-v` is the prefix. The prefix is consumed by mmux; use `C-v C-v` to send a
literal `C-v` to the terminal.

| Key | Action |
| --- | --- |
| `C-v C-h` / `C-v h` | help dialog |
| `C-v C-t` / `C-v t` | project switcher |
| `C-v C-m` / `C-v m` | memory panel for the active project (`C-m` is Enter) |
| `C-v C-d` | detach this client (the daemon keeps running) |
| `C-v C-g` | cancel the prefix |
| `C-v C-v` | send `C-v` to the focused pane |
| `C-v 0` | close the focused pane |
| `C-v 1` | toggle monocle mode (focused pane fullscreen) |
| `C-v 2` | add an integration selector below the focused pane |
| `C-v 3` | add an integration selector to the right of the focused pane |
| `C-v Up/Down/Left/Right` | move focus between panes (Ctrl optional) |

After the prefix, the pane digits and arrows work with or without Ctrl: `C-v 0`
and `C-v C-0` are equivalent, as are `C-v Up` and `C-v C-Up`. `h`, `m`, and
`t` likewise accept plain or Ctrl forms; `C-d`, `C-g`, and `C-v` are Ctrl-only.

`C-v 1` toggles monocle mode: the focused pane fills the content area, while
focus navigation keeps working so `C-v` arrows switch which pane is shown.

### Mouse

mmux captures the mouse while attached, so clicking a pane focuses it. On a bare
Linux console it talks to GPM directly through `/dev/gpmctl` when `TERM=linux`
and the gpm service is running; otherwise it uses normal terminal mouse reports.

Clicks and drags go to the pane under the cursor in pane-local coordinates when
that pane's application has enabled SGR mouse reporting. An app-enabled
left-button drag stays in the pane where it started and is clamped to that pane,
so the application's own drag never crosses a border.

The wheel follows what the program asked for. A program that tracks the mouse
gets the wheel report; a full-screen program without mouse support (`less`,
`vim`) gets arrow keys, like xterm's `alternateScroll`; anything else - a shell,
a build log - scrolls the pane's own history, three lines per notch.
`S-PgUp`/`S-PgDn` scroll a page at a time, and typing returns to the live screen.
`[terminal] history` sets how many lines each pane keeps.

Dragging in a pane whose application does not track the mouse selects text.
Both ends are anchored to the pane's history, so the highlight stays on the same
text while output arrives, and dragging past the pane's edge scrolls the history
into the selection. Releasing copies it: the text goes to a kill buffer shared by
clients and to the terminal's clipboard as OSC 52. `C-v p` pastes the kill buffer
into the focused pane, wrapped in bracketed-paste markers when the program asks
for them. A selection never leaves its pane - borders, the status bar, and
neighbouring panes are not part of it - and Shift+drag still reaches the
terminal's or gpm's own selection if you want one that spans the screen.

A program in a pane that copies with OSC 52 (neovim, for example) is passed
through to the terminal of every client looking at that project. That is what
makes copying from a remote program work over SSH: the clipboard belongs to the
terminal you attached from, not to the machine running the daemon.

In a normal terminal pane, every key that is not a mmux binding, including
arrows and function keys, is forwarded to the focused pane. A selector pane is
different: while it has focus it consumes the keys itself, where `Up`/`Down`
move its list, `PgUp`/`PgDn` page through it, and `Enter` opens the highlighted
integration; other keys are ignored rather than forwarded. `C-v` remains the
prefix in both cases.

Creating a project or splitting a pane adds a pane that hosts the integration
selector. The selector fills that pane instead of the whole screen, so a layout
of empty selector panes can be built and rearranged before committing to an
integration for any single pane. Selecting an integration chainloads it into
the pane in place: `bash` opens the configured shell (default `bash`); existing
panes keep the shell they were opened with. `pi` opens pi with a session id
owned by that pane and reused after daemon restarts; `emacs` opens `emacs -nw`.

Each client has its own screen stack. Opening help, memory, the project
switcher, or a prompt pushes a screen; `C-g` pops back to the previous one.
Selecting a project from the switcher always starts a fresh stack with that
project's pane screen.

Pane borders are one cell wide and exist only between panes, never on the screen
edge. The focused pane's border is a solid band two-thirds of the way from
black to the accent color (`#714e6a`, derived from `#aa759f` at compile time);
its glyphs are drawn in the band color too, so no `-`, `|` or `+` shows through.
Inactive pane borders are plain `#657b83` lines. That highlight alone marks the
focus.

The project switcher, memory panel, help dialog, and new-project path picker
fill the screen above the persistent status bar; they are not floating modals.
The integration selector is pane content, so it participates in the layout.

### Project switcher

Arrow keys select and `Enter` switches. `PgUp`/`PgDn` page through the list.
`C-r` renames the selected project,
`C-s` edits a live filter (`Enter` applies it, `C-g` clears it), `C-n` creates a
project, `C-d` archives the selected project after a `y/n` confirmation, and
`C-b` toggles the archived listing. Creating a project opens an interactive
path picker. Typing live-filters the remaining directories with fuzzy,
token-based matching (`chi` matches `child-notes`, and space-separated tokens
must all match). When filtering by a plain name, the first row shows the typed
name as a new directory; `Enter` creates it and proceeds to the project-name
prompt. `C-n` opens the new-directory prompt prefilled with that name. `C-h` toggles
hidden (dot) directories; typing a leading `.` reveals matching hidden
directories even when the toggle is off.
`Up`/`Down` and `PgUp`/`PgDn` move through the rows. `Enter` selects the typed
path when it resolves to an existing directory (relative, absolute, or
`~`-prefixed), otherwise it selects the highlighted row. `Right` browses into
the highlighted directory and `Left` moves to its parent. `Backspace` edits the
filter, or moves to the parent when the filter is empty, and `C-u` clears it.
`C-d` deletes the highlighted directory when it is empty, and `C-g` clears the
filter or closes the picker. After choosing a directory, mmux asks for a project
name prefilled with the directory's basename. In the archive, `Enter` restores
the selected project after `y/n` and `C-d` deletes it permanently after `y/n`.
`C-g` closes the switcher.


### Memory panel

The panel lists documents for the active project's working directory and shows
the selected document. Arrow keys select, `PgUp`/`PgDn` page the list, and
`C-u`/`C-f` scroll the preview. `Enter` edits the selected document in the
configured integration (default `emacs`), `C-r` renames the selected document,
`C-s` edits a live filter, `C-n` creates a note, `C-d` archives the selected
document after `y/n`, and `C-b` toggles the archived listing. In the archive,
`Enter` restores the selected document after `y/n` and `C-d` deletes it
permanently after `y/n`. `C-g` closes the panel.

## Project memory

Memory is a plaintext vault keyed by working directory, so it survives project
archiving, pane exits, and mmux restarts. Documents are Markdown with TOML
frontmatter and live under `$XDG_STATE_HOME/mmux/memory` (mode `0700`).

```sh
mmux mem add --title "Why panes restart" --kind decision
mmux mem list
mmux mem search restart
mmux mem show why-panes-restart
mmux mem history why-panes-restart
```

Every command accepts `--workspace PATH`; `list`, `search`, `show`, `history`,
and `status` also accept `--json`.

Agents connect over MCP through `mmux mcp`. One entry in pi's `mcp.json`
(under `[integrations.pi] agent_dir`, default `~/.pi/agent`) serves every
project because the server resolves its workspace from the pane's working
directory:

```json
{
  "mcpServers": {
    "mmux": {
      "command": "mmux",
      "args": ["mcp"],
      "description": "Project memory: search, read, and write durable project notes",
      "exposure": "deferred",
      "toolExposure": {
        "memory_search": "direct",
        "memory_read": "direct",
        "memory_write": "deferred"
      },
      "timeout": 20
    }
  }
}
```

The tools are `memory_search`, `memory_read`, and `memory_write`. `memory_write`
supports `create`, `append`, `edit`, and `overwrite` modes. mmux never edits
that file. At startup it probes the entry, logs remediation if pi cannot see
the server, and shows a warning in the memory panel. Run `mmux mem status` for
the same check and copy-paste advice.

## Configuration

`~/.config/mmux.toml` is optional. It is the default for the service and for a
manually started daemon; `--config PATH` or `MMUX_CONFIG` overrides it. See
[`mmux.toml`](mmux.toml) for every setting and its default. The important
parts:

```toml
[terminal]
rows = 30
cols = 100
appearance = "dark"       # palette reported to programs that query colors
history = 2000            # scrollback lines kept per pane (0 disables)

[workspace]
root = "~"                # base for relative paths; fallback when no project is active

[memory]
enabled = true
max_doc_bytes = 65536      # maximum size of one document
history_versions = 20      # revisions kept per document (0 disables)
agent_writes = true       # allow MCP writes; reads are always allowed
editor = "emacs"          # integration used to edit a memory document

[integrations.bash]
command = "bash"          # program behind the bash pane integration

[integrations.pi]
agent_dir = "~/.pi/agent" # read only; mmux never edits pi's config
```

State and memory live under `$XDG_STATE_HOME/mmux`; `--state-dir` /
`MMUX_STATE_DIR` override it. The daemon logs to stderr, so under systemd use
the journal. Logging is controlled by `RUST_LOG` (default `mmux=info`).

## Terminal colors

mmux emits 24-bit RGB escape sequences. It does not override `TERM` or
`COLORTERM` for panes: child programs inherit the daemon's environment. Set
those variables in the service or launching environment if you need a specific
terminal capability. If colors look approximated over SSH, the outer terminal
or multiplexer is converting them; for tmux 3.2 and newer, enable RGB for the
terminal you attach from:

```tmux
set -as terminal-features ",xterm-256color:RGB"
```

Use the `TERM` of the outer terminal in place of `xterm-256color`. Running mmux
outside tmux avoids the conversion entirely.

## Status bar

The persistent bottom bar is:

```text
mmux  <project>  [<active>]  1 memory        <status>
mmux  <project>  [<active>]  4 memories      <status>
```

The project name is shown as the highlighted accent badge. `<active>` names what
has focus: `pane <n>` for a terminal pane, `project path` for the new-project
path picker, `project name` for the naming prompt, `projects`, `memories`,
`help`, and prompt screens such as `new directory` or `rename memory`. It is
`prefix` while the `C-v` prefix is pending, and `no project` or `no pane` when
nothing is focused. `<N>` is the number of live memory documents for the
project that client is viewing, written as `1 memory` or `4 memories`. The
transient status message is right-aligned, and `[monocle]` is appended at the
far right while monocle mode is active.

## How sessions behave

- PTYs, panes, terminal state, and projects live in the daemon. A client socket
  is only a viewer and input forwarder.
- Disconnecting all clients pauses nothing. Reconnecting triggers a full redraw.
- Multiple clients work independently. Each has its own project, focused pane,
  and full-screen panel, so two terminals can drive two projects (or two panes
  of one project) at the same time.
- Pane geometry is per project, not per client: the most recent resize wins.
  Both clients viewing one project share that size; a smaller terminal shows the
  top-left of it and a larger one gets blank space around it.
- Programs in panes are restarted when they exit. Stopping the daemon terminates
  every pane; the next start restores project definitions and starts fresh panes
  in their saved working directories.
- Closing a project archives its definition instead of destroying it. Archived
  directories are never started automatically.
- If the saved session cannot be loaded, the daemon refuses to overwrite it.

## Layout

```text
src/
  daemon.rs        socket, state directory, service wiring
  client.rs        thin terminal renderer and key forwarder
  protocol.rs      length-prefixed messages and key encoding
  server/          client event loop, per-client screen redraws, UI actions
  session/         projects, split layout, PTYs, vt100 screens
  ui/              key bindings, overlays, ratatui rendering
  memory/          plaintext vault, search, MCP server, CLI
  integrations/    pi readiness probe and pane launchers
  persistence.rs   session.json and project archive
tests/daemon.rs    socket handshake, pane input, attach/detach, restart
```

Build and verify:

```sh
cargo fmt
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
```

## License

MIT.
