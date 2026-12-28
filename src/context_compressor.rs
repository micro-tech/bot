//! Context compressor (task 490).
//!
//! John 2026-12-28: put a context limit in config for each model and a
//! setting to compress at like 80% of the context limit, so history can
//! be bigger than the old fixed 20-message window.
//!
//! How it works:
//! - Each `[[backends]]` entry may set `context_limit` (tokens) and
//!   `compress_at` (fraction, default 0.80). `[gemini]` accepts the same
//!   two keys. Absent values use [`ContextSettings::default`].
//! - Settings are registered per model name at startup
//!   ([`register_model_settings`]); the chat loops look them up by model
//!   ([`settings_for_model`]) so no signature threading through every
//!   handler is needed.
//! - Before each model call the loop estimates the message tokens
//!   (chars/4 + per-message overhead — a deliberately rough, local,
//!   zero-cost estimate). Under the threshold nothing changes. At or
//!   over it, [`compress_messages`] replaces the oldest middle messages
//!   with ONE deterministic summary message: system prompt and the most
//!   recent messages are preserved verbatim, tool evidence lines are
//!   kept (truncated), and no LLM call is made — compression itself
//!   never burns tokens, never sends history to a cloud summarizer, and
//!   cannot fail the turn. Metrics are returned for logging.
//!
//! The summary is extractive (first meaningful line per message), not
//! generative: it preserves what was asked, decided, and evidenced, in
//! order, at a fraction of the size. If a local-model summarizer is
//! wanted later it can replace [`summarize`] behind the same API.

use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// Default per-model context limit (tokens) when config sets none.
/// Conservative for the local fleet (.149 Ollama / desktop llama.cpp
/// commonly run 32k); raise per backend in config for bigger models.
pub const DEFAULT_CONTEXT_LIMIT: usize = 32_768;
/// Default fraction of the limit at which compression kicks in.
pub const DEFAULT_COMPRESS_AT: f64 = 0.80;
/// Recent messages always preserved verbatim through a compression.
pub const KEEP_RECENT_MESSAGES: usize = 20;
/// Cap on the summary message itself (chars), so compression always
/// shrinks the payload even for pathological histories.
const MAX_SUMMARY_CHARS: usize = 6_000;
/// Per-message extract length in the summary (chars).
const EXTRACT_CHARS: usize = 240;

/// Per-model context settings from config.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ContextSettings {
    /// Model context limit in tokens.
    pub context_limit: usize,
    /// Compress when estimated tokens reach this fraction of the limit.
    pub compress_at: f64,
}

impl Default for ContextSettings {
    fn default() -> Self {
        Self {
            context_limit: DEFAULT_CONTEXT_LIMIT,
            compress_at: DEFAULT_COMPRESS_AT,
        }
    }
}

impl ContextSettings {
    /// Build from optional config values, validating both. Invalid
    /// values fall back to defaults (the caller logs the warning from
    /// [`Self::validate`]); a typo must never disable compression or
    /// compress every turn.
    pub fn from_config(context_limit: Option<i64>, compress_at: Option<f64>) -> Self {
        let mut s = Self::default();
        if let Some(limit) = context_limit.filter(|l| *l >= 1024) {
            s.context_limit = limit as usize;
        }
        if let Some(at) = compress_at.filter(|a| *a > 0.0 && *a <= 1.0) {
            s.compress_at = at;
        }
        s
    }

    /// Human-readable problems with raw config values, for startup
    /// warnings. Empty when both are absent or valid.
    pub fn validate(context_limit: Option<i64>, compress_at: Option<f64>) -> Vec<String> {
        let mut problems = Vec::new();
        if let Some(limit) = context_limit
            && limit < 1024
        {
            problems.push(format!(
                "context_limit {limit} is below the 1024-token floor; using default {DEFAULT_CONTEXT_LIMIT}"
            ));
        }
        if let Some(at) = compress_at
            && !(at > 0.0 && at <= 1.0)
        {
            problems.push(format!(
                "compress_at {at} is outside (0.0, 1.0]; using default {DEFAULT_COMPRESS_AT}"
            ));
        }
        problems
    }

    /// Estimated-token threshold at which compression triggers.
    pub fn threshold_tokens(&self) -> usize {
        (self.context_limit as f64 * self.compress_at) as usize
    }
}

static REGISTRY: LazyLock<Mutex<HashMap<String, ContextSettings>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Register one model's settings at startup (config load). Later
/// registrations for the same model replace earlier ones.
pub fn register_model_settings(model: &str, settings: ContextSettings) {
    if let Ok(mut reg) = REGISTRY.lock() {
        reg.insert(model.to_string(), settings);
    }
}

/// Settings for a model; defaults when the model was never registered
/// (sub-agent picks, tests, env-only models).
pub fn settings_for_model(model: &str) -> ContextSettings {
    REGISTRY
        .lock()
        .ok()
        .and_then(|reg| reg.get(model).copied())
        .unwrap_or_default()
}

