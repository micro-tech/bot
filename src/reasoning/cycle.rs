//! Reasoning cycle logic (task 458): real signals in, hypotheses out.
//!
//! Pure functions so the cycle is testable without a live LLM, mess
//! hall, or memory store. The CPU routine gathers `Signal`s from real
//! Helix state (open/stale mess-hall assignments, Sentinel scan log,
//! error-log tail, MemDirector invalidations), asks a LOCAL backend
//! for hypotheses as strict JSON, and falls back to deterministic
//! hypotheses when the model is unavailable or unparseable. Plan
//! steps become Rook assignments; REPORT evidence is classified and
//! fed to the Bayesian belief update in `state.rs`.

use serde::Deserialize;

/// One observed fact from live Helix state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Signal {
    /// assignment | sentinel | error_log | memory_conflict
    pub kind: String,
    pub text: String,
}

impl Signal {
    pub fn new(kind: &str, text: impl Into<String>) -> Self {
        Self {
            kind: kind.to_string(),
            text: text.into().chars().take(300).collect(),
        }
    }
}

/// A hypothesis the cycle will track and assign for checking.
#[derive(Debug, Clone, PartialEq)]
pub struct HypothesisProposal {
    pub description: String,
    /// Crew display name who owns the check.
    pub owner: String,
    /// Concrete deliverable: what evidence settles it.
    pub check: String,
    /// Initial belief 0.05..=0.95.
    pub belief: f64,
}

pub const CREW: [&str; 6] = [
    "Colonel Rook",
    "Corporal Radar",
    "Corporal Vera",
    "Sentinel",
    "Private Lance",
    "Sergeant Trace",
];

fn owner_for(kind: &str) -> &'static str {
    match kind {
        "sentinel" | "memory_conflict" => "Sentinel",
        "assignment" => "Corporal Radar",
        _ => "Sergeant Trace",
    }
}

fn valid_owner(name: &str) -> String {
    CREW.iter()
        .find(|c| c.eq_ignore_ascii_case(name.trim()))
        .map(|c| c.to_string())
        .unwrap_or_else(|| "Sergeant Trace".to_string())
}

/// Deterministic fallback: one hypothesis per signal (cap 3), so the
/// engine still reasons when the local model is down.
pub fn fallback_hypotheses(signals: &[Signal]) -> Vec<HypothesisProposal> {
    signals
        .iter()
        .take(3)
        .map(|s| HypothesisProposal {
            description: format!("Signal needs a root cause: {}", s.text),
            owner: owner_for(&s.kind).to_string(),
            check: format!(
                "Check the source of this {} signal with a tool and report the evidence: {}",
                s.kind, s.text
            ),
            belief: 0.5,
        })
        .collect()
}

#[derive(Deserialize)]
struct LlmHypothesis {
    description: String,
    #[serde(default)]
    owner: String,
    check: String,
    #[serde(default = "half")]
    belief: f64,
}
fn half() -> f64 {
    0.5
}

/// Strict parse of the local model's reply: a JSON array (optionally
/// fenced) of {description, owner, check, belief}. Anything else is
/// rejected wholesale so the caller falls back deterministically.
pub fn parse_llm_hypotheses(reply: &str) -> Option<Vec<HypothesisProposal>> {
    let text = reply.trim();
    let text = text
        .strip_prefix("```json")
        .or_else(|| text.strip_prefix("```"))
        .map(|t| t.trim().trim_end_matches("```").trim())
        .unwrap_or(text);
    let start = text.find('[')?;
    let end = text.rfind(']')?;
    let parsed: Vec<LlmHypothesis> = serde_json::from_str(&text[start..=end]).ok()?;
    let out: Vec<HypothesisProposal> = parsed
        .into_iter()
        .filter(|h| !h.description.trim().is_empty() && !h.check.trim().is_empty())
        .take(3)
        .map(|h| HypothesisProposal {
            description: h.description.trim().chars().take(300).collect(),
            owner: valid_owner(&h.owner),
            check: h.check.trim().chars().take(400).collect(),
            belief: h.belief.clamp(0.05, 0.95),
        })
        .collect();
    if out.is_empty() { None } else { Some(out) }
}

