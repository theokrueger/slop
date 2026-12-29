# qw

A Ratatui-based terminal coding agent with streaming model responses, tool
execution, branching JSONL sessions, and persistent usage accounting.

```sh
cargo run
```

## Commands

Type `/` at the start of the prompt (or press **Alt+X**) to open the command
menu, then type to filter. Use Up/Down to select; Tab completes the command,
subcommand, file, or model into the prompt and Enter runs it. After a command
that takes arguments, the menu shows its subcommands and `<argument>`
placeholders, with nested subcommands completing the same way. When a
free-form placeholder is the only completion shown, Up and Down move the cursor
in the prompt instead of the menu. All completion
menus share aligned columns; the file menu shows the basename and full path.
Alt+X saves the current draft and cursor position, even through Tab completion.
Running or cancelling the command restores the draft. An unmatched Alt+X
filter is never sent as a prompt.

`/aside`, `/goal`, `/retry`, and `/tree` keep their invocation in the prompt
history, so Up cycles back to them like a submitted prompt. Commands that only
open a view or change local state are not remembered. A recalled command does
not reopen the completion menu until it is edited again.

`/tree` opens the full session tree with dedicated connectors, role labels,
and an active path marker. Up/Down
move, Space folds a branch, Tab toggles tool entries (hidden by default),
Enter jumps to the selected entry, and Alt+Enter forks at it (selecting a user
message moves to its parent and puts the text back in the editor). Thinking,
usage, model, thinking-level, tool, and session name entries are hidden by
default.

`/models` opens the cached model picker. Enter selects a model for the session;
Ctrl+S saves it as the default. Ctrl+H hides or unhides the selected model, and
Alt+H includes or excludes hidden models in the list. Unhiding a model whose
provider is hidden makes just that model visible; showing the provider clears
those individual overrides. Hidden entries are marked with `!`. If every model
is hidden, the picker reveals them automatically so they can be restored.

`/providers` manages provider credentials, catalogs, and visibility: Up/Down
select, Enter logs in, `h` hides or shows that provider's models in `/models`,
`l` logs out, and `r` refreshes. Logged-in providers sort first. Provider and
individual-model visibility are independent. Providers without stored or
supported environment credentials are excluded, except anonymous local
gateways.
Alt+H does not reveal logged-out providers. Hiding preserves caches and does not
disable an active or configured default model. Ctrl+U clears modal text input.

`/mcp` manages Model Context Protocol servers: Up/Down select, Enter opens the
server details and tool list, `a` opens the add-server form, `l` signs in to an
OAuth server (showing the authorization URL and accepting a pasted redirect
URL), `L` signs out, `e` enables or disables the server, `x` cycles its
default visibility (`direct`, `search`, `hidden`), `r` reconnects it, and `R`
reloads configuration and reconnects all enabled servers. In server details,
press `t` to open the tool picker, move with Up/Down, press `x` to cycle only
the selected tool's visibility, `n` to rename it, `d` to edit its description,
`e` to edit both, and `m` / `p` to toggle the `mcp__` and `<provider>__`
prefixes. Esc goes back one screen; Ctrl+G closes `/mcp` (Esc while
adding, editing a tool, or signing in cancels that screen). The add form asks
for a name, stdio or HTTP transport, user or project scope, the transport
fields (`command`, `args`,
`env`, `cwd` for stdio; `url`, `headers` for HTTP), and an optional
description; `args` use shell-style quoting, and `env`/`headers` are comma
separated `NAME=VALUE` pairs with optional quotes. Enter validates and adds the
server to `mcp.json` (with `exposure: "direct"`), reloads the list, and starts
connecting; errors stay in the form so fields can be fixed. Enabled-state,
visibility, per-tool overrides, and added-server writes preserve unrelated
content in the file.
Enabled servers connect in the background at startup (running the standard
`initialize` and `tools/list` discovery), when the screen opens, after a server
is added, and before model requests; failures and servers needing sign-in are
shown in the list and details.

`/resume` opens the session picker. Tab switches between the current folder and
all projects, `a` shows or hides archives, `e` renames, and `d` archives a live
session or asks to delete an archived one permanently. Press `y` to confirm
deletion or Esc to cancel. Esc or Ctrl+C closes the picker. Enter restores an
archive before resuming it. `/new` starts a fresh session, and `/name <name>`
names the current one. `/clear` resets the leaf so the next prompt becomes a
new root in the same session. `/branch` continues from an earlier prompt in
the same file. Switching branches or clearing the conversation ends the old
goal loop and detaches pending side questions.

