//! Sub-agent registry (task 230): process-global live view of spawned sub-agents.
//!
//! Why process-global: cron/heartbeat/one-shot subagents are stateless and
//! `dispatch_spawn` is the only spawn path, so a single registry sees every
//! sub-agent. The web UI renders `agent_status` snapshots from this plus
//! per-backend activity, and receives `subagent_event` bus messages on every
//! spawn/finish (same publish contract as the task-219 `tool_call` event).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock, RwLock};

/// Lifecycle states for one sub-agent entry. Serialized snake_case
/// (matching `as_str()`) so the persisted file reads like the UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentStatus {
    Working,
    Done,
    Failed,
    TimedOut,
}

impl SubagentStatus {
    pub fn as_str(&self) -> &'static str {
        match self {
            SubagentStatus::Working => "working",
            SubagentStatus::Done => "done",
            SubagentStatus::Failed => "failed",
            SubagentStatus::TimedOut => "timed_out",
        }
    }
}

/// One row in the UI's sub-agent list. Serializable: the registry
/// file stores these verbatim so the UI shows past sub-agents after
/// a restart.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubagentRecord {
    pub id: String,
    pub backend: String,
    pub role_hint: String,
    pub task_summary: String,
    pub status: SubagentStatus,
    pub started_at_ms: u64,
    pub finished_at_ms: Option<u64>,
}

impl SubagentRecord {
    /// `task` is truncated to 120 chars — the UI shows a one-liner, not the
    /// full marching orders.
    pub fn new(id: String, backend: &str, role_hint: &str, task: &str) -> Self {
        let hint = role_hint.trim();
        Self {
            id,
            backend: backend.to_string(),
            // Registry identity is canonical: a spawn named by display
            // name or job title (Corporal Vera, Intelligence
            // Specialist) lands on the canonical role (chat-task-read,
            // sentinel) so the roster never grows a duplicate row.
            // The spawn hint itself stays as given — canonical hints
            // would trip the scope-enforced chat-task toolset and the
            // fail-closed loop filters, which omit mess-hall tools.
            role_hint: if hint.is_empty() {
                "(any)".to_string()
            } else {
                canonical_registry_role(hint)
            },
            task_summary: task.chars().take(120).collect(),
            status: SubagentStatus::Working,
            started_at_ms: crate::utils::now_ms(),
            finished_at_ms: None,
        }
    }
}

/// Canonical registry identity for a spawn role hint: known
/// display-name/title aliases resolve to their canonical role stem;
/// every other hint is kept verbatim (planner, Quartermaster, ...).
pub fn canonical_registry_role(role_hint: &str) -> String {
    match crate::persona::sanitize_role(role_hint) {
        Some(stem) if crate::persona::canonical_role_stem(&stem) != stem => {
            crate::persona::canonical_role_stem(&stem).to_string()
        }
        _ => role_hint.trim().to_string(),
    }
}

/// Finished entries kept after completion — bounded so a long session can't
/// grow the registry without limit. Working entries are never pruned.
const MAX_FINISHED_KEPT: usize = 10;

fn registry() -> &'static Arc<RwLock<HashMap<String, SubagentRecord>>> {
    static REGISTRY: OnceLock<Arc<RwLock<HashMap<String, SubagentRecord>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Arc::new(RwLock::new(HashMap::new())))
}

// ── Persistence (restart survival) ──────────────────────────────────
// The registry file lives at `<runtime_dir>/subagent_registry.json`
// (top level of the runtime dir). Saved on every register/finish,
// loaded once at startup by main.rs. Best-effort throughout: a
// missing or corrupt file starts empty with a warning, and a failed
// save never breaks the spawn/finish path. The runtime dir follows
// the established `set_runtime_dir` pattern (self_improve, persona,
// support_watch): a process-global OnceLock set at startup, with a
// Mutex test override so unit tests can point it at a tmpdir.

/// How a registry load went. Missing and corrupt are distinguished
/// for logging, but the caller treats both the same way: start empty.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RegistryLoad {
    /// No registry file yet (first run).
    Missing,
    /// File exists but does not parse.
    Corrupt,
    /// Parsed registry.
    Loaded,
}

static RUNTIME_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Set at startup from main.rs (next to `self_improve::set_runtime_dir`).
pub fn set_runtime_dir(dir: PathBuf) {
    let _ = RUNTIME_DIR.set(dir);
}

