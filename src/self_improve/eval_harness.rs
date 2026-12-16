//! Eval harness: replay exec-log traces, score a self-improve change.
//!
//! The trace reader folds the durable execution log into a summary;
//! this module turns that summary into scored eval cases and gates a
//! candidate change against a baseline trace. A proposal that claims
//! to fix `exec_log:tool:run_shell:failures` should show that signal
//! gone (or reduced) in the candidate trace without introducing new
//! failure signals elsewhere — measured, not asserted.
//!
//! Pure and metadata-only, same as the trace reader: names, counts,
//! durations. No arg values, results, or task text ever enter a case
//! or a report, so reports are safe to embed in a status snapshot,
//! a worker brief, or a PR body.

use crate::exec_log::ReadOutcome;
use crate::self_improve::trace_reader::{TraceSummary, summarize, summarize_at};
use serde::Serialize;
use std::collections::BTreeSet;
use std::path::Path;

/// One scored signal replayed from a trace. `key` matches the R3
/// trace-key vocabulary (`exec_log:...`) so a case lines up with the
/// proposal trace that cited it.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EvalCase {
    pub key: String,
    /// Occurrences in the trace window.
    pub count: u64,
    /// Penalty points this case subtracts from the health score.
    pub penalty: f64,
}

/// A trace window scored as a whole. Health starts at 100 and loses
/// penalty points per failure signal, scaled by severity. Rates are
/// per finished-or-started run so a longer window is not punished
/// for simply containing more work; with no runs the raw counts are
/// used (a window of only failures still scores badly).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EvalScore {
    pub records: usize,
    pub runs: u64,
    pub health: f64,
    pub cases: Vec<EvalCase>,
}

impl EvalScore {
    /// Signal keys present (count > 0) in this trace.
    pub fn signal_keys(&self) -> BTreeSet<&str> {
        self.cases.iter().map(|c| c.key.as_str()).collect()
    }

    pub fn case_count(&self, key: &str) -> u64 {
        self.cases
            .iter()
            .find(|c| c.key == key)
            .map_or(0, |c| c.count)
    }
}

// Severity weights: penalty points per occurrence-per-run. A dangling
// tool call or unfinished run means a crash ate work — worst. A tool
// failure is recoverable. A corrupt log line is evidence loss only.
const W_UNFINISHED_RUN: f64 = 25.0;
const W_DANGLING_TOOL: f64 = 15.0;
const W_UNFINISHED_SUBAGENT: f64 = 10.0;
const W_SUBAGENT_FAILURE: f64 = 8.0;
const W_TOOL_FAILURE: f64 = 5.0;
const W_CORRUPT_LINE: f64 = 2.0;

/// Score one folded trace summary. Pure.
pub fn score_summary(summary: &TraceSummary) -> EvalScore {
    let runs = summary.runs_started.max(summary.runs_finished);
    // Per-run rate denominator; 1.0 when the window has no runs so
    // raw counts still penalize.
    let denom = if runs == 0 { 1.0 } else { runs as f64 };
    let mut cases = Vec::new();
    let mut push = |key: String, count: u64, weight: f64| {
        if count > 0 {
            cases.push(EvalCase {
                key,
                count,
                penalty: weight * count as f64 / denom,
            });
        }
    };

    for (tool, stats) in &summary.tools {
        push(
            format!("exec_log:tool:{tool}:failures"),
            stats.failures,
            W_TOOL_FAILURE,
        );
        push(
            format!("exec_log:tool:{tool}:dangling"),
            stats.dangling,
            W_DANGLING_TOOL,
        );
    }
    push(
        "exec_log:unfinished_runs".into(),
        summary.runs_unfinished as u64,
        W_UNFINISHED_RUN,
    );
    push(
        "exec_log:unfinished_subagents".into(),
        summary.subagents_unfinished as u64,
        W_UNFINISHED_SUBAGENT,
    );
    // dangling_tool_calls duplicates the per-tool dangling cases
    // above; scoring both would double-count one crash. The
    // aggregate key stays in trace_keys for intake, not here.
    let failed_subagents: u64 = summary
        .subagents_by_status
        .iter()
        .filter(|(status, _)| status.as_str() != "done")
        .map(|(_, n)| *n)
        .sum();
    push(
        "exec_log:subagent_failures".into(),
        failed_subagents,
        W_SUBAGENT_FAILURE,
    );
    push(
        "exec_log:corrupt_lines".into(),
        summary.corrupt_lines as u64,
        W_CORRUPT_LINE,
    );

    cases.sort_by(|a, b| a.key.cmp(&b.key));
    let total_penalty: f64 = cases.iter().map(|c| c.penalty).sum();
    EvalScore {
        records: summary.records,
        runs,
        health: (100.0 - total_penalty).clamp(0.0, 100.0),
        cases,
    }
}

