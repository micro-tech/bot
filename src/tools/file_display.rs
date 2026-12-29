//! File display (task 422): render an uploaded or artifact file's contents
//! for the model and the web UI.
//!
//! The gap this closes: the upload button (task 421) lands a file in
//! `uploads/` and only confirms name/size, and the model had no read path
//! to uploaded files at all (`repo_read` is text-only and repo-root
//! confined; the chat-command read allowlist excludes the working dir
//! except `logs/`). So when John attached AccountHistory3.csv and asked
//! Helix to show it, the model could only say it had no such tool.
//!
//! One rendering core serves two callers:
//!   * the `display_file` model tool (plain-text rendering, in-context cap)
//!   * `GET /api/display` (structured JSON the web UI turns into a preview
//!     card — table for CSV/xlsx, `<pre>` for text/JSON, `<img>` for images)
//!
//! Safety posture: paths resolve ONLY inside `uploads/` (runtime dir) or
//! `artifacts/` (working dir), via `resolve_inside` (canonicalize +
//! prefix check, so `..` and symlink escapes are rejected); sensitive
//! filenames (`.env`, `config.toml`, `shadow`, `gshadow`) are refused
//! wherever they appear, as is any `.ssh` component; output is plain text
//! or JSON the UI renders with `textContent` — file contents are never
//! executed or rendered as raw HTML/JS.

use crate::tools::file_tools::resolve_inside;
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};

/// Display cap: never render a file larger than the 10 MB upload cap.
pub const MAX_DISPLAY_BYTES: usize = 10 * 1024 * 1024;
/// In-context cap for the model tool: rendered output past this is truncated.
/// Matches the chat-loop body cap so a displayed file cannot blow the tick.
pub const IN_CONTEXT_CAP: usize = 700_000;
/// Default cap for the web UI preview endpoint (preview-sized, not full).
pub const PREVIEW_CAP: usize = 100_000;
/// Rows per page for tabular kinds (CSV, xlsx).
pub const PAGE_ROWS: usize = 50;
/// Lines per page for text kinds.
pub const PAGE_LINES: usize = 200;

/// Filenames that are never displayable, wherever they live — they hold
/// secrets (auth token, env credentials, password hashes). Same list as
/// the chat-command executor's `is_sensitive_file_name` (task 395).
fn is_sensitive_file_name(name: &str) -> bool {
    matches!(name, ".env" | "config.toml" | "shadow" | "gshadow")
}

/// What kind of rendering a file gets. `as_str` is the stable kind label
/// returned to the model and the web UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FileKind {
    Text,
    Markdown,
    Code,
    Csv,
    Json,
    Image,
    Xlsx,
    Pdf,
    Binary,
}

impl FileKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            FileKind::Text => "text",
            FileKind::Markdown => "markdown",
            FileKind::Code => "code",
            FileKind::Csv => "csv",
            FileKind::Json => "json",
            FileKind::Image => "image",
            FileKind::Xlsx => "xlsx",
            FileKind::Pdf => "pdf",
            FileKind::Binary => "binary",
        }
    }

    pub fn mime(&self) -> &'static str {
        match self {
            FileKind::Text => "text/plain",
            FileKind::Markdown => "text/markdown",
            FileKind::Code => "text/plain",
            FileKind::Csv => "text/csv",
            FileKind::Json => "application/json",
            FileKind::Image => "image/*",
            FileKind::Xlsx => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
            FileKind::Pdf => "application/pdf",
            FileKind::Binary => "application/octet-stream",
        }
    }
}

