//! ReasoningEngine implementation (Tasks 68-74)
//!
//! Core reasoning engine that manages state, integrates with Bayesian reasoning,
//! memory, and skill arbitration, supports self-correction, and provides observability.

use crate::bus::Bus;
use crate::reasoning::state::{Hypothesis, Plan, PlanStep, ReasoningPhase, ReasoningState};
use anyhow::Result;
use std::sync::Arc;
use tokio::sync::RwLock;
use tracing::{debug, info, warn};
use uuid::Uuid;

/// Main reasoning engine
pub struct ReasoningEngine {
    state: Arc<RwLock<ReasoningState>>,
    bus: Bus,
    /// Maximum self-correction cycles before giving up
    max_correction_cycles: u32,
}

impl ReasoningEngine {
    pub fn new(goal: impl Into<String>, bus: Bus) -> Self {
        let state = ReasoningState::new(goal);
        Self {
            state: Arc::new(RwLock::new(state)),
            bus,
            max_correction_cycles: 3,
        }
    }

    /// Get current state snapshot
    pub async fn get_state(&self) -> ReasoningState {
        self.state.read().await.clone()
    }

    /// Start the reasoning process
    pub async fn start(&self) -> Result<()> {
        let mut state = self.state.write().await;
        state
            .transition(ReasoningPhase::ExpandOptions)
            .map_err(|e| anyhow::anyhow!(e))?;
        info!(correlation_id = %state.correlation_id, goal = %state.goal, "Reasoning started");
        let _ = self.bus.publish(crate::bus::Message {
            to: "web_interface".to_string(),
            from: "reasoning".to_string(),
            data: serde_json::json!({ "type": "reasoning_started", "goal": state.goal })
                .to_string(),
            timestamp: crate::utils::now_ms(),
        });

        // Task 74: Emit observability event
        crate::reasoning::observability::ReasoningObserver::log_event(
            &state,
            "reasoning_started",
            None,
        );

        Ok(())
    }

    /// Add a hypothesis with initial belief
    pub async fn propose_hypothesis(&self, description: impl Into<String>) -> Uuid {
        let mut state = self.state.write().await;
        let hyp = Hypothesis::new(description);
        let id = hyp.id;
        state.add_hypothesis(hyp);
        debug!(correlation_id = %state.correlation_id, hyp_id = %id, "Hypothesis proposed");

        crate::reasoning::observability::ReasoningObserver::log_event(
            &state,
            "hypothesis_proposed",
            Some(serde_json::json!({ "hyp_id": id.to_string() })),
        );

        id
    }

    /// Add a cycle proposal with owner/check/initial belief (458).
    pub async fn propose_proposal(
        &self,
        proposal: &crate::reasoning::cycle::HypothesisProposal,
    ) -> Uuid {
        let mut state = self.state.write().await;
        // Dedupe: same description still open -> reuse, no pile-up.
        if let Some(existing) = state
            .hypotheses
            .iter()
            .find(|h| h.description == proposal.description && h.status == "open")
        {
            return existing.id;
        }
        let mut hyp = Hypothesis::new(&proposal.description);
        hyp.belief = proposal.belief;
        hyp.owner = proposal.owner.clone();
        hyp.check = proposal.check.clone();
        let id = hyp.id;
        state.add_hypothesis(hyp);
        id
    }

    /// Link a hypothesis to its mess-hall assignment id.
    pub async fn link_assignment(&self, hyp_id: Uuid, assignment_id: u64) {
        let mut state = self.state.write().await;
        if let Some(hyp) = state.hypotheses.iter_mut().find(|h| h.id == hyp_id) {
            hyp.assignment_id = Some(assignment_id);
        }
    }