static TEST_RUNTIME_DIR: std::sync::Mutex<Option<PathBuf>> = std::sync::Mutex::new(None);

/// Test override for the runtime dir (unit tests point it at a
/// tmpdir). Pass `None` to clear it. Tests must hold the registry
/// `tlock` while the override is set, like the other registry tests.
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

/// Path of the persisted registry file, if a runtime dir is known.
pub fn registry_path() -> Option<PathBuf> {
    runtime_dir().map(|d| d.join("subagent_registry.json"))
}

/// Save the current snapshot to disk. Best-effort: no runtime dir
/// set → silent no-op; a write failure is logged and swallowed, so
/// a bad disk never breaks a spawn or a finish.
pub fn save_registry() {
    let Some(path) = registry_path() else {
        return;
    };
    let records = snapshot();
    match serde_json::to_string_pretty(&records) {
        Ok(s) => {
            if let Err(e) = std::fs::write(&path, s) {
                log::warn!("subagent_registry: failed to persist registry: {e}");
            }
        }
        Err(e) => log::warn!("subagent_registry: failed to serialize registry: {e}"),
    }
}

/// Load the persisted registry into the process-global map (startup
/// only). Records that were Working when Helix died are marked
/// Failed with `finished_at_ms` set to now: their process is gone,
/// so the work did not complete — showing them as Working forever
/// would be a lie, and silently dropping them would hide the
/// interruption. Finished records keep their status. Pruned on load
/// with the same cap as the in-memory prune, so a stale file cannot
/// grow the list without bound. No bus events are published on load
/// (these are restored history, not new spawns). Returns (kind,
/// records loaded).
pub fn load_registry() -> (RegistryLoad, usize) {
    let Some(path) = registry_path() else {
        return (RegistryLoad::Missing, 0);
    };
    let text = match std::fs::read_to_string(&path) {
        Err(_) => return (RegistryLoad::Missing, 0),
        Ok(t) => t,
    };
    let mut records: Vec<SubagentRecord> = match serde_json::from_str(&text) {
        Ok(r) => r,
        Err(_) => return (RegistryLoad::Corrupt, 0),
    };
    let now = crate::utils::now_ms();
    let loaded = records.len();
    for r in records.iter_mut() {
        // Persisted alias records from before canonical registry
        // identity (Corporal Vera, Intelligence Specialist) fold
        // into their canonical role on load.
        r.role_hint = canonical_registry_role(&r.role_hint);
        if r.status == SubagentStatus::Working {
            r.status = SubagentStatus::Failed;
            r.finished_at_ms = Some(now);
        }
    }
    {
        let mut map = registry().write().unwrap();
        for r in records {
            map.entry(r.id.clone()).or_insert(r);
        }
        prune_locked(&mut map);
    }
    (RegistryLoad::Loaded, loaded)
}

// ── Change listener ───────────────────────────────────────────────────────────
// The web server installs this at startup; the registry calls it (lock-free)
// after every spawn/finish so the server can push a fresh `agent_status`
// snapshot. Registry stays decoupled from web_server — no import cycle.

static STATUS_LISTENER: OnceLock<Arc<dyn Fn() + Send + Sync>> = OnceLock::new();

/// Install the on-change callback. First call wins; the web server sets this
/// once at startup.
pub fn set_status_listener(f: Arc<dyn Fn() + Send + Sync>) {
    let _ = STATUS_LISTENER.set(f);
}

fn notify_status_changed() {
    if let Some(f) = STATUS_LISTENER.get() {
        f();
    }
}

// ── Bus events ────────────────────────────────────────────────────────────────

pub fn record_to_json(r: &SubagentRecord) -> Value {
    serde_json::json!({
        "id": r.id,
        "backend": r.backend,
        "role_hint": r.role_hint,
        "task_summary": r.task_summary,
        "status": r.status.as_str(),
        "started_at_ms": r.started_at_ms,
        "finished_at_ms": r.finished_at_ms,
    })
}

