//! `[voice]` config section (task 267.1).
//!
//! Knobs for the voice-box TTS/STT server (audio.cpp). Everything is
//! optional — the section can be omitted entirely and the defaults below
//! (verified against the live box on 2026-10-18) apply.

use serde::Deserialize;
use std::collections::HashMap;

/// Parsed `[voice]` section.
#[derive(Debug, Clone, Deserialize)]
pub struct VoiceConfig {
    /// Voice-box LAN host. Default 192.168.1.142 (the voice LXC).
    /// A value starting with "http" is used as-is (scheme included);
    /// otherwise "http://" is prepended.
    #[serde(default = "default_host")]
    pub host: String,

    /// Voice-box HTTP port. Default 8081.
    #[serde(default = "default_port")]
    pub port: u16,

    /// TTS model id for /v1/audio/speech. Default "supertonic-tts".
    #[serde(default = "default_tts_model")]
    pub tts_model: String,

    /// Default TTS voice preset. Default "M1".
    #[serde(default = "default_voice")]
    pub default_voice: String,

    /// HTTP timeout for voice-box calls, milliseconds. Default 30000.
    /// CPU synthesis runs ~2.4s per short sentence; 30s leaves headroom
    /// for longer texts without hanging the chat.
    #[serde(default = "default_timeout_ms")]
    pub timeout_ms: u64,

    /// STT model id for /v1/audio/transcriptions. Default "" (empty) which
    /// omits the model field and lets the server pick its default ASR
    /// model. Set once John names the whisper GGUF in server.json (268.1).
    #[serde(default)]
    pub stt_model: String,

    /// Push-to-talk hotkey for the web UI mic (KeyboardEvent.code, e.g.
    /// "ControlRight"). Default "ControlRight". Empty string disables the
    /// hotkey entirely. Page focus is required (browser limitation).
    #[serde(default = "default_ptt_hotkey")]
    pub ptt_hotkey: String,

    /// Read agent replies aloud automatically via TTS. Default false.
    /// The web UI toggle overrides this per-session (localStorage).
    #[serde(default)]
    pub autoplay: bool,

    /// Per-agent voice overrides (task 430):
    /// `[voice.agents.sentinel] voice = "M2" rate = 0.98 ...`.
    /// Persona-file voice wins over this map; this wins over default.
    #[serde(default)]
    pub agents: HashMap<String, AgentVoice>,
}

/// One agent's TTS profile: preset id plus rate/pitch/style hints.
/// `rate` maps to the OpenAI speech `speed` field; pitch/style ride
/// along as extra fields for voice servers that honour them.
#[derive(Debug, Clone, Default, Deserialize, PartialEq)]
pub struct AgentVoice {
    #[serde(default, alias = "tts_voice")]
    pub voice: Option<String>,
    #[serde(default)]
    pub rate: Option<f64>,
    #[serde(default)]
    pub pitch_semitones: Option<f64>,
    #[serde(default)]
    pub style: Option<String>,
}

impl AgentVoice {
    /// Clamp to sane ranges; drop empty strings. Never errors.
    pub fn sanitized(mut self) -> Self {
        self.voice = self.voice.filter(|v| !v.trim().is_empty());
        self.style = self.style.filter(|v| !v.trim().is_empty());
        self.rate = self
            .rate
            .filter(|r| r.is_finite())
            .map(|r| r.clamp(0.5, 2.0));
        self.pitch_semitones = self
            .pitch_semitones
            .filter(|r| r.is_finite())
            .map(|r| r.clamp(-12.0, 12.0));
        self
    }
    pub fn is_empty(&self) -> bool {
        self.voice.is_none()
            && self.rate.is_none()
            && self.pitch_semitones.is_none()
            && self.style.is_none()
    }
}

