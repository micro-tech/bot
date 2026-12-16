//! Checking / finance register CSV straightening (local-only).
//!
//! The receipt routine used to hand-append `parse_receipts` output to
//! `uploads/finance_register.csv` with the model driving generic file
//! tools: no dedup against the existing register (the routine reads a
//! 2-day window daily, so re-runs double-appended), no sort, no column
//! normalisation, and no code-level confinement of the save path. The
//! bank checking register (`AccountHistory3.csv` and friends) had no
//! deterministic straightener at all.
//!
//! This module is that straightener. Posture, by construction:
//!   * File-to-file on the Helix host (the R630): the model names a file
//!     in `uploads/` and gets back COUNTS ONLY — no rows, amounts,
//!     descriptions, or dates ever enter the model context or the report.
//!   * Save path is confined to `<runtime_dir>/uploads/` — absolute
//!     paths, `..`, subdirectories, and `artifacts/` (which is served
//!     publicly at `/artifacts/<name>`) are all rejected. Finance CSVs
//!     never land in artifacts, notes, or the repo tree.
//!   * The bank original is never overwritten: a source file straightens
//!     to `<stem>_straightened.csv`; only the Helix-owned
//!     `finance_register.csv` (or an already-straightened file) is
//!     rewritten in place. Writes are tmp-file + rename, mode 0600.
//!   * Rows that do not parse cleanly go to a local review CSV
//!     (`<stem>_review.csv` in uploads/) with a reason — never guessed,
//!     never silently dropped.
//!   * Exact-duplicate dropping is opt-in for a bank register (two
//!     identical same-day charges can both be real) and always on when
//!     merging appended receipt rows into the finance register (that is
//!     the double-append hole). Duplicates are counted either way.
//!
//! Canonical output schema: `Date,Category,Description,Amount` (ISO
//! date, signed amount with two decimals, expenses negative), plus a
//! `Balance` column preserved per-row when the source carried one
//! (the bank's own running balance; never recomputed — straightening
//! does not know the opening balance).
//!
//! Input layouts are header-agnostic, mirroring `nightly_balance.py`:
//! a signed Amount column OR split Debit/Credit columns, Category or
//! Classification, Description/Memo/Payee/..., `$`/commas/parentheses/
//! trailing-minus money, the `receipt_parse::parse_date` date shapes.

use chrono::NaiveDate;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::file_display::parse_csv;
use super::receipt_parse::{categorize, csv_escape, parse_date, parse_money};

