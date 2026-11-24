use crate::fs_util::write_atomic;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::{
    collections::BTreeMap,
    fs,
    net::IpAddr,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
};

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub server: Server,
    pub models: BTreeMap<String, Model>,
    pub users: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Server {
    pub host: String,
    #[serde(default = "default_port", deserialize_with = "deserialize_port")]
    pub port: u16,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log: Option<PathBuf>,
    pub rate_limit: u32,
    pub max_concurrency: usize,
    pub allow_insecure_upstream: bool,
}

impl Default for Server {
    fn default() -> Self {
        Self {
            host: "127.0.0.1".into(),
            port: default_port(),
            log: None,
            rate_limit: 100,
            max_concurrency: 128,
            allow_insecure_upstream: false,
        }
    }
}

fn default_port() -> u16 {
    8001
}

/// Accept both `port: 8001` and the older quoted form `port: "8001"`.
fn deserialize_port<'de, D>(deserializer: D) -> std::result::Result<u16, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum Port {
        Number(u16),
        Text(String),
    }

    match Port::deserialize(deserializer)? {
        Port::Number(port) => Ok(port),
        Port::Text(text) => text.trim().parse().map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub endpoint: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub modelname: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "is_false")]
    pub reasoning: bool,
    #[serde(default = "default_input", skip_serializing_if = "is_default_input")]
    pub input: Vec<String>,
    #[serde(default, skip_serializing_if = "Cost::is_default")]
    pub cost: Cost,
    #[serde(
        default = "default_context_window",
        skip_serializing_if = "is_default_context_window"
    )]
    pub context_window: u64,
    #[serde(
        default = "default_max_tokens",
        skip_serializing_if = "is_default_max_tokens"
    )]
    pub max_tokens: u64,
}

#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(default, deny_unknown_fields)]
pub struct Cost {
    pub input: f64,
    pub output: f64,
    #[serde(alias = "cacheRead")]
    pub cache_read: f64,
    #[serde(alias = "cacheWrite")]
    pub cache_write: f64,
}

impl Cost {
    fn is_default(&self) -> bool {
        self.input == 0.0 && self.output == 0.0 && self.cache_read == 0.0 && self.cache_write == 0.0
    }
}

fn default_input() -> Vec<String> {
    vec!["text".into()]
}

fn default_context_window() -> u64 {
    128_000
}

fn default_max_tokens() -> u64 {
    16_384
}

fn is_false(value: &bool) -> bool {
    !*value
}

fn is_default_input(value: &[String]) -> bool {
    value.len() == 1 && value[0] == "text"
}

fn is_default_context_window(value: &u64) -> bool {
    *value == default_context_window()
}

fn is_default_max_tokens(value: &u64) -> bool {
    *value == default_max_tokens()
}

impl Default for Model {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            modelname: None,
            api_key: None,
            name: None,
            reasoning: false,
            input: default_input(),
            cost: Cost::default(),
            context_window: default_context_window(),
            max_tokens: default_max_tokens(),
        }
    }
}

impl Model {
    pub fn upstream_name<'a>(&'a self, alias: &'a str) -> &'a str {
        self.modelname.as_deref().unwrap_or(alias)
    }

