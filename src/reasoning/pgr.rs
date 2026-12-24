//! Probability-guided reasoning checkpoint (task 476).
//!
//! Adapted from the PGR idea discussed 2026-12-24: separate
//! *answer probability* (which candidate is most likely right) from
//! *path probability* (whether continuing this reasoning path is
//! likely to reach a correct, evidence-backed result), then stop,
//! continue, or switch paths at an intermediate checkpoint instead
//! of always spending the full test-time budget.
//!
//! Helix adaptation, deliberately no LoRA reader and no logits:
//! candidate beliefs from the local model (or deterministic
//! fallback) are normalized into a recognition readout, and path
//! probability is a deterministic estimate from top belief, margin
//! over the runner-up, signal load, open hypotheses, and recent
//! strategy outcomes. Pure functions; the CPU routine owns dispatch,
//! escalation, assignment, and metrics recording.

use crate::reasoning::cycle::HypothesisProposal;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PgrThresholds {
    pub stop_answer: f64,
    pub stop_path: f64,
    pub switch_path: f64,
}

impl Default for PgrThresholds {
    fn default() -> Self {
        Self {
            stop_answer: 0.65,
            stop_path: 0.70,
            switch_path: 0.35,
        }
    }
}

impl PgrThresholds {
    /// Clamp to sane ranges and keep switch below stop so a
    /// checkpoint can never both stop and switch.
    pub fn sanitized(self) -> Self {
        let stop_path = self.stop_path.clamp(0.50, 0.95);
        Self {
            stop_answer: self.stop_answer.clamp(0.50, 0.95),
            stop_path,
            switch_path: self.switch_path.clamp(0.05, stop_path - 0.05),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PgrDecision {
    /// Top candidate is recognized with enough confidence and the
    /// path looks sound: assign only it, spend no more tokens.
    Stop,
    /// Neither confident enough to stop nor weak enough to switch:
    /// proceed with the normal proposal cap.
    Continue,
    /// Current path is unlikely to land: escalate once (hard local
    /// backend) or fall back to deterministic signal-grounded path.
    Switch,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PgrCheckpoint {
    pub decision: PgrDecision,
    /// Normalized probability of the top candidate.
    pub answer_probability: f64,
    /// Estimated probability continuing this path succeeds.
    pub path_probability: f64,
    /// Index into the caller's proposal slice of the top candidate.
    pub top_index: usize,
    /// Estimated tokens not spent because the checkpoint stopped.
    pub tokens_saved_est: u64,
    pub reason: String,
}

/// Run one checkpoint over candidate proposals.
///
/// `remaining_tokens_est` is what continuing would still spend
/// (extra proposals / retries); it is credited as saved only on
/// Stop. Empty candidates switch paths (nothing to recognize).
pub fn checkpoint(
    proposals: &[HypothesisProposal],
    signal_count: usize,
    open_hypotheses: usize,
    recent_outcomes: &[String],
    remaining_tokens_est: u64,
    thresholds: PgrThresholds,
) -> PgrCheckpoint {
    let thresholds = thresholds.sanitized();
    if proposals.is_empty() {
        return PgrCheckpoint {
            decision: PgrDecision::Switch,
            answer_probability: 0.0,
            path_probability: 0.0,
            top_index: 0,
            tokens_saved_est: 0,
            reason: "no candidates to recognize".into(),
        };
    }
    let beliefs: Vec<f64> = proposals
        .iter()
        .map(|p| p.belief.clamp(0.01, 0.99))
        .collect();
    let total: f64 = beliefs.iter().sum();
    let (top_index, top_belief) = beliefs
        .iter()
        .enumerate()
        .max_by(|a, b| a.1.partial_cmp(b.1).unwrap())
        .map(|(i, b)| (i, *b))
        .unwrap();
    let runner_up = beliefs
        .iter()
        .enumerate()
        .filter(|(i, _)| *i != top_index)
        .map(|(_, b)| *b)
        .fold(0.0, f64::max);
    let answer_probability = top_belief / total;
    let margin = top_belief - runner_up;

    // Path estimate: strong, separated top candidate raises it;
    // signal load, already-open work, and a failing recent strategy
    // lower it. Coefficients keep a lone 0.5 fallback in Continue
    // territory and a 0.9-vs-0.2 readout in Stop territory.
    let strategy_failing = recent_outcomes.len() >= 3
        && recent_outcomes
            .iter()
            .rev()
            .take(3)
            .all(|o| o == "refuted" || o == "uncertain");
    let mut path = 0.10 + 0.45 * top_belief + 0.25 * margin + 0.20 * answer_probability
        - 0.03 * signal_count.saturating_sub(1) as f64
        - 0.05 * open_hypotheses as f64;
    if strategy_failing {
        path -= 0.15;
    }
    let path_probability = path.clamp(0.01, 0.99);

    let (decision, reason) = if answer_probability >= thresholds.stop_answer
        && path_probability >= thresholds.stop_path
    {
        (
            PgrDecision::Stop,
            "top candidate recognized, path sound".to_string(),
        )
    } else if path_probability <= thresholds.switch_path || top_belief < 0.35 {
        (
            PgrDecision::Switch,
            "path unlikely to reach evidence-backed result".to_string(),
        )
    } else {
        (
            PgrDecision::Continue,
            "uncertain, normal proposal cap applies".to_string(),
        )
    };
    PgrCheckpoint {
        decision,
        answer_probability,
        path_probability,
        top_index,
        tokens_saved_est: if decision == PgrDecision::Stop {
            remaining_tokens_est
        } else {
            0
        },
        reason,
    }
}

/// Sort proposals best-first so Stop/Continue truncation keeps the
/// recognized candidate, not whatever order the model emitted.
pub fn sort_by_belief(proposals: &mut [HypothesisProposal]) {
    proposals.sort_by(|a, b| b.belief.partial_cmp(&a.belief).unwrap());
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proposal(belief: f64) -> HypothesisProposal {
        HypothesisProposal {
            description: format!("h{belief}"),
            owner: "Sentinel".into(),
            check: "check".into(),
            belief,
        }
    }

    #[test]
    fn confident_separated_candidate_stops_and_saves() {
        let c = checkpoint(
            &[proposal(0.2), proposal(0.9), proposal(0.2)],
            1,
            0,
            &[],
            1200,
            PgrThresholds::default(),
        );
        assert_eq!(c.decision, PgrDecision::Stop);
        assert_eq!(c.top_index, 1);
        assert!(c.answer_probability >= 0.65);
        assert!(c.path_probability >= 0.70);
        assert_eq!(c.tokens_saved_est, 1200);
    }

    #[test]
    fn weak_path_switches_and_saves_nothing() {
        let outcomes = vec!["refuted".into(), "uncertain".into(), "refuted".into()];
        let c = checkpoint(
            &[proposal(0.3), proposal(0.28), proposal(0.25)],
            5,
            2,
            &outcomes,
            1200,
            PgrThresholds::default(),
        );
        assert_eq!(c.decision, PgrDecision::Switch);
        assert_eq!(c.tokens_saved_est, 0);
        assert_eq!(
            checkpoint(&[], 1, 0, &[], 10, PgrThresholds::default()).decision,
            PgrDecision::Switch
        );
    }

    #[test]
    fn middling_fallback_continues() {
        let c = checkpoint(
            &[proposal(0.5), proposal(0.5)],
            2,
            0,
            &[],
            800,
            PgrThresholds::default(),
        );
        assert_eq!(c.decision, PgrDecision::Continue);
        assert_eq!(c.tokens_saved_est, 0);
    }

    #[test]
    fn thresholds_sanitized_and_sort_best_first() {
        let t = PgrThresholds {
            stop_answer: 2.0,
            stop_path: 0.6,
            switch_path: 0.9,
        }
        .sanitized();
        assert_eq!(t.stop_answer, 0.95);
        assert!(t.switch_path < t.stop_path);
        let mut p = vec![proposal(0.2), proposal(0.9), proposal(0.5)];
        sort_by_belief(&mut p);
        assert_eq!(p[0].belief, 0.9);
        assert_eq!(p[2].belief, 0.2);
    }
}
