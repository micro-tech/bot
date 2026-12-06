//! File-based tools: log reading, note writing/reading/listing, and repo exploration tools.

use crate::tools::network_discovery::{
    DiscoveredHost, KNOWN_CONFIG_HOSTS, aggregate_hosts, discover, ping_sweep_subnet,
    resolve_hostnames, subnet_base,
};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};

// Bring in chrono for timestamps (already a dependency)

// ── Path sandboxing ───────────────────────────────────────────────────────────

/// Resolve `candidate` against `base_dir` and ensure the canonicalized result
/// stays inside `base_dir`. Defeats `..` segments (e.g. `logs/../../config.toml`)
/// and symlink escapes. `base_dir` should be absolute (we anchor it on
/// `current_dir()` at each call site).
/// `pub(crate)` so the file-display module (task 422) can reuse the same
/// confinement for `uploads/` and `artifacts/`.
pub(crate) fn resolve_inside(base_dir: &Path, candidate: &str) -> Result<PathBuf, String> {
    if candidate.contains('\0') {
        return Err(format!("Security error: invalid path '{}'.", candidate));
    }
    let joined = base_dir.join(candidate);
    let canon = joined
        .canonicalize()
        .map_err(|e| format!("Error reading '{}': {}", candidate, e))?;
    let base_canon = base_dir
        .canonicalize()
        .unwrap_or_else(|_| base_dir.to_path_buf());
    if !canon.starts_with(&base_canon) {
        return Err(format!(
            "Security error: path '{}' escapes the allowed directory.",
            candidate
        ));
    }
    Ok(canon)
}

// ── Existing note/log tools (kept for brevity) ────────────────────────────────

pub fn read_log(args: &Value) -> String {
    let file = args["log_file"].as_str().unwrap_or("logs/chat_log.md");
    let normalised = file.replace('\\', "/");
    if !normalised.starts_with("logs/") {
        return format!(
            "Security error: only files inside logs/ are readable. Got '{}'.",
            file
        );
    }
    // Canonicalize under logs/: rejects `logs/../../config.toml` and symlink
    // escapes while keeping the historical "must start with logs/" contract.
    let base = std::env::current_dir()
        .unwrap_or_else(|_| PathBuf::from("."))
        .join("logs");
    let rel = normalised.strip_prefix("logs/").unwrap_or(&normalised);
    let path = match resolve_inside(&base, rel) {
        Ok(p) => p,
        Err(e) => return e,
    };
    match fs::read_to_string(&path) {
        Ok(content) => {
            const MAX: usize = 2_000;
            if content.len() > MAX {
                format!(
                    "[…showing last {} chars of {}…]\n{}",
                    MAX,
                    file,
                    crate::utils::tail_str(&content, MAX)
                )
            } else if content.is_empty() {
                format!("'{}' exists but is empty.", file)
            } else {
                content
            }
        }
        Err(e) => format!("Error reading '{}': {}", file, e),
    }
}

pub fn write_note(args: &Value) -> String {
    let title = args["title"].as_str().unwrap_or("untitled");
    let content = args["content"].as_str().unwrap_or("");
    let safe = sanitise_filename(title);
    if safe.is_empty() {
        return "Error: note title must contain at least one alphanumeric character.".to_string();
    }
    if let Err(e) = fs::create_dir_all("notes") {
        return format!("Error creating notes/ directory: {}", e);
    }
    let path = format!("notes/{}.md", safe);
    let body = format!("# {}\n\n{}", title, content);
    match fs::write(&path, &body) {
        Ok(_) => format!("✅ Note '{}' saved to {}", title, path),
        Err(e) => format!("Error saving note to '{}': {}", path, e),
    }
}

pub fn read_note(args: &Value) -> String {
    let title = args["title"].as_str().unwrap_or("");
    let safe = sanitise_filename(title);
    let path = format!("notes/{}.md", safe);
    match fs::read_to_string(&path) {
        Ok(content) => content,
        Err(_) => {
            let available = notes_list_internal();
            if available.is_empty() {
                format!("Note '{}' not found. No notes have been saved yet.", title)
            } else {
                format!(
                    "Note '{}' not found.\n\nAvailable notes:\n{}",
                    title,
                    available.join("\n")
                )
            }
        }
    }
}

pub fn list_notes() -> String {
    let notes = notes_list_internal();
    if notes.is_empty() {
        "No notes saved yet. Use write_note to create one.".to_string()
    } else {
        format!("Saved notes ({}):\n{}", notes.len(), notes.join("\n"))
    }
}

fn notes_list_internal() -> Vec<String> {
    fs::read_dir("notes")
        .map(|entries| {
            let mut names: Vec<String> = entries
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|ext| ext == "md"))
                .filter_map(|e| {
                    e.path()
                        .file_stem()
                        .map(|s| format!("  • {}", s.to_string_lossy()))
                })
                .collect();
            names.sort();
            names
        })
        .unwrap_or_default()
}

fn sanitise_filename(s: &str) -> String {
    let safe: String = s
        .chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let mut result = String::new();
    let mut prev_under = false;
    for c in safe.chars() {
        if c == '_' {
            if !prev_under {
                result.push(c);
            }
            prev_under = true;
        } else {
            result.push(c);
            prev_under = false;
        }
    }
    result.trim_matches('_').to_string()
}

// ── Artifact tools (tasks 335, 338) ─────────────────────────────────────────

/// Max bytes of artifact content the model may write in one call.
/// Over-cap content is REJECTED (never silently truncated) — the model must
/// split it or summarise instead.
pub const MAX_ARTIFACT_BYTES: usize = 512 * 1024;

/// Map an artifact `kind` to its file extension. None = unknown kind.
pub fn artifact_extension(kind: &str) -> Option<&'static str> {
    match kind {
        "html" => Some("html"),
        "svg" => Some("svg"),
        "mermaid" => Some("mmd"),
        "markdown" => Some("md"),
        "csv" => Some("csv"),
        "text" => Some("txt"),
        _ => None,
    }
}

/// Shared artifact writer (task 335): the one place that puts model-produced
/// files on disk. `create_artifact` and `create_network_map` both go
/// through here — no duplicated file-writing plumbing.
/// Returns (url, kind, bytes) on success; the url is the path task 336
/// serves (`/artifacts/<file>`). If a file with the computed name already
/// exists (same title, same minute), a `-2`/`-3` suffix is added so a
/// second artifact never silently overwrites the first.
pub fn write_artifact_file(
    kind: &str,
    title: &str,
    content: &str,
) -> Result<(String, String, usize), String> {
    let ext = artifact_extension(kind).ok_or_else(|| {
        format!(
            "Error: unknown artifact kind '{}'. Use one of: html, svg, mermaid, markdown, csv, text.",
            kind
        )
    })?;
    let safe = sanitise_filename(title);
    if safe.is_empty() {
        return Err(
            "Error: artifact title must contain at least one alphanumeric character.".to_string(),
        );
    }
    if content.is_empty() {
        return Err("Error: artifact content is empty — nothing to save.".to_string());
    }
    if content.len() > MAX_ARTIFACT_BYTES {
        return Err(format!(
            "Error: artifact content is {} bytes, over the {} KB cap. Split it into smaller artifacts or summarise instead.",
            content.len(),
            MAX_ARTIFACT_BYTES / 1024
        ));
    }
    if let Err(e) = fs::create_dir_all("artifacts") {
        return Err(format!("Error creating artifacts/ directory: {}", e));
    }
    let stamp = chrono::Utc::now().format("%Y%m%d-%H%M");
    let mut filename = format!("{}-{}.{}", safe, stamp, ext);
    let mut n = 2usize;
    while Path::new("artifacts").join(&filename).exists() {
        filename = format!("{}-{}-{}.{}", safe, stamp, n, ext);
        n += 1;
    }
    let rel = format!("artifacts/{}", filename);
    match fs::write(&rel, content) {
        Ok(_) => Ok((
            format!("/artifacts/{}", filename),
            kind.to_string(),
            content.len(),
        )),
        Err(e) => Err(format!("Error saving artifact to '{}': {}", rel, e)),
    }
}

/// Format the success string the model sees. The Ollama loop parses this
/// exact shape (see `parse_artifact_saved` in io::ollama::tools) to publish
/// the artifact bus message — keep the format stable.
fn artifact_saved_string(url: &str, kind: &str, bytes: usize) -> String {
    format!("✅ Artifact saved: {} ({}, {} bytes)", url, kind, bytes)
}

/// create_artifact(kind, title, content) — task 335.
/// One generic tool for charts/graphs/files: the model writes the full file
/// content, Helix saves it under artifacts/ and serves it at /artifacts/*.
pub fn create_artifact(args: &Value) -> String {
    let kind = args["kind"].as_str().unwrap_or("");
    let title = args["title"].as_str().unwrap_or("");
    let content = args["content"].as_str().unwrap_or("");
    match write_artifact_file(kind, title, content) {
        Ok((url, kind, bytes)) => artifact_saved_string(&url, &kind, bytes),
        Err(e) => e,
    }
}

/// Outcome counts for an artifact prune (task 340).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PruneStats {
    /// Files deleted because they were older than `max_age_days`.
    pub deleted_age: usize,
    /// Files deleted because the dir held more than `max_files`.
    pub deleted_cap: usize,
    /// Files left in the dir.
    pub kept: usize,
}

