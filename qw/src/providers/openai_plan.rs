//! OpenAI ChatGPT subscription (Codex) OAuth provider.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use super::{ModelEndpoint, Provider};
use crate::images::inferred_input_modalities;

// Codex's standard window when a plan catalog omits the per-model size.
pub(super) const DEFAULT_CONTEXT_WINDOW: u64 = 272_000;
const BASE: &str = "https://chatgpt.com/backend-api";
const CODEX_CLIENT_VERSION: &str = "0.177.3";
const CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const AUTHORIZE: &str = "https://auth.openai.com/oauth/authorize";
const TOKEN: &str = "https://auth.openai.com/oauth/token";
const REDIRECT: &str = "http://localhost:1455/auth/callback";

#[derive(Debug)]
pub struct OpenAIPlan;

impl Provider for OpenAIPlan {
    fn id(&self) -> &'static str {
        "openai-plan"
    }
    fn name(&self) -> &'static str {
        "OpenAI Plan"
    }
    fn auth_env(&self) -> &'static [&'static str] {
        &[]
    }
    fn models_endpoint(&self, _data_dir: &Path) -> String {
        format!("{BASE}/codex/models?client_version={CODEX_CLIENT_VERSION}")
    }
    fn parse_models(&self, body: &str, _endpoint: &str) -> Result<Vec<ModelEndpoint>> {
        let listing: Listing = serde_json::from_str(body).context("invalid Codex model listing")?;
        let mut seen = BTreeSet::new();
        Ok(listing
            .models
            .into_iter()
            .filter_map(|entry| {
                if entry.slug.trim().is_empty() || !seen.insert(entry.slug.clone()) {
                    return None;
                }
                let thinking_levels = entry.thinking_levels();
                let default_thinking_level = entry.default_thinking_level();
                Some(ModelEndpoint {
                    id: entry.slug.clone(),
                    name: entry
                        .display_name
                        .or(entry.name)
                        .unwrap_or_else(|| entry.slug.clone()),
                    apis: BTreeMap::from([("responses".into(), format!("{BASE}/codex"))]),
                    context_window: Some(
                        entry
                            .context_window
                            .filter(|limit| *limit > 0)
                            .or_else(|| entry.max_context_window.filter(|limit| *limit > 0))
                            .unwrap_or(DEFAULT_CONTEXT_WINDOW),
                    ),
                    max_context_window: entry.max_context_window.filter(|limit| *limit > 0),
                    max_tokens: entry.max_output_tokens,
                    input_cost: 0.0,
                    output_cost: 0.0,
                    cache_read_cost: 0.0,
                    cache_write_cost: 0.0,
                    thinking_levels,
                    default_thinking_level,
                    input: inferred_input_modalities("openai-plan", &entry.slug),
                })
            })
            .collect())
    }
    fn request_headers(&self, data_dir: &Path, _session_id: &str) -> Vec<(&'static str, String)> {
        vec![
            (
                "chatgpt-account-id",
                super::openai_plan_account(data_dir).unwrap_or_default(),
            ),
            ("originator", "pi".into()),
            ("OpenAI-Beta", "responses=experimental".into()),
            ("session-id", _session_id.to_owned()),
            ("x-client-request-id", _session_id.to_owned()),
        ]
    }
}

#[derive(Deserialize)]
struct Listing {
    #[serde(default)]
    models: Vec<Entry>,
}
#[derive(Deserialize)]
struct Entry {
    slug: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    display_name: Option<String>,
    #[serde(default)]
    context_window: Option<u64>,
    #[serde(default)]
    max_context_window: Option<u64>,
    #[serde(default)]
    max_output_tokens: Option<u64>,
    #[serde(default)]
    default_reasoning_level: Option<String>,
    #[serde(default)]
    supported_reasoning_levels: Vec<ReasoningLevel>,
}

#[derive(Deserialize)]
struct ReasoningLevel {
    effort: String,
}

