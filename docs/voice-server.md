# Voice server — rebuild recipe

The live voice box is the `voice` VM on the R630 Proxmox host (Ubuntu
24.04.4, CPU-only, 192.168.1.142). One server serves both TTS and STT for
Helix. This file is the rebuild recipe: if the VM dies, everything below
is what you need to bring it back.

Recorded Dec 6, 2026 (task 436). All facts below were verified live on
the box by John (`cobble@voice`), except where marked.

## What it is

- **Server:** `audiocpp_server` from **audio.cpp**
  (https://github.com/0xShug0/audio.cpp, Apache 2.0, pure C++ on ggml,
  no Python dependency).
- **Install:** git clone, built from source — **not** a prebuilt zip.
- **Location on the box:** `/audio.cpp`
- **Version on the box:** `release-0.6.1`, commit `26dcb5c`
  (`HEAD -> main`, also tagged `last-docker-build`, `origin/main`).
  Previous commits: `92816fc`, `ee940b0`.
- **Upstream now:** v0.9.7 (Nov 30, 2026) — the box is behind; see
  [Upgrade](#upgrade-061--097-decision-open) below.

## Provenance (how to get the same source)

```text
git clone https://github.com/0xShug0/audio.cpp.git /audio.cpp
cd /audio.cpp
git checkout 26dcb5c   # release-0.6.1
```

**Ownership gotcha:** the tree is root-owned (`/audio.cpp` and
everything in it except `models/`, which is owned by `cobble`). Running
git as `cobble` fails with `fatal: detected dubious ownership in
repository at '/audio.cpp'`. Read the log as root (`sudo git -C
/audio.cpp log --oneline -3`) or add the safe-directory exception.

## Build (Linux CPU, Release)

Requirements (per upstream): Linux, GCC 13 or newer, CMake.

From the repository root:

```text
scripts/build_linux.sh --deployment-build --backend cpu \
  --target audiocpp_cli --target audiocpp_server
```

This writes the binaries to `build/linux-cpu-release/bin/` — exactly
where the live binary sits. `--deployment-build` compiles the model-spec
catalog into the binaries so they load GGUF packages standalone. The
model set defaults to `full` (what release builds use). Add `--ccache`
for a ~14x faster rebuild.

Caveat: this command is from the **current** upstream README (v0.9.7
era). The box was built at 0.6.1, and the exact flags John originally
used (whether `--target audiocpp_cli` was included, whether
`--model-set` was passed) are not recorded — but the directory the
build produced matches this command's documented output exactly, so
this is the rebuild command to use.

Result:

```text
/audio.cpp/build/linux-cpu-release/bin/audiocpp_server
```

## Config — `/audio.cpp/server.json` (verbatim, Oct 20, 2026)

```json
{
  "host": "0.0.0.0",
  "port": 8081,
  "backend": "cpu",
  "device": 0,
  "threads": 8,
  "lazy_load": true,
  "models": [
    {
      "id": "supertonic-tts",
      "family": "supertonic",
      "path": "models/Supertonic-3-GGUF",
      "task": "tts",
      "mode": "streaming",
      "default_voice_preset": {
        "voice_id": "M1"
      }
    },
    {
      "id": "citrinet-asr",
      "family": "citrinet_asr",
      "path": "models/Citrinet-ASR-GGUF",
      "task": "asr",
      "mode": "offline"
    }
  ]
}
```

A `server.json.bak` (Oct 20, 2026) sits beside it. Paths in `models`
are relative to the server's working directory (`/audio.cpp` — see the
unit file below).

## Models

| Model | Path on the box | Task | Notes |
| --- | --- | --- | --- |
| Supertonic 3 (99M params, ONNX/GGUF, 31 languages, 44.1 kHz) | `/audio.cpp/models/Supertonic-3-GGUF` | tts, streaming | Default voice M1 |
| Citrinet ASR (`citrinet_asr_q8_0`) | `/audio.cpp/models/Citrinet-ASR-GGUF` | asr, offline | Helix `[voice] stt_model = "citrinet-asr"` |

`models/` is owned by `cobble`; the rest of the tree is root-owned.

**Re-fetching models from scratch:** packages come from the WebUI
Models tab or the native model manager (`audiocpp_model_manager list` /
`install <package-id> --models-root models` — no Python). Package IDs
are declared in `model_specs/*.json`. The exact package IDs for the two
directories above were **not** recorded — if the disk dies and the
models are gone, list the available packages and match by family
(`supertonic`, `citrinet_asr`) and path. Copying `/audio.cpp/models`
off the live box before a rebuild is the safe route.

## How it starts — `audiocpp.service` (verbatim)

The server runs as **root**, started Nov 08, 2026, via systemd
(`audiocpp.service`, loaded active running). Unit file, verbatim from
the box:

