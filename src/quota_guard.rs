//! Workspace disk-quota guard (task 424).
//!
//! On 2026-12-02 the nightly `cargo build --all-targets` failed at link
//! time with `Disk quota exceeded (os error 122)`: the `~/workspace`
//! quota is invisible to `df` (and to `statvfs`), so the build died
//! mid-link with a misleading `cc` error after the check had passed.
//! The guard has two parts:
//!
//! 1. **Probe** — before the nightly builds, write a probe file of
//!    `DEFAULT_PROBE_BYTES` into the repo's `target/` dir and `sync_all`
//!    it, forcing the quota to trip *now* with a clear message instead
//!    of mid-link. Buffered writes alone would not trip it (the kernel
//!    only charges the quota when the pages are actually allocated), so
//!    the sync is load-bearing. The probe file is removed on every path.
//! 2. **Cleanup** — list (dry-run by default) or remove stale cargo
//!    `target/` dirs from already-merged scratch worktrees, so the
//!    nightly run can reclaim headroom before building.
//!
//! Safety rules for cleanup (enforced here, not by convention):
//! - Only dirs under `<workspace>/qm-work/` are candidates — the live
//!   repos (`bot-repo`, `grok-cli-cache`, ...) are NEVER touched.
//! - Only dirs named exactly `target`.
//! - Only dirs containing cargo's `CACHEDIR.TAG` marker (proves it is
//!   a cargo target dir, not some other folder named `target`).
//! - Only dirs whose mtime is older than the threshold.
//!   Anything else is left alone, and the nightly run reviews the dry-run
//!   list before applying.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Default probe size: 256 MiB. Linking the Helix test binaries needs
/// hundreds of MB; a probe much smaller than that would pass while the
/// link still trips the quota.
pub const DEFAULT_PROBE_BYTES: u64 = 256 * 1024 * 1024;

/// Chunk size for probe writes, so a quota failure aborts early instead
/// of buffering the whole probe first.
const PROBE_CHUNK_BYTES: usize = 8 * 1024 * 1024;

/// Marker file cargo writes at the root of every `target/` dir.
const CACHEDIR_TAG: &str = "CACHEDIR.TAG";

/// Scratch-worktree root (relative to the workspace root). Only target
/// dirs under here are ever cleanup candidates.
const SCRATCH_ROOT: &str = "qm-work";

/// Outcome of a quota probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// The full probe wrote and synced: at least `probe_bytes` of
    /// headroom exists in this directory.
    HeadroomOk,
    /// The write or sync hit EDQUOT/ENOSPC: headroom is below the probe
    /// size; do not start a build here.
    QuotaLow,
}

/// True when an I/O error means the disk quota (or disk) is full: raw
/// OS error EDQUOT (122) or ENOSPC (28), or `ErrorKind::StorageFull`
/// (which std maps from both on Linux). Any other error — permission
/// denied, missing dir, not-a-directory — is NOT a quota error.
pub fn is_quota_error(e: &io::Error) -> bool {
    matches!(e.raw_os_error(), Some(122) | Some(28)) || e.kind() == io::ErrorKind::StorageFull
}

fn probe_file_name() -> String {
    format!(".quota-probe-{}", std::process::id())
}

/// Write a probe file of `probe_bytes` into `dir` and force allocation
/// with `sync_all`, then remove the probe file. Returns `HeadroomOk`
/// when the full probe wrote and synced, `QuotaLow` when the write or
/// sync hit EDQUOT/ENOSPC, and `Err` for any other I/O failure (the
/// caller reports those as a probe failure, not a quota verdict).
/// The probe file is removed on every path (best effort on failure).
/// `dir` is created when missing — it is a regenerable `target/` dir.
pub fn probe_quota(dir: &Path, probe_bytes: u64) -> io::Result<ProbeOutcome> {
    fs::create_dir_all(dir)?;
    let path = dir.join(probe_file_name());
    let outcome = write_probe(&path, probe_bytes);
    // The probe file must never be left behind: it would eat the very
    // headroom it measured.
    let _ = fs::remove_file(&path);
    outcome
}

