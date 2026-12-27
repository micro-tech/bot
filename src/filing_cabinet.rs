//! Filing Cabinet phase 1 (task 476): dual-path document storage.
//!
//! Local path is real: content-addressed files under a private root,
//! organized into drawers, with a JSON manifest (sha256, size, timestamps).
//! Off-site path is interface-only: Google Drive / OneDrive gateway stubs
//! that fail closed as `NotConfigured` until a later phase wires OAuth.
//! No secrets live here — config carries only credential *env var names*.

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_MAX_FILE_BYTES: u64 = 64 * 1024 * 1024;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilingCabinetConfig {
    pub enabled: bool,
    pub root: PathBuf,
    pub max_file_bytes: u64,
    pub google: GatewayConfig,
    pub onedrive: GatewayConfig,
}

impl Default for FilingCabinetConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            root: PathBuf::from("filing-cabinet"),
            max_file_bytes: DEFAULT_MAX_FILE_BYTES,
            google: GatewayConfig::default(),
            onedrive: GatewayConfig::default(),
        }
    }
}

/// Off-site gateway settings. Credential values never enter config;
/// only the name of the environment variable that will hold them.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GatewayConfig {
    pub enabled: bool,
    pub remote_folder_id: Option<String>,
    pub credential_env: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum GatewayKind {
    Google,
    OneDrive,
}

impl GatewayKind {
    pub fn label(self) -> &'static str {
        match self {
            GatewayKind::Google => "google-drive",
            GatewayKind::OneDrive => "onedrive",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CabinetEntry {
    pub drawer: String,
    pub name: String,
    pub sha256: String,
    pub size: u64,
    pub stored_unix: u64,
    /// Gateways this entry has been pushed to (empty in phase 1).
    pub synced_to: Vec<GatewayKind>,
}

#[derive(Debug)]
pub enum CabinetError {
    Disabled,
    InvalidDrawer(String),
    InvalidName(String),
    TooLarge { size: u64, max: u64 },
    NotFound(String),
    Corrupt(String),
    NotConfigured(GatewayKind),
    Io(std::io::Error),
}

impl std::fmt::Display for CabinetError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CabinetError::Disabled => write!(f, "filing cabinet disabled"),
            CabinetError::InvalidDrawer(d) => write!(f, "invalid drawer: {d}"),
            CabinetError::InvalidName(n) => write!(f, "invalid file name: {n}"),
            CabinetError::TooLarge { size, max } => {
                write!(f, "file too large: {size} bytes (max {max})")
            }
            CabinetError::NotFound(n) => write!(f, "not found: {n}"),
            CabinetError::Corrupt(m) => write!(f, "corrupt cabinet: {m}"),
            CabinetError::NotConfigured(k) => {
                write!(f, "{} gateway not configured (phase 1 stub)", k.label())
            }
            CabinetError::Io(e) => write!(f, "io error: {e}"),
        }
    }
}
impl std::error::Error for CabinetError {}
impl From<std::io::Error> for CabinetError {
    fn from(e: std::io::Error) -> Self {
        CabinetError::Io(e)
    }
}

pub type CabinetResult<T> = Result<T, CabinetError>;

fn valid_segment(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= 128
        && !s.starts_with('.')
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.' | ' ' | '(' | ')'))
        && !s.contains("..")
}

pub fn sha256_hex(data: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(data);
    h.finalize().iter().map(|b| format!("{b:02x}")).collect()
}