/// The Helix-owned register the receipt routine appends to. The only
/// register file straightened/merged in place by default.
pub const FINANCE_REGISTER_NAME: &str = "finance_register.csv";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterRow {
    pub date: NaiveDate,
    pub category: String,
    pub description: String,
    pub amount_cents: i64,
    pub balance_cents: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RegisterReview {
    /// 1-based line number in the source text (header counts).
    pub line: usize,
    pub reason: &'static str,
    pub raw: Vec<String>,
}

#[derive(Debug, Default)]
pub struct StraightenOutput {
    pub rows: Vec<RegisterRow>,
    pub reviews: Vec<RegisterReview>,
    /// Non-empty data rows seen (kept + review + dropped duplicates).
    pub input_rows: usize,
    /// Exact duplicates beyond the first occurrence, dropped or not.
    pub duplicates_found: usize,
    pub duplicates_dropped: usize,
}

// ── Text cleaning ─────────────────────────────────────────────────────────

/// Decode the HTML entities bank exports bake into Classification /
/// Description values (`Electronics &amp; Software`), then collapse
/// whitespace (incl. NBSP) and trim.
fn clean_text(raw: &str) -> String {
    let mut s = raw.replace('\u{00a0}', " ");
    for (entity, ch) in [
        ("&amp;", "&"),
        ("&lt;", "<"),
        ("&gt;", ">"),
        ("&quot;", "\""),
        ("&apos;", "'"),
        ("&#39;", "'"),
        ("&nbsp;", " "),
    ] {
        s = s.replace(entity, ch);
    }
    // Numeric entities: &#NNN; and &#xHH;
    let mut out = String::with_capacity(s.len());
    let mut rest = s.as_str();
    while let Some(start) = rest.find("&#") {
        out.push_str(&rest[..start]);
        let tail = &rest[start + 2..];
        let Some(end) = tail.find(';') else {
            out.push_str(&rest[start..]);
            rest = "";
            break;
        };
        let body = &tail[..end];
        let code = if let Some(hex) = body.strip_prefix(['x', 'X']) {
            u32::from_str_radix(hex, 16).ok()
        } else {
            body.parse::<u32>().ok()
        };
        match code.and_then(char::from_u32) {
            Some(c) => out.push(c),
            None => out.push_str(&rest[start..start + 2 + end + 1]),
        }
        rest = &tail[end + 1..];
    }
    out.push_str(rest);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn norm_header(name: &str) -> String {
    name.to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// First header whose normalised name contains any of `words` and none of
/// `exclude`. Mirrors `nightly_balance.pick`.
fn pick(headers: &[String], words: &[&str], exclude: &[&str]) -> Option<usize> {
    headers.iter().position(|h| {
        let n = norm_header(h);
        words.iter().any(|w| n.contains(w)) && !exclude.iter().any(|e| n.contains(e))
    })
}

fn to_cents(v: f64) -> i64 {
    (v * 100.0).round() as i64
}

fn fmt_cents(c: i64) -> String {
    if c < 0 {
        format!("-{}.{:02}", (-c) / 100, (-c) % 100)
    } else {
        format!("{}.{:02}", c / 100, c % 100)
    }
}

// ── Parsing / straightening (pure) ────────────────────────────────────────

/// Straighten register CSV text into canonical rows + review queue.
/// `dedupe` drops exact duplicates; duplicates are counted either way.
pub fn straighten_register_text(text: &str, dedupe: bool) -> Result<StraightenOutput, String> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let table = parse_csv(text);
    if table.is_empty() {
        return Err("register CSV is empty".to_string());
    }
    // Header row: first of the first 5 rows that names a date-ish and a
    // money-ish column (bank exports sometimes carry preamble lines).
    let header_idx = table.iter().take(5).position(|row| {
        let joined = row
            .iter()
            .map(|c| norm_header(c))
            .collect::<Vec<_>>()
            .join(" ");
        (joined.contains("date") || joined.contains("posted"))
            && ["amount", "debit", "credit", "balance"]
                .iter()
                .any(|w| joined.contains(w))
    });
    let Some(header_idx) = header_idx else {
        return Err(
            "no register header row found (want a date column plus amount/debit/credit)"
                .to_string(),
        );
    };
    let headers = &table[header_idx];
    let date_i = pick(headers, &["date", "posted"], &[]);
    let category_i = pick(headers, &["category", "classification"], &[]);
    let debit_i = pick(
        headers,
        &["debit", "withdrawal", "money out", "amount out", "paid out"],
        &[],
    );
    let credit_i = pick(
        headers,
        &["credit", "deposit", "money in", "amount in", "paid in"],
        &[],
    );
    let balance_i = pick(headers, &["balance"], &[]);
    let mut amount_i = pick(headers, &["amount", "value", "total"], &["balance"]);
    // Split layout wins when both exist (nightly_balance rule); a
    // generic Amount beside Debit/Credit is usually a repeat.
    if amount_i.is_some()
        && (debit_i.is_some() || credit_i.is_some())
        && amount_i != debit_i
        && amount_i != credit_i
    {
        amount_i = None;
    }
    if debit_i.is_none() && credit_i.is_none() && amount_i.is_none() {
        return Err("no amount/debit/credit column found in register header".to_string());
    }
    // Strong description words first; bare "name" only as a fallback so
    // an "Account Name" column cannot shadow the real Description.
    let desc_i = pick(
        headers,
        &["description", "memo", "payee", "merchant", "detail"],
        &["date", "amount", "balance", "debit", "credit"],
    )
    .or_else(|| pick(headers, &["name"], &["date", "amount", "balance"]));

    fn cell(row: &[String], i: Option<usize>) -> &str {
        i.and_then(|idx| row.get(idx))
            .map(|s| s.as_str())
            .unwrap_or("")
    }

    let mut out = StraightenOutput::default();
    for (offset, row) in table.iter().enumerate().skip(header_idx + 1) {
        if row.iter().all(|c| c.trim().is_empty()) {
            continue;
        }
        out.input_rows += 1;
        let line = offset + 1;
        let review = |out: &mut StraightenOutput, reason: &'static str| {
            out.reviews.push(RegisterReview {
                line,
                reason,
                raw: row.clone(),
            });
        };
        let Some(date) = parse_date(cell(row, date_i).trim()) else {
            review(&mut out, "bad_date");
            continue;
        };
        let amount_cents = if debit_i.is_some() || credit_i.is_some() {
            let debit = parse_money(cell(row, debit_i));
            let credit = parse_money(cell(row, credit_i));
            match (debit, credit) {
                (None, None) => None,
                (Some(d), Some(c)) if d != 0.0 && c != 0.0 => {
                    review(&mut out, "ambiguous_debit_credit");
                    continue;
                }
                (d, c) => Some(to_cents(c.unwrap_or(0.0)) - to_cents(d.unwrap_or(0.0).abs())),
            }
        } else {
            parse_money(cell(row, amount_i)).map(to_cents)
        };
        let Some(amount_cents) = amount_cents else {
            review(&mut out, "bad_amount");
            continue;
        };
        let description = clean_text(cell(row, desc_i));
        if description.is_empty() {
            review(&mut out, "missing_description");
            continue;
        }
        let mut category = clean_text(cell(row, category_i));
        if category.is_empty() {
            // Fill only from a known vendor rule; never overwrite the
            // bank's own Classification, never guess a category.
            let (_, cat, known) = categorize(&description);
            category = if known {
                cat
            } else {
                "Uncategorized".to_string()
            };
        }
        let balance_cents = balance_i
            .and_then(|i| parse_money(cell(row, Some(i))))
            .map(to_cents);
        out.rows.push(RegisterRow {
            date,
            category,
            description,
            amount_cents,
            balance_cents,
        });
    }

    finish(&mut out, dedupe);
    Ok(out)
}

/// Count/drop exact duplicates, then sort chronologically (stable for
/// same-day rows beyond the description/amount tiebreak).
fn finish(out: &mut StraightenOutput, dedupe: bool) {
    let mut seen: HashSet<(NaiveDate, String, String, i64, Option<i64>)> = HashSet::new();
    let mut kept: Vec<RegisterRow> = Vec::with_capacity(out.rows.len());
    for row in std::mem::take(&mut out.rows) {
        let key = (
            row.date,
            row.category.to_lowercase(),
            row.description.to_lowercase(),
            row.amount_cents,
            row.balance_cents,
        );
        if !seen.insert(key) {
            out.duplicates_found += 1;
            if dedupe {
                out.duplicates_dropped += 1;
                continue;
            }
        }
        kept.push(row);
    }
    kept.sort_by(|a, b| {
        a.date
            .cmp(&b.date)
            .then_with(|| {
                a.description
                    .to_lowercase()
                    .cmp(&b.description.to_lowercase())
            })
            .then_with(|| a.amount_cents.cmp(&b.amount_cents))
            .then_with(|| a.category.cmp(&b.category))
    });
    out.rows = kept;
}

/// Merge appended rows (receipt register rows) into existing rows:
/// exact duplicates across the seam drop — this is the re-run
/// double-append guard. Returns (merged, duplicates_dropped).
pub fn merge_register_rows(
    existing: Vec<RegisterRow>,
    appended: Vec<RegisterRow>,
) -> (Vec<RegisterRow>, usize) {
    let mut out = StraightenOutput {
        rows: existing.into_iter().chain(appended).collect(),
        ..Default::default()
    };
    finish(&mut out, true);
    (out.rows, out.duplicates_dropped)
}

/// Render canonical register CSV. Balance column appears only when at
/// least one row carries a balance.
pub fn render_register_rows(rows: &[RegisterRow]) -> String {
    let with_balance = rows.iter().any(|r| r.balance_cents.is_some());
    let mut s = String::from("Date,Category,Description,Amount");
    if with_balance {
        s.push_str(",Balance");
    }
    s.push('\n');
    for r in rows {
        s.push_str(&format!(
            "{},{},{},{}",
            r.date.format("%Y-%m-%d"),
            csv_escape(&r.category),
            csv_escape(&r.description),
            fmt_cents(r.amount_cents)
        ));
        if with_balance {
            s.push(',');
            if let Some(b) = r.balance_cents {
                s.push_str(&fmt_cents(b));
            }
        }
        s.push('\n');
    }
    s
}

fn render_review_csv(reviews: &[RegisterReview]) -> String {
    let mut s = String::from("Line,Reason,Raw\n");
    for r in reviews {
        s.push_str(&format!(
            "{},{},{}\n",
            r.line,
            r.reason,
            csv_escape(&r.raw.join(" | "))
        ));
    }
    s
}

// ── Confined save path (runtime uploads/ only) ────────────────────────────

fn uploads_dir() -> PathBuf {
    crate::support_watch::runtime_dir().join("uploads")
}

/// Resolve a model-supplied register name to a file inside uploads/.
/// Accepts a bare filename or the `uploads/<name>` form; rejects
/// absolute paths, traversal, subdirectories, and `artifacts/`
/// (publicly served — finance data must never land there).
pub fn resolve_register_name(path_arg: Option<&str>) -> Result<String, String> {
    let raw = path_arg.map(str::trim).filter(|s| !s.is_empty());
    let Some(raw) = raw else {
        return Ok(FINANCE_REGISTER_NAME.to_string());
    };
    if raw.contains('\0') {
        return Err("Security error: invalid register path.".to_string());
    }
    if raw.starts_with("artifacts/") || raw == "artifacts" {
        return Err(
            "Security error: finance registers never go in artifacts/ (served publicly); \
             use uploads/ on this Helix host."
                .to_string(),
        );
    }
    let name = raw.strip_prefix("uploads/").unwrap_or(raw);
    if name.is_empty()
        || name == "."
        || name == ".."
        || name.contains('/')
        || name.contains('\\')
        || Path::new(name).is_absolute()
    {
        return Err(format!(
            "Security error: '{raw}' must name a single CSV file inside uploads/."
        ));
    }
    if !name.to_lowercase().ends_with(".csv") {
        return Err(format!(
            "Security error: '{raw}' is not a .csv register file."
        ));
    }
    Ok(name.to_string())
}

fn output_name_for(source_name: &str) -> String {
    let stem = source_name
        .strip_suffix(".csv")
        .or_else(|| source_name.strip_suffix(".CSV"))
        .unwrap_or(source_name);
    if source_name == FINANCE_REGISTER_NAME || stem.ends_with("_straightened") {
        source_name.to_string()
    } else {
        format!("{stem}_straightened.csv")
    }
}

fn review_name_for(output_name: &str) -> String {
    let stem = output_name.strip_suffix(".csv").unwrap_or(output_name);
    format!("{stem}_review.csv")
}

/// Write `contents` to `uploads/<name>` atomically (tmp + rename),
/// mode 0600 on Unix. The tmp file is created inside the canonical
/// uploads dir, so a symlinked uploads/ cannot redirect the write
/// anywhere the canonicalisation did not already point.
fn write_uploads_file(name: &str, contents: &str) -> Result<PathBuf, String> {
    let dir = uploads_dir();
    std::fs::create_dir_all(&dir).map_err(|e| format!("Error creating uploads/: {e}"))?;
    let dir = dir
        .canonicalize()
        .map_err(|e| format!("Error resolving uploads/: {e}"))?;
    let tmp = dir.join(format!(".{name}.tmp-{}", std::process::id()));
    {
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let mut f = opts
            .open(&tmp)
            .map_err(|e| format!("Error writing uploads/{name}: {e}"))?;
        use std::io::Write;
        f.write_all(contents.as_bytes())
            .map_err(|e| format!("Error writing uploads/{name}: {e}"))?;
    }
    let dest = dir.join(name);
    std::fs::rename(&tmp, &dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("Error saving uploads/{name}: {e}")
    })?;
    Ok(dest)
}

