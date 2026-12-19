use crate::app::App;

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
        let mut session = app.session.clone();
        session.reset_leaf();
        app.install_session(session);
    }
}