fn now_unix() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(unix)]
fn restrict(path: &Path, mode: u32) -> CabinetResult<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(())
}
#[cfg(not(unix))]
fn restrict(_path: &Path, _mode: u32) -> CabinetResult<()> {
    Ok(())
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct Manifest {
    entries: BTreeMap<String, CabinetEntry>, // key: drawer/name
}

/// Local filing cabinet: private root, drawer subdirs, manifest index.
pub struct FilingCabinet {
    config: FilingCabinetConfig,
    manifest: Manifest,
}

impl FilingCabinet {
    pub fn open(config: FilingCabinetConfig) -> CabinetResult<Self> {
        if !config.enabled {
            return Err(CabinetError::Disabled);
        }
        std::fs::create_dir_all(&config.root)?;
        restrict(&config.root, 0o700)?;
        let manifest = match std::fs::read(config.root.join("manifest.json")) {
            Ok(bytes) => serde_json::from_slice(&bytes)
                .map_err(|e| CabinetError::Corrupt(format!("manifest parse: {e}")))?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Manifest::default(),
            Err(e) => return Err(e.into()),
        };
        Ok(Self { config, manifest })
    }

    fn save_manifest(&self) -> CabinetResult<()> {
        let tmp = self.config.root.join("manifest.json.tmp");
        std::fs::write(&tmp, serde_json::to_vec_pretty(&self.manifest).unwrap())?;
        restrict(&tmp, 0o600)?;
        std::fs::rename(&tmp, self.config.root.join("manifest.json"))?;
        Ok(())
    }

    fn entry_path(&self, drawer: &str, name: &str) -> PathBuf {
        self.config.root.join(drawer).join(name)
    }

    /// Store bytes in a drawer. Atomic write, 0600, sha256 recorded.
    /// Same drawer/name with different content overwrites (manifest
    /// tracks the new hash); identical content is a no-op dedupe.
    pub fn put(&mut self, drawer: &str, name: &str, data: &[u8]) -> CabinetResult<CabinetEntry> {
        if !valid_segment(drawer) {
            return Err(CabinetError::InvalidDrawer(drawer.into()));
        }
        if !valid_segment(name) {
            return Err(CabinetError::InvalidName(name.into()));
        }
        let size = data.len() as u64;
        if size > self.config.max_file_bytes {
            return Err(CabinetError::TooLarge {
                size,
                max: self.config.max_file_bytes,
            });
        }
        let hash = sha256_hex(data);
        let key = format!("{drawer}/{name}");
        if let Some(existing) = self.manifest.entries.get(&key)
            && existing.sha256 == hash
        {
            return Ok(existing.clone());
        }
        let dir = self.config.root.join(drawer);
        std::fs::create_dir_all(&dir)?;
        restrict(&dir, 0o700)?;
        let tmp = dir.join(format!(".{name}.tmp"));
        std::fs::write(&tmp, data)?;
        restrict(&tmp, 0o600)?;
        std::fs::rename(&tmp, self.entry_path(drawer, name))?;
        let entry = CabinetEntry {
            drawer: drawer.into(),
            name: name.into(),
            sha256: hash,
            size,
            stored_unix: now_unix(),
            synced_to: Vec::new(),
        };
        self.manifest.entries.insert(key, entry.clone());
        self.save_manifest()?;
        Ok(entry)
    }

    /// Read back, verifying sha256 against the manifest (fail closed
    /// on tamper/corruption).
    pub fn get(&self, drawer: &str, name: &str) -> CabinetResult<Vec<u8>> {
        let key = format!("{drawer}/{name}");
        let entry = self
            .manifest
            .entries
            .get(&key)
            .ok_or_else(|| CabinetError::NotFound(key.clone()))?;
        let data = std::fs::read(self.entry_path(drawer, name))?;
        if sha256_hex(&data) != entry.sha256 {
            return Err(CabinetError::Corrupt(format!("hash mismatch: {key}")));
        }
        Ok(data)
    }

    pub fn list(&self, drawer: Option<&str>) -> Vec<CabinetEntry> {
        self.manifest
            .entries
            .values()
            .filter(|e| drawer.is_none_or(|d| e.drawer == d))
            .cloned()
            .collect()
    }

    /// Entries not yet pushed to a gateway — the phase-2 sync queue.
    pub fn pending_sync(&self, kind: GatewayKind) -> Vec<CabinetEntry> {
        self.manifest
            .entries
            .values()
            .filter(|e| !e.synced_to.contains(&kind))
            .cloned()
            .collect()
    }

    pub fn gateway(&self, kind: GatewayKind) -> GatewayStub<'_> {
        let cfg = match kind {
            GatewayKind::Google => &self.config.google,
            GatewayKind::OneDrive => &self.config.onedrive,
        };
        GatewayStub { kind, cfg }
    }
}

/// Off-site gateway interface. Phase 1: stubs only, fail closed.
pub trait OffsiteGateway {
    fn kind(&self) -> GatewayKind;
    fn push(&self, entry: &CabinetEntry, data: &[u8]) -> CabinetResult<String>;
    fn pull(&self, remote_id: &str) -> CabinetResult<Vec<u8>>;
}

