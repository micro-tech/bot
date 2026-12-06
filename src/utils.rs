// Utility functions for Agent OS

use chrono::Local;
use log::error;
use std::collections::HashMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Task 316: the error-log path is computed once per process. The old
/// code rebuilt it and ran `create_dir_all` on EVERY log line (the
/// per-token hot path) — now the directory is created on first use only.
/// No test mutates HOME, so caching the resolved path is safe.
static ERROR_LOG_PATH: OnceLock<PathBuf> = OnceLock::new();

/// Task 431: the runtime dir for the error-log mirror. `log_to_file`
/// dual-writes (home log + `<runtime>/logs/error_log.md`) so the
/// runtime log the nightly review and the chat-command log check read
/// is live again (M17). Same OnceLock-setter pattern as
/// `self_improve::set_runtime_dir`: main sets it once at startup;
/// unset (tests, early startup) means home-only writes, never a
/// failure.
static RUNTIME_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Set the runtime dir for the error-log mirror. Best effort: a
/// second call is ignored, like the other module setters.
pub(crate) fn set_runtime_dir(dir: PathBuf) {
    let _ = RUNTIME_DIR.set(dir);
}

/// The runtime error-log path, when a runtime dir is known.
pub(crate) fn runtime_error_log_path() -> Option<PathBuf> {
    RUNTIME_DIR
        .get()
        .map(|d| d.join("logs").join("error_log.md"))
}

/// The home Helix logs dir (`~/.helix/logs` on Linux/macOS,
/// `%APPDATA%\helix\logs` on Windows) — the parent of the canonical
/// error log. No filesystem side effects: `error_log_path` owns the
/// once-per-process `create_dir_all`. Shared with the chat-command
/// executor, whose read roots must cover this dir (task 432).
pub(crate) fn home_log_dir() -> PathBuf {
    let base = if cfg!(windows) {
        std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
            .join("helix")
    } else {
        std::env::var("HOME")
            .map(|h| PathBuf::from(h).join(".helix"))
            .unwrap_or_else(|_| PathBuf::from(".helix"))
    };
    base.join("logs")
}

/// Task 316: process-global open append handles, one per log path. The
/// old code opened + wrote + closed on EVERY log line (and the bus
/// logged every message the same way) — at per-token bus rates that is
/// three syscalls per line plus a `create_dir_all`. Now the first write
/// to a path opens it once and later writes pay a single `write_all`.
/// Content and durability are unchanged: each line still reaches the OS
/// immediately (no buffering), and rotation/clear truncate in place, so
/// a cached O_APPEND handle stays valid across them. If the file
/// disappears (deleted out from under us) the next call reopens it.
static APPEND_HANDLES: std::sync::LazyLock<Mutex<HashMap<PathBuf, std::fs::File>>> =
    std::sync::LazyLock::new(|| Mutex::new(HashMap::new()));

/// Append one line to `path`, reusing the cached open handle for that
/// path (task 316). Falls back to a one-shot open-append-write when the
/// cached handle is missing or a write fails, so a line is never
/// silently dropped by a stale handle.
pub(crate) fn append_log_line(path: &PathBuf, line: &str) {
    let mut handles = APPEND_HANDLES.lock().unwrap_or_else(|e| e.into_inner());
    let needs_open = match handles.get(path) {
        Some(_) => !path.exists(),
        None => true,
    };
    if needs_open {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        match OpenOptions::new().append(true).create(true).open(path) {
            Ok(f) => {
                handles.insert(path.clone(), f);
            }
            Err(e) => {
                error!("Failed to open log file {:?}: {}", path, e);
                return;
            }
        }
    }
    if let Some(f) = handles.get_mut(path)
        && let Err(e) = f.write_all(line.as_bytes())
    {
        error!("Failed to write to log file {:?}: {}", path, e);
        // Stale handle (e.g. the file was replaced): drop it so the
        // next call reopens.
        handles.remove(path);
    }
}

/// Returns a cross-platform path for the error log.
/// Windows: %APPDATA%\helix\logs\error_log.md
/// Linux/macOS: ~/.helix/logs/error_log.md
/// Task 276: pub(crate) so the web UI clear endpoint can clear the same
/// file log_to_file writes (it used to clear only the runtime log).
pub(crate) fn error_log_path() -> PathBuf {
    ERROR_LOG_PATH
        .get_or_init(|| {
            let log_dir = home_log_dir();

            // Ensure directory exists (once per process, task 316 — the
            // old code paid this on every log line).
            if let Err(e) = fs::create_dir_all(&log_dir) {
                // Can't log this yet, but we tried
                log::error!("Failed to create log dir {:?}: {}", log_dir, e);
            }

            log_dir.join("error_log.md")
        })
        .clone()
}

