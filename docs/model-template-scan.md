# Model-template scan (JFrog indicators, Sentinel monthly)

Rust rebuild of the one-off PowerShell checker (`Check-ModelTemplates.ps1`,
ran clean on the ASUS 2026-12-20). Read-only scan for the JFrog
"Agent Takeout" indicators: injected chat-template strings in GGUF /
Modelfile / tokenizer config, plus the Crashpad persistence folder.

## Checker binary (either machine)

```
cargo build --release --bin model-template-check
model-template-check [--gguf-root <dir>]... [--config-root <dir>]...
```

Exit 0 clean, 2 hits, 1 usage error. Defaults: Windows
`D:\llama\models` + `D:\base` + Ollama manifests; Linux
`~/.ollama/models`, `~/models` + manifests. Override roots with the
flags or `HELIX_MODEL_SCAN_GGUF_ROOTS` / `HELIX_MODEL_SCAN_CONFIG_ROOTS`
(`;`-separated on Windows, `:` on Linux).

Install on the ASUS beside llama-tui (`D:\llama\model-template-check.exe`)
and on the R630 (`~/.local/bin/model-template-check`) so both machines
have it where Sentinel / John can run it.

## Sentinel monthly routine

Seeded routine `sentinel-model-scan`, every 30 days, enabled,
local-only. At the start of the run the CPU executes the checker
in-process (Sentinel itself has no `run_shell`), appends the report to
`logs/model_template_scan.log`, then Sentinel reads the log and reports
the RESULT line per machine, alert-first on any HIT.

Second-machine leg: set `HELIX_MODEL_SCAN_REMOTE_CMD` in Helix's
environment on the R630 to a command that runs the checker on the ASUS,
e.g.:

```
HELIX_MODEL_SCAN_REMOTE_CMD=ssh johnm@192.168.1.196 "D:\llama\model-template-check.exe"
```

Its output is appended verbatim under `== remote ==`. Unset, the log
says the second machine was not covered and Sentinel reports that gap
instead of claiming both machines clean.
