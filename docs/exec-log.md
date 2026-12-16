# Durable execution log

Append-only JSONL at `<runtime_dir>/exec_log.jsonl`. One JSON object
per line, flushed to disk (`sync_data`) per record, so a crash or
power loss loses at most the record being written.

## What is recorded

Metadata only — names, ids, arg keys, counts, lengths, durations,
outcomes. Never tool arg values, tool results, prompts, or message
bodies. The one content field is the sub-agent `task_summary`, the
same 120-char truncation the sub-agent registry already persists.

| kind | written by | key fields |
|---|---|---|
| `run_started` / `run_finished` | agent runtime loop | `run_id`, `source`, `steps`, `outcome` |
| `step` | agent runtime loop | `run_id`, `step`, `label` (decision kind) |
| `tool_call_started` / `tool_call_finished` | `tools::execute` (single dispatch entry) | `call_id`, `tool`, `arg_keys`, `outcome`, `duration_ms`, `result_bytes` |
| `subagent_spawned` / `subagent_finished` | sub-agent registry | `subagent_id`, `backend`, `role_hint`, `task_summary`, `status` |

Tool/sub-agent events carry the tracked `run_id` of the async task
that made them (task-local attribution, so concurrent runs cannot
misattribute each other's calls); calls outside a tracked run
(slash commands, web ops, `spawn_blocking` hops) carry none but are
still recorded. Every record has `v` (schema version), `ts_ms`, `seq`
(per-process order), and `pid`.

## Crash-resume scan

At startup Helix scans the log tail (last 8 MiB) for starts without
matching finishes and logs a summary plus one line per unfinished
run, unfinished sub-agent, and dangling tool call. A torn final
line from a crash mid-write is counted as corrupt, never fatal.

The scan reports only. It never auto-resumes or replays work: a
half-finished tool call could double-send mail or double-write a
file. Resumption is a human decision informed by the scan.

## Rotation

Past 64 MiB the log is renamed to `exec_log.1.jsonl` (one
generation kept) and a fresh file starts, so the log cannot eat the
disk quota. Readers scan the live file only.

## Self-improve trace reader

`self_improve::trace_reader` folds the log into a metadata-only
summary (per-tool calls/failures/dangling/durations, run and
sub-agent counts), embedded in `GET /self_improve/status` as
`exec_log`. Nonzero signals derive R3 trace keys a proposal can
cite at intake, e.g. `exec_log:tool:run_shell:failures`,
`exec_log:dangling_tool_calls`, `exec_log:unfinished_runs`. A clean
log emits no keys, so a proposal cannot cite a failure that did
not happen.

## Code

- `src/exec_log.rs` — record schema, writer, global helpers,
  reader, `scan_unfinished`.
- `src/self_improve/trace_reader.rs` — summary + trace keys.