fn write_probe(path: &Path, probe_bytes: u64) -> io::Result<ProbeOutcome> {
    let mut file = fs::File::create(path)?;
    let chunk = vec![0u8; PROBE_CHUNK_BYTES];
    let mut remaining = probe_bytes;
    while remaining > 0 {
        let n = remaining.min(PROBE_CHUNK_BYTES as u64) as usize;
        match file.write_all(&chunk[..n]) {
            Ok(()) => remaining -= n as u64,
            Err(e) if is_quota_error(&e) => return Ok(ProbeOutcome::QuotaLow),
            Err(e) => return Err(e),
        }
    }
    // Flush + sync forces the kernel to allocate the pages (and charge
    // the quota) now; without this the writes could sit in the page
    // cache and the probe would pass on a full disk.
    match file.sync_all() {
        Ok(()) => Ok(ProbeOutcome::HeadroomOk),
        Err(e) if is_quota_error(&e) => Ok(ProbeOutcome::QuotaLow),
        Err(e) => Err(e),
    }
}

/// One stale cargo target dir found by the scan.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StaleTarget {
    /// The `target/` dir itself.
    pub path: PathBuf,
    /// Recursive size in bytes (symlinks skipped, unreadable entries 0).
    pub bytes: u64,
}

/// Sum the recursive size of `dir` in bytes. Symlinks are skipped (no
/// cycle risk, no double-counting); unreadable entries count as 0.
pub fn dir_size(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            if ft.is_dir() {
                stack.push(entry.path());
            } else if let Ok(md) = entry.metadata() {
                total += md.len();
            }
        }
    }
    total
}

/// Find stale cargo `target/` dirs under `workspace_root`:
/// - only under `<root>/qm-work/` (scratch worktrees; never the live
///   repos, never anything outside `qm-work`),
/// - dir named exactly `target`,
/// - contains a `CACHEDIR.TAG` file,
/// - last modified older than `older_than` before `now` (`now` is a
///   parameter so tests can pin the clock).
///   A selected dir is not descended into. Results are sorted by path
///   for deterministic output.
pub fn find_stale_targets(
    workspace_root: &Path,
    older_than: Duration,
    now: SystemTime,
) -> Vec<StaleTarget> {
    let cutoff = now
        .checked_sub(older_than)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    let scratch = workspace_root.join(SCRATCH_ROOT);
    let mut out = Vec::new();
    let mut stack = vec![scratch];
    while let Some(d) = stack.pop() {
        let Ok(entries) = fs::read_dir(&d) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            // Skip hidden dirs (e.g. .git inside a worktree).
            if entry
                .file_name()
                .to_str()
                .is_some_and(|n| n.starts_with('.'))
            {
                continue;
            }
            let path = entry.path();
            if entry.file_name() == "target"
                && path.join(CACHEDIR_TAG).is_file()
                && let Ok(md) = fs::metadata(&path)
                && let Ok(mtime) = md.modified()
                && mtime < cutoff
            {
                // Stale target dir: select it, do not descend.
                out.push(StaleTarget {
                    bytes: dir_size(&path),
                    path,
                });
                continue;
            }
            stack.push(path);
        }
    }
    out.sort_by(|a, b| a.path.cmp(&b.path));
    out
}

