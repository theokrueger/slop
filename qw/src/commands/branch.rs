use crate::app::{App, BranchView};
use crate::chat::{ChatItem, Timing};

use super::Command;

#[derive(Debug)]
pub struct Branch;

impl Command for Branch {
    fn name(&self) -> &'static str {
        "branch"
    }

    fn description(&self) -> &'static str {
        "Branch at an earlier prompt"
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        let points = app.session.branch_points();
        if points.is_empty() {
            app.push_chat(ChatItem::System {
                name: "session".into(),
                params: self.name().into(),
                body: "No user prompts to branch from.".into(),
                timing: Timing::new(0, 0),
            });
        } else {
            app.branch_view = Some(BranchView::open(points));
        }
    }
}