/// Detect a file's kind by extension first, then by content sniffing when
/// the extension is missing or unknown. Magic bytes win over a lying
/// extension for the binary families (PNG/JPEG/GIF/WebP/PDF/ZIP).
pub fn detect_kind(file_name: &str, bytes: &[u8]) -> FileKind {
    // Magic bytes first: a renamed binary is still a binary.
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        return FileKind::Image;
    }
    if bytes.starts_with(b"\xff\xd8\xff") {
        return FileKind::Image;
    }
    if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        return FileKind::Image;
    }
    if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        return FileKind::Image;
    }
    if bytes.starts_with(b"%PDF") {
        return FileKind::Pdf;
    }
    let ext = Path::new(file_name)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match ext.as_str() {
        "png" | "jpg" | "jpeg" | "gif" | "webp" => return FileKind::Image,
        "pdf" => return FileKind::Pdf,
        "xlsx" | "xls" | "ods" => return FileKind::Xlsx,
        "json" => return FileKind::Json,
        "csv" | "tsv" => return FileKind::Csv,
        "md" | "markdown" => return FileKind::Markdown,
        "txt" | "log" => return FileKind::Text,
        "rs" | "py" | "js" | "ts" | "tsx" | "jsx" | "toml" | "yaml" | "yml" | "sh" | "bash"
        | "html" | "xml" | "css" | "c" | "h" | "cpp" | "go" | "java" | "rb" | "sql" => {
            return FileKind::Code;
        }
        _ => {}
    }
    // Content sniffing for extension-less / unknown files.
    let head = &bytes[..bytes.len().min(8192)];
    if head.contains(&0) {
        return FileKind::Binary;
    }
    let text = String::from_utf8_lossy(head);
    let trimmed = text.trim_start();
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && serde_json::from_str::<Value>(trimmed).is_ok()
    {
        return FileKind::Json;
    }
    if looks_like_csv(&text) {
        return FileKind::Csv;
    }
    FileKind::Text
}

/// CSV heuristic for content sniffing: the first two non-empty lines have
/// the same field count (>1) when split on commas.
fn looks_like_csv(text: &str) -> bool {
    let mut lines = text.lines().filter(|l| !l.trim().is_empty());
    let first = match lines.next() {
        Some(l) => l,
        None => return false,
    };
    let second = match lines.next() {
        Some(l) => l,
        None => return false,
    };
    let count = |l: &str| parse_csv_line(l).len();
    let a = count(first);
    a > 1 && count(second) == a
}

/// Minimal CSV line parser: handles quoted fields, embedded commas and
/// newlines inside quotes are handled by the caller (see `parse_csv`),
/// and `""` escapes. Returns the fields for one logical line.
fn parse_csv_line(line: &str) -> Vec<String> {
    let mut fields = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = line.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if in_quotes => {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            }
            '"' => in_quotes = true,
            ',' if !in_quotes => {
                fields.push(std::mem::take(&mut cur));
            }
            _ => cur.push(c),
        }
    }
    fields.push(cur);
    fields
}

/// Parse a whole CSV document into rows, honouring quoted fields that span
/// newlines. A trailing empty line does not produce a phantom row.
pub(crate) fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut fields: Vec<String> = Vec::new();
    let mut cur = String::new();
    let mut in_quotes = false;
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' if in_quotes => {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    cur.push('"');
                } else {
                    in_quotes = false;
                }
            }
            '"' => in_quotes = true,
            ',' if !in_quotes => fields.push(std::mem::take(&mut cur)),
            '\r' if !in_quotes => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                fields.push(std::mem::take(&mut cur));
                rows.push(std::mem::take(&mut fields));
            }
            '\n' if !in_quotes => {
                fields.push(std::mem::take(&mut cur));
                rows.push(std::mem::take(&mut fields));
            }
            _ => cur.push(c),
        }
    }
    if !cur.is_empty() || !fields.is_empty() {
        fields.push(cur);
        rows.push(fields);
    }
    rows.retain(|r| !(r.len() == 1 && r[0].trim().is_empty()));
    rows
}

/// Render rows as a Markdown table. `|` inside a cell is escaped so the
/// table stays well-formed. Empty cells render as blank.
fn render_table(rows: &[Vec<String>]) -> String {
    if rows.is_empty() {
        return "(empty table)".to_string();
    }
    let width = rows.iter().map(|r| r.len()).max().unwrap_or(0);
    let cell = |r: &Vec<String>, i: usize| -> String {
        r.get(i)
            .map(|s| s.replace('|', "\\|").replace('\n', " "))
            .unwrap_or_default()
    };
    let mut out = String::new();
    let header = &rows[0];
    out.push('|');
    for i in 0..width {
        out.push(' ');
        out.push_str(&cell(header, i));
        out.push_str(" |");
    }
    out.push('\n');
    out.push('|');
    for _ in 0..width {
        out.push_str(" --- |");
    }
    for row in &rows[1..] {
        out.push('\n');
        out.push('|');
        for i in 0..width {
            out.push(' ');
            out.push_str(&cell(row, i));
            out.push_str(" |");
        }
    }
    out
}