/// Remove the listed dirs (or just report them when `dry_run`).
/// Returns `(removed, failed, freed_bytes)`; `freed_bytes` counts only
/// dirs actually removed. A dir that fails to remove is counted in
/// `failed` and the rest still proceed.
pub fn cleanup_stale_targets(dirs: &[StaleTarget], dry_run: bool) -> (usize, usize, u64) {
    if dry_run {
        return (0, 0, 0);
    }
    let mut removed = 0usize;
    let mut failed = 0usize;
    let mut freed = 0u64;
    for d in dirs {
        match fs::remove_dir_all(&d.path) {
            Ok(()) => {
                removed += 1;
                freed += d.bytes;
            }
            Err(_) => failed += 1,
        }
    }
    (removed, failed, freed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn test_tree(tag: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "helix-quota-guard-test-{tag}-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).unwrap();
        root
    }

    #[test]
    fn is_quota_error_classifies_edquot_and_enospc() {
        // GIVEN raw OS errors:
        assert!(is_quota_error(&io::Error::from_raw_os_error(122))); // EDQUOT
        assert!(is_quota_error(&io::Error::from_raw_os_error(28))); // ENOSPC
        assert!(is_quota_error(&io::Error::from(io::ErrorKind::StorageFull)));
        // THEN other errors are not quota errors:
        assert!(!is_quota_error(&io::Error::from_raw_os_error(13))); // EACCES
        assert!(!is_quota_error(&io::Error::from(io::ErrorKind::NotFound)));
        assert!(!is_quota_error(&io::Error::from(
            io::ErrorKind::PermissionDenied
        )));
    }

    #[test]
    fn probe_succeeds_and_removes_probe_file() {
        // GIVEN a writable dir:
        let root = test_tree("probe-ok");
        let dir = root.join("target");
        // WHEN probing with a small size:
        let out = probe_quota(&dir, 64 * 1024).expect("probe runs");
        // THEN headroom is OK and no probe file is left behind:
        assert_eq!(out, ProbeOutcome::HeadroomOk);
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn probe_on_file_path_is_an_error_not_quota_low() {
        // GIVEN a path that is a file, not a dir:
        let root = test_tree("probe-file");
        let file = root.join("not-a-dir");
        fs::write(&file, b"x").unwrap();
        // WHEN probing it:
        let out = probe_quota(&file, 1024);
        // THEN it errors (create_dir_all / File::create fail) rather
        // than misreporting quota trouble:
        assert!(out.is_err());
        assert!(!matches!(out, Ok(ProbeOutcome::QuotaLow)));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn dir_size_sums_files_and_skips_symlinks() {
        // GIVEN a tree with two files and a symlink to one of them:
        let root = test_tree("dir-size");
        fs::write(root.join("a.bin"), vec![0u8; 100]).unwrap();
        let sub = root.join("sub");
        fs::create_dir_all(&sub).unwrap();
        fs::write(sub.join("b.bin"), vec![0u8; 50]).unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root.join("a.bin"), root.join("link")).unwrap();
        // WHEN sized:
        assert_eq!(dir_size(&root), 150);
        let _ = fs::remove_dir_all(&root);
    }

    fn make_target(root: &Path, rel: &str, with_tag: bool, fill_bytes: usize) -> PathBuf {
        let dir = root.join(rel);
        fs::create_dir_all(&dir).unwrap();
        if with_tag {
            fs::write(dir.join(CACHEDIR_TAG), b"").unwrap();
        }
        if fill_bytes > 0 {
            fs::write(dir.join("filler"), vec![0u8; fill_bytes]).unwrap();
        }
        dir
    }

    #[test]
    fn find_stale_targets_selects_only_tagged_old_qmwork_targets() {
        // GIVEN a workspace tree:
        let root = test_tree("find");
        // - stale: qm-work, tagged, with content:
        make_target(&root, "qm-work/w1/target", true, 1234);
        // - no tag:
        make_target(&root, "qm-work/w2/target", false, 10);
        // - not named target:
        make_target(&root, "qm-work/w4/build", true, 10);
        // - live repo (tagged, but NOT under qm-work):
        make_target(&root, "bot-repo/target", true, 10);
        let now = SystemTime::now();
        // WHEN scanning with a zero threshold (everything counts old):
        let found = find_stale_targets(&root, Duration::ZERO, now);
        // THEN only the qm-work tagged target is selected, with its size:
        assert_eq!(found.len(), 1, "found: {:?}", found);
        assert_eq!(found[0].path, root.join("qm-work/w1/target"));
        assert_eq!(found[0].bytes, 1234);
        // WHEN scanning with a one-year threshold (nothing is that old):
        let found = find_stale_targets(&root, Duration::from_secs(365 * 24 * 3600), now);
        // THEN nothing is selected:
        assert!(found.is_empty());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn find_stale_targets_does_not_descend_into_selected() {
        // GIVEN a selected target dir containing a nested target dir:
        let root = test_tree("nested");
        make_target(&root, "qm-work/w1/target", true, 10);
        make_target(&root, "qm-work/w1/target/sub/target", true, 10);
        // WHEN scanning:
        let found = find_stale_targets(&root, Duration::ZERO, SystemTime::now());
        // THEN only the outer one is listed:
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, root.join("qm-work/w1/target"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn cleanup_dry_run_removes_nothing_and_apply_removes() {
        // GIVEN one stale target:
        let root = test_tree("cleanup");
        let dir = make_target(&root, "qm-work/w1/target", true, 100);
        let found = find_stale_targets(&root, Duration::ZERO, SystemTime::now());
        assert_eq!(found.len(), 1);
        // WHEN dry-running:
        let (removed, failed, freed) = cleanup_stale_targets(&found, true);
        // THEN nothing is removed:
        assert_eq!((removed, failed, freed), (0, 0, 0));
        assert!(dir.exists());
        // WHEN applying:
        let (removed, failed, freed) = cleanup_stale_targets(&found, false);
        // THEN it is removed and the freed bytes are reported:
        assert_eq!((removed, failed), (1, 0));
        assert_eq!(freed, 100);
        assert!(!dir.exists());
        let _ = fs::remove_dir_all(&root);
    }
}