    pub fn display_name<'a>(&'a self, alias: &'a str) -> &'a str {
        self.name.as_deref().unwrap_or(alias)
    }
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text =
            fs::read_to_string(path).with_context(|| format!("read config {}", path.display()))?;
        let config: Self = serde_yaml_ng::from_str(&text)
            .with_context(|| format!("parse config {}", path.display()))?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        if self.server.host.trim().is_empty() {
            bail!("server.host cannot be empty");
        }
        if self.server.host.chars().any(char::is_whitespace) {
            bail!("server.host must not contain whitespace");
        }
        if self.server.port == 0 {
            bail!("server.port must be between 1 and 65535");
        }
        if self.server.max_concurrency == 0 {
            bail!("server.max_concurrency must be greater than zero");
        }
        for (alias, model) in &self.models {
            self.validate_model(alias, model)?;
        }
        let mut owners = BTreeMap::new();
        for (name, key) in &self.users {
            if name.trim().is_empty() {
                bail!("user name cannot be empty");
            }
            if key.is_empty() {
                bail!("user {name:?} has an empty API key");
            }
            if key.chars().any(char::is_whitespace) {
                bail!("user {name:?} API key must not contain whitespace");
            }
            if let Some(other) = owners.insert(key, name) {
                bail!("users {other:?} and {name:?} share the same API key");
            }
        }
        Ok(())
    }

    /// Validate one model. Used by [`Self::validate`] and by the CLI, which
    /// needs to check a model before inserting it.
    pub(crate) fn validate_model(&self, alias: &str, model: &Model) -> Result<()> {
        if alias.trim().is_empty() {
            bail!("model alias cannot be empty");
        }
        let url = reqwest::Url::parse(&model.endpoint)
            .with_context(|| format!("invalid endpoint for model {alias:?}"))?;
        if !matches!(url.scheme(), "http" | "https") {
            bail!("model {alias:?} endpoint must use http or https");
        }
        if !url.username().is_empty() || url.password().is_some() {
            bail!("model {alias:?} endpoint must not contain credentials; use api_key");
        }
        if url.query().is_some() || url.fragment().is_some() {
            bail!("model {alias:?} endpoint must not contain a query string or fragment");
        }
        if url.scheme() == "http"
            && !self.server.allow_insecure_upstream
            && !is_loopback_host(url.host_str().unwrap_or_default())
        {
            bail!(
                "model {alias:?} uses plaintext HTTP; use HTTPS or set server.allow_insecure_upstream: true"
            );
        }
        if model.context_window == 0 {
            bail!("model {alias:?} context_window must be greater than zero");
        }
        if model.max_tokens == 0 {
            bail!("model {alias:?} max_tokens must be greater than zero");
        }
        if model.input.is_empty()
            || model
                .input
                .iter()
                .any(|input| !matches!(input.as_str(), "text" | "image"))
        {
            bail!("model {alias:?} input must contain only text or image");
        }
        if let Some(name) = &model.name
            && name.trim().is_empty()
        {
            bail!("model {alias:?} name cannot be empty");
        }
        if let Some(modelname) = &model.modelname
            && modelname.trim().is_empty()
        {
            bail!("model {alias:?} modelname cannot be empty");
        }
        if let Some(api_key) = &model.api_key
            && api_key.trim().is_empty()
        {
            bail!("model {alias:?} api_key cannot be empty");
        }
        if [
            model.cost.input,
            model.cost.output,
            model.cost.cache_read,
            model.cost.cache_write,
        ]
        .iter()
        .any(|cost| !cost.is_finite() || *cost < 0.0)
        {
            bail!("model {alias:?} cost values must be finite and non-negative");
        }
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        let text = serde_yaml_ng::to_string(self).context("serialize config")?;
        write_atomic(path, text.as_bytes())
    }
}

/// Whether an upstream endpoint uses plaintext HTTP to a non-loopback host.
pub fn is_remote_plaintext_endpoint(endpoint: &str) -> bool {
    reqwest::Url::parse(endpoint).is_ok_and(|url| {
        url.scheme() == "http" && url.host_str().is_some_and(|host| !is_loopback_host(host))
    })
}

/// Whether an upstream host is loopback. `Url::host_str` keeps the brackets
/// around IPv6 literals, so strip them before parsing as an address.
fn is_loopback_host(host: &str) -> bool {
    let host = host
        .strip_prefix('[')
        .and_then(|host| host.strip_suffix(']'))
        .unwrap_or(host);
    host.eq_ignore_ascii_case("localhost")
        || host.parse::<IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

pub fn warn_if_insecure(path: &Path) {
    if let Ok(metadata) = fs::metadata(path) {
        let mode = metadata.permissions().mode() & 0o777;
        if mode & 0o077 != 0 {
            tracing::warn!(
                path = %path.display(),
                mode = format!("{mode:o}"),
                "config file is accessible by other users"
            );
        }
    }
}

pub fn default_path() -> PathBuf {
    config_dir(
        std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from),
        std::env::var_os("HOME").map(PathBuf::from),
    )
    .join("tproxy.yaml")
}

