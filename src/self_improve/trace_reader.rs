//! Self-improve trace reader over the durable execution log.
//!
//! The loop's other signals are counts (metrics ledger) and error
//! lines. The exec log adds execution evidence: which tools fail or
//! get blocked, how long they take, which sub-agents die, and what
//! was left unfinished by a crash. This module folds the JSONL tail
//! into a metadata-only summary and derives R3 trace keys from it,
//! so a proposal can cite e.g. `exec_log:tool:run_shell:failures`
//! as its trace and intake accepts it exactly like a ledger metric
//! key (`errors:<path>`, `routine:<id>:failed`).
//!
//! Metadata-only, same as the ledger: names, counts, durations —
//! never arg values, results, or task text. The summary is safe to
//! embed in a status snapshot or a worker brief.

use crate::exec_log::{self, ExecEventKind, ReadOutcome};
use serde::Serialize;
use std::collections::BTreeMap;
use std::path::Path;

/// Per-tool execution stats folded from tool call records.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct ToolTraceStats {
    /// tool_call_started count.
    pub calls: u64,
    /// Finished with a non-ok outcome (blocked, unknown_tool, ...).
    pub failures: u64,
    /// Started, never finished (crash suspect).
    pub dangling: u64,
    pub total_duration_ms: u64,
    pub max_duration_ms: u64,
    pub total_result_bytes: u64,
}

/// Folded view of one exec-log tail window.
#[derive(Debug, Clone, Default, Serialize, PartialEq)]
pub struct TraceSummary {
    pub records: usize,
    pub corrupt_lines: usize,
    pub truncated_head: bool,
    pub first_ts_ms: Option<u64>,
    pub last_ts_ms: Option<u64>,
    pub runs_started: u64,
    pub runs_finished: u64,
    /// Started, never finished (crash-resume scan).
    pub runs_unfinished: usize,
    pub steps: u64,
    pub tools: BTreeMap<String, ToolTraceStats>,
    pub subagents_spawned: u64,
    /// Terminal status -> count ("done", "failed", "timed_out").
    pub subagents_by_status: BTreeMap<String, u64>,
    /// Spawned, never finished.
    pub subagents_unfinished: usize,
    /// Tool calls started, never finished.
    pub dangling_tool_calls: usize,
}

/// Fold parsed records into a summary. Pure.
pub fn summarize(read: &ReadOutcome) -> TraceSummary {
    let mut s = TraceSummary {
        records: read.records.len(),
        corrupt_lines: read.corrupt_lines,
        truncated_head: read.truncated_head,
        ..Default::default()
    };
    // call_id -> tool name, to attribute dangling calls per tool.
    let mut open_calls: BTreeMap<String, String> = BTreeMap::new();

    for rec in &read.records {
        s.first_ts_ms = Some(s.first_ts_ms.map_or(rec.ts_ms, |t| t.min(rec.ts_ms)));
        s.last_ts_ms = Some(s.last_ts_ms.map_or(rec.ts_ms, |t| t.max(rec.ts_ms)));
        match rec.kind {
            ExecEventKind::RunStarted => s.runs_started += 1,
            ExecEventKind::RunFinished => s.runs_finished += 1,
            ExecEventKind::Step => s.steps += 1,
            ExecEventKind::ToolCallStarted => {
                let tool = rec.tool.clone().unwrap_or_else(|| "(unknown)".into());
                s.tools.entry(tool.clone()).or_default().calls += 1;
                if let Some(call_id) = &rec.call_id {
                    open_calls.insert(call_id.clone(), tool);
                }
            }
            ExecEventKind::ToolCallFinished => {
                if let Some(call_id) = &rec.call_id {
                    open_calls.remove(call_id);
                }
                let tool = rec.tool.clone().unwrap_or_else(|| "(unknown)".into());
                let stats = s.tools.entry(tool).or_default();
                if rec.outcome.as_deref() != Some("ok") {
                    stats.failures += 1;
                }
                let dur = rec.duration_ms.unwrap_or(0);
                stats.total_duration_ms += dur;
                stats.max_duration_ms = stats.max_duration_ms.max(dur);
                stats.total_result_bytes += rec.result_bytes.unwrap_or(0) as u64;
            }
            ExecEventKind::SubagentSpawned => s.subagents_spawned += 1,
            ExecEventKind::SubagentFinished => {
                let status = rec.status.clone().unwrap_or_else(|| "(unknown)".into());
                *s.subagents_by_status.entry(status).or_insert(0) += 1;
            }
            ExecEventKind::Unknown => {}
        }
    }

    for tool in open_calls.values() {
        s.tools.entry(tool.clone()).or_default().dangling += 1;
    }
    let scan = exec_log::scan_unfinished(read);
    s.runs_unfinished = scan.runs.len();
    s.subagents_unfinished = scan.subagents.len();
    s.dangling_tool_calls = scan.dangling_tool_calls.len();
    s
}

