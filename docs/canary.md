# Canary tripwires in Helix

Helix hosts the canary ping watcher on the R630 (same server, no
separate service). Opening a canary file pings Helix, which logs the
hit and posts `CANARY HIT: "<label>" ...` to the chat hub `general`
room, where Cobble jr sees it.

## Setup

1. Enable in the live `config.toml` (file only, never the web UI):

   ```toml
   [canary]
   enabled = true
   bind = "0.0.0.0:8788"
   hub_room = "general"
   cooldown_secs = 60
   ```

2. Generate one set per location with the standalone tool
   (https://github.com/micro-tech/canary), pointing at the R630:

   ```
   canary gen --base-url http://192.168.1.168:8788 --label "ASUS D drive root" --out D:\canary-d
   ```

3. Copy the generator's `canaries.jsonl` registry to
   `~/helix/canary/canaries.jsonl` on the R630. It is re-read on
   every hit, so new sets need no restart. Tokens in it are secrets;
   `canary/` is gitignored.

4. Restart Helix, check `curl http://192.168.1.168:8788/health`,
   open a test canary HTML, watch for the hub alert.

Hits append to `~/helix/canary/alerts.jsonl`. Repeat hits from the
same token+IP inside `cooldown_secs` are logged but not re-posted
(the HTML canary fires twice per open: gif + fetch).

Limits: LAN opens only (base URL is the R630 LAN IP); no network =
no ping; IP may be NAT/VPN. For anywhere-with-internet, run the
standalone watcher on the KVM instead.
