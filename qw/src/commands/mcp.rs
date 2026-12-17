use crate::app::App;

use super::Command;

#[derive(Debug)]
pub struct Mcp;

impl Command for Mcp {
    fn name(&self) -> &'static str {
        "mcp"
    }

    fn description(&self) -> &'static str {
        "Manage MCP servers"
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        app.open_mcp_view();
    }
}