/// Read the exec log under a runtime dir and summarize it. Missing
/// log (loop enabled before first tracked run) reads as an empty
/// summary, not an error.
pub fn summarize_at(rt_dir: &Path) -> TraceSummary {
    summarize(&exec_log::read_records(&exec_log::log_path(rt_dir)))
}

/// R3 trace keys this summary justifies. Only nonzero signals emit
/// a key — a clean log adds nothing to intake's accepted set, so a
/// proposal cannot cite a failure that did not happen.
pub fn trace_keys(summary: &TraceSummary) -> Vec<String> {
    let mut keys = Vec::new();
    for (tool, stats) in &summary.tools {
        if stats.failures > 0 {
            keys.push(format!("exec_log:tool:{tool}:failures"));
        }
        if stats.dangling > 0 {
            keys.push(format!("exec_log:tool:{tool}:dangling"));
        }
    }
    if summary.runs_unfinished > 0 {
        keys.push("exec_log:unfinished_runs".to_string());
    }
    if summary.subagents_unfinished > 0 {
        keys.push("exec_log:unfinished_subagents".to_string());
    }
    if summary.dangling_tool_calls > 0 {
        keys.push("exec_log:dangling_tool_calls".to_string());
    }
    let failed_subagents: u64 = summary
        .subagents_by_status
        .iter()
        .filter(|(status, _)| status.as_str() != "done")
        .map(|(_, n)| *n)
        .sum();
    if failed_subagents > 0 {
        keys.push("exec_log:subagent_failures".to_string());
    }
    if summary.corrupt_lines > 0 {
        keys.push("exec_log:corrupt_lines".to_string());
    }
    keys
}

