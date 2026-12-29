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

/// Extract the bubble-state JSON object from an MCP tool reply.
///
/// emotion-bubble-mcp returns the report twice, as MCP spec allows:
/// once as `structuredContent` and once as a text block carrying the
/// same JSON. The MCP client joins both, so the reply reaching here
/// is two JSON documents back to back and a strict `from_str` fails
/// on the trailing document — which made /emotion report unavailable
/// while the server was running fine (live drill 2026-12-20). Parse
/// the first JSON value and ignore the rest. Error text has no
/// leading JSON object and still parses to None.
pub fn parse_state(reply: &str) -> Option<serde_json::Value> {
    let mut stream =
        serde_json::Deserializer::from_str(reply.trim_start()).into_iter::<serde_json::Value>();
    stream.next()?.ok()
}

/// Parse an emotion_observe/state reply into an injection block.
/// Returns None for guardrail off, missing fields, or error text.
pub fn injection_from_state(reply: &str, guardrail: &str) -> Option<String> {
    if guardrail == "off" {
        return None;
    }
    let v = parse_state(reply)?;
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

static OBSERVE_IN_FLIGHT: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Task 497 (speed batch 1): observe ASYNCHRONOUSLY. The prompt returns
/// immediately carrying the last known mood; this prompt's observation
/// runs in the background and lands in LAST_STATE for the next turn.
/// Mood colors tone only, so one turn of lag beats an MCP/model round
/// trip in time-to-first-token. Disabled/empty: prompt unchanged.
pub fn observe_and_inject(prompt: &str) -> String {
    let cfg = config();
    if !cfg.enabled || prompt.trim().is_empty() {
        return prompt.to_string();
    }
    if !OBSERVE_IN_FLIGHT.swap(true, std::sync::atomic::Ordering::SeqCst) {
        let prompt_owned = prompt.to_string();
        let timeout = Duration::from_millis(cfg.timeout_ms.max(1));
        let debug = cfg.debug;
        std::thread::spawn(move || {
            let reply = call_tool(
                "emotion_observe",
                serde_json::json!({ "prompt": prompt_owned }),
                timeout,
            );
            if let Some(reply) = reply {
                if debug {
                    log::info!("emotion: bubble state {reply}");
                }
                if valid_state(&reply) {
                    *LAST_STATE.lock().unwrap_or_else(|e| e.into_inner()) = Some(reply);
                }
            }
            OBSERVE_IN_FLIGHT.store(false, std::sync::atomic::Ordering::SeqCst);
        });
    }
    match last_state()
        .as_deref()
        .and_then(|s| injection_from_state(s, cfg.guardrail_level()))
    {
        Some(block) => format!("{block}\n\n{prompt}"),
        None => prompt.to_string(),
    }
}

/// A reply only counts as bubble state when it is JSON carrying the
/// numeric valence/arousal and a sector. MCP error text (spawn failure,
/// timeout, unknown tool) is not state and must never be shown as one.
pub fn valid_state(reply: &str) -> bool {
    let Some(v) = parse_state(reply) else {
        return false;
    };
    v.get("sector")
        .and_then(|s| s.as_str())
        .is_some_and(|s| !s.is_empty())
        && v.get("valence").and_then(|n| n.as_f64()).is_some()
        && v.get("arousal").and_then(|n| n.as_f64()).is_some()
}

/// Format /emotion output from a live reply and/or the cached state.
/// Pure so the unavailable path is unit-testable: no valid state means
/// an explicit unavailable report, never an invented mood.
pub fn format_debug_state(live: Option<&str>, last: Option<&str>) -> String {
    // Show the extracted state object once, not the raw reply (which
    // may carry the report twice: structuredContent + text block).
    if let Some(v) = live.filter(|r| valid_state(r)).and_then(parse_state) {
        return format!("Emotion bubble: {v}");
    }
    if let Some(v) = last.filter(|r| valid_state(r)).and_then(parse_state) {
        return format!(
            "Emotion bubble unavailable (emotion MCP server not responding; last observed state): {v}"
        );
    }
    "Emotion bubble unavailable: no valid state from the emotion MCP server.      Check the [[mcp.servers]] emotion command path in config.toml points at an      installed emotion-bubble-mcp binary (a /path/to/... placeholder will not spawn),      then restart Helix. See docs/emotion-bubble.md."
        .into()
}

/// Live state for /emotion. Falls back to the cached last state.
pub fn debug_state() -> String {
    let cfg = config();
    if !cfg.enabled {
        return "Emotion bubble disabled ([emotion] enabled = true plus the                 [[mcp.servers]] emotion entry to turn on; see docs/emotion-bubble.md)."
            .into();
    }
    let live = call_tool(
        "emotion_state",
        serde_json::json!({}),
        Duration::from_millis(cfg.timeout_ms.max(1)),
    );
    format_debug_state(live.as_deref(), last_state().as_deref())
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
    fn debug_state_never_invents_mood() {
        // Live valid state passes through.
        assert!(format_debug_state(Some(STATE), None).contains("content"));
        // MCP error text (placeholder spawn failure) is unavailable,
        // with the config hint, not a mood report.
        let out = format_debug_state(
            Some("mcp: failed to spawn server emotion: No such file or directory"),
            None,
        );
        assert!(out.contains("unavailable") && out.contains("/path/to/"));
        // Garbage live reply falls back to a valid cached state, labelled.
        let out = format_debug_state(Some("not json"), Some(STATE));
        assert!(out.contains("unavailable") && out.contains("last observed"));
        // Nothing valid anywhere: unavailable, no sector invented.
        assert!(!format_debug_state(None, Some("{}")).contains("sector"));
        assert!(valid_state(STATE) && !valid_state("{}") && !valid_state("error"));
    }

    #[test]
    fn doubled_structured_plus_text_reply_parses() {
        // Live 2026-12-20: emotion-bubble-mcp returns the report as
        // both structuredContent and a text block; the MCP client
        // joins pretty JSON + compact JSON with a newline. That reply
        // must count as valid state, inject, and display once.
        let pretty = serde_json::to_string_pretty(
            &serde_json::from_str::<serde_json::Value>(STATE).unwrap(),
        )
        .unwrap();
        let doubled = format!("{pretty}\n{STATE}");
        assert!(valid_state(&doubled));
        assert!(
            injection_from_state(&doubled, "middle")
                .unwrap()
                .contains("content")
        );
        let out = format_debug_state(Some(&doubled), None);
        assert!(out.starts_with("Emotion bubble: {") && !out.contains("unavailable"));
        assert_eq!(out.matches("\"sector\"").count(), 1, "shown once: {out}");
    }

    #[test]
    fn error_or_garbage_reply_injects_nothing() {
        assert!(injection_from_state("mcp: tool call failed", "middle").is_none());
        assert!(injection_from_state("{}", "middle").is_none());
    }
}
