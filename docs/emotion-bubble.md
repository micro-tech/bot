# Emotion bubble in Helix (task 446)

Design: grill Q1-Q22 with John, Dec 11 2026. Mood layer only, never
overrides task logic. Independent agent feelings on a bubble level:
valence -10 mad/hurt .. +10 happy, arousal -10 calm .. +10 excited,
named sectors around the outside. Analyzer is a local LLM on the
.149 server inside emotion-bubble-mcp; nothing leaves the LAN.

Enforcement (Q22, both layers):
1. Hard: Helix pre-process hook (src/emotion.rs) calls
   emotion_observe on every web-chat / user_input prompt before the
   LLM runs and prepends the tone hint. Timeout or failure proceeds
   without mood; chat never blocks.
2. Soft: agent.md rule from the emotion-bubble-mcp README, for
   agents whose code we do not control.

Debug: /emotion in web chat shows live bubble state. It is a system
command, never a model prompt: with no valid state it reports
unavailable plus the config hint, it does not invent a mood.

## R630 install (John, one step at a time)

1. Build the server on the R630:
   git clone https://github.com/micro-tech/emotion-bubble-mcp
   cd emotion-bubble-mcp && cargo build --release
   mkdir -p ~/.local/bin
   cp target/release/emotion-bubble-mcp ~/.local/bin/
   cp emotion-bubble.example.toml ~/emotion-bubble.toml
   Edit emotion-bubble.toml: analyzer url http://192.168.1.149:11434,
   model to a small fast model present on .149, guardrail middle,
   baseline to taste.
2. Add to the live file ~/helix/config.toml only (never web UI save;
   check non-ASCII first with grep -nP '[^\x00-\x7F]' ~/helix/config.toml):

[mcp]
enabled = true

[[mcp.servers]]
name = "emotion"
command = "/home/cobble/.local/bin/emotion-bubble-mcp"
args = ["--config", "/home/cobble/emotion-bubble.toml"]

[emotion]
enabled = true
server = "emotion"
guardrail = "middle"
timeout_ms = 15000
debug = true

   Copy the built binary to that command path first. Note the double
   brackets on [[mcp.servers]]; single brackets break the whole file.
3. Restart Helix, send a web chat message, then /emotion.
   Expect sector/valence/arousal JSON. Journal shows emotion state
   lines while debug = true.

## Troubleshooting

- Journal: failed to spawn server 'emotion': No such file or
  directory — the [[mcp.servers]] emotion command path does not exist
  on this machine. A leftover placeholder such as
  /path/to/emotion-bubble-mcp (and /path/to/emotion-bubble.toml in
  args) is the usual cause: replace both with the real installed
  paths above, or remove/comment the emotion server entry and set
  [emotion] enabled = false until it is installed.
- /emotion says disabled: [emotion] section missing or enabled =
  false in the live config.toml Helix actually loaded (check the
  startup log line naming the config file; a stale /etc/helix copy
  is not the live one).
- /emotion says unavailable: enabled, but no valid state came back —
  server spawn failed, timed out, or the analyzer on .149 is down.
  The reply is the real status; no mood is invented.