fn config_dir(xdg: Option<PathBuf>, home: Option<PathBuf>) -> PathBuf {
    xdg.or_else(|| home.map(|home| home.join(".config")))
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_example_config() {
        let config: Config = serde_yaml_ng::from_str(
            r#"
server:
  host: "0.0.0.0"
  port: "8001"
  log: "/path/to/log"

models:
  "morph-dsv41flash-1017":
    endpoint: "https://api.morphllm.com/v1"
    modelname: "morph-dsv41flash-1017"
    api_key: "morph-api-key"

users:
  me: "API_KEY"
"#,
        )
        .unwrap();

        assert_eq!(config.server.port, 8001);
        assert_eq!(
            config.models["morph-dsv41flash-1017"].endpoint,
            "https://api.morphllm.com/v1"
        );
        assert_eq!(config.users["me"], "API_KEY");
    }

    #[test]
    fn default_config_path_uses_xdg_config_home() {
        assert_eq!(
            config_dir(Some("/tmp/xdg".into()), Some("/home/me".into())).join("tproxy.yaml"),
            Path::new("/tmp/xdg/tproxy.yaml")
        );
        assert_eq!(
            config_dir(None, Some("/home/me".into())).join("tproxy.yaml"),
            Path::new("/home/me/.config/tproxy.yaml")
        );
        assert_eq!(
            config_dir(None, None).join("tproxy.yaml"),
            Path::new("./tproxy.yaml")
        );
    }

    #[test]
    fn empty_config_uses_defaults() {
        let config: Config = serde_yaml_ng::from_str("").unwrap();
        assert_eq!(config.server.host, "127.0.0.1");
    }

    #[test]
    fn defaults_are_optional() {
        let config: Config = serde_yaml_ng::from_str("models: {}\n").unwrap();
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.server.port, 8001);
        assert_eq!(config.server.rate_limit, 100);
        assert_eq!(config.server.max_concurrency, 128);
        assert!(!config.server.allow_insecure_upstream);
        assert!(config.users.is_empty());
    }

    #[test]
    fn rejects_zero_concurrency() {
        let mut config = Config::default();
        config.server.max_concurrency = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_unknown_fields() {
        assert!(serde_yaml_ng::from_str::<Config>("rate_limt: 5\n").is_err());
        assert!(serde_yaml_ng::from_str::<Config>("server:\n  max_concurrencyy: 5\n").is_err());
        assert!(
            serde_yaml_ng::from_str::<Config>(
                "models:\n  alias:\n    endpoint: https://example.com/v1\n    typo: 1\n"
            )
            .is_err()
        );
    }

    #[test]
    fn parses_integer_and_quoted_ports() {
        let config: Config = serde_yaml_ng::from_str("server:\n  port: 9000\n").unwrap();
        assert_eq!(config.server.port, 9000);
        let config: Config = serde_yaml_ng::from_str("server:\n  port: \"9000\"\n").unwrap();
        assert_eq!(config.server.port, 9000);
        assert!(serde_yaml_ng::from_str::<Config>("server:\n  port: nope\n").is_err());
    }

    #[test]
    fn rejects_bad_bind_address() {
        let mut config = Config::default();
        config.server.host = "  ".into();
        assert!(config.validate().is_err());
        config.server.host = "127.0.0.1 ".into();
        assert!(config.validate().is_err());
        config.server.host = "127.0.0.1".into();
        config.server.port = 0;
        assert!(config.validate().is_err());
    }

    #[test]
    fn detects_remote_plaintext_endpoints() {
        assert!(is_remote_plaintext_endpoint("http://example.com/v1"));
        assert!(is_remote_plaintext_endpoint("HTTP://example.com/v1"));
        assert!(!is_remote_plaintext_endpoint("https://example.com/v1"));
        assert!(!is_remote_plaintext_endpoint("http://127.0.0.1:8080/v1"));
        assert!(!is_remote_plaintext_endpoint("http://localhost/v1"));
        assert!(!is_remote_plaintext_endpoint("http://[::1]:8080/v1"));
        assert!(!is_remote_plaintext_endpoint("not a url"));
    }

    #[test]
    fn rejects_endpoint_query_and_fragment() {
        let mut config = Config::default();
        config.models.insert(
            "alias".into(),
            Model {
                endpoint: "https://example.com/v1?key=1".into(),
                ..Default::default()
            },
        );
        assert!(config.validate().is_err());
        config.models.insert(
            "alias".into(),
            Model {
                endpoint: "https://example.com/v1#frag".into(),
                ..Default::default()
            },
        );
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_duplicate_user_keys() {
        let mut config = Config::default();
        config.users.insert("alice".into(), "sk-same".into());
        config.users.insert("bob".into(), "sk-same".into());
        assert!(config.validate().is_err());
        config.users.insert("bob".into(), "sk-other".into());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn rejects_remote_plaintext_upstream() {
        let mut config = Config::default();
        let model = Model {
            endpoint: "http://example.com/v1".into(),
            ..Default::default()
        };
        config.models.insert("remote".into(), model.clone());
        assert!(config.validate().is_err());
        config.server.allow_insecure_upstream = true;
        assert!(config.validate().is_ok());

        config.server.allow_insecure_upstream = false;
        config.models.clear();
        config.models.insert(
            "local".into(),
            Model {
                endpoint: "http://127.0.0.1:8080/v1".into(),
                ..model
            },
        );
        assert!(config.validate().is_ok());
    }

    #[test]
    fn rejects_empty_model_fields() {
        let mut config = Config::default();
        let model = Model {
            endpoint: "https://example.com/v1".into(),
            ..Default::default()
        };
        config.models.insert("alias".into(), model.clone());
        assert!(config.validate().is_ok());

        config.models.insert(
            "alias".into(),
            Model {
                modelname: Some("  ".into()),
                ..model.clone()
            },
        );
        assert!(config.validate().is_err());

        config.models.insert(
            "alias".into(),
            Model {
                api_key: Some(String::new()),
                ..model
            },
        );
        assert!(config.validate().is_err());
    }

    #[test]
    fn rejects_whitespace_user_key() {
        let mut config = Config::default();
        config.users.insert("me".into(), "sk-test key".into());
        assert!(config.validate().is_err());
        config.users.insert("me".into(), "sk-test-key".into());
        assert!(config.validate().is_ok());
    }

    #[test]
    fn allows_ipv6_loopback_plaintext_upstream() {
        let mut config = Config::default();
        config.models.insert(
            "local6".into(),
            Model {
                endpoint: "http://[::1]:8080/v1".into(),
                ..Default::default()
            },
        );
        assert!(config.validate().is_ok());
    }

    #[test]
    fn rejects_remote_ipv6_plaintext_upstream() {
        let mut config = Config::default();
        config.models.insert(
            "remote6".into(),
            Model {
                endpoint: "http://[2001:db8::1]/v1".into(),
                ..Default::default()
            },
        );
        assert!(config.validate().is_err());
    }

    #[test]
    fn modelname_falls_back_to_alias() {
        let model = Model {
            endpoint: "http://localhost/v1".into(),
            ..Default::default()
        };
        assert_eq!(model.upstream_name("alias"), "alias");
        assert_eq!(model.display_name("alias"), "alias");
        assert_eq!(model.context_window, 128_000);
        assert_eq!(model.max_tokens, 16_384);
        assert_eq!(model.input, ["text"]);
    }

    #[test]
    fn parses_model_metadata() {
        let config: Config = serde_yaml_ng::from_str(
            r#"
models:
  alias:
    endpoint: "https://example.com/v1"
    name: "Alias Model"
    context_window: 64000
    max_tokens: 8000
    reasoning: true
    input: ["text", "image"]
    cost:
      input: 1.5
      output: 2.5
      cache_read: 0.5
      cache_write: 0.25
users: {}
"#,
        )
        .unwrap();
        let model = &config.models["alias"];
        assert_eq!(model.display_name("alias"), "Alias Model");
        assert_eq!(model.context_window, 64_000);
        assert_eq!(model.max_tokens, 8_000);
        assert!(model.reasoning);
        assert_eq!(model.input, ["text", "image"]);
        assert_eq!(model.cost.cache_read, 0.5);
        assert_eq!(model.cost.cache_write, 0.25);
        assert!(config.validate().is_ok());
    }

    #[test]
    fn save_load_roundtrip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tproxy.yaml");
        let mut config = Config::default();
        config.users.insert("me".into(), "sk-test".into());
        config.models.insert(
            "alias".into(),
            Model {
                endpoint: "http://localhost/v1".into(),
                modelname: Some("upstream".into()),
                ..Default::default()
            },
        );
        config.save(&path).unwrap();
        let text = fs::read_to_string(&path).unwrap();
        assert!(text.contains("port: 8001"), "{text}");
        assert!(!text.contains("log: null"), "{text}");
        assert_eq!(Config::load(&path).unwrap().users["me"], "sk-test");
    }

    #[test]
    fn accepts_camel_case_cost_aliases() {
        let config: Config = serde_yaml_ng::from_str(
            "models:\n  alias:\n    endpoint: https://example.com/v1\n    cost:\n      cacheRead: 1.5\n      cacheWrite: 2.5\n",
        )
        .unwrap();
        assert_eq!(config.models["alias"].cost.cache_read, 1.5);
        assert_eq!(config.models["alias"].cost.cache_write, 2.5);
    }

    #[test]
    fn save_sets_private_permissions() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tproxy.yaml");
        Config::default().save(&path).unwrap();
        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
}
