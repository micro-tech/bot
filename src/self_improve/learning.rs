//! Learning intake + GUARD/Rook promotion (tasks 462-463).
//!
//! Best-of-three design (Cobble jr / Copilot / Grok, Dec 2026):
//! trajectory tips + failure rubrics extracted from exec-log signals
//! and assignment outcomes; lessons stored through MemDirector policy
//! (never the record_lesson bypass); Anchor gate — a lesson is trusted
//! only when replay comparison shows it cleared its signal without
//! regression; GUARD split of newly-broken vs never-solved; Rook
//! promotion via mess-hall assignment; stability check against
//! existing lessons/skills before promotion. Weights frozen, local.

use crate::memory::curated::CuratedMemory;
use crate::memory::policy::MemoryPolicy;
use crate::self_improve::eval_harness::{EvalReport, EvalScore, EvalVerdict, compare};
use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TipKind {
    Strategy,
    Recovery,
    Optimization,
}

/// Behavioural rubric extracted from a failure (Grok/RHE pattern).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Rubric {
    pub desired: String,
    pub context: String,
    pub constraints: String,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Lesson {
    pub signature: String,
    pub kind: TipKind,
    pub tip: String,
    pub rubric: Rubric,
    pub evidence: String,
}

/// One closed (or stale) mess-hall assignment outcome.
#[derive(Debug, Clone)]
pub struct AssignmentOutcome {
    pub owner: String,
    pub deliverable: String,
    pub report: Option<String>,
}

/// Extract lessons from an exec-log score + assignment outcomes.
/// Deterministic, metadata-only: signal keys and counts, no task text
/// beyond assignment deliverables the crew already posted.
pub fn extract_lessons(score: &EvalScore, outcomes: &[AssignmentOutcome]) -> Vec<Lesson> {
    let mut lessons = Vec::new();
    for case in &score.cases {
        let kind = if case.key.contains("unfinished") || case.key.contains("dangling") {
            TipKind::Recovery
        } else {
            TipKind::Strategy
        };
        lessons.push(Lesson {
            signature: case.key.clone(),
            kind,
            tip: format!(
                "Signal {} occurred {} time(s); check it first before repeating the same path.",
                case.key, case.count
            ),
            rubric: Rubric {
                desired: format!("{} does not recur", case.key),
                context: "self-improve cycle trace replay".into(),
                constraints: "evidence required; no promise-only fixes".into(),
            },
            evidence: format!("count={} penalty={:.1}", case.count, case.penalty),
        });
    }
    for o in outcomes {
        match &o.report {
            Some(report) if !report.trim().is_empty() => lessons.push(Lesson {
                signature: format!("assignment:{}", o.owner),
                kind: TipKind::Optimization,
                tip: format!(
                    "{} closed '{}' with evidence; reuse that check order.",
                    o.owner, o.deliverable
                ),
                rubric: Rubric {
                    desired: "assignments close with tool evidence".into(),
                    context: o.deliverable.clone(),
                    constraints: "REPORT with evidence, never promise-only".into(),
                },
                evidence: report.chars().take(200).collect(),
            }),
            _ => lessons.push(Lesson {
                signature: format!("assignment:{}:stale", o.owner),
                kind: TipKind::Recovery,
                tip: format!(
                    "{} did not report on '{}'; escalate or reassign smaller.",
                    o.owner, o.deliverable
                ),
                rubric: Rubric {
                    desired: "no stale assignments".into(),
                    context: o.deliverable.clone(),
                    constraints: "escalate after the room threshold".into(),
                },
                evidence: "no REPORT recorded".into(),
            }),
        }
    }
    lessons
}

/// Store a lesson through MemDirector policy into curated fast memory.
/// Returns the entry id. This replaces the record_lesson bypass.
pub fn store_lesson(mem: &mut CuratedMemory, lesson: &Lesson, now_ms: u64) -> Result<u64, String> {
    let cue = format!("lesson {}", lesson.signature);
    let implication = format!(
        "{:?}: {} Desired: {}. Constraints: {}. Evidence: {}",
        lesson.kind, lesson.tip, lesson.rubric.desired, lesson.rubric.constraints, lesson.evidence
    );
    let outcome = mem.write_fast_with(
        &cue,
        &implication,
        "self-improve",
        None,
        now_ms,
        "self-improve",
        "learning",
        MemoryPolicy::route(&cue),
    )?;
    Ok(outcome.entry_id)
}

/// Anchor gate: trusted only if candidate replay passes AND the
/// lesson's signal cleared (or health improved with no new signals).
/// Inconclusive replay never trusts a lesson.
pub fn anchor_trusted(lesson: &Lesson, baseline: EvalScore, candidate: EvalScore) -> bool {
    let report = compare(baseline, candidate);
    report.verdict == EvalVerdict::Pass
        && (report
            .cleared_signals
            .iter()
            .any(|s| s == &lesson.signature)
            || report.health_delta > 0.0)
}

/// GUARD split: newly-broken (candidate-only signals) ranked apart
/// from never-solved (present in both, worsened or unchanged).
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct GuardReport {
    pub newly_broken: Vec<String>,
    pub never_solved: Vec<String>,
    pub cleared: Vec<String>,
    /// Accept only when gains outweigh breakage and gate passes.
    pub accept: bool,
}