    /// Update belief for a hypothesis based on evidence
    pub async fn update_belief(
        &self,
        hyp_id: Uuid,
        evidence: impl Into<String>,
        is_supporting: bool,
    ) {
        let mut state = self.state.write().await;
        let evidence_str = evidence.into();
        if let Some(hyp) = state.hypotheses.iter_mut().find(|h| h.id == hyp_id) {
            hyp.record_evidence(&evidence_str, is_supporting);
            hyp.status = match crate::reasoning::cycle::verdict(hyp.belief) {
                crate::reasoning::cycle::Verdict::Confirmed => "confirmed".into(),
                crate::reasoning::cycle::Verdict::Refuted => "refuted".into(),
                crate::reasoning::cycle::Verdict::Uncertain => "uncertain".into(),
            };
            let belief = hyp.belief;
            debug!(
                correlation_id = %state.correlation_id,
                hyp_id = %hyp_id,
                belief = belief,
                "Belief updated"
            );
        }
    }

    /// Create a plan from current hypotheses
    pub async fn create_plan(&self) -> Result<Uuid> {
        let mut state = self.state.write().await;
        if state.phase == ReasoningPhase::ExpandOptions {
            state
                .transition(ReasoningPhase::CommitPlan)
                .map_err(|e| anyhow::anyhow!(e))?;
        }

        let mut plan = Plan::new(&state.goal);
        // One step per open hypothesis: the owner check that becomes
        // a Rook mess-hall assignment (task 458, no placeholders).
        let open: Vec<_> = state
            .hypotheses
            .iter()
            .filter(|h| h.status == "open" || h.status == "uncertain")
            .collect();
        if let Some(best) = open
            .iter()
            .max_by(|a, b| a.belief.partial_cmp(&b.belief).unwrap())
        {
            plan.confidence = best.belief;
        }
        for hyp in open {
            let check = if hyp.check.is_empty() {
                format!("Investigate: {}", hyp.description)
            } else {
                hyp.check.clone()
            };
            let mut step = PlanStep::new(check, "mess_hall_assignment");
            step.params = serde_json::json!({
                "hypothesis_id": hyp.id.to_string(),
                "owner": hyp.owner,
            });
            plan.add_step(step);
        }

        let plan_id = plan.id;
        state.current_plan = Some(plan);
        info!(correlation_id = %state.correlation_id, plan_id = %plan_id, "Plan committed");

        crate::reasoning::observability::ReasoningObserver::log_event(
            &state,
            "plan_committed",
            Some(serde_json::json!({ "plan_id": plan_id.to_string() })),
        );

        Ok(plan_id)
    }

    /// Execute the next step of the current plan
    pub async fn execute_next_step(&self) -> Result<bool> {
        let mut state = self.state.write().await;

        if state.current_plan.is_none() {
            return Err(anyhow::anyhow!("No plan to execute"));
        }

        state
            .transition(ReasoningPhase::ExecuteStep)
            .map_err(|e| anyhow::anyhow!(e))?;

        let is_complete = {
            let plan = state.current_plan.as_ref().unwrap();
            plan.is_complete()
        };

        if is_complete {
            state
                .transition(ReasoningPhase::Completed)
                .map_err(|e| anyhow::anyhow!(e))?;
            info!(correlation_id = %state.correlation_id, "Plan completed");
            return Ok(false);
        }

        {
            let plan = state.current_plan.as_ref().unwrap();
            if let Some(step) = plan.current_step() {
                debug!(
                    correlation_id = %state.correlation_id,
                    step = %step.description,
                    "Executing plan step"
                );
            }
        }

        // Advance to next step
        if let Some(plan) = state.current_plan.as_mut() {
            plan.advance();
        }
        Ok(true)
    }

