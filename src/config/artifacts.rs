use serde::Deserialize;

/// Configuration for artifact retention (task 340).
///
/// `create_artifact` saves every chart/map under `artifacts/` and nothing
/// ever deleted them, so the dir grows without bound. The seeded
/// `nightly_maintenance` routine prunes it nightly:
/// - delete files older than `max_age_days` (0 = keep forever),
/// - then, if more than `max_files` remain (0 = no cap), delete the
///   oldest beyond the newest `max_files`.
///
/// The two rules compose as "retained = younger than max_age AND among
/// the newest max_files". The age branch alone never deletes a young
/// file; the cap is the backstop that bounds the dir, and it only ever
/// deletes the oldest files in the dir. Every deletion is logged by the
/// routine with its reason (age/cap), so a pruned file is visible.
///
/// ```toml
/// [artifacts]
/// max_age_days = 30   # 0 = keep forever (no age deletion)
/// max_files = 100     # 0 = no cap
/// ```
#[derive(Debug, Clone, Deserialize)]
pub struct ArtifactsConfig {
    /// Files older than this many days are deleted. 0 = keep forever.
    #[serde(default = "default_max_age_days")]
    pub max_age_days: u64,

    /// Keep at most this many files (newest first). 0 = no cap.
    #[serde(default = "default_max_files")]
    pub max_files: usize,
}

fn default_max_age_days() -> u64 {
    30
}

fn default_max_files() -> usize {
    100
}

impl Default for ArtifactsConfig {
    fn default() -> Self {
        Self {
            max_age_days: default_max_age_days(),
            max_files: default_max_files(),
        }
    }
}

impl ArtifactsConfig {
    /// Load the top-level `[artifacts]` section from a full TOML string.
    /// Missing section (or unparseable input) yields the defaults.
    /// Fallbacks are logged (task 265) via `config::load_section`.
    pub fn load_from_toml(toml_str: &str) -> Self {
        super::load_section(toml_str, "[artifacts]", |v| v.get("artifacts").cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_30_days_and_100_files() {
        let cfg = ArtifactsConfig::default();
        assert_eq!(cfg.max_age_days, 30);
        assert_eq!(cfg.max_files, 100);
    }

    #[test]
    fn load_from_toml_reads_the_section_and_falls_back_to_defaults() {
        let cfg = ArtifactsConfig::load_from_toml("[artifacts]\nmax_age_days = 7\nmax_files = 5\n");
        assert_eq!(cfg.max_age_days, 7);
        assert_eq!(cfg.max_files, 5);

        // Missing section -> defaults, no panic.
        let cfg = ArtifactsConfig::load_from_toml("[other]\nx = 1\n");
        assert_eq!(cfg.max_age_days, 30);
        assert_eq!(cfg.max_files, 100);

        // Zero disables each knob independently.
        let cfg = ArtifactsConfig::load_from_toml("[artifacts]\nmax_age_days = 0\nmax_files = 0\n");
        assert_eq!(cfg.max_age_days, 0);
        assert_eq!(cfg.max_files, 0);
    }
}
