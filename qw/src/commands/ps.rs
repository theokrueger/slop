use crate::app::App;

use super::Command;

#[derive(Debug)]
pub struct Ps;

impl Command for Ps {
    fn name(&self) -> &'static str {
        "ps"
    }

    fn description(&self) -> &'static str {
        "List running background processes"
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        app.show_processes_status();
    }
}