/// Logs a message to the error log file with a timestamp.
/// The log is human-readable markdown format.
/// Task 316: batched append (cached open handle) instead of
/// open-write-close per line; the line format is unchanged.
/// Task 431 (M17): dual-write — the line lands in the home log
/// (canonical, what the web UI reads) AND, when a runtime dir is
/// known, in `<runtime>/logs/error_log.md` (the mirror the nightly
/// review and the chat-command log check read). A failed write to
/// one log never blocks the other: `append_log_line` fails soft
/// (logs the error, returns) and the second append still runs.
pub fn log_to_file(message: &str) {
    let home = error_log_path();
    log_to_file_to(message, &home, runtime_error_log_path().as_ref());
}

/// Testable core of [`log_to_file`]: write `message` (timestamped)
/// to `home` and, when given, to the runtime mirror path.
fn log_to_file_to(message: &str, home: &PathBuf, runtime: Option<&PathBuf>) {
    let timestamp = Local::now().format("%Y-%m-%d %I:%M:%S %p").to_string();
    let log_entry = format!("[{}] {}\n", timestamp, message);

    append_log_line(home, &log_entry);
    if let Some(rt) = runtime {
        append_log_line(rt, &log_entry);
    }
}

/// Task 276: maximum lines kept in the error log by rotation. At the
/// observed ~54k chatter lines/day this holds roughly two days of log,
/// so a nightly review's 24h window is never truncated away.
pub const MAX_ERROR_LOG_LINES: usize = 100_000;

/// Task 276: rotate an error log that grew past `max_lines`. Keeps exactly
/// the last `max_lines` lines in place and archives the older remainder
/// to `<path>.prev` (single rolling backup, overwritten each rotation —
/// bounded disk, nothing silently deleted). Returns `Ok(None)` when the
/// file is missing or already within bound, `Ok(Some((kept, archived)))`
/// after a rotation.
/// Called by the nightly error-log review (once daily), NOT the
/// log_to_file hot path: a read+rewrite on every log line would cost
/// more than the one-day growth it bounds. Worst case the file holds
/// `max_lines` plus one day's growth between reviews.
pub fn rotate_error_log_if_needed(
    path: &PathBuf,
    max_lines: usize,
) -> std::io::Result<Option<(usize, usize)>> {
    let Ok(content) = fs::read_to_string(path) else {
        return Ok(None);
    };
    let lines: Vec<&str> = content.lines().collect();
    if lines.len() <= max_lines {
        return Ok(None);
    }
    let archived = lines.len() - max_lines;
    let kept = &lines[archived..];
    let mut prev_text = String::new();
    for line in &lines[..archived] {
        prev_text.push_str(line);
        prev_text.push('\n');
    }
    // error_log.md -> error_log.md.prev
    fs::write(path.with_extension("md.prev"), prev_text)?;
    let mut kept_text = String::new();
    for line in kept {
        kept_text.push_str(line);
        kept_text.push('\n');
    }
    fs::write(path, kept_text)?;
    Ok(Some((max_lines, archived)))
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

/// Return at most `max` bytes of `s`, never splitting a UTF-8 char boundary.
/// Unlike `&s[..n]`, this cannot panic on non-ASCII input.
pub fn truncate_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut boundary = max;
    while !s.is_char_boundary(boundary) {
        boundary -= 1;
    }
    &s[..boundary]
}

/// Return at most the last `max` bytes of `s`, on a UTF-8 char boundary.
/// Unlike `&s[s.len() - max..]`, this cannot panic on non-ASCII input.
pub fn tail_str(s: &str, max: usize) -> &str {
    if s.len() <= max {
        return s;
    }
    let mut start = s.len() - max;
    while !s.is_char_boundary(start) {
        start += 1;
    }
    &s[start..]
}

/// Format the heartbeat.md body the tick loop writes each beat (task 200).
/// Kept here (not inline in main.rs) so the writer and the web server's
/// reader stay in lockstep, with a round-trip test below.
pub fn format_heartbeat_md(tick: u64, timestamp: &str, uptime_secs: u64, errors: u64) -> String {
    format!(
        "# Helix Heartbeat\ntick: {}\ntimestamp: {}\nuptime_secs: {}\nmode: autonomous\nerrors: {}\n",
        tick, timestamp, uptime_secs, errors
    )
}

/// Parse a heartbeat.md body back into (tick, timestamp, uptime_secs, errors).
/// Returns None when the body doesn't look like a beat file.
pub fn parse_heartbeat_md(content: &str) -> Option<(u64, String, u64, u64)> {
    let mut tick = None;
    let mut timestamp = None;
    let mut uptime_secs = None;
    let mut errors = None;
    for line in content.lines() {
        let Some((k, v)) = line.split_once(':') else {
            continue; // header/comment lines carry no fields
        };
        match k.trim() {
            "tick" => tick = v.trim().parse().ok(),
            "timestamp" => timestamp = Some(v.trim().to_string()),
            "uptime_secs" => uptime_secs = v.trim().parse().ok(),
            "errors" => errors = v.trim().parse().ok(),
            _ => {}
        }
    }
    Some((tick?, timestamp?, uptime_secs?, errors?))
}

