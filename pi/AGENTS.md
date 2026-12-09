# pi cfg
this folder contains configuration for the `pi` agent harness. pi directory is `~/.pi/agent/`

## rules
- do not edit this `AGENTS.md` file
- do not edit `install.sh` unless specifically asked
- ignore all files in `unused/`

## docs
- You can inspect PI_* environment variables for current model and session details. Pi documentation (read only when the user asks about the harness itself, its SDK, extensions, themes, skills, or TUI):
- pi packages are stored at `~/.pi/agent/install/releases/<latest>/`
- Main documentation: <pkg>/README.md
- Additional docs: <pkg>/docs
- Examples: <pkg>/examples (extensions, custom tools, SDK)
- When reading pi docs or examples, resolve docs/... under Additional docs and examples/... under Examples, not the current working directory
- When asked about: extensions (docs/extensions.md, examples/extensions/), themes (docs/themes.md), skills (docs/skills.md), prompt templates (docs/prompt-templates.md), TUI components (docs/tui.md), keybindings (docs/keybindings.md), SDK integrations (docs/sdk.md), custom providers (docs/custom-provider.md), adding models (docs/models.md), packages (docs/packages.md), environment variables (docs/environment-variables.md), MCP servers (docs/mcp.md), codemode scripts and non-LLM models such as classifiers and image models (docs/codemode.md)
- Before implementing harness changes, read the relevant docs and examples in full, following related cross-references.
