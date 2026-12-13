use crate::app::App;

use super::Command;

#[derive(Debug)]
pub struct Resume;

impl Command for Resume {
    fn name(&self) -> &'static str {
        "resume"
    }

    fn description(&self) -> &'static str {
        "Resume a saved session"
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        app.open_session_picker(false);
    }
}
