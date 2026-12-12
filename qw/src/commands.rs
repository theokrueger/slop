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
        name: "dummy1",
        description: "Dummy command 1",
    },
    SlashCommand {
        name: "dummy2",
        description: "Dummy command 2",
    },
    SlashCommand {
        name: "dummy3",
        description: "Dummy command 3",
    },
    SlashCommand {
        name: "dummy4",
        description: "Dummy command 4",
    },
    SlashCommand {
        name: "dummy5",
        description: "Dummy command 5",
    },
    SlashCommand {
        name: "dummy6",
        description: "Dummy command 6",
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
        name if name.starts_with("dummy") => ChatItem::System {
            name: "dummy".into(),
            params: command.name.into(),
            body: format!("Dummy command `{name}` executed."),
            timing: Timing::new(0, 0),
        },
        "tree" => ChatItem::System {
            name: "commands".into(),
            params: "tree".into(),
            body: "Use the session tree to navigate user queries.".into(),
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
| @ | Fuzzy-search and mention a project file |
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_commands_and_help_contains_keybindings() {
        assert_eq!(candidates("/").len(), 8);
        assert_eq!(candidates("/he")[0].name, "help");
        assert!(candidates("/other").is_empty());
        assert!(HELP_MARKDOWN.contains("| Key | Action |"));
        assert!(HELP_MARKDOWN.contains("Ctrl+O"));
    }
}
