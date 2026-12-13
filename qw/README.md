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
`/models` opens the model picker using the cached provider catalogs. Enter
selects a model for the session; Ctrl+S saves it as the default. `/providers`
opens the provider manager: Up/Down select, Enter logs in with an API key, `l`
logs out, and `r` refreshes the model/endpoint catalog. Logged-in providers sort
to the top. `/resume` opens the session picker (`Tab` switches between the
current folder and all projects; `a` shows/hides archived sessions, `e`
renames, and `d` archives a live session or permanently deletes an archived
one; Enter restores an archive before resuming it), `/new` starts a fresh session, and `/name <name>` names the current
session. `/tree` shows the full session tree: Up/Down move, Space folds or
unfolds a branch, and Enter navigates the leaf there. Navigating to a user
message moves to its parent and puts the text back in the editor. `/clear`
resets the leaf so the next prompt becomes a new root in the same session.
`/branch` and `/fork` choose an earlier prompt; branch continues in the same
file and fork creates a new one. `/compact` summarizes older context
into a structured checkpoint; compaction also runs automatically when the
context approaches the model window. `/clone` copies the current session,
`/export` writes a Markdown transcript under the qw data directory, and
`/share` copies that transcript to the clipboard. Left/Right still move through the prompt while the
command menu is open, and the prompt cursor stays visible.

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
- **Shift+Tab**: cycle the selected model's available thinking levels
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

## Model requests

Submitting a prompt sends the current user/assistant history to the selected
model through its cached OpenCode Go endpoint. Thinking levels come from the cached model metadata
(`capabilities.reasoning.effort`) and fall back to `off/low/medium/high` when a
provider does not advertise them. When a model is selected, the current level is
coerced to the model's default or nearest available level. The client chooses
the model's Anthropic Messages, OpenAI Chat Completions, OpenAI Responses, or Gemini
GenerateContent family, adds the provider's session header, and inserts the
assistant text into the chat and session history. Provider usage updates the
TPS display (output tokens / request time), context used, and session cost
using the cached base per-million-token rates. Chat Completions and Anthropic
Messages stream incrementally; the other API families deliver one final chunk.
Usage entries are persisted, so cost is restored on resume. Requests run on a
background thread so the status bar can show the fixed-width state: `new`,
`done`, `work`, or `comp`, with a reserved spinner slot and single-cell rotating
quadrant frames.

A cache miss above pi's 1024-token noise floor appends an in-chat notice with the
re-billed prompt tokens and extra cost; miss totals are stored in session usage
entries. Compaction summarizes older turns into a structured checkpoint, keeps
roughly the most recent 20k tokens, and stores the checkpoint as a session
entry.

## System prompt

qw loads a system prompt from the first available location:

1. `<cwd>/.qw/SYSTEM.md`
2. `<cwd>/SYSTEM.md`
3. `~/.local/share/qw/SYSTEM.md`

An optional `APPEND_SYSTEM.md` from the same search order is appended inside an
`<addendum>` section. If no system prompt exists, a small built-in qw prompt is
used. The assembled prompt also includes the current working directory and
model; tool schemas are sent separately with each request. The qw repository now
contains the copied `SYSTEM.md` and `APPEND_SYSTEM.md` from pi.

## Tools

The model receives a built-in `bash` tool. It runs commands with
`bash -lc` in the session working directory, combines stdout/stderr, supports
an optional timeout, and reports nonzero exits as tool errors. Output is capped
at the last 2000 lines or 50KB; when truncated, the full output is saved under
`~/.local/share/qw/tool-output/`. Tool calls are committed to the chat
immediately after each command finishes, with their elapsed timer, before the
model's next response. Bash entries render as `$ <command>` and use the error
background when the command exits nonzero; the loop runs up to 20 rounds. Tools expose `PI_SESSION_ID`, `PI_SESSION_FILE`, `PI_PROVIDER`, `PI_MODEL`, and
`PI_REASONING_LEVEL` to the command.

## Sessions

Sessions are append-only JSONL trees stored under
`~/.local/share/qw/sessions/--<encoded-cwd>--/`. A file is created lazily once
the first user or assistant message is appended, matching pi's behavior. Entries
carry ids and parent ids, so the history is branch-ready; qw currently follows
the newest leaf. Removing a session from the picker moves it to
`~/.local/share/qw/archive/--<encoded-cwd>--/` as a gzip-compressed JSONL file;
originals are never deleted by archiving. Archive filenames encode created and
modified timestamps, session id, message count, and a display slug, so the
resume screen can list metadata without decompressing. Explicit permanent
deletion of an archived session is available from the picker. Entering an
archived session restores it to the live directory and resumes it. Messages, model changes, thinking-level changes,
and session names are restored on resume. Branch points reuse the stored tree, so branching
and forking never rewrite earlier entries.

Startup flags:

- `--continue`, `-c`: continue the most recent session for this directory
- `--resume`, `-r`: open the session picker
- `--session <path|id>`: open a session by file or full/partial id
- `--session-dir <dir>`: override the session storage directory
- `--no-session`: run without persisting

## Providers

OpenCode Go is the first provider. Credentials are stored in
`~/.local/share/qw/auth.json` with `0600` permissions, and the model/endpoint
catalog is cached under `~/.local/share/qw/cache/`. `r` fetches
`https://opencode.ai/inference/go/v1/models` and records each model's API family
and base URL. Refresh works without a key for the public catalog; a stored key
is sent as `Authorization: Bearer ...`. `OPENCODE_API_KEY` and
`OPENCODE_ZEN_API_KEY` are checked when no stored credential exists.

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

[model]
provider = ""
id = ""

[theme]
fg = "#000000"
bg = "#add8e6"
accent = "#0000cd"
cursor = "#ff0000"
highlight = "#66cdaa"
fg_light = "#5f6b70"
tool_bg = "#b1e2b1"
user_bg = "#c0c0c0"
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
- `harness`: replaceable `Harness` trait plus dummy and live provider implementations
- `highlight`: cached syntect/two-face full Markdown and fenced-code rendering for assistant and user messages
- `menu`: shared slash-command and `@` file-mention completion menu
- `providers`: provider trait, OpenCode Go implementation, auth storage, and cached endpoints
- `session`: append-only JSONL session storage, listing, continue, and resume
- `system_prompt`: project/global system and append prompt discovery
- `tools`: built-in tool specifications and the pi-style bash runner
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