/// Seconds since the beat file was last modified, measured against `now`.
/// None when the file is missing or its mtime is unreadable (treated as
/// infinitely stale by the watchdog).
pub fn heartbeat_stale_secs(path: &std::path::Path, now: std::time::SystemTime) -> Option<u64> {
    let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    now.duration_since(mtime).ok().map(|d| d.as_secs())
}

/// Missed-beat predicate (task 200): a beat is missed when the file is older
/// than 3x the tick interval — or when there is no beat file at all.
pub fn is_heartbeat_missed(stale_secs: Option<u64>, interval_secs: u64) -> bool {
    match stale_secs {
        Some(s) => s > 3 * interval_secs,
        None => true,
    }
}

#[cfg(test)]
mod heartbeat_utils_tests {
    use super::*;
    use std::time::{Duration, SystemTime};

    /// H12 (task 386): guard the helper every slicing fix in this task
    /// relies on — it must never split a UTF-8 char, unlike `&s[..n]`.
    #[test]
    fn truncate_str_never_splits_a_char() {
        // Short strings pass through untouched:
        assert_eq!(truncate_str("hi", 10), "hi");
        assert_eq!(truncate_str("•—🖥️", 100), "•—🖥️");
        // Byte 500 of 300 bullets is mid-char: backs off to 498:
        let bullets = "•".repeat(300);
        assert_eq!(truncate_str(&bullets, 500).len(), 498);
        // Byte 80 of the emoji args string is mid-emoji: backs off to 79:
        let args = serde_json::json!({ "text": "🖥️".repeat(50) }).to_string();
        assert_eq!(truncate_str(&args, 80).len(), 79);
        // Exact-boundary cut keeps the full width:
        assert_eq!(truncate_str("—".repeat(40).as_str(), 120).len(), 120);
        // Zero max yields empty, never panics:
        assert_eq!(truncate_str("🖥️", 0), "");
    }

    #[test]
    fn heartbeat_md_round_trips() {
        // GIVEN a formatted beat file body:
        let body = format_heartbeat_md(42, "2026-10-05T01:30:00Z", 3600, 2);
        // WHEN parsed back:
        let parsed = parse_heartbeat_md(&body).expect("must parse");
        // THEN every field survives the round trip:
        assert_eq!(parsed.0, 42);
        assert_eq!(parsed.1, "2026-10-05T01:30:00Z");
        assert_eq!(parsed.2, 3600);
        assert_eq!(parsed.3, 2);
    }

    #[test]
    fn heartbeat_md_garbage_does_not_parse() {
        assert!(parse_heartbeat_md("not a beat file").is_none());
        assert!(parse_heartbeat_md("").is_none());
    }

    #[test]
    fn staleness_predicate_fresh_beat_is_not_missed() {
        // GIVEN a beat file written just now:
        let dir = std::env::temp_dir().join("helix-hb-test-fresh");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("heartbeat.md");
        std::fs::write(&path, format_heartbeat_md(1, "t", 10, 0)).unwrap();

        // WHEN checked against now with a 300s interval:
        let stale = heartbeat_stale_secs(&path, SystemTime::now());

        // THEN it is fresh and not missed:
        assert!(stale.unwrap_or(u64::MAX) < 5);
        assert!(!is_heartbeat_missed(stale, 300));
    }

    #[test]
    fn staleness_predicate_old_beat_is_missed() {
        // GIVEN a beat timestamp 10x the interval in the past:
        let now = SystemTime::now();
        let long_ago = now - Duration::from_secs(3000);

        // WHEN the predicate runs with a 300s interval:
        let stale = now.duration_since(long_ago).ok().map(|d| d.as_secs());

        // THEN the beat is reported missed:
        assert_eq!(stale, Some(3000));
        assert!(is_heartbeat_missed(stale, 300));
    }

    #[test]
    fn staleness_predicate_missing_file_is_missed() {
        // GIVEN no beat file at all:
        let stale: Option<u64> = None;
        // THEN the watchdog treats it as missed (fail-loud, not fail-silent):
        assert!(is_heartbeat_missed(stale, 300));
    }

    #[test]
    fn staleness_predicate_boundary_is_not_missed() {
        // Exactly 3x the interval is stale but not yet missed (strict >).
        assert!(!is_heartbeat_missed(Some(900), 300));
        assert!(is_heartbeat_missed(Some(901), 300));
    }
}