```ini
[Unit]
Description=audio.cpp voice inference server
After=network.target

[Service]
Type=simple
WorkingDirectory=/audio.cpp
ExecStart=/audio.cpp/build/linux-cpu-release/bin/audiocpp_server --config /audio.cpp/server.json
Restart=on-failure
RestartSec=5

[Install]
WantedBy=multi-user.target
```

Useful commands (on the voice box):

```text
systemctl status audiocpp.service
systemctl restart audiocpp.service
systemctl cat audiocpp.service   # show the unit file + overrides
```

## How Helix talks to it

Helix is the only client (bot repo holds the client only,
`src/voice/client.rs`):

- **TTS:** `POST http://192.168.1.142:8081/v1/audio/speech` with
  `{model: "supertonic-tts", input, voice, response_format: "wav"}`.
  The voice override flows end to end (Helix config default is M1).
- **STT:** the Citrinet model above; Helix `[voice] stt_model =
  "citrinet-asr"`.
- **Health / model list:** `GET /v1/models`.

### Voice presets — all 10 live (430.4, Dec 6, 2026)

Probed live from the voice box (`curl POST /v1/audio/speech` per
voice): every preset returns 200 + WAV. Supertonic is **not**
one-voice-only, so the Helix-side agent-to-preset map (task 430) can
use any of the ten:

| Voice | Name | Style |
| --- | --- | --- |
| F1 | Sarah | calm, steady |
| F2 | Lily | bright, cheerful |
| F3 | Jessica | broadcast |
| F4 | Olivia | crisp, confident |
| F5 | Emily | gentle, soothing |
| M1 | Alex | lively, upbeat (default) |
| M2 | James | deep, composed |
| M3 | Robert | polished, authoritative |
| M4 | Sam | soft, neutral, youthful |
| M5 | Daniel | warm, soothing |

## Engine status — Supertonic is frozen

Upstream `supertone-inc/supertonic` is **archived** (notice Jul 23,
2026, support ended Aug 2026; preserved at
`supertone-oss-archive/supertonic`; code MIT, weights OpenRAIL-M).
No more voices, fixes, or development from Supertone. The engine
works as-is and the server around it (audio.cpp) is actively
developed — but Supertonic itself will never change.

## Upgrade: 0.6.1 → 0.9.7 (decision open)

The box runs 0.6.1; upstream is at 0.9.7 (Nov 30, 2026). Upgrading
means: pull, rebuild with the command above, restart
`audiocpp.service`, retest TTS + STT. What 0.9.7 brings that matters
here: voice-cloning families built into audio.cpp — **KittenTTS 2**,
**PocketTTS**, **Chatterbox**, **IndexTTS-2** — which is the per-agent
voice cloning path (task 430.9) without any Python.

**Decision for John (open):** stay on 0.6.1 (works today, frozen
engine, no work) vs upgrade to 0.9.7 (cloning families, needs a
rebuild + live retest of both models). No rebuild is forced — the box
works. Record the decision in task 436's details when made.

## Rebuild checklist (from scratch)

1. Provision an Ubuntu 24.04 VM (CPU-only), install GCC 13+ and CMake.
2. Clone audio.cpp to `/audio.cpp`, check out `26dcb5c`
   (or a newer tag if the upgrade decision says so).
3. Build with the command above; confirm
   `build/linux-cpu-release/bin/audiocpp_server` exists.
4. Restore `server.json` from this file; restore `/audio.cpp/models`
   from backup (or re-fetch via the model manager — see Models).
5. Install the unit file as `/etc/systemd/system/audiocpp.service`,
   `systemctl daemon-reload`, `systemctl enable --now audiocpp.service`.
6. Verify: `curl http://192.168.1.142:8081/v1/models` lists both
   models; probe one TTS voice and one ASR round-trip.


## Per-agent voices (task 430, Dec 18 2026)

Different agents speak in different voices. Resolution order, highest
first: explicit `voice` in the speak request, persona-file frontmatter
(`agents/<role>.md`: `voice: {tts_voice: M2, rate: 0.98,
pitch_semitones: -1, style: "short alert lines"}` — the format Sapper's
auto-built personas write), `[voice.agents.<agent>]` config map, then
`default_voice`. The browser sends the reply sender as `agent` with
`/api/voice/speak`; Helix resolves and forwards preset + `speed`
(rate) + `pitch_semitones` + `style` to `/v1/audio/speech`, and returns
the preset used in the `x-helix-voice` response header. Unknown agents
fall back to the default voice, never an error. Rate clamps 0.5-2.0,
pitch -12..+12 semitones. Whether audiocpp_server honours pitch/style
extra fields is a live-drill check (430.5); preset + speed are standard.
