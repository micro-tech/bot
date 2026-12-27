#!/usr/bin/env bash
# Helix deploy script (task 486, versioned in repo — replaces the
# untracked home copy that zeroed config Dec 27 2026).
# Rules: never back up/restore an empty config; find a nonempty
# survivor (primary, /etc, newest .bak-*) or refuse; verify both
# copies nonempty + identical + runtime-user owned 0600 after.
set -euo pipefail
cd "$(dirname "$0")"
REPO="$PWD"; PRIMARY="$REPO/config.toml"; ETC="/etc/helix/config.toml"
RUNTIME_USER="${HELIX_RUNTIME_USER:-cobble}"
nonempty() { [ -s "$1" ]; }
survivor() {
  nonempty "$PRIMARY" && { echo "$PRIMARY"; return; }
  nonempty "$ETC" && { echo "$ETC"; return; }
  # newest nonempty backup either side (epoch suffix sorts)
  ls -1 "$REPO"/config.toml.bak-* /etc/helix/config.toml.bak-* 2>/dev/null \
    | sort | while read -r f; do nonempty "$f" && echo "$f"; done | tail -1
}
SRC="$(survivor || true)"
[ -n "${SRC:-}" ] && nonempty "$SRC" || {
  echo "ERROR: no nonempty config survivor (primary/etc/backups) — refusing install" >&2; exit 1; }
BACKUP="$HOME/helix-config-backup-$(date +%Y%m%d-%H%M%S).toml"
cp -p "$SRC" "$BACKUP"; nonempty "$BACKUP" || { echo "ERROR: backup empty" >&2; exit 1; }
echo "[deploy] config survivor $SRC backed up to $BACKUP ($(wc -c <"$BACKUP") bytes)"
# restore primary from survivor before pull/build so source is real
[ "$SRC" = "$PRIMARY" ] || cp -p "$BACKUP" "$PRIMARY"
chmod 600 "$PRIMARY" "$BACKUP" 2>/dev/null || true
sudo -v
( while true; do sudo -n true; sleep 60; done ) & KEEP=$!
trap 'kill $KEEP 2>/dev/null || true' EXIT
git pull --ff-only
# pull must not zero config; restore from verified backup if it did
nonempty "$PRIMARY" || { echo "[deploy] config empty after pull — restoring backup"; cp -p "$BACKUP" "$PRIMARY"; }
export PATH="$HOME/.cargo/bin:$PATH"
cargo build --release
nonempty "$PRIMARY" || cp -p "$BACKUP" "$PRIMARY"
./target/release/installer || sudo ./target/release/installer
# post-verify: both nonempty, identical, owned by runtime user 0600
for f in "$PRIMARY" "$ETC"; do
  nonempty "$f" || { echo "ERROR: $f empty after install — restoring $BACKUP" >&2;
    sudo cp -p "$BACKUP" "$PRIMARY"; sudo cp -p "$BACKUP" "$ETC"; break; }
done
cmp -s "$PRIMARY" "$ETC" || { echo "[deploy] copies diverge — syncing primary to /etc";
  sudo cp -p "$PRIMARY" "$ETC"; }
sudo chown "$RUNTIME_USER:$RUNTIME_USER" "$PRIMARY" "$ETC"
sudo chmod 600 "$PRIMARY" "$ETC"
wc -c "$PRIMARY" "$ETC" "$BACKUP"
sudo systemctl restart helix; sleep 2
ss -tlnp 2>/dev/null | grep 8443 || true
echo "[deploy] done — config preserved from $SRC"