/// Extend an R3 trace index with exec-log keys from a runtime dir.
/// Called by worker intake next to `trace_index_from_ledger`.
pub fn extend_trace_index(index: &mut crate::self_improve::worker::TraceIndex, rt_dir: &Path) {
    let summary = summarize_at(rt_dir);
    for key in trace_keys(&summary) {
        if !index.metric_keys.contains(&key) {
            index.metric_keys.push(key);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::exec_log::{ExecLog, ExecRecord};

    fn tmp(tag: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("helix-trace-reader-{tag}-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_fixture(dir: &Path) {
        let log = ExecLog::new(exec_log::log_path(dir));
        let push = |kind: ExecEventKind, ts: u64, f: &dyn Fn(&mut ExecRecord)| {
            // Build via JSON round-trip so the test does not depend
            // on ExecRecord field construction details.
            let mut rec: ExecRecord = serde_json::from_value(serde_json::json!({
                "v": 1, "ts_ms": ts, "kind": serde_json::to_value(kind).unwrap(),
            }))
            .unwrap();
            f(&mut rec);
            log.append(&rec).unwrap();
        };
        push(ExecEventKind::RunStarted, 100, &|r| {
            r.run_id = Some("run-1".into());
        });
        push(ExecEventKind::Step, 110, &|r| {
            r.run_id = Some("run-1".into());
            r.step = Some(0);
        });
        push(ExecEventKind::ToolCallStarted, 120, &|r| {
            r.tool = Some("run_shell".into());
            r.call_id = Some("c1".into());
        });
        push(ExecEventKind::ToolCallFinished, 220, &|r| {
            r.tool = Some("run_shell".into());
            r.call_id = Some("c1".into());
            r.outcome = Some("blocked".into());
            r.duration_ms = Some(100);
            r.result_bytes = Some(30);
        });
        push(ExecEventKind::ToolCallStarted, 230, &|r| {
            r.tool = Some("read_note".into());
            r.call_id = Some("c2".into());
        });
        // c2 never finishes; run-1 never finishes; sub-1 never finishes.
        push(ExecEventKind::SubagentSpawned, 240, &|r| {
            r.subagent_id = Some("sub-1".into());
            r.backend = Some("gemini".into());
        });
        push(ExecEventKind::SubagentSpawned, 250, &|r| {
            r.subagent_id = Some("sub-2".into());
        });
        push(ExecEventKind::SubagentFinished, 260, &|r| {
            r.subagent_id = Some("sub-2".into());
            r.status = Some("failed".into());
        });
    }

    #[test]
    fn summarize_folds_tools_runs_and_subagents() {
        let dir = tmp("fold");
        write_fixture(&dir);
        let s = summarize_at(&dir);
        assert_eq!(s.records, 8);
        assert_eq!(s.runs_started, 1);
        assert_eq!(s.runs_finished, 0);
        assert_eq!(s.runs_unfinished, 1);
        assert_eq!(s.steps, 1);
        assert_eq!(s.tools["run_shell"].calls, 1);
        assert_eq!(s.tools["run_shell"].failures, 1);
        assert_eq!(s.tools["run_shell"].max_duration_ms, 100);
        assert_eq!(s.tools["read_note"].dangling, 1);
        assert_eq!(s.dangling_tool_calls, 1);
        assert_eq!(s.subagents_spawned, 2);
        assert_eq!(s.subagents_by_status["failed"], 1);
        assert_eq!(s.subagents_unfinished, 1);
        assert_eq!(s.first_ts_ms, Some(100));
        assert_eq!(s.last_ts_ms, Some(260));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn trace_keys_only_for_nonzero_signals() {
        let dir = tmp("keys");
        write_fixture(&dir);
        let keys = trace_keys(&summarize_at(&dir));
        assert!(keys.contains(&"exec_log:tool:run_shell:failures".to_string()));
        assert!(keys.contains(&"exec_log:tool:read_note:dangling".to_string()));
        assert!(keys.contains(&"exec_log:unfinished_runs".to_string()));
        assert!(keys.contains(&"exec_log:unfinished_subagents".to_string()));
        assert!(keys.contains(&"exec_log:dangling_tool_calls".to_string()));
        assert!(keys.contains(&"exec_log:subagent_failures".to_string()));
        assert!(!keys.contains(&"exec_log:corrupt_lines".to_string()));
        // No failure key for a tool that only dangled.
        assert!(!keys.contains(&"exec_log:tool:read_note:failures".to_string()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_log_is_empty_summary_and_no_keys() {
        let dir = tmp("missing");
        let s = summarize_at(&dir);
        assert_eq!(s.records, 0);
        assert!(trace_keys(&s).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extend_trace_index_makes_exec_log_trace_intakeable() {
        let dir = tmp("intake");
        write_fixture(&dir);
        let mut index = crate::self_improve::worker::TraceIndex {
            metric_keys: Vec::new(),
            known_test_names: Vec::new(),
        };
        // Before extension the trace is hearsay-shaped and rejected.
        assert!(
            crate::self_improve::worker::validate_trace("exec_log:tool:run_shell:failures", &index)
                .is_err()
        );
        extend_trace_index(&mut index, &dir);
        assert!(
            crate::self_improve::worker::validate_trace("exec_log:tool:run_shell:failures", &index)
                .is_ok()
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
