//! Abliteration's OpenAI-compatible catalog and inference endpoint.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer};

use super::{ModelEndpoint, Provider};
use crate::images::{inferred_input_modalities, normalize_input_modalities};

const BASE_URL: &str = "https://api.abliteration.ai/v1";
const DEFAULT_CONTEXT_WINDOW: u64 = 262_144;
const DEFAULT_MAX_TOKENS: u64 = 131_072;

#[derive(Debug)]
pub struct Abliteration;

impl Provider for Abliteration {
    fn id(&self) -> &'static str {
        "abliteration"
    }

    fn name(&self) -> &'static str {
        "Abliteration"
    }

    fn auth_env(&self) -> &'static [&'static str] {
        &["ABLITERATION_API_KEY", "ABLIT_KEY"]
    }

    fn models_endpoint(&self, _data_dir: &Path) -> String {
        format!("{BASE_URL}/models")
    }

    fn parse_models(&self, body: &str, _models_endpoint: &str) -> Result<Vec<ModelEndpoint>> {
        let listing: Listing = serde_json::from_str(body).context("invalid model listing")?;
        let mut seen = std::collections::BTreeSet::new();
        Ok(listing
            .data
            .into_iter()
            .filter_map(|entry| {
                let id = entry.id.trim().to_owned();
                if id.is_empty() || !seen.insert(id.clone()) || !is_available(&entry) {
                    return None;
                }
                let raw_input = entry.input_modalities;
                let input = if raw_input.is_empty() {
                    inferred_input_modalities("abliteration", &id)
                } else {
                    normalize_input_modalities(&raw_input)
                };
                let (thinking_levels, default_thinking_level) = thinking_levels(&id);
                let pricing = entry.pricing.unwrap_or_default();
                Some(ModelEndpoint {
                    name: entry
                        .display_name
                        .or(entry.name)
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| id.clone()),
                    id,
                    apis: BTreeMap::from([("chat-completions".to_owned(), BASE_URL.to_owned())]),
                    context_window: Some(
                        entry
                            .context_length
                            .filter(|limit| *limit > 0)
                            .unwrap_or(DEFAULT_CONTEXT_WINDOW),
                    ),
                    max_context_window: None,
                    max_tokens: Some(
                        entry
                            .max_output_length
                            .filter(|limit| *limit > 0)
                            .unwrap_or(DEFAULT_MAX_TOKENS),
                    ),
                    input_cost: per_million(pricing.prompt),
                    output_cost: per_million(pricing.completion),
                    cache_read_cost: per_million(pricing.input_cache_read),
                    cache_write_cost: 0.0,
                    thinking_levels,
                    default_thinking_level,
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
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    context_length: Option<u64>,
    #[serde(default)]
    max_output_length: Option<u64>,
    #[serde(default)]
    input_modalities: Vec<String>,
    #[serde(default)]
    output_modalities: Vec<String>,
    #[serde(default)]
    pricing: Option<Pricing>,
    #[serde(default)]
    supported_features: Vec<String>,
    #[serde(default)]
    access: Option<Access>,
    #[serde(default)]
    is_ready: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
struct Pricing {
    #[serde(default, deserialize_with = "number")]
    prompt: Option<f64>,
    #[serde(default, deserialize_with = "number")]
    completion: Option<f64>,
    #[serde(default, deserialize_with = "number")]
    input_cache_read: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct Access {
    #[serde(default)]
    available: Option<bool>,
    #[serde(default)]
    locked: Option<bool>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Number {
    String(String),
    Number(f64),
}

fn number<'de, D>(deserializer: D) -> Result<Option<f64>, D::Error>
where
    D: Deserializer<'de>,
{
    let value = Option::<Number>::deserialize(deserializer)?;
    Ok(value.and_then(|value| match value {
        Number::String(value) => value.trim().parse().ok(),
        Number::Number(value) => Some(value),
    }))
}

fn per_million(value: Option<f64>) -> f64 {
    value
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map_or(0.0, |value| value * 1_000_000.0)
}

fn is_available(entry: &Entry) -> bool {
    let ready = entry.is_ready.unwrap_or(true);
    let available = entry
        .access
        .as_ref()
        .and_then(|access| access.available)
        .unwrap_or(true);
    let locked = entry
        .access
        .as_ref()
        .and_then(|access| access.locked)
        .unwrap_or(false);
    if !ready || !available || locked {
        return false;
    }
    if !entry.output_modalities.is_empty()
        && !entry
            .output_modalities
            .iter()
            .any(|modality| modality.eq_ignore_ascii_case("text"))
    {
        return false;
    }
    entry.supported_features.is_empty()
        || entry.supported_features.iter().any(|feature| {
            matches!(
                feature.to_ascii_lowercase().as_str(),
                "tools" | "tool_calling" | "function_calling"
            )
        })
}

fn thinking_levels(id: &str) -> (Vec<String>, String) {
    let (levels, default): (&[&str], &str) = match id {
        "arlen-1" | "abliterated-model-large-flash" | "abliterated-model-large-flash-v2" => {
            (&["off", "low", "high", "max"], "high")
        }
        "abliterated-model-large-v2" => (&["low", "high", "max"], "max"),
        "abliterated-model-large" => (&["off", "high", "max"], "high"),
        "abliterated-model" => (
            &["off", "minimal", "low", "medium", "high", "xhigh", "max"],
            "medium",
        ),
        _ => (&["off", "low", "medium", "high"], "medium"),
    };
    (
        levels.iter().map(|level| (*level).to_owned()).collect(),
        default.to_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_catalog_metadata_costs_and_capabilities() {
        let models = Abliteration
            .parse_models(
                r#"{"object":"list","data":[
                    {
                        "id":"arlen-1",
                        "display_name":"Arlen 1",
                        "name":"Arlen",
                        "context_length":1048576,
                        "max_output_length":1048576,
                        "input_modalities":["text","image"],
                        "output_modalities":["text"],
                        "pricing":{"prompt":"0.000001","completion":"0.000003","input_cache_read":"0.0000001"},
                        "supported_features":["tools","reasoning"],
                        "access":{"available":true,"locked":false},
                        "is_ready":true
                    },
                    {
                        "id":"abliterated-model-large-v2",
                        "name":"Abliterated Large v2",
                        "context_length":1000000,
                        "max_output_length":999990,
                        "input_modalities":["text"],
                        "output_modalities":["text"],
                        "pricing":{"prompt":"0.000003","completion":"0.000005","input_cache_read":"0.0000003"},
                        "supported_features":["tools","reasoning"],
                        "is_ready":true
                    }
                ]}"#,
                "https://api.abliteration.ai/v1/models",
            )
            .unwrap();
        assert_eq!(models.len(), 2);
        let arlen = &models[0];
        assert_eq!(arlen.id, "arlen-1");
        assert_eq!(arlen.name, "Arlen 1");
        assert_eq!(arlen.context_window, Some(1_048_576));
        assert_eq!(arlen.max_tokens, Some(1_048_576));
        assert_eq!(arlen.input_cost, 1.0);
        assert_eq!(arlen.output_cost, 3.0);
        assert!((arlen.cache_read_cost - 0.1).abs() < 1e-9);
        assert_eq!(arlen.thinking_levels, ["off", "low", "high", "max"]);
        assert_eq!(arlen.default_thinking_level, "high");
        assert_eq!(arlen.input, ["text", "image"]);
        assert_eq!(
            arlen.apis["chat-completions"],
            "https://api.abliteration.ai/v1"
        );
        let large = &models[1];
        assert_eq!(large.name, "Abliterated Large v2");
        assert_eq!(large.thinking_levels, ["low", "high", "max"]);
        assert_eq!(large.default_thinking_level, "max");
        assert_eq!(large.input, ["text"]);
    }

    #[test]
    fn filters_unavailable_tool_less_non_text_and_duplicate_models() {
        let models = Abliteration
            .parse_models(
                r#"{"data":[
                    {"id":"ready","supported_features":["tools"],"output_modalities":["text"]},
                    {"id":"ready","supported_features":["tools"]},
                    {"id":"locked","supported_features":["tools"],"access":{"available":true,"locked":true}},
                    {"id":"unavailable","supported_features":["tools"],"access":{"available":false}},
                    {"id":"not-ready","supported_features":["tools"],"is_ready":false},
                    {"id":"no-tools","supported_features":["reasoning"]},
                    {"id":"audio","supported_features":["tools"],"output_modalities":["audio"]}
                ]}"#,
                "https://api.abliteration.ai/v1/models",
            )
            .unwrap();
        let ids = models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>();
        assert_eq!(ids, ["ready"]);
        assert_eq!(models[0].input_cost, 0.0);
        assert_eq!(models[0].context_window, Some(DEFAULT_CONTEXT_WINDOW));
        assert_eq!(models[0].max_tokens, Some(DEFAULT_MAX_TOKENS));
    }

    #[test]
    fn reasoning_levels_cover_documented_models() {
        for (id, levels, default) in [
            ("arlen-1", &["off", "low", "high", "max"][..], "high"),
            (
                "abliterated-model-large-flash-v2",
                &["off", "low", "high", "max"][..],
                "high",
            ),
            (
                "abliterated-model-large",
                &["off", "high", "max"][..],
                "high",
            ),
            (
                "abliterated-model-large-v2",
                &["low", "high", "max"][..],
                "max",
            ),
            (
                "unknown-model",
                &["off", "low", "medium", "high"][..],
                "medium",
            ),
        ] {
            let (parsed, parsed_default) = thinking_levels(id);
            assert_eq!(parsed, levels, "{id}");
            assert_eq!(parsed_default, default, "{id}");
        }
    }
}
