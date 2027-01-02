#![allow(dead_code)]

use std::fs;
// use std::env;
// use std::path::Path;
// use std::process::{Command, Stdio};

mod a2a;
mod acp;
mod agents;
mod bayesian;
mod bus;
mod canary_watch; // canary tripwire watcher + hub alerts
mod chat_command; // task 295: chat-hub command loop (read-only diagnostics)
mod chat_history;
mod cobblejr; // task 426: Cobble-jr as a fourth backend via hub dispatch (v1+v2)
mod config;
mod context_compressor; // task 490: per-model context limit + compress_at
mod cpu;
mod cron;
mod emotion; // task 446
mod eval_lab; // task 505: harness eval lab core (phase B1)
mod exec_log; // durable execution log (append-only JSONL + crash-resume scan)
mod filing_cabinet; // task 485: web upload/download storage (phase 1 task 476)
mod hooks;
mod io;
mod mcp_client;
mod memory;
mod mess_hall; // agent mess hall: voluntary crew chat, in-memory only
mod model_template_check; // JFrog model-template checker (Sentinel monthly)
mod network_capture; // task 376: hourly network capture log (24h archive)
mod node_result;
mod okf;
mod persona;
mod pillars; // tasks 467+: agent pillars (goals/self-model/trust)
mod planning;
mod problem_dag; // task 465: checker-gated problem decomposition
mod reasoning;
mod reliability; // task 466: reliability compare + context audit
mod reporting_chain; // task 511: crew reporting chain + ledger
mod router;
mod security;
mod self_improve;
mod skill_index; // task 495: SKILL.md index-card loader
mod skills;
mod ssh;
mod support_watch;
mod task_list; // M28 (task 415): task-list validator
mod tool_log; // task 489: durable redacted logs/tool_calls.jsonl
mod tool_refs; // task 503: reference-based tool results (phase A1)
mod tools;
mod trajectory; // task 482: ATIF-v1.8 trajectory.json export (off hot path)
mod utils;
mod voice;

#[tokio::main]
async fn main() {
    // Task 265 — logging policy, read before adding a print:
    // - `println!` / `eprintln!` = USER-FACING CLI output only: the
    //   startup banner, "Using config file", ACP-mode CLI messages, and
    //   standalone-bin output (installer). These go to the operator.
    // - `log::{info,debug,warn,error}` = ALL server diagnostics. They
    //   flow through env_logger (RUST_LOG) to stderr → journal.
    // - NEVER log content: no secret values, no mail bodies/subjects,
    //   no chat text, no tool args/results, no config file lines, no
    //   bus message data. Log names, keys, paths, counts, lengths.
    //   (Config parse/shape errors are deliberately NOT logged: their
    //   Display echoes the offending file line.)
    //
    // M18 (tasks 406-410 batch 4): the daemon's `println!` /
    // `eprintln!` are all converted to `log::` — the only prints left
    // in production code are the CLI-output sites above plus the
    // standalone bins, the TUI inspector, and the installer-shared
    // helpers. Enforced by the `no_println_in_daemon_code` test in
    // `src/lib.rs` (allowlist + count baseline 112); if it fails on a
    // file you edited, convert the print to `log::`.
    //
    // Task 265: sink the `log` facade before anything that logs. The ACP
    // branch below returns early, so init must come first, not in
    // run_helix(). env_logger writes to stderr, so the ACP JSON-RPC
    // stream on stdout stays clean.
    helix::init_logging();

    // `helix acp` — ACP server mode (Zed / ACP clients drive Helix over
    // stdio). Handled before normal startup; see run_acp_server().
    let args: Vec<String> = std::env::args().collect();
    if args.get(1).map(|s| s.as_str()) == Some("acp") {
        run_acp_server().await;
        return;
    }

    // `helix export-trajectory [path]` — write an ATIF-v1.8
    // trajectory.json snapshot (task 482) and exit. Explicit operator
    // action only; nothing exports on the chat/tool hot path.
    if args.get(1).map(|s| s.as_str()) == Some("export-trajectory") {
        run_export_trajectory(args.get(2).map(String::as_str)).await;
        return;
    }

    // `helix eval --profile NAME [--repeats N] [--eval-dir DIR]
    // [--out DIR]` — harness eval lab (task 505, phase B1). Manual
    // operator action only; no routine, no cloud profiles, no
    // fallback when the pinned backend is down.
    if args.get(1).map(|s| s.as_str()) == Some("eval") {
        run_eval_cli(&args[2..]).await;
        return;
    }

    // Load .env early (for GEMINI_API_KEY etc.)
    let _ = dotenv::dotenv();

    // Task 243: reload persisted chat history before the agent loop starts.
    crate::chat_history::load_from_disk();

    // Permanently fix rustls CryptoProvider (ring) at the absolute earliest point.
    // This resolves conflicts caused by lettre + imap pulling in aws-lc-rs.
    // Task 449: the deprecated ring call lives in one helper (utils).
    crate::utils::install_ring_crypto_provider()
        .expect("Failed to install global rustls crypto provider (ring)");

    run_helix().await;
}

/// `helix acp` entry point: run the ACP server on stdio.
///
/// Opt-in via the `[acp]` config section (`enabled = true`). When disabled
/// (the default) this prints a hint and exits — an ACP server is a
/// remote-control surface and must never start unasked.
///
/// Logging goes to stderr so the JSON-RPC stream on stdout stays clean.
async fn run_acp_server() {
    // Same config resolution as run_helix: first match wins.
    let config_paths = [
        "config.toml",
        "/etc/helix/config.toml",
        "/usr/local/etc/helix/config.toml",
    ];
    let config_str = config_paths
        .iter()
        .find_map(|path| fs::read_to_string(path).ok())
        .unwrap_or_default();

    let acp_cfg = crate::config::acp::AcpConfig::load_from_toml(&config_str);
    if !acp_cfg.is_enabled() {
        eprintln!("ACP server is disabled. Enable it with [acp] enabled = true in config.toml.");
        std::process::exit(2);
    }

    eprintln!(
        "Helix ACP server starting (max_steps={}) — waiting for client on stdio…",
        acp_cfg.max_steps
    );
    let agent = crate::acp::HelixAcpAgent::new(acp_cfg.max_steps);
    if let Err(e) = crate::acp::server::run_acp_stdio(agent).await {
        eprintln!("ACP server error: {:#}", e);
        std::process::exit(1);
    }
}

