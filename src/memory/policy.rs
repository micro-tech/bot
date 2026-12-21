//! MemDirector-style memory policy: an explicit six-field config
//! over the slow/fast curated store (Dec 2026 video, MemDirector).
//!
//! Adapted, not adopted wholesale: the paper trains a router model
//! to pick a six-part policy (writing, conflict handling, topic
//! organization, retrieval, fusion, answering) over a frozen memory
//! pipeline. Helix keeps the transferable part — policy as logged,
//! testable config — and routes with deterministic heuristics until
//! outcome-labelled traces earn a learned router. No new LLM, no
//! empty-memory reset, memory stays inspectable JSON.
//!
//! A policy is chosen per write/read (tool args may override any
//! field), echoed back in the tool result so the choice is visible
//! in the transcript, and applied by `curated.rs`.

use serde::{Deserialize, Serialize};

/// How a write is stored.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum WritingMode {
    /// Cue -> implication fact/lesson (the default delta write).
    #[default]
    Fact,
    /// Store the implication exactly as given (no summarising).
    Verbatim,
    /// Episodic entry plus topic link for later expansion.
    EpisodicSemantic,
    /// Keep only the first sentence / a short summary.
    SummaryOnly,
    /// Do not write at all (router decided this is not memory).
    NoWrite,
}

/// How a write that conflicts with live memory is resolved.
/// Conflicts only count inside the same scope: a fact that moved
/// house invalidates the old address in that scope, not everywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ConflictMode {
    /// Supersede the one live entry with the same cue+scope.
    #[default]
    ReplaceOne,
    /// Supersede every live entry with the same cue+scope.
    ReplaceMany,
    /// Keep both; validity windows overlap (one-to-many facts).
    KeepBoth,
    /// Newest wins: supersede same cue+scope, reads rank latest.
    PreferLatest,
}

/// How entries are organised for later expansion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum TopicMode {
    None,
    /// Derive a topic slug from the cue when none is given.
    #[default]
    CueTopic,
    /// Only an explicitly supplied topic is stored.
    Explicit,
}

/// Which evidence a read scores.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RetrievalMode {
    /// BM25-style lexical match over cue+implication+topic.
    Lexical,
    /// Structured match: cue similarity, topic, scope, layer.
    Structured,
    /// Both, blended by the fusion mode.
    #[default]
    Hybrid,
}

/// How lexical and structured evidence are blended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FusionMode {
    #[default]
    Balanced,
    LexicalFirst,
    StructuredFirst,
    LatestFirst,
}

impl FusionMode {
    /// (lexical, structured, recency) weights.
    pub fn weights(self) -> (f64, f64, f64) {
        match self {
            Self::Balanced => (1.0, 1.0, 0.25),
            Self::LexicalFirst => (2.0, 0.5, 0.1),
            Self::StructuredFirst => (0.5, 2.0, 0.1),
            Self::LatestFirst => (1.0, 1.0, 1.5),
        }
    }
}

/// How a read answers from what it found.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum AnswerMode {
    /// Only stored memory, ranked; nothing invented around it.
    MemoryOnly,
    /// On conflict-shaped results the newest valid entry leads.
    #[default]
    PreferLatest,
    /// Exact cue/label match only (classification, exact lookup).
    ExactLabel,
}

/// The six-tuple. Every field has a safe default; tool callers may
/// override any subset via a `policy` object in the tool args.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct MemoryPolicy {
    #[serde(default)]
    pub writing: WritingMode,
    #[serde(default)]
    pub conflict: ConflictMode,
    #[serde(default)]
    pub topic: TopicMode,
    #[serde(default)]
    pub retrieval: RetrievalMode,
    #[serde(default)]
    pub fusion: FusionMode,
    #[serde(default)]
    pub answering: AnswerMode,
}

fn parse<T: serde::de::DeserializeOwned>(v: &serde_json::Value) -> Option<T> {
    serde_json::from_value(v.clone()).ok()
}