/// PNG/GIF dimensions from the header, when parseable. JPEG dimensions
/// need a marker scan; we report those as unknown rather than guessing.
fn image_dimensions(bytes: &[u8]) -> Option<(u32, u32)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len() >= 24 {
        let w = u32::from_be_bytes([bytes[16], bytes[17], bytes[18], bytes[19]]);
        let h = u32::from_be_bytes([bytes[20], bytes[21], bytes[22], bytes[23]]);
        return Some((w, h));
    }
    if (bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a")) && bytes.len() >= 10 {
        let w = u16::from_le_bytes([bytes[6], bytes[7]]) as u32;
        let h = u16::from_le_bytes([bytes[8], bytes[9]]) as u32;
        return Some((w, h));
    }
    None
}

/// A rendered file: what the model tool returns as text and what the
/// `/api/display` endpoint returns as JSON.
pub struct Rendered {
    pub kind: FileKind,
    /// Rendered body: Markdown table for CSV/xlsx, pretty JSON, plain text
    /// for text/md/code/pdf, a summary line for images/binary.
    pub content: String,
    /// Total rows (CSV/xlsx) or lines (text kinds), when countable.
    pub total: Option<usize>,
    /// Page shown (1-based).
    pub page: usize,
    /// Total pages, when countable.
    pub pages: Option<usize>,
    /// True when the rendered body was cut short by the byte cap.
    pub truncated: bool,
    /// Where the web UI can fetch the raw bytes for an image preview
    /// (token-gated `/api/uploads/...` for uploads, public
    /// `/artifacts/...` for artifacts). `None` for non-images.
    pub preview_url: Option<String>,
    /// Page rows for tabular kinds (CSV/xlsx): header + this page's rows,
    /// so the web UI can build a real `<table>` instead of re-parsing the
    /// Markdown in `content`. `None` for non-tabular kinds.
    pub table: Option<Vec<Vec<String>>>,
}

/// Resolve a display path to a canonical file inside `uploads/` or
/// `artifacts/`. Accepts `uploads/<name>`, `artifacts/<name>`, or a bare
/// filename (uploads first, then artifacts). Rejects absolute paths,
/// `..` escapes, NUL, path separators inside the name, sensitive
/// filenames, and any `.ssh` component. Returns the canonical path and
/// the root it landed in (`"uploads"` or `"artifacts"`).
pub fn resolve_display_path(path: &str) -> Result<(PathBuf, &'static str), String> {
    if path.is_empty() {
        return Err("Error: 'path' is required for display_file.".to_string());
    }
    if path.contains('\0') {
        return Err(format!("Security error: invalid path '{}'.", path));
    }
    let p = Path::new(path);
    if p.is_absolute() {
        return Err(format!(
            "Security error: absolute paths are not displayable ('{}').",
            path
        ));
    }
    if p.components()
        .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(format!(
            "Security error: path '{}' escapes the allowed directory.",
            path
        ));
    }
    if p.components()
        .any(|c| matches!(c, std::path::Component::Normal(n) if n == ".ssh"))
    {
        return Err(format!(
            "Security error: path '{}' touches .ssh and is not displayable.",
            path
        ));
    }
    // Split off an explicit root; a bare name tries uploads/ then artifacts/.
    let (root, name) = match path.strip_prefix("uploads/") {
        Some(n) => ("uploads", n),
        None => match path.strip_prefix("artifacts/") {
            Some(n) => ("artifacts", n),
            None => ("", path),
        },
    };
    if name.is_empty() || name == "." || name == ".." || name.contains('/') || name.contains('\\') {
        return Err(format!(
            "Security error: '{}' must name a single file inside uploads/ or artifacts/.",
            path
        ));
    }
    if is_sensitive_file_name(name) {
        return Err(format!(
            "Security error: file '{}' is never displayable.",
            name
        ));
    }
    let bases: Vec<(&'static str, PathBuf)> = if root.is_empty() {
        vec![
            (
                "uploads",
                crate::support_watch::runtime_dir().join("uploads"),
            ),
            (
                "artifacts",
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("."))
                    .join("artifacts"),
            ),
        ]
    } else if root == "uploads" {
        vec![(
            "uploads",
            crate::support_watch::runtime_dir().join("uploads"),
        )]
    } else {
        vec![(
            "artifacts",
            std::env::current_dir()
                .unwrap_or_else(|_| PathBuf::from("."))
                .join("artifacts"),
        )]
    };
    let mut last_err: Option<String> = None;
    for (label, base) in bases {
        match resolve_inside(&base, name) {
            Ok(canon) => return Ok((canon, label)),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| format!("Error reading '{}': not found.", path)))
}

