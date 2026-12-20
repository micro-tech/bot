# Defined-agent personas

Persona files live at `<runtime>/agents/<role>.md` and show in the web UI
Defined agents list (idle until spawned; click for history, orders, and
editable config).

Runtime `agents/` is gitignored: live personas are local state, edited in
the UI and never committed. Shipped seed templates live in
`assets/personas/` and are compiled in, then seeded into the runtime dir
never-overwrite on first use. Shipped roster seeds: Colonel Rook
(audit/oversight), Corporal Radar (report synthesis/dispatch), and
Sentinel (Scout & Financial Recon, vigilant, voice M2).

Sentinel runs 24h/day: the seeded `sentinel-watch` routine fires
`every 1h` around the clock (routines are interval jobs, not a resident
process), enabled, `agent_role: sentinel`, backend `local_ollama`,
`local_only: true` (finance recon never leaves the LAN), bounded to 10
tool rounds. Each watch first appends the hourly network-capture line
in-process, then Sentinel reads `logs/network_capture.log` as part of
the same run — there is no separate network-capture routine (existing
`routines.json` entries migrate on load; a legacy entry is kept only
if Sentinel is disabled). It merges into existing `routines.json` on
load; disable it there or in the routines UI to stop the watch.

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

## Duplicate display-name personas (two Veras)

Built-in roles keep their internal stem: Corporal Vera is
`chat-task-read`, Private Lance is `loop-drafter`, Sergeant Trace is
`loop-worker`. Spawning by display name resolves to the canonical
role file; it never auto-builds `corporal-vera.md` / `private-lance.md`
/ `sergeant-trace.md` beside it.

If a stray alias file already exists from before that fix, the roster
hides it while the canonical file exists, so one agent shows. Safe
cleanup on the R630 (keep the canonical file — it carries the real
tools allowlist; the alias is only an auto-built starter):

```
ls ~/helix/agents/
mv ~/helix/agents/corporal-vera.md ~/helix/agents/corporal-vera.md.bak-dupe
```

Move, do not delete, until the roster shows one Vera after a restart;
then the `.bak-dupe` file can go. Never remove `chat-task-read.md`.