/// Prompt for the local backend. Goal comes from [reasoning]
/// default_goal so changing config changes what the engine hunts.
pub fn hypothesis_prompt(goal: &str, signals: &[Signal]) -> String {
    let list = signals
        .iter()
        .map(|s| format!("- [{}] {}", s.kind, s.text))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "You are Colonel Rook running Helix reasoning cycle. Goal: {goal}\n\
         Signals from live Helix state:\n{list}\n\
         Reply with ONLY a JSON array of at most 3 hypotheses, each \
         {{\"description\": string, \"owner\": one of {crew:?}, \
         \"check\": concrete tool check that produces evidence, \
         \"belief\": number 0.05-0.95}}. No prose, no markdown.",
        crew = CREW
    )
}

/// How REPORT evidence bears on a hypothesis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Evidence {
    Supporting,
    Contradicting,
    Uncertain,
}

/// Classify owner report text. Cannot/unable is uncertain (not a
/// refutation); explicit healthy/clean/no-errors contradicts a
/// problem hypothesis; found/confirmed/error supports it.
pub fn classify_evidence(report: &str) -> Evidence {
    let lower = report.to_lowercase();
    if ["cannot", "can't", "unable", "no access", "not sure"]
        .iter()
        .any(|w| lower.contains(w))
    {
        return Evidence::Uncertain;
    }
    if [
        "healthy",
        "clean",
        "no errors",
        "no error",
        "all clear",
        "not reproduced",
        "working fine",
        "0 errors",
    ]
    .iter()
    .any(|w| lower.contains(w))
    {
        return Evidence::Contradicting;
    }
    if [
        "found",
        "confirmed",
        "error",
        "failed",
        "failure",
        "broken",
        "stale",
        "hit",
    ]
    .iter()
    .any(|w| lower.contains(w))
    {
        return Evidence::Supporting;
    }
    Evidence::Uncertain
}

/// Verdict from belief after evidence lands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Confirmed,
    Refuted,
    Uncertain,
}

pub fn verdict(belief: f64) -> Verdict {
    if belief >= 0.75 {
        Verdict::Confirmed
    } else if belief <= 0.25 {
        Verdict::Refuted
    } else {
        Verdict::Uncertain
    }
}

/// Reflexion lesson written to memory (MemDirector policy applies).
pub fn reflexion_text(description: &str, belief: f64, verdict: Verdict, evidence: &str) -> String {
    format!(
        "Reasoning cycle: hypothesis {description:?} ended {verdict:?} at belief {belief:.2}. \
         Evidence: {}. Lesson: {}",
        evidence.chars().take(300).collect::<String>(),
        match verdict {
            Verdict::Confirmed => "act on it; file a task or fix, do not re-check the same signal",
            Verdict::Refuted =>
                "signal was noise or already handled; do not re-raise without new evidence",
            Verdict::Uncertain => "needs a sharper check with tool evidence before deciding",
        }
    )
}

/// Is an interval due? Ticks are minutes (John config 20/40/100 =
/// cycle/metrics/health minutes). Never-run counts as due.
pub fn due(last_ms: Option<u64>, interval_ticks: u64, now_ms: u64) -> bool {
    match last_ms {
        None => true,
        Some(last) => now_ms.saturating_sub(last) >= interval_ticks.max(1) * 60_000,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn signals() -> Vec<Signal> {
        vec![
            Signal::new("error_log", "ERROR: mcp bridge timeout x12"),
            Signal::new("assignment", "#4 Sentinel open, escalated"),
        ]
    }

    #[test]
    fn fallback_is_deterministic_and_owned() {
        let h = fallback_hypotheses(&signals());
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].owner, "Sergeant Trace");
        assert_eq!(h[1].owner, "Corporal Radar");
        assert!(fallback_hypotheses(&[]).is_empty());
    }

    #[test]
    fn parse_strict_json_and_reject_prose() {
        let ok = parse_llm_hypotheses(
            "```json\n[{\"description\":\"log rotation broken\",\"owner\":\"Sentinel\",\"check\":\"read log sizes\",\"belief\":0.7}]\n```",
        )
        .unwrap();
        assert_eq!(ok[0].owner, "Sentinel");
        assert_eq!(ok[0].belief, 0.7);
        assert!(parse_llm_hypotheses("I think things are fine").is_none());
        assert!(parse_llm_hypotheses("[]").is_none());
        // Unknown owner coerced to a real crew member, belief clamped.
        let coerced = parse_llm_hypotheses(
            "[{\"description\":\"x\",\"owner\":\"Nobody\",\"check\":\"y\",\"belief\":9}]",
        )
        .unwrap();
        assert_eq!(coerced[0].owner, "Sergeant Trace");
        assert_eq!(coerced[0].belief, 0.95);
    }

    #[test]
    fn evidence_and_verdict_thresholds() {
        assert_eq!(classify_evidence("found 3 errors"), Evidence::Supporting);
        assert_eq!(
            classify_evidence("all healthy, 0 errors"),
            Evidence::Contradicting
        );
        assert_eq!(
            classify_evidence("cannot access that log"),
            Evidence::Uncertain
        );
        assert_eq!(verdict(0.8), Verdict::Confirmed);
        assert_eq!(verdict(0.2), Verdict::Refuted);
        assert_eq!(verdict(0.5), Verdict::Uncertain);
    }

    #[test]
    fn due_uses_tick_minutes() {
        assert!(due(None, 20, 0));
        assert!(!due(Some(0), 20, 19 * 60_000));
        assert!(due(Some(0), 20, 20 * 60_000));
    }
}

