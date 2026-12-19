//! OpenRouter catalog and OpenAI-compatible inference.

use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::{Deserialize, Deserializer};

use super::{DEFAULT_THINKING_LEVELS, ModelEndpoint, Provider};
use crate::images::{inferred_input_modalities, normalize_input_modalities};

const BASE_URL: &str = "https://openrouter.ai/api/v1";
const DEFAULT_CONTEXT_WINDOW: u64 = 4_096;
const DEFAULT_MAX_TOKENS: u64 = 4_096;

#[derive(Debug)]
pub struct OpenRouter;

impl Provider for OpenRouter {
    fn id(&self) -> &'static str {
        "openrouter"
    }

    fn name(&self) -> &'static str {
        "OpenRouter"
    }

    fn auth_env(&self) -> &'static [&'static str] {
        &["OPENROUTER_API_KEY"]
    }

    fn models_endpoint(&self, _data_dir: &Path) -> String {
        format!("{BASE_URL}/models")
    }

    fn parse_models(&self, body: &str, _models_endpoint: &str) -> Result<Vec<ModelEndpoint>> {
        let listing: Listing = serde_json::from_str(body).context("invalid model listing")?;
        Ok(listing
            .data
            .into_iter()
            .filter(|entry| {
                !entry.id.trim().is_empty()
                    && entry
                        .supported_parameters
                        .iter()
                        .any(|parameter| parameter == "tools")
                    && entry.endpoints.as_ref().is_none_or(|endpoints| {
                        endpoints.is_empty()
                            || endpoints.iter().any(|endpoint| {
                                endpoint == "/api/v1/chat/completions"
                                    || endpoint == "/v1/chat/completions"
                            })
                    })
                    && entry.architecture.as_ref().is_none_or(|architecture| {
                        architecture.output_modalities.is_empty()
                            || architecture
                                .output_modalities
                                .iter()
                                .any(|output| output.eq_ignore_ascii_case("text"))
                    })
            })
            .map(|entry| {
                let levels = thinking_levels(&entry);
                let raw_input = entry
                    .architecture
                    .as_ref()
                    .map(|architecture| architecture.input_modalities.clone())
                    .unwrap_or_default();
                let input = if raw_input.is_empty() {
                    inferred_input_modalities("openrouter", &entry.id)
                } else {
                    normalize_input_modalities(&raw_input)
                };
                ModelEndpoint {
                    name: entry
                        .name
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| entry.id.clone()),
                    id: entry.id,
                    apis: BTreeMap::from([("chat-completions".to_owned(), BASE_URL.to_owned())]),
                    context_window: Some(
                        entry
                            .context_length
                            .or_else(|| entry.top_provider.as_ref()?.context_length)
                            .unwrap_or(DEFAULT_CONTEXT_WINDOW),
                    ),
                    max_context_window: entry.max_context_window.filter(|limit| *limit > 0),
                    max_tokens: Some(
                        entry
                            .top_provider
                            .and_then(|provider| provider.max_completion_tokens)
                            .unwrap_or(DEFAULT_MAX_TOKENS),
                    ),
                    input_cost: per_million(
                        entry.pricing.as_ref().and_then(|pricing| pricing.prompt),
                    ),
                    output_cost: per_million(
                        entry
                            .pricing
                            .as_ref()
                            .and_then(|pricing| pricing.completion),
                    ),
                    cache_read_cost: per_million(
                        entry
                            .pricing
                            .as_ref()
                            .and_then(|pricing| pricing.input_cache_read),
                    ),
                    cache_write_cost: per_million(
                        entry
                            .pricing
                            .as_ref()
                            .and_then(|pricing| pricing.input_cache_write),
                    ),
                    thinking_levels: levels.0,
                    default_thinking_level: levels.1,
                    input,
                }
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
    name: Option<String>,
    context_length: Option<u64>,
    max_context_window: Option<u64>,
    architecture: Option<Architecture>,
    pricing: Option<Pricing>,
    top_provider: Option<TopProvider>,
    #[serde(default)]
    supported_parameters: Vec<String>,
    endpoints: Option<Vec<String>>,
    reasoning: Option<Reasoning>,
}

#[derive(Debug, Deserialize)]
struct Architecture {
    #[serde(default)]
    input_modalities: Vec<String>,
    #[serde(default)]
    output_modalities: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct TopProvider {
    context_length: Option<u64>,
    max_completion_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct Pricing {
    #[serde(default, deserialize_with = "number")]
    prompt: Option<f64>,
    #[serde(default, deserialize_with = "number")]
    completion: Option<f64>,
    #[serde(default, deserialize_with = "number")]
    input_cache_read: Option<f64>,
    #[serde(default, deserialize_with = "number")]
    input_cache_write: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct Reasoning {
    #[serde(default)]
    mandatory: bool,
    #[serde(default)]
    supported_efforts: Vec<String>,
    default_effort: Option<String>,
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
        Number::String(value) => value.parse().ok(),
        Number::Number(value) => Some(value),
    }))
}

fn per_million(value: Option<f64>) -> f64 {
    value
        .filter(|value| value.is_finite() && *value >= 0.0)
        .map_or(0.0, |value| value * 1_000_000.0)
}

fn thinking_levels(entry: &Entry) -> (Vec<String>, String) {
    let supported = entry.reasoning.is_some()
        || entry.supported_parameters.iter().any(|parameter| {
            parameter == "reasoning"
                || parameter == "reasoning_effort"
                || parameter == "include_reasoning"
        });
    if !supported {
        return (vec!["off".to_owned()], "off".to_owned());
    }
    let reasoning = entry.reasoning.as_ref();
    let mandatory = reasoning.is_some_and(|reasoning| reasoning.mandatory);
    let mut levels = Vec::new();
    if !mandatory {
        levels.push("off".to_owned());
    }
    let advertised = reasoning.map(|reasoning| reasoning.supported_efforts.as_slice());
    let efforts: &[String] = advertised.unwrap_or(&[]);
    if efforts.is_empty() {
        for level in DEFAULT_THINKING_LEVELS {
            if level != "off" {
                levels.push(level.to_owned());
            }
        }
    } else {
        for level in efforts {
            let level = if level == "none" {
                "off"
            } else {
                level.as_str()
            };
            if (level != "off" || !mandatory) && !levels.iter().any(|existing| existing == level) {
                levels.push(level.to_owned());
            }
        }
    }
    if levels.is_empty() {
        levels.push("medium".to_owned());
    }
    let default = reasoning
        .and_then(|reasoning| reasoning.default_effort.as_deref())
        .map(|level| if level == "none" { "off" } else { level })
        .filter(|level| levels.iter().any(|candidate| candidate == level))
        .or_else(|| {
            levels
                .iter()
                .find(|level| *level == "medium")
                .map(String::as_str)
        })
        .or_else(|| {
            levels
                .iter()
                .find(|level| *level == "high")
                .map(String::as_str)
        })
        .unwrap_or(&levels[0])
        .to_owned();
    (levels, default)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_tool_models_costs_limits_and_reasoning_metadata() {
        let models = OpenRouter
            .parse_models(
                r#"{"data":[{
                    "id":"openai/gpt-test",
                    "name":"OpenAI: GPT Test",
                    "context_length":200000,
                    "architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},
                    "pricing":{"prompt":"0.0000025","completion":"0.00001","input_cache_read":"0.00000025","input_cache_write":0.000003},
                    "top_provider":{"max_completion_tokens":32000},
                    "supported_parameters":["tools","reasoning"],
                    "endpoints":["/api/v1/chat/completions"],
                    "reasoning":{"mandatory":true,"supported_efforts":["low","high","xhigh"],"default_effort":"high"}
                },{
                    "id":"no-tools",
                    "supported_parameters":["temperature"]
                },{
                    "id":"plain",
                    "supported_parameters":["tools"],
                    "reasoning":null
                }]}"#,
                "https://openrouter.ai/api/v1/models",
            )
            .unwrap();

        assert_eq!(models.len(), 2);
        assert_eq!(models[0].input_cost, 2.5);
        assert_eq!(models[0].output_cost, 10.0);
        assert_eq!(models[0].cache_read_cost, 0.25);
        assert_eq!(models[0].cache_write_cost, 3.0);
        assert_eq!(models[0].context_window, Some(200_000));
        assert_eq!(models[0].max_tokens, Some(32_000));
        assert_eq!(models[0].thinking_levels, ["low", "high", "xhigh"]);
        assert_eq!(models[0].default_thinking_level, "high");
        assert_eq!(models[0].apis["chat-completions"], BASE_URL);
        assert_eq!(models[0].input, ["text", "image"]);
        assert_eq!(models[1].context_window, Some(DEFAULT_CONTEXT_WINDOW));
        assert_eq!(models[1].thinking_levels, ["off"]);
    }

    #[test]
    fn supports_optional_reasoning_and_none_aliases() {
        let listing = r#"{"data":[
            {"id":"reasoning","supported_parameters":["tools","reasoning"],"reasoning":{"supported_efforts":["none","low","medium"],"default_effort":"none"}},
            {"id":"legacy","supported_parameters":["tools","include_reasoning"]}
        ]}"#;
        let models = OpenRouter
            .parse_models(listing, "https://openrouter.ai/api/v1/models")
            .unwrap();
        assert_eq!(models[0].thinking_levels, ["off", "low", "medium"]);
        assert_eq!(models[0].default_thinking_level, "off");
        assert_eq!(models[1].thinking_levels, ["off", "low", "medium", "high"]);
        assert_eq!(models[1].default_thinking_level, "medium");
    }

    #[test]
    fn filters_completion_only_and_non_text_models() {
        let listing = r#"{"data":[
            {"id":"completion","supported_parameters":["tools"],"endpoints":["/api/v1/completions"]},
            {"id":"image","supported_parameters":["tools"],"architecture":{"output_modalities":["image"]}},
            {"id":"chat","supported_parameters":["tools"],"endpoints":["/api/v1/chat/completions"]}
        ]}"#;
        let models = OpenRouter
            .parse_models(listing, "https://openrouter.ai/api/v1/models")
            .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "chat");
    }
}
