//! Routine registry + scheduler (task 201).
//!
//! Named, scheduled, enable-able jobs persisted as JSON under the runtime
//! dir. This replaces the dead `cron_handler.rs` stub, which was never
//! compiled (`mod cron` was never declared) and had real bugs anyway: a
//! missing chrono import, `Utc::now().hour() % 1 == 0` (always true), and a
//! 5-second `agent_run` spam loop. Cadence here comes from each job's own
//! schedule — there is no global tick.

use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::RwLock;

use crate::bus::{Bus, Message};

// ── Routine ─────────────────────────────────────────────────────────────────

/// A named scheduled job. `schedule` is the canonical machine form
/// ("daily 02:00", "every 6h"); the WS API serves the human form.
///
/// Task 216: routines can carry an agent job payload. When `task` is
/// non-empty, firing the routine dispatches an agent run (via the same path
/// as the `spawn_subagent` tool) instead of the legacy hardcoded handlers.
/// All payload fields are serde-defaulted so pre-216 routine files keep
/// working unchanged.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct Routine {
    pub id: String,
    pub name: String,
    pub schedule: String,
    pub enabled: bool,
    #[serde(default)]
    pub last_run_ms: Option<u64>,
    #[serde(default)]
    pub next_run_ms: Option<u64>,
    /// Agent role hint for the job (e.g. "quartermaster"); free text.
    #[serde(default)]
    pub agent_role: String,
    /// The marching orders. Empty = legacy routine (hardcoded handler by id).
    #[serde(default)]
    pub task: String,
    /// Backend for the agent run: local_ollama | lan_ollama | gemini | grok | auto.
    #[serde(default = "default_routine_backend")]
    pub backend: String,
    /// Per-routine tool-round budget for the sub-agent Ollama loop (task
    /// 425.3). None = the `OllamaLlmImpl` default (25).
    #[serde(default)]
    pub max_tool_rounds: Option<u64>,
    /// Task 425.2: when true the backend ladder never crosses into Gemini
    /// (or any cloud backend) — a local-only job fails loudly instead of
    /// silently falling back. Finance routines set this.
    #[serde(default)]
    pub local_only: bool,
}

/// True when this routine carries an agent job (vs. a legacy hardcoded id).
impl Routine {
    pub fn has_agent_job(&self) -> bool {
        !self.task.trim().is_empty()
    }
}

/// Patch for `RoutineRegistry::update` (task 389). Every field is optional;
/// `None` means "leave unchanged". `Default` is the all-`None` (no-op) patch.
#[derive(Default)]
pub struct RoutineUpdate<'a> {
    pub name: Option<&'a str>,
    pub schedule: Option<&'a str>,
    pub agent_role: Option<&'a str>,
    pub task: Option<&'a str>,
    pub backend: Option<&'a str>,
    pub enabled: Option<bool>,
}

fn default_routine_backend() -> String {
    "auto".to_string()
}

// ── Schedules ───────────────────────────────────────────────────────────────

/// Parsed schedule. Two forms, both unambiguous and testable:
/// `daily HH:MM` (local time) and `every <n>s|m|h|d`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Schedule {
    Daily { hour: u32, min: u32 },
    Every { secs: u64 },
}

pub fn parse_schedule(s: &str) -> Result<Schedule, String> {
    let lower = s.trim().to_lowercase();
    if let Some(rest) = lower.strip_prefix("daily") {
        let rest = rest.trim();
        let (h, m) = rest
            .split_once(':')
            .ok_or_else(|| format!("bad daily schedule {:?}: want \"daily HH:MM\"", s))?;
        let hour: u32 = h
            .trim()
            .parse()
            .map_err(|_| format!("bad hour in {:?}", s))?;
        let min: u32 = m
            .trim()
            .parse()
            .map_err(|_| format!("bad minute in {:?}", s))?;
        if hour > 23 || min > 59 {
            return Err(format!("hour/min out of range in {:?}", s));
        }
        Ok(Schedule::Daily { hour, min })
    } else if let Some(rest) = lower.strip_prefix("every") {
        let rest = rest.trim();
        let (num, unit) = match rest.find(|c: char| !c.is_ascii_digit()) {
            Some(i) => rest.split_at(i),
            None => {
                return Err(format!(
                    "bad every schedule {:?}: want \"every <n>s|m|h|d\"",
                    s
                ));
            }
        };
        let n: u64 = num.parse().map_err(|_| format!("bad count in {:?}", s))?;
        if n == 0 {
            return Err(format!("zero interval in {:?}", s));
        }
        let secs = match unit.trim() {
            "s" | "sec" | "secs" | "second" | "seconds" => n,
            "m" | "min" | "mins" | "minute" | "minutes" => n * 60,
            "h" | "hr" | "hrs" | "hour" | "hours" => n * 3600,
            "d" | "day" | "days" => n * 86400,
            u => return Err(format!("bad unit {:?} in {:?}", u, s)),
        };
        Ok(Schedule::Every { secs })
    } else {
        Err(format!(
            "unknown schedule {:?}: want \"daily HH:MM\" or \"every <n>s|m|h|d\"",
            s
        ))
    }
}

/// Human form for the UI, e.g. "Every day at 2:00 AM", "Every 6 hours".
/// Task 197's contract shows `schedule` as this text.
pub fn schedule_display(sched: Schedule) -> String {
    match sched {
        Schedule::Daily { hour, min } => {
            let (h12, ampm) = match hour {
                0 => (12, "AM"),
                1..=11 => (hour, "AM"),
                12 => (12, "PM"),
                _ => (hour - 12, "PM"),
            };
            format!("Every day at {}:{:02} {}", h12, min, ampm)
        }
        Schedule::Every { secs } => {
            if secs % 86400 == 0 {
                let d = secs / 86400;
                format!("Every {} day{}", d, if d == 1 { "" } else { "s" })
            } else if secs % 3600 == 0 {
                let h = secs / 3600;
                format!("Every {} hour{}", h, if h == 1 { "" } else { "s" })
            } else if secs % 60 == 0 {
                let m = secs / 60;
                format!("Every {} minute{}", m, if m == 1 { "" } else { "s" })
            } else {
                format!("Every {} second{}", secs, if secs == 1 { "" } else { "s" })
            }
        }
    }
}

/// Local time `HH:MM` on `date` as epoch millis, in timezone `tz`.
/// DST-aware (task 404, M14): on a fall-back overlap the EARLIEST
/// occurrence wins; on a spring-forward gap the time does not exist, so
/// roll forward to the next valid minute (02:00 -> 03:00) instead of
/// skipping the day. Returns None only when no valid minute is found
/// within 3 hours (DST gaps are 1 hour, so this should not happen).
fn daily_at<Tz: chrono::TimeZone>(
    tz: &Tz,
    date: chrono::NaiveDate,
    hour: u32,
    min: u32,
) -> Option<u64> {
    let mut naive = date.and_hms_opt(hour, min, 0)?;
    for _ in 0..180 {
        match tz.from_local_datetime(&naive) {
            chrono::LocalResult::Single(dt) => return Some(dt.timestamp_millis() as u64),
            chrono::LocalResult::Ambiguous(earliest, _) => {
                return Some(earliest.timestamp_millis() as u64);
            }
            chrono::LocalResult::None => {
                naive += chrono::Duration::minutes(1);
            }
        }
    }
    None
}