/// Publish a `subagent_event` to `web_interface` — the same contract as the
/// task-219 `tool_call` event, so the existing bridge forwards it untouched.
fn publish_event(event: &str, subagent: &Value) {
    if let Some(bus) = crate::bus::global_bus() {
        let _ = bus.publish(crate::bus::Message {
            to: "web_interface".to_string(),
            from: "subagent_registry".to_string(),
            data: serde_json::json!({
                "type": "subagent_event",
                "event": event,
                "subagent": subagent,
            })
            .to_string(),
            timestamp: crate::utils::now_ms(),
        });
    }
    // No global bus (unit tests, bus-less binaries): the registry still works,
    // there is just nobody listening. Loud failure here would break every
    // spawn_subagent caller for zero benefit.
}

// ── Public API ────────────────────────────────────────────────────────────────

fn prune_locked(map: &mut HashMap<String, SubagentRecord>) {
    let mut finished: Vec<(u64, String)> = map
        .iter()
        .filter(|(_, r)| r.status != SubagentStatus::Working)
        .map(|(id, r)| (r.finished_at_ms.unwrap_or(0), id.clone()))
        .collect();
    if finished.len() <= MAX_FINISHED_KEPT {
        return;
    }
    finished.sort_by_key(|a| std::cmp::Reverse(a.0)); // newest first
    for (_, id) in finished.into_iter().skip(MAX_FINISHED_KEPT) {
        map.remove(&id);
    }
}

/// Register a freshly spawned sub-agent. Emits `subagent_event` "spawned".
pub fn register(record: SubagentRecord) {
    let payload = {
        let mut map = registry().write().unwrap();
        map.insert(record.id.clone(), record.clone());
        prune_locked(&mut map);
        record_to_json(&record)
    };
    // Lock is dropped before publish/notify: the status listener re-locks the
    // registry for its snapshot, so notifying under the write lock would
    // deadlock the moment the web server is listening.
    publish_event("spawned", &payload);
    notify_status_changed();
    // Durable execution log: spawn half of the lifecycle pair. The
    // registry snapshot prunes finished entries; the append-only log
    // keeps the full history for crash-resume and self-improve.
    crate::exec_log::log_subagent_spawned(
        &record.id,
        &record.backend,
        &record.role_hint,
        &record.task_summary,
    );
    // Persist (best-effort, after the lock is released): a restart
    // must not lose the spawn.
    save_registry();
}

/// Mark a sub-agent finished. Unknown ids are ignored (defensive: a finish
/// must never panic the chat loop). Emits `subagent_event` "finished".
pub fn finish(id: &str, status: SubagentStatus) {
    let payload = {
        let mut map = registry().write().unwrap();
        let payload = match map.get_mut(id) {
            Some(rec) => {
                rec.status = status;
                rec.finished_at_ms = Some(crate::utils::now_ms());
                Some(record_to_json(rec))
            }
            None => None,
        };
        prune_locked(&mut map);
        payload
    };
    if let Some(p) = payload {
        publish_event("finished", &p);
        notify_status_changed();
        // Durable execution log: finish half of the lifecycle pair.
        // Only for known ids — an unknown finish records nothing.
        crate::exec_log::log_subagent_finished(id, status.as_str());
    }
    // Persist (best-effort): a restart must not lose the finish.
    save_registry();
}

/// Current entries, oldest first. The UI re-renders from this wholesale —
/// no incremental-sync state to drift.
pub fn snapshot() -> Vec<SubagentRecord> {
    let map = registry().read().unwrap();
    let mut v: Vec<SubagentRecord> = map.values().cloned().collect();
    v.sort_by_key(|r| r.started_at_ms);
    v
}

/// Test-only: empty the registry between tests. The process-global map is
/// shared by every test in the binary, so tests must clean up after
/// themselves (and use unique id prefixes to avoid cross-test collisions).
#[cfg(test)]
pub fn reset_for_tests() {
    registry().write().unwrap().clear();
}

/// Test-only serialization for the process-global registry (CI flake
/// 2026-12-24): every test that registers, resets, or asserts on the
/// snapshot must hold this guard for its whole duration, in ANY module.
/// A module-private lock cannot serialize against resets in other
/// modules — that is exactly how the web snapshot test lost its row
/// mid-test. `test_env_lock` also takes this guard (dispatch tests
/// register rows), always in env-then-registry order; never take the
/// env lock while holding this one.
#[cfg(test)]
static TEST_LOCK: OnceLock<std::sync::Mutex<()>> = OnceLock::new();