impl MemoryPolicy {
    /// Start from the heuristic route for `text`, then apply any
    /// explicit overrides from a tool-args `policy` object. Unknown
    /// values are ignored (safe default wins), never an error that
    /// blocks memory.
    pub fn from_args(args: &serde_json::Value, text: &str) -> Self {
        let mut p = Self::route(text);
        let Some(obj) = args.get("policy").and_then(|v| v.as_object()) else {
            return p;
        };
        if let Some(v) = obj.get("writing").and_then(parse) {
            p.writing = v;
        }
        if let Some(v) = obj.get("conflict").and_then(parse) {
            p.conflict = v;
        }
        if let Some(v) = obj.get("topic").and_then(parse) {
            p.topic = v;
        }
        if let Some(v) = obj.get("retrieval").and_then(parse) {
            p.retrieval = v;
        }
        if let Some(v) = obj.get("fusion").and_then(parse) {
            p.fusion = v;
        }
        if let Some(v) = obj.get("answering").and_then(parse) {
            p.answering = v;
        }
        p
    }

    /// Deterministic heuristic router (the stand-in for MemDirector's
    /// trained router). Features of the cue/query text pick the
    /// policy; anything unrecognised gets the safe default.
    pub fn route(text: &str) -> Self {
        let t = text.to_ascii_lowercase();
        let mut p = Self::default();
        // Temporal updates: a fact changed, newest must win.
        if [
            "moved",
            "changed",
            "now ",
            "no longer",
            "updated",
            "instead",
        ]
        .iter()
        .any(|w| t.contains(w))
        {
            p.conflict = ConflictMode::PreferLatest;
            p.fusion = FusionMode::LatestFirst;
            p.answering = AnswerMode::PreferLatest;
        }
        // Exact lookup / classification: label must match exactly.
        if t.contains('"') || t.starts_with("exact:") || t.contains("label:") {
            p.retrieval = RetrievalMode::Lexical;
            p.fusion = FusionMode::LexicalFirst;
            p.answering = AnswerMode::ExactLabel;
        }
        // Multi-valued facts: several live answers can coexist.
        if ["list", "all ", "every", "multiple"]
            .iter()
            .any(|w| t.contains(w))
        {
            p.conflict = ConflictMode::KeepBoth;
        }
        // Long raw material: summarise instead of storing verbatim.
        if text.len() > 800 {
            p.writing = WritingMode::SummaryOnly;
        }
        p
    }

    /// One-line rendering for tool results / logs: the chosen policy
    /// is always visible, never buried in a prompt.
    pub fn describe(&self) -> String {
        fn name<T: Serialize>(v: &T) -> String {
            serde_json::to_value(v)
                .ok()
                .and_then(|v| v.as_str().map(str::to_string))
                .unwrap_or_else(|| "?".into())
        }
        format!(
            "policy: writing={} conflict={} topic={} retrieval={} fusion={} answering={}",
            name(&self.writing),
            name(&self.conflict),
            name(&self.topic),
            name(&self.retrieval),
            name(&self.fusion),
            name(&self.answering),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_safe_and_described() {
        let p = MemoryPolicy::default();
        assert_eq!(p.writing, WritingMode::Fact);
        assert_eq!(p.conflict, ConflictMode::ReplaceOne);
        assert_eq!(p.retrieval, RetrievalMode::Hybrid);
        let d = p.describe();
        assert!(d.contains("writing=fact"), "{d}");
        assert!(d.contains("answering=prefer_latest"), "{d}");
    }

    #[test]
    fn router_picks_temporal_exact_and_multi() {
        let moved = MemoryPolicy::route("John moved house, new address");
        assert_eq!(moved.conflict, ConflictMode::PreferLatest);
        assert_eq!(moved.fusion, FusionMode::LatestFirst);

        let exact = MemoryPolicy::route("exact: \"coffee\"");
        assert_eq!(exact.answering, AnswerMode::ExactLabel);
        assert_eq!(exact.retrieval, RetrievalMode::Lexical);

        let multi = MemoryPolicy::route("list all inverters");
        assert_eq!(multi.conflict, ConflictMode::KeepBoth);

        let long = MemoryPolicy::route(&"x".repeat(900));
        assert_eq!(long.writing, WritingMode::SummaryOnly);
    }

    #[test]
    fn args_override_route_and_bad_values_fall_back() {
        let args = serde_json::json!({"policy": {
            "conflict": "keep_both",
            "retrieval": "structured",
            "answering": "nonsense"
        }});
        let p = MemoryPolicy::from_args(&args, "John moved house");
        assert_eq!(p.conflict, ConflictMode::KeepBoth);
        assert_eq!(p.retrieval, RetrievalMode::Structured);
        // Bad value ignored: routed value survives.
        assert_eq!(p.answering, AnswerMode::PreferLatest);
    }
}