/// Prune the artifacts dir (task 340): delete files older than
/// `max_age_days` (0 = keep forever), then, if more than `max_files`
/// remain (0 = no cap), delete the oldest beyond the newest `max_files`.
/// Retention is "younger than max_age AND among the newest max_files":
/// the age branch alone never deletes a young file, and the cap only
/// ever deletes the oldest files in the dir. Subdirectories are left
/// alone (artifacts are flat files); files whose mtime cannot be read
/// are kept (never delete when uncertain); a missing dir prunes to
/// zero stats instead of erroring, so the nightly routine stays
/// fail-soft before the first artifact exists.
pub fn prune_artifacts_dir(
    dir: &Path,
    max_age_days: u64,
    max_files: usize,
) -> std::io::Result<PruneStats> {
    let mut stats = PruneStats::default();
    let Ok(entries) = fs::read_dir(dir) else {
        return Ok(stats);
    };
    let mut files: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for entry in entries.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if !ft.is_file() {
            continue;
        }
        let path = entry.path();
        // No mtime -> treat as young (keep); never delete when uncertain.
        let mtime = entry
            .metadata()
            .and_then(|m| m.modified())
            .unwrap_or(std::time::SystemTime::now());
        files.push((path, mtime));
    }
    let now = std::time::SystemTime::now();
    let cutoff = (max_age_days > 0).then(|| {
        now.checked_sub(std::time::Duration::from_secs(max_age_days * 24 * 3600))
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    });
    // Age pass: delete everything older than the cutoff.
    let mut survivors: Vec<(PathBuf, std::time::SystemTime)> = Vec::new();
    for (path, mtime) in files {
        let old = cutoff.is_some_and(|c| mtime < c);
        if old && fs::remove_file(&path).is_ok() {
            stats.deleted_age += 1;
            continue;
        }
        // Not old, or removal failed: the file stays, count it as kept.
        survivors.push((path, mtime));
    }
    // Cap pass: keep only the newest `max_files` survivors.
    if max_files > 0 && survivors.len() > max_files {
        survivors.sort_by_key(|(_, mtime)| *mtime);
        let excess = survivors.len() - max_files;
        for (path, _) in survivors.drain(..excess) {
            if fs::remove_file(&path).is_ok() {
                stats.deleted_cap += 1;
            } else {
                stats.kept += 1;
            }
        }
    }
    stats.kept += survivors.len();
    Ok(stats)
}

/// Escape text for embedding in SVG/XML element content or attributes.
fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// One interface entry from mcp_wire `interfaces` (live shape, Nov 14).
struct WireInterface {
    name: String,
    description: String,
    mac: String,
    mtu: String,
    operstate: String,
    speed: String,
    link_label: String,
    addresses: Vec<String>,
}

/// Leniently read a field that may be a JSON string or a JSON number.
fn field_as_string(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// Parse the mcp_wire `interfaces` result. Accepts `{"interfaces": [...]}` or
/// a bare `[...]` array; every field is optional and defaults to empty, so a
/// schema drift degrades to a sparse map instead of an error.
///
/// Task 343: mcp-wire returns the data TWICE — `result_to_string`
/// (src/mcp_client/manager.rs) concatenates the pretty-printed
/// structuredContent AND the compact text block, joined with "\n". A strict
/// `from_str` fails on the trailing second document, which is exactly the
/// live failure John hit ("failed to return the data in the expected
/// format"). So parse the FIRST JSON document in the string and ignore
/// anything after it. The fix belongs here, not in `result_to_string`
/// (other tools rely on its shape) and not in mcp-wire alone (the bot must
/// tolerate any MCP server that returns both text + structuredContent).
fn parse_wire_interfaces(raw: &str) -> Result<Vec<WireInterface>, String> {
    let mut stream = serde_json::Deserializer::from_str(raw).into_iter::<Value>();
    let v: Value = match stream.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            return Err(format!(
                "Error: wire interfaces output is not JSON ({}): {}",
                e,
                crate::utils::truncate_str(raw, 200)
            ));
        }
        None => {
            return Err(format!(
                "Error: wire interfaces output is not JSON (empty input): {}",
                crate::utils::truncate_str(raw, 200)
            ));
        }
    };
    let arr = v
        .get("interfaces")
        .and_then(|i| i.as_array())
        .or_else(|| v.as_array())
        .ok_or_else(|| "Error: wire interfaces output has no 'interfaces' array.".to_string())?;
    let mut out = Vec::new();
    for it in arr {
        let speed = match it.get("speed_mbps") {
            Some(Value::Number(n)) => {
                let mbps = n.as_u64().unwrap_or(0);
                if mbps > 0 {
                    format!("{} Mbps", mbps)
                } else {
                    String::new()
                }
            }
            Some(Value::String(s)) if !s.is_empty() => s.clone(),
            _ => String::new(),
        };
        let link_label = it
            .get("link_type")
            .and_then(|l| l.get("label"))
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let addresses: Vec<String> = it
            .get("addresses")
            .and_then(|a| a.as_array())
            .map(|a| {
                a.iter()
                    .filter_map(|x| {
                        // Live mcp_wire emits objects {family, address,
                        // prefixlen} (from `ip -j address`); older stubs
                        // emit plain "addr/prefix" strings. Accept both.
                        // Task 341 found the object shape was rendering as
                        // "no addresses" on live data.
                        if let Some(s) = x.as_str() {
                            return Some(s.to_string());
                        }
                        let addr = x.get("address")?.as_str()?;
                        match x.get("prefixlen").and_then(|p| p.as_u64()) {
                            Some(p) => Some(format!("{addr}/{p}")),
                            None => Some(addr.to_string()),
                        }
                    })
                    .collect()
            })
            .unwrap_or_default();
        out.push(WireInterface {
            name: field_as_string(it, "name"),
            description: field_as_string(it, "description"),
            mac: field_as_string(it, "mac"),
            mtu: field_as_string(it, "mtu"),
            operstate: field_as_string(it, "operstate"),
            speed,
            link_label,
            addresses,
        });
    }
    Ok(out)
}

/// Parse distinct live LAN hosts out of an `mcp__wire__capture` output
/// (task 341). Reads the `src` field of each packet summary, keeps only
/// LAN-range IPv4, dedups, sorts for determinism, and caps at
/// `MAP_MAX_HOSTS` (12) so the SVG stays readable.
///
/// MAC addresses are NOT here: the flattened capture summary carries
/// `src`/`dst` IPs only — MACs live in the raw tshark layers, which the
/// tool does not return. The task text's "IPs/MACs" is IPs in practice;
/// the gap is documented, not papered over.
pub fn parse_capture_hosts(capture_json: &str) -> Result<Vec<String>, String> {
    let mut stream = serde_json::Deserializer::from_str(capture_json).into_iter::<Value>();
    let v: Value = match stream.next() {
        Some(Ok(v)) => v,
        Some(Err(e)) => {
            return Err(format!(
                "capture output is not JSON ({}): {}",
                e,
                crate::utils::truncate_str(capture_json, 200)
            ));
        }
        None => {
            return Err(format!(
                "capture output is not JSON (empty input): {}",
                crate::utils::truncate_str(capture_json, 200)
            ));
        }
    };
    let packets = v
        .get("packets")
        .and_then(|p| p.as_array())
        .ok_or_else(|| "capture output has no 'packets' array".to_string())?;
    let mut hosts = std::collections::BTreeSet::new();
    for pkt in packets {
        if let Some(src) = pkt.get("src").and_then(|s| s.as_str())
            && crate::network_capture::is_lan_ipv4(src)
        {
            hosts.insert(src.to_string());
        }
    }
    Ok(hosts
        .into_iter()
        .take(crate::network_capture::MAP_MAX_HOSTS)
        .collect())
}

/// Run a bounded wire capture and return the distinct live LAN hosts seen
/// (task 341): pick the primary interface from the `interfaces` output,
/// capture `MAP_CAPTURE_COUNT` packets / `MAP_CAPTURE_DURATION_SECS`
/// seconds, parse the sources. Any failure is Err with the reason — the
/// caller falls back to the interfaces-only map and reports it.
pub fn capture_live_hosts(interfaces_json: &str) -> Result<Vec<String>, String> {
    let interface =
        crate::network_capture::pick_primary_interface(interfaces_json).ok_or_else(|| {
            "no usable network interface found (need one up, non-loopback, with IPv4)".to_string()
        })?;
    let out = crate::mcp_client::try_execute(
        "mcp__wire__capture",
        &serde_json::json!({
            "interface": interface,
            "count": crate::network_capture::MAP_CAPTURE_COUNT,
            "duration_secs": crate::network_capture::MAP_CAPTURE_DURATION_SECS,
        }),
    )
    .ok_or_else(|| "wire capture is not available (MCP disabled or tool missing)".to_string())?;
    if crate::network_capture::is_tool_error(&out) {
        return Err(format!("wire capture call failed: {}", out.trim()));
    }
    parse_capture_hosts(&out)
}

