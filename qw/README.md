# qw

A Ratatui-based terminal interface for a coding harness. The model, tools,
token accounting, and responses are currently stubs; the UI is interactive.

```sh
cargo run
```

## Keys

- **Enter**: submit the prompt (and append a dummy response)
- **Shift+Enter**: insert a newline
- **Ctrl+G**: edit the prompt in the configured external editor
- **Ctrl+C**: clear nonempty input, otherwise cancel a running model, otherwise quit
- **Esc**: quit
- **PageUp / PageDown**: scroll chat by one page
- **Mouse wheel**: scroll chat
- **Ctrl+Left / Ctrl+Right**: move by one word
- **Alt+Backspace**: delete the previous word
- **Shift+Tab**: cycle thinking level
- **Ctrl+T**: toggle display of thinking traces
- **Ctrl+A / Ctrl+E**: beginning / end of the current line
- **Ctrl+U**: clear the prompt

Arrow keys, Home/End, Backspace/Delete, and bracketed paste are supported. The
prompt grows with wrapped and explicit lines. Shift+Enter requires a terminal
that supports the kitty keyboard protocol; other terminals may report it as a
plain Enter.

## Configuration

qw reads `~/.config/qw.toml`. The first launch creates it from the bundled
defaults. You can also initialize it explicitly without starting the TUI:

```sh
qw --init-config
```

Automatic first-launch creation never overwrites an existing configuration.
Running `qw --init-config` explicitly resets the file to the bundled defaults.
Omitted settings use the built-in defaults.

```toml
editor = "emacs -nw"

[theme]
fg = "#ffffff"
bg = "#000000"
accent = "#aa759f"
highlight = "#ffffff"
tool_bg = "#a3be8c"
user_bg = "#62748a"
sys_bg = "#d8a1b6"
err_bg = "#e69898"
```

The editor command supports shell-style quoting but is not evaluated by a
shell. Ctrl+G suspends the TUI, opens a temporary `prompt.md`, and resumes with
the edited text after a successful exit. Failures leave the prompt unchanged.