/// Next occurrence of `sched` strictly after `from_ms` (epoch millis),
/// in timezone `tz`. The testable core of `next_run_after`: tests pin
/// `tz` to `America/New_York` for DST cases (the sandbox runs UTC).
fn next_run_after_in<Tz: chrono::TimeZone>(tz: &Tz, sched: Schedule, from_ms: u64) -> u64 {
    match sched {
        Schedule::Every { secs } => from_ms.saturating_add(secs.saturating_mul(1000)),
        Schedule::Daily { hour, min } => {
            let from = tz
                .timestamp_millis_opt(from_ms as i64)
                .single()
                .unwrap_or_else(|| tz.from_utc_datetime(&chrono::Utc::now().naive_utc()));
            // Today at HH:MM, if it is still ahead (daily_at rolls a
            // spring-forward gap forward, so the 02:00 job fires at 03:00
            // on that day instead of being skipped).
            if let Some(t) = daily_at(tz, from.date_naive(), hour, min)
                && t > from_ms
            {
                return t;
            }
            // Tomorrow at HH:MM.
            let tomorrow = from.date_naive() + chrono::Duration::days(1);
            daily_at(tz, tomorrow, hour, min).unwrap_or_else(|| from_ms.saturating_add(86_400_000))
        }
    }
}

/// Next occurrence of `sched` strictly after `from_ms` (epoch millis).
/// Daily jobs use the machine's local timezone.
pub fn next_run_after(sched: Schedule, from_ms: u64) -> u64 {
    use chrono::Local;
    next_run_after_in(&Local, sched, from_ms)
}

// ── Registry ────────────────────────────────────────────────────────────────

/// The persisted routine set. Owns the JSON file; all mutations save.
pub struct RoutineRegistry {
    path: PathBuf,
    routines: Vec<Routine>,
}

pub const SENTINEL_WATCH_TASK: &str = "Sentinel hourly watch: check system status, recent logs and notes for change, errors, canary/security alerts, and finance/bill/receipt items needing John's attention. Also watch the network: read logs/network_capture.log (the hourly capture appended at the start of this watch) and report the latest line plus any retransmission/reset/dup-ACK/out-of-order counts above zero, a missing log, or a stale timestamp. Read-only. Report alert-first with evidence; if nothing changed, say so in one line. Never pay, send, delete, or move money or mail.";
const LEGACY_SENTINEL_WATCH_TASK: &str = "Sentinel hourly watch: check system status, recent logs and notes for change, errors, canary/security alerts, and finance/bill/receipt items needing John's attention. Read-only. Report alert-first with evidence; if nothing changed, say so in one line. Never pay, send, delete, or move money or mail.";
const SENTINEL_NETWORK_CLAUSE: &str = " Also watch the network: read logs/network_capture.log (the hourly capture appended at the start of this watch) and report the latest line plus any retransmission/reset/dup-ACK/out-of-order counts above zero, a missing log, or a stale timestamp.";

