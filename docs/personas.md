# Defined-agent personas

Persona files live at `<runtime>/agents/<role>.md` and show in the web UI
Defined agents list (idle until spawned; click for history, orders, and
editable config).

Runtime `agents/` is gitignored: live personas are local state, edited in
the UI and never committed. Shipped seed templates live in
`assets/personas/` and are compiled in, then seeded into the runtime dir
never-overwrite on first use.

Full template fields: name, role, personality, emotion (baseline
valence/arousal, guardrail), voice (TTS voice, rate, pitch, style),
autonomy, schedule, quiet hours, tools allowlist, tools denied — plus body
sections for personality, emotion, speech/voice, independence, tools,
memory, reporting, and limits/escalation.

## Upgrading old-format personas

Old files (only a `tools:` allowlist and orders, e.g. the original
`chat-task-read`, `loop-worker`, `loop-drafter`) upgrade in place:

- Web UI: open the agent, click **Upgrade persona** (enabled only when the
  file is old format). Endpoint: token-gated
  `POST /api/agents/{role}/upgrade`.
- Shipped `loop-worker` / `loop-drafter` files are already full template
  (fresh seeds get them; existing R630 copies upgrade via the button, so
  John's edits are never silently rewritten). `chat-task-read` is a
  managed file rewritten on task submit; its generator now emits the
  full template.
- Upgrade preserves every existing frontmatter line (including the exact
  `tools:` allowlist) and the original body verbatim under
  "Original role / orders (preserved)". Backups rotate (`.bak.1`…), a
  `.pending` draft blocks the upgrade, and upgrading an already-current
  file is a no-op.

Distinct defaults: Chat Task Read voice F4, Loop Worker M3, Loop Drafter
F2; new named agents get their own personality/voice profile at spawn.