`/compact` summarizes older context into a checkpoint and also runs automatically. When a provider exposes both `context_window` and `max_context_window`, compaction has two tiers: crossing the active-window threshold schedules compaction at turn end, while approaching the maximum window (95% of it) pauses the live run at the next safe boundary between tool rounds, compacts, and resumes the same turn. The maximum is also a hard ceiling and fallback when the active window is absent, and retained recent history is capped to fit within both. Models exposing only one window use it for both checks. Running `/compact` during a request interrupts
it, keeping partial output and returning undelivered prompts to the editor.
`/retry` retries only a failed or aborted
request in place: the transcript is left intact and the model request is
re-issued against it, continuing from any partial response instead of starting
over. Compaction cuts at a user or assistant turn boundary in the
already-compacted projection, retains up to roughly the last 20k estimated
tokens (less for small context windows), and summarizes only the messages that
will be dropped. If the cut splits a turn, the request is summarized separately with a
turn-prefix checkpoint. A previous checkpoint is updated rather than
re-summarized, thinking is omitted from the summarization transcript, tool
results are truncated, and the checkpoint records read and modified files and
the system-prompt state at the boundary.
`/aside <question>` asks a side question with a snapshot of the current
conversation. It runs in parallel with no tools, and its answer is displayed in
the chat without becoming part of the main model context. The question is the
aside's header; its answer follows the normal collapsed rules, except that a
newly delivered aside is shown expanded.
`/export` writes a Markdown transcript under the qw data directory. `/ps`
shows the unified process list: background shell processes, the subagent tree
with each agent's activity, active tools, nested agents, and per-agent
processes, followed by process and subagent totals. Left/Right still move
through the prompt while a command menu is open, and the prompt cursor remains
visible. The tree, providers, mcp, resume, and branch screens render over the
chat area, leaving the status bar and prompt line visible.

Type `@` anywhere in the prompt to open the file selector. It fuzzy-searches
project files and directories with `fd` (falling back to a directory walk),
then inserts a quoted `@path` on Enter. `@"..."` quoted paths are supported.

### Goals

`/goal <objective>` sets a goal for the current session and starts working on
it as soon as the agent is idle. The goal loop does not resume on restart. `/goal` or
`/goal status` shows the objective, lifecycle, loop count, last evaluation, and
whether an evaluation is in progress. `/goal pause` stops the evaluation loop;
`/goal resume` reactivates the saved objective and continues work when idle.

Goal continuation prompts are sent to the model as normal user messages but are
hidden from the chat and prompt history. When a turn finishes while a goal is
active, the assistant's text for that turn is sent to a clean-context evaluator
using the current model. The evaluator has
no conversation history and exactly two tools, `goal_pass` and `goal_fail`; it
must call one with a short reason. `goal_pass` ends the loop. `goal_fail`
restates the objective and starts another turn. A turn that made no tool calls
does not get an automatic continuation: the goal is paused instead so the loop
cannot spin, and `/goal resume` can restart it. Failed requests and turns
without an assistant answer also pause the goal rather than evaluating an
older answer.

The parenthesized mode list after the project name shows enabled modes: `goal` while a
goal is active, `vthink` when thinking traces are shown with Ctrl+T, `vtools`
when tool output is expanded with Ctrl+O, `Naside` while N side questions
are in flight, `Nps` while N background shell processes are running, and
`Nsubagent` while N subagents are running.

### Subagents

qw has background subagents modeled after Codex's multi-agent tools. The model
gets one stable `agent` tool available to both the main agent and its
children. Its `action` field selects `spawn`, `message`, `wait`, `list`, or
`stop`. Subagent task paths omit the root prefix: a direct child is named
`research`, a nested child `research/tests`, and the main agent is `root`. Each
subagent runs its own
model conversation and tool loop in the background, shares the same working
directory and filesystem, and can spawn its own descendants. A full-history fork
(the default) copies the parent's conversation; `fork_turns: "none"` starts the
child with a fresh context. Spawned agents inherit the parent's model and
thinking level by default, with optional `model` and `thinking_level`
overrides. The single tool declaration stays unchanged between requests,
keeping the request prefix stable for provider prompt caching. Each turn's
system prompt opens with its role: the root is "the root orchestrator", and a
subagent is "an agent under `<path>`" in a team communicating via the `agent`
tool.

At most `max_subagents` (default 5) subagents can run at once; the root agent
does not consume a slot. There is no cap on the total number of subagents retained per session.
`action: "message"` sends a message to an agent and wakes an idle worker,
starting a new turn in its existing conversation. `action: "stop"` stops a
worker's current turn and releases its slot; a later message resumes it, and
queued input can reclaim the slot immediately. Final
answers, errors, and inter-agent messages are delivered as hidden model-visible
context in Codex's `Message Type` format; the main chat shows a short
collapsible `agent` tool entry (`>`). If the main agent is idle, a delivered result
wakes it for another turn unless the run was cancelled, compaction is active,
or a goal evaluation is pending. `/ps` lists each subagent's state
(`thinking`, `working`, `in tool call`, `waiting`, `idle`, `stopped`, or
`failed`), active tools, nested subagents, and async processes it owns. The
`/ps` header shows bold `process list` followed by `$N &N >N` running
foreground bash tool, process, and subagent counts. Nested agents share the same
subagent slots and background-process limit. Switching sessions or quitting stops
running agents cooperatively. Saved sessions reference a team manifest and
child JSONL transcripts stored alongside the session file. Resuming restores
conversations and mailboxes; interrupted workers return as stopped.
`--no-session` keeps team state in memory only.