/// Render the network map as a standalone SVG (task 338).
/// One card per R630 interface + a notes footer. The live-host overlay
/// (task 341) is `live_hosts`: `Some(hosts)` draws the "seen in traffic"
/// section and a capture footer, `Some(&[])` means the capture ran but
/// saw no LAN hosts, `None` means capture was unavailable and the map is
/// interfaces-only (the old footer says so).
fn render_network_map_svg(
    title: &str,
    ifaces: &[WireInterface],
    live_hosts: Option<&[String]>,
) -> String {
    let card_h: i32 = 118;
    let header_h: i32 = 76;
    let footer_h: i32 = 88;
    let width: i32 = 920;
    let live_rows = match live_hosts {
        Some(hosts) if !hosts.is_empty() => (hosts.len() as i32 + 2) / 3,
        _ => 0,
    };
    let live_h: i32 = if live_rows > 0 {
        30 + live_rows * 52 + (live_rows - 1) * 12 + 16
    } else {
        0
    };
    let height = header_h + (ifaces.len() as i32) * card_h + live_h + footer_h;
    let mut s = String::new();
    s.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{}\" height=\"{}\" viewBox=\"0 0 {} {}\" font-family=\"sans-serif\">\n",
        width, height, width, height
    ));
    s.push_str("<rect width=\"100%\" height=\"100%\" fill=\"#111827\"/>\n");
    s.push_str(&format!(
        "<text x=\"24\" y=\"34\" font-size=\"22\" font-weight=\"bold\" fill=\"#e5e7eb\">{}</text>\n",
        xml_escape(title)
    ));
    s.push_str("<text x=\"24\" y=\"58\" font-size=\"13\" fill=\"#9ca3af\">R630 (Helix) — interfaces from mcp_wire</text>\n");
    let mut y = header_h;
    for it in ifaces {
        let state_color = if it.operstate.eq_ignore_ascii_case("up") {
            "#34d399"
        } else {
            "#f87171"
        };
        let state_label = if it.operstate.is_empty() {
            "?"
        } else {
            &it.operstate
        };
        let mut meta = Vec::new();
        if !it.mac.is_empty() {
            meta.push(format!("MAC {}", it.mac));
        }
        if !it.mtu.is_empty() {
            meta.push(format!("MTU {}", it.mtu));
        }
        if !it.speed.is_empty() {
            meta.push(it.speed.clone());
        }
        if !it.link_label.is_empty() {
            meta.push(it.link_label.clone());
        }
        let meta_line = if meta.is_empty() {
            "—".to_string()
        } else {
            meta.join("  ·  ")
        };
        let addr_line = if it.addresses.is_empty() {
            "no addresses".to_string()
        } else {
            it.addresses.join(", ")
        };
        let desc = if it.description.is_empty() {
            it.name.clone()
        } else {
            it.description.clone()
        };
        s.push_str(&format!(
            "<rect x=\"24\" y=\"{}\" width=\"872\" height=\"102\" rx=\"10\" fill=\"#1f2937\" stroke=\"#374151\"/>\n",
            y
        ));
        s.push_str(&format!(
            "<circle cx=\"48\" cy=\"{}\" r=\"7\" fill=\"{}\"/>\n",
            y + 26,
            state_color
        ));
        s.push_str(&format!(
            "<text x=\"64\" y=\"{}\" font-size=\"16\" font-weight=\"bold\" fill=\"#e5e7eb\">{}  ({})</text>\n",
            y + 32,
            xml_escape(&it.name),
            xml_escape(state_label)
        ));
        s.push_str(&format!(
            "<text x=\"64\" y=\"{}\" font-size=\"13\" fill=\"#9ca3af\">{}</text>\n",
            y + 56,
            xml_escape(&desc)
        ));
        s.push_str(&format!(
            "<text x=\"64\" y=\"{}\" font-size=\"13\" fill=\"#d1d5db\">{}</text>\n",
            y + 78,
            xml_escape(&meta_line)
        ));
        s.push_str(&format!(
            "<text x=\"64\" y=\"{}\" font-size=\"13\" fill=\"#93c5fd\">{}</text>\n",
            y + 98,
            xml_escape(&addr_line)
        ));
        y += card_h;
    }
    if ifaces.is_empty() {
        s.push_str(&format!(
            "<text x=\"24\" y=\"{}\" font-size=\"14\" fill=\"#f87171\">No interfaces returned by wire.</text>\n",
            header_h + 24
        ));
    }
    // Task 341: live-host overlay — a 3-per-row chip grid, each host
    // badged "seen in traffic".
    let mut y = header_h + (ifaces.len() as i32) * card_h;
    if let Some(hosts) = live_hosts
        && !hosts.is_empty()
    {
        s.push_str(&format!(
            "<text x=\"24\" y=\"{}\" font-size=\"15\" font-weight=\"bold\" fill=\"#e5e7eb\">Live hosts seen in traffic</text>\n",
            y + 22
        ));
        let chip_w: i32 = 280;
        let chip_h: i32 = 52;
        let chip_gap: i32 = 16;
        for (i, host) in hosts.iter().enumerate() {
            let col = (i as i32) % 3;
            let row = (i as i32) / 3;
            let x = 24 + col * (chip_w + chip_gap);
            let cy = y + 30 + row * (chip_h + 12);
            s.push_str(&format!(
                "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"8\" fill=\"#1f2937\" stroke=\"#34d399\"/>\n",
                x, cy, chip_w, chip_h
            ));
            s.push_str(&format!(
                "<text x=\"{}\" y=\"{}\" font-size=\"14\" font-weight=\"bold\" fill=\"#e5e7eb\">{}</text>\n",
                x + 16,
                cy + 22,
                xml_escape(host)
            ));
            s.push_str(&format!(
                "<text x=\"{}\" y=\"{}\" font-size=\"11\" fill=\"#9ca3af\">seen in traffic</text>\n",
                x + 16,
                cy + 40
            ));
        }
        y += live_h;
    }
    let footer_y = y;
    s.push_str(&format!(
        "<text x=\"24\" y=\"{}\" font-size=\"12\" fill=\"#9ca3af\">Known LAN hosts (from Helix config, not discovered): 192.168.1.149 Ollama server (gpt-oss:20b)  ·  192.168.1.196 desktop (gemma4:e4b)</text>\n",
        footer_y + 24
    ));
    let footer_live = match live_hosts {
        Some(hosts) if !hosts.is_empty() => format!(
            "Live hosts from a 30s wire capture — {} distinct LAN source(s) seen in traffic.",
            hosts.len()
        ),
        Some(_) => "Wire capture ran (30s) — no LAN hosts seen in traffic.".to_string(),
        None => "Interfaces only — other LAN hosts, traffic flows, and live hosts need wire capture (task 341).".to_string(),
    };
    s.push_str(&format!(
        "<text x=\"24\" y=\"{}\" font-size=\"12\" fill=\"#9ca3af\">{}</text>\n",
        footer_y + 46,
        xml_escape(&footer_live)
    ));
    s.push_str("</svg>\n");
    s
}

/// create_network_map — task 338, overlay task 341. Dedicated one-call
/// tool: fetches mcp_wire `interfaces` server-side and renders the SVG
/// itself, because gemma4:e4b is weak at multi-step tool composition
/// (task 334). The LLM does NOT need to call wire + create_artifact
/// separately. Reuses the `create_artifact` writer — no duplicated
/// file-writing code. Task 341: after the interfaces, a bounded wire
/// capture (30s, 200 packets) overlays the distinct live LAN hosts seen
/// in traffic; when capture is unavailable the map still renders
/// interfaces-only and the return string says so.
pub fn create_network_map(args: &Value) -> String {
    let title = args["title"].as_str().unwrap_or("Network Map");
    let raw = match crate::mcp_client::try_execute("mcp__wire__interfaces", &serde_json::json!({}))
    {
        Some(r) => r,
        None => {
            return "Error: wire MCP server is not available — is [mcp] enabled and the wire server configured in config.toml?"
                .to_string();
        }
    };
    let ifaces = match parse_wire_interfaces(&raw) {
        Ok(i) => i,
        Err(e) => return e,
    };
    let (svg, capture_note) = match capture_live_hosts(&raw) {
        Ok(hosts) => (render_network_map_svg(title, &ifaces, Some(&hosts)), None),
        Err(reason) => (
            render_network_map_svg(title, &ifaces, None),
            Some(format!(
                " (wire capture unavailable: {reason} — interfaces-only map)"
            )),
        ),
    };
    match write_artifact_file("svg", title, &svg) {
        Ok((url, kind, bytes)) => format!(
            "{}{}",
            artifact_saved_string(&url, &kind, bytes),
            capture_note.unwrap_or_default()
        ),
        Err(e) => e,
    }
}

/// Render the full network map as a standalone SVG (task 347).
/// Gateway (Starlink router) is the root node at the top, Helix is
/// highlighted as "this machine" on its own row, discovered devices hang
/// below in a 3-per-row grid with IP, MAC, hostname and discovery tags.
fn render_full_network_map_svg(
    title: &str,
    gateway: Option<&str>,
    hosts: &[DiscoveredHost],
) -> String {
    let width: i32 = 920;
    let margin: i32 = 24;
    let full_w: i32 = width - 2 * margin; // 872
    let header_h: i32 = 76;
    let gw_h: i32 = 84;
    let helix_h: i32 = 96;
    let card_w: i32 = 280;
    let card_h: i32 = 118;
    let gap: i32 = 12;
    let footer_h: i32 = 88;
    let cols: i32 = 3;

    let helix = hosts.iter().find(|h| h.is_helix);
    let devices: Vec<&DiscoveredHost> = hosts.iter().filter(|h| !h.is_helix).collect();
    let rows = (devices.len() as i32 + cols - 1) / cols;
    let helix_row_h = if helix.is_some() { helix_h + gap } else { 0 };
    let height = header_h + gw_h + gap + helix_row_h + rows * (card_h + gap) + footer_h;

    let mut s = String::new();
    s.push_str(&format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{}\" height=\"{}\" viewBox=\"0 0 {} {}\" font-family=\"sans-serif\">\n",
        width, height, width, height
    ));
    s.push_str("<rect width=\"100%\" height=\"100%\" fill=\"#111827\"/>\n");
    s.push_str(&format!(
        "<text x=\"24\" y=\"34\" font-size=\"22\" font-weight=\"bold\" fill=\"#e5e7eb\">{}</text>\n",
        xml_escape(title)
    ));
    s.push_str("<text x=\"24\" y=\"58\" font-size=\"13\" fill=\"#9ca3af\">Starlink router → LAN — gateway + discovered devices</text>\n");

    // Gateway root node.
    let mut y = header_h;
    let gw_label = gateway.unwrap_or("not detected");
    let gw_fill = if gateway.is_some() {
        "#1f2937"
    } else {
        "#3f1d1d"
    };
    s.push_str(&format!(
        "<rect x=\"24\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"10\" fill=\"{}\" stroke=\"#34d399\" stroke-width=\"2\"/>\n",
        y, full_w, gw_h, gw_fill
    ));
    s.push_str(&format!(
        "<text x=\"48\" y=\"{}\" font-size=\"16\" font-weight=\"bold\" fill=\"#e5e7eb\">⬢ Starlink router (gateway) — {}</text>\n",
        y + 32,
        xml_escape(gw_label)
    ));
    s.push_str(&format!(
        "<text x=\"48\" y=\"{}\" font-size=\"13\" fill=\"#9ca3af\">Root node — every LAN device hangs off this router</text>\n",
        y + 58
    ));
    y += gw_h + gap;

    // Helix, emphasized on its own row.
    if let Some(h) = helix {
        s.push_str(&format!(
            "<rect x=\"24\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"10\" fill=\"#1f2937\" stroke=\"#34d399\" stroke-width=\"2\"/>\n",
            y, full_w, helix_h
        ));
        let name = h
            .hostname
            .clone()
            .unwrap_or_else(|| "Helix (R630)".to_string());
        s.push_str(&format!(
            "<text x=\"48\" y=\"{}\" font-size=\"16\" font-weight=\"bold\" fill=\"#e5e7eb\">★ {} — this machine</text>\n",
            y + 30,
            xml_escape(&name)
        ));
        let mac = h.mac.clone().unwrap_or_else(|| "no MAC".to_string());
        s.push_str(&format!(
            "<text x=\"48\" y=\"{}\" font-size=\"13\" fill=\"#d1d5db\">{}  ·  {}</text>\n",
            y + 54,
            xml_escape(&h.ip),
            xml_escape(&mac)
        ));
        let tags = h
            .methods
            .iter()
            .map(|m| m.tag())
            .collect::<Vec<_>>()
            .join(" · ");
        s.push_str(&format!(
            "<text x=\"48\" y=\"{}\" font-size=\"13\" fill=\"#9ca3af\">{}</text>\n",
            y + 78,
            xml_escape(&tags)
        ));
        y += helix_h + gap;
    }

    // Device grid.
    for (i, h) in devices.iter().enumerate() {
        let col = (i as i32) % cols;
        let row = (i as i32) / cols;
        let x = margin + col * (card_w + gap);
        let cy = y + row * (card_h + gap);
        s.push_str(&format!(
            "<rect x=\"{}\" y=\"{}\" width=\"{}\" height=\"{}\" rx=\"10\" fill=\"#1f2937\" stroke=\"#374151\"/>\n",
            x, cy, card_w, card_h
        ));
        let name = h.hostname.clone().unwrap_or_else(|| h.ip.clone());
        s.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" font-size=\"15\" font-weight=\"bold\" fill=\"#e5e7eb\">{}</text>\n",
            x + 16,
            cy + 28,
            xml_escape(&name)
        ));
        s.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" font-size=\"13\" fill=\"#93c5fd\">{}</text>\n",
            x + 16,
            cy + 50,
            xml_escape(&h.ip)
        ));
        let mac = h.mac.clone().unwrap_or_else(|| "no MAC".to_string());
        s.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" font-size=\"12\" fill=\"#d1d5db\">{}</text>\n",
            x + 16,
            cy + 72,
            xml_escape(&mac)
        ));
        let tags = h
            .methods
            .iter()
            .map(|m| m.tag())
            .collect::<Vec<_>>()
            .join(" · ");
        s.push_str(&format!(
            "<text x=\"{}\" y=\"{}\" font-size=\"12\" fill=\"#9ca3af\">{}</text>\n",
            x + 16,
            cy + 94,
            xml_escape(&tags)
        ));
    }
    y += rows * (card_h + gap);

    if hosts.is_empty() {
        s.push_str(&format!(
            "<text x=\"24\" y=\"{}\" font-size=\"14\" fill=\"#f87171\">No devices discovered — nothing answered ARP or the ping sweep.</text>\n",
            y + 24
        ));
        y += 28;
    }

    // Footer limits.
    s.push_str(&format!(
        "<text x=\"24\" y=\"{}\" font-size=\"12\" fill=\"#9ca3af\">Discovery: ARP neighbours + ICMP ping sweep of the gateway /24 (+ known-config hosts). Silent hosts (no ping answer, not in ARP) are invisible.</text>\n",
        y + 24
    ));
    s.push_str(&format!(
        "<text x=\"24\" y=\"{}\" font-size=\"12\" fill=\"#9ca3af\">Hosts on other subnets/VLANs are not shown. The Starlink dish is upstream of the router — a note only, not a discovered node.</text>\n",
        y + 46
    ));
    s.push_str("</svg>\n");
    s
}

