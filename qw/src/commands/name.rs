use crate::app::App;
use crate::chat::{ChatItem, Timing};

use super::{ArgCompletion, Command};

static NAME_ARGUMENTS: &[ArgCompletion] = &[ArgCompletion::placeholder("<name>", "Session name")];

#[derive(Debug)]
pub struct Name;

impl Command for Name {
    fn name(&self) -> &'static str {
        "name"
    }

    fn description(&self) -> &'static str {
        "Name the current session"
    }

    fn arguments(&self) -> &'static [ArgCompletion] {
        NAME_ARGUMENTS
    }

    fn execute(&self, app: &mut App, full_text: &str) {
        let name = full_text
            .strip_prefix("/name")
            .unwrap_or_default()
            .trim()
            .to_owned();
        if name.is_empty() {
            app.push_chat(ChatItem::System {
                name: "session".into(),
                params: self.name().into(),
                body: "Usage: /name <session name>".into(),
                timing: Timing::new(0, 0),
            });
        } else {
            match app.session.set_name(&name) {
                Ok(()) => app.push_chat(ChatItem::System {
                    name: "session".into(),
                    params: name.clone(),
                    body: format!("Session named {name}."),
                    timing: Timing::new(0, 0),
                }),
                Err(error) => app.push_chat(ChatItem::Error {
                    source: "session".into(),
                    body: format!("Could not name session: {error:#}"),
                    timing: Timing::new(0, 0),
                }),
            }
        }
    }
}
