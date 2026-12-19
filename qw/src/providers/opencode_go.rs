use std::collections::BTreeMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{ModelEndpoint, Provider};
use crate::images::{inferred_input_modalities, normalize_input_modalities};

#[derive(Debug)]
pub struct OpenCodeGo;

impl Provider for OpenCodeGo {
    fn id(&self) -> &'static str {
        "opencode-go"
    }

    fn name(&self) -> &'static str {
        "OpenCode Go"
    }

    fn auth_env(&self) -> &'static [&'static str] {
        &["OPENCODE_API_KEY", "OPENCODE_ZEN_API_KEY"]
    }

    fn models_endpoint(&self, _data_dir: &Path) -> String {
        "https://opencode.ai/inference/go/v1/models".to_owned()
    }

    fn request_headers(&self, _data_dir: &Path, session_id: &str) -> Vec<(&'static str, String)> {
        // OpenCode routes inference by conversation.
        vec![("x-opencode-session", session_id.to_owned())]
    }

    fn parse_models(&self, body: &str, _models_endpoint: &str) -> Result<Vec<ModelEndpoint>> {
        let listing: Listing = serde_json::from_str(body).context("invalid model listing")?;
        Ok(listing
            .data
            .into_iter()
            .map(|entry| {
                let levels = thinking_levels(entry.capabilities.as_ref());
                let raw_input = entry
                    .modalities
                    .as_ref()
                    .map(|modalities| modalities.input.clone())
                    .unwrap_or_default();
                let input = if raw_input.is_empty() {
                    inferred_input_modalities("opencode-go", &entry.id)
                } else {
                    normalize_input_modalities(&raw_input)
                };
                ModelEndpoint {
                    id: entry.id,
                    name: entry.name.unwrap_or_default(),
                    apis: entry
                        .api
                        .into_iter()
                        .map(|(api, endpoint)| (api, endpoint.base_url))
                        .collect::<BTreeMap<_, _>>(),
                    context_window: entry.limit.context,
                    max_context_window: entry.limit.max_context,
                    max_tokens: entry.limit.output,
                    input_cost: entry.cost.text.input.price,
                    output_cost: entry.cost.text.output.price,
                    cache_read_cost: entry
                        .cost
                        .text
                        .input
                        .cache
                        .read
                        .map_or(0.0, |value| value.value()),
                    cache_write_cost: entry
                        .cost
                        .text
                        .input
                        .cache
                        .write
                        .map_or(0.0, |value| value.value()),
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
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    limit: Limit,
    #[serde(default)]
    api: BTreeMap<String, ApiEndpoint>,
    #[serde(default)]
    cost: Cost,
    #[serde(default)]
    capabilities: Option<Capabilities>,
    #[serde(default)]
    modalities: Option<Modalities>,
}

#[derive(Debug, Deserialize)]
struct Modalities {
    #[serde(default)]
    input: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct Limit {
    #[serde(default)]
    context: Option<u64>,
    #[serde(default)]
    max_context: Option<u64>,
    #[serde(default)]
    output: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct ApiEndpoint {
    base_url: String,
}

#[derive(Debug, Default, Deserialize)]
struct Cost {
    #[serde(default)]
    text: TextCost,
}

#[derive(Debug, Default, Deserialize)]
struct TextCost {
    #[serde(default)]
    input: InputCost,
    #[serde(default)]
    output: OutputCost,
}

#[derive(Debug, Default, Deserialize)]
struct InputCost {
    #[serde(default)]
    price: f64,
    #[serde(default)]
    cache: CacheCost,
}

#[derive(Debug, Default, Deserialize)]
struct CacheCost {
    #[serde(default)]
    read: Option<CostValue>,
    #[serde(default)]
    write: Option<CostValue>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CostValue {
    Number(f64),
    Map(BTreeMap<String, f64>),
}

impl CostValue {
    fn value(&self) -> f64 {
        match self {
            Self::Number(value) => *value,
            Self::Map(values) => values.values().copied().reduce(f64::min).unwrap_or(0.0),
        }
    }
}

#[derive(Debug, Default, Deserialize)]
struct OutputCost {
    #[serde(default)]
    price: f64,
}

#[derive(Debug, Deserialize)]
struct Capabilities {
    #[serde(default)]
    reasoning: Option<Reasoning>,
}

#[derive(Debug, Deserialize)]
struct Reasoning {
    #[serde(default)]
    supported: bool,
    #[serde(default)]
    effort: Vec<String>,
    #[serde(default)]
    default: Option<ReasoningDefault>,
}

#[derive(Debug, Deserialize)]
struct ReasoningDefault {
    value: String,
}

fn thinking_levels(capabilities: Option<&Capabilities>) -> (Vec<String>, String) {
    let fallback = || {
        (
            super::DEFAULT_THINKING_LEVELS
                .iter()
                .map(|level| (*level).to_owned())
                .collect::<Vec<_>>(),
            "medium".to_owned(),
        )
    };
    let Some(reasoning) = capabilities.and_then(|cap| cap.reasoning.as_ref()) else {
        return fallback();
    };
    if !reasoning.supported {
        return (vec!["off".to_owned()], "off".to_owned());
    }
    if reasoning.effort.is_empty() {
        return fallback();
    }

    let mut levels = vec!["off".to_owned()];
    for level in &reasoning.effort {
        let level = if level == "none" {
            "off"
        } else {
            level.as_str()
        };
        if level != "off" && !levels.iter().any(|existing| existing == level) {
            levels.push(level.to_owned());
        }
    }
    let preferred = reasoning
        .default
        .as_ref()
        .map(|default| {
            if default.value == "none" {
                "off".to_owned()
            } else {
                default.value.clone()
            }
        })
        .filter(|level| levels.contains(level))
        .or_else(|| {
            ["medium", "high"]
                .into_iter()
                .find(|level| levels.iter().any(|existing| existing == level))
                .map(str::to_owned)
        })
        .unwrap_or_else(|| "off".to_owned());
    (levels, preferred)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sends_the_opencode_session_header() {
        assert_eq!(
            OpenCodeGo.request_headers(Path::new("."), "abc"),
            vec![("x-opencode-session", "abc".to_owned())]
        );
    }

    #[test]
    fn parses_model_defined_thinking_levels() {
        let models = OpenCodeGo
            .parse_models(
                r#"{"data":[{
                    "id":"model-a",
                    "capabilities":{"reasoning":{"supported":true,"effort":["low","high","max"],"default":{"type":"effort","value":"max"}}}
                },{
                    "id":"model-b",
                    "capabilities":{"reasoning":{"supported":false}}
                },{
                    "id":"model-c"
                }]}"#,
                "https://opencode.ai/inference/go/v1/models",
            )
            .unwrap();
        assert_eq!(models[0].thinking_levels, ["off", "low", "high", "max"]);
        assert_eq!(models[0].default_thinking_level, "max");
        assert_eq!(models[1].thinking_levels, ["off"]);
        assert_eq!(models[1].default_thinking_level, "off");
        assert_eq!(models[2].thinking_levels, ["off", "low", "medium", "high"]);
        assert_eq!(models[2].default_thinking_level, "medium");
    }

    #[test]
    fn parses_opencode_go_model_listing() {
        let models = OpenCodeGo
            .parse_models(
                r#"{"object":"list","data":[{
                    "id":"kimi-k3",
                    "name":"Kimi K3",
                    "limit":{"context":256000,"output":32000},
                    "modalities":{"input":["text","image/png"],"output":["text"]},
                    "api":{"chat-completions":{"base_url":"https://opencode.ai/inference/go/openai/v1"}}
                }]}"#,
                "https://opencode.ai/inference/go/v1/models",
            )
            .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].id, "kimi-k3");
        assert_eq!(models[0].name, "Kimi K3");
        assert_eq!(models[0].context_window, Some(256_000));
        assert_eq!(
            models[0].apis["chat-completions"],
            "https://opencode.ai/inference/go/openai/v1"
        );
        assert_eq!(models[0].input, ["text", "image"]);
    }
}
