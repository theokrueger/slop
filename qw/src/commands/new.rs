use crate::app::App;

use super::Command;

#[derive(Debug)]
pub struct New;

impl Command for New {
    fn name(&self) -> &'static str {
        "new"
    }

    fn description(&self) -> &'static str {
        "Start a new session"
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        app.start_new_session();
    }
}
