use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, Default)]
pub struct ReasoningConfig {
    pub enabled: Option<bool>,
    pub default_goal: Option<String>,
    pub cycle_interval_ticks: Option<u64>,
    pub metrics_interval_ticks: Option<u64>,
    pub health_check_interval_ticks: Option<u64>,
    /// Local backend name for hypothesis generation (task 458).
    /// Reasoning reads error logs and memory signals, so it is
    /// local-only by construction: the routine pins local_only and
    /// this only chooses WHICH local backend.
    pub backend: Option<String>,
    /// Adaptive effort (task 458): backend for hard cycles. Still
    /// local-only; stronger LOCAL model, never cloud/auto.
    pub hard_backend: Option<String>,
    /// Retry bound for unparseable local-model replies.
    pub max_retries: Option<u64>,
    /// Context cap: max chars of signals fed to the model.
    pub context_cap_chars: Option<u64>,
    /// Independent verifier before a hypothesis closes.
    pub verifier_enabled: Option<bool>,
    /// Hard iteration cap: max reasoning cycles per day.
    pub max_cycles_per_day: Option<u64>,
    /// Hard cost cap: estimated prompt tokens per day.
    pub max_tokens_per_day: Option<u64>,
    /// Termination correctness: lifetime cycle cap, 0 = mission
    /// condition only.
    pub max_cycles_total: Option<u64>,
    /// PGR checkpoint (task 476): answer/path probability gate.
    pub pgr_enabled: Option<bool>,
    pub pgr_stop_answer: Option<f64>,
    pub pgr_stop_path: Option<f64>,
    pub pgr_switch_path: Option<f64>,
}

impl ReasoningConfig {
    /// Load the `[reasoning]` section from a full TOML string.
    /// Fallbacks are logged (task 265) via `config::load_section`.
    pub fn load_from_toml(toml_str: &str) -> Self {
        super::load_section(toml_str, "[reasoning]", |v| v.get("reasoning").cloned())
    }

    pub fn is_enabled(&self) -> bool {
        self.enabled.unwrap_or(true)
    }

    pub fn default_goal(&self) -> String {
        self.default_goal
            .clone()
            .unwrap_or_else(|| "Improve agent reliability, safety, and self-correction".to_string())
    }

    pub fn cycle_interval(&self) -> u64 {
        self.cycle_interval_ticks.unwrap_or(20).max(1)
    }

    pub fn metrics_interval(&self) -> u64 {
        self.metrics_interval_ticks.unwrap_or(40).max(1)
    }

    pub fn health_check_interval(&self) -> u64 {
        self.health_check_interval_ticks.unwrap_or(100).max(1)
    }
}

impl ReasoningConfig {
    pub fn hard_backend(&self) -> String {
        self.hard_backend
            .clone()
            .filter(|b| !b.trim().is_empty())
            .unwrap_or_else(|| self.backend())
    }
    pub fn max_retries(&self) -> u64 {
        self.max_retries.unwrap_or(1).min(3)
    }
    pub fn context_cap_chars(&self) -> usize {
        self.context_cap_chars.unwrap_or(4000).clamp(500, 20000) as usize
    }
    pub fn max_cycles_per_day(&self) -> u64 {
        self.max_cycles_per_day.unwrap_or(48).clamp(1, 288)
    }
    pub fn max_tokens_per_day(&self) -> u64 {
        self.max_tokens_per_day.unwrap_or(200_000).max(1000)
    }
    pub fn max_cycles_total(&self) -> u64 {
        self.max_cycles_total.unwrap_or(0)
    }
    pub fn pgr_enabled(&self) -> bool {
        self.pgr_enabled.unwrap_or(true)
    }
    pub fn pgr_thresholds(&self) -> crate::reasoning::pgr::PgrThresholds {
        let d = crate::reasoning::pgr::PgrThresholds::default();
        crate::reasoning::pgr::PgrThresholds {
            stop_answer: self.pgr_stop_answer.unwrap_or(d.stop_answer),
            stop_path: self.pgr_stop_path.unwrap_or(d.stop_path),
            switch_path: self.pgr_switch_path.unwrap_or(d.switch_path),
        }
        .sanitized()
    }
    pub fn verifier_enabled(&self) -> bool {
        self.verifier_enabled.unwrap_or(true)
    }
    pub fn backend(&self) -> String {
        self.backend
            .clone()
            .filter(|b| !b.trim().is_empty())
            .unwrap_or_else(|| "local_ollama".to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_values_are_read_not_cosmetic() {
        let cfg = ReasoningConfig::load_from_toml(
            "[reasoning]\nenabled = false\ndefault_goal = \"Hunt stale assignments\"\ncycle_interval_ticks = 5\nmetrics_interval_ticks = 10\nhealth_check_interval_ticks = 30\nbackend = \"desktop\"\n",
        );
        assert!(!cfg.is_enabled());
        assert_eq!(cfg.default_goal(), "Hunt stale assignments");
        assert_eq!(cfg.cycle_interval(), 5);
        assert_eq!(cfg.metrics_interval(), 10);
        assert_eq!(cfg.health_check_interval(), 30);
        assert_eq!(cfg.backend(), "desktop");
    }

    #[test]
    fn defaults_match_johns_config() {
        let cfg = ReasoningConfig::default();
        assert!(cfg.is_enabled());
        assert_eq!(cfg.cycle_interval(), 20);
        assert_eq!(cfg.metrics_interval(), 40);
        assert_eq!(cfg.health_check_interval(), 100);
        assert_eq!(cfg.backend(), "local_ollama");
        assert!(cfg.pgr_enabled());
        assert_eq!(cfg.pgr_thresholds().stop_answer, 0.65);
    }
}
