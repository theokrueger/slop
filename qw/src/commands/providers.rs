use crate::app::{App, ProviderView};

use super::Command;

#[derive(Debug)]
pub struct Providers;

impl Command for Providers {
    fn name(&self) -> &'static str {
        "providers"
    }

    fn description(&self) -> &'static str {
        "Manage model providers"
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        app.provider_view = Some(ProviderView::open(&app.provider_data_dir));
    }
}