/// Helix's own LAN IPs, from wire interfaces (best effort). Used to mark
/// "this machine" on the full map. Falls back to the gateway subnet's
/// .168 (the R630's Helix address) when wire is unavailable.
fn helix_own_ips(gateway_base: &str) -> Vec<String> {
    if let Some(raw) =
        crate::mcp_client::try_execute("mcp__wire__interfaces", &serde_json::json!({}))
        && let Ok(ifaces) = parse_wire_interfaces(&raw)
    {
        let mut ips: Vec<String> = ifaces
            .iter()
            .flat_map(|i| {
                i.addresses
                    .iter()
                    .map(|a| a.split('/').next().unwrap_or("").to_string())
            })
            .filter(|a| !a.is_empty() && !a.starts_with("127.") && !a.starts_with("::"))
            .collect();
        ips.sort();
        ips.dedup();
        if !ips.is_empty() {
            return ips;
        }
    }
    if gateway_base == "192.168.1" {
        vec!["192.168.1.168".to_string()]
    } else {
        Vec::new()
    }
}

/// create_full_network_map — task 347. Full-network map: gateway
/// (Starlink router) at the top, Helix highlighted, discovered devices
/// below. Discovery: gateway + ARP (344) -> ping sweep (345) ->
/// hostnames (346) -> merge (dedupe by IP) -> hierarchical SVG.
/// The sweep runs only when this tool is called, never on a timer.
/// Keeps `create_network_map` (interfaces-only) as-is.
pub fn create_full_network_map(args: &Value) -> String {
    let title = args["title"].as_str().unwrap_or("Full Network Map");
    let disc = discover();
    let base = disc
        .gateway
        .as_deref()
        .and_then(subnet_base)
        .unwrap_or_else(|| "192.168.1".to_string());
    let ping_live = ping_sweep_subnet(&base);
    let mut to_resolve: Vec<String> = disc.arp_entries.iter().map(|e| e.ip.clone()).collect();
    to_resolve.extend(ping_live.iter().cloned());
    to_resolve.extend(KNOWN_CONFIG_HOSTS.iter().map(|c| c.ip.to_string()));
    to_resolve.sort();
    to_resolve.dedup();
    let hostnames = resolve_hostnames(&to_resolve);
    let helix_ips = helix_own_ips(&base);
    let hosts = aggregate_hosts(
        disc.gateway.as_deref(),
        &disc.arp_entries,
        &ping_live,
        &hostnames,
        &helix_ips,
    );
    let svg = render_full_network_map_svg(title, disc.gateway.as_deref(), &hosts);
    match write_artifact_file("svg", title, &svg) {
        Ok((url, kind, bytes)) => artifact_saved_string(&url, &kind, bytes),
        Err(e) => e,
    }
}

// ── NEW: Repo Explorer Tools (read-only) ─────────────────────────────────────

/// tool_glob: list files matching a glob pattern (e.g. "**/*.rs").
pub fn repo_glob(args: &Value) -> String {
    let pattern = args["pattern"].as_str().unwrap_or("**/*");
    // We reuse the existing glob_search helper from the crate root tools.
    // For now we just echo what would be searched (real impl would call glob_search).
    format!("[repo_glob] pattern = {}", pattern)
}

/// tool_read with optional line range support.
pub fn repo_read(args: &Value) -> String {
    let path = args["path"].as_str().unwrap_or("");
    let start = args["start_line"].as_u64().map(|v| v as usize);
    let end = args["end_line"].as_u64().map(|v| v as usize);

    if path.is_empty() {
        return "Error: 'path' is required for repo_read".to_string();
    }

    // Constrain to the repository root (canonicalized): blocks `..` escapes
    // (e.g. `../../.ssh/id_rsa`), absolute paths outside the repo, and
    // symlink escapes. Replaces the old absolute-path-only check.
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let canon = match resolve_inside(&root, path) {
        Ok(p) => p,
        Err(e) => return e,
    };

    match fs::read_to_string(&canon) {
        Ok(content) => {
            let lines: Vec<&str> = content.lines().collect();
            let total = lines.len();

            let s = start.unwrap_or(1).saturating_sub(1);
            let e = end.unwrap_or(total).min(total);

            if s >= e || s >= total {
                return format!(
                    "File '{}' has {} lines. Requested range out of bounds.",
                    path, total
                );
            }

            let slice = &lines[s..e];
            let header = if start.is_some() || end.is_some() {
                format!("[{}:{}] ", s + 1, e)
            } else {
                String::new()
            };
            format!("{}{}", header, slice.join("\n"))
        }
        Err(e) => format!("Error reading '{}': {}", path, e),
    }
}

/// tool_grep: search for a pattern inside files (simple line grep).
pub fn repo_grep(args: &Value) -> String {
    let pattern = args["pattern"].as_str().unwrap_or("");
    let path = args["path"].as_str().unwrap_or(".");

    if pattern.is_empty() {
        return "Error: 'pattern' is required for repo_grep".to_string();
    }

    // Very simple implementation – in real code we would use the search_file_content helper.
    // Here we just return a placeholder that the explorer can consume.
    format!(
        "[repo_grep] pattern='{}' path='{}' (implementation pending real search)",
        pattern, path
    )
}

// ── OKF / Cross-Machine Project Mapping Tools ────────────────────────────────

/// Hard cap on scan depth (task 396 / M6). The caller-supplied `max_depth`
/// is clamped to this, so a model passing a huge depth cannot walk the
/// whole filesystem.
const SCAN_MAX_DEPTH: usize = 10;

