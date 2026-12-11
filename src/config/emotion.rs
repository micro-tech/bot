use serde::Deserialize;

/// Task 446: emotion-bubble integration (grill Q1-Q22, Dec 11).
/// Helix pre-process hook calls emotion_observe on the emotion-bubble-mcp
/// server named here and injects the tone hint into the prompt. The
/// analyzer itself lives in that server (Ollama on .149); Helix only
/// needs the MCP wiring plus this switch.
///
/// ```toml
/// [emotion]
/// enabled = true
/// server = "emotion"
/// guardrail = "middle"
/// timeout_ms = 15000
/// debug = true
/// ```
#[derive(Debug, Clone, Deserialize)]
pub struct EmotionConfig {
    #[serde(default)]
    pub enabled: bool,
    /// [[mcp.servers]] name of the emotion-bubble-mcp server.
    #[serde(default = "default_server")]
    pub server: String,
    /// off = observe only, no injection; middle = tone hint;
    /// on = tone hint plus behavior nudge. Mirrors the server config;
    /// Helix enforces it again at injection time.
    #[serde(default = "default_guardrail")]
    pub guardrail: String,
    /// Hard cap on the observe call. Chat proceeds without mood past it.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,
    /// Log bubble state each turn and allow the /emotion debug command.
    #[serde(default)]
    pub debug: bool,
}

fn default_server() -> String {
    "emotion".into()
}
fn default_guardrail() -> String {
    "middle".into()
}
fn default_timeout_ms() -> u64 {
    15_000
}

impl Default for EmotionConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            server: default_server(),
            guardrail: default_guardrail(),
            timeout_ms: default_timeout_ms(),
            debug: false,
        }
    }
}

impl EmotionConfig {
    pub fn load_from_toml(toml_str: &str) -> Self {
        super::load_section(toml_str, "[emotion]", |v| v.get("emotion").cloned())
    }
    pub fn guardrail_level(&self) -> &str {
        match self.guardrail.trim().to_ascii_lowercase().as_str() {
            "off" => "off",
            "on" => "on",
            _ => "middle",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_disabled_middle() {
        let c = EmotionConfig::load_from_toml("");
        assert!(!c.enabled);
        assert_eq!(c.server, "emotion");
        assert_eq!(c.guardrail_level(), "middle");
    }

    #[test]
    fn parses_section() {
        let c = EmotionConfig::load_from_toml(
            "[emotion]\nenabled = true\nserver = \"emo\"\nguardrail = \"ON\"\ntimeout_ms = 500\ndebug = true\n",
        );
        assert!(c.enabled && c.debug);
        assert_eq!(c.server, "emo");
        assert_eq!(c.guardrail_level(), "on");
        assert_eq!(c.timeout_ms, 500);
    }
}