pub fn guard_report(report: &EvalReport) -> GuardReport {
    let base = report.baseline.signal_keys();
    let cand = report.candidate.signal_keys();
    let never_solved: Vec<String> = base.intersection(&cand).map(|k| (*k).to_string()).collect();
    GuardReport {
        accept: report.verdict == EvalVerdict::Pass
            && report.cleared_signals.len() > report.new_signals.len(),
        newly_broken: report.new_signals.clone(),
        never_solved,
        cleared: report.cleared_signals.clone(),
    }
}

/// Stability-plasticity check: a new lesson conflicts when an existing
/// lesson/skill covers the same signature with a different tip, or
/// negates it. Conflict blocks promotion until Rook resolves it.
pub fn stability_conflicts(lesson: &Lesson, existing: &[Lesson]) -> Vec<String> {
    existing
        .iter()
        .filter(|e| {
            e.signature == lesson.signature
                && (e.tip != lesson.tip
                    || e.tip.to_ascii_lowercase().contains("never")
                        != lesson.tip.to_ascii_lowercase().contains("never"))
        })
        .map(|e| e.signature.clone())
        .collect()
}

/// Mess-hall post proposing a lesson for Rook promotion. Rook assigns
/// verification; promotion happens only on REPORT evidence (463).
pub fn rook_promotion_post(lesson: &Lesson, guard: &GuardReport) -> String {
    format!(
        "LESSON PROPOSAL {} ({:?}): {} Evidence: {}. GUARD cleared={:?} newly_broken={:?} never_solved={:?} accept={}. \
         ASSIGN @Sentinel: verify lesson {} against current logs and REPORT with evidence before Rook promotes it.",
        lesson.signature,
        lesson.kind,
        lesson.tip,
        lesson.evidence,
        guard.cleared,
        guard.newly_broken,
        guard.never_solved,
        guard.accept,
        lesson.signature
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::self_improve::eval_harness::EvalCase;

    fn score(records: usize, cases: Vec<(&str, u64)>) -> EvalScore {
        let cases: Vec<EvalCase> = cases
            .into_iter()
            .map(|(k, c)| EvalCase {
                key: k.into(),
                count: c,
                penalty: c as f64 * 5.0,
            })
            .collect();
        let penalty: f64 = cases.iter().map(|c| c.penalty).sum();
        EvalScore {
            records,
            runs: 10,
            health: (100.0 - penalty).clamp(0.0, 100.0),
            cases,
        }
    }

    #[test]
    fn extract_tips_and_rubrics() {
        let s = score(20, vec![("exec_log:tool:run_shell:failures", 2)]);
        let lessons = extract_lessons(
            &s,
            &[AssignmentOutcome {
                owner: "Sentinel".into(),
                deliverable: "check logs".into(),
                report: Some("log 42 MB".into()),
            }],
        );
        assert_eq!(lessons.len(), 2);
        assert!(lessons[0].rubric.desired.contains("does not recur"));
        assert_eq!(lessons[1].kind, TipKind::Optimization);
    }

    #[test]
    fn anchor_requires_cleared_signal_and_pass() {
        let lesson =
            extract_lessons(&score(20, vec![("exec_log:tool:x:failures", 1)]), &[]).remove(0);
        assert!(anchor_trusted(
            &lesson,
            score(20, vec![("exec_log:tool:x:failures", 1)]),
            score(20, vec![])
        ));
        assert!(!anchor_trusted(
            &lesson,
            score(0, vec![]),
            score(20, vec![])
        ));
    }

    #[test]
    fn guard_splits_newly_broken_from_never_solved() {
        let report = compare(
            score(20, vec![("a", 1), ("b", 1)]),
            score(20, vec![("b", 1), ("c", 1)]),
        );
        let g = guard_report(&report);
        assert_eq!(g.newly_broken, vec!["c"]);
        assert_eq!(g.never_solved, vec!["b"]);
        assert_eq!(g.cleared, vec!["a"]);
        assert!(!g.accept);
    }

    #[test]
    fn stability_and_rook_post() {
        let lesson = extract_lessons(&score(20, vec![("sig", 1)]), &[]).remove(0);
        let mut other = lesson.clone();
        other.tip = "never do that".into();
        assert_eq!(stability_conflicts(&lesson, &[other]).len(), 1);
        let post = rook_promotion_post(
            &lesson,
            &GuardReport {
                newly_broken: vec![],
                never_solved: vec![],
                cleared: vec!["sig".into()],
                accept: true,
            },
        );
        assert!(post.contains("ASSIGN @Sentinel"));
        assert!(post.contains("LESSON PROPOSAL sig"));
    }

    #[test]
    fn store_lesson_through_memdirector() {
        let dir = std::env::temp_dir().join(format!("helix-learning-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut mem = CuratedMemory::load_from(&dir.join("curated.json"));
        let lesson = extract_lessons(&score(20, vec![("sig", 1)]), &[]).remove(0);
        let id = store_lesson(&mut mem, &lesson, 1_000).unwrap();
        assert!(id > 0);
        assert!(!mem.read("lesson sig", None, 5, 2_000).is_empty());
    }
}