/// Adaptive reasoning effort by difficulty (task 458). Simple cycles
/// run cheap/short on the default local backend; hard cycles get the
/// stronger local backend and more tool rounds. Local-first always:
/// effort never crosses to cloud/auto, finance-adjacent signals
/// (sentinel) stay pinned local by the routine regardless.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Effort {
    Simple,
    Hard,
}

pub fn difficulty(signals: &[Signal], open_hypotheses: usize) -> Effort {
    let hard_kind = signals
        .iter()
        .any(|s| s.kind == "sentinel" || s.kind == "memory_conflict");
    if hard_kind || signals.len() >= 4 || open_hypotheses >= 2 {
        Effort::Hard
    } else {
        Effort::Simple
    }
}

impl Effort {
    pub fn max_tool_rounds(self) -> u64 {
        match self {
            Effort::Simple => 1,
            Effort::Hard => 4,
        }
    }
    pub fn max_proposals(self) -> usize {
        match self {
            Effort::Simple => 1,
            Effort::Hard => 3,
        }
    }
}

/// Independent verifier step before closing a hypothesis: separate
/// from the proposer, checks the REPORT actually carries evidence
/// (a digit, a quoted log line, or an explicit result) and that its
/// classification agrees with the verdict. Promise-only or
/// evidence-free reports cannot close a hypothesis.
pub fn verify_evidence(report: &str, verdict: Verdict) -> bool {
    if crate::mess_hall::is_promise_only(report) {
        return false;
    }
    let has_evidence = report.chars().any(|c| c.is_ascii_digit())
        || ["found", "checked", "result", "healthy", "clean", "error"]
            .iter()
            .any(|w| report.to_lowercase().contains(w));
    if !has_evidence {
        return false;
    }
    match verdict {
        Verdict::Confirmed => classify_evidence(report) == Evidence::Supporting,
        Verdict::Refuted => classify_evidence(report) == Evidence::Contradicting,
        Verdict::Uncertain => true,
    }
}

/// Orchestration guard: cap total signal context fed to the model.
pub fn cap_context(signals: &[Signal], cap_chars: usize) -> Vec<Signal> {
    let mut used = 0usize;
    let mut out = Vec::new();
    for s in signals {
        if used + s.text.len() > cap_chars && !out.is_empty() {
            break;
        }
        used += s.text.len();
        out.push(s.clone());
    }
    out
}

/// Long-horizon goal tracking across cycles: objective, done vs
/// unfinished, strategy-failing detection (repeated refuted/
/// uncertain outcomes), mission-finished condition (no open
/// hypotheses and no signals for a full cycle).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GoalProgress {
    pub objective: String,
    pub done: usize,
    pub unfinished: usize,
    pub strategy_failing: bool,
    pub mission_finished: bool,
}

pub fn goal_progress(
    objective: &str,
    statuses: &[&str],
    recent_outcomes: &[&str],
    signals_present: bool,
) -> GoalProgress {
    let done = statuses
        .iter()
        .filter(|s| **s == "confirmed" || **s == "refuted")
        .count();
    let unfinished = statuses
        .iter()
        .filter(|s| **s == "open" || **s == "uncertain")
        .count();
    let tail: Vec<&&str> = recent_outcomes.iter().rev().take(3).collect();
    let strategy_failing =
        tail.len() == 3 && tail.iter().all(|o| **o == "refuted" || **o == "uncertain");
    GoalProgress {
        objective: objective.to_string(),
        done,
        unfinished,
        strategy_failing,
        mission_finished: unfinished == 0 && !signals_present && done > 0,
    }
}

