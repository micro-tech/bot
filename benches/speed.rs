//! Hand-rolled speed bench harness (task 498).
//!
//! The Dec 28 performance audit's meta-finding: Helix had no benches,
//! so no perf claim was measurable. This harness is deliberately
//! dependency-free (no criterion): each bench runs a warmup, then a
//! fixed iteration count, and prints ns/op. Compare before/after on
//! the same machine; treat single runs as indicative, not proof.
//!
//! Run: `cargo bench --bench speed -- [substring-filter]`
//!
//! Benches cover the audit's hot paths: context estimation/compression
//! (H3), the fsync'd log appends every tool call pays (H4), bus publish
//! at per-token rates (H6), and tool-schema serialization (H1).
//! The process chdirs into a temp dir first so the bus log
//! (`logs/bus_log.md`, relative) never pollutes the repo.

use std::hint::black_box;
use std::time::Instant;

use helix::context_compressor::{ContextSettings, compress_messages, estimate_messages_tokens};
use helix::exec_log::{ExecEventKind, ExecLog, ExecRecord};
use serde_json::{Value, json};

fn bench(name: &str, iters: u64, mut f: impl FnMut()) {
    // Warmup: caches, page faults, lazy statics.
    for _ in 0..(iters / 10).max(1) {
        f();
    }
    let start = Instant::now();
    for _ in 0..iters {
        f();
    }
    let elapsed = start.elapsed();
    let ns_per = elapsed.as_nanos() as f64 / iters as f64;
    println!("{name:<38} {iters:>8} iters  {ns_per:>12.0} ns/op");
}

/// 50 turns of history at the chat-history cap (2,000 chars a side).
fn history_fixture() -> Vec<Value> {
    let mut msgs = vec![json!({"role": "system", "content": "system ".repeat(200)})];
    for i in 0..50 {
        msgs.push(json!({"role": "user", "content": format!("turn {i} ").repeat(250)}));
        msgs.push(json!({"role": "assistant", "content": "answer ".repeat(285)}));
    }
    msgs
}

fn exec_record() -> ExecRecord {
    ExecRecord {
        v: 1,
        ts_ms: 1_700_000_000_000,
        seq: 1,
        pid: std::process::id(),
        kind: ExecEventKind::ToolCallFinished,
        run_id: Some("run-bench".into()),
        source: None,
        step: None,
        label: None,
        tool: Some("repo_read".into()),
        call_id: Some("call-bench".into()),
        arg_keys: vec!["path".into()],
        outcome: Some("ok".into()),
        duration_ms: Some(3),
        result_bytes: Some(4096),
        subagent_id: None,
        backend: None,
        role_hint: None,
        task_summary: None,
        status: None,
        steps: None,
    }
}

fn main() {
    let filter = std::env::args().nth(1).unwrap_or_default();
    let run = |name: &str| filter.is_empty() || name.contains(&filter);

    // Isolate relative-path side effects (bus log) in a temp dir.
    let dir = std::env::temp_dir().join(format!("helix-speed-bench-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("bench temp dir");
    std::env::set_current_dir(&dir).expect("chdir bench temp dir");
    println!("helix speed benches (dir: {})", dir.display());

    if run("compressor_estimate") {
        let msgs = history_fixture();
        bench("compressor_estimate_50turns", 2_000, || {
            black_box(estimate_messages_tokens(black_box(&msgs)));
        });
    }

    if run("compressor_compress") {
        // Pre-clone fixtures so the clone is not part of the timing.
        let fixtures: Vec<Vec<Value>> = (0..200).map(|_| history_fixture()).collect();
        let mut iter = fixtures.into_iter();
        let settings = ContextSettings {
            context_limit: 8_192,
            compress_at: 0.80,
        };
        bench("compressor_compress_50turns", 200, || {
            if let Some(mut msgs) = iter.next() {
                black_box(compress_messages(&mut msgs, settings));
                black_box(msgs.len());
            }
        });
    }

    if run("exec_log_append") {
        // H4: one fsync'd append, the per-tool-call durability cost.
        let log = ExecLog::new(dir.join("exec_log.jsonl"));
        let record = exec_record();
        bench("exec_log_append_sync", 2_000, || {
            log.append(black_box(&record)).expect("exec log append");
        });
    }

    if run("tool_log_append") {
        helix::tool_log::set_runtime_dir(dir.clone());
        let args = json!({"path": "src/main.rs"});
        bench("tool_log_append_sync", 2_000, || {
            helix::tool_log::log_finished("dispatch", "repo_read", black_box(&args), "ok", 3, 4096);
        });
    }

    if run("bus_publish") {
        // H6: publish at per-token rates, incl. the bus-log append.
        let bus = helix::bus::Bus::new();
        let _rx = bus.subscribe("bench_sink");
        bench("bus_publish_token", 20_000, || {
            let _ = bus.publish(helix::bus::Message {
                to: "bench_sink".into(),
                from: "bench".into(),
                data: "token".into(),
                timestamp: 0,
            });
        });
        // Let the router thread drain before exit.
        std::thread::sleep(std::time::Duration::from_millis(200));
    }

    if run("tool_definitions") {
        // H1: schema clone + serialize, paid every tool-loop round.
        bench("tool_definitions_clone_serialize", 2_000, || {
            let defs = helix::tools::tool_definitions();
            let _ = black_box(serde_json::to_string(black_box(&defs)).map(|s| s.len()));
        });
    }

    let _ = std::fs::remove_dir_all(&dir);
}
