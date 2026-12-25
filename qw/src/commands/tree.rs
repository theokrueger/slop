use crate::app::App;

use super::Command;

#[derive(Debug)]
pub struct Tree;

impl Command for Tree {
    fn name(&self) -> &'static str {
        "tree"
    }

    fn description(&self) -> &'static str {
        "Browse the session tree"
    }

    fn saves_history(&self) -> bool {
        true
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        app.open_tree();
    }
}