### Background processes

The model also gets one stable `bash_background` tool for named asynchronous
shell processes. Its `action` field selects `run`, `rerun`, `list`, `await`, `output`,
or `stop`. `run` takes a lowercase handle (1-32 letters, digits, underscores,
or hyphens), a command, and an optional timeout in seconds; it starts the
command in its own process group and returns immediately with the handle.
`rerun` takes just the handle (for example, `{"action":"rerun","handle":"build"}`)
and starts the saved command again with the same timeout and owner. The handle
now refers to the new run, with fresh output and elapsed time. Read any needed
output first. If the process is still running, `await` or `stop` it before rerunning.
`await` waits for exit or a timeout (default 30 seconds, up to one hour) and
returns status, exit code, elapsed time, and output produced since the last
read. `output` reads new output without waiting, `list` reports tracked
processes including their status, and `stop` terminates a running process and
returns remaining output. `handle_prefix` optionally filters `list` results.
Only fields for the selected action are used; unknown field names are rejected.
The expanded `&` view shows the command for `run`, `list` results, and errors;
other successful results go to the model without expanding in the chat.
Output is retained up to 50 KiB per read and full output is saved to a temp
file when it grows larger. Up to `max_async_processes` (default 16) processes are tracked per session,
with the least recently used finished process pruned when full.

Background process completions appear as collapsible `bash_background` tool entries (`&`).
`/ps` lists root and subagent-owned processes with their handle, state, and
elapsed time, appending `/budget` when a timeout is set. Switching sessions,
`/clear`, or quitting terminates running processes. Handles and live process
state are not restored on restart, but tool results and completion notices
can remain in saved transcripts.

## Keys

Queued prompts are shown dim above the status bar, labeled `Steering:` or
`Follow-up:`, and are appended to the chat only when the agent takes them.
Alt+Up pulls the most recently queued message back into the prompt, prepended
above whatever is already typed; press it repeatedly to recover the rest.
If a run fails or is cancelled, queued messages that were not delivered return
to the prompt as a draft.

- **Enter**: submit the prompt; while the agent is running, add it to the
  steering queue, which is injected as a batch after the next assistant turn or
  tool batch
- **Alt+Enter**: while the agent is running, add the prompt to the follow-up
  queue, which runs one message at a time once the agent yields; otherwise submit
- **Alt+Up**: pop the most recently queued steering/follow-up message back into
  the prompt, above the current draft
- **Tab**: accept the highlighted completion (command, subcommand, file, or model)
- **Shift+Enter**: insert a newline
- **Ctrl+F**: edit the prompt in the configured external editor
- **Alt+X**: open or close the command menu (typing `/` at the start of the prompt opens it too)
- **Up / Down**: cycle through submitted prompt history, including the commands that keep theirs, at the first/last prompt line; in between, move vertically through multiline input
- **Ctrl+P / Ctrl+N**: same as Up / Down in prompts, menus, and list views
- **Ctrl+C**: close a picker or fullscreen view, clear nonempty input, cancel
  a running request or compaction, pause a goal evaluation, or quit (in that
  order). Cancelling a request keeps streamed text, thinking, and partial tool
  output and marks interrupted tools as failed
- **Esc**: toggle the session tree (or close the active menu or modal view)
- **Ctrl+G**: close the active menu or modal view (same cancel behavior as Esc)
- **PageUp / PageDown**: scroll chat by one page, or move five items in an active list
- **Home / End**: jump to the top / bottom of chat, or to the first / last item in an active menu or list
- **Ctrl+PageUp / Ctrl+PageDown**: same as Home / End (chat boundaries or first / last menu item)
- **Mouse wheel**: scroll chat
- **Left mouse drag**: select chat text; click a tool block to toggle its expansion
- **Ctrl+Left mouse click**: open the underlined URL under the pointer in your browser
- **Ctrl+X**: copy the selected text using OSC 52 clipboard integration
- **Ctrl+V**: paste an image, file paths, or text from the system clipboard; pasted images are saved to a temp file path that attaches on submit
- **Ctrl+Left / Ctrl+Right**: move by one word
- **Alt+Backspace**: delete the previous word
- **Shift+Tab**: cycle the selected model's available thinking levels
- **Ctrl+T**: toggle display of thinking traces (hidden by default)
- **Ctrl+B**: while a normal `bash` tool call is running, move it to a background process and continue with its new `bash_1`-style handle
- **Ctrl+O**: expand / collapse all tool results and subagent status details and clear per-block overrides (collapsed by default)
- **Ctrl+A / Ctrl+E**: beginning / end of the current line
- **Ctrl+U**: clear the prompt
- **Ctrl+K**: delete the current prompt line