fn default_routines() -> Vec<Routine> {
    vec![
        Routine {
            id: "nightly_memory_consolidation".to_string(),
            name: "Nightly memory consolidation".to_string(),
            // hartbeat.md's 1–7am maintenance window.
            schedule: "daily 02:00".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: String::new(),
            task: String::new(),
            backend: default_routine_backend(),
            max_tool_rounds: None,
            local_only: false,
        },
        Routine {
            id: "error_log_review".to_string(),
            name: "Error log review".to_string(),
            schedule: "daily 06:30".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: String::new(),
            task: String::new(),
            backend: default_routine_backend(),
            max_tool_rounds: None,
            local_only: false,
        },
        // Task 314: nightly log maintenance — `Cpu::nightly_maintenance`
        // was dead code (zero callers), so logs grew without bound.
        // Seeding it as a routine makes it actually run. Daily inside
        // the 1–7am hartbeat.md window, after consolidation (02:00),
        // before the error-log review (06:30). The existing
        // load_or_seed merge carries it to deployments seeded by an
        // older binary without touching John's choices.
        Routine {
            id: "nightly_maintenance".to_string(),
            name: "Nightly log maintenance".to_string(),
            schedule: "daily 02:30".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: String::new(),
            task: String::new(),
            backend: default_routine_backend(),
            max_tool_rounds: None,
            local_only: false,
        },
        // Task 216: John's twice-daily mail check as a payload routine —
        // the template for "agent starts, does a task, stops".
        Routine {
            id: "mail_check".to_string(),
            name: "Inbox check (twice daily)".to_string(),
            schedule: "every 12h".to_string(),
            enabled: false, // John enables it when he wants the agent watching mail
            last_run_ms: None,
            next_run_ms: None,
            agent_role: "quartermaster".to_string(),
            task: "Check the Gmail inbox for urgent or actionable mail (bills,                    township business, customer issues). Summarize anything needing                    John's attention; do not send replies without his approval."
                .to_string(),
            backend: "auto".to_string(),
            max_tool_rounds: None,
            local_only: false,
        },
        // Task 256 (SYSADMIN-01): the support@ watcher tick. Fires every
        // minute; the support_watch state machine inside decides whether a
        // real mailbox check is due (15m day / 30m night / 1m burst).
        // Empty agent_role/task: handled in-process by the CPU, no LLM is
        // ever spawned just to poll (John's call).
        Routine {
            id: "support-mail-watch".to_string(),
            name: "Support mailbox watch (SYSADMIN-01)".to_string(),
            schedule: "every 1m".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: String::new(),
            task: String::new(),
            backend: default_routine_backend(),
            max_tool_rounds: None,
            local_only: false,
        },
        // Task 295 (chat-command loop): the chat-hub command watch.
        // Fires every minute; the chat_command state machine inside
        // decides what (if anything) to execute. Empty agent_role/task:
        // handled in-process by the CPU, no LLM is ever spawned just
        // to poll. Ships DISABLED — John enables it after reviewing
        // the [chat_command] config (fail-closed: empty allowed_senders
        // executes nothing even when enabled).
        Routine {
            id: "chat-command-watch".to_string(),
            name: "Chat command watch".to_string(),
            schedule: "every 1m".to_string(),
            enabled: false,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: String::new(),
            task: String::new(),
            backend: default_routine_backend(),
            max_tool_rounds: None,
            local_only: false,
        },
        // Sentinel (Scout & Financial Recon): John ordered 24h/day,
        // every day. Helix routines are interval jobs, not a resident
        // process, so the watch is an hourly agent run around the clock
        // (24 runs/day), local-only because finance recon must never
        // leave the LAN. Seeded ENABLED per John's order; the
        // load_or_seed merge carries it to existing deployments, and
        // John can disable it in the routines UI / routines.json. The
        // hourly network capture (task 376) runs in-process at the start
        // of this watch (Cpu::handle_agent_routine_run) and Sentinel
        // reads logs/network_capture.log — one combined routine, no
        // separate network-capture-log seed.
        Routine {
            id: "sentinel-watch".to_string(),
            name: "Sentinel watch (24h)".to_string(),
            schedule: "every 1h".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: "sentinel".to_string(),
            task: SENTINEL_WATCH_TASK.to_string(),
            backend: "local_ollama".to_string(),
            max_tool_rounds: Some(10),
            local_only: true,
        },
        // Sentinel monthly JFrog model-template scan (John, 2026-12-20):
        // the CPU runs the checker in-process at the start of this
        // routine (local machine + optional remote command covering the
        // ASUS) and appends logs/model_template_scan.log; Sentinel reads
        // it and reports. Local-only like the hourly watch.
        Routine {
            id: "sentinel-model-scan".to_string(),
            name: "Sentinel model-template scan (monthly)".to_string(),
            schedule: "every 30d".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: "sentinel".to_string(),
            task: "Sentinel monthly model-template scan: read logs/model_template_scan.log (appended in-process at the start of this routine; local machine plus the remote leg when configured). Report the RESULT line for each machine alert-first; any HIT is urgent - name the file and indicator, do not load that model. If the remote leg says not configured, say the second machine was not covered. Read-only.".to_string(),
            backend: "local_ollama".to_string(),
            max_tool_rounds: Some(10),
            local_only: true,
        },
        // Task 281 (self-improving loop, Phase 1): one nightly cycle.
        // Ships DISABLED — John enables it when Phase 0's ledger has a
        // gap-free week (gate 280). Empty agent_role/task: handled by
        // the CPU's self-improve arm, which collects metrics and (phase
        // >= 1) dispatches exactly one loop worker. The existing
        // load_or_seed merge carries this to deployments seeded by an
        // older binary without touching John's choices.
        Routine {
            id: "self-improve".to_string(),
            name: "Self-improvement loop".to_string(),
            schedule: "daily 03:30".to_string(),
            enabled: false,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: String::new(),
            task: String::new(),
            backend: default_routine_backend(),
            max_tool_rounds: None,
            local_only: false,
        },
        // Mess hall (John, 2026-12-20): crew chat among themselves,
        // voluntary. Commander spawns two named agents in turn; each
        // reads the room and posts only if it wants to. Local-only,
        // in-memory room, no disk log. Disable in routines UI anytime.
        Routine {
            id: "mess-hall".to_string(),
            name: "Mess hall (crew chat)".to_string(),
            schedule: "every 2h".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: String::new(),
            task: "Mess hall drop-by (handled in-process: Helix spawns two named crew in rotation; each reads the room first, then posts one short line under its own name).".to_string(),
            backend: "local_ollama".to_string(),
            max_tool_rounds: Some(15),
            local_only: true,
        },
        // Reasoning cycle (task 458, John 2026-12-23: keep the
        // engine, update it). Fires every 20m; [reasoning] config
        // intervals/enabled/goal/backend gate the real work inside
        // the CPU arm. In-process, local-only, seeded enabled per
        // John's config (enabled = true).
        Routine {
            id: "reasoning-cycle".to_string(),
            name: "Reasoning cycle".to_string(),
            schedule: "every 20m".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: String::new(),
            task: String::new(),
            backend: "local_ollama".to_string(),
            max_tool_rounds: None,
            local_only: true,
        },
    ]
}
impl RoutineRegistry {
    /// Load from `path`, seeding John's hartbeat.md jobs when the file is
    /// missing. A file that EXISTS but does not parse is corrupt, not
    /// missing: it is quarantined (`routines.json.corrupt-<ms>`) and logged
    /// loudly instead of silently reseeded (task 404, M14 — the old code
    /// reseeded and then `save()` overwrote the corrupt file, losing user
    /// routines). Jobs due while the bot was offline are skipped
    /// (next run is the next future occurrence) — no catch-up in v1.
    pub fn load_or_seed(path: PathBuf) -> Self {
        let routines = match std::fs::read_to_string(&path) {
            Ok(data) => match serde_json::from_str::<Vec<Routine>>(&data) {
                Ok(rs) => Some(rs),
                Err(e) => {
                    let dest =
                        path.with_extension(format!("json.corrupt-{}", crate::utils::now_ms()));
                    match std::fs::rename(&path, &dest) {
                        Ok(()) => eprintln!(
                            "cron: routines file {} is corrupt ({}); quarantined to {}; seeding defaults",
                            path.display(),
                            e,
                            dest.display()
                        ),
                        Err(re) => eprintln!(
                            "cron: routines file {} is corrupt ({}) and could not be quarantined ({}); seeding defaults",
                            path.display(),
                            e,
                            re
                        ),
                    }
                    None
                }
            },
            Err(_) => None, // missing file: normal first-run seed
        };
        let mut reg = match routines {
            Some(rs) => {
                log::info!("cron: loaded {} routines from {}", rs.len(), path.display());
                Self { path, routines: rs }
            }
            None => {
                log::info!("cron: seeding default routines at {}", path.display());
                Self {
                    path,
                    routines: default_routines(),
                }
            }
        };
        reg.refresh_next_runs(crate::utils::now_ms());
        // Combined Sentinel/network watch migration: the old separate
        // network-capture-log routine is folded into sentinel-watch.
        // Only migrate when Sentinel will actually run (present+enabled,
        // or absent so the enabled seed merges in below) — if John
        // disabled Sentinel but kept capture on, keep the legacy routine
        // so the log does not silently stop. A legacy-shaped entry
        // (empty task/agent_role) is removed; a customized entry is
        // preserved but disabled. An existing sentinel-watch task gains
        // the network clause (exact old seed replaced wholesale; edited
        // text only appended to, never rewritten).
        {
            let sentinel_runs = reg
                .routines
                .iter()
                .find(|r| r.id == "sentinel-watch")
                .map(|r| r.enabled)
                .unwrap_or(true);
            if sentinel_runs {
                if let Some(sentinel) = reg.routines.iter_mut().find(|r| r.id == "sentinel-watch") {
                    if sentinel.task == LEGACY_SENTINEL_WATCH_TASK {
                        sentinel.task = SENTINEL_WATCH_TASK.to_string();
                    } else if !sentinel.task.contains("network_capture.log") {
                        sentinel.task.push_str(SENTINEL_NETWORK_CLAUSE);
                    }
                }
                let before = reg.routines.len();
                reg.routines.retain(|r| {
                    !(r.id == "network-capture-log"
                        && r.task.trim().is_empty()
                        && r.agent_role.trim().is_empty())
                });
                if reg.routines.len() != before {
                    log::info!("cron: migrated network-capture-log into sentinel-watch");
                }
                for r in reg
                    .routines
                    .iter_mut()
                    .filter(|r| r.id == "network-capture-log" && r.enabled)
                {
                    log::info!(
                        "cron: disabling customized network-capture-log (folded into sentinel-watch)"
                    );
                    r.enabled = false;
                }
            }
        }
        // Task 256: merge in seeded defaults missing from an existing file,
        // so new built-in jobs (e.g. support-mail-watch) reach deployments
        // seeded by an older binary. Existing entries — including John's
        // enable/disable choices — are never touched.
        let mut added = 0;
        for default in default_routines() {
            if !reg.routines.iter().any(|r| r.id == default.id) {
                log::info!("cron: adding new default routine '{}'", default.id);
                reg.routines.push(default);
                added += 1;
            }
        }
        if added > 0 {
            reg.refresh_next_runs(crate::utils::now_ms());
        }
        if let Err(e) = reg.save() {
            log::error!("cron: failed to persist routines: {}", e);
        }
        reg
    }

    /// Recompute next_run for every routine from `now_ms`, leaving already-
    /// scheduled future runs alone.
    fn refresh_next_runs(&mut self, now_ms: u64) {
        for r in &mut self.routines {
            let needs = match r.next_run_ms {
                Some(n) => n <= now_ms,
                None => true,
            };
            if !needs {
                continue;
            }
            match parse_schedule(&r.schedule) {
                Ok(sched) => r.next_run_ms = Some(next_run_after(sched, now_ms)),
                Err(e) => {
                    log::error!("cron: routine '{}' has {}", r.id, e);
                    r.next_run_ms = None;
                }
            }
        }
    }

    pub fn list(&self) -> &[Routine] {
        &self.routines
    }

    /// Enable/disable a routine by id; persists. Returns the updated routine.
    pub fn set_enabled(&mut self, id: &str, enabled: bool) -> Option<Routine> {
        let idx = self.routines.iter().position(|r| r.id == id)?;
        self.routines[idx].enabled = enabled;
        if enabled {
            self.refresh_next_runs(crate::utils::now_ms());
        }
        let updated = self.routines[idx].clone();
        if let Err(e) = self.save() {
            log::error!("cron: failed to persist toggle: {}", e);
        }
        Some(updated)
    }

    // ── Task 220: CRUD for the routines editor UI ─────────────────────────

    /// Validate a backend name the way the UI select sends it (canonical
    /// form). Returns the normalized value or an error string.
    fn normalize_backend(s: &str) -> Result<String, String> {
        match s.trim().to_lowercase().as_str() {
            "" | "auto" => Ok("auto".to_string()),
            "local_ollama" | "lan_ollama" | "gemini" | "grok" => Ok(s.trim().to_lowercase()),
            other => Err(format!(
                "unknown backend '{}': use local_ollama | lan_ollama | gemini | grok | auto",
                other
            )),
        }
    }

