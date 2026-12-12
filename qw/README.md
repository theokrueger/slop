# qw

A Ratatui-based terminal interface for a coding harness. The model, tools,
token accounting, and responses are currently stubs; the UI is interactive.

```sh
cargo run
```

## Commands

Start a prompt with `/` to show filtered slash commands. Use Up/Down to select and
Enter to run. `/help` renders the keybindings as a Markdown table. `/tree` opens a
full-screen query tree with arrow navigation, Enter to jump, and Escape to close.
Left/Right still move through the prompt while the command menu is open, and the
prompt cursor stays visible.

Type `@` anywhere in the prompt to open the file selector. It fuzzy-searches
project files and directories with `fd` (falling back to a directory walk),
then inserts a quoted `@path` on Enter. `@"..."` quoted paths are supported.

## Keys

- **Enter**: submit the prompt (and append a dummy response)
- **Shift+Enter**: insert a newline
- **Ctrl+G**: edit the prompt in the configured external editor
- **Ctrl+C**: clear nonempty input, otherwise cancel a running model, otherwise quit
- **Esc**: quit
- **PageUp / PageDown**: scroll chat by one page
- **Home / End**: jump to the top / bottom of chat
- **Ctrl+PageUp / Ctrl+PageDown**: jump to the previous / next user prompt
- **Mouse wheel**: scroll chat
- **Left mouse drag**: select chat text; click without dragging to clear selection
- **Ctrl+X**: copy the selected text using OSC 52 clipboard integration
- **Ctrl+Left / Ctrl+Right**: move by one word
- **Alt+Backspace**: delete the previous word
- **Shift+Tab**: cycle thinking level
- **Ctrl+T**: toggle display of thinking traces (hidden by default)
- **Ctrl+O**: expand / collapse tool results (collapsed by default)
- **Ctrl+A / Ctrl+E**: beginning / end of the current line
- **Ctrl+U**: clear the prompt
- **Ctrl+K**: delete the current prompt line

Arrow keys, Backspace/Delete, and bracketed paste are supported. The
prompt grows with wrapped and explicit lines up to seven rows, with `^` / `v`
indicators for hidden content above or below. Multiline prompts highlight the
current line's text, hl-line-style, without filling the trailing blank space.
The prompt cursor blinks while the terminal window has focus and is solid
otherwise; terminals that do not report focus events always blink. Shift+Enter requires a terminal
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
[general]
editor = "emacs -nw"

[theme]
fg = "#000000"
bg = "#add8e6"
accent = "#0000cd"
cursor = "#ff0000"
highlight = "#66cdaa"
fg_light = "#5f6b70"
tool_bg = "#c0c0c0"
user_bg = "#b1e2b1"
sys_bg = "#ceafce"
err_bg = "#edc8ce"
status_bg = "#eee8aa"
status_highlight = "#ff0000"
menu_selection = "#b5ffd1"
menu_command = "#b35caf"
line_highlight = "#00ffff"

[syntax.default]
comment = "#b22222"
keyword = "#0000cd"
string = "#8b008b"
number = "#006e6e"
constant = "#006e6e"
function = "#ff0000"
builtin = "#b35caf"
type = "#228b22"
storage = "#228b22"
variable = "#a0522d"
operator = "#0000cd"
preprocessor = "#b35caf"
tag = "#0000cd"
attribute = "#a0522d"
punctuation = "#000000"
invalid = "#ff4500"

# Any subset of the keys above, for one language.
[syntax.languages.rust]
keyword = "#800080"
string = "#8b2252"
```

The default theme and syntax palette mirror the Emacs `lightblue` GUI
theme: LightBlue background, black text, red cursor, MediumAquamarine
selection, a PaleGoldenrod status bar whose project name is bold with a red
Emacs-style underline, Helm-style command menu with green selection and pink
command names, a cyan hl-line-style prompt line highlight, Blue3 keywords, Magenta4 strings, red functions,
`#b35caf` builtins, and teal constants. Inline code,
headings, links, list markers, and muted text follow the same palette.

Syntax colors are resolved per language. Fence labels, syntax names, and file
extensions are matched case-insensitively; a `[syntax.languages.<name>]` table
only overrides the keys it sets and inherits everything else from
`[syntax.default]`. Rust's grammar scopes `let` and primitive types as
`storage.type`, so Rust uses the keyword color for `storage` by default; an
explicit `storage` override wins.

The editor command supports shell-style quoting but is not evaluated by a
shell. Ctrl+G suspends the TUI, opens a temporary `prompt.md`, and resumes with
the edited text after a successful exit. Failures leave the prompt unchanged.

## Architecture

- `app`: input state, keybindings, cancellation, and app actions
- `chat`: chat event types and anchored scrolling
- `editor`: Unicode-grapheme-safe multiline editing and wrapping
- `harness`: replaceable `Harness` trait plus the dummy implementation
- `highlight`: cached syntect/two-face full Markdown and fenced-code rendering for assistant and user messages
- `menu`: shared slash-command and `@` file-mention completion menu
- `runtime`: terminal lifecycle, event dispatch, and external-editor resume
- `ui`: cached Ratatui rendering; stable frames use visible rows and appends are incremental
- `config` / `theme`: validated TOML configuration and color conversion

Highlighting uses [syntect](https://github.com/trishume/syntect) with
[bat's two-face grammars](https://github.com/CosmicHorrorDev/two-face) and the
configurable palette described above.

User prompt blocks and sticky prompts use two cells of horizontal content padding.

Assistant and user Markdown supports headings, emphasis, inline code, links, lists,
blockquotes, rules, GFM tables, and fenced code with Python, Rust, Lua, SystemVerilog,
Markdown, C/C++ Python, Rust, Lua, SystemVerilog, Markdown, C/C++,
Bash, TOML, JSON, YAML, TypeScript, and other bundled bat grammars. Parsing uses
`pulldown-cmark`; thinking blocks remain plain italic text. Mermaid fences render as
terminal diagrams through Merman's full ASCII backend.

Configuration resets use a same-directory temporary file and atomic rename.
Automatic creation uses exclusive file creation so concurrent launches cannot
overwrite user changes. No unsafe Rust is used in qw itself.