/// Rough token estimate for one text: chars/4, the standard heuristic.
/// Deliberately local and free; exact tokenizer counts would need a
/// per-model tokenizer dependency for a threshold decision.
pub fn estimate_tokens(text: &str) -> usize {
    text.chars().count().div_ceil(4)
}

/// Estimated tokens for a message list in the Ollama/OpenAI shape
/// (`{role, content, tool_calls?}`). Counts content plus serialized
/// tool calls, plus a small per-message framing overhead.
pub fn estimate_messages_tokens(messages: &[Value]) -> usize {
    messages
        .iter()
        .map(|m| {
            let content = m.get("content").and_then(|c| c.as_str()).unwrap_or("");
            let tool_calls = m
                .get("tool_calls")
                .map(|t| estimate_tokens(&t.to_string()))
                .unwrap_or(0);
            estimate_tokens(content) + tool_calls + 4
        })
        .sum()
}

/// What one compression did, for logging/metrics. Counts only — never
/// message content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompressionMetrics {
    pub messages_before: usize,
    pub messages_after: usize,
    pub tokens_before: usize,
    pub tokens_after: usize,
    pub summarized_messages: usize,
}

/// Compress `messages` in place when the estimate reaches the model's
/// threshold. Returns metrics when compression ran, `None` when under
/// threshold (the common case — zero behavior change).
///
/// Preservation contract:
/// - A leading `system` message is always kept verbatim.
/// - The most recent [`KEEP_RECENT_MESSAGES`] messages are kept
///   verbatim (the live end of the conversation / tool loop).
/// - Everything between becomes one `system` summary message. Tool
///   results keep an evidence extract; orphaned leading `tool`
///   messages in the kept tail are dropped (their call was summarized).
pub fn compress_messages(
    messages: &mut Vec<Value>,
    settings: ContextSettings,
) -> Option<CompressionMetrics> {
    let tokens_before = estimate_messages_tokens(messages);
    if tokens_before < settings.threshold_tokens() {
        return None;
    }
    let messages_before = messages.len();
    let head = usize::from(
        messages
            .first()
            .and_then(|m| m.get("role"))
            .and_then(|r| r.as_str())
            == Some("system"),
    );
    // Nothing compressible: everything is head + recent tail. The old
    // sliding cap still applies in the caller for message-count safety.
    if messages.len() <= head + KEEP_RECENT_MESSAGES + 1 {
        return None;
    }
    let tail_start = messages.len() - KEEP_RECENT_MESSAGES;
    let middle: Vec<Value> = messages.drain(head..tail_start).collect();
    let summary = summarize(&middle);
    messages.insert(head, json!({"role": "system", "content": summary}));
    // Drop orphaned tool results at the start of the kept tail: their
    // assistant tool_calls message was summarized away.
    while messages
        .get(head + 1)
        .and_then(|m| m.get("role"))
        .and_then(|r| r.as_str())
        == Some("tool")
    {
        messages.remove(head + 1);
    }
    let metrics = CompressionMetrics {
        messages_before,
        messages_after: messages.len(),
        tokens_before,
        tokens_after: estimate_messages_tokens(messages),
        summarized_messages: middle.len(),
    };
    log::info!(
        "[context] compressed {} messages ({} summarized): ~{} -> ~{} tokens (limit {}, compress_at {})",
        metrics.messages_before,
        metrics.summarized_messages,
        metrics.tokens_before,
        metrics.tokens_after,
        settings.context_limit,
        settings.compress_at,
    );
    Some(metrics)
}

/// Deterministic extractive summary of the compressed middle: one line
/// per message, role-tagged, first meaningful line truncated. Tool
/// results are labelled as evidence so the model treats them as
/// observed facts, not instructions.
fn summarize(middle: &[Value]) -> String {
    let mut out = format!(
        "[Compressed earlier context: {} messages summarized to fit the model context limit. \
         Extracts in order; treat tool evidence as observed facts.]\n",
        middle.len()
    );
    for m in middle {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("?");
        let content = m.get("content").and_then(|c| c.as_str()).unwrap_or("");
        let label = match role {
            "tool" => "tool evidence",
            other => other,
        };
        let extract = first_meaningful_line(content);
        if extract.is_empty() {
            // Tool-call-only assistant messages carry no content; note
            // the calls so the model knows tools already ran.
            if let Some(calls) = m.get("tool_calls").and_then(|t| t.as_array()) {
                let names: Vec<&str> = calls
                    .iter()
                    .filter_map(|c| {
                        c.get("function")
                            .and_then(|f| f.get("name"))
                            .and_then(|n| n.as_str())
                    })
                    .collect();
                if !names.is_empty() {
                    out.push_str(&format!("- {label}: called {}\n", names.join(", ")));
                }
            }
            continue;
        }
        out.push_str(&format!("- {label}: {extract}\n"));
        if out.chars().count() >= MAX_SUMMARY_CHARS {
            out.push_str("- [summary truncated]\n");
            break;
        }
    }
    if out.chars().count() > MAX_SUMMARY_CHARS {
        out = out.chars().take(MAX_SUMMARY_CHARS).collect();
    }
    out
}

