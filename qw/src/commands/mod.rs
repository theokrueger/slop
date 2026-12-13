//! Prompt commands. Each command lives in its own module and implements
//! [`Command`].

use crate::app::App;

mod branch;
mod clear;
mod compact;
mod export;
mod models;
mod name;
mod new;
mod providers;
mod resume;
mod retry;
mod tree;

/// One prompt command.
pub trait Command: Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn execute(&self, app: &mut App, full_text: &str);
}

pub static COMMANDS: &[&dyn Command] = &[
    &branch::Branch,
    &clear::Clear,
    &compact::Compact,
    &export::Export,
    &models::Models,
    &name::Name,
    &new::New,
    &providers::Providers,
    &resume::Resume,
    &retry::Retry,
    &tree::Tree,
];

pub fn find(name: &str) -> Option<&'static dyn Command> {
    COMMANDS
        .iter()
        .copied()
        .find(|command| command.name() == name)
}

pub fn candidates(editor_text: &str) -> Vec<&'static dyn Command> {
    let query = editor_text.split_whitespace().next().unwrap_or_default();
    COMMANDS
        .iter()
        .copied()
        .filter(|command| command.name().starts_with(query))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_available_commands() {
        assert_eq!(candidates("").len(), 11);
        assert_eq!(candidates("")[0].name(), "branch");
        assert_eq!(candidates("tr")[0].name(), "tree");
        assert!(candidates("/tr").is_empty());
        assert!(candidates("he").is_empty());
        assert!(candidates("fork").is_empty());
        assert!(candidates("clone").is_empty());
        assert!(candidates("sh").is_empty());
        assert!(candidates("other").is_empty());
        assert_eq!(find("models").map(Command::name), Some("models"));
        assert!(find("missing").is_none());
    }

    #[test]
    fn commands_are_alphabetical() {
        let names = COMMANDS
            .iter()
            .map(|command| command.name())
            .collect::<Vec<_>>();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        assert_eq!(names, sorted);
    }

    #[test]
    fn command_names_are_unique_and_described() {
        let names = COMMANDS
            .iter()
            .map(|command| command.name())
            .collect::<std::collections::HashSet<_>>();
        assert_eq!(names.len(), COMMANDS.len());
        assert!(
            COMMANDS
                .iter()
                .all(|command| !command.description().is_empty())
        );
    }
}