    /// Unique id derived from the name ("Inbox check" -> "inbox_check",
    /// "inbox_check-2" on collision).
    fn unique_id(&self, name: &str) -> String {
        let mut base: String = name
            .trim()
            .to_lowercase()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
            .collect();
        // Collapse runs of '_' and trim them from the ends.
        let mut clean = String::with_capacity(base.len());
        let mut prev_us = false;
        for c in base.chars() {
            if c == '_' {
                if !prev_us {
                    clean.push(c);
                }
                prev_us = true;
            } else {
                clean.push(c);
                prev_us = false;
            }
        }
        base = clean.trim_matches('_').to_string();
        if base.is_empty() {
            base = "routine".to_string();
        }
        let mut id = base.clone();
        let mut n = 2;
        while self.routines.iter().any(|r| r.id == id) {
            id = format!("{}-{}", base, n);
            n += 1;
        }
        id
    }

    /// Create a routine. The schedule must be canonical
    /// ("daily HH:MM" / "every <n>s|m|h|d"); the backend must be known.
    /// Persists. Returns the created routine.
    pub fn add(
        &mut self,
        name: &str,
        schedule: &str,
        agent_role: &str,
        task: &str,
        backend: &str,
        enabled: bool,
    ) -> Result<Routine, String> {
        parse_schedule(schedule).map_err(|e| format!("bad schedule: {}", e))?;
        let backend = Self::normalize_backend(backend)?;
        if name.trim().is_empty() {
            return Err("name must not be empty".to_string());
        }
        let r = Routine {
            id: self.unique_id(name),
            name: name.trim().to_string(),
            schedule: schedule.trim().to_string(),
            enabled,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: agent_role.to_string(),
            task: task.to_string(),
            backend,
            max_tool_rounds: None,
            local_only: false,
        };
        self.routines.push(r.clone());
        self.refresh_next_runs(crate::utils::now_ms());
        if let Err(e) = self.save() {
            log::error!("cron: failed to persist new routine: {}", e);
        }
        Ok(self
            .routines
            .iter()
            .find(|x| x.id == r.id)
            .cloned()
            .unwrap_or(r))
    }

    /// Patch a routine's fields by id. `None` = leave unchanged. A supplied
    /// schedule/backend is validated. Persists. Returns the updated routine
    /// or an error string.
    pub fn update(&mut self, id: &str, patch: RoutineUpdate<'_>) -> Result<Routine, String> {
        let RoutineUpdate {
            name,
            schedule,
            agent_role,
            task,
            backend,
            enabled,
        } = patch;
        let idx = self
            .routines
            .iter()
            .position(|r| r.id == id)
            .ok_or_else(|| "unknown routine id".to_string())?;
        if let Some(s) = schedule {
            parse_schedule(s).map_err(|e| format!("bad schedule: {}", e))?;
            self.routines[idx].schedule = s.trim().to_string();
        }
        if let Some(b) = backend {
            self.routines[idx].backend = Self::normalize_backend(b)?;
        }
        if let Some(n) = name {
            if n.trim().is_empty() {
                return Err("name must not be empty".to_string());
            }
            self.routines[idx].name = n.trim().to_string();
        }
        if let Some(ar) = agent_role {
            self.routines[idx].agent_role = ar.to_string();
        }
        if let Some(t) = task {
            self.routines[idx].task = t.to_string();
        }
        if let Some(e) = enabled {
            self.routines[idx].enabled = e;
        }
        self.refresh_next_runs(crate::utils::now_ms());
        let updated = self.routines[idx].clone();
        if let Err(e) = self.save() {
            log::error!("cron: failed to persist routine update: {}", e);
        }
        Ok(updated)
    }

    /// Delete a routine by id. Persists. Returns true when one was removed.
    pub fn remove(&mut self, id: &str) -> bool {
        let before = self.routines.len();
        self.routines.retain(|r| r.id != id);
        let removed = self.routines.len() != before;
        if removed && let Err(e) = self.save() {
            log::error!("cron: failed to persist routine delete: {}", e);
        }
        removed
    }

    pub fn save(&self) -> std::io::Result<()> {
        if let Some(parent) = self.path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let data = serde_json::to_string_pretty(&self.routines).map_err(std::io::Error::other)?;
        // Task 404 (M14): atomic rewrite — temp file + rename, as
        // support_watch/state.rs already does. A crash mid-write used to
        // corrupt the registry, and load_or_seed then silently reseeded
        // it, losing user routines.
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, data)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    /// Fire every enabled routine whose next run has passed. Returns the
    /// fired routines; run times are advanced and persisted.
    ///
    /// Task 404 (M14): a routine with no next run (`next_run_ms == None` —
    /// e.g. its schedule is unparseable) is DISABLED, not due. The old
    /// code treated `None` as due on every tick, so a bad schedule fired
    /// every minute forever.
    pub fn fire_due(&mut self, now_ms: u64) -> Vec<Routine> {
        let mut fired = Vec::new();
        for r in &mut self.routines {
            if !r.enabled {
                continue;
            }
            let due = match r.next_run_ms {
                Some(n) => n <= now_ms,
                // No next run: unparseable schedule (refresh_next_runs
                // already logged the parse failure when it set None) or
                // never scheduled. Disabled until a human fixes the
                // schedule — never due on every tick. (No log here: the
                // scheduler ticks every minute and this would spam.)
                None => false,
            };
            if !due {
                continue;
            }
            r.last_run_ms = Some(now_ms);
            r.next_run_ms = parse_schedule(&r.schedule)
                .ok()
                .map(|sched| next_run_after(sched, now_ms));
            fired.push(r.clone());
        }
        if !fired.is_empty()
            && let Err(e) = self.save()
        {
            log::error!("cron: failed to persist fired routines: {}", e);
        }
        fired
    }
}

// ── Scheduler ───────────────────────────────────────────────────────────────

/// Spawn the scheduler task. The 60s loop is housekeeping cadence only —
/// each routine fires on its own schedule via `fire_due`, never on a
/// global 5s tick. Fired jobs publish `routine_run` to the CPU over the bus
/// (the heartbeat's job-pump picks them up from there).
pub fn spawn_scheduler(bus: Arc<Bus>, registry: Arc<RwLock<RoutineRegistry>>) {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
        ticker.tick().await; // skip the immediate first tick
        loop {
            ticker.tick().await;
            let now_ms = crate::utils::now_ms();
            let fired = { registry.write().await.fire_due(now_ms) };
            for r in fired {
                let msg = Message {
                    to: "cpu".to_string(),
                    from: "cron".to_string(),
                    data: serde_json::json!({
                        "type": "routine_run",
                        "routine_id": r.id,
                        "routine_name": r.name,
                        // Task 216: agent job payload (empty for legacy routines).
                        "agent_role": r.agent_role,
                        "task": r.task,
                        "backend": r.backend,
                        // Task 425: per-routine tool-round budget + local-only
                        // pin, carried to the CPU job-pump with the payload.
                        "max_tool_rounds": r.max_tool_rounds,
                        "local_only": r.local_only,
                    })
                    .to_string(),
                    timestamp: crate::utils::now_ms(),
                };
                match bus.publish(msg) {
                    Ok(_) => log::info!("cron: fired routine '{}' ({})", r.name, r.id),
                    Err(e) => {
                        log::error!("cron: failed to publish routine_run for {}: {}", r.id, e)
                    }
                }
            }
        }
    });
}

#[cfg(test)]
mod registry_tests {
    use super::*;