    /// Trigger self-correction when evidence contradicts assumptions
    pub async fn trigger_self_correction(&self, reason: impl Into<String>) -> Result<()> {
        let mut state = self.state.write().await;

        if state.correction_cycles >= self.max_correction_cycles {
            warn!(
                correlation_id = %state.correlation_id,
                cycles = state.correction_cycles,
                "Max correction cycles reached, failing"
            );
            state
                .transition(ReasoningPhase::Failed)
                .map_err(|e| anyhow::anyhow!(e))?;
            return Err(anyhow::anyhow!("Max self-correction cycles exceeded"));
        }

        state.correction_cycles += 1;
        state
            .transition(ReasoningPhase::SelfCorrect)
            .map_err(|e| anyhow::anyhow!(e))?;

        let reason_str = reason.into();
        info!(
            correlation_id = %state.correlation_id,
            reason = %reason_str,
            cycle = state.correction_cycles,
            "Self-correction triggered"
        );

        // Use the SelfCorrectionLoop logger (was unused)
        let correction_loop =
            crate::reasoning::self_correction::SelfCorrectionLoop::new(self.max_correction_cycles);
        correction_loop.log_correction(&state.correlation_id, state.correction_cycles, &reason_str);

        // Transition back to revision
        state
            .transition(ReasoningPhase::RevisePlan)
            .map_err(|e| anyhow::anyhow!(e))?;
        Ok(())
    }

    pub async fn stamp(&self, which: &str, now_ms: u64) {
        let mut state = self.state.write().await;
        match which {
            "cycle" => state.last_cycle_ms = Some(now_ms),
            "metrics" => state.last_metrics_ms = Some(now_ms),
            "health" => state.last_health_ms = Some(now_ms),
            _ => {}
        }
    }

    /// Memory hygiene + long-horizon outcome log (task 458):
    /// closed hypotheses capped, processed reports capped.
    pub async fn record_outcome(&self, outcome: &str) {
        let mut state = self.state.write().await;
        state.recent_outcomes.push(outcome.to_string());
        let excess = state.recent_outcomes.len().saturating_sub(20);
        state.recent_outcomes.drain(..excess);
        let excess = state.processed_reports.len().saturating_sub(200);
        state.processed_reports.drain(..excess);
        let closed = state
            .hypotheses
            .iter()
            .filter(|h| h.status == "confirmed" || h.status == "refuted")
            .count();
        if closed > 20 {
            let mut to_drop = closed - 20;
            state.hypotheses.retain(|h| {
                if to_drop > 0 && (h.status == "confirmed" || h.status == "refuted") {
                    to_drop -= 1;
                    false
                } else {
                    true
                }
            });
        }
    }

    pub async fn set_signature(&self, hyp_id: Uuid, signature: String) {
        let mut state = self.state.write().await;
        if let Some(h) = state.hypotheses.iter_mut().find(|h| h.id == hyp_id) {
            h.signature = signature;
        }
    }

    pub async fn add_reuse_hits(&self, hits: u64) {
        self.state.write().await.metrics.reuse_hits += hits;
    }

    /// Record one PGR checkpoint decision + estimated savings.
    pub async fn record_pgr(&self, checkpoint: &crate::reasoning::pgr::PgrCheckpoint) {
        use crate::reasoning::pgr::PgrDecision;
        let mut state = self.state.write().await;
        state.metrics.pgr_checkpoints += 1;
        match checkpoint.decision {
            PgrDecision::Stop => state.metrics.pgr_stops += 1,
            PgrDecision::Continue => state.metrics.pgr_continues += 1,
            PgrDecision::Switch => state.metrics.pgr_switches += 1,
        }
        state.metrics.pgr_tokens_saved_est += checkpoint.tokens_saved_est;
        state.metrics.harness_version = crate::reasoning::cycle::HARNESS_VERSION;
    }

    pub async fn record_cycle_cost(&self, now_ms: u64, tokens_est: u64) {
        let mut state = self.state.write().await;
        let day = now_ms / 86_400_000;
        if state.cap_day != day {
            state.cap_day = day;
            state.cycles_today = 0;
            state.tokens_today = 0;
        }
        state.cycles_today += 1;
        state.tokens_today += tokens_est;
        state.metrics.cycles += 1;
        state.metrics.tokens_est += tokens_est;
        state.metrics.harness_version = crate::reasoning::cycle::HARNESS_VERSION;
    }

