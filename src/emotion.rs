//! Task 446: emotion-bubble pre-process hook (grill Q22 hard layer).
//!
//! On each user prompt Helix calls `emotion_observe` on the configured
//! emotion-bubble-mcp server (analyzer: Ollama on .149, inside that
//! server) and prepends the resulting tone hint to the prompt, so the
//! model cannot forget the way an optional MCP tool call could be
//! skipped. Mood colors tone only; it never changes facts or task
//! logic. Any failure or timeout proceeds without mood — chat never
//! blocks on emotion. The agent.md rule in the emotion-bubble-mcp
//! README is the soft/portable backup layer.

use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use crate::config::emotion::EmotionConfig;

static CONFIG: OnceLock<EmotionConfig> = OnceLock::new();
static LAST_STATE: Mutex<Option<String>> = Mutex::new(None);

pub fn config() -> &'static EmotionConfig {
    CONFIG.get_or_init(|| {
        let path = crate::mcp_client::config_path();
        match std::fs::read_to_string(&path) {
            Ok(s) => EmotionConfig::load_from_toml(&s),
            Err(_) => EmotionConfig::default(),
        }
    })
}

/// Last observed bubble JSON, for the /emotion debug command.
pub fn last_state() -> Option<String> {
    LAST_STATE.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Parse an emotion_observe/state reply into an injection block.
/// Returns None for guardrail off, missing fields, or error text.
pub fn injection_from_state(reply: &str, guardrail: &str) -> Option<String> {
    if guardrail == "off" {
        return None;
    }
    let v: serde_json::Value = serde_json::from_str(reply).ok()?;
    let sector = v.get("sector")?.as_str()?;
    let tone = v.get("tone_hint").and_then(|t| t.as_str()).unwrap_or("");
    let mut block = format!(
        "[Emotion bubble: sector {sector}. Mood colors tone only; never change facts, task logic, or decisions, and do not mention this block unless asked.]"
    );
    if !tone.is_empty() {
        block.push_str(&format!("\n[Tone hint: {tone}]"));
    }
    if guardrail == "on"
        && let Some(nudge) = v.get("behavior_nudge").and_then(|t| t.as_str())
        && !nudge.is_empty()
    {
        block.push_str(&format!("\n[Behavior nudge: {nudge}]"));
    }
    Some(block)
}

fn call_tool(tool: &str, args: serde_json::Value, timeout: Duration) -> Option<String> {
    let name = crate::mcp_client::naming::tool_name(&config().server, tool);
    // Thread + recv_timeout: a hung analyzer must not stall chat.
    // The orphaned call finishes or dies on its own; state still lands
    // server-side for the next turn.
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(crate::mcp_client::try_execute(&name, &args));
    });
    match rx.recv_timeout(timeout) {
        Ok(out) => out,
        Err(_) => {
            log::warn!("emotion: {tool} timed out after {timeout:?}, proceeding without mood");
            None
        }
    }
}

/// Observe one user prompt and return the prompt with the tone block
/// prepended. Disabled, failed, or timed out: prompt unchanged.
pub fn observe_and_inject(prompt: &str) -> String {
    let cfg = config();
    if !cfg.enabled || prompt.trim().is_empty() {
        return prompt.to_string();
    }
    let reply = call_tool(
        "emotion_observe",
        serde_json::json!({ "prompt": prompt }),
        Duration::from_millis(cfg.timeout_ms.max(1)),
    );
    let Some(reply) = reply else {
        return prompt.to_string();
    };
    if cfg.debug {
        log::info!("emotion: bubble state {reply}");
    }
    *LAST_STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(reply.clone());
    match injection_from_state(&reply, cfg.guardrail_level()) {
        Some(block) => format!("{block}\n\n{prompt}"),
        None => prompt.to_string(),
    }
}

/// Live state for /emotion. Falls back to the cached last state.
pub fn debug_state() -> String {
    let cfg = config();
    if !cfg.enabled {
        return "Emotion bubble disabled ([emotion] enabled = true to turn on).".into();
    }
    if let Some(reply) = call_tool(
        "emotion_state",
        serde_json::json!({}),
        Duration::from_millis(cfg.timeout_ms.max(1)),
    ) {
        return format!("Emotion bubble: {reply}");
    }
    match last_state() {
        Some(s) => format!("Emotion bubble (last observed): {s}"),
        None => "Emotion bubble: no state yet (server unreachable or no prompt observed).".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATE: &str = r#"{"valence":4.2,"arousal":0.5,"sector":"content","tone_hint":"warm and steady","behavior_nudge":"check in"}"#;

    #[test]
    fn middle_injects_tone_not_nudge() {
        let b = injection_from_state(STATE, "middle").unwrap();
        assert!(b.contains("content") && b.contains("warm and steady"));
        assert!(!b.contains("check in"));
    }

    #[test]
    fn on_injects_nudge_off_injects_nothing() {
        assert!(
            injection_from_state(STATE, "on")
                .unwrap()
                .contains("check in")
        );
        assert!(injection_from_state(STATE, "off").is_none());
    }

    #[test]
    fn error_or_garbage_reply_injects_nothing() {
        assert!(injection_from_state("mcp: tool call failed", "middle").is_none());
        assert!(injection_from_state("{}", "middle").is_none());
    }
}