/// Replay a parsed exec log into a score. Pure.
pub fn score_trace(read: &ReadOutcome) -> EvalScore {
    score_summary(&summarize(read))
}

/// Score the exec log under a runtime dir. Missing log scores as an
/// empty trace (health 100, zero records) — the gate treats zero
/// records as inconclusive, never as a pass.
pub fn score_at(rt_dir: &Path) -> EvalScore {
    score_summary(&summarize_at(rt_dir))
}

/// Gate verdict for a candidate trace against a baseline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum EvalVerdict {
    /// Candidate is at least as healthy, no new signals.
    Pass,
    /// Candidate regressed: health dropped past tolerance or a new
    /// failure signal appeared.
    Fail,
    /// Either window has no records — nothing was measured.
    Inconclusive,
}

/// Baseline-vs-candidate comparison, ready to embed in a proposal
/// record or PR body.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct EvalReport {
    pub verdict: EvalVerdict,
    pub baseline_health: f64,
    pub candidate_health: f64,
    /// candidate - baseline; positive is healthier.
    pub health_delta: f64,
    /// Signals in the candidate that the baseline never showed.
    pub new_signals: Vec<String>,
    /// Signals the baseline showed that the candidate cleared.
    pub cleared_signals: Vec<String>,
    /// Signals present in both whose count grew.
    pub worsened_signals: Vec<String>,
    pub baseline: EvalScore,
    pub candidate: EvalScore,
}

/// Health may dip this many points before the gate fails, absorbing
/// window-size noise. New signals fail regardless of tolerance: a
/// fix that trades one failure mode for another is not a fix.
pub const HEALTH_TOLERANCE: f64 = 1.0;

/// Gate a candidate score against a baseline score. Pure.
pub fn compare(baseline: EvalScore, candidate: EvalScore) -> EvalReport {
    let base_keys = baseline.signal_keys();
    let cand_keys = candidate.signal_keys();
    let new_signals: Vec<String> = cand_keys
        .difference(&base_keys)
        .map(|k| (*k).to_string())
        .collect();
    let cleared_signals: Vec<String> = base_keys
        .difference(&cand_keys)
        .map(|k| (*k).to_string())
        .collect();
    let worsened_signals: Vec<String> = base_keys
        .intersection(&cand_keys)
        .filter(|k| candidate.case_count(k) > baseline.case_count(k))
        .map(|k| (*k).to_string())
        .collect();
    let health_delta = candidate.health - baseline.health;
    let verdict = if baseline.records == 0 || candidate.records == 0 {
        EvalVerdict::Inconclusive
    } else if !new_signals.is_empty() || health_delta < -HEALTH_TOLERANCE {
        EvalVerdict::Fail
    } else {
        EvalVerdict::Pass
    };
    EvalReport {
        verdict,
        baseline_health: baseline.health,
        candidate_health: candidate.health,
        health_delta,
        new_signals,
        cleared_signals,
        worsened_signals,
        baseline,
        candidate,
    }
}