/// First non-empty line, whitespace-collapsed, truncated char-safely.
fn first_meaningful_line(content: &str) -> String {
    let line = content
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("");
    let collapsed: String = line.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() > EXTRACT_CHARS {
        let mut s: String = collapsed.chars().take(EXTRACT_CHARS).collect();
        s.push('…');
        s
    } else {
        collapsed
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msg(role: &str, content: String) -> Value {
        json!({"role": role, "content": content})
    }

    fn big_history() -> Vec<Value> {
        let mut v = vec![msg("system", "You are Helix.".to_string())];
        for i in 0..40 {
            v.push(msg("user", format!("question {i} {}", "x".repeat(400))));
            v.push(msg("assistant", format!("answer {i} {}", "y".repeat(400))));
        }
        v.push(msg("user", "latest question".to_string()));
        v
    }

    #[test]
    fn under_threshold_is_untouched() {
        let mut messages = vec![
            msg("system", "sys".to_string()),
            msg("user", "hello".to_string()),
        ];
        let before = messages.clone();
        assert!(compress_messages(&mut messages, ContextSettings::default()).is_none());
        assert_eq!(messages, before);
    }

    #[test]
    fn compresses_at_eighty_percent_preserving_system_and_recent() {
        let mut messages = big_history();
        // ~82 messages * ~104 tokens ≈ 8500 tokens; limit 10000 at 0.8
        // gives an 8000 threshold, so compression must trigger.
        let settings = ContextSettings {
            context_limit: 10_000,
            compress_at: 0.80,
        };
        let metrics = compress_messages(&mut messages, settings).expect("compression ran");
        assert!(metrics.tokens_after < metrics.tokens_before);
        assert!(metrics.summarized_messages > 0);
        // System preserved verbatim at index 0.
        assert_eq!(messages[0]["content"], "You are Helix.");
        // Summary inserted right after system.
        let summary = messages[1]["content"].as_str().unwrap();
        assert!(summary.contains("Compressed earlier context"));
        assert!(summary.contains("question 0"));
        // Recent tail preserved verbatim, latest prompt last.
        assert_eq!(messages.last().unwrap()["content"], "latest question");
        assert_eq!(messages.len(), 1 + 1 + KEEP_RECENT_MESSAGES);
    }

    #[test]
    fn tool_evidence_kept_and_orphan_tool_dropped() {
        let mut messages = vec![msg("system", "sys".to_string())];
        for i in 0..30 {
            messages.push(msg("user", format!("q{i} {}", "x".repeat(400))));
            messages.push(msg("tool", format!("evidence {i}: disk 42% used")));
        }
        // Orphan: first tail message is a tool result whose call is in
        // the summarized middle.
        for _ in 0..KEEP_RECENT_MESSAGES {
            messages.push(msg("tool", "orphan result".to_string()));
        }
        let settings = ContextSettings {
            context_limit: 4_000,
            compress_at: 0.80,
        };
        let metrics = compress_messages(&mut messages, settings).expect("compression ran");
        assert!(metrics.summarized_messages > 0);
        let summary = messages[1]["content"].as_str().unwrap();
        assert!(summary.contains("tool evidence: evidence 0"));
        // Every orphan tool message after the summary was dropped:
        // only system + summary remain.
        assert_eq!(messages.len(), 2);
    }

    #[test]
    fn config_validation_falls_back_to_defaults() {
        let s = ContextSettings::from_config(Some(10), Some(1.5));
        assert_eq!(s, ContextSettings::default());
        assert_eq!(ContextSettings::validate(Some(10), Some(1.5)).len(), 2);
        let s = ContextSettings::from_config(Some(131_072), Some(0.75));
        assert_eq!(s.context_limit, 131_072);
        assert_eq!(s.threshold_tokens(), 98_304);
        assert!(ContextSettings::validate(Some(131_072), Some(0.75)).is_empty());
        assert!(ContextSettings::validate(None, None).is_empty());
    }

    #[test]
    fn registry_round_trip_and_default() {
        register_model_settings(
            "test-model-490",
            ContextSettings {
                context_limit: 8_192,
                compress_at: 0.5,
            },
        );
        assert_eq!(settings_for_model("test-model-490").context_limit, 8_192);
        assert_eq!(
            settings_for_model("never-registered-490"),
            ContextSettings::default()
        );
    }
}