/// Render one page of a file's bytes. `page` is 1-based; `max_bytes` caps
/// the rendered body. Tabular kinds page by rows, text kinds by lines.
fn render_bytes(
    file_name: &str,
    bytes: &[u8],
    root: &'static str,
    page: usize,
    max_bytes: usize,
) -> Rendered {
    let kind = detect_kind(file_name, bytes);
    let page = page.max(1);
    let preview_url = match (kind, root) {
        (FileKind::Image, "uploads") => Some(format!("/api/uploads/{}", file_name)),
        (FileKind::Image, _) => Some(format!("/artifacts/{}", file_name)),
        _ => None,
    };
    let mut rendered = match kind {
        FileKind::Image => {
            let dims = image_dimensions(bytes)
                .map(|(w, h)| format!(" ({}x{})", w, h))
                .unwrap_or_default();
            Rendered {
                kind,
                content: format!(
                    "Image '{}' — {}{}, {} bytes. The web UI shows a preview card for it.",
                    file_name,
                    kind.mime(),
                    dims,
                    bytes.len()
                ),
                total: None,
                page,
                pages: None,
                truncated: false,
                preview_url,
                table: None,
            }
        }
        FileKind::Binary => Rendered {
            kind,
            content: {
                let head: String = bytes
                    .iter()
                    .take(400)
                    .filter(|b| b.is_ascii_graphic() || **b == b' ' || **b == b'\n')
                    .map(|b| *b as char)
                    .collect();
                let head = head.trim();
                if head.is_empty() {
                    format!(
                        "Binary file '{}' — {} bytes, no readable text preview.",
                        file_name,
                        bytes.len()
                    )
                } else {
                    format!(
                        "Binary file '{}' — {} bytes. Readable text at the start:\n{}",
                        file_name,
                        bytes.len(),
                        head
                    )
                }
            },
            total: None,
            page,
            pages: None,
            truncated: false,
            preview_url,
            table: None,
        },
        FileKind::Pdf => {
            let text = pdf_extract::extract_text_from_mem(bytes)
                .unwrap_or_else(|e| format!("[PDF text extraction failed: {}]", e));
            let lines: Vec<&str> = text.lines().collect();
            page_lines(&lines, page, FileKind::Pdf, preview_url)
        }
        FileKind::Xlsx => {
            let table = xlsx_first_sheet_table(bytes);
            match table {
                Some(rows) => page_rows(&rows, page, FileKind::Xlsx, preview_url),
                None => Rendered {
                    kind,
                    content: format!(
                        "Spreadsheet '{}' — {} bytes. Could not read the first sheet.",
                        file_name,
                        bytes.len()
                    ),
                    total: None,
                    page,
                    pages: None,
                    truncated: false,
                    preview_url,
                    table: None,
                },
            }
        }
        FileKind::Csv => {
            let text = String::from_utf8_lossy(bytes);
            let rows = parse_csv(&text);
            page_rows(&rows, page, FileKind::Csv, preview_url)
        }
        FileKind::Json => {
            let text = String::from_utf8_lossy(bytes);
            match serde_json::from_str::<Value>(&text) {
                Ok(v) => {
                    let pretty =
                        serde_json::to_string_pretty(&v).unwrap_or_else(|_| text.into_owned());
                    let lines: Vec<&str> = pretty.lines().collect();
                    page_lines(&lines, page, FileKind::Json, preview_url)
                }
                Err(_) => {
                    // Not valid JSON despite the extension/sniff — show it raw.
                    let lines: Vec<&str> = text.lines().collect();
                    page_lines(&lines, page, FileKind::Text, preview_url)
                }
            }
        }
        FileKind::Text | FileKind::Markdown => {
            let text = String::from_utf8_lossy(bytes);
            let lines: Vec<&str> = text.lines().collect();
            page_lines(&lines, page, kind, preview_url)
        }
        FileKind::Code => {
            let text = String::from_utf8_lossy(bytes);
            let lines: Vec<&str> = text.lines().collect();
            let total = lines.len();
            let pages = total.div_ceil(PAGE_LINES).max(1);
            let page = page.min(pages);
            let start = (page - 1) * PAGE_LINES;
            let end = (start + PAGE_LINES).min(total);
            let numbered: Vec<String> = lines[start..end]
                .iter()
                .enumerate()
                .map(|(i, l)| format!("{:>6} | {}", start + i + 1, l))
                .collect();
            Rendered {
                kind,
                content: numbered.join("\n"),
                total: Some(total),
                page,
                pages: Some(pages),
                truncated: false,
                preview_url,
                table: None,
            }
        }
    };
    // Byte cap on the rendered body (the model must never be handed an
    // unbounded file). Truncation is marked so the caller knows.
    if rendered.content.len() > max_bytes {
        rendered.content.truncate(max_bytes);
        rendered.truncated = true;
    }
    rendered
}