Arrow keys, Backspace/Delete, and bracketed paste are supported. The
prompt grows with wrapped and explicit lines up to seven rows, with `^` / `v`
indicators for hidden content above or below. Multiline prompts highlight the
current line's text, hl-line-style, without filling the trailing blank space;
an empty cursor line highlights the whole line instead.
The prompt cursor is a filled block that blinks while the terminal window has
focus and is solid otherwise, except that it stays solid while positioned over
existing text inside a line; terminals that do not report focus events always
blink. Typing a character resets the blink timer and keeps the cursor solid
while typing; the blink interval restarts after the last edit. Modal text inputs
(provider login, session rename, MCP tool editing, and MCP add/login screens)
use the same block cursor. Shift+Enter
and Alt+Enter require a terminal that supports the kitty keyboard protocol;
other terminals may report them as plain Enter, so Shift+Enter cannot insert a
newline and Alt+Enter cannot queue a follow-up.

## Model requests

Submitting a prompt sends the current user/assistant history to the selected
model through its cached provider endpoint. Thinking levels come from cached
model metadata
(`capabilities.reasoning.effort`) and fall back to `off/low/medium/high` when a
provider does not advertise them. When a model is selected, the current level is
coerced to the model's default or nearest available level. The client chooses
the model's Anthropic Messages, OpenAI Chat Completions, OpenAI Responses, or
Gemini GenerateContent family, adds the provider's session header, and inserts the
assistant text and thinking into the chat and session history. Thinking blocks
keep their provider replay metadata and are sent back on later turns to the
model that produced them: Anthropic thinking/signature blocks, Chat Completions
reasoning fields, Responses reasoning items, and Gemini thought parts. Thinking
from a different model is dropped. Streamed text, thinking, and tool-call
arguments from the main agent and running subagents feed one rolling five-second
TPS window, estimated at four characters per token until each provider response
reports its exact output count, which corrects the estimate. The numeric field stays five characters wide (`0.000`, `12.34`,
` 1234`). Activity stops, entries age out, and the rate fades to zero.
The context counter updates after each model response, including tool rounds.
`50.00%/272k` means the latest request and response used half of a 272,000-token
window. Cached input counts once. When usage is missing, `~` marks an estimate
based on the model-visible history, system prompt, tools, and response. Estimates
are saved for resume and compaction but never added to billed token or cache totals.
If the window is unknown, the counter shows the token count followed by `/?`.

Provider usage updates session cost using the cached base per-million-token rates. Chat Completions, Anthropic
Messages, OpenAI Responses, and Gemini GenerateContent stream native deltas
incrementally without word-splitting or artificial delays. Usage entries are persisted, so cost is restored on resume. Requests run on a
background thread so the status bar can show the fixed-width state: `new`,
`done`, `work`, `thnk`, `tool`, `comp`, or `eval`, with a reserved single-cell
spinner slot.

A cache miss above the 1024-token noise floor appends an in-chat notice with the
re-billed prompt tokens and extra cost; miss totals are stored in session usage
entries. Compaction summarizes older turns into a structured checkpoint, keeps
roughly the most recent 20k tokens, and stores the checkpoint as a session
entry.

## System prompt

qw loads a system prompt from the first available location:

1. `<cwd>/.qw/SYSTEM.md`
2. `<cwd>/SYSTEM.md`
3. `~/.local/share/qw/SYSTEM.md`

If no system prompt exists, a small built-in qw prompt is used. The assembled
prompt also includes the current working directory; tool schemas are sent
separately with each request. This repository includes an example `SYSTEM.md`.

## Tools

The model receives a built-in `bash` tool. It runs commands with `bash -lc` in
the session working directory, combines stdout/stderr as they
stream in, and reports nonzero exits as tool errors. The timeout is optional
with no default: a positive number of seconds, rejected outright if non-finite,
not positive, or above 2147483.647. Output is capped at the last 2000 lines or
50 KiB; when truncated, the footer reports the shown line range and the full
output is saved under `~/.local/share/qw/tool-output/`. Tool calls appear in the
chat while the provider is still streaming their arguments: the heading renders
the arguments received so far, keeping every completed JSON field and any string
still arriving, with the pending background and a `streaming` counter. The
completed call replaces that entry in place, and a failed or cancelled request
drops the preview without sending or saving it. They also appear as execution
starts; with detailed tool output enabled, stdout/stderr is
shown incrementally while the command runs, and expanded logs display only the
last 15 lines with an omitted-line count. The completed output is persisted
once the command finishes. A command that is aborted reports `Command aborted` and is
marked as a failed tool, and a timeout reports `Command timed out after <seconds> seconds`. Tool calls
show a right-aligned counter: `elapsed/timeout` when a timeout budget is set,
or just the elapsed time when none is. Calls that finish in under 0.25 seconds
omit the elapsed time unless a budget is set. The elapsed side counts up while
the command runs, and the right side is the command's configured timeout. Bash entries
render as `$ <command>` and use the error
background when the command exits nonzero.
The built-in `view_image` tool reads an image file (`path` relative to the
session working directory or absolute) and returns it as an image content
block for the model. Its transcript heading is a bold `*` followed by the file
path, and expanding the entry renders the image in the terminal as colored
unicode shade art using `artem`. Unsupported or unreadable files are reported as tool errors.
The bash tool's `parallel` flag (default false) tells qw a call is safe to run
concurrently with other parallel calls in the same batch. A tool call is
dispatched as soon as its streamed arguments form a complete JSON value, while
the rest of the response is still arriving, and calls still dispatch in model
call order. Consecutive parallel-safe calls execute together up to the next
unsafe call; the unsafe call waits for the running calls, then runs alone, and
the pattern repeats. Results always stay in call order. Each call in the batch
appears in the chat immediately; calls waiting behind an unsafe barrier show a
`pending` counter until they start. Calls whose arguments never become complete
JSON while streaming are dispatched when the response finishes. Tools expose
`QW_SESSION_ID`, `QW_SESSION_FILE`, `QW_MODEL`, and `QW_REASONING_LEVEL` to
the command. Ctrl+C cancels the running tool's process
group as well as detaching the provider run, while keeping the partial output
already streamed into the chat.