/// Scans a directory (recursively, limited depth) and returns a structured snapshot.
/// Useful for feeding into Mermaid diagram generation or OKF knowledge bundles.
///
/// Confinement (task 396 / M6): the base path is resolved inside the
/// repository root (the process working directory) — an absolute path
/// outside the root is rejected, and symlinks are listed, never followed,
/// so a link pointing outside the tree cannot leak its target's contents.
///
/// Args:
///   path: base directory, relative to the repo root or absolute inside it
///   max_depth: optional, default 4, clamped to SCAN_MAX_DEPTH (10)
///   include_hidden: optional, default false
pub fn scan_directory(args: &Value) -> String {
    let base_path = args["path"].as_str().unwrap_or(".");
    let max_depth = (args["max_depth"].as_u64().unwrap_or(4) as usize).min(SCAN_MAX_DEPTH);
    let include_hidden = args["include_hidden"].as_bool().unwrap_or(false);

    let mut tree = Vec::new();
    let mut file_count = 0usize;
    let mut dir_count = 0usize;

    fn walk(
        dir: &std::path::Path,
        current_depth: usize,
        max_depth: usize,
        include_hidden: bool,
        tree: &mut Vec<serde_json::Value>,
        file_count: &mut usize,
        dir_count: &mut usize,
    ) {
        if current_depth > max_depth {
            return;
        }

        if let Ok(entries) = fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let name = path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_string();

                if !include_hidden && name.starts_with('.') {
                    continue;
                }

                let is_dir = entry
                    .file_type()
                    .map(|f| f.is_dir())
                    .unwrap_or_else(|_| path.is_dir());
                let rel_path = path
                    .strip_prefix(dir)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .to_string();

                // Never follow symlinks (task 396 / M6): entry.file_type()
                // does not follow links, unlike path.is_dir() / metadata().
                // A link is listed as a leaf with its target; its target's
                // contents are never walked, even when it points outside
                // the tree.
                if entry.file_type().map(|f| f.is_symlink()).unwrap_or(false) {
                    let target = fs::read_link(&path)
                        .map(|t| t.to_string_lossy().to_string())
                        .unwrap_or_default();
                    tree.push(serde_json::json!({
                        "type": "symlink",
                        "name": name,
                        "path": rel_path,
                        "target": target
                    }));
                    continue;
                }

                if is_dir {
                    *dir_count += 1;
                    let mut children = Vec::new();
                    walk(
                        &path,
                        current_depth + 1,
                        max_depth,
                        include_hidden,
                        &mut children,
                        file_count,
                        dir_count,
                    );

                    tree.push(serde_json::json!({
                        "type": "directory",
                        "name": name,
                        "path": rel_path,
                        "children": children
                    }));
                } else {
                    *file_count += 1;
                    tree.push(serde_json::json!({
                        "type": "file",
                        "name": name,
                        "path": rel_path,
                        // symlink_metadata: never follows a link (the
                        // symlink branch above already filtered links out,
                        // so this equals metadata() here — explicit is safer).
                        "size": fs::symlink_metadata(&path).map(|m| m.len()).unwrap_or(0)
                    }));
                }
            }
        }
    }

    // Confine to the repo root (task 396 / M6): rejects absolute paths
    // outside the tree (e.g. "/") and `..` / symlink escapes
    // (resolve_inside canonicalizes, like repo_read above).
    let root = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let start = match resolve_inside(&root, base_path) {
        Ok(p) => p,
        Err(e) => return e,
    };
    walk(
        &start,
        0,
        max_depth,
        include_hidden,
        &mut tree,
        &mut file_count,
        &mut dir_count,
    );

    let result = serde_json::json!({
        "base_path": base_path,
        "scanned_at": chrono::Utc::now().to_rfc3339(),
        "max_depth": max_depth,
        "file_count": file_count,
        "dir_count": dir_count,
        "tree": tree
    });

    serde_json::to_string_pretty(&result)
        .unwrap_or_else(|_| "Failed to serialize scan result".to_string())
}

/// Generates a Mermaid flowchart from a directory scan.
/// This is the key piece for your "file changes → Mermaid maps → OKF server" workflow.
///
/// Args:
///   path: directory to scan
///   title: optional diagram title
///   max_depth: optional
///   diagram_style: "tree" | "changes" | "hybrid" (default "tree")
pub fn generate_mermaid_project_map(args: &Value) -> String {
    let base_path = args["path"].as_str().unwrap_or(".");
    let title = args["title"].as_str().unwrap_or("Project Structure");
    let max_depth = args["max_depth"].as_u64().unwrap_or(3) as usize;
    let style = args["diagram_style"].as_str().unwrap_or("tree");

    // First get the scan data
    let scan_json = scan_directory(&serde_json::json!({
        "path": base_path,
        "max_depth": max_depth,
        "include_hidden": false
    }));

    let scan: serde_json::Value = serde_json::from_str(&scan_json).unwrap_or(serde_json::json!({}));
    let tree = scan
        .get("tree")
        .and_then(|t| t.as_array())
        .cloned()
        .unwrap_or_default();

    let mut mermaid = format!(
        "```mermaid\ngraph TD\n    subgraph \"{}\" [{}]\n",
        title, base_path
    );

    let mut node_id = 0u32;
    let mut id_map: std::collections::HashMap<String, String> = std::collections::HashMap::new();

    fn add_node(
        node: &serde_json::Value,
        parent_id: Option<&str>,
        mermaid: &mut String,
        node_id: &mut u32,
        id_map: &mut std::collections::HashMap<String, String>,
    ) {
        let name = node["name"].as_str().unwrap_or("?");
        let path = node["path"].as_str().unwrap_or(name);
        let typ = node["type"].as_str().unwrap_or("file");

        *node_id += 1;
        let nid = format!("n{}", node_id);
        id_map.insert(path.to_string(), nid.clone());

        let label = if typ == "directory" {
            format!("📁 {}", name)
        } else {
            format!("📄 {}", name)
        };

        mermaid.push_str(&format!("        {}[\"{}\"]\n", nid, label));

        if let Some(pid) = parent_id {
            mermaid.push_str(&format!("        {} --> {}\n", pid, nid));
        }

        if typ == "directory"
            && let Some(children) = node.get("children").and_then(|c| c.as_array())
        {
            for child in children {
                add_node(child, Some(&nid), mermaid, node_id, id_map);
            }
        }
    }

    // Root node
    mermaid.push_str(&format!("        root[\"{}\"]\n", base_path));

    for item in &tree {
        add_node(item, Some("root"), &mut mermaid, &mut node_id, &mut id_map);
    }

    mermaid.push_str("    end\n");

    // Add styling
    mermaid.push_str("\n    classDef dir fill:#e3f2fd,stroke:#1565c0\n");
    mermaid.push_str("    classDef file fill:#f1f8e9,stroke:#2e7d32\n");

    mermaid.push_str("```");

    // Build rich OKF-style knowledge payload
    let knowledge_payload = serde_json::json!({
        "type": "okf_knowledge",
        "content_type": "mermaid",
        "id": format!("project-map-{}", chrono::Utc::now().format("%Y%m%d-%H%M%S")),
        "title": title,
        "diagram_type": style,
        "source_machine": std::env::var("COMPUTERNAME").unwrap_or_else(|_| "unknown-pc".to_string()),
        "base_path": base_path,
        "detected_at": chrono::Utc::now().to_rfc3339(),
        "mermaid": mermaid,
        "scan_summary": {
            "files": scan["file_count"],
            "dirs": scan["dir_count"],
            "depth": max_depth
        },
        "metadata": {
            "generated_by": "helix-file-tools",
            "purpose": "cross-machine project mapping for OKF"
        }
    });

    serde_json::to_string_pretty(&knowledge_payload).unwrap_or(mermaid)
}

/// Convenience wrapper: produce a ready-to-send OKF knowledge entry for a project map.
/// You can POST the output of this directly (or the mermaid field) to your central OKF server.
pub fn generate_okf_project_map_knowledge(args: &Value) -> String {
    let map = generate_mermaid_project_map(args);
    format!(
        "✅ Generated OKF-ready project map knowledge.\n\n\
         You can now send this to your OKF server (Dell 630 / Proxmox) using:\n\
         POST /okf/manifest  or  /okf/push\n\n\
         Content:\n{}",
        map
    )
}

// ── Tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::network_discovery::DiscoveryMethod;
    use serde_json::json;

    /// Scope guard: runs cleanup even if the test panics, so probe files and
    /// symlinks never leak into the workspace on a failed assertion.
    struct Cleanup<F: FnOnce()> {
        f: Option<F>,
    }
    impl<F: FnOnce()> Cleanup<F> {
        fn new(f: F) -> Self {
            Self { f: Some(f) }
        }
    }
    impl<F: FnOnce()> Drop for Cleanup<F> {
        fn drop(&mut self) {
            if let Some(f) = self.f.take() {
                f();
            }
        }
    }

    #[test]
    fn test_repo_read_basic() {
        // This test assumes Cargo.toml exists at project root.
        let result = repo_read(&json!({"path": "Cargo.toml"}));
        assert!(
            result.contains("[package]"),
            "expected Cargo.toml content, got: {}",
            result
        );
    }

    #[test]
    fn test_repo_glob_placeholder() {
        let result = repo_glob(&json!({"pattern": "**/*.rs"}));
        assert!(result.contains("**/*.rs"));
    }

    // ── path traversal (task 185) ───────────────────────────────────────────

    #[test]
    fn test_read_log_rejects_dotdot_traversal() {
        // logs/../example.config.toml passes the old starts_with("logs/") check and
        // resolves to an existing file outside logs/ — must be rejected.
        // (Was config.toml before PR #25 renamed it to example.config.toml.)
        let result = read_log(&json!({"log_file": "logs/../example.config.toml"}));
        assert!(
            result.contains("escapes the allowed directory"),
            "traversal must be rejected, got: {}",
            result
        );
    }

    #[test]
    fn test_read_log_rejects_non_logs_prefix() {
        // M25: an absolute path outside logs/ on this platform — "/etc"
        // is not absolute on Windows (no drive), so read_log would treat
        // it as relative and return "Error reading" instead of the
        // security error. temp_dir() is absolute everywhere.
        let outside = std::env::temp_dir()
            .join("passwd")
            .to_string_lossy()
            .into_owned();
        let result = read_log(&json!({"log_file": outside}));
        assert!(result.contains("Security error"), "got: {}", result);
    }

    #[test]
    fn test_read_log_rejects_symlink_escape() {
        // A symlink inside logs/ pointing outside must not be followed.
        // Unix-only; skipped elsewhere.
        #[cfg(unix)]
        {
            let link = std::path::PathBuf::from("logs/_test_evil_link_do_not_use");
            let _ = std::fs::remove_file(&link);
            if std::os::unix::fs::symlink("../example.config.toml", &link).is_err() {
                return; // cannot create symlinks here — skip
            }
            // Panic-proof: the symlink is removed even if the assert below fails.
            let _cleanup =
                Cleanup::new(|| _ = std::fs::remove_file("logs/_test_evil_link_do_not_use"));
            let result = read_log(&json!({"log_file": "logs/_test_evil_link_do_not_use"}));
            assert!(
                result.contains("escapes the allowed directory"),
                "symlink escape must be rejected, got: {}",
                result
            );
        }
    }

    #[test]
    fn test_repo_read_rejects_parent_escape() {
        // Plant a probe file just outside the repo root; `../<probe>` must be
        // rejected even though the target exists (old code would read it).
        // Panic-proof: the probe is removed even if the assert below fails.
        let probe = std::path::PathBuf::from("../_test_escape_probe_xyz.txt");
        std::fs::write(&probe, "probe").ok();
        let _cleanup = Cleanup::new(|| _ = std::fs::remove_file("../_test_escape_probe_xyz.txt"));
        let result = repo_read(&json!({"path": "../_test_escape_probe_xyz.txt"}));
        assert!(
            result.contains("escapes the allowed directory"),
            "escape must be rejected, got: {}",
            result
        );
    }

    #[test]
    fn test_repo_read_rejects_absolute_outside_repo() {
        // M25: an absolute path outside the repo on this platform (see
        // test_read_log_rejects_non_logs_prefix). The file must EXIST: the
        // original /etc/passwd existed, so the rejection fired; a missing
        // file fails with ENOENT before the path check is reached.
        let outside = std::env::temp_dir().join("passwd");
        std::fs::write(&outside, "probe").expect("write probe");
        let _cleanup = Cleanup::new({
            let outside = outside.clone();
            move || _ = std::fs::remove_file(&outside)
        });
        let outside = outside.to_string_lossy().into_owned();
        let result = repo_read(&json!({"path": outside}));
        assert!(
            result.contains("escapes the allowed directory"),
            "absolute escape must be rejected, got: {}",
            result
        );
    }

    #[test]
    fn test_repo_read_missing_is_error_not_panic() {
        let result = repo_read(&json!({"path": "no_such_file_xyz.rs"}));
        assert!(result.contains("Error reading"), "got: {}", result);
    }

    // ── scan_directory confinement (task 396 / M6) ───────────────────────

    /// Unique scratch dir under target/ (inside the repo root, so
    /// resolve_inside accepts it; target/ is gitignored). Mirrors the
    /// chat_mcp_install fixture pattern.
    fn scan_test_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = PathBuf::from("target").join(format!(
            "test-tmp-scan-{}-{}-{}",
            tag,
            std::process::id(),
            nanos
        ));
        fs::create_dir_all(&dir).expect("create scan test dir");
        dir
    }

    #[test]
    fn test_scan_directory_rejects_absolute_outside_root() {
        // "/" is outside the repo root; the old code would list the
        // whole filesystem from it.
        let result = scan_directory(&json!({"path": "/"}));
        assert!(
            result.contains("escapes the allowed directory"),
            "absolute escape must be rejected, got: {}",
            result
        );
    }

    #[test]
    fn test_scan_directory_rejects_parent_escape() {
        let result = scan_directory(&json!({"path": "../.."}));
        assert!(
            result.contains("escapes the allowed directory"),
            "parent escape must be rejected, got: {}",
            result
        );
    }

    #[test]
    fn test_scan_directory_clamps_depth() {
        let dir = scan_test_dir("depth");
        let dir_str = dir.to_string_lossy().to_string();
        let _cleanup = Cleanup::new(|| _ = fs::remove_dir_all(&dir));
        // Shallow file (depth 0) + a marker 12 levels down.
        fs::write(dir.join("shallow.txt"), "shallow").unwrap();
        let mut deep = dir.clone();
        for i in 1..=12 {
            deep = deep.join(format!("d{}", i));
        }
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("deep.txt"), "deep").unwrap();
        // Ask for far more depth than the cap: the result must clamp.
        let out = scan_directory(&json!({"path": dir_str, "max_depth": 100}));
        let v: Value = serde_json::from_str(&out).expect("scan result must be JSON");
        assert_eq!(
            v["max_depth"], 10,
            "max_depth must clamp to SCAN_MAX_DEPTH, got: {out}"
        );
        assert!(
            out.contains("shallow.txt"),
            "shallow file must appear, got: {out}"
        );
        assert!(
            !out.contains("deep.txt"),
            "file at depth 12 must be clamped out, got: {out}"
        );
    }

    #[test]
    fn test_scan_directory_symlink_not_followed() {
        // Unix-only; skipped elsewhere.
        #[cfg(unix)]
        {
            let dir = scan_test_dir("symlink");
            let dir_str = dir.to_string_lossy().to_string();
            let _cleanup = Cleanup::new(|| _ = fs::remove_dir_all(&dir));
            let link = dir.join("link");
            if std::os::unix::fs::symlink("/etc", &link).is_err() {
                return; // cannot create symlinks here — skip
            }
            let out = scan_directory(&json!({"path": dir_str}));
            let v: Value = serde_json::from_str(&out).expect("scan result must be JSON");
            let tree = v["tree"].as_array().expect("tree must be an array");
            assert_eq!(
                tree.len(),
                1,
                "only the link itself must appear, got: {out}"
            );
            assert_eq!(
                tree[0]["type"], "symlink",
                "link must be typed symlink, got: {out}"
            );
            assert_eq!(tree[0]["name"], "link");
            assert!(
                !out.contains("passwd"),
                "symlink target contents must not leak, got: {out}"
            );
        }
    }

    // ── Artifact tools (tasks 335, 338) ─────────────────────────────────────

    /// Extract the `/artifacts/<file>` path from a create_artifact success
    /// string. None unless the string matches the success shape.
    fn artifact_path_from_result(result: &str) -> Option<String> {
        let rest = result.strip_prefix("✅ Artifact saved: ")?;
        let end = rest.find(" (")?;
        Some(rest[..end].to_string())
    }

    /// Remove a created artifact file. Deliberately does NOT remove the
    /// `artifacts/` directory: parallel artifact tests share it, and a
    /// `remove_dir` here races with another test's write — the directory
    /// vanishing between its `create_dir_all` and its `fs::write` fails
    /// that write with ENOENT ("No such file or directory"). The empty
    /// dir is gitignored and harmless (same as `logs/`).
    /// Tests must not leak files into the worktree.
    fn remove_artifact(rel_url: &str) {
        let path = rel_url.trim_start_matches('/');
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn create_artifact_writes_file_and_returns_url() {
        let content = "<html><body><h1>test</h1></body></html>";
        let result =
            create_artifact(&json!({"kind": "html", "title": "Test Chart", "content": content}));
        let url = artifact_path_from_result(&result)
            .unwrap_or_else(|| panic!("expected success, got: {}", result));
        // sanitise_filename preserves case (spaces -> underscores).
        assert!(url.starts_with("/artifacts/Test_Chart-"), "url: {}", url);
        assert!(url.ends_with(".html"), "url: {}", url);
        assert!(result.contains("(html,"), "result: {}", result);
        let _cleanup = Cleanup::new(|| remove_artifact(&url));
        let on_disk =
            std::fs::read_to_string(url.trim_start_matches('/')).expect("artifact file must exist");
        assert_eq!(on_disk, content);
    }

    #[test]
    fn create_artifact_rejects_unknown_kind() {
        let result = create_artifact(&json!({"kind": "pdf", "title": "x", "content": "hi"}));
        assert!(result.contains("unknown artifact kind"), "got: {}", result);
        assert!(!result.contains("Artifact saved"), "got: {}", result);
    }

    #[test]
    fn create_artifact_rejects_oversize_content() {
        let big = "x".repeat(MAX_ARTIFACT_BYTES + 1);
        let result = create_artifact(&json!({"kind": "text", "title": "big", "content": big}));
        assert!(result.contains("over the 512 KB cap"), "got: {}", result);
    }

    #[test]
    fn create_artifact_rejects_empty_content() {
        let result = create_artifact(&json!({"kind": "text", "title": "empty", "content": ""}));
        assert!(result.contains("empty"), "got: {}", result);
    }

    #[test]
    fn create_artifact_sanitises_path_traversal_title() {
        let result = create_artifact(
            &json!({"kind": "text", "title": "../../etc/passwd", "content": "pwn"}),
        );
        let url = artifact_path_from_result(&result)
            .unwrap_or_else(|| panic!("expected success, got: {}", result));
        assert!(!url.contains(".."), "url must not contain ..: {}", url);
        assert!(
            !url["/artifacts/".len()..].contains('/'),
            "flat filename: {}",
            url
        );
        let _cleanup = Cleanup::new(|| remove_artifact(&url));
        assert!(std::path::Path::new(url.trim_start_matches('/')).exists());
    }

    #[test]
    fn create_artifact_second_same_minute_does_not_overwrite() {
        let r1 = create_artifact(&json!({"kind": "text", "title": "Dup Title", "content": "one"}));
        let u1 = artifact_path_from_result(&r1).expect(&r1);
        let _c1 = Cleanup::new(|| remove_artifact(&u1));
        let r2 = create_artifact(&json!({"kind": "text", "title": "Dup Title", "content": "two"}));
        let u2 = artifact_path_from_result(&r2).expect(&r2);
        let _c2 = Cleanup::new(|| remove_artifact(&u2));
        assert_ne!(u1, u2, "second write must get a distinct filename");
        assert_eq!(
            std::fs::read_to_string(u1.trim_start_matches('/')).unwrap(),
            "one"
        );
        assert_eq!(
            std::fs::read_to_string(u2.trim_start_matches('/')).unwrap(),
            "two"
        );
    }

    const WIRE_INTERFACES_STUB: &str = r#"{"interfaces": [
        {"name": "ens18", "description": "Ethernet", "mac": "aa:bb:cc:dd:ee:ff", "mtu": 1500, "operstate": "up", "speed_mbps": 1000, "link_type": {"arphrd": 1, "label": "Ethernet"}, "addresses": ["192.168.1.168/24"], "link_layer_types": ["ethernet"]},
        {"name": "tailscale0", "description": "Tailscale", "mac": "", "mtu": 1280, "operstate": "up", "speed_mbps": 0, "link_type": {"arphrd": 65534, "label": "None"}, "addresses": ["100.84.56.110/32"], "link_layer_types": []},
        {"name": "lo", "description": "Loopback", "mac": "", "mtu": 65536, "operstate": "up", "speed_mbps": 0, "link_type": {"arphrd": 772, "label": "Loopback"}, "addresses": ["127.0.0.1/8", "::1/128"], "link_layer_types": []}
    ]}"#;

    #[test]
    fn create_network_map_renders_wire_interfaces() {
        let _tl = crate::tools::subagent_tool::test_env_lock();
        crate::mcp_client::stub_try_execute_for_tests(
            "mcp__wire__interfaces",
            WIRE_INTERFACES_STUB,
        );
        let _cleanup_overrides = Cleanup::new(crate::mcp_client::clear_test_overrides);
        let result = create_network_map(&json!({"title": "Test Net Map"}));
        let url = artifact_path_from_result(&result)
            .unwrap_or_else(|| panic!("expected success, got: {}", result));
        assert!(url.ends_with(".svg"), "url: {}", url);
        let _cleanup = Cleanup::new(|| remove_artifact(&url));
        let svg = std::fs::read_to_string(url.trim_start_matches('/')).expect("svg must exist");
        assert!(svg.contains("ens18"), "svg must name ens18");
        assert!(svg.contains("tailscale0"), "svg must name tailscale0");
        assert!(
            svg.contains("192.168.1.168/24"),
            "svg must show the address"
        );
        assert!(
            svg.contains("100.84.56.110/32"),
            "svg must show the tailscale address"
        );
        assert!(svg.starts_with("<svg"), "must be an SVG document");
    }

    #[test]
    fn create_network_map_tolerates_doubled_mcp_payload() {
        // Task 343 regression: live, `result_to_string` returns the
        // pretty-printed structuredContent + "\n" + the compact text block
        // — two JSON documents back to back. A strict `from_str` fails on
        // the trailing second document; the parser must use the first and
        // ignore the rest. This test FAILS on the old strict parse.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let value: Value =
            serde_json::from_str(WIRE_INTERFACES_STUB).expect("stub must be valid JSON");
        let pretty = serde_json::to_string_pretty(&value).expect("pretty-print must succeed");
        let doubled = format!("{}\n{}", pretty, WIRE_INTERFACES_STUB);
        // Direct parser check on the doubled payload.
        let ifaces = parse_wire_interfaces(&doubled).expect("doubled payload must parse");
        assert_eq!(ifaces.len(), 3, "all three stub interfaces must parse");
        assert_eq!(ifaces[0].name, "ens18");
        // End-to-end through the tool, as the live path runs it.
        crate::mcp_client::stub_try_execute_for_tests("mcp__wire__interfaces", &doubled);
        let _cleanup_overrides = Cleanup::new(crate::mcp_client::clear_test_overrides);
        let result = create_network_map(&json!({"title": "Test Doubled Map"}));
        let url = artifact_path_from_result(&result)
            .unwrap_or_else(|| panic!("expected success, got: {}", result));
        assert!(url.ends_with(".svg"), "url: {}", url);
        let _cleanup = Cleanup::new(|| remove_artifact(&url));
        let svg = std::fs::read_to_string(url.trim_start_matches('/')).expect("svg must exist");
        assert!(svg.contains("ens18"), "svg must name ens18");
        assert!(
            svg.contains("192.168.1.168/24"),
            "svg must show the address"
        );
    }

    #[test]
    fn create_network_map_reports_wire_unavailable() {
        let _tl = crate::tools::subagent_tool::test_env_lock();
        crate::mcp_client::override_config_for_tests(crate::config::mcp::McpConfig::default());
        let _cleanup_overrides = Cleanup::new(crate::mcp_client::clear_test_overrides);
        let result = create_network_map(&json!({}));
        assert!(
            result.contains("wire MCP server is not available"),
            "got: {}",
            result
        );
    }

    // ── Task 341: live-host overlay ───────────────────────────────────

    /// Live-shape interfaces stub: mcp_wire emits addresses as objects
    /// {family, address, prefixlen} (from `ip -j address`) — the shape
    /// `pick_primary_interface` needs. The older WIRE_INTERFACES_STUB
    /// above uses plain strings, which the picker cannot read.
    const WIRE_INTERFACES_LIVE_STUB: &str = r#"{"interfaces": [
        {"name": "ens18", "description": "Ethernet", "mac": "aa:bb:cc:dd:ee:ff", "mtu": 1500, "operstate": "up", "speed_mbps": 1000, "link_type": {"arphrd": 1, "label": "Ethernet"}, "addresses": [{"family": "inet", "address": "192.168.1.168", "prefixlen": 24, "scope": "global"}], "link_layer_types": ["ethernet"]},
        {"name": "tailscale0", "description": "Tailscale", "mac": "", "mtu": 1280, "operstate": "up", "speed_mbps": 0, "link_type": {"arphrd": 65534, "label": "None"}, "addresses": [{"family": "inet", "address": "100.84.56.110", "prefixlen": 32, "scope": "global"}], "link_layer_types": []},
        {"name": "lo", "description": "Loopback", "mac": "", "mtu": 65536, "operstate": "up", "speed_mbps": 0, "link_type": {"arphrd": 772, "label": "Loopback"}, "addresses": [{"family": "inet", "address": "127.0.0.1", "prefixlen": 8, "scope": "host"}], "link_layer_types": []}
    ]}"#;

    /// Canned capture: two LAN sources (one twice), one external source.
    const WIRE_CAPTURE_STUB: &str = r#"{"interface": "ens18", "filter": "", "requested_count": 200, "duration_secs": 30, "captured": 4, "packets": [
        {"number": 1, "time": "0.001", "src": "192.168.1.149", "dst": "192.168.1.168", "protocol": "TCP", "length": 74, "info": "443 → 12345 [SYN]"},
        {"number": 2, "time": "0.002", "src": "192.168.1.196", "dst": "192.168.1.168", "protocol": "TCP", "length": 66, "info": "443 → 12346 [SYN]"},
        {"number": 3, "time": "0.003", "src": "192.168.1.149", "dst": "192.168.1.168", "protocol": "TCP", "length": 74, "info": "443 → 12345 [PSH, ACK]"},
        {"number": 4, "time": "0.004", "src": "8.8.8.8", "dst": "192.168.1.168", "protocol": "UDP", "length": 96, "info": "DNS response"}
    ]}"#;

    #[test]
    fn parse_capture_hosts_dedups_filters_to_lan_and_caps() {
        // GIVEN the canned capture (2 LAN sources, 1 dup, 1 external):
        let hosts = parse_capture_hosts(WIRE_CAPTURE_STUB).expect("valid capture");
        // THEN only the distinct LAN sources survive, sorted:
        assert_eq!(hosts, vec!["192.168.1.149", "192.168.1.196"]);
        // AND 15 distinct LAN sources cap at MAP_MAX_HOSTS (12):
        let mut packets = String::from("[");
        for i in 1..=15 {
            if i > 1 {
                packets.push(',');
            }
            packets.push_str(&format!("{{\"number\": {i}, \"src\": \"192.168.1.{i}\"}}"));
        }
        packets.push(']');
        let json = format!("{{\"interface\": \"ens18\", \"packets\": {packets}}}");
        let hosts = parse_capture_hosts(&json).expect("valid capture");
        assert_eq!(hosts.len(), crate::network_capture::MAP_MAX_HOSTS);
        assert_eq!(hosts[0], "192.168.1.1");
        // (Sorted lexicographically, so 192.168.1.10 < 192.168.1.2 —
        // the cap is a readability bound, not a ranking. Lexicographic
        // order puts .7/.8/.9 last, so they are the ones capped out.)
        assert!(hosts.contains(&"192.168.1.10".to_string()));
        assert!(!hosts.contains(&"192.168.1.9".to_string()));
    }

    #[test]
    fn parse_wire_interfaces_accepts_object_addresses() {
        // GIVEN the live mcp_wire shape (addresses as objects):
        let ifaces = parse_wire_interfaces(WIRE_INTERFACES_LIVE_STUB)
            .expect("live-shape interfaces must parse");
        // THEN address + prefixlen render as "addr/prefix":
        assert_eq!(ifaces.len(), 3);
        assert_eq!(ifaces[0].name, "ens18");
        assert_eq!(ifaces[0].addresses, vec!["192.168.1.168/24"]);
        assert_eq!(ifaces[1].addresses, vec!["100.84.56.110/32"]);
        // AND the string shape still parses (old stub):
        let ifaces = parse_wire_interfaces(WIRE_INTERFACES_STUB).expect("stub parses");
        assert_eq!(ifaces[0].addresses, vec!["192.168.1.168/24"]);
    }

    #[test]
    fn render_network_map_svg_shows_live_hosts_section() {
        let ifaces = vec![WireInterface {
            name: "ens18".to_string(),
            description: "Ethernet".to_string(),
            mac: "aa:bb".to_string(),
            mtu: "1500".to_string(),
            operstate: "up".to_string(),
            speed: "1000 Mbps".to_string(),
            link_label: "Ethernet".to_string(),
            addresses: vec!["192.168.1.168/24".to_string()],
        }];
        let hosts = vec!["192.168.1.149".to_string(), "192.168.1.196".to_string()];
        // WHEN capture worked:
        let svg = render_network_map_svg("Map", &ifaces, Some(&hosts));
        // THEN the overlay section + badge + capture footer render:
        assert!(svg.contains("Live hosts seen in traffic"));
        assert!(svg.contains("192.168.1.149"));
        assert!(svg.contains("192.168.1.196"));
        assert!(svg.contains("seen in traffic"));
        assert!(svg.contains("30s wire capture"));
        assert!(!svg.contains("Interfaces only"));
        // WHEN capture ran but saw nothing:
        let svg = render_network_map_svg("Map", &ifaces, Some(&[]));
        assert!(svg.contains("no LAN hosts seen"));
        assert!(!svg.contains("Live hosts seen in traffic"));
        // WHEN capture was unavailable:
        let svg = render_network_map_svg("Map", &ifaces, None);
        assert!(svg.contains("Interfaces only"));
    }

    #[test]
    fn create_network_map_includes_live_hosts_when_capture_works() {
        let _tl = crate::tools::subagent_tool::test_env_lock();
        crate::mcp_client::stub_try_execute_for_tests(
            "mcp__wire__interfaces",
            WIRE_INTERFACES_LIVE_STUB,
        );
        crate::mcp_client::stub_try_execute_for_tests("mcp__wire__capture", WIRE_CAPTURE_STUB);
        let _cleanup_overrides = Cleanup::new(crate::mcp_client::clear_test_overrides);
        let _ = crate::mcp_client::take_try_execute_calls_for_tests();
        let result = create_network_map(&json!({"title": "Test Live Map"}));
        assert!(
            !result.contains("wire capture unavailable"),
            "capture must succeed, got: {}",
            result
        );
        let url = artifact_path_from_result(&result)
            .unwrap_or_else(|| panic!("expected success, got: {}", result));
        let _cleanup = Cleanup::new(|| remove_artifact(&url));
        let svg = std::fs::read_to_string(url.trim_start_matches('/')).expect("svg must exist");
        assert!(svg.contains("Live hosts seen in traffic"));
        assert!(svg.contains("192.168.1.149"));
        assert!(svg.contains("192.168.1.196"));
        assert!(!svg.contains("8.8.8.8"), "external source must not appear");
        // AND the capture call used the bounded window on ens18:
        let calls = crate::mcp_client::take_try_execute_calls_for_tests();
        let capture = calls
            .iter()
            .find(|(name, _)| name == "mcp__wire__capture")
            .unwrap_or_else(|| panic!("capture was never called: {calls:?}"));
        assert_eq!(capture.1["interface"], "ens18");
        assert_eq!(capture.1["count"], 200);
        assert_eq!(capture.1["duration_secs"], 30);
    }

    #[test]
    fn create_network_map_falls_back_when_capture_fails() {
        let _tl = crate::tools::subagent_tool::test_env_lock();
        crate::mcp_client::stub_try_execute_for_tests(
            "mcp__wire__interfaces",
            WIRE_INTERFACES_LIVE_STUB,
        );
        crate::mcp_client::stub_try_execute_for_tests(
            "mcp__wire__capture",
            "MCP tool reported an error: permission denied (user cobble is not in the wireshark group)",
        );
        let _cleanup_overrides = Cleanup::new(crate::mcp_client::clear_test_overrides);
        let result = create_network_map(&json!({"title": "Test Fallback Map"}));
        // THEN the map still renders, and the return string says why it
        // is interfaces-only:
        assert!(
            result.contains("wire capture unavailable"),
            "got: {}",
            result
        );
        assert!(result.contains("interfaces-only map"), "got: {}", result);
        assert!(result.contains("permission denied"), "got: {}", result);
        let url = artifact_path_from_result(&result)
            .unwrap_or_else(|| panic!("expected success, got: {}", result));
        let _cleanup = Cleanup::new(|| remove_artifact(&url));
        let svg = std::fs::read_to_string(url.trim_start_matches('/')).expect("svg must exist");
        assert!(svg.contains("ens18"), "interfaces must still render");
        assert!(svg.contains("Interfaces only"));
        assert!(
            !svg.contains("Live hosts seen in traffic"),
            "no overlay on fallback"
        );
    }

    #[test]
    fn render_full_network_map_shows_gateway_helix_and_tags() {
        // Task 347.4: canned discovery input — gateway is the root node,
        // Helix is marked, every device shows IP/MAC/tag, known-config
        // hosts appear with the 'configured' tag.
        let hosts = vec![
            DiscoveredHost {
                ip: "192.168.1.168".to_string(),
                mac: Some("aa:bb:cc:dd:ee:ff".to_string()),
                interface: Some("ens18".to_string()),
                hostname: Some("bot".to_string()),
                methods: vec![DiscoveryMethod::Ping],
                is_helix: true,
            },
            DiscoveredHost {
                ip: "192.168.1.149".to_string(),
                mac: None,
                interface: None,
                hostname: Some("Ollama server (gpt-oss:20b)".to_string()),
                methods: vec![DiscoveryMethod::Configured],
                is_helix: false,
            },
            DiscoveredHost {
                ip: "192.168.1.196".to_string(),
                mac: Some("aa:bb:cc:dd:ee:02".to_string()),
                interface: Some("ens18".to_string()),
                hostname: Some("desktop".to_string()),
                methods: vec![
                    DiscoveryMethod::Arp,
                    DiscoveryMethod::Ping,
                    DiscoveryMethod::Configured,
                ],
                is_helix: false,
            },
        ];
        let svg = render_full_network_map_svg("Full Network Map", Some("192.168.1.1"), &hosts);
        assert!(svg.starts_with("<svg"), "must be an SVG document");
        assert!(
            svg.contains("Starlink router (gateway) — 192.168.1.1"),
            "gateway must be the root node"
        );
        assert!(svg.contains("this machine"), "Helix must be marked");
        assert!(svg.contains("192.168.1.168"), "Helix IP must show");
        assert!(
            svg.contains("192.168.1.149"),
            "configured host must show even when silent"
        );
        assert!(svg.contains("configured"), "configured tag must show");
        assert!(svg.contains("192.168.1.196"), "desktop must show");
        assert!(svg.contains("desktop"), "hostname must show");
        assert!(
            svg.contains("arp · ping · configured"),
            "merged tags must show"
        );
        assert!(
            svg.contains("Starlink dish is upstream"),
            "limits footer must state the dish note"
        );
    }

    #[test]
    fn render_full_network_map_escapes_xml_and_handles_no_gateway() {
        let hosts = vec![DiscoveredHost {
            ip: "192.168.1.50".to_string(),
            mac: None,
            interface: None,
            hostname: Some("<script>alert(1)</script>".to_string()),
            methods: vec![DiscoveryMethod::Ping],
            is_helix: false,
        }];
        let svg = render_full_network_map_svg("Map <&>", None, &hosts);
        assert!(!svg.contains("<script>"), "raw script tag must not appear");
        assert!(svg.contains("&lt;script&gt;"), "must be escaped");
        assert!(
            svg.contains("not detected"),
            "missing gateway must be stated"
        );
    }

    #[test]
    fn render_network_map_svg_escapes_xml() {
        let ifaces = vec![WireInterface {
            name: "eth0".to_string(),
            description: "<script>alert(1)</script> & friends".to_string(),
            mac: "aa:bb".to_string(),
            mtu: "1500".to_string(),
            operstate: "up".to_string(),
            speed: "100 Mbps".to_string(),
            link_label: "Ethernet".to_string(),
            addresses: vec!["10.0.0.1/24".to_string()],
        }];
        let svg = render_network_map_svg("Map <&>", &ifaces, None);
        assert!(!svg.contains("<script>"), "raw script tag must not appear");
        assert!(svg.contains("&lt;script&gt;"), "must be escaped");
        assert!(svg.contains("Map &lt;&amp;&gt;"), "title must be escaped");
    }

    // ── Task 340: artifact retention ──────────────────────────────────

    fn prune_tree(tag: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("helix-prune-test-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn backdate(path: &Path, days_ago: u64) {
        let when =
            std::time::SystemTime::now() - std::time::Duration::from_secs(days_ago * 24 * 3600);
        fs::OpenOptions::new()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_modified(when))
            .unwrap();
    }

    #[test]
    fn prune_artifacts_deletes_old_and_keeps_new() {
        // GIVEN a dir with a 31-day-old file and a fresh file:
        let dir = prune_tree("age");
        let _guard = Cleanup::new(|| {
            let _ = fs::remove_dir_all(&dir);
        });
        let old = dir.join("old.svg");
        let fresh = dir.join("fresh.svg");
        fs::write(&old, b"old").unwrap();
        fs::write(&fresh, b"fresh").unwrap();
        backdate(&old, 31);
        // WHEN pruning at 30 days with no cap:
        let stats = prune_artifacts_dir(&dir, 30, 0).expect("prune runs");
        // THEN the old file is gone, the fresh file survives:
        assert_eq!(stats.deleted_age, 1);
        assert_eq!(stats.deleted_cap, 0);
        assert_eq!(stats.kept, 1);
        assert!(!old.exists(), "old file must be deleted");
        assert!(fresh.exists(), "fresh file must survive");
    }

    #[test]
    fn prune_artifacts_cap_keeps_newest() {
        // GIVEN 4 fresh files and a cap of 2:
        let dir = prune_tree("cap");
        let _guard = Cleanup::new(|| {
            let _ = fs::remove_dir_all(&dir);
        });
        let mut paths = Vec::new();
        for i in 0..4 {
            let p = dir.join(format!("f{i}.svg"));
            fs::write(&p, b"x").unwrap();
            // Distinct mtimes, oldest first.
            backdate(&p, 4 - i as u64);
            paths.push(p);
        }
        // WHEN pruning with no age limit and max_files = 2:
        let stats = prune_artifacts_dir(&dir, 0, 2).expect("prune runs");
        // THEN the 2 newest remain, the 2 oldest are cap-deleted:
        assert_eq!(stats.deleted_age, 0);
        assert_eq!(stats.deleted_cap, 2);
        assert_eq!(stats.kept, 2);
        assert!(!paths[0].exists() && !paths[1].exists());
        assert!(paths[2].exists() && paths[3].exists());
    }

    #[test]
    fn prune_artifacts_zero_knobs_and_missing_dir_keep_everything() {
        // GIVEN a dir with one file:
        let dir = prune_tree("zero");
        let _guard = Cleanup::new(|| {
            let _ = fs::remove_dir_all(&dir);
        });
        let p = dir.join("keep.svg");
        fs::write(&p, b"x").unwrap();
        // WHEN both knobs are 0 (keep forever):
        let stats = prune_artifacts_dir(&dir, 0, 0).expect("prune runs");
        // THEN nothing is deleted (the one file is kept):
        assert_eq!(stats.deleted_age, 0);
        assert_eq!(stats.deleted_cap, 0);
        assert_eq!(stats.kept, 1);
        assert!(p.exists());
        // AND a missing dir prunes to zero stats instead of erroring:
        let missing = dir.join("no-such-dir");
        let stats = prune_artifacts_dir(&missing, 30, 100).expect("prune runs");
        assert_eq!(stats, PruneStats::default());
    }

    #[test]
    fn prune_artifacts_leaves_subdirectories_alone() {
        // GIVEN a subdir (old mtime) holding a file:
        let dir = prune_tree("subdir");
        let _guard = Cleanup::new(|| {
            let _ = fs::remove_dir_all(&dir);
        });
        let sub = dir.join("nested");
        fs::create_dir_all(&sub).unwrap();
        let inner = sub.join("inner.svg");
        fs::write(&inner, b"x").unwrap();
        // (No backdating: a directory cannot be opened for write on
        // Linux, and the prune only ever looks at file mtimes anyway.)
        // WHEN pruning at 30 days:
        let stats = prune_artifacts_dir(&dir, 30, 0).expect("prune runs");
        // THEN the subdir (and its contents) survive — only flat files
        // are pruned:
        assert_eq!(stats.deleted_age, 0);
        assert!(sub.exists());
        assert!(inner.exists());
    }
}