/// Replay two exec logs and gate candidate against baseline. Pure.
pub fn evaluate_traces(baseline: &ReadOutcome, candidate: &ReadOutcome) -> EvalReport {
    compare(score_trace(baseline), score_trace(candidate))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec_log::{self, ExecEventKind, ExecLog, ExecRecord};

    fn tmp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("helix-eval-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// Write a trace: `runs` finished runs, each with one ok tool
    /// call, plus `tool_failures` failed calls of `tool`.
    fn write_trace(dir: &Path, runs: u64, tool: &str, tool_failures: u64) {
        let log = ExecLog::new(exec_log::log_path(dir));
        let mut ts = 0u64;
        let mut push = |kind: ExecEventKind, f: &dyn Fn(&mut ExecRecord)| {
            ts += 10;
            let mut rec: ExecRecord = serde_json::from_value(serde_json::json!({
                "v": 1, "ts_ms": ts, "kind": serde_json::to_value(kind).unwrap(),
            }))
            .unwrap();
            f(&mut rec);
            log.append(&rec).unwrap();
        };
        for i in 0..runs {
            let run = format!("run-{i}");
            push(ExecEventKind::RunStarted, &|r| r.run_id = Some(run.clone()));
            push(ExecEventKind::ToolCallStarted, &|r| {
                r.call_id = Some(format!("{run}-ok"));
                r.tool = Some(tool.into());
            });
            push(ExecEventKind::ToolCallFinished, &|r| {
                r.call_id = Some(format!("{run}-ok"));
                r.tool = Some(tool.into());
                r.outcome = Some("ok".into());
            });
            push(ExecEventKind::RunFinished, &|r| {
                r.run_id = Some(run.clone());
                r.outcome = Some("ok".into());
            });
        }
        for i in 0..tool_failures {
            push(ExecEventKind::ToolCallStarted, &|r| {
                r.call_id = Some(format!("fail-{i}"));
                r.tool = Some(tool.into());
            });
            push(ExecEventKind::ToolCallFinished, &|r| {
                r.call_id = Some(format!("fail-{i}"));
                r.tool = Some(tool.into());
                r.outcome = Some("blocked".into());
            });
        }
    }

    #[test]
    fn clean_trace_scores_100_no_cases() {
        let dir = tmp("clean");
        write_trace(&dir, 3, "read_file", 0);
        let score = score_at(&dir);
        assert_eq!(score.health, 100.0);
        assert!(score.cases.is_empty());
        assert_eq!(score.runs, 3);
    }

    #[test]
    fn tool_failures_penalize_per_run() {
        let dir = tmp("fail");
        // 2 failures over 2 runs = 1/run * weight 5 = health 95.
        write_trace(&dir, 2, "run_shell", 2);
        let score = score_at(&dir);
        assert_eq!(score.health, 95.0);
        assert_eq!(score.case_count("exec_log:tool:run_shell:failures"), 2);
    }

    #[test]
    fn longer_window_same_rate_same_health() {
        let small = tmp("small");
        write_trace(&small, 2, "run_shell", 2);
        let big = tmp("big");
        write_trace(&big, 20, "run_shell", 20);
        assert_eq!(score_at(&small).health, score_at(&big).health);
    }

    #[test]
    fn unfinished_run_is_heaviest_signal() {
        let dir = tmp("crash");
        write_trace(&dir, 1, "read_file", 0);
        let log = ExecLog::new(exec_log::log_path(&dir));
        let mut rec: ExecRecord = serde_json::from_value(serde_json::json!({
            "v": 1, "ts_ms": 9999,
            "kind": serde_json::to_value(ExecEventKind::RunStarted).unwrap(),
        }))
        .unwrap();
        rec.run_id = Some("run-crashed".into());
        log.append(&rec).unwrap();
        let score = score_at(&dir);
        assert_eq!(score.case_count("exec_log:unfinished_runs"), 1);
        // 2 runs started, 1 unfinished: 25 * 1/2 = 12.5 penalty.
        assert_eq!(score.health, 87.5);
    }

    #[test]
    fn fix_that_clears_signal_passes() {
        let base = tmp("base");
        write_trace(&base, 2, "run_shell", 4);
        let cand = tmp("cand");
        write_trace(&cand, 2, "run_shell", 0);
        let report = compare(score_at(&base), score_at(&cand));
        assert_eq!(report.verdict, EvalVerdict::Pass);
        assert!(report.health_delta > 0.0);
        assert_eq!(
            report.cleared_signals,
            vec!["exec_log:tool:run_shell:failures".to_string()]
        );
        assert!(report.new_signals.is_empty());
    }

    #[test]
    fn new_signal_fails_even_if_health_improves() {
        let base = tmp("base2");
        write_trace(&base, 2, "run_shell", 4);
        let cand = tmp("cand2");
        // run_shell fixed, but a different tool now fails once.
        write_trace(&cand, 2, "write_file", 1);
        let report = compare(score_at(&base), score_at(&cand));
        assert_eq!(report.verdict, EvalVerdict::Fail);
        assert_eq!(
            report.new_signals,
            vec!["exec_log:tool:write_file:failures".to_string()]
        );
    }

    #[test]
    fn regression_past_tolerance_fails() {
        let base = tmp("base3");
        write_trace(&base, 2, "run_shell", 0);
        let cand = tmp("cand3");
        write_trace(&cand, 2, "run_shell", 2);
        let report = compare(score_at(&base), score_at(&cand));
        assert_eq!(report.verdict, EvalVerdict::Fail);
        assert_eq!(
            report.worsened_signals,
            Vec::<String>::new(),
            "signal was absent in baseline, so it is new, not worsened"
        );
    }

    #[test]
    fn empty_window_is_inconclusive_never_pass() {
        let base = tmp("base4");
        write_trace(&base, 1, "read_file", 0);
        let empty = tmp("empty");
        let report = compare(score_at(&base), score_at(&empty));
        assert_eq!(report.verdict, EvalVerdict::Inconclusive);
        let report = compare(score_at(&empty), score_at(&base));
        assert_eq!(report.verdict, EvalVerdict::Inconclusive);
    }

    #[test]
    fn report_serializes_metadata_only() {
        let base = tmp("base5");
        write_trace(&base, 1, "run_shell", 1);
        let cand = tmp("cand5");
        write_trace(&cand, 1, "run_shell", 0);
        let json = serde_json::to_string(&compare(score_at(&base), score_at(&cand))).unwrap();
        assert!(json.contains("\"verdict\":\"pass\""));
        assert!(json.contains("exec_log:tool:run_shell:failures"));
    }
}