## MCP

qw connects to [Model Context Protocol](https://modelcontextprotocol.io)
servers over stdio and streamable HTTP and exposes their tools to the model.
Configuration uses the shared `mcpServers` JSON shape:

- `~/.config/qw/mcp.json` for user-level servers (the configuration directory)
- `<cwd>/.qw/mcp.json` for project servers

A project entry with `command` or `url` replaces a user entry with the same
name. A project entry with only `enabled`, `exposure`, `toolExposure`,
`toolOverrides`, `toolNames`, or `toolDescriptions` keeps the user server's
transport, environment, headers, and auth and overrides just those fields;
`/mcp` saves later changes to that override. Existing `mcp.json`
files from other clients can be copied over. Server names use letters, digits,
`_`, and `-`; names that differ only in `-` and `_` share a namespace and cannot
both be configured.

```json
{
  "mcpServers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "."]
    },
    "docs": {
      "url": "https://example.com/mcp",
      "headers": { "Authorization": "Bearer ${DOCS_TOKEN}" },
      "description": "Search the product documentation",
      "exposure": "direct"
    }
  }
}
```

Stdio servers accept `command`, `args`, `env`, and `cwd`; relative `cwd` values
resolve against the session directory, and a leading `~/` in `command`, `args`,
or `cwd` names the home directory. HTTP servers accept `url` and `headers` (and
`auth: { "provider": "<name>" }` in the user-level file to send a `/providers`
credential as a bearer token). `env` and `headers` values expand `${NAME}` or
`$NAME` environment variables, and a value starting with `!` runs that shell
command and uses its trimmed stdout. Missing variables or failed commands are
reported on the server. `timeout` is a positive number of seconds per request
(default 60), and `enabled: false` keeps a server configured without connecting.
Use the final streamable HTTP URL. Legacy SSE endpoints and HTTP redirects
are rejected, so a redirect cannot forward configured credentials to a new
server. URLs must not contain embedded usernames, passwords, or fragments.

Only open trusted projects: enabled project servers can launch commands or
resolve environment variables as soon as qw starts, before the first prompt.

`protocol` is `"auto"` (default) or `"2026-07-28"`. With `auto`, qw starts with
the `initialize` handshake and, when a server rejects it, asks with
`server/discover` and speaks the stateless `2026-07-28` revision. A stdio
server that exits after rejecting `initialize` is started once more with the
stateless revision. Stateless requests carry the protocol version, client
info, and client capabilities in `_meta`; `input_required` results (for example
`roots/list`) are answered and sent again, and HTTP requests mirror the method,
name, and `x-mcp-header`-annotated tool arguments into `Mcp-Method`,
`Mcp-Name`, and `Mcp-Param-*` headers. Tools with invalid `x-mcp-header`
annotations are excluded on stateless HTTP; a header mismatch re-lists the
tools and sends the call once more.

HTTP servers without an `Authorization` header and without `auth` authenticate
with OAuth. A server that answers 401 is shown as needing sign-in; press `l` in
`/mcp` to run the authorization-code flow with PKCE. qw opens the browser and
listens on a loopback callback (`http://127.0.0.1:<port>/callback` by default),
and the sign-in screen also accepts a redirected URL pasted from another
machine. MCP OAuth requires HTTPS except for loopback addresses. The PKCE
verifier stays in memory; tokens and dynamic client registration live in
`~/.local/share/qw/mcp-auth.json`, keyed by server namespace and URL. Access
tokens are refreshed before expiry and once after a 401; a 403 with
`insufficient_scope` asks for sign-in again. `L` removes stored credentials.
Dynamic client registration is used unless `oauth.clientId` (and optional
`oauth.clientSecret`, including `${NAME}` or `!command` values) is configured.
Other `oauth` fields mirror pi: `callbackPort`, `callbackUrl`, `scope`,
`clientName`, `clientRegistration` (`"auto"` or `"dcr"`; `"cimd"` is not
supported by qw), and `authServerMetadataUrl`.

Each server tool is named `mcp__<server>__<tool>`, with characters other than
letters, digits, and `_` replaced by `_`. Names are limited to 64 characters and
colliding names within a server and overlong names get a deterministic hash
suffix. If names still collide across servers, neither tool is advertised.
Set the server's `exposure` or override individual tools in `toolExposure` using their original
server names. Exact names take precedence over `*` patterns.

Per-tool `toolOverrides` maps each server's original tool name to an object
with optional `name` and `description` strings plus optional `mcpPrefix` and
`providerPrefix` booleans (default `true`). `name` replaces the `<tool>` segment
in the exposed `mcp__<server>__<tool>` name, while `mcpPrefix` and
`providerPrefix` independently toggle the `mcp__` and `<server>__` prefixes,
so a tool can be exposed as `mcp__<server>__x`, `mcp__x`, `<server>__x`, or
`x`. Sanitization and collision hashing still apply, and calls still route to
the original tool. `description` replaces the description shown to the model
and in `/mcp`; empty or default values reset the override. `toolNames` and
`toolDescriptions` are accepted as shorthand maps and folded into
`toolOverrides` when edited. In the `/mcp` tool picker, `n` edits the name,
`d` edits the description, `e` edits all fields, and `m`/`p` toggle the two
prefixes; in the edit form, move with Up/Down/Tab and toggle prefixes with
Left/Right/Space. Enter saves and Esc cancels.

- `direct` (default): include the tool in the initial model request.
- `search`: omit the tool initially. When connected servers offer searchable
  tools, the model gets `tool_search` and can search by tool name, server name,
  or description. Matches are added to the next request and stay available for
  the rest of that run. Discovery does not execute the tools, and a new run
  starts with no search results revealed.
- `hidden`: omit the tool from declarations and search, and reject direct calls.

Existing `codemode` settings are read as `direct`, while `deferred` and
`codemode-deferred` are read as `search`. Newly enabled tools become available
on the next run. Hiding a tool or disabling its server also stops it from being
returned by search, declared in later requests, or invoked in an active run.
Tool results can include text and images. Images appear as markers in the
transcript and are forwarded to vision-capable models; invalid images are
replaced by an omission notice. Binary non-image resources are saved under
`~/.local/share/qw/tool-output/`. Text over 20 KiB keeps its start and end
around a truncation marker and the full text is saved in the same directory.
MCP connections stay open across turns and a failed connection is retried on
a later turn or with `/mcp`.

Server metadata is cached heavily. The negotiated protocol version,
capabilities, server info, instructions, and tool list are kept in memory for
the whole session and persisted under `~/.local/share/qw/cache/mcp/`, keyed by
the server configuration fingerprint. Reconnecting with matching protocol and
capabilities reuses the cached tool list instead of calling `tools/list` again,
and `/mcp` shows cached tools and capabilities even when a server is offline,
needs sign-in, or is disabled. `r` reconnects one server with a fresh tool
list, and `R` reconnects all enabled servers and refreshes their caches.
OAuth refreshes use the authorization-server metadata saved with the grant.
Changing `oauth.clientId` or `oauth.authServerMetadataUrl` requires signing in
again. Existing configurations with either field may need a one-time sign-in
after upgrading.

## Vision and images

qw sends images to vision-capable models as content blocks alongside text,
following pi's behavior:

- Image files referenced with `@path` in a prompt (for example `@shot.png`) are
  attached as images on submit, including when queued for steering or follow-up.
  Text-only models receive
  `(image omitted: model does not support images)` instead.
- `Ctrl+V` reads an image from the Wayland or X11 clipboard, saves it under the
  temp directory as a private `qw-clipboard-*.png` (or jpg/gif/webp/bmp), and
  inserts its path so submitting the prompt attaches it. Clipboard text and
  copied file paths fall back to plain insertion.
- MCP tool results and image resources are forwarded as image blocks; binary
  non-image resources still save to `~/.local/share/qw/tool-output/`.
- Tool results with images reach the model as image content (or a tool image
  placeholder for text-only models). The built-in `view_image` tool attaches a
  local image file this way.

Images are detected by magic bytes (`png`, `jpeg`, `gif`, `webp`, `bmp`).
Unsupported formats are converted to PNG when possible. Large images are
resized to fit 2000×2000 and a 4.5 MiB base64 payload (JPEG quality 80, trying
PNG/JPEG and shrinking until they fit), with a dimension hint appended when
coordinates need mapping back to the original. Images are encoded once when
they enter history and stored as base64 content blocks in the session JSONL;
`/export` includes image markers. The chat transcript renders image markers
(`[image 1: image/png · 12KB]`) for most tools, while an expanded `view_image`
entry renders the image inline as colored unicode art.

Provider catalogs supply model input modalities: OpenRouter's
`architecture.input_modalities`, OpenCode Go's `modalities.input`, and
Bifrost's and llama.cpp's architecture input modalities, with model-family
fallbacks for OpenAI/Plan and older cached catalogs. Providers serialize images
natively: Anthropic image/source blocks, Chat Completions `image_url` data URLs,
Responses `input_image` blocks, and Gemini `inlineData` parts (including
multimodal function responses for Gemini 3+).

## Sessions

Sessions are append-only JSONL trees stored under
`~/.local/share/qw/sessions/--<encoded-cwd>--/`. A file is created lazily once
the first user or assistant message is appended. Entries carry ids and parent
ids. Resuming selects the most recently appended entry and follows its
parent chain. Removing a session from the picker moves it to
`~/.local/share/qw/archive/--<encoded-cwd>--/` as a gzip-compressed JSONL file,
with any referenced agent trees stored alongside it under a matching `.agents`
directory, and the private workspace of a session started from the home
directory under a matching `.workspace` directory. The original is removed only
after the compressed archive and its bundles are safely written. Restoring an
archive restores all of them, validates them first, and assigns fresh
agent-tree IDs; permanent archive deletion removes the session archive and both
bundles.
Archive filenames encode created and modified timestamps, session id, message
count, and a display slug. The resume screen reads the archived header when
available so project paths containing hyphens remain intact. Explicit permanent
deletion of an archived session is available from the picker. Entering an
archived session restores it to the live directory and resumes it. Messages,
model changes, thinking levels, and session names are restored on resume. Branch
points reuse the stored tree, so branching never rewrites earlier
entries.

If qw is started from the home directory, it never works in the home directory
itself: each session gets its own private workspace below `workspace` in the
data directory (`~/.local/share/qw/workspace` by default), so two sessions never
share files. Those sessions still share one project entry for the session
picker and the archive, and archiving a session takes its workspace along while
restoring puts it back. A session that was never saved gives its empty
workspace back when it is replaced or when qw exits. Relative `--session` file
paths and `--session-dir` still resolve from the directory you launched qw in.

Startup flags:

- `--continue`, `-c`: continue the most recent session for this directory
- `--resume`, `-r`: open the session picker
- `--session <path|id>`: open a session by path, full ID, or unique ID prefix
- `--session-dir <dir>`: override the session storage directory
- `--no-session`: run without persisting; `/resume` is unavailable

## Providers

qw supports OpenAI, OpenAI Plan, OpenCode Go, Bifrost, llama.cpp, and
OpenRouter. Credentials are stored in
`~/.local/share/qw/auth.json` with `0600` permissions, and model/endpoint
catalogs are cached under `~/.local/share/qw/cache/`. Stored credentials take
priority over environment variables. Provider and per-model visibility preferences, along with
the default model saved from `/models`, are stored in
`~/.local/share/qw/provider-settings.json`.

Use `/providers` and press `r` to refresh a catalog. Public catalog requests do
not require a key; when a credential is available it is sent as
`Authorization: Bearer ...`.

### Abliteration

Abliteration refreshes `https://api.abliteration.ai/v1/models` and uses its
OpenAI-compatible `https://api.abliteration.ai/v1/chat/completions` endpoint.
Set `ABLITERATION_API_KEY` or `ABLIT_KEY`, or log in through `/providers`. The
catalog keeps ready, available, tool-capable text models, including image
support and per-million-token costs from the catalog pricing. Model-specific
reasoning levels and defaults cover the documented `arlen-1` and
`abliterated-model` families, with `off` sent as `reasoning_effort: "none"`.

### OpenAI

OpenAI refreshes `https://api.openai.com/v1/models` and uses the OpenAI
Chat Completions API. Set `OPENAI_API_KEY` or log in through `/providers`.
The model catalog filters out non-chat models. Where the catalog omits a
context limit, qw uses model-family defaults. Refresh older catalogs with `r`
in `/providers` to replace the former uniform 128k default.

### OpenAI Plan

OpenAI Plan uses the ChatGPT subscription Codex Responses endpoint. Select it in
`/providers` and press Enter to start browser OAuth; after signing in, paste the
redirect callback URL into the prompt (this also works when the local redirect
cannot be opened). Access and refresh tokens, expiry, and ChatGPT account ID are
stored in the protected auth file, and expired access tokens are refreshed
automatically. These subscription models are separate from `OPENAI_API_KEY` and
the OpenAI API-key provider. The context counter and auto-compaction use the
plan catalog's active window, clamping it to the maximum and falling back to
that maximum or 272k when the active window is unavailable.

### OpenCode Go

OpenCode Go refreshes `https://opencode.ai/inference/go/v1/models` and records
each model's API family and base URL. `OPENCODE_API_KEY` and
`OPENCODE_ZEN_API_KEY` are checked when no stored credential exists.

### Bifrost

Bifrost login asks for the gateway URL and then an API key. Bare `host:port`
values are normalized to the OpenAI-compatible
`/openai/v1` mount. The default is `http://localhost:8080/openai/v1`; local
gateways may leave the key blank. `BIFROST_URL` and `BIFROST_API_KEY` provide the
same configuration without an interactive login.

Bifrost supplies context/output limits when available, with compatible
fallbacks. Reasoning uses explicit capability flags when present and conservative
model-family hints otherwise.

### llama.cpp

llama.cpp uses the OpenAI-compatible endpoint of a local `llama-server`,
defaulting to `http://127.0.0.1:8080/v1`. Login asks for the server URL and then
an API key; local servers may leave the key blank. `LLAMACPP_URL` and
`LLAMACPP_API_KEY` provide the same configuration without an interactive
login. Like Bifrost, the cached catalog is available without a stored
credential.

Refresh reads the server's `/models` listing. Context limits come from the
launch arguments of a router server (`--ctx-size`), falling back to the
advertised or trained (`meta.n_ctx_train`) window. Thinking levels map to the
`reasoning_effort` request field, where `off` is sent as `none` and turns
thinking off on every chat template.

### OpenRouter

OpenRouter refreshes `https://openrouter.ai/api/v1/models` and uses
`https://openrouter.ai/api/v1/chat/completions` for inference. Set
`OPENROUTER_API_KEY` or log in through `/providers`. The catalog keeps full
model IDs and includes tool-capable models, with per-token prices converted to
per-million-token rates. Newer reasoning
effort/default metadata is used when available, with `supported_parameters` as
the fallback. Both streaming and tool calls use the existing OpenAI-compatible
request path.

## Configuration

qw reads `~/.config/qw/config.toml`. The first launch creates it from the bundled
defaults. You can also initialize it explicitly without starting the TUI:

```sh
qw --init-config
```

Automatic first-launch creation never overwrites an existing configuration.
Running `qw --init-config` explicitly resets the file to the bundled defaults.
Omitted settings use the built-in defaults. The default model is not
configured here; select it in `/models` and press Ctrl+S, which stores it in
`provider-settings.json`.

```toml
[general]
editor = "emacs -nw"
max_subagents = 5
max_async_processes = 16

[theme]
fg = "#000000"
bg = "#add8e6"
accent = "#0000cd"
cursor = "#ff0000"
highlight = "#66cdaa"
fg_light = "#5f6b70"
tool_bg = "#b1e2b1"
tool_pending_bg = "#ffd9a0"
tool_running_bg = "#ffef00"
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
command names, a cyan hl-line-style prompt line highlight, Blue3 keywords,
Magenta4 strings, red functions, `#b35caf` builtins, and teal constants. Tool
calls are light orange (`tool_pending_bg`) while they come in from the
provider and wait to start, traffic-light yellow (`tool_running_bg`) while they
run, green when they succeed, and red when they fail. Inline code, headings, links, list markers,
and muted text follow the same palette.

Syntax colors are resolved per language. Fence labels, syntax names, and file
extensions are matched case-insensitively; a `[syntax.languages.<name>]` table
only overrides the keys it sets and inherits everything else from
`[syntax.default]`. Rust's grammar scopes `let` and primitive types as
`storage.type`, so Rust uses the keyword color for `storage` by default; an
explicit `storage` override wins.

The editor command supports shell-style quoting but is not evaluated by a
shell. Ctrl+F suspends the TUI, opens a temporary `prompt.md`, and resumes with
the edited text after a successful exit. Failures leave the prompt unchanged.

`max_subagents` (default 5) caps how many subagents run concurrently; the root
agent does not consume a slot. `max_async_processes` (default 16) caps how many
background shell processes can run concurrently. Both must be at least 1.

## Architecture

- `app`: input state, keybindings, cancellation, and app actions
- `chat`: chat event types and anchored scrolling
- `editor`: Unicode-grapheme-safe multiline editing and wrapping
- `harness`: replaceable `Harness` trait plus dummy and live implementations
- `highlight`: cached syntect/two-face full Markdown and fenced-code rendering for assistant and user messages
- `mcp`: MCP configuration, stdio/streamable HTTP client, tool naming, and connection management
- `menu`: shared command and `@` file-mention completion menu
- `open`: opens URLs with the platform launcher, shared by browser sign-in and chat links
- `providers`: provider registry and implementations, auth, visibility, and cached catalogs
- `session`: append-only JSONL session storage, listing, continue, and resume
- `system_prompt`: project/global system prompt discovery
- `tools`: built-in tool specifications and the bash runner
- `runtime`: terminal lifecycle, event dispatch, and external-editor resume
- `ui`: cached Ratatui rendering; stable frames use visible rows and appends are incremental
- `config` / `theme`: validated TOML configuration and color conversion

Highlighting uses [syntect](https://github.com/trishume/syntect) with
[bat's two-face grammars](https://github.com/CosmicHorrorDev/two-face) and the
configurable palette described above.

User prompt blocks and sticky prompts use two cells of horizontal content padding.

Assistant and user Markdown supports headings, emphasis, inline code, links,
lists, blockquotes, rules, GFM tables, and fenced code with Python, Rust, Lua,
SystemVerilog, Markdown, C/C++, Bash, TOML, JSON, YAML, TypeScript, and other
bundled bat grammars. Parsing uses `pulldown-cmark`; thinking blocks remain plain
italic text. Mermaid fences render as terminal diagrams through Merman's full
ASCII backend. Link text and bare URLs are underlined, and Ctrl+click opens the
URL under the pointer. Relative Markdown links stay inert. Tables shrink their
widest columns to the width the chat leaves them, ellipsizing cells that still
do not fit.

Configuration resets use a same-directory temporary file and atomic rename.
Automatic creation uses exclusive file creation so concurrent launches cannot
overwrite user changes. No unsafe Rust is used in qw itself.
