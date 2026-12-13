use crate::chat::{ChatItem, Timing};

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

pub fn execute(command: &SlashCommand) -> ChatItem {
    match command.name {
        "help" => ChatItem::Assistant(HELP_MARKDOWN.into()),
        "tree" => ChatItem::System {
            name: "commands".into(),
            params: "tree".into(),
            body: "Use the session tree to navigate user queries.".into(),
            timing: Timing::new(0, 0),
        },
        "models" => ChatItem::System {
            name: "commands".into(),
            params: "models".into(),
            body: "Select a model from the provider catalogs.".into(),
            timing: Timing::new(0, 0),
        },
        "providers" => ChatItem::System {
            name: "commands".into(),
            params: "providers".into(),
            body: "Manage provider login, logout, and endpoint refresh.".into(),
            timing: Timing::new(0, 0),
        },
        "branch" => ChatItem::System {
            name: "commands".into(),
            params: "branch".into(),
            body: "Branch at an earlier prompt.".into(),
            timing: Timing::new(0, 0),
        },
        "fork" => ChatItem::System {
            name: "commands".into(),
            params: "fork".into(),
            body: "Fork a session at an earlier prompt.".into(),
            timing: Timing::new(0, 0),
        },
        "clone" => ChatItem::System {
            name: "commands".into(),
            params: "clone".into(),
            body: "Clone the current session.".into(),
            timing: Timing::new(0, 0),
        },
        "export" => ChatItem::System {
            name: "commands".into(),
            params: "export".into(),
            body: "Export the session as Markdown.".into(),
            timing: Timing::new(0, 0),
        },
        "compact" => ChatItem::System {
            name: "commands".into(),
            params: "compact".into(),
            body: "Compact the conversation into a context checkpoint.".into(),
            timing: Timing::new(0, 0),
        },
        "share" => ChatItem::System {
            name: "commands".into(),
            params: "share".into(),
            body: "Copy the session Markdown to the clipboard.".into(),
            timing: Timing::new(0, 0),
        },
        "resume" => ChatItem::System {
            name: "commands".into(),
            params: "resume".into(),
            body: "Resume a saved session.".into(),
            timing: Timing::new(0, 0),
        },
        "clear" => ChatItem::System {
            name: "commands".into(),
            params: "clear".into(),
            body: "Start a new root in the current session.".into(),
            timing: Timing::new(0, 0),
        },
        "new" => ChatItem::System {
            name: "commands".into(),
            params: "new".into(),
            body: "Start a new session.".into(),
            timing: Timing::new(0, 0),
        },
        "name" => ChatItem::System {
            name: "commands".into(),
            params: "name".into(),
            body: "Set the current session name.".into(),
            timing: Timing::new(0, 0),
        },
        _ => ChatItem::System {
            name: "commands".into(),
            params: command.name.into(),
            body: format!("Unknown command: {}", command.name),
            timing: Timing::new(0, 0),
        },
    }
}

const HELP_MARKDOWN: &str = r#"| Key | Action |
|:-----|:-------|
| Enter | Submit prompt |
| Shift+Enter | Insert newline |
| Ctrl+G | Open external editor |
| Ctrl+C | Clear input, cancel model, or quit |
| Esc | Quit |
| Ctrl+A / Ctrl+E | Move to prompt line start / end |
| Ctrl+U | Clear prompt |
| Ctrl+K | Delete current prompt line |
| Ctrl+Left / Ctrl+Right | Move by word |
| Alt+Backspace | Delete previous word |
| PageUp / PageDown | Scroll chat by page |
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
