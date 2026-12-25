use crate::app::App;

use super::{ArgCompletion, Command};

static GOAL_ARGUMENTS: &[ArgCompletion] = &[
    ArgCompletion::value("status", "Show the goal objective and loop status"),
    ArgCompletion::value("pause", "Pause the goal evaluation loop"),
    ArgCompletion::value("resume", "Resume the saved goal"),
    ArgCompletion::placeholder("<goal>", "Objective to work toward"),
];

#[derive(Debug)]
pub struct Goal;

impl Command for Goal {
    fn name(&self) -> &'static str {
        "goal"
    }

    fn description(&self) -> &'static str {
        "Set, pause, resume, or inspect a goal"
    }

    fn arguments(&self) -> &'static [ArgCompletion] {
        GOAL_ARGUMENTS
    }

    fn saves_history(&self) -> bool {
        true
    }

    fn execute(&self, app: &mut App, full_text: &str) {
        let arguments = full_text.strip_prefix("/goal").unwrap_or_default().trim();
        match arguments {
            "" | "status" => app.show_goal_status(),
            "pause" => app.pause_goal(),
            "resume" => app.resume_goal(),
            objective => app.set_goal(objective),
        }
    }
}
