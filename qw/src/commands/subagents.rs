use crate::app::App;

use super::{ArgCompletion, Command};

static SUBAGENT_ARGUMENTS: &[ArgCompletion] = &[ArgCompletion::value(
    "status",
    "Show running and idle subagents",
)];

#[derive(Debug)]
pub struct Subagents;

impl Command for Subagents {
    fn name(&self) -> &'static str {
        "subagents"
    }

    fn description(&self) -> &'static str {
        "Show subagent status"
    }

    fn arguments(&self) -> &'static [ArgCompletion] {
        SUBAGENT_ARGUMENTS
    }

    fn execute(&self, app: &mut App, full_text: &str) {
        let arguments = full_text
            .strip_prefix("/subagents")
            .unwrap_or_default()
            .trim();
        match arguments {
            "" | "status" => app.show_subagents_status(),
            _ => app.show_subagents_usage(),
        }
    }
}
