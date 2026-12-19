//! OpenAI's hosted API and model catalog.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{DEFAULT_THINKING_LEVELS, ModelEndpoint, Provider};
use crate::images::inferred_input_modalities;

const BASE_URL: &str = "https://api.openai.com/v1";
const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
const DEFAULT_MAX_TOKENS: u64 = 16_384;

#[derive(Debug)]
pub struct OpenAI;

impl Provider for OpenAI {
    fn id(&self) -> &'static str {
        "openai"
    }

    fn name(&self) -> &'static str {
        "OpenAI"
    }

    fn auth_env(&self) -> &'static [&'static str] {
        &["OPENAI_API_KEY"]
    }

    fn models_endpoint(&self, _data_dir: &Path) -> String {
        format!("{BASE_URL}/models")
    }

    fn parse_models(&self, body: &str, _models_endpoint: &str) -> Result<Vec<ModelEndpoint>> {
        let listing: Listing = serde_json::from_str(body).context("invalid model listing")?;
        let mut seen = BTreeSet::new();
        Ok(listing
            .data
            .into_iter()
            .filter_map(|entry| {
                let id = entry.id.trim().to_owned();
                // The OpenAI catalog includes audio, embedding, image, and legacy
                // completion models. qw needs a text chat model with tool support.
                if id.is_empty() || !is_chat_model(&id) || !seen.insert(id.clone()) {
                    return None;
                }
                let reasoning = is_reasoning_model(&id);
                let input = inferred_input_modalities("openai", &id);
                Some(ModelEndpoint {
                    name: id.clone(),
                    context_window: Some(
                        entry
                            .context_window
                            .filter(|n| *n > 0)
                            .unwrap_or_else(|| context_window(&id)),
                    ),
                    max_context_window: entry.max_context_window.filter(|n| *n > 0),
                    id,
                    apis: BTreeMap::from([("chat-completions".to_owned(), BASE_URL.to_owned())]),
                    max_tokens: Some(DEFAULT_MAX_TOKENS),
                    input_cost: 0.0,
                    output_cost: 0.0,
                    cache_read_cost: 0.0,
                    cache_write_cost: 0.0,
                    thinking_levels: if reasoning {
                        DEFAULT_THINKING_LEVELS
                            .iter()
                            .map(|level| (*level).to_owned())
                            .collect()
                    } else {
                        vec!["off".to_owned()]
                    },
                    default_thinking_level: if reasoning { "medium" } else { "off" }.to_owned(),
                    input,
                })
            })
            .collect())
    }
}

#[derive(Debug, Deserialize)]
struct Listing {
    #[serde(default)]
    data: Vec<Entry>,
}

#[derive(Debug, Deserialize)]
struct Entry {
    id: String,
    #[serde(default, alias = "context_length")]
    context_window: Option<u64>,
    #[serde(default)]
    max_context_window: Option<u64>,
}

/// The public /models endpoint normally supplies only an ID. Keep distinct
/// API and subscription defaults; the same model can have different limits.
pub(super) fn context_window(id: &str) -> u64 {
    if id.starts_with("gpt-4.1") {
        1_047_576
    } else if id.starts_with("gpt-5") && !id.contains("-chat") {
        if matches!(id, "gpt-5.4" | "gpt-5.4-pro" | "gpt-5.5" | "gpt-5.5-pro")
            || id.starts_with("gpt-5.4-20")
            || id.starts_with("gpt-5.5-20")
        {
            1_050_000
        } else {
            400_000
        }
    } else if id.starts_with("o3")
        || id.starts_with("o4")
        || (id.starts_with("o1") && !id.starts_with("o1-mini") && !id.starts_with("o1-preview"))
    {
        200_000
    } else {
        DEFAULT_CONTEXT_WINDOW
    }
}

fn is_chat_model(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    id.starts_with("gpt-") || id.starts_with("o1") || id.starts_with("o3") || id.starts_with("o4")
}

fn is_reasoning_model(id: &str) -> bool {
    let id = id.to_ascii_lowercase();
    id.starts_with("o1") || id.starts_with("o3") || id.starts_with("o4") || id.starts_with("gpt-5")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn api_windows_use_catalog_metadata_before_model_defaults() {
        let models = OpenAI
            .parse_models(
                r#"{"data":[
            {"id":"gpt-5","context_window":32000}, {"id":"gpt-5-mini"},
            {"id":"gpt-4.1-mini"}, {"id":"gpt-4o"}
        ]}"#,
                "",
            )
            .unwrap();
        assert_eq!(
            models
                .iter()
                .map(|model| model.context_window.unwrap())
                .collect::<Vec<_>>(),
            [32_000, 400_000, 1_047_576, 128_000]
        );
    }

    #[test]
    fn parses_openai_models_and_filters_non_chat_catalog_entries() {
        let models = OpenAI
            .parse_models(
                r#"{"data":[
                    {"id":"gpt-4o"}, {"id":"o3-mini"}, {"id":"text-embedding-3-large"},
                    {"id":"whisper-1"}, {"id":"gpt-4o"}
                ]}"#,
                "https://api.openai.com/v1/models",
            )
            .unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gpt-4o");
        assert_eq!(models[0].apis["chat-completions"], BASE_URL);
        assert_eq!(models[0].thinking_levels, ["off"]);
        assert_eq!(models[1].id, "o3-mini");
        assert_eq!(models[1].thinking_levels, ["off", "low", "medium", "high"]);
        assert_eq!(models[1].default_thinking_level, "medium");
    }
}