/// `helix export-trajectory [path]` entry point (task 482).
///
/// Loads the persisted sources a fresh process can see — chat history
/// JSONL, the sub-agent registry file, and the exec log, all resolved
/// under the same runtime dir the daemon uses — then exports through
/// the off-hot-path snapshot path (`spawn_blocking` collection + I/O).
/// Default output is `<runtime_dir>/trajectory.json`. Model name comes
/// from `HELIX_TRAJECTORY_MODEL` when set; Helix has no single default
/// model to claim otherwise. Exits non-zero on failure.
async fn run_export_trajectory(path_arg: Option<&str>) {
    let config_paths = [
        "config.toml",
        "/etc/helix/config.toml",
        "/usr/local/etc/helix/config.toml",
    ];
    let config_path_used = config_paths
        .iter()
        .find(|p| fs::read_to_string(p).is_ok())
        .copied()
        .unwrap_or("none");
    let rt_dir = runtime_dir(config_path_used);
    crate::agents::subagent_registry::set_runtime_dir(rt_dir.clone());
    let _ = crate::agents::subagent_registry::load_registry();
    crate::exec_log::set_runtime_dir(rt_dir.clone());
    crate::chat_history::load_from_disk();

    let path = path_arg
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| rt_dir.join(crate::trajectory::DEFAULT_FILE_NAME));
    let meta = crate::trajectory::ExportMeta {
        model_name: std::env::var("HELIX_TRAJECTORY_MODEL")
            .ok()
            .filter(|m| !m.trim().is_empty()),
        ..crate::trajectory::ExportMeta::default()
    };
    match crate::trajectory::spawn_snapshot_export(path, meta, true).await {
        Ok(Ok(written)) => println!("Wrote ATIF trajectory to {}", written.display()),
        Ok(Err(e)) => {
            eprintln!("trajectory export failed: {e}");
            std::process::exit(1);
        }
        Err(e) => {
            eprintln!("trajectory export task failed: {e}");
            std::process::exit(1);
        }
    }
}

/// `helix eval` entry point (task 505). Reads config for the pinned
/// `[[backends]]` entry only; eval fixtures/profiles come from
/// `eval/` beside the working directory (or `--eval-dir`).
async fn run_eval_cli(args: &[String]) {
    // `helix eval reflect --run DIR [--profile NAME] [--eval-dir DIR]`
    // (task 506, ACE phase C1 Reflector draft; train split only).
    if args.first().map(|s| s.as_str()) == Some("reflect") {
        run_reflect_cli(&args[1..]).await;
        return;
    }
    // `helix eval playbook propose --run DIR [...]` (task 507, ACE
    // phase C2 Curator + held-out gate; proposal only, John merges).
    if args.first().map(|s| s.as_str()) == Some("playbook") {
        if args.get(1).map(|s| s.as_str()) == Some("propose") {
            run_playbook_propose_cli(&args[2..]).await;
        } else {
            eprintln!(
                "usage: helix eval playbook propose --run DIR [--profile NAME] [--eval-dir DIR] [--reuse-reflections] [--no-gate] [--gate-repeats N] [--held-out-only]"
            );
            std::process::exit(2);
        }
        return;
    }
    let mut profile: Option<String> = None;
    let mut repeats = crate::eval_lab::DEFAULT_REPEATS;
    let mut eval_dir = std::path::PathBuf::from("eval");
    let mut out_dir: Option<std::path::PathBuf> = None;
    let mut i = 0;
    while i < args.len() {
        let next = args.get(i + 1).cloned();
        match args[i].as_str() {
            "--profile" => profile = next,
            "--repeats" => {
                repeats = next
                    .as_deref()
                    .and_then(|v| v.parse().ok())
                    .filter(|n| *n > 0)
                    .unwrap_or(crate::eval_lab::DEFAULT_REPEATS)
            }
            "--eval-dir" => {
                if let Some(v) = next {
                    eval_dir = std::path::PathBuf::from(v);
                }
            }
            "--out" => out_dir = next.map(std::path::PathBuf::from),
            other => {
                eprintln!("helix eval: unknown argument '{other}'");
                std::process::exit(2);
            }
        }
        i += 2;
    }
    let Some(profile_name) = profile else {
        eprintln!("usage: helix eval --profile NAME [--repeats N] [--eval-dir DIR] [--out DIR]");
        std::process::exit(2);
    };
    let config_paths = [
        "config.toml",
        "/etc/helix/config.toml",
        "/usr/local/etc/helix/config.toml",
    ];
    // Eval never spawns MCP servers (task 505.6): disable the MCP
    // client for this process instead of handing it the config.
    crate::mcp_client::disable_for_process();
    let config_path = config_paths
        .iter()
        .find(|path| fs::read_to_string(path).is_ok())
        .map(|path| crate::eval_lab::absolutize(std::path::Path::new(path)));
    let config_str = config_path
        .as_ref()
        .and_then(|path| fs::read_to_string(path).ok())
        .unwrap_or_default();
    let out_dir = out_dir.unwrap_or_else(|| {
        std::path::PathBuf::from(format!(
            "eval-runs/{}-{}",
            crate::utils::now_ms(),
            profile_name
        ))
    });
    let cfg = crate::eval_lab::EvalRunConfig {
        eval_dir: crate::eval_lab::absolutize(&eval_dir),
        out_dir: crate::eval_lab::absolutize(&out_dir),
        profile_name,
        repeats,
        config_str,
    };
    match crate::eval_lab::run_eval(&cfg).await {
        Ok(report) => {
            println!(
                "Eval profile {} done: {} runs, report at {}/report.md",
                report.profile,
                report.runs.len(),
                out_dir.display()
            );
        }
        Err(e) => {
            eprintln!("helix eval failed: {e}");
            std::process::exit(1);
        }
    }
}

async fn run_reflect_cli(args: &[String]) {
    let mut run_dir: Option<std::path::PathBuf> = None;
    let mut profile = "desktop".to_string();
    let mut eval_dir = std::path::PathBuf::from("eval");
    let mut i = 0;
    while i < args.len() {
        let next = args.get(i + 1).cloned();
        match args[i].as_str() {
            "--run" => run_dir = next.map(std::path::PathBuf::from),
            "--profile" => {
                if let Some(v) = next {
                    profile = v;
                }
            }
            "--eval-dir" => {
                if let Some(v) = next {
                    eval_dir = std::path::PathBuf::from(v);
                }
            }
            other => {
                eprintln!("helix eval reflect: unknown argument '{other}'");
                std::process::exit(2);
            }
        }
        i += 2;
    }
    let Some(run_dir) = run_dir else {
        eprintln!("usage: helix eval reflect --run DIR [--profile NAME] [--eval-dir DIR]");
        std::process::exit(2);
    };
    crate::mcp_client::disable_for_process();
    let config_str = [
        "config.toml",
        "/etc/helix/config.toml",
        "/usr/local/etc/helix/config.toml",
    ]
    .iter()
    .find_map(|path| {
        let abs = crate::eval_lab::absolutize(std::path::Path::new(path));
        std::fs::read_to_string(abs).ok()
    })
    .unwrap_or_default();
    let cfg = crate::eval_lab::ReflectConfig {
        eval_dir,
        run_dir: run_dir.clone(),
        profile_name: profile,
        config_str,
    };
    match crate::eval_lab::run_reflect(&cfg).await {
        Ok(r) => println!(
            "Reflections: {} draft bullets, {} dropped; see {}/reflections.md",
            r.bullets.len(),
            r.dropped.len(),
            run_dir.display()
        ),
        Err(e) => {
            eprintln!("helix eval reflect failed: {e}");
            std::process::exit(1);
        }
    }
}