/// Page a line-based rendering (text/markdown/JSON/PDF).
fn page_lines(
    lines: &[&str],
    page: usize,
    kind: FileKind,
    preview_url: Option<String>,
) -> Rendered {
    let total = lines.len();
    let pages = total.div_ceil(PAGE_LINES).max(1);
    let page = page.min(pages);
    let start = (page - 1) * PAGE_LINES;
    let end = (start + PAGE_LINES).min(total);
    Rendered {
        kind,
        content: lines[start..end].join("\n"),
        total: Some(total),
        page,
        pages: Some(pages),
        truncated: false,
        preview_url,
        table: None,
    }
}

/// Page a row-based rendering (CSV/xlsx) as a Markdown table. The header
/// row repeats on every page so a later page stays readable on its own.
fn page_rows(
    rows: &[Vec<String>],
    page: usize,
    kind: FileKind,
    preview_url: Option<String>,
) -> Rendered {
    if rows.is_empty() {
        return Rendered {
            kind,
            content: "(empty table)".to_string(),
            total: Some(0),
            page: 1,
            pages: Some(1),
            truncated: false,
            preview_url,
            table: None,
        };
    }
    let data_rows = rows.len() - 1;
    let pages = data_rows.div_ceil(PAGE_ROWS).max(1);
    let page = page.min(pages);
    let start = (page - 1) * PAGE_ROWS;
    let end = (start + PAGE_ROWS).min(data_rows);
    let mut page_table: Vec<Vec<String>> = vec![rows[0].clone()];
    page_table.extend_from_slice(&rows[1 + start..1 + end]);
    Rendered {
        kind,
        content: render_table(&page_table),
        total: Some(data_rows),
        page,
        pages: Some(pages),
        truncated: false,
        preview_url,
        table: Some(page_table),
    }
}

/// First sheet of an .xlsx/.xls/.ods workbook as string rows, via calamine.
/// Returns None when the workbook cannot be opened or has no sheets.
fn xlsx_first_sheet_table(bytes: &[u8]) -> Option<Vec<Vec<String>>> {
    use calamine::{Data, Reader};
    let mut wb = calamine::open_workbook_auto_from_rs(std::io::Cursor::new(bytes.to_vec())).ok()?;
    let sheets = wb.sheet_names();
    let first = sheets.first()?.clone();
    let range = wb.worksheet_range(&first).ok()?;
    let mut rows: Vec<Vec<String>> = Vec::new();
    for row in range.rows() {
        rows.push(
            row.iter()
                .map(|c| match c {
                    Data::Empty => String::new(),
                    other => format!("{}", other),
                })
                .collect(),
        );
    }
    if rows.is_empty() {
        return None;
    }
    Some(rows)
}

/// Shared core: read and render a display path. Returns the canonical
/// path's file name, its kind, and the rendered page.
fn display_core(
    path: &str,
    page: usize,
    max_bytes: usize,
) -> Result<(String, Rendered, usize), String> {
    let (canon, root) = resolve_display_path(path)?;
    let bytes = fs::read(&canon).map_err(|e| format!("Error reading '{}': {}", path, e))?;
    if bytes.len() > MAX_DISPLAY_BYTES {
        return Err(format!(
            "Error: file '{}' is {} bytes, over the {} MB display cap.",
            path,
            bytes.len(),
            MAX_DISPLAY_BYTES / (1024 * 1024)
        ));
    }
    let file_name = canon
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(path)
        .to_string();
    let rendered = render_bytes(&file_name, &bytes, root, page, max_bytes);
    Ok((file_name, rendered, bytes.len()))
}