#[cfg(test)]
pub struct RegistryTestGuard {
    _guard: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
pub fn test_lock() -> RegistryTestGuard {
    RegistryTestGuard {
        _guard: TEST_LOCK
            .get_or_init(|| std::sync::Mutex::new(()))
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Serialize registry tests: they share the process-global map.
    // The lock lives at module level (test_lock) so cpu/web tests
    // serialize against these too — a private lock here was the flake.
    fn tlock() -> RegistryTestGuard {
        test_lock()
    }

    fn rec(id: &str) -> SubagentRecord {
        SubagentRecord::new(id.to_string(), "local", "planner", "do the thing")
    }

    #[test]
    fn register_then_finish_lifecycle_updates_status() {
        let _t = tlock();
        // GIVEN an empty registry:
        reset_for_tests();

        // WHEN a sub-agent is registered and then finishes,
        // THEN the snapshot shows it Working first and Done after:
        register(rec("test-reg-lifecycle-1"));
        let snap = snapshot();
        let r = snap
            .iter()
            .find(|r| r.id == "test-reg-lifecycle-1")
            .unwrap();
        assert_eq!(r.status, SubagentStatus::Working);
        assert_eq!(r.role_hint, "planner");
        assert!(r.finished_at_ms.is_none());

        finish("test-reg-lifecycle-1", SubagentStatus::Done);
        let snap = snapshot();
        let r = snap
            .iter()
            .find(|r| r.id == "test-reg-lifecycle-1")
            .unwrap();
        assert_eq!(r.status, SubagentStatus::Done);
        assert!(r.finished_at_ms.is_some());

        // AND finishing an unknown id is a silent no-op, not a panic:
        finish("test-reg-nope-missing", SubagentStatus::Failed);
        reset_for_tests();
    }

    #[test]
    fn prune_keeps_all_working_plus_last_10_finished() {
        let _t = tlock();
        // GIVEN 3 working and 14 finished sub-agents:
        reset_for_tests();
        for i in 0..3 {
            register(rec(&format!("test-reg-prune-w{}", i)));
        }
        for i in 0..14 {
            let id = format!("test-reg-prune-f{}", i);
            register(rec(&id));
            // Ensure distinct finish timestamps (ms clock may not tick).
            std::thread::sleep(std::time::Duration::from_millis(2));
            finish(&id, SubagentStatus::Done);
        }

        // WHEN we look at the snapshot,
        // THEN all 3 working survive and only the 10 newest finished do:
        let snap = snapshot();
        let working: Vec<_> = snap
            .iter()
            .filter(|r| r.id.starts_with("test-reg-prune-w"))
            .collect();
        let finished: Vec<_> = snap
            .iter()
            .filter(|r| r.id.starts_with("test-reg-prune-f"))
            .collect();
        assert_eq!(working.len(), 3, "working entries must never be pruned");
        assert_eq!(finished.len(), 10, "only the last 10 finished are kept");
        // The 4 oldest finished (f0..f3) were evicted; f4..f13 remain:
        let ids: Vec<&str> = finished.iter().map(|r| r.id.as_str()).collect();
        for old in [
            "test-reg-prune-f0",
            "test-reg-prune-f1",
            "test-reg-prune-f2",
            "test-reg-prune-f3",
        ] {
            assert!(!ids.contains(&old), "{} should have been pruned", old);
        }
        assert!(
            ids.contains(&"test-reg-prune-f13"),
            "newest finished must survive"
        );
        reset_for_tests();
    }

    #[test]
    fn concurrent_register_and_finish_does_not_deadlock() {
        let _t = tlock();
        // GIVEN an empty registry:
        reset_for_tests();

        // WHEN 8 threads register+finish 25 sub-agents each,
        // THEN everything completes without deadlock or panic:
        let handles: Vec<_> = (0..8)
            .map(|t| {
                std::thread::spawn(move || {
                    for i in 0..25 {
                        let id = format!("test-reg-conc-{}-{}", t, i);
                        register(rec(&id));
                        finish(&id, SubagentStatus::Done);
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().expect("registry thread panicked or deadlocked");
        }
        // AND the finished cap still holds for our entries:
        let mine: Vec<_> = snapshot()
            .into_iter()
            .filter(|r| r.id.starts_with("test-reg-conc-"))
            .filter(|r| r.status != SubagentStatus::Working)
            .collect();
        assert!(mine.len() <= 10, "finished cap violated: {}", mine.len());
        reset_for_tests();
    }

    #[test]
    fn alias_spawn_records_land_on_canonical_role() {
        // Display-name/title spawns record the canonical role id so
        // the roster merges them into the one row per person;
        // non-alias hints stay verbatim.
        for (hint, want) in [
            ("Corporal Vera", "chat-task-read"),
            ("Private Lance", "loop-drafter"),
            ("Sergeant Trace", "gmail-monitor"),
            ("Intelligence Specialist", "sentinel"),
            ("intelligence", "sentinel"),
            ("security watch", "sentinel"),
            ("scuttlebutt", "corporal-radar"),
            ("code drafting", "loop-drafter"),
            ("sentinel", "sentinel"),
            ("planner", "planner"),
            ("Quartermaster", "Quartermaster"),
        ] {
            let r = SubagentRecord::new("test-reg-alias".to_string(), "local", hint, "task");
            assert_eq!(r.role_hint, want, "hint {hint}");
            assert_eq!(canonical_registry_role(hint), want, "hint {hint}");
        }
    }

    #[test]
    fn record_json_shape_matches_ui_contract() {
        let _t = tlock();
        // GIVEN a record with an empty role hint and a long task,
        // WHEN serialized,
        // THEN the UI gets every field it renders, with sane fallbacks:
        let r = SubagentRecord::new(
            "test-reg-json-1".to_string(),
            "gemini",
            "",
            &"x".repeat(200),
        );
        let j = record_to_json(&r);
        assert_eq!(j["id"], "test-reg-json-1");
        assert_eq!(j["backend"], "gemini");
        assert_eq!(j["role_hint"], "(any)");
        assert_eq!(j["status"], "working");
        assert_eq!(j["task_summary"].as_str().unwrap().chars().count(), 120);
        assert!(j["finished_at_ms"].is_null());
        reset_for_tests();
    }

    // ── Registry persistence (restart survival) ──────────────────

    fn rtmp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "helix-subagent-registry-{tag}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn save_load_round_trip_restores_records_working_marked_failed() {
        let _t = tlock();
        // GIVEN two sub-agents (one finished Done, one still Working):
        reset_for_tests();
        let dir = rtmp("roundtrip");
        set_runtime_dir_for_tests(Some(dir.clone()));
        register(rec("test-reg-persist-a"));
        register(rec("test-reg-persist-b"));
        finish("test-reg-persist-b", SubagentStatus::Done);
        // The register/finish calls auto-save to the test dir; an
        // explicit save covers the same path once more.
        save_registry();

        // WHEN the process "restarts" (map cleared) and loads,
        // THEN both records come back — the finished one still Done,
        // and the one that was Working is Failed: its process died,
        // so the work did not complete (never shown as Working
        // forever, never silently done).
        reset_for_tests();
        let (kind, loaded) = load_registry();
        assert_eq!(kind, RegistryLoad::Loaded);
        assert!(loaded >= 2, "loaded={loaded}");
        let mine: Vec<_> = snapshot()
            .into_iter()
            .filter(|r| r.id.starts_with("test-reg-persist-"))
            .collect();
        assert_eq!(mine.len(), 2, "both records restored");
        let a = mine.iter().find(|r| r.id == "test-reg-persist-a").unwrap();
        assert_eq!(a.status, SubagentStatus::Failed, "interrupted by restart");
        assert!(a.finished_at_ms.is_some());
        let b = mine.iter().find(|r| r.id == "test-reg-persist-b").unwrap();
        assert_eq!(b.status, SubagentStatus::Done);
        set_runtime_dir_for_tests(None);
        reset_for_tests();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_missing_and_corrupt_are_fail_soft() {
        let _t = tlock();
        // Missing file: no records, no crash.
        reset_for_tests();
        let dir = rtmp("missing");
        set_runtime_dir_for_tests(Some(dir.clone()));
        let (kind, loaded) = load_registry();
        assert_eq!(kind, RegistryLoad::Missing);
        assert_eq!(loaded, 0);
        assert!(snapshot().is_empty());
        set_runtime_dir_for_tests(None);
        let _ = std::fs::remove_dir_all(&dir);

        // Corrupt file: reported, not a crash, empty registry.
        reset_for_tests();
        let dir = rtmp("corrupt");
        set_runtime_dir_for_tests(Some(dir.clone()));
        let path = registry_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "{not json").unwrap();
        let (kind, loaded) = load_registry();
        assert_eq!(kind, RegistryLoad::Corrupt);
        assert_eq!(loaded, 0);
        assert!(snapshot().is_empty());
        set_runtime_dir_for_tests(None);
        reset_for_tests();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_folds_persisted_alias_records_into_canonical_role() {
        let _t = tlock();
        reset_for_tests();
        let dir = rtmp("alias-load");
        set_runtime_dir_for_tests(Some(dir.clone()));
        // Persisted pre-fix records named by display name / title:
        let mut vera = rec("test-reg-alias-vera");
        vera.role_hint = "Corporal Vera".to_string();
        vera.status = SubagentStatus::Done;
        vera.finished_at_ms = Some(1000);
        let mut intel = rec("test-reg-alias-intel");
        intel.role_hint = "Intelligence Specialist".to_string();
        intel.status = SubagentStatus::Done;
        intel.finished_at_ms = Some(1001);
        let path = registry_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(
            &path,
            serde_json::to_string_pretty(&vec![vera, intel]).unwrap(),
        )
        .unwrap();
        let (kind, loaded) = load_registry();
        assert_eq!(kind, RegistryLoad::Loaded);
        assert_eq!(loaded, 2);
        let snap = snapshot();
        assert_eq!(
            snap.iter()
                .find(|r| r.id == "test-reg-alias-vera")
                .unwrap()
                .role_hint,
            "chat-task-read"
        );
        assert_eq!(
            snap.iter()
                .find(|r| r.id == "test-reg-alias-intel")
                .unwrap()
                .role_hint,
            "sentinel"
        );
        set_runtime_dir_for_tests(None);
        reset_for_tests();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn load_prunes_to_last_10_finished() {
        let _t = tlock();
        // GIVEN a file with 14 finished records (written directly,
        // so no auto-save from other tests can interfere):
        reset_for_tests();
        let dir = rtmp("prune");
        set_runtime_dir_for_tests(Some(dir.clone()));
        let mut records: Vec<SubagentRecord> = Vec::new();
        for i in 0..14 {
            let mut r = rec(&format!("test-reg-persist-p{i}"));
            r.status = SubagentStatus::Done;
            r.finished_at_ms = Some(1000 + i as u64);
            records.push(r);
        }
        let path = registry_path().unwrap();
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, serde_json::to_string_pretty(&records).unwrap()).unwrap();

        // WHEN loaded, THEN only the 10 newest finished survive
        // (same cap as the in-memory prune):
        let (kind, loaded) = load_registry();
        assert_eq!(kind, RegistryLoad::Loaded);
        assert_eq!(loaded, 14, "all 14 parsed");
        let mine: Vec<_> = snapshot()
            .into_iter()
            .filter(|r| r.id.starts_with("test-reg-persist-p"))
            .collect();
        assert_eq!(mine.len(), 10, "only the last 10 finished are kept");
        let ids: Vec<&str> = mine.iter().map(|r| r.id.as_str()).collect();
        for old in [
            "test-reg-persist-p0",
            "test-reg-persist-p1",
            "test-reg-persist-p2",
            "test-reg-persist-p3",
        ] {
            assert!(!ids.contains(&old), "{old} should have been pruned");
        }
        assert!(ids.contains(&"test-reg-persist-p13"), "newest must survive");
        set_runtime_dir_for_tests(None);
        reset_for_tests();
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn save_is_noop_without_runtime_dir() {
        let _t = tlock();
        // With no runtime dir set (the default in unit tests), the
        // registry still works and the save is a silent no-op.
        reset_for_tests();
        set_runtime_dir_for_tests(None);
        register(rec("test-reg-persist-noop"));
        finish("test-reg-persist-noop", SubagentStatus::Done);
        save_registry(); // must not panic or fail
        assert_eq!(registry_path(), None);
        let snap = snapshot();
        assert!(snap.iter().any(|r| r.id == "test-reg-persist-noop"));
        reset_for_tests();
    }
}