#[cfg(test)]
mod effort_tests {
    use super::*;

    #[test]
    fn difficulty_routes_effort() {
        let easy = vec![Signal::new("error_log", "one error")];
        assert_eq!(difficulty(&easy, 0), Effort::Simple);
        let hard = vec![Signal::new("sentinel", "HIT model")];
        assert_eq!(difficulty(&hard, 0), Effort::Hard);
        assert_eq!(Effort::Hard.max_tool_rounds(), 4);
    }

    #[test]
    fn verifier_blocks_evidence_free_close() {
        assert!(!verify_evidence("REPORT #1: done", Verdict::Confirmed));
        assert!(verify_evidence(
            "REPORT #1: found 12 errors in log",
            Verdict::Confirmed
        ));
        assert!(!verify_evidence(
            "REPORT #1: found 12 errors",
            Verdict::Refuted
        ));
    }

    #[test]
    fn context_cap_and_goal_progress() {
        let signals = vec![
            Signal::new("error_log", "x".repeat(300)),
            Signal::new("error_log", "y".repeat(300)),
        ];
        assert_eq!(cap_context(&signals, 400).len(), 1);
        let p = goal_progress(
            "goal",
            &["confirmed", "open"],
            &["refuted", "uncertain", "refuted"],
            true,
        );
        assert_eq!(p.done, 1);
        assert_eq!(p.unfinished, 1);
        assert!(p.strategy_failing);
        assert!(!p.mission_finished);
        assert!(goal_progress("g", &["confirmed"], &["confirmed"], false).mission_finished);
    }
}

/// Guarded decision reuse (harness layer, task 458): cache
/// hypothesis/check outcomes keyed by signal signature. Reuse only
/// while state is unchanged; new evidence invalidates the entry so
/// the next cycle re-reasons instead of repeating a stale verdict.
pub fn signal_signature(signal: &Signal) -> String {
    // FNV-1a over kind + normalized text: stable, no new deps.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in signal.kind.bytes().chain(
        signal
            .text
            .to_lowercase()
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .bytes(),
    ) {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{}:{hash:016x}", signal.kind)
}

/// Progressive disclosure: simple cycles get a short prompt with
/// the first signal only; hard cycles disclose full signal detail.
/// Tools and history are never stuffed into the cycle prompt.
pub fn disclosed_signals(signals: &[Signal], effort: Effort) -> Vec<Signal> {
    match effort {
        Effort::Simple => signals.iter().take(1).cloned().collect(),
        Effort::Hard => signals.to_vec(),
    }
}

/// Harness metrics, versioned with the cycle logic so changes are
/// evaluated against confirmed/refuted/reuse outcomes.
pub const HARNESS_VERSION: u32 = 2;

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct CycleMetrics {
    pub harness_version: u32,
    pub cycles: u64,
    pub confirmed: u64,
    pub refuted: u64,
    pub uncertain: u64,
    pub reuse_hits: u64,
    /// Estimated prompt tokens (chars/4), cost-cap accounting.
    pub tokens_est: u64,
    /// PGR checkpoints (task 476); serde-default for old state.
    #[serde(default)]
    pub pgr_checkpoints: u64,
    #[serde(default)]
    pub pgr_stops: u64,
    #[serde(default)]
    pub pgr_continues: u64,
    #[serde(default)]
    pub pgr_switches: u64,
    #[serde(default)]
    pub pgr_tokens_saved_est: u64,
}

#[cfg(test)]
mod harness_tests {
    use super::*;

    #[test]
    fn signature_stable_and_sensitive() {
        let a = Signal::new("error_log", "ERROR: timeout  x12");
        let b = Signal::new("error_log", "error: timeout x12");
        let c = Signal::new("error_log", "error: timeout x13");
        assert_eq!(signal_signature(&a), signal_signature(&b));
        assert_ne!(signal_signature(&a), signal_signature(&c));
    }

    #[test]
    fn progressive_disclosure_by_effort() {
        let signals = vec![
            Signal::new("error_log", "one"),
            Signal::new("error_log", "two"),
        ];
        assert_eq!(disclosed_signals(&signals, Effort::Simple).len(), 1);
        assert_eq!(disclosed_signals(&signals, Effort::Hard).len(), 2);
    }
}