impl Entry {
    fn thinking_levels(&self) -> Vec<String> {
        let mut levels = Vec::new();
        for raw in &self.supported_reasoning_levels {
            let level = raw.effort.to_ascii_lowercase();
            let level = match level.as_str() {
                "none" | "off" => "off",
                "minimal" | "low" | "medium" | "high" | "xhigh" | "max" => &level,
                _ => continue,
            };
            if !levels.iter().any(|known| known == level) {
                levels.push(level.to_owned());
            }
        }
        if levels.is_empty() {
            vec!["off".into(), "low".into(), "medium".into(), "high".into()]
        } else if levels.contains(&"off".to_owned()) {
            levels
        } else {
            std::iter::once("off".to_owned()).chain(levels).collect()
        }
    }

    fn default_thinking_level(&self) -> String {
        let levels = self.thinking_levels();
        self.default_reasoning_level
            .as_deref()
            .map(|level| match level.to_ascii_lowercase().as_str() {
                "none" | "off" => "off".to_owned(),
                level => level.to_owned(),
            })
            .filter(|level| levels.contains(level))
            .or_else(|| levels.iter().find(|level| *level == "medium").cloned())
            .unwrap_or_else(|| levels[0].clone())
    }
}

pub(super) fn begin() -> Result<(String, String, String)> {
    use sha2::{Digest, Sha256};
    let verifier = random_hex(32)?;
    let state = random_hex(16)?;
    let challenge = base64_url(&Sha256::digest(verifier.as_bytes()));
    let url = format!(
        "{AUTHORIZE}?client_id={CLIENT_ID}&redirect_uri={}&response_type=code&scope=openid%20profile%20email%20offline_access&state={state}&code_challenge={challenge}&code_challenge_method=S256&id_token_add_organizations=true&codex_cli_simplified_flow=true&originator=pi",
        url_encode(REDIRECT)
    );
    let mut command = if cfg!(target_os = "macos") {
        std::process::Command::new("open")
    } else if cfg!(target_os = "windows") {
        std::process::Command::new("rundll32")
    } else {
        std::process::Command::new("xdg-open")
    };
    if cfg!(target_os = "windows") {
        command.args(["url.dll,FileProtocolHandler", &url]);
    } else {
        command.arg(&url);
    }
    let _ = command.spawn();
    Ok((url, verifier, state))
}

pub(super) fn exchange(
    code_or_url: &str,
    verifier: &str,
    expected_state: &str,
) -> Result<(String, String, u64, String)> {
    let (code, state) = callback_values(code_or_url)?;
    anyhow::ensure!(state == expected_state, "OAuth state did not match");
    let response = ureq::post(TOKEN)
        .timeout(std::time::Duration::from_secs(30))
        .send_form(&[
            ("grant_type", "authorization_code"),
            ("client_id", CLIENT_ID),
            ("code", &code),
            ("redirect_uri", REDIRECT),
            ("code_verifier", verifier),
        ])
        .map_err(super::http_error)?;
    let tokens: Tokens = response
        .into_json()
        .context("invalid OAuth token response")?;
    let account = account_id(&tokens.access_token)?;
    Ok((
        tokens.access_token,
        tokens.refresh_token,
        super::now().saturating_add(tokens.expires_in),
        account,
    ))
}

pub(super) fn refresh(refresh_token: &str) -> Result<(String, String, u64, String)> {
    let response = ureq::post(TOKEN)
        .timeout(std::time::Duration::from_secs(30))
        .send_form(&[
            ("grant_type", "refresh_token"),
            ("client_id", CLIENT_ID),
            ("refresh_token", refresh_token),
        ])
        .map_err(super::http_error)?;
    let tokens: Tokens = response
        .into_json()
        .context("invalid OAuth refresh response")?;
    let account = account_id(&tokens.access_token)?;
    Ok((
        tokens.access_token,
        tokens.refresh_token,
        super::now().saturating_add(tokens.expires_in),
        account,
    ))
}