/// Normalise an agent/sender label for voice lookup:
/// "Colonel Rook" / "colonel_rook" -> "colonel-rook".
pub fn normalize_agent_key(agent: &str) -> String {
    agent
        .trim()
        .to_lowercase()
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>()
        .split('-')
        .filter(|s| !s.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

fn default_host() -> String {
    "192.168.1.142".to_string()
}
fn default_port() -> u16 {
    8081
}
fn default_tts_model() -> String {
    "supertonic-tts".to_string()
}
fn default_voice() -> String {
    "M1".to_string()
}
fn default_timeout_ms() -> u64 {
    30_000
}
fn default_ptt_hotkey() -> String {
    "ControlRight".to_string()
}

impl Default for VoiceConfig {
    fn default() -> Self {
        Self {
            host: default_host(),
            port: default_port(),
            tts_model: default_tts_model(),
            default_voice: default_voice(),
            timeout_ms: default_timeout_ms(),
            stt_model: String::new(),
            ptt_hotkey: default_ptt_hotkey(),
            autoplay: false,
            agents: HashMap::new(),
        }
    }
}

impl VoiceConfig {
    /// Load the top-level `[voice]` section from a full TOML string.
    /// Missing section (or unparseable input) yields the defaults.
    /// Fallbacks are logged (task 265) via `config::load_section`.
    pub fn load_from_toml(toml_str: &str) -> Self {
        crate::config::load_section(toml_str, "[voice]", |v| v.get("voice").cloned())
    }

    /// Config-map voice for an agent label, if any (task 430).
    pub fn agent_voice(&self, agent: &str) -> Option<AgentVoice> {
        let key = normalize_agent_key(agent);
        self.agents
            .iter()
            .find(|(k, _)| normalize_agent_key(k) == key)
            .map(|(_, v)| v.clone().sanitized())
            .filter(|v| !v.is_empty())
    }

    /// Base URL for the voice box, e.g. "http://192.168.1.142:8081".
    pub fn base_url(&self) -> String {
        let host = self.host.trim().trim_end_matches('/');
        if host.starts_with("http://") || host.starts_with("https://") {
            format!("{host}:{}", self.port)
        } else {
            format!("http://{host}:{}", self.port)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_section_yields_defaults() {
        let cfg = VoiceConfig::load_from_toml("[helix]\nname = \"x\"\n");
        assert_eq!(cfg.host, "192.168.1.142");
        assert_eq!(cfg.port, 8081);
        assert_eq!(cfg.tts_model, "supertonic-tts");
        assert_eq!(cfg.default_voice, "M1");
        assert_eq!(cfg.timeout_ms, 30_000);
        assert!(cfg.stt_model.is_empty());
        assert_eq!(cfg.ptt_hotkey, "ControlRight");
        assert!(!cfg.autoplay);
        assert_eq!(cfg.base_url(), "http://192.168.1.142:8081");
    }

    #[test]
    fn full_section_parses() {
        let cfg = VoiceConfig::load_from_toml(
            "[voice]\nhost = \"192.168.1.200\"\nport = 9090\ntts_model = \"other-tts\"\ndefault_voice = \"F1\"\ntimeout_ms = 60000\nstt_model = \"whisper-large\"\nptt_hotkey = \"KeyV\"\nautoplay = true\n",
        );
        assert_eq!(cfg.host, "192.168.1.200");
        assert_eq!(cfg.port, 9090);
        assert_eq!(cfg.tts_model, "other-tts");
        assert_eq!(cfg.default_voice, "F1");
        assert_eq!(cfg.timeout_ms, 60_000);
        assert_eq!(cfg.stt_model, "whisper-large");
        assert_eq!(cfg.ptt_hotkey, "KeyV");
        assert!(cfg.autoplay);
        assert_eq!(cfg.base_url(), "http://192.168.1.200:9090");
    }

    #[test]
    fn empty_ptt_hotkey_disables() {
        let cfg = VoiceConfig::load_from_toml("[voice]\nptt_hotkey = \"\"\n");
        assert_eq!(cfg.ptt_hotkey, "");
        // Everything else keeps defaults.
        assert!(!cfg.autoplay);
        assert_eq!(cfg.host, "192.168.1.142");
    }

    #[test]
    fn partial_section_keeps_defaults() {
        let cfg = VoiceConfig::load_from_toml("[voice]\ndefault_voice = \"F2\"\n");
        assert_eq!(cfg.default_voice, "F2");
        assert_eq!(cfg.host, "192.168.1.142");
        assert_eq!(cfg.port, 8081);
    }

    #[test]
    fn garbage_input_yields_defaults() {
        let cfg = VoiceConfig::load_from_toml("not toml ][[[");
        assert_eq!(cfg.host, "192.168.1.142");
    }

    #[test]
    fn host_with_scheme_is_used_as_is() {
        let cfg = VoiceConfig {
            host: "https://voice.example.com".into(),
            port: 443,
            ..Default::default()
        };
        assert_eq!(cfg.base_url(), "https://voice.example.com:443");
    }

    #[test]
    fn per_agent_voice_map_parses_and_normalizes() {
        let cfg = VoiceConfig::load_from_toml(
            "[voice]\ndefault_voice = \"M1\"\n[voice.agents.sentinel]\nvoice = \"M2\"\nrate = 0.98\npitch_semitones = -1\nstyle = \"short alert lines\"\n[voice.agents.colonel-rook]\ntts_voice = \"M3\"\nrate = 9.0\n",
        );
        let s = cfg.agent_voice("Sentinel").unwrap();
        assert_eq!(s.voice.as_deref(), Some("M2"));
        assert_eq!(s.rate, Some(0.98));
        assert_eq!(s.pitch_semitones, Some(-1.0));
        let r = cfg.agent_voice("Colonel Rook").unwrap();
        assert_eq!(r.voice.as_deref(), Some("M3"));
        assert_eq!(r.rate, Some(2.0)); // clamped
        assert!(cfg.agent_voice("nobody").is_none());
    }
}
