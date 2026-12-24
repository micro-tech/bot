//! Reliability compare + context audit (task 466, best-of-three
//! Dec 23): capable is not reliable. Same-task success vs failure
//! trajectories are diffed (RISE-style), context present at bad
//! decisions is audited for MemDirector retrieval, and proposals
//! carry an explicit prediction checked after the fact
//! (predict-then-test, AHE-style).

use serde::Serialize;
use std::collections::{HashMap, HashSet};

#[derive(Debug, Clone)]
pub struct Trajectory {
    pub task_key: String,
    pub success: bool,
    pub steps: Vec<String>,
    /// Context items present when decisions were made.
    pub context: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct ReliabilityReport {
    pub task_key: String,
    pub runs: usize,
    pub successes: usize,
    pub success_rate: f64,
    /// Solved at least once.
    pub capable: bool,
    /// Solved consistently: rate >= 0.8 over at least 3 runs.
    pub reliable: bool,
    /// Steps seen in successes but never failures, and vice versa.
    pub success_only_steps: Vec<String>,
    pub failure_only_steps: Vec<String>,
    /// Context present in failures but never successes: suspect
    /// retrieval, feed back to MemDirector as an audit note.
    pub suspect_context: Vec<String>,
}

fn set_diff(
    a: &[&Trajectory],
    b: &[&Trajectory],
    pick: fn(&Trajectory) -> &Vec<String>,
) -> Vec<String> {
    let in_b: HashSet<&str> = b
        .iter()
        .flat_map(|t| pick(t).iter().map(|s| s.as_str()))
        .collect();
    let mut out: Vec<String> = a
        .iter()
        .flat_map(|t| pick(t).iter())
        .filter(|s| !in_b.contains(s.as_str()))
        .cloned()
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn compare(task_key: &str, trajectories: &[Trajectory]) -> ReliabilityReport {
    let mine: Vec<&Trajectory> = trajectories
        .iter()
        .filter(|t| t.task_key == task_key)
        .collect();
    let wins: Vec<&Trajectory> = mine.iter().filter(|t| t.success).copied().collect();
    let losses: Vec<&Trajectory> = mine.iter().filter(|t| !t.success).copied().collect();
    let runs = mine.len();
    let successes = wins.len();
    let rate = if runs == 0 {
        0.0
    } else {
        successes as f64 / runs as f64
    };
    ReliabilityReport {
        task_key: task_key.to_string(),
        runs,
        successes,
        success_rate: rate,
        capable: successes > 0,
        reliable: runs >= 3 && rate >= 0.8,
        success_only_steps: set_diff(&wins, &losses, |t| &t.steps),
        failure_only_steps: set_diff(&losses, &wins, |t| &t.steps),
        suspect_context: set_diff(&losses, &wins, |t| &t.context),
    }
}

/// Group trajectories by task and report only capable-but-unreliable
/// tasks: the ones worth a reliability fix, not a capability fix.
pub fn unreliable_tasks(trajectories: &[Trajectory]) -> Vec<ReliabilityReport> {
    let mut keys: Vec<&str> = trajectories.iter().map(|t| t.task_key.as_str()).collect();
    keys.sort();
    keys.dedup();
    keys.iter()
        .map(|k| compare(k, trajectories))
        .filter(|r| r.capable && !r.reliable && r.runs >= 2)
        .collect()
}

/// Trajectories from exec-log records: subagent runs grouped by
/// task summary, terminal status as outcome, tool names as steps.
pub fn trajectories_from_exec(records: &[crate::exec_log::ExecRecord]) -> Vec<Trajectory> {
    let mut by_run: HashMap<String, Trajectory> = HashMap::new();
    for r in records {
        let Some(run) = &r.run_id else { continue };
        let t = by_run.entry(run.clone()).or_insert_with(|| Trajectory {
            task_key: String::new(),
            success: false,
            steps: Vec::new(),
            context: Vec::new(),
        });
        if let Some(summary) = &r.task_summary {
            t.task_key = summary.clone();
        }
        if let Some(tool) = &r.tool {
            t.steps.push(tool.clone());
        }
        if let Some(status) = &r.status {
            t.success = matches!(status.as_str(), "done" | "completed" | "success" | "ok");
        }
        if let Some(label) = &r.label {
            t.context.push(label.clone());
        }
    }
    by_run
        .into_values()
        .filter(|t| !t.task_key.is_empty())
        .collect()
}

/// MemDirector audit note for suspect context, or None when clean.
pub fn context_audit_note(report: &ReliabilityReport) -> Option<String> {
    if report.suspect_context.is_empty() {
        return None;
    }
    Some(format!(
        "context audit {}: present in failures, never successes: {} — check retrieval before trusting",
        report.task_key,
        report.suspect_context.join(", ")
    ))
}

/// Predict-then-test: explicit prediction vs observed outcome.
/// Returns Some(true/false) when both present, None when the
/// proposal carried no prediction (itself a finding).
pub fn prediction_held(prediction: Option<&str>, outcome: &str) -> Option<bool> {
    let p = prediction?.trim();
    if p.is_empty() {
        return None;
    }
    let words: HashSet<String> = p
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 3)
        .map(str::to_string)
        .collect();
    if words.is_empty() {
        return None;
    }
    let outcome_lower = outcome.to_lowercase();
    let hits = words
        .iter()
        .filter(|w| outcome_lower.contains(w.as_str()))
        .count();
    Some(hits * 2 >= words.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn traj(success: bool, steps: &[&str], context: &[&str]) -> Trajectory {
        Trajectory {
            task_key: "fix-log".into(),
            success,
            steps: steps.iter().map(|s| s.to_string()).collect(),
            context: context.iter().map(|s| s.to_string()).collect(),
        }
    }

    #[test]
    fn capable_but_not_reliable_diff() {
        let ts = vec![
            traj(true, &["measure", "rotate"], &["log-policy"]),
            traj(
                false,
                &["measure", "restart"],
                &["log-policy", "stale-note"],
            ),
            traj(false, &["restart"], &["stale-note"]),
        ];
        let r = compare("fix-log", &ts);
        assert!(r.capable);
        assert!(!r.reliable);
        assert_eq!(r.success_only_steps, vec!["rotate"]);
        assert_eq!(r.failure_only_steps, vec!["restart"]);
        assert_eq!(r.suspect_context, vec!["stale-note"]);
        assert!(context_audit_note(&r).unwrap().contains("stale-note"));
        assert_eq!(unreliable_tasks(&ts).len(), 1);
    }

    #[test]
    fn reliable_needs_rate_and_runs() {
        let ts: Vec<Trajectory> = (0..4).map(|_| traj(true, &["a"], &[])).collect();
        let r = compare("fix-log", &ts);
        assert!(r.reliable);
        assert!(unreliable_tasks(&ts).is_empty());
        assert!(context_audit_note(&r).is_none());
    }

    #[test]
    fn prediction_checked() {
        assert_eq!(
            prediction_held(
                Some("rotation stops log growth"),
                "rotation enabled, growth stopped"
            ),
            Some(true)
        );
        assert_eq!(
            prediction_held(Some("rotation stops log growth"), "disk still full"),
            Some(false)
        );
        assert_eq!(prediction_held(None, "anything"), None);
    }
}
