use crate::chat::ChatItem;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: &'static str,
    pub description: &'static str,
}

pub const COMMANDS: &[SlashCommand] = &[
    SlashCommand {
        name: "help",
        description: "Show keybindings",
    },
    SlashCommand {
        name: "tree",
        description: "Browse the session tree",
    },
    SlashCommand {
        name: "models",
        description: "Select the model",
    },
    SlashCommand {
        name: "resume",
        description: "Resume a saved session",
    },
    SlashCommand {
        name: "new",
        description: "Start a new session",
    },
    SlashCommand {
        name: "clear",
        description: "Start a new root in this session",
    },
    SlashCommand {
        name: "name",
        description: "Name the current session",
    },
    SlashCommand {
        name: "branch",
        description: "Branch at an earlier prompt",
    },
    SlashCommand {
        name: "fork",
        description: "Fork a session at an earlier prompt",
    },
    SlashCommand {
        name: "clone",
        description: "Clone the current session",
    },
    SlashCommand {
        name: "export",
        description: "Export the session as Markdown",
    },
    SlashCommand {
        name: "compact",
        description: "Compact the conversation",
    },
    SlashCommand {
        name: "share",
        description: "Copy the session Markdown",
    },
    SlashCommand {
        name: "providers",
        description: "Manage model providers",
    },
];

pub fn candidates(editor_text: &str) -> Vec<&'static SlashCommand> {
    let Some(query) = editor_text.strip_prefix('/') else {
        return Vec::new();
    };
    let query = query.split_whitespace().next().unwrap_or_default();
    COMMANDS
        .iter()
        .filter(|command| command.name.starts_with(query))
        .collect()
}

pub fn help() -> ChatItem {
    ChatItem::Assistant(HELP_MARKDOWN.into())
}

const HELP_MARKDOWN: &str = r#"| Key | Action |
|:-----|:-------|
| Enter | Submit prompt |
| Shift+Enter | Insert newline |
| Ctrl+G | Open external editor |
| Ctrl+C | Clear input, cancel model, or quit |
| Esc | Toggle session tree |
| Ctrl+A / Ctrl+E | Move to prompt line start / end |
| Ctrl+U | Clear prompt |
| Ctrl+K | Delete current prompt line |
| Ctrl+Left / Ctrl+Right | Move by word |
| Alt+Backspace | Delete previous word |
| PageUp / PageDown | Scroll chat by page, or move five items in a list |
| Ctrl+PageUp / Ctrl+PageDown | Previous / next user prompt |
| Home / End | Jump to chat top / bottom |
| Mouse wheel | Scroll one chat line |
| Left mouse drag | Select chat text |
| Ctrl+X | Copy selected text |
| Ctrl+T | Toggle thinking traces |
| Ctrl+O | Expand / collapse tool results |
| Shift+Tab | Cycle thinking level |
| /help | Show this table |
| /tree | Browse and jump between user queries |
| /models | Select a model (Ctrl+S saves it as the default) |
| /resume | Resume a saved session |
| /new | Start a new session |
| /clear | Start a new root in the current session |
| /name <name> | Name the current session |
| /branch | Branch at an earlier prompt |
| /fork | Fork into a new session at an earlier prompt |
| /clone | Clone the current session |
| /export | Export the session as Markdown |
| /compact | Compact the conversation into a checkpoint |
| /share | Copy the session Markdown |
| /providers | Manage provider login, auth, and cached endpoints |
| @ | Fuzzy-search and mention a project file |
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_commands_and_help_contains_keybindings() {
        assert_eq!(candidates("/").len(), 14);
        assert_eq!(candidates("/he")[0].name, "help");
        assert!(candidates("/other").is_empty());
        assert!(HELP_MARKDOWN.contains("| Key | Action |"));
        assert!(HELP_MARKDOWN.contains("Ctrl+O"));
    }
}
