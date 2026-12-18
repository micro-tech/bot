//! Voice integration (tasks 267, 268): voice-box TTS/STT HTTP client,
//! `[voice]` config, and the /api/voice/* proxy surface.
//!
//! Architecture (decided with John 2026-10-18): the browser is the
//! microphone and speaker, the voice box is a headless inference server,
//! and Helix is the calling harness. The browser never talks to the voice
//! box directly (avoids CORS wrestling; auth stays in Helix).

pub mod client;
pub mod config;

pub use client::{speak_with_profile, transcribe};
pub use config::{AgentVoice, VoiceConfig, normalize_agent_key};

/// Read the live `[voice]` config. Missing file/section → defaults.
/// Same runtime dir the support watcher uses (set once at startup).
pub(crate) fn live_config() -> VoiceConfig {
    let path = crate::support_watch::runtime_dir().join("config.toml");
    std::fs::read_to_string(&path)
        .map(|s| VoiceConfig::load_from_toml(&s))
        .unwrap_or_default()
}

/// Parse the Sapper persona frontmatter voice line (task 430):
/// `voice: {tts_voice: M2, rate: 0.98, pitch_semitones: -1, style: "..."}`
/// Also accepts block form (`voice:` then indented tts_voice/rate/...).
/// Hand-rolled like the persona parser; garbage yields None, never error.
pub fn parse_persona_voice(text: &str) -> Option<AgentVoice> {
    let mut lines = text.lines();
    if lines.next().map(str::trim) != Some("---") {
        return None;
    }
    let mut v = AgentVoice::default();
    let mut in_voice_block = false;
    for line in lines {
        let t = line.trim();
        if t == "---" {
            break;
        }
        if let Some(rest) = t.strip_prefix("voice:") {
            let rest = rest.trim();
            if rest.starts_with('{') {
                for part in rest.trim_matches(|c| c == '{' || c == '}').split(',') {
                    if let Some((k, val)) = part.split_once(':') {
                        set_voice_field(&mut v, k.trim(), val.trim());
                    }
                }
            } else if !rest.is_empty() {
                v.voice = Some(rest.trim_matches('"').trim_matches('\'').to_string());
            } else {
                in_voice_block = true;
            }
            continue;
        }
        if in_voice_block {
            if line.starts_with(|c: char| !c.is_whitespace()) {
                in_voice_block = false;
            } else if let Some((k, val)) = t.split_once(':') {
                set_voice_field(&mut v, k.trim(), val.trim());
                continue;
            }
        }
    }
    let v = v.sanitized();
    if v.is_empty() { None } else { Some(v) }
}

fn set_voice_field(v: &mut AgentVoice, key: &str, val: &str) {
    let val = val.trim().trim_matches('"').trim_matches('\'').trim();
    match key {
        "tts_voice" | "voice" | "id" => v.voice = Some(val.to_string()),
        "rate" | "speed" => v.rate = val.parse().ok(),
        "pitch_semitones" | "pitch" => v.pitch_semitones = val.parse().ok(),
        "style" => v.style = Some(val.to_string()),
        _ => {}
    }
}

/// Persona-file voice for an agent label: match defined agents by
/// normalised role or display name, read that file's frontmatter.
pub fn persona_voice(agent: &str) -> Option<AgentVoice> {
    let key = normalize_agent_key(agent);
    if key.is_empty() {
        return None;
    }
    let dir = crate::persona::persona_dir();
    for a in crate::persona::list_defined_agents_in(&dir) {
        if normalize_agent_key(&a.role) == key || normalize_agent_key(&a.name) == key {
            let path = dir.join("agents").join(format!("{}.md", a.role));
            let text = std::fs::read_to_string(path).ok()?;
            return parse_persona_voice(&text);
        }
    }
    None
}

/// Resolve the effective TTS profile (task 430), highest first:
/// explicit request voice > persona file > [voice.agents] map > default.
pub fn resolve_voice(cfg: &VoiceConfig, agent: Option<&str>, explicit: Option<&str>) -> AgentVoice {
    let mut out = AgentVoice {
        voice: Some(cfg.default_voice.clone()),
        ..Default::default()
    };
    if let Some(agent) = agent {
        if let Some(v) = cfg.agent_voice(agent) {
            merge_voice(&mut out, v);
        }
        if let Some(v) = persona_voice(agent) {
            merge_voice(&mut out, v);
        }
    }
    if let Some(e) = explicit.filter(|e| !e.trim().is_empty()) {
        out.voice = Some(e.trim().to_string());
    }
    out.sanitized()
}

fn merge_voice(dst: &mut AgentVoice, src: AgentVoice) {
    if src.voice.is_some() {
        dst.voice = src.voice;
    }
    if src.rate.is_some() {
        dst.rate = src.rate;
    }
    if src.pitch_semitones.is_some() {
        dst.pitch_semitones = src.pitch_semitones;
    }
    if src.style.is_some() {
        dst.style = src.style;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses_sapper_inline_voice() {
        let v = parse_persona_voice("---\nname: \"Sentinel\"\nvoice: {tts_voice: M2, rate: 0.98, pitch_semitones: -1, style: \"short alert lines\"}\n---\n# Sentinel\n").unwrap();
        assert_eq!(v.voice.as_deref(), Some("M2"));
        assert_eq!(v.rate, Some(0.98));
        assert_eq!(v.pitch_semitones, Some(-1.0));
        assert!(v.style.as_deref().unwrap().contains("alert"));
    }
    #[test]
    fn garbage_persona_voice_is_none() {
        assert!(parse_persona_voice("no frontmatter").is_none());
        assert!(parse_persona_voice("---\nname: x\n---\n").is_none());
    }
    #[test]
    fn resolve_falls_back_to_default_and_explicit_wins() {
        let cfg = VoiceConfig::load_from_toml("[voice.agents.radar]\nvoice=\"M4\"\nrate=1.05\n");
        assert_eq!(
            resolve_voice(&cfg, Some("unknown-agent-xyz"), None)
                .voice
                .as_deref(),
            Some("M1")
        );
        let r = resolve_voice(&cfg, Some("Radar"), None);
        assert_eq!(r.voice.as_deref(), Some("M4"));
        assert_eq!(r.rate, Some(1.05));
        assert_eq!(
            resolve_voice(&cfg, Some("Radar"), Some("F1"))
                .voice
                .as_deref(),
            Some("F1")
        );
    }
}