/// Config text for eval entry points: first readable of the
/// standard paths, absolutized before any chdir (task 505.4).
fn load_eval_config_str() -> String {
    [
        "config.toml",
        "/etc/helix/config.toml",
        "/usr/local/etc/helix/config.toml",
    ]
    .iter()
    .find_map(|path| {
        let abs = crate::eval_lab::absolutize(std::path::Path::new(path));
        std::fs::read_to_string(abs).ok()
    })
    .unwrap_or_default()
}

async fn run_playbook_propose_cli(args: &[String]) {
    let mut run_dir: Option<std::path::PathBuf> = None;
    let mut profile = "desktop".to_string();
    let mut eval_dir = std::path::PathBuf::from("eval");
    let mut reuse_reflections = false;
    let mut gate = true;
    let mut gate_repeats = crate::eval_lab::GATE_MIN_REPEATS;
    let mut gate_train = true;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--reuse-reflections" => {
                reuse_reflections = true;
                i += 1;
            }
            "--no-gate" => {
                gate = false;
                i += 1;
            }
            "--held-out-only" => {
                gate_train = false;
                i += 1;
            }
            "--run" | "--profile" | "--eval-dir" | "--gate-repeats" => {
                let Some(next) = args.get(i + 1).cloned() else {
                    eprintln!("helix eval playbook propose: {} needs a value", args[i]);
                    std::process::exit(2);
                };
                match args[i].as_str() {
                    "--run" => run_dir = Some(std::path::PathBuf::from(next)),
                    "--profile" => profile = next,
                    "--eval-dir" => eval_dir = std::path::PathBuf::from(next),
                    "--gate-repeats" => {
                        gate_repeats = match next.parse::<usize>() {
                            Ok(n) if n >= crate::eval_lab::GATE_MIN_REPEATS => n,
                            _ => {
                                eprintln!(
                                    "helix eval playbook propose: --gate-repeats must be >= {} (repeats-1 is too noisy to gate on; --no-gate for an ungated draft)",
                                    crate::eval_lab::GATE_MIN_REPEATS
                                );
                                std::process::exit(2);
                            }
                        }
                    }
                    _ => unreachable!(),
                }
                i += 2;
            }
            other => {
                eprintln!("helix eval playbook propose: unknown argument '{other}'");
                std::process::exit(2);
            }
        }
    }
    let Some(run_dir) = run_dir else {
        eprintln!(
            "usage: helix eval playbook propose --run DIR [--profile NAME] [--eval-dir DIR] [--reuse-reflections] [--no-gate] [--gate-repeats N] [--held-out-only]"
        );
        std::process::exit(2);
    };
    crate::mcp_client::disable_for_process();
    let cfg = crate::eval_lab::ProposeConfig {
        eval_dir,
        run_dir,
        profile_name: profile,
        config_str: load_eval_config_str(),
        reuse_reflections,
        gate,
        gate_repeats,
        gate_train,
    };
    match crate::eval_lab::run_playbook_propose(&cfg).await {
        Ok(outcome) => {
            println!(
                "Playbook proposal v{} -> v{}: {} added, {} deduped, {} counter changes, {} prune proposals, {} rejected",
                outcome.current_version,
                outcome.candidate_version,
                outcome.added,
                outcome.deduped,
                outcome.counter_changes,
                outcome.pruned,
                outcome.rejected
            );
            println!("Gate verdict: {}", outcome.gate.status.as_str());
            for reason in &outcome.gate.reasons {
                println!("  {reason}");
            }
            for warning in &outcome.gate.warnings {
                println!("  warning: {warning}");
            }
            println!(
                "Proposal: {}\nDelta: {}",
                outcome.proposal_path.display(),
                outcome.delta_path.display()
            );
            if outcome.gate.status.mergeable() {
                println!(
                    "Mergeable subject to John's PR approval; the tool never writes eval/playbook.md."
                );
            } else {
                println!("NOT mergeable as-is; landing requires John's explicit override in a PR.");
            }
            if outcome.gate.status == crate::eval_lab::GateStatus::Rejected {
                std::process::exit(1);
            }
        }
        Err(e) => {
            eprintln!("helix eval playbook propose failed: {e}");
            std::process::exit(1);
        }
    }
}

/// Directory Helix considers its runtime home: the parent of the config file
/// it actually loaded (task 188). Heartbeat/cron files land here, never in
/// a CWD-relative path that may not be the live one.
fn runtime_dir(config_path_used: &str) -> std::path::PathBuf {
    if config_path_used == "none" {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    } else {
        std::path::Path::new(config_path_used)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.to_path_buf())
            .unwrap_or_else(|| std::path::PathBuf::from("."))
    }
}

