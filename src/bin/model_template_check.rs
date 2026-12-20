//! `model-template-check` — JFrog model-template checker for either
//! machine (ASUS Windows / R630 Linux). Read-only.
//!
//!   model-template-check [--gguf-root <dir>]... [--config-root <dir>]...
//! Exit 0 clean, 2 hits, 1 usage error. Defaults match John's layout;
//! see `helix::model_template_check` for roots and the Sentinel routine.

use helix::model_template_check::{default_config_roots, default_gguf_roots, run_scan};
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut gguf_roots: Vec<PathBuf> = Vec::new();
    let mut config_roots: Vec<PathBuf> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--gguf-root" | "--config-root" => {
                let Some(value) = args.get(i + 1) else {
                    eprintln!("model-template-check: {} needs a directory", args[i]);
                    return ExitCode::from(1);
                };
                if args[i] == "--gguf-root" {
                    gguf_roots.push(PathBuf::from(value));
                } else {
                    config_roots.push(PathBuf::from(value));
                }
                i += 2;
            }
            "-h" | "--help" => {
                println!(
                    "Usage: model-template-check [--gguf-root <dir>]... [--config-root <dir>]..."
                );
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("model-template-check: unknown argument {other}");
                return ExitCode::from(1);
            }
        }
    }
    if gguf_roots.is_empty() {
        gguf_roots = default_gguf_roots();
    }
    if config_roots.is_empty() {
        config_roots = default_config_roots();
    }
    let report = run_scan(&gguf_roots, &config_roots);
    print!("{}", report.render());
    if report.is_clean() {
        ExitCode::SUCCESS
    } else {
        ExitCode::from(2)
    }
}