fn reason_counts(reviews: &[RegisterReview]) -> String {
    let mut counts: HashMap<&str, usize> = HashMap::new();
    for r in reviews {
        *counts.entry(r.reason).or_default() += 1;
    }
    let mut list: Vec<(&str, usize)> = counts.into_iter().collect();
    list.sort();
    list.iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

// ── Model tool entry ──────────────────────────────────────────────────────

/// straighten_register_csv(path?, append_csv?, dedupe?) — local-only.
///
/// Two modes:
///   * Straighten: `path` names a CSV in uploads/ (default
///     finance_register.csv). Writes the canonical register back to
///     uploads/ (bank originals are preserved; see module docs).
///   * Append-merge: `append_csv` carries register rows (the
///     parse_receipts REGISTER block) to merge into `path` (default
///     finance_register.csv, created if missing) with exact-duplicate
///     dropping across the seam, then straighten in place.
///
/// Returns counts only. No row content is ever returned to the model.
pub fn straighten_register_csv(args: &Value) -> String {
    let name = match resolve_register_name(args.get("path").and_then(|v| v.as_str())) {
        Ok(n) => n,
        Err(e) => return e,
    };
    let append_csv = args
        .get("append_csv")
        .and_then(|v| v.as_str())
        .filter(|s| !s.trim().is_empty());
    let dedupe_arg = args.get("dedupe").and_then(|v| v.as_bool());

    let source_path = uploads_dir().join(&name);
    let existing_text = std::fs::read_to_string(&source_path).ok();

    let (rows, reviews, input_rows, duplicates_found, duplicates_dropped, output_name) =
        if let Some(append) = append_csv {
            // Merge mode: existing register (if any) + appended rows,
            // dedupe across the seam, straighten in place.
            let existing = match &existing_text {
                Some(text) => match straighten_register_text(text, true) {
                    Ok(o) => o,
                    Err(e) => return format!("Error: existing uploads/{name}: {e}"),
                },
                None => StraightenOutput::default(),
            };
            let appended = match straighten_register_text(append, true) {
                Ok(o) => o,
                Err(e) => return format!("Error: append_csv: {e}"),
            };
            let input = existing.input_rows + appended.input_rows;
            let mut reviews = existing.reviews;
            reviews.extend(appended.reviews);
            let (rows, seam_dups) = merge_register_rows(existing.rows, appended.rows);
            let dropped = existing.duplicates_dropped + appended.duplicates_dropped + seam_dups;
            let found = existing.duplicates_found + appended.duplicates_found + seam_dups;
            (rows, reviews, input, found, dropped, name.clone())
        } else {
            let Some(text) = existing_text else {
                return format!(
                    "Error: uploads/{name} not found on this Helix host. \
                     Upload the register CSV first, then straighten it."
                );
            };
            // Bank originals keep exact duplicates unless told otherwise
            // (identical same-day charges can both be real); the
            // Helix-owned finance register dedupes by default.
            let dedupe = dedupe_arg.unwrap_or(name == FINANCE_REGISTER_NAME);
            match straighten_register_text(&text, dedupe) {
                Ok(o) => (
                    o.rows,
                    o.reviews,
                    o.input_rows,
                    o.duplicates_found,
                    o.duplicates_dropped,
                    output_name_for(&name),
                ),
                Err(e) => return format!("Error: uploads/{name}: {e}"),
            }
        };

    if let Err(e) = write_uploads_file(&output_name, &render_register_rows(&rows)) {
        return e;
    }
    let mut review_note = String::new();
    if !reviews.is_empty() {
        let review_name = review_name_for(&output_name);
        match write_uploads_file(&review_name, &render_review_csv(&reviews)) {
            Ok(_) => {
                review_note = format!(
                    " Review queue: {} rows ({}) saved to uploads/{}.",
                    reviews.len(),
                    reason_counts(&reviews),
                    review_name
                );
            }
            Err(e) => return e,
        }
    }
    format!(
        "Register straightened on this Helix host: {} input rows -> {} kept, \
         {} exact duplicates found ({} dropped), {} review. \
         Saved to uploads/{} (local only, counts-only report; no rows returned).{}",
        input_rows,
        rows.len(),
        duplicates_found,
        duplicates_dropped,
        reviews.len(),
        output_name,
        review_note
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Synthetic rows only — no real finance data in tests.
    const BANK_CSV: &str = "Posted Date,Description,Classification,Debit,Credit,Balance\n\
        11/05/2026,EXAMPLE UTILITY CO,Utilities,50.00,,950.00\n\
        2026-11-01,EXAMPLE PAYROLL,Income,,1000.00,1000.00\n\
        11/03/2026,\"EXAMPLE STORE, INC\",Food &amp; Dining,25.50,,974.50\n\
        11/03/2026,\"EXAMPLE STORE, INC\",Food &amp; Dining,25.50,,974.50\n\
        not-a-date,EXAMPLE BROKEN,Other,9.99,,900.00\n\
        11/04/2026,,Other,9.99,,900.00\n";

    #[test]
    fn straightens_bank_layout_sort_sign_entities_balance() {
        let out = straighten_register_text(BANK_CSV, false).unwrap();
        assert_eq!(out.input_rows, 6);
        assert_eq!(out.rows.len(), 4);
        assert_eq!(out.reviews.len(), 2);
        // Chronological, ISO dates, debit negative, credit positive.
        assert_eq!(out.rows[0].date.to_string(), "2026-11-01");
        assert_eq!(out.rows[0].amount_cents, 100_000);
        assert_eq!(out.rows[1].amount_cents, -2_550);
        assert_eq!(out.rows[1].category, "Food & Dining");
        assert_eq!(out.rows[3].description, "EXAMPLE UTILITY CO");
        // Exact duplicate counted but kept (bank register default).
        assert_eq!(out.duplicates_found, 1);
        assert_eq!(out.duplicates_dropped, 0);
        let rendered = render_register_rows(&out.rows);
        assert!(rendered.starts_with("Date,Category,Description,Amount,Balance\n"));
        assert!(rendered.contains("2026-11-01,Income,EXAMPLE PAYROLL,1000.00,1000.00"));
        assert!(rendered.contains("-50.00,950.00"));
    }

    #[test]
    fn dedupe_drops_exact_duplicates_when_asked() {
        let out = straighten_register_text(BANK_CSV, true).unwrap();
        assert_eq!(out.rows.len(), 3);
        assert_eq!(out.duplicates_dropped, 1);
    }

    #[test]
    fn signed_amount_layout_and_money_shapes() {
        let csv = "Date,Category,Description,Amount\n\
            2026-12-02,Utilities,Example Co,\"($1,234.56)\"\n\
            12/01/2026,,Starlink,120.00-\n\
            2026-12-03,Other,Example Refund,10.00\n";
        let out = straighten_register_text(csv, true).unwrap();
        assert_eq!(out.rows.len(), 3);
        // Sorted; empty category filled from the known-vendor rule.
        assert_eq!(out.rows[0].category, "Utilities");
        assert_eq!(out.rows[0].amount_cents, -12_000);
        assert_eq!(out.rows[1].amount_cents, -123_456);
        assert_eq!(out.rows[2].amount_cents, 1_000);
        assert!(!render_register_rows(&out.rows).contains("Balance"));
    }

    #[test]
    fn ambiguous_and_bad_rows_go_to_review_never_guessed() {
        let csv = "Date,Description,Debit,Credit\n\
            2026-12-01,Both Sides,5.00,5.00\n\
            2026-12-02,No Money,,\n\
            2026-12-03,Good Row,5.00,\n";
        let out = straighten_register_text(csv, true).unwrap();
        assert_eq!(out.rows.len(), 1);
        let reasons: Vec<&str> = out.reviews.iter().map(|r| r.reason).collect();
        assert_eq!(reasons, ["ambiguous_debit_credit", "bad_amount"]);
    }

    #[test]
    fn merge_drops_seam_duplicates() {
        let existing = straighten_register_text(
            "Date,Category,Description,Amount\n2026-12-01,Other,Example A,-5.00\n",
            true,
        )
        .unwrap()
        .rows;
        let appended = straighten_register_text(
            "Date,Category,Description,Amount\n2026-12-01,Other,Example A,-5.00\n2026-12-02,Other,Example B,-7.00\n",
            true,
        )
        .unwrap()
        .rows;
        let (rows, dropped) = merge_register_rows(existing, appended);
        assert_eq!(rows.len(), 2);
        assert_eq!(dropped, 1);
    }

    #[test]
    fn save_path_confined_to_uploads() {
        assert_eq!(resolve_register_name(None).unwrap(), FINANCE_REGISTER_NAME);
        assert_eq!(
            resolve_register_name(Some("uploads/AccountHistory3.csv")).unwrap(),
            "AccountHistory3.csv"
        );
        for bad in [
            "artifacts/finance_register.csv",
            "../finance_register.csv",
            "uploads/../config.toml",
            "/home/cobble/helix/uploads/finance_register.csv",
            "sub/dir/register.csv",
            "register.txt",
            "",
        ] {
            // Empty falls back to the default register, the rest reject.
            if bad.is_empty() {
                assert_eq!(
                    resolve_register_name(Some(bad)).unwrap(),
                    FINANCE_REGISTER_NAME
                );
            } else {
                assert!(
                    resolve_register_name(Some(bad)).is_err(),
                    "must reject {bad}"
                );
            }
        }
        // Bank originals are preserved; Helix register rewrites in place.
        assert_eq!(
            output_name_for("AccountHistory3.csv"),
            "AccountHistory3_straightened.csv"
        );
        assert_eq!(
            output_name_for(FINANCE_REGISTER_NAME),
            FINANCE_REGISTER_NAME
        );
        assert_eq!(
            output_name_for("AccountHistory3_straightened.csv"),
            "AccountHistory3_straightened.csv"
        );
    }

    #[test]
    fn tool_entry_counts_only_and_writes_uploads() {
        let _tl = crate::tools::subagent_tool::test_env_lock();
        let dir = std::env::temp_dir().join(format!("helix-register-test-{}", std::process::id()));
        let uploads = dir.join("uploads");
        std::fs::create_dir_all(&uploads).unwrap();
        std::fs::write(uploads.join("AccountHistory3.csv"), BANK_CSV).unwrap();
        crate::support_watch::override_runtime_dir_for_tests(dir.clone());

        let report = straighten_register_csv(&json!({"path": "AccountHistory3.csv"}));
        // Counts only: no descriptions or amounts leak into the report.
        assert!(report.contains("6 input rows -> 4 kept"), "got: {report}");
        assert!(!report.contains("EXAMPLE"), "report leaked a row: {report}");
        assert!(!report.contains("950"), "report leaked an amount: {report}");
        // Original untouched, straightened + review beside it in uploads/.
        assert_eq!(
            std::fs::read_to_string(uploads.join("AccountHistory3.csv")).unwrap(),
            BANK_CSV
        );
        assert!(uploads.join("AccountHistory3_straightened.csv").exists());
        assert!(
            uploads
                .join("AccountHistory3_straightened_review.csv")
                .exists()
        );

        // Append-merge creates the finance register and dedupes re-runs.
        let block = "Date,Category,Description,Amount\n2026-12-01,Other,Example A,-5.00\n";
        let first = straighten_register_csv(&json!({"append_csv": block}));
        assert!(first.contains("1 kept"), "got: {first}");
        let second = straighten_register_csv(&json!({"append_csv": block}));
        assert!(
            second.contains("1 kept"),
            "re-run must not double-append: {second}"
        );
        assert!(second.contains("1 dropped"), "got: {second}");

        // artifacts/ is refused outright.
        let refused = straighten_register_csv(&json!({"path": "artifacts/x.csv"}));
        assert!(refused.contains("never go in artifacts"), "got: {refused}");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
