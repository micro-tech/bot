# Finance receipts — Helix-native Gmail extraction (task 425)

Finance is **local-only**: receipts and balances never go to Gemini or any
cloud model. The sandbox script (`receipt_ingest.py`, 06:00 EST cron) is the
interim pipeline. This document describes the Helix-native path that replaces
it on the R630.

## What broke (root cause)

Every routine agent run funnels through one loop:

```
src/cron/registry.rs spawn_scheduler -> bus routine_run
  -> src/cpu/mod.rs handle_routine_run -> spawn_subagent
  -> src/tools/subagent_tool.rs -> OllamaLlmImpl::chat_with_tools
     (src/io/ollama/llm_impl.rs)
```

1. `max_tool_rounds` was **10**. The hub jobs asked for ALL receipts (~201
   label messages) in ONE run; 10 rounds cannot page through that many Gmail
   search+read calls. Desktop failed with "Ollama tool-call loop exceeded
   safety limit".
2. `chat_with_tools` had **no HTTP retry** — a non-success status bailed
   immediately — while the commander path retries 429/503/5xx (H4, task 373).
3. The empty-content bail logged **no raw message**, unlike the commander
   path (task 334), so the server failure ("Ollama returned empty content")
   was undiagnosable.
4. Two wiring gaps found while building this fix:
   - **Agent-job routine dispatch was broken in code.** `main.rs` passed
     only routine id/name to `handle_routine_run`, which only matches
     hardcoded ids — the agent payload (task/backend/agent_role) was
     dropped, so an agent routine would fire nightly and do nothing. The
     wiring is now built (`Cpu::handle_agent_routine_run`).
   - **`pick_healthy_backend` walks DOWN the ladder** from the requested
     backend, so a routine pinned to `lan_ollama` could still fall back to
     Gemini if lan was unreachable. Pinning alone does not enforce
     local-only; the `local_only` flag does.

## What changed (425.2–425.5, 425.8)

- **425.2 — narrowed routine task text.** The full text lives in
  `docs/finance-receipt-routine.json` (the 425.6 install payload). The
  deterministic rules from `receipt_ingest.py` are pasted in verbatim:
  ingest ONLY evidence money moved (Privacy "processed a payment" rows,
  Privacy refunds, Stripe "Amount paid", Consumers "Payment Posted",
  Ferrellgas/Speedpay "Payment Confirmation"); authorizations, declines,
  orders, invoices, bill-ready notices go to review with a reason;
  cross-family dedup on (vendor, amount, date), bank-side record wins;
  normalize odd whitespace incl. NBSP before parsing; the Privacy
  "Amount paid to Privacy.com" total is a checksum. Batch cap: last 2 days
  / at most 10 messages per run.
- **425.3 — tool-round budget.** Default cap raised 10 -> **25**
  (`DEFAULT_MAX_TOOL_ROUNDS`, `src/io/ollama/llm_impl.rs`); a finance batch
  costs ~13 rounds (1 search + <=10 reads + 1 parse + final). Per-routine
  override via `Routine.max_tool_rounds` (clamped 1..=100, hard limit
  `MAX_TOOL_ROUNDS_LIMIT = 100`), threaded through `SpawnSpec` and the
  `spawn_subagent` tool schema.
- **425.4 — retry + raw-msg log.** `chat_with_tools` now wraps each round's
  POST in `retry_with_backoff`, mirroring H4 (same retryable-error/status
  mapping). On empty content it `warn!`-logs the truncated raw message
  (500 chars, `crate::utils::truncate_str`) and bails naming backend,
  model, rounds used, and the raw message.
- **425.5 — deterministic Rust tool.** `src/tools/receipt_parse.rs`
  (`parse_receipts` tool) is a full port of `receipt_ingest.py` — same
  parsers (Privacy, Privacy settled, Stripe, Consumers, Ferrellgas,
  RESsupply, SpaceXSI), same dedup, same review reasons, same vendor
  table. The R630 has no python3, so a Rust tool is the only R630-local
  deterministic path. The routine agent passes `gmail_read` results to it
  (<=10 per call) and uses its REGISTER + REVIEW output verbatim instead
  of hand-parsing. The tool is in the default sub-agent toolset; if a
  persona `tools:` allowlist is ever added for the finance role,
  `parse_receipts` must be on it.
- **425.8 — distinguishable errors.** Loop-limit bail reads
  `Ollama tool-call loop exceeded safety limit (backend=... model=...
  rounds_used=N max=M)`; empty-content bail carries the raw message;
  HTTP exhaustion bails `Ollama chat_with_tools failed after N attempts
  (backend=... model=...)`. Extraction failures return the failing backend
  + loop state, never a bare error string.

## Backend pinning rule (never auto for finance)

- Finance routines set `backend: "lan_ollama"` (or `"local_ollama"`) and
  `local_only: true` in `routines.json`.
- `local_only: true` makes `pick_healthy_backend` skip Gemini entirely: a
  local-only job **fails loudly** when no local backend is healthy instead
  of silently falling back to a cloud model.
- Never use `backend: "auto"` for finance — `auto` routed a finance task
  to Gemini on Dec 2, 2026 (the 503s), violating the local-only rule.

## Install (425.6, R630 — John's step)

`docs/finance-receipt-routine.json` is the routines.json entry: id
`finance-receipt-ingest`, backend `lan_ollama`, `local_only: true`,
`max_tool_rounds: 25`, `enabled: true`, schedule `daily 06:00`. Install it
into the routines file in Helix's runtime dir
(`/home/cobble/helix/routines.json`), then restart Helix. The entry is
additive — it does not replace any existing routine.

## Proof drill (425.7)

Ground truth: the 30-message sample and register from Dec 2, 2026
(`bills_receipts_sample_2026-12-02.json`,
`receipts_register_2026-12-02.csv`) — **11 ingested rows ($1,401.89 out,
$81.61 refunded)**, review reasons authorization_settled=7, declined=6,
duplicate_of=1, bill_not_yet_paid=1, order_not_charged=1,
order_shipped_charge_pending=1, invoice_not_yet_charged=1,
not_a_transaction=1. Trap case: the Grok $23.46 Stripe receipt vs the
Privacy settled row — dedup must collapse them, no double-count.

- **Sandbox pre-proof (done at build time):** the fixture test
  `tools::receipt_parse::tests::ground_truth_sample_matches_register`
  runs the deterministic tool over the same 30 messages and diffs against
  the ground-truth CSV — 11/11 rows exact, reason counts exact, Grok trap
  collapsed. Run it with `cargo test --lib receipt_parse`.
- **Live R630 re-proof (425.7, after 425.6):** install the routine, let it
  run (or trigger it), then read the register it appends to
  (`/home/cobble/helix/uploads/finance_register.csv`) and the review list
  it reports, and diff both against the ground-truth files. Verify by
  READING the output files — never by the backend saying done.