async fn run_helix() {
    // Ensure required directories exist very early (prevents panics)
    let _ = std::fs::create_dir_all("logs");
    let _ = std::fs::create_dir_all("/etc/helix/logs");
    let _ = std::fs::create_dir_all("/etc/helix");

    println!("Helix is running...");

    // Try multiple locations for config.toml
    let config_paths = [
        "config.toml",
        "/etc/helix/config.toml",
        "/usr/local/etc/helix/config.toml",
    ];

    let config_str = config_paths
        .iter()
        .find_map(|path| fs::read_to_string(path).ok())
        .unwrap_or_default();

    let config_path_used = config_paths
        .iter()
        .find(|p| fs::read_to_string(p).is_ok())
        .copied()
        .unwrap_or("none");

    println!("Using config file: {}", config_path_used);

    // Dual-deploy coherence: the installer keeps ./config.toml (the primary,
    // under the service WorkingDirectory) and /etc/helix/config.toml as
    // byte-identical copies, primary winning on first-exists-wins. If they
    // ever diverge, say so loudly instead of silently running on one while
    // the operator edits the other.
    if config_path_used == "config.toml" {
        let primary = fs::read("config.toml");
        let fallback = fs::read("/etc/helix/config.toml");
        if let (Ok(a), Ok(b)) = (primary, fallback)
            && a != b
        {
            eprintln!(
                "WARNING: ./config.toml and /etc/helix/config.toml differ — \
                     using ./config.toml (first match); the /etc/helix copy is stale. \
                     Reconcile them or reinstall."
            );
        }
    }

    // Tell the MCP client which file is live, so it reads [mcp] from the same
    // config Helix loaded. "none" (no config anywhere) falls back to the
    // CWD-relative config.toml, matching previous behavior.
    let mcp_config_path = if config_path_used == "none" {
        std::path::PathBuf::from("config.toml")
    } else {
        std::path::PathBuf::from(config_path_used)
    };
    crate::mcp_client::set_config_path(mcp_config_path.clone());
    crate::tools::shell_tool::set_config_path(mcp_config_path.clone());
    // Mini-browser (tasks 350+): the browser reads [browser] from the
    // same live config file.
    crate::io::browser::set_config_path(mcp_config_path);

    if config_str.is_empty() {
        eprintln!("Warning: Could not find config.toml in any standard location.");
    }

    let bus = std::sync::Arc::new(crate::bus::Bus::new());
    // Task 230: let bus-less layers (sub-agent registry) publish UI events.
    crate::bus::set_global_bus(bus.clone());

    // Parse port from config
    let port: u16 = toml::from_str::<toml::Value>(&config_str)
        .ok()
        .and_then(|v| v.get("web")?.get("port")?.as_integer()?.try_into().ok())
        .unwrap_or(8443);

    // ── Parse local backends from config ──────────────────────────────────────
    // Canonical [[backends]]; [[ollama]] is a deprecated alias (merged,
    // duplicate names keep the first entry with a warning). Each entry may
    // carry kind = "ollama"|"openai" (default ollama) + optional api_key /
    // label. Entry names stay server/desktop so ladder/picker/routines are
    // untouched.
    let (ollama_backends, backend_warnings) = crate::io::ollama::parse_backend_configs(&config_str);
    for w in &backend_warnings {
        eprintln!("WARNING: {w}");
    }
    // Task 503: tool-ref spill files never survive a restart.
    crate::tool_refs::sweep_spill_dir();
    // Task 490: register per-model context settings for the compressor.
    for b in &ollama_backends {
        crate::context_compressor::register_model_settings(&b.model, b.context);
    }
    // Task 490: [gemini] context_limit / compress_at, same keys.
    if let Ok(v) = toml::from_str::<toml::Value>(&config_str)
        && let Some(g) = v.get("gemini")
    {
        let limit = g.get("context_limit").and_then(|x| x.as_integer());
        let at = g.get("compress_at").and_then(|x| x.as_float());
        for problem in crate::context_compressor::ContextSettings::validate(limit, at) {
            eprintln!("WARNING: [gemini] {problem}");
        }
        if let Some(model) = g.get("model").and_then(|m| m.as_str()) {
            crate::context_compressor::register_model_settings(
                model,
                crate::context_compressor::ContextSettings::from_config(limit, at),
            );
        }
    }

    println!(
        "=== Parsed local backends ({} total) ===",
        ollama_backends.len()
    );
    for (i, b) in ollama_backends.iter().enumerate() {
        println!(
            "  [{}] name='{}' url='{}' model='{}' kind='{}'",
            i,
            b.name,
            b.url,
            b.model,
            b.kind.as_str()
        );
    }
    if ollama_backends.is_empty() {
        println!("WARNING: No [[backends]] entries found in config!");
    }

    // ── Task 215: commander mode gate ([helix.commander] enabled, default true) ──
    {
        let enabled = toml::from_str::<toml::Value>(&config_str)
            .ok()
            .and_then(|v| v.get("helix")?.get("commander")?.get("enabled")?.as_bool())
            .unwrap_or(true);
        crate::tools::subagent_tool::set_commander_enabled(enabled);
        println!(
            "commander mode: {}",
            if enabled { "enabled" } else { "disabled" }
        );
    }

    // ── Task 233: persona files ([helix.persona] self_author, default false) ──
    // The persona dir is the runtime dir (parent of the loaded config.toml);
    // agent.md / agents/<role>.md resolve there. Self-authoring is strictly
    // opt-in and never writes live files (drafts land as .pending).
    {
        let self_author = toml::from_str::<toml::Value>(&config_str)
            .ok()
            .and_then(|v| {
                v.get("helix")?
                    .get("persona")?
                    .get("self_author")?
                    .as_bool()
            })
            .unwrap_or(false);
        crate::persona::set_self_author_enabled(self_author);
        println!(
            "persona self-authoring: {}",
            if self_author { "enabled" } else { "disabled" }
        );
    }

    // ── Task 217: daily API spend cap ([router] daily_api_cap_usd, default 5.00) ──
    {
        let cap = toml::from_str::<toml::Value>(&config_str)
            .ok()
            .and_then(|v| v.get("router")?.get("daily_api_cap_usd")?.as_float());
        if let Some(v) = cap {
            crate::router::spend::set_daily_api_cap_usd(v);
            println!("daily API spend cap: ${:.2}", v);
        }
        // ── Task 236: cap-exceed behavior ([router] cap_block_on_exceed,
        // default false = warn + continue; true = block paid calls) ──
        let block = toml::from_str::<toml::Value>(&config_str)
            .ok()
            .and_then(|v| v.get("router")?.get("cap_block_on_exceed")?.as_bool())
            .unwrap_or(false);
        crate::router::spend::set_cap_block_on_exceed(block);
    }

    // ── Task 214/217: register Ollama endpoints for the spawn_subagent tool ──
    // Maps [[backends]] entries onto the commander's backend names by matching
    // the entry name. Task 217.1 role decision: "local"/"desktop" -> the fast
    // interactive box (desktop RTX 3060); "lan"/"server" -> the ollama server
    // box (overflow/embeddings). Unmatched entries fall back positionally
    // (task 502: positional fill skips name-assigned entries, so one slot
    // can never be handed the other slot's entry).
    {
        use crate::tools::subagent_tool::{assign_ollama_endpoints, set_ollama_endpoints};
        let (local, lan) = assign_ollama_endpoints(&ollama_backends);
        set_ollama_endpoints(local.clone(), lan.clone());
        println!(
            "spawn_subagent backends: local={} lan={}",
            local
                .map(|e| format!("{} {}", e.url, e.model))
                .unwrap_or_else(|| "(env/default)".to_string()),
            lan.map(|e| format!("{} {}", e.url, e.model))
                .unwrap_or_else(|| "(env/default)".to_string()),
        );
    }

    // ── Heartbeat: construct the live Cpu and drive it on a real tick loop ──
    // Task 199. John's intent: the heartbeat is the drumbeat that keeps the
    // bot busy moving along through different jobs — a scheduler tick that
    // advances queued work, NOT just a liveness ping. Until now nothing
    // ticked in production: Cpu was never constructed, handle_heartbeat had
    // zero callers, and TimeScheduler::start was an uncalled placeholder.
    {
        let heartbeat_interval_secs: u64 = toml::from_str::<toml::Value>(&config_str)
            .ok()
            .and_then(|v| v.get("heartbeat")?.get("interval_seconds")?.as_integer())
            .and_then(|i| u64::try_from(i).ok())
            .filter(|&i| i > 0)
            .unwrap_or(300);

        // Manifest: prefer the runtime dir (task 188); fall back to CWD.
        let rt_dir = runtime_dir(config_path_used);
        // Task 326 (H2): persist the boot marker where count_restarts
        // can see it. main.rs previously only println!d "Helix is
        // running..." to stdout (journal), so count_restarts — which
        // scans <rt>/logs/ for that marker — always returned 0 in
        // production and the loop's "restarts detected" trigger never
        // fired. One marker line per startup, appended to a dedicated
        // file under the runtime logs dir.
        {
            let logs = rt_dir.join("logs");
            let _ = std::fs::create_dir_all(&logs);
            use std::io::Write;
            if let Ok(mut f) = std::fs::OpenOptions::new()
                .create(true)
                .append(true)
                .open(logs.join("boot_marker"))
            {
                let _ = writeln!(f, "Helix is running...");
            }
        }
        let manifest_candidates = [
            rt_dir.join("system_manifest.md"),
            std::path::PathBuf::from("system_manifest.md"),
        ];
        let manifest_path = manifest_candidates
            .iter()
            .find(|p| p.is_file())
            .cloned()
            .unwrap_or_else(|| manifest_candidates[0].clone());
        let manifest_path_str = manifest_path.to_string_lossy().to_string();

        let memory = memory::MemoryManager::new(1000, 500);
        let skills: Box<dyn cpu::interfaces::SkillInterface> =
            Box::new(skills::SkillRegistry::new());

        let mut ollama_router = io::ollama::OllamaRouter::new();
        for b in &ollama_backends {
            ollama_router.add_backend_full(
                b.url.clone(),
                b.model.clone(),
                b.kind,
                b.api_key.clone(),
            );
        }
        let ollama_router = std::sync::Arc::new(ollama_router);
        let llm = io::ollama::llm::OllamaLlm::new(ollama_router);
        let reasoning_config = config::reasoning::ReasoningConfig::load_from_toml(&config_str);
        let artifacts_config = config::artifacts::ArtifactsConfig::load_from_toml(&config_str);

        match cpu::Cpu::new(cpu::CpuArgs {
            memory,
            skills,
            llm,
            bus: bus.clone(),
            manifest_path: manifest_path_str.clone(),
            reasoning_config,
            artifacts_config,
        }) {
            Ok(cpu) => {
                // Task 315: the heartbeat loop locks ONLY the shared
                // heartbeat state, never the Cpu mutex — a routine
                // holding the Cpu for minutes can no longer starve the
                // beat. Clone the Arc before wrapping the Cpu.
                let hb_state = cpu.heartbeat_state.clone();
                let cpu = std::sync::Arc::new(tokio::sync::Mutex::new(cpu));
                println!(
                    "Heartbeat: live Cpu constructed (manifest: {}), ticking every {}s",
                    manifest_path_str, heartbeat_interval_secs
                );
                // Files live next to the config Helix actually loaded (task 188),
                // never in a CWD-relative path that may not be the live one.
                let hb_dir = rt_dir.clone();
                let hb_bus = bus.clone();
                let hb_interval = heartbeat_interval_secs;
                // Clones for the watchdog spawn below (the tick spawn moves
                // hb_dir/hb_bus into its async block).
                let wd_dir = hb_dir.clone();
                let wd_bus = hb_bus.clone();
                // Task 202: routine dispatch. The cron registry scheduler
                // (task 201) publishes `routine_run` to "cpu"; this task
                // delivers them to the Cpu. (The bus router broadcasts to
                // every subscriber of "cpu", so this coexists with the
                // llm_response forwarder below.)
                let routine_cpu = cpu.clone();
                let routine_bus = bus.clone();
                tokio::spawn(async move {
                    let mut rx = routine_bus.subscribe("cpu");
                    while let Some(msg) = rx.recv().await {
                        if !msg.data.contains("\"type\":\"routine_run\"") {
                            continue;
                        }
                        let payload: serde_json::Value =
                            serde_json::from_str(&msg.data).unwrap_or_default();
                        let routine_id = payload["routine_id"].as_str().unwrap_or("").to_string();
                        let routine_name =
                            payload["routine_name"].as_str().unwrap_or("").to_string();
                        if routine_id.is_empty() {
                            continue;
                        }
                        // Task 425: an agent-job routine carries its marching
                        // orders in the payload (task/backend/agent_role plus
                        // the per-routine budget and local-only pin). A
                        // non-empty task goes to the CPU job-pump
                        // (handle_agent_routine_run -> dispatch_spawn);
                        // without this the payload was dropped on the floor
                        // — handle_routine_run only knows hardcoded ids —
                        // and an agent routine (e.g. the finance receipt
                        // ingest) would fire every night and do nothing.
                        // Legacy routines (empty task) keep the old path.
                        let task = payload["task"].as_str().unwrap_or("").to_string();
                        let cpu_clone = routine_cpu.clone();
                        tokio::spawn(async move {
                            let mut guard = cpu_clone.lock().await;
                            if task.trim().is_empty() {
                                guard.handle_routine_run(&routine_id, &routine_name).await;
                            } else {
                                let spec = crate::tools::subagent_tool::SpawnSpec {
                                    task,
                                    backend: payload["backend"]
                                        .as_str()
                                        .unwrap_or("auto")
                                        .to_string(),
                                    role_hint: payload["agent_role"]
                                        .as_str()
                                        .unwrap_or("")
                                        .to_string(),
                                    // 600s: a routine batch on the slow
                                    // server backend (gpt-oss:20b, CPU-only)
                                    // can take minutes; the 300s tool
                                    // default would cut a 10-message
                                    // extraction short.
                                    timeout_secs: 600,
                                    max_tool_rounds: payload["max_tool_rounds"].as_u64(),
                                    local_only: payload["local_only"].as_bool().unwrap_or(false),
                                };
                                guard.handle_agent_routine_run(&routine_id, spec).await;
                            }
                        });
                    }
                });
                // Consecutive beat failures, reported in heartbeat.md.
                let beat_errors = std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0));
                let beat_errors_clone = beat_errors.clone();
                tokio::spawn(async move {
                    let mut ticker = tokio::time::interval(std::time::Duration::from_secs(
                        heartbeat_interval_secs,
                    ));
                    // Skip the immediate first tick — startup shouldn't wait on it.
                    ticker.tick().await;
                    loop {
                        ticker.tick().await;
                        // Task 315: the beat locks ONLY the shared
                        // heartbeat state — never the Cpu mutex — so it
                        // keeps landing while a routine holds the Cpu.
                        let (tick, uptime_secs) = {
                            let mut hb = hb_state.lock().unwrap_or_else(|e| e.into_inner());
                            hb.handle_heartbeat();
                            (hb.tick_count, hb.uptime.as_secs())
                        };
                        // Task 200: observability. Every beat writes
                        // heartbeat.md and appends to logs/hartbeat_log.md.
                        let ts = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();
                        let errors = beat_errors_clone.load(std::sync::atomic::Ordering::Relaxed);
                        let hb_md =
                            crate::utils::format_heartbeat_md(tick, &ts, uptime_secs, errors);
                        if std::fs::write(hb_dir.join("heartbeat.md"), &hb_md).is_err() {
                            beat_errors_clone.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        }
                        let log_line = format!(
                            "[{}] tick={} uptime_secs={} errors={}\n",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                            tick,
                            uptime_secs,
                            errors
                        );
                        if let Ok(mut f) = std::fs::OpenOptions::new()
                            .create(true)
                            .append(true)
                            .open(hb_dir.join("logs/hartbeat_log.md"))
                        {
                            use std::io::Write as _;
                            if f.write_all(log_line.as_bytes()).is_err() {
                                beat_errors_clone
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            }
                        }
                        // Slow-cadence broadcast so the UI stays live without
                        // a message per beat.
                        if tick % 10 == 0 {
                            let _ = hb_bus.publish(crate::bus::Message {
                                to: "web_interface".to_string(),
                                from: "heartbeat".to_string(),
                                data: serde_json::json!({
                                    "type": "heartbeat_status",
                                    "tick": tick,
                                    "uptime_secs": uptime_secs,
                                    "errors": errors,
                                })
                                .to_string(),
                                timestamp: crate::utils::now_ms(),
                            });
                        }
                    }
                });
                // Missed-beat watchdog: if the beat file goes stale (> 3x the
                // interval), the tick loop is stuck — log loudly and alert.
                tokio::spawn(async move {
                    let mut check =
                        tokio::time::interval(std::time::Duration::from_secs(hb_interval));
                    check.tick().await; // let beats land before first check
                    loop {
                        check.tick().await;
                        let stale = crate::utils::heartbeat_stale_secs(
                            &wd_dir.join("heartbeat.md"),
                            std::time::SystemTime::now(),
                        );
                        if crate::utils::is_heartbeat_missed(stale, hb_interval) {
                            log::error!(
                                "Heartbeat watchdog: MISSED BEAT — last beat {:?} (threshold {}s)",
                                stale
                                    .map(|s| format!("{}s ago", s))
                                    .unwrap_or_else(|| "never".to_string()),
                                3 * hb_interval
                            );
                            let _ = wd_bus.publish(crate::bus::Message {
                                to: "web_interface".to_string(),
                                from: "heartbeat".to_string(),
                                data: serde_json::json!({
                                    "type": "heartbeat_missed",
                                    "last_beat_secs_ago": stale,
                                    "threshold_secs": 3 * hb_interval,
                                })
                                .to_string(),
                                timestamp: crate::utils::now_ms(),
                            });
                        }
                    }
                });
            }
            Err(e) => {
                log::error!(
                    "Heartbeat: Cpu construction failed ({}); heartbeat disabled, reactive paths unaffected",
                    e
                );
            }
        }
    }

    // ── CPU response forwarder (handles llm_response → web_interface) ────────
    {
        let bus_clone = bus.clone();
        // Load logging paths (fall back to defaults)
        let chat_log_path: String = toml::from_str::<toml::Value>(&config_str)
            .ok()
            .and_then(|v| {
                v.get("logging")?
                    .get("chat_log")?
                    .as_str()
                    .map(|s| s.to_string())
            })
            .unwrap_or_else(|| "logs/chat_log.md".to_string());

        tokio::spawn(async move {
            let mut rx = bus_clone.subscribe("cpu");
            log::info!("CPU response forwarder started (subscribed to 'cpu')");

            while let Some(msg) = rx.recv().await {
                log::debug!(
                    "[CPU-Forwarder] received message to cpu | from='{}' data_preview='{}'",
                    msg.from,
                    crate::utils::truncate_str(&msg.data, 120)
                );
                if msg.data.contains("\"type\":\"llm_response\"") {
                    let payload: serde_json::Value =
                        serde_json::from_str(&msg.data).unwrap_or_default();

                    // Robust extraction: try msg, data, content, etc.
                    let text = payload["msg"]
                        .as_str()
                        .or_else(|| payload["data"].as_str())
                        .or_else(|| payload["content"].as_str())
                        .or_else(|| payload["text"].as_str())
                        .unwrap_or("")
                        .to_string();

                    if text.is_empty() {
                        log::debug!("[CPU-Forwarder] llm_response but no text, skipping");
                        continue;
                    }

                    // Normalize the 'from' label for the UI
                    // "ollama_server" → "server", "ollama_desktop" → "desktop", "gemini" → "gemini"
                    let display_from = if msg.from.starts_with("ollama_") {
                        msg.from
                            .strip_prefix("ollama_")
                            .unwrap_or(&msg.from)
                            .to_string()
                    } else {
                        msg.from.clone()
                    };

                    let ui_msg = crate::bus::Message {
                        to: "web_interface".to_string(),
                        from: display_from.clone(),
                        data: serde_json::json!({
                            "type": "llm_output",
                            // Task 230: keep the correlation so the web
                            // server can retire the in-flight backend entry.
                            "correlation_id": payload["correlation_id"].as_u64().unwrap_or(0),
                            "data": text
                        })
                        .to_string(),
                        timestamp: crate::utils::now_ms(),
                    };

                    // Write to chat log (use configured path)
                    if let Ok(mut f) = std::fs::OpenOptions::new()
                        .create(true)
                        .append(true)
                        .open(&chat_log_path)
                    {
                        use std::io::Write;
                        let _ = writeln!(
                            f,
                            "[{}] {}: {}",
                            chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                            display_from,
                            text
                        );
                    }

                    let _ = bus_clone.publish(ui_msg);
                    log::debug!(
                        "[CPU-Forwarder] ✅ Forwarded LLM response from {} ({} chars) to web_interface",
                        display_from,
                        text.len()
                    );
                }
            }
        });
    }

    // ── Spawn one listener per local backend ──────────────────────────────────
    for backend in ollama_backends.clone() {
        let bus_clone = bus.clone();
        let backend_name = backend.name.clone();
        let backend_url = backend.url.clone();
        let backend_model = backend.model.clone();
        let backend_kind = backend.kind;
        let backend_label = backend.label.clone();
        let backend_api_key = backend.api_key.clone();

        tokio::spawn(async move {
            let topic = format!("ollama_{}", backend_name);
            let mut rx = bus_clone.subscribe(&topic);

            println!(
                "✅ {} listener SUBSCRIBED for topic='{}'  url={}  model={}",
                backend_kind.label(),
                topic,
                backend_url,
                backend_model
            );
            println!("   (waiting for messages on this bus topic...)");

            // Startup health probe with extra visibility for desktop
            let health_ok = crate::io::ollama::check_backend_health(
                &backend_url,
                backend_kind,
                backend_api_key.as_deref(),
            )
            .await;
            if health_ok {
                println!("[{}] startup health probe: OK ✅", topic);
            } else {
                println!(
                    "[{}] startup health probe: FAILED ❌  ({} not reachable at {})",
                    topic,
                    backend_kind.display_label(&backend_name, backend_label.as_deref()),
                    backend_url
                );
                match backend_kind {
                    crate::io::ollama::BackendKind::Ollama => println!(
                        "    → Desktop/remote Ollama usually needs: OLLAMA_HOST=0.0.0.0 ollama serve"
                    ),
                    crate::io::ollama::BackendKind::OpenAi => println!(
                        "    → llama-server usually needs: --host 0.0.0.0 (and a matching api_key)"
                    ),
                }
            }

            // One-time startup health probe (very useful for diagnosis)
            if crate::io::ollama::check_backend_health(
                &backend_url,
                backend_kind,
                backend_api_key.as_deref(),
            )
            .await
            {
                println!("[{}] startup health probe: OK", topic);
            } else {
                println!(
                    "[{}] startup health probe: FAILED (backend not reachable at this URL)",
                    topic
                );
            }

            // Ollama cold-load warmup (task 89, wired up 2026-11-11): the
            // keepalive module existed but was never called, so the model
            // was evicted 5 min after idle and the next turn paid a cold
            // load (gpt-oss-20b measured 53.6 s to load on the .149 box).
            // Preload warms it in the background; the heartbeat then
            // holds it resident. Both honor the OLLAMA_PRELOAD /
            // OLLAMA_KEEP_ALIVE_SECS env flags (see keepalive.rs).
            // Task 437: keepalive/preload is Ollama-only — llama-server
            // holds its model resident itself (sleep-idle disabled), so
            // the heartbeat has nothing to do for kind=openai.
            if backend_kind == crate::io::ollama::BackendKind::Ollama
                && crate::io::ollama::keepalive::read_preload_flag()
            {
                let preload_url = backend_url.clone();
                let preload_model = backend_model.clone();
                tokio::spawn(async move {
                    if let Err(e) =
                        crate::io::ollama::keepalive::preload_model(&preload_url, &preload_model)
                            .await
                    {
                        log::warn!("Ollama preload warning (model '{}'): {}", preload_model, e);
                    }
                });
            }
            if backend_kind == crate::io::ollama::BackendKind::Ollama {
                crate::io::ollama::keepalive::spawn_keepalive_task(
                    backend_url.clone(),
                    backend_model.clone(),
                    crate::io::ollama::keepalive::read_keep_alive_secs(),
                );
            }

            while let Some(msg) = rx.recv().await {
                log::debug!(
                    "[{}] 📥 RECEIVED message from='{}'  preview='{}'",
                    topic,
                    msg.from,
                    crate::utils::truncate_str(&msg.data, 160)
                );

                // Only handle chat requests
                if msg.data.contains("\"type\":\"chat_request\"") {
                    log::debug!("[{}] ✅ Processing chat_request...", topic);
                    let _ = crate::io::ollama::handle_backend_message(
                        msg,
                        &bus_clone,
                        &backend_url,
                        &backend_model,
                        &backend_name,
                        backend_kind,
                        backend_api_key.as_deref(),
                        backend_label.as_deref(),
                    )
                    .await;
                } else {
                    log::debug!("[{}] (ignoring non-chat message)", topic);
                }
            }
        });
    }

    // ── Spawn Gemini listener ────────────────────────────────────────────────
    {
        let bus_clone = bus.clone();
        // Resolve model: env var > config.toml [gemini] model > default
        let gemini_model: String = std::env::var("GEMINI_MODEL")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                toml::from_str::<toml::Value>(&config_str)
                    .ok()
                    .and_then(|v| {
                        v.get("gemini")?
                            .get("model")?
                            .as_str()
                            .map(|s| s.to_string())
                    })
            })
            .unwrap_or_else(|| "gemini-2.0-flash".to_string());

        tokio::spawn(async move {
            let mut rx = bus_clone.subscribe("gemini");
            log::info!(
                "Gemini listener started (subscribed to 'gemini', model={})",
                gemini_model
            );

            while let Some(msg) = rx.recv().await {
                if msg.data.contains("\"type\":\"chat_request\"") {
                    crate::io::llm_gemini::handle_gemini_bus_message(
                        msg,
                        &bus_clone,
                        &gemini_model,
                    )
                    .await;
                }
            }
        });
    }

    // ── Cobble-jr dispatch listener + return watcher (task 426, v1+v2) ──────
    // Cobble-jr is a dispatch backend, not an LLM: chat requests picked
    // for it are posted to the hub (dispatch listener, bus topic
    // "cobblejr"), and the return watcher long-polls the dedicated
    // "cobblejr-results" room and delivers tagged replies to the UI.
    // The outstanding-task store is file-backed under the runtime dir so
    // restarts keep both the awaiting tasks and the results-room cursor.
    {
        let (store, load) = crate::cobblejr::OutstandingStore::load(&runtime_dir(config_path_used));
        match load {
            crate::cobblejr::StoreLoad::Loaded => {
                log::info!(
                    "cobble-jr: restored {} outstanding task(s)",
                    store.outstanding_count()
                );
            }
            crate::cobblejr::StoreLoad::Corrupt => {
                log::error!("cobble-jr: outstanding store corrupt, starting empty");
            }
            crate::cobblejr::StoreLoad::Missing => {}
        }
        let store = std::sync::Arc::new(std::sync::Mutex::new(store));
        crate::cobblejr::set_shared_store(store.clone());
        if store
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last_seen_id()
            == 0
        {
            // First run: seed the cursor to the room's latest id so old
            // posts are never replayed as answers (strict tag matching
            // is the second line of defence).
            if let Some(latest) = crate::cobblejr::seed_results_cursor() {
                store
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .set_last_seen_id(latest);
                let _ = store.lock().unwrap_or_else(|e| e.into_inner()).save();
            }
        }

        // Dispatch listener: one chat_request on "cobblejr" becomes one
        // hub post plus an immediate UI ack (or a loud, task-id-named
        // error — never a silent fallback to another backend).
        {
            let bus_clone = bus.clone();
            let store_clone = store.clone();
            tokio::spawn(async move {
                let mut rx = bus_clone.subscribe(crate::cobblejr::BUS_TOPIC);
                log::info!("Cobble-jr dispatch listener started (subscribed to 'cobblejr')");

                while let Some(msg) = rx.recv().await {
                    if !msg.data.contains("\"type\":\"chat_request\"") {
                        continue;
                    }
                    let payload: serde_json::Value =
                        serde_json::from_str(&msg.data).unwrap_or_default();
                    let prompt = payload["prompt"].as_str().unwrap_or("").to_string();
                    let correlation_id = payload["correlation_id"].as_u64().unwrap_or(0);
                    if prompt.is_empty() || correlation_id == 0 {
                        log::warn!(
                            "cobble-jr: ignoring malformed chat_request (empty prompt or zero correlation id)"
                        );
                        continue;
                    }
                    let store_c = store_clone.clone();
                    let bus_c = bus_clone.clone();
                    // Dispatch is blocking (MCP calls + chunk pacing).
                    tokio::task::spawn_blocking(move || {
                        crate::cobblejr::handle_dispatch(correlation_id, &prompt, &store_c, &bus_c);
                    });
                }
            });
        }

        // Return watcher (v2): long-poll the results room; each round
        // delivers matched answers and at most one 2 h still-awaiting
        // note per overdue task. A failed poll keeps the cursor, so no
        // reply is ever skipped past.
        {
            let bus_clone = bus.clone();
            let store_clone = store.clone();
            tokio::spawn(async move {
                log::info!(
                    "Cobble-jr return watcher started (room '{}', {} s long-poll)",
                    crate::cobblejr::RESULTS_ROOM,
                    crate::cobblejr::WATCH_TIMEOUT_SECS
                );
                loop {
                    let _cursor = crate::cobblejr::run_watcher_iteration(
                        &store_clone,
                        &bus_clone,
                        crate::utils::now_ms(),
                    );
                    // The poll itself waits up to WATCH_TIMEOUT_SECS when
                    // the room is quiet; a short breather between rounds
                    // keeps a hot error loop from spinning.
                    tokio::time::sleep(std::time::Duration::from_secs(5)).await;
                }
            });
        }
    }

    // Start the SSH server (task 192) alongside the web server. It runs as a
    // background task; fail-closed refusals are loud but don't take down
    // the rest of Helix.
    {
        let ssh_cfg = crate::config::ssh::SshConfig::load_from_toml(&config_str);
        if ssh_cfg.is_enabled() {
            // Helix-managed ssh material lives next to the config file Helix
            // actually loaded (same resolution as the web editor's path).
            let config_dir = std::path::Path::new(config_path_used)
                .parent()
                .filter(|p| !p.as_os_str().is_empty())
                .map(|p| p.to_path_buf())
                .unwrap_or_else(|| {
                    std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
                });
            tokio::spawn(async move {
                if let Err(e) = crate::ssh::start_ssh_server(ssh_cfg, config_dir).await {
                    log::error!("SSH server failed to start: {}", e);
                }
            });
        }
    }

    // Task 201: routine registry + scheduler. The registry lives in the
    // runtime dir next to the config; the scheduler fires due jobs on their
    // own schedules (no global 5s tick). The same Arc is handed to the web
    // server so the routines WS API toggles the live registry.
    let rt_dir = runtime_dir(config_path_used);
    // Task 233: persona files resolve under the runtime dir.
    crate::persona::set_persona_dir(rt_dir.clone());
    // Task 256: support-watch state, drafts, and playbook resolve under the
    // runtime dir too.
    crate::support_watch::set_runtime_dir(rt_dir.clone());
    // Canary tripwire watcher: ping server on the R630 + hub alerts.
    crate::canary_watch::spawn(
        crate::config::canary::CanaryConfig::load_from_toml(&config_str),
        rt_dir.clone(),
    );
    // Task 279/281: the self-improve ledger, proposals, worktrees, and
    // queue resolve under the runtime dir too (the status endpoint and
    // the kill-switch stop file read this global; the CPU handler uses
    // its own runtime_dir, which is the same directory in production).
    crate::self_improve::set_runtime_dir(rt_dir.clone());
    // Chat sub-agent persistence (M21 + registry): the sub-agent
    // registry file resolves under the runtime dir too. Loaded once
    // at startup so the web UI shows past sub-agents after a reboot;
    // a missing or corrupt file starts empty with a warning, never
    // a startup failure.
    crate::agents::subagent_registry::set_runtime_dir(rt_dir.clone());
    match crate::agents::subagent_registry::load_registry() {
        (crate::agents::subagent_registry::RegistryLoad::Loaded, n) => {
            log::info!("subagent_registry: restored {n} past sub-agents");
        }
        (crate::agents::subagent_registry::RegistryLoad::Corrupt, _) => {
            log::error!("subagent_registry: persisted registry corrupt, starting empty");
        }
        _ => {}
    }
    // Durable execution log: append-only JSONL under the runtime dir
    // (runs/steps/tool calls/sub-agent lifecycle). Scan before any
    // new work starts: starts without finishes are what a crash left
    // behind. Report only — never auto-resume/replay (a half-done
    // tool call could double-send or double-write); John decides.
    crate::exec_log::set_runtime_dir(rt_dir.clone());
    let scan = crate::exec_log::scan_unfinished_at(&crate::exec_log::log_path(&rt_dir));
    if scan.is_clean() && scan.corrupt_lines == 0 {
        log::info!("{}", scan.summary_line());
    } else {
        log::warn!("{}", scan.summary_line());
        for run in &scan.runs {
            log::warn!(
                "exec_log: unfinished run {} source={:?} last_step={:?} tools {}/{}",
                run.run_id,
                run.source,
                run.last_step,
                run.tool_calls_finished,
                run.tool_calls_started
            );
        }
        for sub in &scan.subagents {
            log::warn!(
                "exec_log: unfinished sub-agent {} backend={:?} task={:?}",
                sub.subagent_id,
                sub.backend,
                sub.task_summary
            );
        }
        for call in &scan.dangling_tool_calls {
            log::warn!(
                "exec_log: dangling tool call {} tool={:?} run={:?}",
                call.call_id,
                call.tool,
                call.run_id
            );
        }
    }
    // Task 233: initial self-authoring — if agent.md is missing and the
    // operator opted in, Helix drafts its own persona in the background.
    // Fire-and-forget: the draft lands as .pending, never live, and a
    // failed draft must never block boot.
    tokio::spawn(async {
        match crate::persona::ensure_persona_file(None).await {
            Ok(p) if p.extension().and_then(|x| x.to_str()) == Some("pending") => {
                log::info!(
                    "persona: drafted initial agent.md -> {} (awaiting /persona approve)",
                    p.display()
                );
            }
            Ok(_) => {}
            Err(e) => log::debug!("persona: initial draft skipped: {}", e),
        }
    });
    let routines = std::sync::Arc::new(tokio::sync::RwLock::new(
        crate::cron::registry::RoutineRegistry::load_or_seed(rt_dir.join("routines.json")),
    ));
    crate::cron::registry::spawn_scheduler(bus.clone(), routines.clone());

    // Start the web server (this blocks). The resolved live config path goes
    // along so the web config editor reads/writes the file Helix actually
    // loaded, not a hardcoded CWD-relative "config.toml".
    let web_config_path = config_path_used.to_string();
    if let Err(e) =
        crate::io::web_server::start_web_server(bus, port, config_str, web_config_path, routines)
            .await
    {
        log::error!("Failed to start web server: {}", e);
    }
}
