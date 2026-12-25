//! Prompt commands. Each command lives in its own module and implements
//! [`Command`].

use crate::app::App;

mod aside;
mod branch;
mod clear;
mod compact;
mod export;
mod goal;
mod mcp;
mod models;
mod name;
mod new;
mod providers;
mod ps;
mod resume;
mod retry;
mod tree;

/// One prompt command.
pub trait Command: Sync {
    fn name(&self) -> &'static str;
    fn description(&self) -> &'static str;
    fn execute(&self, app: &mut App, full_text: &str);

    /// Arguments and subcommands this command accepts. The completion menu
    /// walks the tree one token at a time, so nesting works to any depth.
    fn arguments(&self) -> &'static [ArgCompletion] {
        &[]
    }

    /// Whether running this command keeps its invocation in the prompt
    /// history, where Up and Down cycle back to it. Commands that only open a
    /// view or change local state stay out of the history.
    fn saves_history(&self) -> bool {
        false
    }
}

/// What selecting an argument completion means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ArgKind {
    /// A literal subcommand or value inserted into the prompt.
    Value,
    /// A required free-form argument shown as `<name>`.
    Placeholder,
}

/// One completable argument or subcommand.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArgCompletion {
    pub value: &'static str,
    pub description: &'static str,
    pub kind: ArgKind,
    pub children: &'static [ArgCompletion],
}

impl ArgCompletion {
    /// A terminal value with no further suggestions.
    pub const fn value(value: &'static str, description: &'static str) -> Self {
        Self {
            value,
            description,
            kind: ArgKind::Value,
            children: &[],
        }
    }

    /// A subcommand that opens another completion level.
    pub const fn subcommand(
        value: &'static str,
        description: &'static str,
        children: &'static [ArgCompletion],
    ) -> Self {
        Self {
            value,
            description,
            kind: ArgKind::Value,
            children,
        }
    }

    /// A free-form argument placeholder such as `<goal>`.
    pub const fn placeholder(value: &'static str, description: &'static str) -> Self {
        Self {
            value,
            description,
            kind: ArgKind::Placeholder,
            children: &[],
        }
    }
}

/// Completions for the token currently being typed after `args`.
pub fn argument_completions(command: &str, args: &str) -> Vec<ArgCompletion> {
    let Some(command) = find(command) else {
        return Vec::new();
    };
    resolve_arguments(command.arguments(), args)
        .into_iter()
        .copied()
        .collect()
}

fn resolve_arguments<'a>(nodes: &'a [ArgCompletion], args: &str) -> Vec<&'a ArgCompletion> {
    let ends_with_space = args.is_empty() || args.ends_with(char::is_whitespace);
    let tokens = args.split_whitespace().collect::<Vec<_>>();
    let complete = if ends_with_space {
        tokens.len()
    } else {
        tokens.len().saturating_sub(1)
    };

    let mut current = nodes;
    for token in &tokens[..complete] {
        let Some(next) = current
            .iter()
            .find(|node| node.kind == ArgKind::Value && node.value == *token)
        else {
            return Vec::new();
        };
        current = next.children;
    }

    let partial = tokens.get(complete).copied().unwrap_or_default();
    current
        .iter()
        .filter(|node| node.value.starts_with(partial))
        .collect()
}

pub static COMMANDS: &[&dyn Command] = &[
    &aside::Aside,
    &branch::Branch,
    &clear::Clear,
    &compact::Compact,
    &export::Export,
    &goal::Goal,
    &mcp::Mcp,
    &models::Models,
    &name::Name,
    &new::New,
    &providers::Providers,
    &ps::Ps,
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
    let token = editor_text.split_whitespace().next().unwrap_or_default();
    let query = token.strip_prefix('/').unwrap_or(token);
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
        assert_eq!(candidates("").len(), 15);
        assert_eq!(candidates("")[0].name(), "aside");
        assert_eq!(candidates("tr")[0].name(), "tree");
        assert_eq!(candidates("/tr")[0].name(), "tree");
        assert_eq!(candidates("/").len(), 15);
        assert!(candidates("he").is_empty());
        assert!(candidates("fork").is_empty());
        assert!(candidates("clone").is_empty());
        assert!(candidates("sh").is_empty());
        assert!(candidates("other").is_empty());
        assert_eq!(find("models").map(Command::name), Some("models"));
        assert!(find("missing").is_none());
    }

    static LEAF: &[ArgCompletion] = &[ArgCompletion::value("leaf", "leaf value")];
    static INNER: &[ArgCompletion] = &[ArgCompletion::subcommand("inner", "inner command", LEAF)];
    static NESTED: &[ArgCompletion] = &[ArgCompletion::subcommand("outer", "outer command", INNER)];

    #[test]
    fn goal_arguments_offer_subcommands_and_a_placeholder() {
        let completions = argument_completions("goal", " ");
        let values = completions
            .iter()
            .map(|completion| (completion.value, completion.kind))
            .collect::<Vec<_>>();
        assert!(values.contains(&("status", ArgKind::Value)));
        assert!(values.contains(&("pause", ArgKind::Value)));
        assert!(values.contains(&("resume", ArgKind::Value)));
        assert!(values.contains(&("<goal>", ArgKind::Placeholder)));
        assert!(
            completions
                .iter()
                .all(|completion| !completion.description.is_empty())
        );
    }

    #[test]
    fn argument_completions_filter_by_the_current_token() {
        let completions = argument_completions("goal", " res");
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].value, "resume");

        assert!(argument_completions("goal", " resume ").is_empty());
        assert!(argument_completions("goal", " custom objective").is_empty());
    }

    #[test]
    fn name_arguments_are_a_placeholder() {
        let completions = argument_completions("name", " ");
        assert_eq!(completions.len(), 1);
        assert_eq!(completions[0].value, "<name>");
        assert_eq!(completions[0].kind, ArgKind::Placeholder);
    }

    #[test]
    fn nested_argument_trees_resolve_one_token_at_a_time() {
        assert_eq!(resolve_arguments(NESTED, " ")[0].value, "outer");
        assert_eq!(resolve_arguments(NESTED, " outer ")[0].value, "inner");
        assert_eq!(resolve_arguments(NESTED, " outer inner ")[0].value, "leaf");
        assert!(resolve_arguments(NESTED, " outer missing ").is_empty());
    }

    #[test]
    fn only_some_commands_are_saved_in_the_prompt_history() {
        let saved = COMMANDS
            .iter()
            .filter(|command| command.saves_history())
            .map(|command| command.name())
            .collect::<Vec<_>>();
        assert_eq!(saved, ["aside", "goal", "retry", "tree"]);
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
