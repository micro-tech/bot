# Cobble-jr backend (task 426)

Cobble-jr is a fourth Helix backend choice in the web UI picker, next to
server, desktop, and gemini. It is a **dispatch** backend, not an LLM:
picking it posts the task to the chat hub, Cobble jr (the Muse agent)
does the work, and the answer comes back into the Helix UI. Built v1 +
v2 together (John, Dec 3, 2026).

## Setup

No new secret, no new config section. Requirements:

- `[mcp] enabled = true` with a `chat` server (chat-mcp) configured —
  the same server the chat-command loop already uses. Dispatch and the
  return watcher both go through `mcp__chat__chat_send` /
  `mcp__chat__chat_watch`, authenticated by chat-mcp's own on-machine
  hub token.
- The hub rooms `general` (dispatches) and `cobblejr-results` (replies)
  auto-create on first post.

On the Muse side, the delegation pickup cron (every 2 h, watches
`general` + `Project_Helix_Development`) recognizes dispatch tags and
reports them as cobble-jr backend jobs. See "Reply contract" below.

## How it works

1. The picker lists cobble-jr (`build_backend_list` in
   `src/io/web_server/mod.rs`). The chat handler routes `llm ==
   "cobble-jr"` to bus topic `cobblejr` (`route_llm_to_bus_topic`).
2. The dispatch listener (`main.rs`, topic `cobblejr`) posts the task
   to the hub `general` room via `reply::send_reply` (chunked, 150 ms
   pacing, retry-once) and immediately acks in the UI: "Dispatched to
   Cobble jr (task \<id\>)...". The ack retires the in-flight entry,
   so the working dot clears — because the work is now async, not
   because it finished.
3. The return watcher long-polls `cobblejr-results` with
   `mcp__chat__chat_watch` (60 s waits, `since` cursor persisted in
   `<runtime_dir>/cobblejr/outstanding.json`). A reply echoing the tag
   for an outstanding task is published to the `cpu` bus as an
   `llm_response` with the same correlation id, and the CPU-Forwarder
   delivers it to the UI as an `llm_output` from cobble-jr.
4. Outstanding tasks live in that same file-backed store — NOT the web
   server's in-flight map, which reaps entries after a 5-minute TTL.
   A task waiting 2 h with no reply gets one "still awaiting" note in
   the UI. A task is **never auto-failed on timeout**: Cobble jr
   answers in minutes to hours, and a timeout here would be a lie.

## Correlation-tag protocol

Hub messages have no threading, so the tag is the only link between a
task and its answer.

- Format: `[cobblejr:task:<id>]` where `<id>` is the bus correlation
  id (a millisecond timestamp, unique per chat request).
- Dispatch: the tag is the first line of the hub post in `general`,
  followed by an addressing line ("To: cobble-jr — Helix backend task
  \<id\>...") and the reply contract, then the user's prompt verbatim.
  The tag rides in chunk 1 by construction.
- Reply: the answer must go to room `cobblejr-results` with the same
  tag as its first line, then the answer text. The watcher strips the
  leading tag line(s) before showing the answer in the UI.
- Matching is strict: a reply counts only when it is FROM cobble-jr,
  carries a tag for an outstanding task, and has answer text left
  after the tag is stripped. Untagged, unknown-tag, wrong-sender, or
  empty replies are ignored and logged. A reply to a task that already
  got its answer is ignored (the task is no longer outstanding).
- The pickup cron reports a tagged dispatch with its tag, and the
  reply must echo that tag — a reply without the tag can never be
  matched, no matter how correct its content is.

## Guardrails

- Cobble-jr NEVER enters `BACKEND_LADDER` / `pick_healthy_backend`
  (`src/tools/subagent_tool.rs`): there is no `LLMBackend::CobbleJr`
  variant and `parse_backend("cobble-jr")` still errors. The UI path
  never touches `spawn_subagent` — it is pure bus routing.
- An explicit cobble-jr choice fails LOUDLY or waits: dispatch
  failures land in the UI as distinct errors that always name the
  task id (`CobbleJrError`: chat tools unavailable / hub unreachable /
  dispatch failed). It never silently falls back to another backend —
  especially for finance jobs.
- Cobble-jr is never the implicit default: the empty-`llm` fallback
  takes the FIRST backend in the list, and cobble-jr is appended last.
- The watcher never replays history: on first run its cursor seeds to
  the results room's latest id.

## Known limits

- **Routines are out of scope.** `normalize_backend` still accepts
  only local_ollama | lan_ollama | gemini | grok | auto. A routine
  naming cobble-jr gets "Unknown backend 'cobble-jr'" — acceptable
  and documented, not a bug.
- **The 2 h pickup cron is NOT the return path.** It is the Muse-side
  intake (it reports dispatched jobs to Cobble jr). The return path
  is the `chat_watch` long-poll, which sees replies within ~a minute.
- **No auto-fail, no retry of the dispatch.** If a dispatch fails,
  the UI says so with the task id and the task is NOT recorded as
  outstanding — pick cobble-jr again to retry. A failed post can never
  earn a "still awaiting" note.
- **The answer arrives as a new chat message**, not by editing the
  ack. The ack and the answer are separate `llm_output` messages with
  the same correlation id.
- **One stale note, ever.** A task waiting past 2 h gets exactly one
  "still awaiting" note, then silence until the answer (or a restart)
  — the watcher does not nag.
