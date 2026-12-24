//! Neutral home for `NodeResult` (task 460).
//!
//! This type was load-bearing across bus/cpu/memory/skills while living
//! inside the retired hy_evo module. It now stands alone: the result of
//! executing one unit of work (skill, LLM call, memory op, bus publish).

use serde::{Deserialize, Serialize};

/// Result of executing a node/unit of work.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub enum NodeResult {
    Value(serde_json::Value),
    Text(String),
    None,
    Error(String),
    Success,
}

impl NodeResult {
    pub fn is_error(&self) -> bool {
        matches!(self, NodeResult::Error(_))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn error_detection() {
        assert!(NodeResult::Error("x".into()).is_error());
        assert!(!NodeResult::Success.is_error());
        assert!(!NodeResult::Text("ok".into()).is_error());
    }
}
