use crate::app::App;

use super::Command;

#[derive(Debug)]
pub struct Retry;

impl Command for Retry {
    fn name(&self) -> &'static str {
        "retry"
    }

    fn description(&self) -> &'static str {
        "Retry the last failed or aborted request"
    }

    fn saves_history(&self) -> bool {
        true
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        app.retry_last_request();
    }
}