pub struct GatewayStub<'a> {
    kind: GatewayKind,
    cfg: &'a GatewayConfig,
}

impl GatewayStub<'_> {
    /// Configured means enabled + folder + credential env var present.
    /// Even then phase 1 has no transport, so push/pull still fail
    /// closed — this only reports readiness for phase 2.
    pub fn ready(&self) -> bool {
        self.cfg.enabled
            && self.cfg.remote_folder_id.is_some()
            && self
                .cfg
                .credential_env
                .as_deref()
                .is_some_and(|v| std::env::var_os(v).is_some())
    }
}

impl OffsiteGateway for GatewayStub<'_> {
    fn kind(&self) -> GatewayKind {
        self.kind
    }
    fn push(&self, _entry: &CabinetEntry, _data: &[u8]) -> CabinetResult<String> {
        Err(CabinetError::NotConfigured(self.kind))
    }
    fn pull(&self, _remote_id: &str) -> CabinetResult<Vec<u8>> {
        Err(CabinetError::NotConfigured(self.kind))
    }
}

/// One .csv found by the migration planner (dry-run manifest row).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CsvMigrationEntry {
    pub source: PathBuf,
    pub name: String,
    pub sha256: String,
    pub size: u64,
    /// True when an earlier entry already carries this exact hash:
    /// dedupe keeps the first as canonical, lists the rest.
    pub duplicate_of: Option<PathBuf>,
    /// True when another entry has the same file name but different
    /// content — John resolves before anything moves.
    pub name_conflict: bool,
}

/// Dry-run manifest for Rosey's one-time .csv move into the cabinet.
/// Planning moves nothing; `dry_run` is always true here.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CsvMigrationPlan {
    pub drawer: String,
    pub dry_run: bool,
    pub entries: Vec<CsvMigrationEntry>,
}

impl CsvMigrationPlan {
    pub fn canonical(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| e.duplicate_of.is_none())
            .count()
    }
    pub fn duplicates(&self) -> usize {
        self.entries
            .iter()
            .filter(|e| e.duplicate_of.is_some())
            .count()
    }
    pub fn conflicts(&self) -> usize {
        self.entries.iter().filter(|e| e.name_conflict).count()
    }
}

