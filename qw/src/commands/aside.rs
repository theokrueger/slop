use crate::app::App;

use super::{ArgCompletion, Command};

static ASIDE_ARGUMENTS: &[ArgCompletion] = &[ArgCompletion::placeholder(
    "<question>",
    "Question about the current conversation",
)];

#[derive(Debug)]
pub struct Aside;

impl Command for Aside {
    fn name(&self) -> &'static str {
        "aside"
    }

    fn description(&self) -> &'static str {
        "Ask a side question without changing the conversation"
    }

    fn arguments(&self) -> &'static [ArgCompletion] {
        ASIDE_ARGUMENTS
    }

    fn saves_history(&self) -> bool {
        true
    }

    fn execute(&self, app: &mut App, full_text: &str) {
        let question = full_text.strip_prefix("/aside").unwrap_or_default().trim();
        app.start_aside(question);
    }
}