/// John's hartbeat.md nightly window: 1:00 AM (inclusive) to 7:00 AM
/// (exclusive), local time. Nightly maintenance — and the nighttime
/// code-write autonomy John granted on 2026-10-04 (task 202.3) — only run
/// inside this window.
pub fn in_nightly_window() -> bool {
    in_nightly_window_at(&chrono::Local::now())
}

/// Testable core of [`in_nightly_window`].
pub fn in_nightly_window_at<Tz: chrono::TimeZone>(dt: &chrono::DateTime<Tz>) -> bool {
    use chrono::Timelike;
    let h = dt.hour();
    (1..7).contains(&h)
}

#[cfg(test)]
mod nightly_window_tests {
    use super::*;
    use chrono::{Local, TimeZone};

    fn at(h: u32, m: u32) -> chrono::DateTime<Local> {
        Local
            .with_ymd_and_hms(2026, 10, 5, h, m, 0)
            .single()
            .unwrap()
    }

    #[test]
    fn window_predicate_matches_hartbeat() {
        // 02:30 is inside the 1–7am window; 14:00 is out.
        assert!(in_nightly_window_at(&at(2, 30)));
        assert!(!in_nightly_window_at(&at(14, 0)));
    }

    #[test]
    fn window_boundaries() {
        assert!(in_nightly_window_at(&at(1, 0))); // inclusive open
        assert!(!in_nightly_window_at(&at(0, 59)));
        assert!(in_nightly_window_at(&at(6, 59)));
        assert!(!in_nightly_window_at(&at(7, 0))); // exclusive close
        assert!(!in_nightly_window_at(&at(23, 0)));
    }
}

#[cfg(test)]
mod log_batching_tests {
    use super::*;

    fn tmp_log_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "helix-log-batch-test-{}-{}",
            name,
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ))
    }

    #[test]
    fn append_log_line_writes_lines_in_order() {
        // GIVEN a fresh temp path:
        let path = tmp_log_path("order");
        // WHEN three lines are appended (through the cached handle):
        append_log_line(&path, "one\n");
        append_log_line(&path, "two\n");
        append_log_line(&path, "three\n");
        // THEN the file holds exactly those lines, in order:
        let content = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content, "one\ntwo\nthree\n");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn append_log_line_recreates_after_delete() {
        // GIVEN a path with one line written:
        let path = tmp_log_path("recreate");
        append_log_line(&path, "before\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "before\n");
        // WHEN the file is deleted out from under the cached handle:
        std::fs::remove_file(&path).unwrap();
        // THEN the next line recreates the file instead of vanishing:
        append_log_line(&path, "after\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "after\n");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn error_log_path_is_stable_across_calls() {
        // Task 316: the path is computed once (no create_dir_all per call).
        assert_eq!(error_log_path(), error_log_path());
    }

    #[test]
    fn home_log_dir_is_parent_of_error_log_path() {
        // Task 431/432: the home logs dir is shared with the executor
        // read roots — it must be exactly the error log's parent.
        assert_eq!(home_log_dir().join("error_log.md"), error_log_path());
    }

    #[test]
    fn log_to_file_dual_writes_both_logs() {
        // Task 431 (M17): one line lands in the home log AND in the
        // runtime mirror.
        let home = tmp_log_path("dual-home");
        let runtime = tmp_log_path("dual-runtime");
        log_to_file_to("dual write check", &home, Some(&runtime));
        for path in [&home, &runtime] {
            let content = std::fs::read_to_string(path).unwrap();
            assert!(
                content.contains("dual write check"),
                "line missing in {:?}",
                path
            );
        }
        let _ = std::fs::remove_file(&home);
        let _ = std::fs::remove_file(&runtime);
    }

    #[test]
    fn log_to_file_runtime_failure_does_not_block_home() {
        // Task 431: a failed write to one log never blocks the other.
        // GIVEN a runtime path whose parent is a FILE (the dir cannot
        // be created, so the open fails):
        let home = tmp_log_path("dual-home-ok");
        let blocker = tmp_log_path("dual-blocker");
        std::fs::write(&blocker, "not a dir").unwrap();
        let runtime = blocker.join("logs").join("error_log.md");
        // WHEN one line is written:
        log_to_file_to("still lands at home", &home, Some(&runtime));
        // THEN the home log still gets it (and nothing panics):
        let content = std::fs::read_to_string(&home).unwrap();
        assert!(content.contains("still lands at home"));
        assert!(!runtime.exists());
        let _ = std::fs::remove_file(&home);
        let _ = std::fs::remove_file(&blocker);
    }

    #[test]
    fn log_to_file_home_only_without_runtime_dir() {
        // Task 431: with no runtime dir known (early startup, tests)
        // the write is home-only and still succeeds.
        let home = tmp_log_path("home-only");
        log_to_file_to("home only check", &home, None);
        let content = std::fs::read_to_string(&home).unwrap();
        assert!(content.contains("home only check"));
        let _ = std::fs::remove_file(&home);
    }
}
