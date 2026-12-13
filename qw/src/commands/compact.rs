use crate::app::App;

use super::Command;

#[derive(Debug)]
pub struct Compact;

impl Command for Compact {
    fn name(&self) -> &'static str {
        "compact"
    }

    fn description(&self) -> &'static str {
        "Compact the conversation"
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        app.start_compaction(true);
    }
}
