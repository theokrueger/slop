//! Bifrost's OpenAI-compatible gateway.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::{DEFAULT_THINKING_LEVELS, ModelEndpoint, Provider, load_auth};
use crate::images::{inferred_input_modalities, normalize_input_modalities};

const DEFAULT_BASE_URL: &str = "http://localhost:8080/openai/v1";
const DEFAULT_CONTEXT_WINDOW: u64 = 128_000;
const DEFAULT_MAX_TOKENS: u64 = 8_192;

#[derive(Debug)]
pub struct Bifrost;

fn configured_base_url(stored: Option<&str>) -> String {
    stored
        .map(str::to_owned)
        .or_else(|| std::env::var("BIFROST_URL").ok())
        .filter(|url| !url.trim().is_empty())
        .map(|url| normalize_base_url(&url).unwrap_or(url))
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
}

impl Provider for Bifrost {
    fn id(&self) -> &'static str {
        "bifrost"
    }

    fn name(&self) -> &'static str {
        "Bifrost"
    }

    fn auth_env(&self) -> &'static [&'static str] {
        &["BIFROST_API_KEY"]
    }

    fn models_endpoint(&self, data_dir: &Path) -> String {
        let base = self.base_url(data_dir).unwrap_or_else(|| {
            self.normalize_base_url(DEFAULT_BASE_URL)
                .expect("the static Bifrost URL is valid")
        });
        format!("{base}/models")
    }

    fn has_custom_base_url(&self) -> bool {
        true
    }

    fn base_url(&self, data_dir: &Path) -> Option<String> {
        let auth = load_auth(data_dir);
        self.configured_base_url(
            auth.providers
                .get(self.id())
                .and_then(|credential| credential.base_url.as_deref()),
        )
    }

    fn configured_base_url(&self, stored_base_url: Option<&str>) -> Option<String> {
        Some(configured_base_url(stored_base_url))
    }

    fn normalize_base_url(&self, value: &str) -> Result<String> {
        normalize_base_url(value)
    }

    fn anonymous_api_key(&self) -> Option<&'static str> {
        Some("none")
    }

    fn parse_models(&self, body: &str, models_endpoint: &str) -> Result<Vec<ModelEndpoint>> {
        let listing: Listing = serde_json::from_str(body).context("invalid model listing")?;
        let base_url = models_endpoint
            .strip_suffix("/models")
            .context("invalid Bifrost models endpoint")?;
        let mut seen = BTreeSet::new();
        Ok(listing
            .data
            .into_iter()
            .filter_map(|entry| {
                let id = entry.id.trim().to_owned();
                if id.is_empty() || !seen.insert(id.clone()) || !is_chat_model(&entry) {
                    return None;
                }
                let context_window = positive(entry.context_window)
                    .or_else(|| positive(entry.context_length))
                    .unwrap_or(DEFAULT_CONTEXT_WINDOW);
                let max_tokens = positive(entry.max_output_tokens)
                    .unwrap_or(DEFAULT_MAX_TOKENS)
                    .min(context_window);
                let reasoning = is_reasoning_model(&entry, &id);
                let raw_input = entry
                    .architecture
                    .as_ref()
                    .map(|architecture| architecture.input_modalities.clone())
                    .unwrap_or_default();
                let input = if raw_input.is_empty() {
                    inferred_input_modalities("bifrost", &id)
                } else {
                    normalize_input_modalities(&raw_input)
                };
                Some(ModelEndpoint {
                    name: entry
                        .normalized_name
                        .or(entry.name)
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| id.clone()),
                    id,
                    apis: BTreeMap::from([("chat-completions".to_owned(), base_url.to_owned())]),
                    context_window: Some(context_window),
                    max_context_window: positive(entry.max_context_window),
                    max_tokens: Some(max_tokens),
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
                    default_thinking_level: if reasoning {
                        "medium".to_owned()
                    } else {
                        "off".to_owned()
                    },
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
    name: Option<String>,
    normalized_name: Option<String>,
    context_window: Option<u64>,
    max_context_window: Option<u64>,
    context_length: Option<u64>,
    max_output_tokens: Option<u64>,
    architecture: Option<Architecture>,
    reasoning: Option<bool>,
    supports_reasoning: Option<bool>,
    capabilities: Option<Capabilities>,
}

#[derive(Debug, Deserialize)]
struct Architecture {
    #[serde(default)]
    input_modalities: Vec<String>,
    #[serde(default)]
    output_modalities: Vec<String>,
}

#[derive(Debug, Deserialize)]
struct Capabilities {
    reasoning: Option<bool>,
}

fn normalize_base_url(value: &str) -> Result<String> {
    let mut input = value.trim();
    if input.is_empty() {
        bail!("Bifrost URL is required");
    }
    let owned;
    if !input.contains("://") {
        owned = format!("http://{input}");
        input = &owned;
    }
    if !input.starts_with("http://") && !input.starts_with("https://") {
        bail!("Bifrost URL must use http:// or https://");
    }
    if input.contains(['?', '#']) {
        bail!("Bifrost URL must not contain a query or fragment");
    }
    let scheme_end = input.find("://").unwrap_or(0) + 3;
    let remainder = &input[scheme_end..];
    let host = remainder.split('/').next().unwrap_or_default();
    if host.is_empty() {
        bail!("Bifrost URL must include a host");
    }

    let mut path = input.trim_end_matches('/').to_owned();
    for suffix in ["/chat/completions", "/models"] {
        if let Some(base) = path.strip_suffix(suffix) {
            path = base.to_owned();
            break;
        }
    }
    if !path.ends_with("/v1") {
        if path.ends_with("/openai") {
            path.push_str("/v1");
        } else {
            path.push_str("/openai/v1");
        }
    }
    Ok(path)
}

fn is_chat_model(entry: &Entry) -> bool {
    let Some(architecture) = &entry.architecture else {
        return true;
    };
    architecture.output_modalities.is_empty()
        || architecture.output_modalities.iter().any(|output| {
            output.eq_ignore_ascii_case("text") || output.eq_ignore_ascii_case("chat")
        })
}

fn positive(value: Option<u64>) -> Option<u64> {
    value.filter(|value| *value > 0)
}

/// Prefer explicit capability flags, falling back to conservative
/// model-family hints.
fn is_reasoning_model(entry: &Entry, id: &str) -> bool {
    if let Some(reasoning) = entry
        .reasoning
        .or(entry.supports_reasoning)
        .or_else(|| entry.capabilities.as_ref()?.reasoning)
    {
        return reasoning;
    }
    let id = id.to_ascii_lowercase();
    id.contains("claude")
        || id.contains("kimi-k")
        || id.contains("qwen3")
        || id.contains("mimo")
        || id.contains("grok-4")
        || id.contains("glm-5")
        || id.contains("minimax-m")
        || id.contains("deepseek-r")
        || id.contains("deepseek-v4")
        || id.contains("gemini-2.5")
        || id.contains("gemini-3")
        || id.split(['/', '-']).any(|part| {
            part.strip_prefix('o')
                .is_some_and(|suffix| suffix.chars().next().is_some_and(|c| c.is_ascii_digit()))
        })
        || id.split("gpt-").skip(1).any(|suffix| {
            suffix
                .chars()
                .next()
                .is_some_and(|major| ('5'..='9').contains(&major))
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_gateway_urls() {
        for (input, expected) in [
            ("localhost:8080", DEFAULT_BASE_URL),
            ("http://localhost:8080/openai", DEFAULT_BASE_URL),
            ("http://localhost:8080/openai/v1", DEFAULT_BASE_URL),
            ("http://localhost:8080/openai/v1/models", DEFAULT_BASE_URL),
            (
                "https://gateway.test/custom/v1/chat/completions",
                "https://gateway.test/custom/v1",
            ),
        ] {
            assert_eq!(normalize_base_url(input).unwrap(), expected);
        }
        assert!(normalize_base_url("").is_err());
        assert!(normalize_base_url("ftp://localhost").is_err());
        assert!(normalize_base_url("http://").is_err());
        assert!(normalize_base_url("http://localhost?x=1").is_err());
    }

    #[test]
    fn parses_bifrost_models_and_reasoning_hints() {
        let models = Bifrost
            .parse_models(
                r#"{"data":[
                    {"id":"deepinfra-openai/moonshotai/Kimi-K3.1-Pro","normalized_name":"Kimi K3.1 Pro","context_window":262144,"max_output_tokens":32768},
                    {"id":"plain","name":"Plain","reasoning":false},
                    {"id":"image-only","architecture":{"output_modalities":["image"]}},
                    {"id":"deepinfra-openai/moonshotai/Kimi-K3.1-Pro"}
                ]}"#,
                "http://localhost:8080/openai/v1/models",
            )
            .unwrap();

        assert_eq!(models.len(), 2);
        assert_eq!(models[0].name, "Kimi K3.1 Pro");
        assert_eq!(models[0].context_window, Some(262_144));
        assert_eq!(models[0].max_tokens, Some(32_768));
        assert_eq!(models[0].default_thinking_level, "medium");
        assert_eq!(models[1].thinking_levels, ["off"]);
        assert_eq!(
            models[0].apis["chat-completions"],
            "http://localhost:8080/openai/v1"
        );
    }

    #[test]
    fn local_gateways_do_not_require_an_api_key() {
        assert_eq!(Bifrost.anonymous_api_key(), Some("none"));
        assert_eq!(
            Bifrost.base_url(Path::new("/definitely/missing")),
            Some(DEFAULT_BASE_URL.to_owned())
        );
    }
}