    /// Cache confirmed/refuted; uncertain invalidates (new evidence
    /// must re-reason, never reuse a stale maybe).
    pub async fn cache_decision(&self, signature: &str, verdict: crate::reasoning::cycle::Verdict) {
        if signature.is_empty() {
            return;
        }
        let mut state = self.state.write().await;
        match verdict {
            crate::reasoning::cycle::Verdict::Confirmed => {
                state.metrics.confirmed += 1;
                state
                    .decision_cache
                    .insert(signature.to_string(), "confirmed".into());
            }
            crate::reasoning::cycle::Verdict::Refuted => {
                state.metrics.refuted += 1;
                state
                    .decision_cache
                    .insert(signature.to_string(), "refuted".into());
            }
            crate::reasoning::cycle::Verdict::Uncertain => {
                state.metrics.uncertain += 1;
                state.decision_cache.remove(signature);
            }
        }
        if state.decision_cache.len() > 200 {
            state.decision_cache.clear();
        }
    }

    pub async fn mark_report_processed(&self, message_id: u64) {
        let mut state = self.state.write().await;
        if !state.processed_reports.contains(&message_id) {
            state.processed_reports.push(message_id);
        }
    }

    /// Record a memory reference for this reasoning session
    pub async fn link_memory(&self, key: impl Into<String>) {
        let mut state = self.state.write().await;
        state.add_memory_ref(key);
        debug!(correlation_id = %state.correlation_id, "Memory linked");
    }

    /// Get correlation ID for observability
    pub async fn correlation_id(&self) -> String {
        self.state.read().await.correlation_id.clone()
    }

    /// Visualize current beliefs as Mermaid diagram (uses MemoryManager::visualize_beliefs)
    pub async fn visualize_beliefs(&self) -> String {
        let state = self.state.read().await;
        let mut out = String::from("graph TD;\n    goal[Reasoning goal];\n");
        for (i, h) in state.hypotheses.iter().enumerate() {
            let label: String = h
                .description
                .chars()
                .filter(|c| c.is_alphanumeric() || *c == ' ')
                .take(60)
                .collect();
            out.push_str(&format!(
                "    goal --> h{i}[{label} belief {:.2} {}];\n",
                h.belief, h.status
            ));
        }
        out
    }

    /// Get a redacted summary of current reasoning state
    pub async fn reasoning_summary(&self) -> serde_json::Value {
        let state = self.state.read().await;
        crate::reasoning::observability::ReasoningObserver::summary(&state)
    }

    /// Get a detailed trace (for debug mode)
    pub async fn reasoning_trace(&self) -> serde_json::Value {
        let state = self.state.read().await;
        crate::reasoning::observability::ReasoningObserver::detailed_trace(&state)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reasoning::cycle::HypothesisProposal;

    #[tokio::test]
    async fn proposal_assignment_evidence_belief_flow() {
        let engine = ReasoningEngine::new("goal", Bus::new());
        engine.start().await.unwrap();
        let proposal = HypothesisProposal {
            description: "error log growing".into(),
            owner: "Sentinel".into(),
            check: "read error log tail".into(),
            belief: 0.5,
        };
        let id = engine.propose_proposal(&proposal).await;
        // Dedupe open hypothesis.
        assert_eq!(engine.propose_proposal(&proposal).await, id);
        engine.link_assignment(id, 7).await;
        engine
            .update_belief(id, "found 12 timeout errors", true)
            .await;
        let state = engine.get_state().await;
        let hyp = &state.hypotheses[0];
        assert_eq!(hyp.assignment_id, Some(7));
        assert!(hyp.belief > 0.75, "belief {}", hyp.belief);
        assert_eq!(hyp.status, "confirmed");
        assert_eq!(hyp.supporting_evidence[0], "found 12 timeout errors");
        assert!(
            engine
                .visualize_beliefs()
                .await
                .contains("error log growing")
        );
    }
}
