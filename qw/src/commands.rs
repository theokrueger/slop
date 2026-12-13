#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SlashCommand {
    pub name: &'static str,
    pub description: &'static str,
}

pub const COMMANDS: &[SlashCommand] = &[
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_available_commands() {
        assert_eq!(candidates("/").len(), 11);
        assert_eq!(candidates("/tr")[0].name, "tree");
        assert!(candidates("/he").is_empty());
        assert!(candidates("/fork").is_empty());
        assert!(candidates("/clone").is_empty());
        assert!(candidates("/other").is_empty());
    }
}