/// display_file(path, page?, max_bytes?) — task 422.
/// Model tool: read an uploaded or artifact file and return its rendered
/// contents as text. Confined to uploads/ and artifacts/; sensitive
/// filenames are refused; output is capped at ~700 KB by default.
pub fn display_file(args: &Value) -> String {
    let path = args["path"].as_str().unwrap_or("");
    let page = args["page"].as_u64().unwrap_or(1) as usize;
    let max_bytes = args["max_bytes"]
        .as_u64()
        .map(|v| v as usize)
        .unwrap_or(IN_CONTEXT_CAP)
        .clamp(1, IN_CONTEXT_CAP);
    match display_core(path, page, max_bytes) {
        Ok((file_name, rendered, size)) => {
            let mut header = format!(
                "File '{}' — {}, {} bytes",
                file_name,
                rendered.kind.as_str(),
                size
            );
            if let Some(total) = rendered.total {
                let unit = if matches!(rendered.kind, FileKind::Csv | FileKind::Xlsx) {
                    "rows"
                } else {
                    "lines"
                };
                header.push_str(&format!(
                    ", {} {} (page {} of {})",
                    total,
                    unit,
                    rendered.page,
                    rendered.pages.unwrap_or(1)
                ));
            }
            if rendered.truncated {
                header.push_str(" [output truncated at the byte cap — ask for a later page]");
            }
            if let Some(url) = &rendered.preview_url {
                header.push_str(&format!("\nPreview: {}", url));
            }
            format!("{}\n{}", header, rendered.content)
        }
        Err(e) => e,
    }
}

