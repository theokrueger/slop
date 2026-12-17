use crate::app::App;
use crate::harness::SessionState;

use super::Command;

#[derive(Debug)]
pub struct Clear;

impl Command for Clear {
    fn name(&self) -> &'static str {
        "clear"
    }

    fn description(&self) -> &'static str {
        "Start a new root in this session"
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        app.session.reset_leaf();
        let session = app.session.clone();
        app.install_session(session);
        app.reset_subagents();
        app.status.state = SessionState::New;
    }
}
