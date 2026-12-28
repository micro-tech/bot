//! `[home_assistant]` config (task 487): local Home Assistant / Nest.
//!
//! ```toml
//! [home_assistant]
//! enabled = true
//! url = "http://192.168.1.154:8123"
//! token_env = "HOME_ASSISTANT_TOKEN"  # long-lived token, R630 env only
//! # token_file = "/home/cobble/.config/helix/home-assistant-token" # 0600 alternative
//! entity_id = ""  # empty = discover climate.* (single Nest auto-picked)
//! ```
//! The token itself never lives in config.toml or chat.

use serde::Deserialize;
use std::net::IpAddr;

#[derive(Debug, Clone, Deserialize)]
pub struct HomeAssistantConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_url")]
    pub url: String,
    #[serde(default = "default_token_env")]
    pub token_env: String,
    #[serde(default)]
    pub token_file: String,
    #[serde(default)]
    pub entity_id: String,
    #[serde(default = "default_timeout_secs")]
    pub timeout_secs: u64,
}

fn default_url() -> String {
    "http://192.168.1.154:8123".to_string()
}
fn default_token_env() -> String {
    "HOME_ASSISTANT_TOKEN".to_string()
}
fn default_timeout_secs() -> u64 {
    10
}

impl Default for HomeAssistantConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            url: default_url(),
            token_env: default_token_env(),
            token_file: String::new(),
            entity_id: String::new(),
            timeout_secs: default_timeout_secs(),
        }
    }
}

impl HomeAssistantConfig {
    pub fn load_from_toml(toml_str: &str) -> Self {
        super::load_section(toml_str, "[home_assistant]", |v| {
            v.get("home_assistant").cloned()
        })
    }

    /// Local-only gate: private/loopback/link-local IP, localhost, or
    /// .local mDNS. Public hosts and credential-bearing URLs refused.
    pub fn validated_base_url(&self) -> Result<String, String> {
        let raw = self.url.trim().trim_end_matches('/');
        let (scheme, rest) = raw
            .split_once("://")
            .ok_or("home_assistant url must start http:// or https://")?;
        if scheme != "http" && scheme != "https" {
            return Err("home_assistant url scheme must be http or https".into());
        }
        if rest.contains('@') || rest.contains('?') || rest.contains('#') {
            return Err("home_assistant url must not carry credentials/query".into());
        }
        let authority = rest.split('/').next().unwrap_or("");
        let host = if let Some(stripped) = authority.strip_prefix('[') {
            stripped.split(']').next().unwrap_or("")
        } else {
            authority.split(':').next().unwrap_or("")
        };
        let local = host == "localhost"
            || host.ends_with(".local")
            || host
                .parse::<IpAddr>()
                .map(|ip| match ip {
                    IpAddr::V4(v4) => {
                        v4.is_loopback()
                            || v4.is_private()
                            || v4.is_link_local()
                            || v4.is_unspecified()
                    }
                    IpAddr::V6(v6) => {
                        v6.is_loopback()
                            || v6.is_unspecified()
                            || (v6.segments()[0] & 0xfe00) == 0xfc00
                            || (v6.segments()[0] & 0xffc0) == 0xfe80
                    }
                })
                .unwrap_or(false);
        if !local {
            return Err(format!(
                "home_assistant url host '{host}' is not local (private IP, localhost, or .local only)"
            ));
        }
        Ok(raw.to_string())
    }

    pub fn token(&self) -> Result<String, String> {
        if !self.token_file.trim().is_empty() {
            let token = std::fs::read_to_string(self.token_file.trim())
                .map_err(|e| format!("home_assistant token_file unreadable: {e}"))?;
            let token = token.trim().to_string();
            if token.is_empty() {
                return Err("home_assistant token_file is empty".into());
            }
            return Ok(token);
        }
        let name = if self.token_env.trim().is_empty() {
            "HOME_ASSISTANT_TOKEN"
        } else {
            self.token_env.trim()
        };
        std::env::var(name)
            .map(|t| t.trim().to_string())
            .ok()
            .filter(|t| !t.is_empty())
            .ok_or_else(|| {
                format!(
                    "Home Assistant token not set: put a long-lived token in env {name} on the R630 or set token_file (0600). Never paste it in chat."
                )
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_disabled_local_ha() {
        let cfg = HomeAssistantConfig::default();
        assert!(!cfg.enabled);
        assert_eq!(
            cfg.validated_base_url().unwrap(),
            "http://192.168.1.154:8123"
        );
    }

    #[test]
    fn public_host_refused() {
        let cfg = HomeAssistantConfig {
            url: "https://example.com:8123".into(),
            ..Default::default()
        };
        assert!(cfg.validated_base_url().is_err());
        let cfg = HomeAssistantConfig {
            url: "http://8.8.8.8:8123".into(),
            ..Default::default()
        };
        assert!(cfg.validated_base_url().is_err());
    }

    #[test]
    fn parses_section() {
        let cfg = HomeAssistantConfig::load_from_toml(
            "[home_assistant]\nenabled = true\nurl = \"http://homeassistant.local:8123\"\nentity_id = \"climate.nest\"\n",
        );
        assert!(cfg.enabled);
        assert_eq!(cfg.entity_id, "climate.nest");
        assert!(cfg.validated_base_url().is_ok());
    }
}