#[derive(Deserialize)]
struct Tokens {
    access_token: String,
    refresh_token: String,
    expires_in: u64,
}
fn account_id(jwt: &str) -> Result<String> {
    use base64::Engine;
    let payload = jwt.split('.').nth(1).context("invalid ID token")?;
    let value: serde_json::Value = serde_json::from_slice(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode(payload)
            .context("invalid ID token encoding")?,
    )?;
    value["https://api.openai.com/auth"]["chatgpt_account_id"]
        .as_str()
        .or_else(|| value["https://api.openai.com/auth.chatgpt_account_id"].as_str())
        .map(str::to_owned)
        .context("ID token has no ChatGPT account ID")
}
fn callback_values(input: &str) -> Result<(String, String)> {
    let input = input.trim();
    let query = input
        .split_once('?')
        .map_or(input, |(_, query)| query)
        .split_once('#')
        .map_or(
            input.split_once('?').map_or(input, |(_, query)| query),
            |(query, _)| query,
        );
    let mut code = None;
    let mut state = None;
    for pair in query.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        let key = percent_decode(k)?;
        let value = percent_decode(v)?;
        match key.as_str() {
            "code" => code = Some(value),
            "state" => state = Some(value),
            _ => {}
        }
    }
    Ok((
        code.context("callback is missing code")?,
        state.context("callback is missing state")?,
    ))
}
fn percent_decode(value: &str) -> Result<String> {
    let bytes = value.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' {
            anyhow::ensure!(index + 2 < bytes.len(), "invalid percent-encoded callback");
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3])?;
            decoded.push(u8::from_str_radix(hex, 16).context("invalid callback encoding")?);
            index += 3;
        } else {
            decoded.push(if bytes[index] == b'+' {
                b' '
            } else {
                bytes[index]
            });
            index += 1;
        }
    }
    String::from_utf8(decoded).context("callback is not UTF-8")
}

fn random_hex(bytes: usize) -> Result<String> {
    let mut data = vec![0; bytes];
    getrandom::getrandom(&mut data)
        .map_err(|error| anyhow::anyhow!("could not generate secure OAuth randomness: {error}"))?;
    Ok(data.iter().map(|b| format!("{b:02x}")).collect())
}
fn base64_url(bytes: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}
fn url_encode(value: &str) -> String {
    value.replace(':', "%3A").replace('/', "%2F")
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn catalog_selects_codex_responses_models() {
        let models = OpenAIPlan
            .parse_models(
                r#"{"models":[{"slug":"gpt-5-codex","display_name":"GPT-5 Codex","default_reasoning_level":"high","supported_reasoning_levels":[{"effort":"low"},{"effort":"high"}]}]}"#,
                "",
            )
            .unwrap();
        assert_eq!(models[0].id, "gpt-5-codex");
        assert_eq!(models[0].context_window, Some(272_000));
        assert_eq!(models[0].name, "GPT-5 Codex");
        assert_eq!(models[0].thinking_levels, ["off", "low", "high"]);
        assert_eq!(models[0].default_thinking_level, "high");
        assert_eq!(models[0].apis["responses"], format!("{BASE}/codex"));
        assert!(
            OpenAIPlan
                .models_endpoint(Path::new("."))
                .contains("client_version=")
        );
    }
    #[test]
    fn plan_catalog_prefers_the_active_window_over_the_maximum() {
        let models = OpenAIPlan
            .parse_models(
                r#"{"models":[
            {"slug":"gpt-active","context_window":500000,"max_context_window":1000000},
            {"slug":"gpt-max","context_window":0,"max_context_window":400000}
        ]}"#,
                "",
            )
            .unwrap();
        assert_eq!(models[0].context_window, Some(500_000));
        assert_eq!(models[0].max_context_window, Some(1_000_000));
        assert_eq!(models[1].context_window, Some(400_000));
        assert_eq!(models[1].max_context_window, Some(400_000));
    }

    #[test]
    fn extracts_account_id_from_access_token_claim() {
        use base64::Engine;
        let claims = serde_json::json!({
            "https://api.openai.com/auth": { "chatgpt_account_id": "account-123" }
        });
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).unwrap());
        let jwt = format!("header.{payload}.signature");
        assert_eq!(account_id(&jwt).unwrap(), "account-123");
    }

    #[test]
    fn parses_manual_callback() {
        assert_eq!(
            callback_values("http://localhost:1455/auth/callback?code=abc&state=xyz").unwrap(),
            ("abc".into(), "xyz".into())
        );
    }
}
