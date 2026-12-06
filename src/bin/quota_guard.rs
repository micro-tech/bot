//! `quota-guard` — thin CLI over the `helix::quota_guard` module (task 424).
//!
//! The nightly Quartermaster run invokes this BEFORE the builds:
//!   quota-guard probe [--dir <target-dir>] [--bytes <n>]
//!     Exit 0: the probe wrote + synced (headroom OK, build away).
//!     Exit 2: QUOTA LOW — the probe hit EDQUOT/ENOSPC; do not build,
//!       run `quota-guard cleanup` first.
//!     Exit 1: probe failed for another reason (bad dir, permissions).
//!
//!   quota-guard cleanup [--root <workspace>] [--older-than-days <n>] [--apply]
//!     Lists stale scratch-worktree target/ dirs (dry-run by default).
//!     `--apply` actually removes them. Never touches the live repos.

use helix::quota_guard::{
    DEFAULT_PROBE_BYTES, ProbeOutcome, cleanup_stale_targets, find_stale_targets, probe_quota,
};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::{Duration, SystemTime};

fn usage() -> ! {
    eprintln!(
        "Usage:\n  quota-guard probe [--dir <target-dir>] [--bytes <n>]\n  quota-guard cleanup [--root <workspace>] [--older-than-days <n>] [--apply]"
    );
    std::process::exit(1);
}

fn flag_value(args: &[String], flag: &str) -> Option<String> {
    args.windows(2).find(|w| w[0] == flag).map(|w| w[1].clone())
}

fn parse_u64(s: &str, flag: &str) -> u64 {
    s.parse::<u64>().unwrap_or_else(|_| {
        eprintln!("quota-guard: {flag} must be a non-negative integer, got {s:?}");
        std::process::exit(1);
    })
}

fn fmt_bytes(n: u64) -> String {
    const GB: u64 = 1024 * 1024 * 1024;
    const MB: u64 = 1024 * 1024;
    const KB: u64 = 1024;
    if n >= GB {
        format!("{:.2} GiB", n as f64 / GB as f64)
    } else if n >= MB {
        format!("{:.1} MiB", n as f64 / MB as f64)
    } else if n >= KB {
        format!("{:.1} KiB", n as f64 / KB as f64)
    } else {
        format!("{n} B")
    }
}

fn cmd_probe(args: &[String]) -> ExitCode {
    let dir = flag_value(args, "--dir").unwrap_or_else(|| "target".to_string());
    let bytes = flag_value(args, "--bytes")
        .map(|s| parse_u64(&s, "--bytes"))
        .unwrap_or(DEFAULT_PROBE_BYTES);
    if bytes == 0 {
        eprintln!("quota-guard: --bytes must be > 0");
        return ExitCode::from(1);
    }
    match probe_quota(&PathBuf::from(&dir), bytes) {
        Ok(ProbeOutcome::HeadroomOk) => {
            println!(
                "quota-guard: probe OK — {} writable in {} (headroom >= {})",
                fmt_bytes(bytes),
                dir,
                fmt_bytes(bytes)
            );
            ExitCode::SUCCESS
        }
        Ok(ProbeOutcome::QuotaLow) => {
            eprintln!(
                "quota-guard: QUOTA LOW — could not write a {} probe file in {} \
                 (EDQUOT/ENOSPC). Do NOT build here; run `quota-guard cleanup --apply` \
                 to reclaim headroom first.",
                fmt_bytes(bytes),
                dir
            );
            ExitCode::from(2)
        }
        Err(e) => {
            eprintln!("quota-guard: probe failed in {dir}: {e}");
            ExitCode::from(1)
        }
    }
}

fn cmd_cleanup(args: &[String]) -> ExitCode {
    let root = flag_value(args, "--root").unwrap_or_else(|| {
        std::env::var("HOME")
            .map(|h| format!("{h}/workspace"))
            .unwrap_or_else(|_| ".".to_string())
    });
    let days = flag_value(args, "--older-than-days")
        .map(|s| parse_u64(&s, "--older-than-days"))
        .unwrap_or(7);
    let apply = args.iter().any(|a| a == "--apply");
    let stale = find_stale_targets(
        &PathBuf::from(&root),
        Duration::from_secs(days * 24 * 3600),
        SystemTime::now(),
    );
    let total: u64 = stale.iter().map(|s| s.bytes).sum();
    if stale.is_empty() {
        println!("quota-guard: no stale target dirs under {root}/qm-work (older than {days}d)");
        return ExitCode::SUCCESS;
    }
    for s in &stale {
        println!("  {}  {}", fmt_bytes(s.bytes), s.path.display());
    }
    if !apply {
        println!(
            "quota-guard: {} stale target dir(s), {} total (dry run — nothing removed; \
             re-run with --apply to remove them)",
            stale.len(),
            fmt_bytes(total)
        );
        return ExitCode::SUCCESS;
    }
    let (removed, failed, freed) = cleanup_stale_targets(&stale, false);
    println!(
        "quota-guard: cleanup applied — {removed} removed, {failed} failed, {} freed",
        fmt_bytes(freed)
    );
    if failed > 0 {
        ExitCode::from(1)
    } else {
        ExitCode::SUCCESS
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(|s| s.as_str()) else {
        usage();
    };
    match cmd {
        "probe" => cmd_probe(&args[1..]),
        "cleanup" => cmd_cleanup(&args[1..]),
        _ => usage(),
    }
}