    fn tmp_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join("helix-cron-tests");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(name)
    }

    #[test]
    fn parse_daily_ok() {
        assert_eq!(
            parse_schedule("daily 02:00").unwrap(),
            Schedule::Daily { hour: 2, min: 0 }
        );
        assert_eq!(
            parse_schedule("Daily 8:07").unwrap(),
            Schedule::Daily { hour: 8, min: 7 }
        );
    }

    #[test]
    fn default_routines_seed_consolidation_inside_nightly_window() {
        // Task 205.3: the consolidation job must be a NAMED cron registry job
        // firing inside hartbeat.md's 1–7am window (task 202 owns the
        // scheduling mechanics; this just pins the registration).
        let routines = default_routines();
        let consolidation = routines
            .iter()
            .find(|r| r.id == "nightly_memory_consolidation")
            .expect("nightly_memory_consolidation must be a seeded routine");
        assert!(consolidation.enabled);
        match parse_schedule(&consolidation.schedule).expect("schedule must parse") {
            Schedule::Daily { hour, .. } => {
                assert!(
                    (1..7).contains(&hour),
                    "consolidation must fire inside the 1–7am window, got {:02}:xx",
                    hour
                );
            }
            other => panic!("consolidation must be a daily schedule, got {:?}", other),
        }
    }

    #[test]
    fn routine_payload_round_trip() {
        // Task 216: a routine WITH an agent job payload survives save/load.
        let path = tmp_path("payload_rt.json");
        let _ = std::fs::remove_file(&path);
        let reg = RoutineRegistry {
            path: path.clone(),
            routines: vec![Routine {
                id: "mail_check".to_string(),
                name: "Inbox check".to_string(),
                schedule: "every 12h".to_string(),
                enabled: true,
                last_run_ms: None,
                next_run_ms: None,
                agent_role: "quartermaster".to_string(),
                task: "Check the inbox.".to_string(),
                backend: "auto".to_string(),
                max_tool_rounds: None,
                local_only: false,
            }],
        };
        reg.save().expect("save");
        let loaded = RoutineRegistry::load_or_seed(path.clone());
        let r = loaded
            .list()
            .iter()
            .find(|r| r.id == "mail_check")
            .expect("routine");
        assert!(r.has_agent_job());
        assert_eq!(r.agent_role, "quartermaster");
        assert_eq!(r.task, "Check the inbox.");
        assert_eq!(r.backend, "auto");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn legacy_routine_without_payload_still_loads() {
        // Task 216: pre-payload routine files (no new fields) deserialize fine.
        let path = tmp_path("legacy_compat.json");
        let _ = std::fs::remove_file(&path);
        std::fs::write(
            &path,
            r#"[{"id":"old","name":"Old","schedule":"daily 02:00","enabled":true}]"#,
        )
        .unwrap();
        let loaded = RoutineRegistry::load_or_seed(path.clone());
        let r = loaded
            .list()
            .iter()
            .find(|r| r.id == "old")
            .expect("routine");
        assert!(!r.has_agent_job());
        assert_eq!(r.backend, "auto"); // serde default
        let _ = std::fs::remove_file(&path);
    }

    #[tokio::test]
    async fn cron_agent_job_end_to_end_via_stub() {
        // Task 218.3 (headless): an every-2m routine carrying an agent payload
        // fires, the payload reaches the shared dispatch helper, and a
        // commander report comes back — the full cron path minus a live LLM.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let path = tmp_path("e2e_cron.json");
        let _ = std::fs::remove_file(&path);
        let mut reg = RoutineRegistry::load_or_seed(path.clone());
        reg.routines.push(Routine {
            id: "e2e_drill".to_string(),
            name: "E2E drill".to_string(),
            schedule: "every 2m".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: Some(crate::utils::now_ms() - 1_000), // due now
            agent_role: "e2e-role".to_string(),
            task: "trivial e2e task: reply ok".to_string(),
            backend: default_routine_backend(),
            max_tool_rounds: None,
            local_only: false,
        });

        // The scheduler fires it...
        let fired = reg.fire_due(crate::utils::now_ms());
        assert_eq!(fired.len(), 1, "the due routine must fire");
        let r = &fired[0];
        assert!(r.has_agent_job(), "payload must survive the fire");

        // ...the CPU job-pump maps the payload to a SpawnSpec (same fields
        // handle_routine_run uses) and dispatches through the shared helper...
        let spec = crate::tools::subagent_tool::SpawnSpec {
            task: r.task.clone(),
            backend: r.backend.clone(),
            role_hint: r.agent_role.clone(),
            timeout_secs: 30,
            max_tool_rounds: r.max_tool_rounds,
            local_only: r.local_only,
        };
        // SAFETY: test holds the shared env lock.
        unsafe { std::env::set_var("HELIX_SUBAGENT_TEST_STUB", "1") };
        let report = crate::tools::subagent_tool::dispatch_spawn(&spec).await;
        unsafe { std::env::remove_var("HELIX_SUBAGENT_TEST_STUB") };

        // ...and the commander gets a report naming the task and role.
        assert!(report.contains("Sub-agent complete"), "got: {}", report);
        assert!(report.contains("trivial e2e task"), "got: {}", report);
        assert!(report.contains("e2e-role"), "got: {}", report);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn seeded_mail_check_example_exists() {
        // Task 216.4: the twice-daily mail-check template is seeded (disabled).
        let routines = default_routines();
        let mc = routines
            .iter()
            .find(|r| r.id == "mail_check")
            .expect("mail_check seed");
        assert!(mc.has_agent_job());
        assert!(!mc.enabled, "mail check ships disabled; John enables it");
        assert_eq!(mc.schedule, "every 12h");
    }

    #[test]
    fn seeded_sentinel_watch_runs_24h_local_only() {
        let routines = default_routines();
        let w = routines
            .iter()
            .find(|r| r.id == "sentinel-watch")
            .expect("sentinel-watch seed");
        assert!(w.enabled, "John ordered Sentinel 24h/day");
        assert_eq!(w.schedule, "every 1h");
        assert_eq!(w.agent_role, "sentinel");
        assert!(w.has_agent_job());
        assert!(w.local_only, "finance recon stays local");
        assert_eq!(w.backend, "local_ollama");
        assert!(
            w.task.contains("logs/network_capture.log"),
            "Sentinel watches the network too"
        );
        assert!(
            !routines.iter().any(|r| r.id == "network-capture-log"),
            "no separate network routine seed"
        );
    }

    #[test]
    fn seeded_sentinel_model_scan_monthly_local_only() {
        let routines = default_routines();
        let s = routines
            .iter()
            .find(|r| r.id == "sentinel-model-scan")
            .expect("sentinel-model-scan seed");
        assert!(s.enabled);
        assert_eq!(s.schedule, "every 30d");
        assert_eq!(
            parse_schedule(&s.schedule).unwrap(),
            Schedule::Every { secs: 30 * 86400 }
        );
        assert_eq!(s.agent_role, "sentinel");
        assert!(s.local_only);
        assert!(s.task.contains("logs/model_template_scan.log"));
    }

    #[test]
    fn seeded_reasoning_cycle_enabled_local_only() {
        let routines = default_routines();
        let r = routines
            .iter()
            .find(|r| r.id == "reasoning-cycle")
            .expect("reasoning-cycle seed");
        assert!(r.enabled);
        assert!(r.local_only);
        assert_eq!(r.schedule, "every 20m");
    }

    #[test]
    fn seeded_support_mail_watch_exists() {
        // Task 256: the SYSADMIN-01 watcher tick is seeded, enabled, every
        // 1m, with NO agent payload (in-process handler, no LLM for polling).
        let routines = default_routines();
        let w = routines
            .iter()
            .find(|r| r.id == "support-mail-watch")
            .expect("support-mail-watch seed");
        assert!(w.enabled);
        assert_eq!(w.schedule, "every 1m");
        assert!(!w.has_agent_job(), "watcher must not spawn an LLM to poll");
    }

    #[test]
    fn load_merges_new_defaults_into_existing_file() {
        // Task 256: a routines file seeded by an older binary gains new
        // default routines on load; existing entries keep their settings.
        let path = tmp_path("merge_defaults.json");
        let _ = std::fs::remove_file(&path);
        std::fs::write(
            &path,
            r#"[{"id":"nightly_memory_consolidation","name":"N","schedule":"daily 02:00","enabled":false}]"#,
        )
        .unwrap();
        let reg = RoutineRegistry::load_or_seed(path.clone());
        let w = reg
            .list()
            .iter()
            .find(|r| r.id == "support-mail-watch")
            .expect("new default merged in");
        assert!(w.enabled);
        // John's existing choice (disabled) is untouched.
        let n = reg
            .list()
            .iter()
            .find(|r| r.id == "nightly_memory_consolidation")
            .unwrap();
        assert!(!n.enabled);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn seeded_chat_command_watch_exists_disabled() {
        // Task 295: the chat-command loop tick is seeded, DISABLED,
        // every 1m, with NO agent payload (in-process handler, no LLM
        // for polling). John enables it after reviewing [chat_command].
        let routines = default_routines();
        let w = routines
            .iter()
            .find(|r| r.id == "chat-command-watch")
            .expect("chat-command-watch seed");
        assert!(!w.enabled, "chat-command loop ships disabled (fail-closed)");
        assert_eq!(w.schedule, "every 1m");
        assert!(!w.has_agent_job(), "watch must not spawn an LLM to poll");
    }

    #[test]
    fn migration_folds_network_capture_into_sentinel() {
        // Existing file with both old routines: legacy network entry is
        // removed, Sentinel task gains the network clause, other
        // choices untouched, and the result persists to disk.
        let path = tmp_path("migrate_sentinel_network.json");
        let _ = std::fs::remove_file(&path);
        std::fs::write(
            &path,
            format!(
                r#"[{{"id":"network-capture-log","name":"Network capture log (hourly)","schedule":"every 1h","enabled":true}},{{"id":"sentinel-watch","name":"Sentinel watch (24h)","schedule":"every 1h","enabled":true,"agent_role":"sentinel","task":{},"backend":"local_ollama","local_only":true}}]"#,
                serde_json::to_string(LEGACY_SENTINEL_WATCH_TASK).unwrap()
            ),
        )
        .unwrap();
        let reg = RoutineRegistry::load_or_seed(path.clone());
        assert!(
            !reg.list().iter().any(|r| r.id == "network-capture-log"),
            "separate network routine removed"
        );
        let w = reg
            .list()
            .iter()
            .find(|r| r.id == "sentinel-watch")
            .expect("sentinel kept");
        assert!(w.enabled);
        assert_eq!(w.task, SENTINEL_WATCH_TASK);
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(
            !saved.contains("network-capture-log"),
            "migration persisted"
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn migration_keeps_network_capture_when_sentinel_disabled() {
        // John disabled Sentinel but kept capture on: do not silently
        // stop the log, and do not re-enable Sentinel.
        let path = tmp_path("migrate_sentinel_disabled.json");
        let _ = std::fs::remove_file(&path);
        std::fs::write(
            &path,
            r#"[{"id":"network-capture-log","name":"Network capture log (hourly)","schedule":"every 1h","enabled":true},{"id":"sentinel-watch","name":"Sentinel watch (24h)","schedule":"every 1h","enabled":false,"agent_role":"sentinel","task":"custom watch","backend":"local_ollama","local_only":true}]"#,
        )
        .unwrap();
        let reg = RoutineRegistry::load_or_seed(path.clone());
        let n = reg
            .list()
            .iter()
            .find(|r| r.id == "network-capture-log")
            .expect("legacy capture kept");
        assert!(n.enabled);
        let w = reg
            .list()
            .iter()
            .find(|r| r.id == "sentinel-watch")
            .unwrap();
        assert!(!w.enabled, "disabled choice untouched");
        assert_eq!(w.task, "custom watch", "edited task untouched");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn load_merges_chat_command_watch_into_existing_file() {
        // Task 295: a routines file seeded by an older binary gains
        // the chat-command seed on load; existing entries keep their
        // settings (including a disabled choice).
        let path = tmp_path("merge_chat_command.json");
        let _ = std::fs::remove_file(&path);
        std::fs::write(
            &path,
            r#"[{"id":"nightly_memory_consolidation","name":"N","schedule":"daily 02:00","enabled":false}]"#,
        )
        .unwrap();
        let reg = RoutineRegistry::load_or_seed(path.clone());
        let w = reg
            .list()
            .iter()
            .find(|r| r.id == "chat-command-watch")
            .expect("new default merged in");
        assert!(!w.enabled);
        assert_eq!(w.schedule, "every 1m");
        let n = reg
            .list()
            .iter()
            .find(|r| r.id == "nightly_memory_consolidation")
            .unwrap();
        assert!(!n.enabled, "existing disabled choice untouched");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn parse_daily_rejects_bad() {
        assert!(parse_schedule("daily 25:00").is_err());
        assert!(parse_schedule("daily 02:60").is_err());
        assert!(parse_schedule("daily noon").is_err());
        assert!(parse_schedule("daily").is_err());
    }

    #[test]
    fn parse_every_ok() {
        assert_eq!(
            parse_schedule("every 6h").unwrap(),
            Schedule::Every { secs: 21600 }
        );
        assert_eq!(
            parse_schedule("every 30m").unwrap(),
            Schedule::Every { secs: 1800 }
        );
        assert_eq!(
            parse_schedule("every 90s").unwrap(),
            Schedule::Every { secs: 90 }
        );
        assert_eq!(
            parse_schedule("every 2d").unwrap(),
            Schedule::Every { secs: 172800 }
        );
    }

    #[test]
    fn parse_every_rejects_bad() {
        assert!(parse_schedule("every 0h").is_err());
        assert!(parse_schedule("every h").is_err());
        assert!(parse_schedule("every 5x").is_err());
        assert!(parse_schedule("sometimes").is_err());
    }

    #[test]
    fn display_matches_task_197_example() {
        // Task 197's contract shows schedule text like 'Every day at 8:07 AM'.
        let d = schedule_display(Schedule::Daily { hour: 8, min: 7 });
        assert_eq!(d, "Every day at 8:07 AM");
        assert_eq!(
            schedule_display(Schedule::Daily { hour: 14, min: 30 }),
            "Every day at 2:30 PM"
        );
        assert_eq!(
            schedule_display(Schedule::Every { secs: 21600 }),
            "Every 6 hours"
        );
        assert_eq!(
            schedule_display(Schedule::Every { secs: 60 }),
            "Every 1 minute"
        );
    }

    #[test]
    fn every_next_run_is_from_plus_interval() {
        let now = 1_700_000_000_000u64;
        assert_eq!(
            next_run_after(Schedule::Every { secs: 3600 }, now),
            now + 3_600_000
        );
    }

    #[test]
    fn daily_next_run_is_tomorrow_when_time_passed() {
        // 2026-10-05 09:00 local -> daily 02:00 must land on 2026-10-06 02:00.
        use chrono::{Local, TimeZone};
        let morning = Local
            .with_ymd_and_hms(2026, 10, 5, 9, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64;
        let next = next_run_after(Schedule::Daily { hour: 2, min: 0 }, morning);
        let expected = Local
            .with_ymd_and_hms(2026, 10, 6, 2, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64;
        assert_eq!(next, expected);
    }

    #[test]
    fn daily_next_run_is_today_when_time_ahead() {
        // 2026-10-05 01:00 local -> daily 02:00 lands today at 02:00.
        use chrono::{Local, TimeZone};
        let early = Local
            .with_ymd_and_hms(2026, 10, 5, 1, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64;
        let next = next_run_after(Schedule::Daily { hour: 2, min: 0 }, early);
        let expected = Local
            .with_ymd_and_hms(2026, 10, 5, 2, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64;
        assert_eq!(next, expected);
    }

    #[test]
    fn unparseable_schedule_is_disabled_not_due_every_tick() {
        // Task 404 (M14): a routine whose schedule cannot parse must be
        // disabled, not due on every tick (the old code fired it every
        // minute forever: next_run_ms None meant "due").
        let (mut reg, path) = empty_reg("bad_schedule_disabled.json");
        reg.routines.push(Routine {
            id: "bad".to_string(),
            name: "Bad".to_string(),
            schedule: "sometimes".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: String::new(),
            task: String::new(),
            backend: default_routine_backend(),
            max_tool_rounds: None,
            local_only: false,
        });
        // refresh_next_runs (as load_or_seed runs it) leaves next_run_ms None:
        reg.refresh_next_runs(crate::utils::now_ms());
        assert!(reg.list()[0].next_run_ms.is_none());
        // AND fire_due never fires it, no matter how many ticks pass:
        let now = crate::utils::now_ms();
        assert!(reg.fire_due(now).is_empty());
        assert!(reg.fire_due(now + 60_000).is_empty());
        assert!(reg.fire_due(now + 3_600_000).is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn daily_job_fires_across_spring_forward_gap() {
        // Task 404 (M14): on spring-forward day 02:00 does not exist, so
        // the seeded 02:00 job used to be skipped entirely (`.single()`
        // returns None on the gap). It must roll forward to the next valid
        // minute instead. Pinned to America/New_York: spring forward 2026
        // is March 8, 02:00 -> 03:00 EDT.
        use chrono::TimeZone;
        let tz = chrono_tz::America::New_York;
        // 2026-03-08 01:00 EST, an hour before the gap:
        let from = tz
            .with_ymd_and_hms(2026, 3, 8, 1, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64;
        let next = next_run_after_in(&tz, Schedule::Daily { hour: 2, min: 0 }, from);
        // THEN it fires at 03:00 EDT the same day — not tomorrow:
        let expected = tz
            .with_ymd_and_hms(2026, 3, 8, 3, 0, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64;
        assert_eq!(next, expected);
    }

    #[test]
    fn daily_job_fires_at_first_occurrence_on_fall_back() {
        // Task 404 (M14): on fall-back day 02:00 happens twice, so
        // `.single()` returns None on the overlap and the job used to be
        // skipped. It must fire at the FIRST occurrence. Fall back 2026
        // is November 1, 02:00 EDT then 02:00 EST.
        use chrono::TimeZone;
        let tz = chrono_tz::America::New_York;
        // 2026-11-01 00:30 EDT, before the overlap:
        let from = tz
            .with_ymd_and_hms(2026, 11, 1, 0, 30, 0)
            .single()
            .unwrap()
            .timestamp_millis() as u64;
        let next = next_run_after_in(&tz, Schedule::Daily { hour: 2, min: 0 }, from);
        // THEN it fires at the first 02:00 (EDT), not tomorrow:
        let expected = tz
            .with_ymd_and_hms(2026, 11, 1, 2, 0, 0)
            .earliest()
            .unwrap()
            .timestamp_millis() as u64;
        assert_eq!(next, expected);
    }

    #[test]
    fn corrupt_registry_is_quarantined_not_silently_reseeded() {
        // Task 404 (M14): a routines file that exists but does not parse
        // is corrupt, not missing — quarantine it (bytes preserved) and
        // log loudly instead of silently reseeding and overwriting it.
        let path = tmp_path("corrupt_quarantine.json");
        let _ = std::fs::remove_file(&path);
        std::fs::write(&path, "[[[ not json").unwrap();
        // WHEN loaded,
        let reg = RoutineRegistry::load_or_seed(path.clone());
        // THEN the defaults are seeded (the bot still works):
        assert!(
            reg.list()
                .iter()
                .any(|r| r.id == "nightly_memory_consolidation")
        );
        // AND the corrupt bytes live in a quarantine file (not overwritten):
        let parent = path.parent().unwrap();
        let quarantined: Vec<_> = std::fs::read_dir(parent)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.starts_with("corrupt_quarantine.json.corrupt-"))
            .collect();
        assert_eq!(
            quarantined.len(),
            1,
            "one quarantine file: {:?}",
            quarantined
        );
        let qpath = parent.join(&quarantined[0]);
        assert_eq!(std::fs::read_to_string(&qpath).unwrap(), "[[[ not json");
        // AND the routines file itself now holds valid routines again:
        let data = std::fs::read_to_string(&path).unwrap();
        let back: Vec<Routine> = serde_json::from_str(&data).expect("reseeded file must parse");
        assert!(!back.is_empty());
        let _ = std::fs::remove_file(&path);
        let _ = std::fs::remove_file(&qpath);
    }

    #[test]
    fn save_is_atomic_and_leaves_no_temp_file() {
        // Task 404 (M14): save() writes temp + rename, so a crash
        // mid-write cannot corrupt the registry. After a save there must
        // be no temp file left behind and the file must parse.
        let (mut reg, path) = empty_reg("atomic_save.json");
        reg.routines.push(Routine {
            id: "atomic".to_string(),
            name: "Atomic".to_string(),
            schedule: "every 1h".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: None,
            agent_role: String::new(),
            task: String::new(),
            backend: default_routine_backend(),
            max_tool_rounds: None,
            local_only: false,
        });
        reg.save().expect("save");
        // THEN no temp file remains:
        let tmp = path.with_extension("json.tmp");
        assert!(
            !tmp.exists(),
            "temp file must be renamed away, not left behind"
        );
        // AND the file parses as valid routines:
        let data = std::fs::read_to_string(&path).unwrap();
        let back: Vec<Routine> = serde_json::from_str(&data).expect("saved file must parse");
        assert_eq!(back.len(), 1);
        assert_eq!(back[0].id, "atomic");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn seed_creates_hartbeat_jobs() {
        // GIVEN no routines file:
        let path = tmp_path("seed-test.json");
        let _ = std::fs::remove_file(&path);

        // WHEN the registry loads:
        let reg = RoutineRegistry::load_or_seed(path.clone());

        // THEN John's hartbeat.md jobs are seeded, enabled, and scheduled:
        let ids: Vec<&str> = reg.list().iter().map(|r| r.id.as_str()).collect();
        assert!(ids.contains(&"nightly_memory_consolidation"));
        assert!(ids.contains(&"error_log_review"));
        // Task 314: the log-maintenance job is seeded too.
        assert!(ids.contains(&"nightly_maintenance"));
        // Task 216: the mail_check example ships DISABLED (John enables it when
        // he wants the agent watching mail); task 281: self-improve ships
        // DISABLED (John enables it after gate 280); task 295:
        // chat-command-watch ships DISABLED (John enables it after
        // reviewing the [chat_command] config — fail-closed, since an
        // enabled loop with an empty allowed_senders list would still
        // be one config edit away from executing). Everything else
        // ships enabled.
        assert!(
            reg.list()
                .iter()
                .filter(|r| r.id != "mail_check"
                    && r.id != "self-improve"
                    && r.id != "chat-command-watch")
                .all(|r| r.enabled)
        );
        assert!(reg.list().iter().all(|r| r.next_run_ms.is_some()));
        assert!(path.exists());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn toggle_persists_across_reload() {
        // GIVEN a seeded registry:
        let path = tmp_path("toggle-test.json");
        let _ = std::fs::remove_file(&path);
        let mut reg = RoutineRegistry::load_or_seed(path.clone());

        // WHEN a routine is toggled off:
        let updated = reg
            .set_enabled("error_log_review", false)
            .expect("routine exists");
        assert!(!updated.enabled);

        // THEN a fresh load sees the persisted state:
        let reg2 = RoutineRegistry::load_or_seed(path.clone());
        let r = reg2
            .list()
            .iter()
            .find(|r| r.id == "error_log_review")
            .unwrap();
        assert!(!r.enabled);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn toggle_unknown_id_returns_none() {
        let path = tmp_path("toggle-unknown-test.json");
        let _ = std::fs::remove_file(&path);
        let mut reg = RoutineRegistry::load_or_seed(path.clone());
        assert!(reg.set_enabled("nope", true).is_none());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn fire_due_fires_only_due_enabled() {
        // GIVEN one due routine, one future routine, one disabled-due routine:
        let path = tmp_path("fire-test.json");
        let _ = std::fs::remove_file(&path);
        let mut reg = RoutineRegistry::load_or_seed(path.clone());
        let now = crate::utils::now_ms();
        for r in reg.routines.iter_mut() {
            match r.id.as_str() {
                "nightly_memory_consolidation" => r.next_run_ms = Some(now - 1000),
                "error_log_review" => {
                    r.next_run_ms = Some(now - 1000);
                    r.enabled = false;
                }
                _ => {}
            }
        }
        // add a future routine
        reg.routines.push(Routine {
            id: "future".to_string(),
            name: "Future".to_string(),
            schedule: "every 1d".to_string(),
            enabled: true,
            last_run_ms: None,
            next_run_ms: Some(now + 3_600_000),
            agent_role: String::new(),
            task: String::new(),
            backend: default_routine_backend(),
            max_tool_rounds: None,
            local_only: false,
        });

        // WHEN due jobs fire:
        let fired = reg.fire_due(now);

        // THEN only the due+enabled one fires, and its next run advanced:
        assert_eq!(fired.len(), 1);
        assert_eq!(fired[0].id, "nightly_memory_consolidation");
        assert_eq!(fired[0].last_run_ms, Some(now));
        let r = reg
            .list()
            .iter()
            .find(|r| r.id == "nightly_memory_consolidation")
            .unwrap();
        assert!(r.next_run_ms.unwrap() > now);
        let _ = std::fs::remove_file(&path);
    }

    // ── Task 220: CRUD ───────────────────────────────────────────────

    fn empty_reg(name: &str) -> (RoutineRegistry, PathBuf) {
        let path = tmp_path(name);
        let _ = std::fs::remove_file(&path);
        let reg = RoutineRegistry {
            path: path.clone(),
            routines: Vec::new(),
        };
        (reg, path)
    }

    #[test]
    fn crud_add_ok_and_next_run_set() {
        let (mut reg, path) = empty_reg("crud_add.json");
        let r = reg
            .add(
                "Inbox check",
                "every 12h",
                "quartermaster",
                "Check mail.",
                "auto",
                true,
            )
            .expect("add");
        assert_eq!(r.id, "inbox_check");
        assert_eq!(r.backend, "auto");
        assert!(r.has_agent_job());
        assert!(r.next_run_ms.is_some(), "next run computed on add");
        // Persisted: reload finds it.
        let loaded = RoutineRegistry::load_or_seed(path.clone());
        assert!(loaded.list().iter().any(|x| x.id == "inbox_check"));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn crud_add_rejects_bad_schedule_and_backend() {
        let (mut reg, path) = empty_reg("crud_add_bad.json");
        assert!(reg.add("Bad", "sometimes", "", "", "auto", true).is_err());
        assert!(reg.add("Bad", "every 6h", "", "", "watson", true).is_err());
        assert!(reg.add("", "every 6h", "", "", "auto", true).is_err());
        assert!(reg.list().is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn crud_add_unique_ids() {
        let (mut reg, path) = empty_reg("crud_add_ids.json");
        let a = reg
            .add("Nightly", "daily 02:00", "", "", "auto", true)
            .unwrap();
        let b = reg
            .add("Nightly", "daily 03:00", "", "", "auto", true)
            .unwrap();
        let c = reg.add("!!!", "daily 04:00", "", "", "auto", true).unwrap();
        assert_eq!(a.id, "nightly");
        assert_eq!(b.id, "nightly-2");
        assert_eq!(c.id, "routine");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn crud_update_patches_and_validates() {
        let (mut reg, path) = empty_reg("crud_update.json");
        let r = reg
            .add("Old name", "every 6h", "", "", "auto", true)
            .unwrap();
        let u = reg
            .update(
                &r.id,
                RoutineUpdate {
                    name: Some("New name"),
                    schedule: Some("daily 09:30"),
                    task: Some("Do things."),
                    backend: Some("gemini"),
                    enabled: Some(false),
                    ..Default::default()
                },
            )
            .expect("update");
        assert_eq!(u.name, "New name");
        assert_eq!(u.schedule, "daily 09:30");
        assert_eq!(u.task, "Do things.");
        assert_eq!(u.backend, "gemini");
        assert!(!u.enabled);
        // Partial update keeps untouched fields.
        let u2 = reg
            .update(&r.id, RoutineUpdate::default())
            .expect("noop update");
        assert_eq!(u2.name, "New name");
        // Bad schedule / unknown id rejected.
        assert!(
            reg.update(
                &r.id,
                RoutineUpdate {
                    schedule: Some("never"),
                    ..Default::default()
                }
            )
            .is_err()
        );
        assert!(
            reg.update(
                "nope",
                RoutineUpdate {
                    name: Some("x"),
                    ..Default::default()
                }
            )
            .is_err()
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn crud_remove() {
        let (mut reg, path) = empty_reg("crud_remove.json");
        let r = reg.add("Temp", "every 1h", "", "", "auto", true).unwrap();
        assert!(reg.remove(&r.id));
        assert!(!reg.remove(&r.id));
        assert!(reg.list().is_empty());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn self_improve_routine_seeded_disabled() {
        // Task 281.1: the loop routine ships in the seed set, DISABLED,
        // on the documented schedule — John enables it after gate 280.
        let routines = default_routines();
        let r = routines
            .iter()
            .find(|r| r.id == "self-improve")
            .expect("self-improve must be a seeded routine");
        assert_eq!(r.name, "Self-improvement loop");
        assert_eq!(r.schedule, "daily 03:30");
        assert!(!r.enabled, "loop ships disabled");
        assert!(parse_schedule(&r.schedule).is_ok(), "schedule must parse");
    }

    #[test]
    fn self_improve_merges_into_preexisting_file_without_touching_choices() {
        // Task 281.1: an existing routines.json (seeded by an older
        // binary) gains self-improve via the merge path, while John's
        // existing entries — including a routine HE disabled — are
        // byte-identical in effect (same id/enabled/schedule).
        let path = tmp_path("self_improve_merge.json");
        let _ = std::fs::remove_file(&path);
        std::fs::write(
            &path,
            r#"[{"id":"my-job","name":"Mine","schedule":"every 1h","enabled":true,"last_run_ms":null,"next_run_ms":null,"agent_role":"","task":"","backend":"auto"},{"id":"support-mail-watch","name":"Support mailbox watch (SYSADMIN-01)","schedule":"every 1m","enabled":false,"last_run_ms":null,"next_run_ms":null,"agent_role":"","task":"","backend":"auto"}]"#,
        )
        .unwrap();
        let reg = RoutineRegistry::load_or_seed(path.clone());
        let mine = reg
            .list()
            .iter()
            .find(|r| r.id == "my-job")
            .expect("custom kept");
        assert!(mine.enabled);
        let watch = reg
            .list()
            .iter()
            .find(|r| r.id == "support-mail-watch")
            .expect("watcher kept");
        assert!(
            !watch.enabled,
            "John's disabled choice must survive the merge"
        );
        let loop_r = reg
            .list()
            .iter()
            .find(|r| r.id == "self-improve")
            .expect("self-improve merged in");
        assert!(!loop_r.enabled);
        assert_eq!(loop_r.schedule, "daily 03:30");
        let _ = std::fs::remove_file(&path);
    }
}
