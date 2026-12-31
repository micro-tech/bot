//! `[tool_refs]` config (task 503): reference-based tool results.
//!
//! ```toml
//! [tool_refs]
//! enabled = true        # default true; phase-1 tools only
//! inline_chars = 4000   # results over this become refs (500..=64000)
//! ```

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize)]
pub struct ToolRefsConfig {
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    #[serde(default = "default_inline_chars")]
    pub inline_chars: usize,
}

fn default_enabled() -> bool {
    true
}
fn default_inline_chars() -> usize {
    crate::tool_refs::DEFAULT_INLINE_CHARS
}

impl Default for ToolRefsConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            inline_chars: default_inline_chars(),
        }
    }
}

impl ToolRefsConfig {
    pub fn load_from_toml(toml_str: &str) -> Self {
        super::load_section(toml_str, "[tool_refs]", |v| v.get("tool_refs").cloned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_enabled_4000() {
        let cfg = ToolRefsConfig::load_from_toml("");
        assert!(cfg.enabled);
        assert_eq!(cfg.inline_chars, 4_000);
    }

    #[test]
    fn parses_section() {
        let cfg =
            ToolRefsConfig::load_from_toml("[tool_refs]\nenabled = false\ninline_chars = 8000\n");
        assert!(!cfg.enabled);
        assert_eq!(cfg.inline_chars, 8_000);
    }
}