/// Structured form of the same rendering, for `GET /api/display`. The web
/// UI turns `content` into a preview card (table / pre / image).
pub fn display_file_json(path: &str, page: usize, max_bytes: usize) -> Value {
    let max_bytes = max_bytes.clamp(1, IN_CONTEXT_CAP);
    match display_core(path, page, max_bytes) {
        Ok((file_name, rendered, size)) => json!({
            "ok": true,
            "filename": file_name,
            "path": path,
            "kind": rendered.kind.as_str(),
            "mime": rendered.kind.mime(),
            "size": size,
            "rows": rendered.total,
            "page": rendered.page,
            "pages": rendered.pages,
            "truncated": rendered.truncated,
            "preview_url": rendered.preview_url,
            "content": rendered.content,
            "table": rendered.table,
        }),
        Err(e) => json!({
            "ok": false,
            "error": e,
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn render_text(name: &str, bytes: &[u8]) -> Rendered {
        render_bytes(name, bytes, "uploads", 1, IN_CONTEXT_CAP)
    }

    #[test]
    fn csv_renders_as_markdown_table() {
        let bytes = b"date,vendor,amount\n2026-11-29,Test,1.00\n2026-11-30,Shop,\"2,500.00\"\n";
        let r = render_text("statement.csv", bytes);
        assert_eq!(r.kind, FileKind::Csv);
        assert_eq!(r.total, Some(2));
        assert!(r.content.contains("| date | vendor | amount |"));
        assert!(r.content.contains("| 2026-11-30 | Shop | 2,500.00 |"));
    }

    #[test]
    fn csv_quoted_newline_stays_in_one_row() {
        let bytes = b"name,note\nAlice,\"line one\nline two\"\nBob,hi\n";
        let r = render_text("a.csv", bytes);
        assert_eq!(r.total, Some(2));
        assert!(r.content.contains("line one line two"));
    }

    #[test]
    fn json_pretty_prints() {
        let bytes = b"{\"a\":1,\"b\":[1,2]}";
        let r = render_text("a.json", bytes);
        assert_eq!(r.kind, FileKind::Json);
        assert!(r.content.contains("\"a\": 1"));
    }

    #[test]
    fn code_gets_line_numbers() {
        let bytes = b"fn main() {\n    println!(\"hi\");\n}\n";
        let r = render_text("main.rs", bytes);
        assert_eq!(r.kind, FileKind::Code);
        assert!(r.content.contains("     1 | fn main() {"));
        assert!(r.content.contains("     2 |     println!(\"hi\");"));
    }

    #[test]
    fn text_pages_by_lines() {
        let body = (1..=450)
            .map(|i| format!("line {}", i))
            .collect::<Vec<_>>()
            .join("\n");
        let r = render_bytes("a.txt", body.as_bytes(), "uploads", 3, IN_CONTEXT_CAP);
        assert_eq!(r.page, 3);
        assert_eq!(r.pages, Some(3));
        assert!(r.content.starts_with("line 401"));
    }

    #[test]
    fn csv_pages_repeat_the_header() {
        let mut body = String::from("a,b\n");
        for i in 0..120 {
            body.push_str(&format!("{},{}\n", i, i * 2));
        }
        let r = render_bytes("a.csv", body.as_bytes(), "uploads", 2, IN_CONTEXT_CAP);
        assert_eq!(r.page, 2);
        assert!(r.content.starts_with("| a | b |"));
        assert!(r.content.contains("| 50 | 100 |"));
    }

    #[test]
    fn magic_bytes_win_over_extension() {
        let mut bytes = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[0u8; 32]);
        assert_eq!(detect_kind("photo.txt", &bytes), FileKind::Image);
        assert_eq!(detect_kind("doc.csv", b"%PDF-1.4\n"), FileKind::Pdf);
    }

    #[test]
    fn binary_without_text_gets_summary() {
        let bytes = [0u8, 1, 2, 3, 255, 254, 0, 9];
        let r = render_text("blob.bin", &bytes);
        assert_eq!(r.kind, FileKind::Binary);
        assert!(r.content.contains("Binary file"));
        assert!(r.content.contains("no readable text preview"));
    }

    #[test]
    fn image_reports_dimensions_and_preview_url() {
        // Minimal 2x3 PNG: signature + IHDR chunk.
        let mut bytes: Vec<u8> = b"\x89PNG\r\n\x1a\n".to_vec();
        bytes.extend_from_slice(&[0, 0, 0, 13]);
        bytes.extend_from_slice(b"IHDR");
        bytes.extend_from_slice(&[0, 0, 0, 2, 0, 0, 0, 3]);
        bytes.extend_from_slice(&[0u8; 10]);
        let r = render_text("pic.png", &bytes);
        assert_eq!(r.kind, FileKind::Image);
        assert!(r.content.contains("(2x3)"));
        assert_eq!(r.preview_url.as_deref(), Some("/api/uploads/pic.png"));
    }

    #[test]
    fn display_file_json_shape() {
        let v = display_file_json("nope.csv", 1, IN_CONTEXT_CAP);
        assert_eq!(v["ok"], false);
        assert!(v["error"].as_str().unwrap().contains("Error reading"));
    }

    #[test]
    fn oversize_file_refused_at_display_cap() {
        // The runtime-dir override is process-global: hold the shared
        // test env lock like the web_server upload tests do.
        let _g = crate::tools::subagent_tool::test_env_lock();
        // Unique per process: a fixed name lets a parallel test binary
        // (lib vs bin) or a stale leftover delete/rewrite this fixture
        // mid-test.
        let dir = std::env::temp_dir().join(format!(
            "helix-file-display-oversize-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("uploads")).unwrap();
        crate::support_watch::override_runtime_dir_for_tests(dir.clone());
        let big = vec![b'x'; MAX_DISPLAY_BYTES + 1];
        std::fs::write(dir.join("uploads").join("big.txt"), &big).unwrap();
        let out = display_file(&json!({"path": "uploads/big.txt"}));
        assert!(out.contains("over the 10 MB display cap"), "got: {out}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn truncated_flag_set_at_cap() {
        let body = "x".repeat(1000);
        let r = render_bytes("a.txt", body.as_bytes(), "uploads", 1, 100);
        assert!(r.truncated);
        assert_eq!(r.content.len(), 100);
    }

    #[test]
    fn xlsx_first_sheet_renders_as_table() {
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sample.xlsx");
        let bytes = fs::read(fixture).expect("fixture sample.xlsx must exist");
        let r = render_text("sample.xlsx", &bytes);
        assert_eq!(r.kind, FileKind::Xlsx);
        assert!(r.content.contains("| date | vendor | amount |"));
        assert!(r.content.contains("Acme"));
    }

    #[test]
    fn pdf_text_extracts() {
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/sample.pdf");
        let bytes = fs::read(fixture).expect("fixture sample.pdf must exist");
        let r = render_text("sample.pdf", &bytes);
        assert_eq!(r.kind, FileKind::Pdf);
        assert!(r.content.contains("Hello from the sample PDF"));
    }
}
