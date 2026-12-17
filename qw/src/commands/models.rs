use crate::app::App;
use crate::chat::{ChatItem, Timing};
use crate::providers;

use super::Command;

#[derive(Debug)]
pub struct Models;

impl Command for Models {
    fn name(&self) -> &'static str {
        "models"
    }

    fn description(&self) -> &'static str {
        "Select the model"
    }

    fn execute(&self, app: &mut App, _full_text: &str) {
        let choices = providers::models(&app.provider_data_dir);
        let visibility = providers::model_visibility(&app.provider_data_dir);
        let has_available_models = choices
            .iter()
            .any(|model| !visibility.unavailable_providers.contains(&model.provider));
        if choices.is_empty() || !has_available_models {
            app.push_chat(ChatItem::System {
                name: "models".into(),
                params: self.name().into(),
                body: "No available models. Log in and refresh a provider in /providers.".into(),
                timing: Timing::new(0, 0),
            });
            app.chat_scroll.scroll_to_bottom();
        } else {
            app.show_hidden_models = !choices.iter().any(|model| {
                !visibility.unavailable_providers.contains(&model.provider)
                    && !visibility.model_hidden(&model.provider, &model.id)
            });
            app.model_visibility = visibility;
            app.model_picker_open = true;
            app.model_choices = choices;
            app.editor.set_text("/models ");
            app.menu = None;
            app.menu_key = None;
        }
    }
}
