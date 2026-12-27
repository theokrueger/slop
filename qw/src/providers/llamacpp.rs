//! A local llama.cpp server (llama-server) and its model catalog.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use super::{ModelEndpoint, Provider, load_auth};
use crate::images::{inferred_input_modalities, normalize_input_modalities};

const DEFAULT_BASE_URL: &str = "http://127.0.0.1:8080/v1";
const DEFAULT_CONTEXT_WINDOW: u64 = 32_768;
const DEFAULT_MAX_TOKENS: u64 = 8_192;
/// Chat templates accept these efforts, and the top-level `none` turns
/// thinking off on every template.
const THINKING_LEVELS: [&str; 3] = ["off", "low", "high"];
const DEFAULT_THINKING_LEVEL: &str = "high";

#[derive(Debug)]
pub struct LlamaCpp;

fn configured_base_url(stored: Option<&str>) -> String {
    stored
        .map(str::to_owned)
        .or_else(|| std::env::var("LLAMACPP_URL").ok())
        .filter(|url| !url.trim().is_empty())
        .map(|url| normalize_base_url(&url).unwrap_or(url))
        .unwrap_or_else(|| DEFAULT_BASE_URL.to_owned())
}

impl Provider for LlamaCpp {
    fn id(&self) -> &'static str {
        "llamacpp"
    }

    fn name(&self) -> &'static str {
        "llama.cpp"
    }

    fn auth_env(&self) -> &'static [&'static str] {
        &["LLAMACPP_API_KEY"]
    }

    fn models_endpoint(&self, data_dir: &Path) -> String {
        let base = self.base_url(data_dir).unwrap_or_else(|| {
            normalize_base_url(DEFAULT_BASE_URL).expect("the static llama.cpp URL is valid")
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
            .context("invalid llama.cpp models endpoint")?;
        let mut seen = BTreeSet::new();
        Ok(listing
            .data
            .into_iter()
            .filter_map(|entry| {
                let id = entry.id.trim().to_owned();
                if id.is_empty() || !seen.insert(id.clone()) || !is_chat_model(&entry) {
                    return None;
                }
                let context_window = match (
                    served_context_window(&entry),
                    trained_context_window(&entry),
                ) {
                    (Some(served), Some(trained)) => Some(served.min(trained)),
                    (served, trained) => served.or(trained),
                }
                .unwrap_or(DEFAULT_CONTEXT_WINDOW);
                let raw_input = entry
                    .architecture
                    .as_ref()
                    .map(|architecture| architecture.input_modalities.as_slice())
                    .unwrap_or_default();
                let input = if raw_input.is_empty() {
                    inferred_input_modalities("llamacpp", &id)
                } else {
                    normalize_input_modalities(raw_input)
                };
                Some(ModelEndpoint {
                    name: entry
                        .name
                        .filter(|name| !name.trim().is_empty())
                        .unwrap_or_else(|| id.clone()),
                    id,
                    apis: BTreeMap::from([("chat-completions".to_owned(), base_url.to_owned())]),
                    context_window: Some(context_window),
                    max_context_window: None,
                    max_tokens: Some(DEFAULT_MAX_TOKENS.min(context_window)),
                    input_cost: 0.0,
                    output_cost: 0.0,
                    cache_read_cost: 0.0,
                    cache_write_cost: 0.0,
                    thinking_levels: THINKING_LEVELS
                        .iter()
                        .map(|level| (*level).to_owned())
                        .collect(),
                    default_thinking_level: DEFAULT_THINKING_LEVEL.to_owned(),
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
    /// Router servers report the trained window as `context_length`.
    #[serde(default)]
    context_length: Option<u64>,
    /// Single-model servers report it under `meta`.
    #[serde(default)]
    meta: Option<Meta>,
    #[serde(default)]
    architecture: Option<Architecture>,
    /// Router servers report the launch arguments of the model's server.
    #[serde(default)]
    status: Option<serde_json::Value>,
}

#[derive(Debug, Deserialize)]
struct Meta {
    #[serde(default)]
    n_ctx_train: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct Architecture {
    #[serde(default)]
    input_modalities: Vec<String>,
    #[serde(default)]
    output_modalities: Vec<String>,
}

fn normalize_base_url(value: &str) -> Result<String> {
    let mut input = value.trim();
    if input.is_empty() {
        bail!("llama.cpp URL is required");
    }
    let owned;
    if !input.contains("://") {
        owned = format!("http://{input}");
        input = &owned;
    }
    if !input.starts_with("http://") && !input.starts_with("https://") {
        bail!("llama.cpp URL must use http:// or https://");
    }
    if input.contains(['?', '#']) {
        bail!("llama.cpp URL must not contain a query or fragment");
    }
    let scheme_end = input.find("://").unwrap_or(0) + 3;
    let remainder = &input[scheme_end..];
    let host = remainder.split('/').next().unwrap_or_default();
    if host.is_empty() {
        bail!("llama.cpp URL must include a host");
    }

    let mut path = input.trim_end_matches('/').to_owned();
    for suffix in ["/chat/completions", "/models"] {
        if let Some(base) = path.strip_suffix(suffix) {
            path = base.to_owned();
            break;
        }
    }
    if !path.ends_with("/v1") {
        path.push_str("/v1");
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

/// The window the running server actually serves, from its launch arguments.
/// A router server reports the arguments of the model's own llama-server.
fn served_context_window(entry: &Entry) -> Option<u64> {
    let args = entry.status.as_ref()?.get("args")?.as_array()?;
    let mut args = args.iter().filter_map(serde_json::Value::as_str);
    while let Some(arg) = args.next() {
        if let Some(value) = arg
            .strip_prefix("--ctx-size=")
            .or_else(|| arg.strip_prefix("-c="))
        {
            return positive(value.parse().ok());
        }
        if matches!(arg, "--ctx-size" | "-c") {
            return positive(args.next()?.parse().ok());
        }
    }
    None
}

fn trained_context_window(entry: &Entry) -> Option<u64> {
    positive(entry.context_length).or_else(|| positive(entry.meta.as_ref()?.n_ctx_train))
}

fn positive(value: Option<u64>) -> Option<u64> {
    value.filter(|value| *value > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_server_urls() {
        for (input, expected) in [
            ("127.0.0.1:8123", "http://127.0.0.1:8123/v1"),
            ("http://127.0.0.1:8123", "http://127.0.0.1:8123/v1"),
            ("http://127.0.0.1:8123/", "http://127.0.0.1:8123/v1"),
            ("http://127.0.0.1:8123/v1", "http://127.0.0.1:8123/v1"),
            (
                "http://127.0.0.1:8123/v1/models",
                "http://127.0.0.1:8123/v1",
            ),
            (
                "https://gpu.test/llama/v1/chat/completions",
                "https://gpu.test/llama/v1",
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
    fn parses_router_catalogs_with_the_served_context() {
        let models = LlamaCpp
            .parse_models(
                r#"{"object":"list","data":[
                    {
                        "id":"qwen4",
                        "object":"model",
                        "owned_by":"llamacpp",
                        "status":{"value":"loaded","args":["/usr/bin/llama-server","--port","54119","--alias","qwen4","--ctx-size","524288"]},
                        "architecture":{"input_modalities":["text"],"output_modalities":["text"]},
                        "context_length":1048576
                    },
                    {
                        "id":"vision",
                        "name":"Vision",
                        "status":{"value":"unloaded","args":["--ctx-size=16384"]},
                        "architecture":{"input_modalities":["text","image"],"output_modalities":["text"]}
                    },
                    {"id":"embed","architecture":{"output_modalities":["embeddings"]}},
                    {"id":"qwen4"}
                ]}"#,
                "http://127.0.0.1:8123/v1/models",
            )
            .unwrap();

        assert_eq!(models.len(), 2);
        let qwen = &models[0];
        assert_eq!(qwen.id, "qwen4");
        assert_eq!(qwen.name, "qwen4");
        assert_eq!(qwen.context_window, Some(524_288));
        assert_eq!(qwen.max_tokens, Some(8_192));
        assert_eq!(qwen.thinking_levels, ["off", "low", "high"]);
        assert_eq!(qwen.default_thinking_level, "high");
        assert_eq!(qwen.input, ["text"]);
        assert_eq!(qwen.apis["chat-completions"], "http://127.0.0.1:8123/v1");
        assert_eq!(models[1].name, "Vision");
        assert_eq!(models[1].context_window, Some(16_384));
        assert_eq!(models[1].input, ["text", "image"]);
    }

    #[test]
    fn parses_single_model_catalogs_without_modalities() {
        let models = LlamaCpp
            .parse_models(
                r#"{"object":"list","data":[
                    {"id":"qwen2.5-vl-7b","object":"model","owned_by":"llamacpp","meta":{"n_ctx_train":32768}}
                ]}"#,
                "http://127.0.0.1:8080/v1/models",
            )
            .unwrap();
        assert_eq!(models.len(), 1);
        assert_eq!(models[0].context_window, Some(32_768));
        assert_eq!(models[0].input, ["text", "image"]);
        assert_eq!(
            models[0].apis["chat-completions"],
            "http://127.0.0.1:8080/v1"
        );
    }

    #[test]
    fn refresh_reads_the_local_model_listing() {
        let directory = tempfile::tempdir().unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let address = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = [0_u8; 2048];
            let read = std::io::Read::read(&mut stream, &mut request).unwrap();
            let request = String::from_utf8_lossy(&request[..read]);
            assert!(request.starts_with("GET /v1/models HTTP/1.1"), "{request}");
            assert!(
                request
                    .to_ascii_lowercase()
                    .contains("authorization: bearer none")
            );
            let body = r#"{"data":[{"id":"qwen4","context_length":1048576,"status":{"value":"unloaded","args":["--ctx-size","32768"]}}]}"#;
            std::io::Write::write_all(
                &mut stream,
                format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .as_bytes(),
            )
            .unwrap();
        });
        crate::providers::login_with_base_url(
            directory.path(),
            "llamacpp",
            "",
            Some(&format!("http://{address}")),
        )
        .unwrap();

        let report = crate::providers::refresh(directory.path(), "llamacpp").unwrap();
        server.join().unwrap();
        assert_eq!(report.model_count, 1);
        assert_eq!(report.endpoint, format!("http://{address}/v1/models"));
        let catalog = crate::providers::load_cache(directory.path(), "llamacpp").unwrap();
        assert_eq!(catalog.models[0].id, "qwen4");
        assert_eq!(catalog.models[0].context_window, Some(32_768));
        assert_eq!(
            catalog.models[0].apis["chat-completions"],
            format!("http://{address}/v1")
        );
        let auth = crate::providers::statuses(directory.path());
        assert!(
            auth.iter()
                .find(|status| status.id == "llamacpp")
                .unwrap()
                .logged_in
        );
    }

    #[test]
    fn local_servers_do_not_require_an_api_key() {
        assert_eq!(LlamaCpp.anonymous_api_key(), Some("none"));
        assert_eq!(
            LlamaCpp.base_url(Path::new("/definitely/missing")),
            Some(DEFAULT_BASE_URL.to_owned())
        );
        assert_eq!(
            LlamaCpp.models_endpoint(Path::new("/definitely/missing")),
            "http://127.0.0.1:8080/v1/models"
        );
    }
}