/// Walk `root` recursively, inventory every .csv (case-insensitive),
/// hash it, dedupe by sha256, flag name conflicts. Read-only: no file
/// is moved, copied, or deleted. Symlinks are not followed.
pub fn plan_csv_migration(root: &Path, drawer: &str) -> CabinetResult<CsvMigrationPlan> {
    if !valid_segment(drawer) {
        return Err(CabinetError::InvalidDrawer(drawer.into()));
    }
    let mut found: Vec<PathBuf> = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        for entry in std::fs::read_dir(&dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_dir() {
                stack.push(entry.path());
            } else if ft.is_file()
                && entry
                    .path()
                    .extension()
                    .is_some_and(|e| e.eq_ignore_ascii_case("csv"))
            {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    let mut entries: Vec<CsvMigrationEntry> = Vec::new();
    for source in found {
        let data = std::fs::read(&source)?;
        let hash = sha256_hex(&data);
        let name = source
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default();
        let duplicate_of = entries
            .iter()
            .find(|e| e.sha256 == hash)
            .map(|e| e.source.clone());
        let name_conflict =
            duplicate_of.is_none() && entries.iter().any(|e| e.name == name && e.sha256 != hash);
        if name_conflict {
            for e in entries.iter_mut().filter(|e| e.name == name) {
                e.name_conflict = true;
            }
        }
        entries.push(CsvMigrationEntry {
            source,
            name,
            sha256: hash,
            size: data.len() as u64,
            duplicate_of,
            name_conflict,
        });
    }
    Ok(CsvMigrationPlan {
        drawer: drawer.into(),
        dry_run: true,
        entries,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_root(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!(
            "helix-cabinet-{tag}-{}-{}",
            std::process::id(),
            now_unix()
        ));
        let _ = std::fs::remove_dir_all(&p);
        p
    }

    fn open(tag: &str) -> (FilingCabinet, PathBuf) {
        let root = temp_root(tag);
        let cab = FilingCabinet::open(FilingCabinetConfig {
            enabled: true,
            root: root.clone(),
            max_file_bytes: 1024,
            ..Default::default()
        })
        .unwrap();
        (cab, root)
    }

    #[test]
    fn put_get_list_roundtrip_and_dedupe() {
        let (mut cab, root) = open("roundtrip");
        let e = cab.put("township", "minutes.pdf", b"hello").unwrap();
        assert_eq!(e.size, 5);
        assert_eq!(e.sha256, sha256_hex(b"hello"));
        assert_eq!(cab.get("township", "minutes.pdf").unwrap(), b"hello");
        let again = cab.put("township", "minutes.pdf", b"hello").unwrap();
        assert_eq!(again.stored_unix, e.stored_unix);
        cab.put("finance", "bill.txt", b"42").unwrap();
        assert_eq!(cab.list(None).len(), 2);
        assert_eq!(cab.list(Some("finance")).len(), 1);
        assert_eq!(cab.pending_sync(GatewayKind::Google).len(), 2);
        // Manifest survives reopen.
        drop(cab);
        let cab2 = FilingCabinet::open(FilingCabinetConfig {
            enabled: true,
            root: root.clone(),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(cab2.get("township", "minutes.pdf").unwrap(), b"hello");
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn traversal_and_limits_rejected() {
        let (mut cab, root) = open("guard");
        assert!(matches!(
            cab.put("../etc", "x", b"y"),
            Err(CabinetError::InvalidDrawer(_))
        ));
        assert!(matches!(
            cab.put("ok", "../passwd", b"y"),
            Err(CabinetError::InvalidName(_))
        ));
        assert!(matches!(
            cab.put("ok", "big.bin", &vec![0u8; 2048]),
            Err(CabinetError::TooLarge { .. })
        ));
        assert!(matches!(
            cab.get("ok", "missing"),
            Err(CabinetError::NotFound(_))
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn tamper_detected_and_disabled_fails_closed() {
        let (mut cab, root) = open("tamper");
        cab.put("d", "f.txt", b"original").unwrap();
        std::fs::write(root.join("d").join("f.txt"), b"tampered!").unwrap();
        assert!(matches!(
            cab.get("d", "f.txt"),
            Err(CabinetError::Corrupt(_))
        ));
        assert!(matches!(
            FilingCabinet::open(FilingCabinetConfig::default()),
            Err(CabinetError::Disabled)
        ));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn gateways_fail_closed_phase1() {
        let (mut cab, root) = open("gateway");
        let e = cab.put("d", "f.txt", b"data").unwrap();
        for kind in [GatewayKind::Google, GatewayKind::OneDrive] {
            let gw = cab.gateway(kind);
            assert_eq!(gw.kind(), kind);
            assert!(!gw.ready());
            assert!(matches!(
                gw.push(&e, b"data"),
                Err(CabinetError::NotConfigured(_))
            ));
            assert!(matches!(
                gw.pull("remote-id"),
                Err(CabinetError::NotConfigured(_))
            ));
        }
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn csv_migration_plan_dry_run_dedupes_and_flags_conflicts() {
        let root = temp_root("csvplan");
        std::fs::create_dir_all(root.join("sub")).unwrap();
        std::fs::write(root.join("register.csv"), b"a,1\n").unwrap();
        std::fs::write(root.join("sub").join("register.csv"), b"a,1\n").unwrap();
        std::fs::write(root.join("sub").join("other.CSV"), b"b,2\n").unwrap();
        std::fs::write(root.join("notes.txt"), b"ignore").unwrap();
        let plan = plan_csv_migration(&root, "finance").unwrap();
        assert!(plan.dry_run);
        assert_eq!(plan.entries.len(), 3);
        assert_eq!(plan.canonical(), 2);
        assert_eq!(plan.duplicates(), 1);
        assert_eq!(plan.conflicts(), 0);
        // Dry-run moved nothing:
        assert!(root.join("register.csv").exists());
        // Same name, different content = conflict on both rows:
        std::fs::write(root.join("sub").join("register.csv"), b"a,9\n").unwrap();
        let plan = plan_csv_migration(&root, "finance").unwrap();
        assert_eq!(plan.duplicates(), 0);
        assert_eq!(plan.conflicts(), 2);
        assert!(matches!(
            plan_csv_migration(&root, "../etc"),
            Err(CabinetError::InvalidDrawer(_))
        ));
        let _ = std::fs::remove_dir_all(root);
    }
}
