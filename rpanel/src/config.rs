use std::{
    collections::HashSet,
    net::Ipv6Addr,
    path::{Path, PathBuf},
    str::FromStr,
};

use anyhow::{Context, Result, bail};
use http::uri::{Authority, PathAndQuery};
use indexmap::IndexMap;
use serde::Deserialize;

/// Top-level configuration, loaded from the platform config directory by default
/// (`$XDG_CONFIG_HOME/rpanel.yaml` or `~/.config/rpanel.yaml` on Linux).
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default)]
    pub server: ServerConfig,
    #[serde(default)]
    pub panel: PanelConfig,
    #[serde(default)]
    pub groups: IndexMap<String, Group>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerConfig {
    /// File to append logs to. Logs go to stdout when unset.
    pub log: Option<PathBuf>,
    /// Hostname or IP address without a port. Use bare IPv6 (e.g. `::1`).
    #[serde(default = "default_host")]
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    /// Serve plain HTTP instead of HTTPS.
    #[serde(default)]
    pub allow_insecure: bool,
    /// Accept invalid upstream TLS certificates (self-signed, wrong hostname).
    #[serde(default)]
    pub allow_insecure_upstream: bool,
    pub cert: Option<PathBuf>,
    pub key: Option<PathBuf>,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            log: None,
            host: default_host(),
            port: default_port(),
            allow_insecure: false,
            allow_insecure_upstream: false,
            cert: None,
            key: None,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PanelConfig {
    #[serde(default = "default_true")]
    pub enable: bool,
    /// Reload the panel every N seconds. `0` disables automatic refresh.
    #[serde(default = "default_refresh")]
    pub refresh_seconds: u64,
    #[serde(default)]
    pub status: StatusConfig,
    /// File that stores the network history across restarts. Defaults to the
    /// platform state directory (`~/.local/state/rpanel/network.yaml`). Only
    /// used when the panel and its network status are enabled.
    pub network_state: Option<PathBuf>,
    /// Display name -> URL, rendered in configuration order.
    #[serde(default)]
    pub links: IndexMap<String, String>,
}

impl Default for PanelConfig {
    fn default() -> Self {
        Self {
            enable: true,
            refresh_seconds: default_refresh(),
            status: StatusConfig::default(),
            network_state: None,
            links: IndexMap::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StatusConfig {
    #[serde(default = "default_true")]
    pub storage: bool,
    #[serde(default = "default_true")]
    pub ram: bool,
    #[serde(default = "default_true")]
    pub uptime: bool,
    #[serde(default = "default_true")]
    pub network: bool,
    /// systemd units to report. A plain string is a system unit; use
    /// `{ name: ..., user: true }` for a user unit.
    #[serde(default)]
    pub status: Vec<Service>,
}

impl Default for StatusConfig {
    fn default() -> Self {
        Self {
            storage: true,
            ram: true,
            uptime: true,
            network: true,
            status: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(
    untagged,
    deny_unknown_fields,
    expecting = "a unit name or a mapping with only `name` and optional `user` fields"
)]
pub enum Service {
    System(String),
    Detailed {
        name: String,
        #[serde(default)]
        user: bool,
    },
}

impl Service {
    pub fn name(&self) -> &str {
        match self {
            Self::System(name) | Self::Detailed { name, .. } => name,
        }
    }

    pub fn user(&self) -> bool {
        matches!(self, Self::Detailed { user: true, .. })
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Group {
    /// Upstream hostname or IP address, with an optional port. Use brackets for
    /// IPv6, e.g. `[::1]:8080`.
    pub host: String,
    #[serde(default)]
    pub https: bool,
    /// Incoming path pattern -> upstream path pattern.
    #[serde(default)]
    pub paths: IndexMap<String, String>,
    /// Send `X-Forwarded-Prefix` with the matched incoming path prefix. Enable for
    /// upstreams that build absolute URLs and must know they are served under a
    /// subpath (e.g. apps behind a path-prefix reverse proxy).
    #[serde(default)]
    pub forwarded_prefix: bool,
    /// Rewrite root-absolute URLs in HTML/XHTML attributes and CSS `url(/x)`
    /// to the incoming path prefix, like nginx `sub_filter`/`proxy_redirect`.
    /// For upstreams that emit `/css/...` instead of relative paths. Bodies
    /// are only buffered when they are HTML/XHTML or CSS.
    #[serde(default)]
    pub rewrite: bool,
    /// Keep the public origin in `Origin` and `Referer` instead of rewriting
    /// it to the upstream origin. Use for upstreams that validate those headers
    /// against `X-Forwarded-Host` (reverse-proxy aware, e.g. qBittorrent);
    /// rewriting them there fails the cross-origin check.
    #[serde(default)]
    pub preserve_origin: bool,
    /// Keep this group's cookies in their own namespace, so apps served on the
    /// same origin cannot shadow each other's sessions (e.g. two `SID`s).
    #[serde(default)]
    pub cookie_namespace: bool,
}

impl Config {
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("reading config {}", path.display()))?;
        Self::parse(&text).with_context(|| format!("parsing config {}", path.display()))
    }

    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = serde_yaml_ng::from_str(text).context("invalid YAML")?;
        config.validate()?;
        Ok(config)
    }

    pub fn validate(&self) -> Result<()> {
        validate_server_host(&self.server.host)?;
        if self.server.port == 0 {
            bail!("server.port must not be zero");
        }
        if !self.server.allow_insecure && (self.server.cert.is_none() || self.server.key.is_none())
        {
            bail!("server.cert and server.key are required unless server.allow_insecure is true");
        }
        if self
            .panel
            .status
            .status
            .iter()
            .any(|service| service.name().trim().is_empty())
        {
            bail!("panel.status.status entries must have a non-empty name");
        }

        let mut seen = HashSet::new();
        for (name, group) in &self.groups {
            validate_upstream_authority(name, &group.host)?;
            if group.paths.is_empty() {
                bail!("group {name:?}: paths must not be empty");
            }
            for (from, to) in &group.paths {
                validate_pattern(name, from, "path")?;
                validate_pattern(name, to, "upstream path")?;
                if from.matches('*').count() != to.matches('*').count() {
                    bail!(
                        "group {name:?}: path {from:?} and upstream {to:?} must both contain a wildcard or neither"
                    );
                }
                if !seen.insert(from.clone()) {
                    bail!("duplicate path {from:?} across groups");
                }
            }
        }
        Ok(())
    }
}

fn validate_server_host(host: &str) -> Result<()> {
    if host.trim().is_empty() {
        bail!("server.host must not be empty");
    }
    if host.chars().any(char::is_whitespace) {
        bail!("server.host must not contain whitespace");
    }
    if host.contains("://") || host.contains('/') {
        bail!("server.host must be a hostname or IP address, not a URL");
    }
    let (address, scope) = host
        .split_once('%')
        .map_or((host, None), |(ip, zone)| (ip, Some(zone)));
    if address.parse::<Ipv6Addr>().is_ok()
        && scope.is_none_or(|zone| {
            !zone.is_empty() && !zone.contains('%') && !zone.chars().any(char::is_control)
        })
    {
        return Ok(());
    }
    if host.contains([':', '[', ']']) {
        bail!(
            "server.host {host:?} must be a hostname or bare IP address (e.g. \"::1\"); set server.port separately"
        );
    }
    if !host
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
    {
        bail!("server.host {host:?} must be a hostname or IP address");
    }
    Ok(())
}

fn validate_upstream_authority(group: &str, host: &str) -> Result<()> {
    if host.trim().is_empty() {
        bail!("group {group:?}: host must not be empty");
    }
    if host.contains("://") {
        bail!("group {group:?}: host must not include a scheme");
    }
    if host.contains('/') || host.contains('@') || host.chars().any(char::is_whitespace) {
        bail!("group {group:?}: invalid host {host:?}");
    }
    let authority = Authority::from_str(host)
        .with_context(|| format!("group {group:?}: invalid host {host:?}"))?;
    let hostname = authority.host();
    if hostname.is_empty() || hostname == "[]" {
        bail!("group {group:?}: host {host:?} must include a hostname or IP address");
    }
    if hostname.contains(['[', ']'])
        && !hostname
            .strip_prefix('[')
            .and_then(|ip| ip.strip_suffix(']'))
            .is_some_and(|ip| ip.parse::<Ipv6Addr>().is_ok())
    {
        bail!("group {group:?}: host {host:?} must use a valid bracketed IPv6 address");
    }
    // Authority::port_u16() alone cannot distinguish an omitted port from an
    // invalid explicit port. Split after the hostname, not at an IPv6 colon.
    let suffix = &host[hostname.len()..];
    if !suffix.is_empty() {
        let port = suffix
            .strip_prefix(':')
            .filter(|port| port.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|port| port.parse::<u16>().ok())
            .with_context(|| {
                format!("group {group:?}: host {host:?} must use a port in 1..=65535 after ':'")
            })?;
        if port == 0 {
            bail!("group {group:?}: host {host:?} must not use port 0");
        }
    }
    Ok(())
}

fn validate_pattern(group: &str, pattern: &str, what: &str) -> Result<()> {
    if !pattern.starts_with('/') {
        bail!("group {group:?}: {what} {pattern:?} must start with '/'");
    }
    if !pattern.is_ascii() {
        bail!(
            "group {group:?}: {what} {pattern:?} must be ASCII (percent-encode other characters)"
        );
    }
    if pattern.chars().any(|c| c.is_control() || c.is_whitespace()) {
        bail!("group {group:?}: {what} {pattern:?} contains whitespace or a control character");
    }
    if pattern.contains('?') || pattern.contains('#') {
        bail!("group {group:?}: {what} {pattern:?} must not contain a query or fragment");
    }
    match pattern.matches('*').count() {
        0 => {}
        1 if pattern.ends_with("/*") => {}
        _ => {
            bail!("group {group:?}: {what} {pattern:?} may only contain a single trailing wildcard")
        }
    }
    PathAndQuery::from_str(pattern)
        .with_context(|| format!("group {group:?}: {what} {pattern:?} is not a valid HTTP path"))?;
    Ok(())
}

fn default_host() -> String {
    "127.0.0.1".into()
}

fn default_port() -> u16 {
    80
}

fn default_refresh() -> u64 {
    10
}

fn default_true() -> bool {
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
server:
  log: /tmp/rpanel.log
  host: 127.0.0.1
  port: 8080
  allow_insecure: false
  cert: /tmp/cert.pem
  key: /tmp/key.pem
panel:
  enable: true
  links:
    Tary: /tary
    Name: /name
  status:
    storage: false
    ram: true
    uptime: true
    network: false
    status:
      - tary
      - name: my-unit
        user: true
      - name: my-system-unit
groups:
  Name:
    host: 127.0.0.1:8080
    paths:
      "/": /name
      "/api/*": /nameapi/v1/*
  Tary:
    host: cow.local:3001
    paths:
      "/*": /tary/*
"#;

    #[test]
    fn parses_sample_config() {
        let config = Config::parse(SAMPLE).unwrap();
        assert_eq!(config.server.port, 8080);
        assert!(!config.server.allow_insecure);
        assert_eq!(
            config.server.log.as_deref(),
            Some(Path::new("/tmp/rpanel.log"))
        );
        assert_eq!(
            config.server.cert.as_deref(),
            Some(Path::new("/tmp/cert.pem"))
        );
        assert_eq!(config.panel.links["Tary"], "/tary");
        assert!(!config.panel.status.storage);
        assert_eq!(
            config.panel.status.status,
            vec![
                Service::System("tary".into()),
                Service::Detailed {
                    name: "my-unit".into(),
                    user: true
                },
                Service::Detailed {
                    name: "my-system-unit".into(),
                    user: false
                }
            ]
        );
        assert_eq!(config.groups["Name"].paths["/api/*"], "/nameapi/v1/*");
    }

    #[test]
    fn applies_defaults() {
        let config = Config::parse("server: { allow_insecure: true }\ngroups: {}\n").unwrap();
        assert_eq!(config.server.host, "127.0.0.1");
        assert_eq!(config.server.port, 80);
        assert!(config.panel.enable);
        assert_eq!(config.panel.refresh_seconds, 10);
        assert!(config.panel.status.ram);
    }

    #[test]
    fn rejects_missing_tls_material() {
        let err = Config::parse("groups: {}\n").unwrap_err().to_string();
        assert!(err.contains("server.cert"), "{err}");
    }

    #[test]
    fn rejects_bad_patterns() {
        for (pattern, message) in [
            ("api", "must start with '/'"),
            ("/api*", "trailing wildcard"),
            ("/a/*/b", "trailing wildcard"),
            ("/a/**", "trailing wildcard"),
            ("/a?b", "query or fragment"),
            ("/a#b", "query or fragment"),
            ("/a<b", "not a valid HTTP path"),
        ] {
            for (from, to) in [(pattern, "/x"), ("/x", pattern)] {
                let yaml = format!(
                    "server: {{ allow_insecure: true }}\ngroups:\n  g:\n    host: localhost:1\n    paths:\n      \"{from}\": \"{to}\"\n"
                );
                let err = Config::parse(&yaml).unwrap_err().to_string();
                assert!(err.contains(message), "{pattern}: {err}");
            }
        }
    }

    #[test]
    fn preserves_raw_patterns() {
        let yaml = r#"
server: { allow_insecure: true }
groups:
  g:
    host: localhost
    paths: { "/a//%2F/*": "/b/%2A/*" }
"#;
        let config = Config::parse(yaml).unwrap();
        assert_eq!(config.groups["g"].paths["/a//%2F/*"], "/b/%2A/*");
    }

    #[test]
    fn rejects_wildcard_mismatch() {
        let yaml = r#"
server: { allow_insecure: true }
groups:
  g:
    host: localhost:1
    paths:
      "/api/*": /x
"#;
        let err = Config::parse(yaml).unwrap_err().to_string();
        assert!(err.contains("wildcard"), "{err}");
    }

    #[test]
    fn rejects_duplicate_paths() {
        let yaml = r#"
server: { allow_insecure: true }
groups:
  a:
    host: localhost:1
    paths: { "/x": /a }
  b:
    host: localhost:2
    paths: { "/x": /b }
"#;
        let err = Config::parse(yaml).unwrap_err().to_string();
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn rejects_empty_service_names() {
        let yaml = r#"
server: { allow_insecure: true }
panel:
  status:
    status:
      - "  "
groups: {}
"#;
        let err = Config::parse(yaml).unwrap_err().to_string();
        assert!(err.contains("non-empty"), "{err}");
    }

    #[test]
    fn rejects_unknown_service_fields() {
        for service in [
            "{ name: my-unit, users: true }",
            "{ name: my-unit, user: true, extra: false }",
        ] {
            let yaml = format!(
                "server: {{ allow_insecure: true }}\npanel:\n  status:\n    status:\n      - {service}\n"
            );
            let err = format!("{:#}", Config::parse(&yaml).unwrap_err());
            assert!(
                err.contains("mapping with only `name` and optional `user` fields"),
                "{service}: {err}"
            );
        }
    }

    fn parse_with_upstream_host(host: &str) -> Result<Config> {
        Config::parse(&format!(
            "server: {{ allow_insecure: true }}\ngroups:\n  g:\n    host: \"{host}\"\n    paths: {{ \"/x\": /x }}\n"
        ))
    }

    #[test]
    fn accepts_upstream_hosts_with_and_without_ports() {
        for host in [
            "localhost",
            "cow.local:65535",
            "127.0.0.1:80",
            "[::1]",
            "[2001:db8::1]:8080",
        ] {
            let config = parse_with_upstream_host(host).unwrap();
            assert_eq!(config.groups["g"].host, host);
        }
    }

    #[test]
    fn rejects_invalid_upstream_authorities() {
        for (host, message) in [
            (":80", "must include a hostname or IP address"),
            ("[]:80", "must include a hostname or IP address"),
            ("localhost:", "port in 1..=65535"),
            ("localhost:http", "port in 1..=65535"),
            ("localhost:+80", "port in 1..=65535"),
            ("localhost:65536", "port in 1..=65535"),
            ("localhost:0", "must not use port 0"),
            ("::1", "invalid host"),
            ("[not-ipv6]", "valid bracketed IPv6 address"),
            ("[::1]8080", "port in 1..=65535"),
            ("[::1]:", "port in 1..=65535"),
            ("[::1]:80x", "port in 1..=65535"),
            ("[::1]:65536", "port in 1..=65535"),
            ("[::1]:0", "must not use port 0"),
        ] {
            let err = parse_with_upstream_host(host).unwrap_err().to_string();
            assert!(
                err.contains("group \"g\"") && err.contains(message),
                "{host}: {err}"
            );
        }
    }

    #[test]
    fn accepts_hostnames_and_bare_ips_as_server_host() {
        for host in [
            "localhost",
            "127.0.0.1",
            "::1",
            "2001:db8::1",
            "fe80::1%eth0",
        ] {
            let yaml = format!("server: {{ allow_insecure: true, host: \"{host}\" }}\n");
            let config = Config::parse(&yaml).unwrap();
            assert_eq!(config.server.host, host);
        }
    }

    #[test]
    fn rejects_ports_and_brackets_in_server_host() {
        for host in ["localhost:8080", "127.0.0.1:8080", "[::1]", "[::1]:8080"] {
            let yaml = format!("server: {{ allow_insecure: true, host: \"{host}\" }}\n");
            let err = Config::parse(&yaml).unwrap_err().to_string();
            assert!(
                err.contains("server.host") && err.contains("set server.port separately"),
                "{host}: {err}"
            );
        }
    }

    #[test]
    fn rejects_url_as_server_host() {
        let yaml = r#"
server: { allow_insecure: true, host: "http://127.0.0.1" }
groups: {}
"#;
        let err = Config::parse(yaml).unwrap_err().to_string();
        assert!(err.contains("not a URL"), "{err}");
    }

    #[test]
    fn rejects_whitespace_in_host() {
        let yaml = r#"
server: { allow_insecure: true, host: " 127.0.0.1 " }
groups: {}
"#;
        let err = Config::parse(yaml).unwrap_err().to_string();
        assert!(err.contains("whitespace"), "{err}");
    }

    #[test]
    fn rejects_scheme_in_host() {
        let yaml = r#"
server: { allow_insecure: true }
groups:
  a:
    host: "http://localhost:1"
    paths: { "/x": /a }
"#;
        assert!(Config::parse(yaml).is_err());
    }
}
