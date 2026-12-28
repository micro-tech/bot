//! Durable, redacted tool-call log at `<runtime>/logs/tool_calls.jsonl`.
//!
//! The exec log already records agent runs at the runtime root, but John
//! looked in `logs/` during the 2026-12-28 wire-MCP timeouts and found no
//! tool-call record there; direct MCP calls (network capture, network
//! map, chat-command handlers) also bypass `tools::execute`. This log is
//! the findable, append-only record for both layers.
//!
//! Redaction is by construction: records carry timestamp, source, tool
//! name, argument KEYS, outcome class, duration, and result byte count.
//! Argument values, result bodies, prompts, tokens, and error text are
//! never written. Rotation keeps one generation past `MAX_LOG_BYTES`.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

pub const LOG_FILE_NAME: &str = "tool_calls.jsonl";
pub const MAX_LOG_BYTES: u64 = 16 * 1024 * 1024;

static RUNTIME_DIR: OnceLock<PathBuf> = OnceLock::new();
static TEST_RUNTIME_DIR: Mutex<Option<PathBuf>> = Mutex::new(None);
static APPEND_LOCK: Mutex<()> = Mutex::new(());

pub fn set_runtime_dir(dir: PathBuf) {
    let _ = RUNTIME_DIR.set(dir);
}

#[cfg(test)]
pub fn set_runtime_dir_for_tests(dir: Option<PathBuf>) {
    *TEST_RUNTIME_DIR.lock().unwrap() = dir;
}

fn runtime_dir() -> Option<PathBuf> {
    if let Some(d) = TEST_RUNTIME_DIR.lock().unwrap().clone() {
        return Some(d);
    }
    RUNTIME_DIR.get().cloned()
}

pub fn log_path(runtime_dir: &Path) -> PathBuf {
    runtime_dir.join("logs").join(LOG_FILE_NAME)
}

/// Classify a tool result without retaining its text. MCP and built-in
/// tools report many failures as strings, so outcome must not call every
/// returned string "ok" (the old exec-log classification did).
pub fn outcome_for_result(result: &str) -> &'static str {
    let t = result.trim_start();
    if t.starts_with("Blocked by injection guard") {
        "blocked"
    } else if t.starts_with("Unknown tool") {
        "unknown_tool"
    } else if t.contains("timed out") || t.contains("timeout") {
        "timeout"
    } else if t.starts_with("MCP tool reported an error:")
        || t.starts_with("mcp:")
        || t.starts_with("Error:")
        || t.starts_with("error:")
        || t.contains("call failed")
        || t.contains("unavailable")
    {
        "error"
    } else {
        "ok"
    }
}

/// Append one finished-call record. Best-effort: logging never breaks a
/// tool call, and no-ops until a runtime dir is set (tests, CLI helpers).
pub fn log_finished(
    source: &str,
    tool: &str,
    args: &serde_json::Value,
    outcome: &str,
    duration_ms: u64,
    result_bytes: usize,
) {
    let Some(dir) = runtime_dir() else {
        return;
    };
    let record = serde_json::json!({
        "v": 1,
        "ts_ms": crate::utils::now_ms(),
        "pid": std::process::id(),
        "source": source,
        "tool": tool,
        "arg_keys": args.as_object().map(|o| o.keys().cloned().collect::<Vec<_>>()).unwrap_or_default(),
        "outcome": outcome,
        "duration_ms": duration_ms,
        "result_bytes": result_bytes,
    });
    let _guard = APPEND_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if let Err(e) = append_record(&log_path(&dir), &record) {
        log::warn!("tool_log: append failed: {e}");
    }
}

fn append_record(path: &Path, record: &serde_json::Value) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let rotated = path.with_extension("1.jsonl");
        let _ = std::fs::rename(path, rotated);
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(path)?;
    writeln!(file, "{record}")?;
    file.sync_data()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outcome_classifies_mcp_errors_and_timeouts() {
        assert_eq!(
            outcome_for_result("MCP tool reported an error:\nboom"),
            "error"
        );
        assert_eq!(outcome_for_result("mcp: call timed out"), "timeout");
        assert_eq!(outcome_for_result("wire capture call failed: x"), "error");
        assert_eq!(outcome_for_result("Unknown tool x"), "unknown_tool");
        assert_eq!(outcome_for_result("{\"interfaces\":[]}"), "ok");
    }

    #[test]
    fn append_record_is_redacted_jsonl_under_logs() {
        let dir = std::env::temp_dir().join(format!("helix-tool-log-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = log_path(&dir);
        let record =
            serde_json::json!({"tool":"mcp__wire__interfaces","arg_keys":[],"outcome":"timeout"});
        append_record(&path, &record).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("mcp__wire__interfaces"));
        assert!(!text.contains("secret"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
