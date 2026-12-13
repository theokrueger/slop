use crate::app::App;
use crate::chat::{ChatItem, Timing};

use super::Command;

#[derive(Debug)]
pub struct Export;

impl Command for Export {
    fn name(&self) -> &'static str {
        "export"
    }

    fn description(&self) -> &'static str {
        "Export the session as Markdown"
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        let markdown = app.session.markdown();
        let path = app.session.export_path_in(&app.provider_data_dir);
        let result = (|| -> std::io::Result<()> {
            if let Some(parent) = path.parent() {
                std::fs::create_dir_all(parent)?;
            }
            std::fs::write(&path, markdown)
        })();
        match result {
            Ok(()) => app.push_chat(ChatItem::System {
                name: "session".into(),
                params: self.name().into(),
                body: format!("Session exported to {}.", path.display()),
                timing: Timing::new(0, 0),
            }),
            Err(error) => app.push_chat(ChatItem::Error {
                source: "session".into(),
                body: format!("Could not export session: {error}"),
                timing: Timing::new(0, 0),
            }),
        }
    }
}
