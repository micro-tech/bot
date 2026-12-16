//! Deterministic Gmail receipt parser (task 425.5): a Rust port of the
//! sandbox `receipt_ingest.py` rules, so the finance routine agent parses
//! receipts with code instead of hand-parsing with the model — and so it
//! works on the R630, which has no python3.
//!
//! Ingest rule — only evidence that money MOVED is a transaction:
//!   * Privacy.com "processed a payment" rows (bank debit settled)
//!   * Privacy.com refunds (positive amounts)
//!   * Stripe "Amount paid" receipts
//!   * Consumers Energy "Payment Posted"
//!   * Ferrellgas / Speedpay "Payment Confirmation"
//!     Everything else (authorizations, declines, orders, invoices, bill-ready
//!     notices, admin mail) goes to the review queue with a reason. A DECLINED
//!     charge is never a transaction. An authorization is never a transaction —
//!     it settles later as a "processed payment" row.
//!
//! Dedup: the same charge can appear twice (merchant receipt + bank
//! settlement, e.g. Grok xAI $23.46 on 2026-11-10). Candidates are deduped
//! on (vendor, amount, date) ACROSS source families; the bank-side record
//! wins. Two rows from the same family are never merged (two real charges).
//!
//! The port is pinned to the 2026-12-02 ground truth by the fixture test
//! in this file (`ground_truth_sample_matches_register`): the same 30
//! messages must produce the same 11 register rows and the same review
//! reasons as `receipt_ingest.py` did. If the Python rules change, the
//! fixture test is the tripwire — update both together.
//!
//! Failure posture: `parse_message` never panics on a single message —
//! an unparseable message becomes a review item (`unrecognized_format` or
//! `parser_error`), never a crash of the run. The tool entry likewise
//! returns an `Error: ...` string for bad input instead of panicking.

use chrono::{Datelike, NaiveDate};
use regex::Regex;
use serde_json::{Value, json};
use std::sync::OnceLock;

// ── Money / dates ─────────────────────────────────────────────────────────

/// `'$1,234.56'`, `'(45.00)'`, `'-$12.34'`, `'123.45-'` -> float or None.
/// Port of `nightly_balance.parse_money` (via `receipt_ingest.parse_money`).
pub fn parse_money(raw: &str) -> Option<f64> {
    let mut s = raw.trim().to_string();
    if s.is_empty() {
        return None;
    }
    let mut neg = false;
    if s.starts_with('(') && s.ends_with(')') {
        neg = true;
        s = s[1..s.len() - 1].to_string();
    }
    if s.ends_with('-') {
        neg = true;
        s.pop();
    }
    let cleaned: String = s
        .chars()
        .filter(|c| c.is_ascii_digit() || *c == '.' || *c == '-' || *c == '(' || *c == ')')
        .collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == "-" {
        return None;
    }
    let v: f64 = cleaned.parse().ok()?;
    Some(if neg { -v } else { v })
}

/// Round to cents, like Python's `round(amount, 2)` on the register rows.
fn round_cents(v: f64) -> f64 {
    (v * 100.0).round() / 100.0
}

const MONTHS_FULL: [&str; 12] = [
    "January",
    "February",
    "March",
    "April",
    "May",
    "June",
    "July",
    "August",
    "September",
    "October",
    "November",
    "December",
];
const MONTHS_ABBR: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// `'November 10, 2026'`, `'11/04/2026'`, `'December 14th, 2026'` -> date.
/// Port of `receipt_ingest.parse_date` (which defers to
/// `nightly_balance.parse_date` first, then its own format list).
pub fn parse_date(raw: &str) -> Option<NaiveDate> {
    let raw_owned;
    let raw = if raw.len() > 3 && raw.as_bytes().get(3) == Some(&b' ') {
        let full = match &raw[..3] {
            "Jan" => "January",
            "Feb" => "February",
            "Mar" => "March",
            "Apr" => "April",
            "Jun" => "June",
            "Jul" => "July",
            "Aug" => "August",
            "Sep" => "September",
            "Oct" => "October",
            "Nov" => "November",
            "Dec" => "December",
            _ => "",
        };
        if full.is_empty() {
            raw
        } else {
            raw_owned = format!("{}{}", full, &raw[3..]);
            &raw_owned
        }
    } else {
        raw
    };
    let mut s = raw.trim().to_string();
    if s.is_empty() {
        return None;
    }
    // Strip ordinal suffixes: "December 14th, 2026" -> "December 14, 2026".
    if let Some(caps) = res().ordinal.captures(&s) {
        let whole = caps.get(0)?.as_str().to_string();
        let digits = caps[1].to_string();
        s = s.replacen(&whole, &digits, 1);
    }
    // Normalize full month names to abbreviations so `%b` parses them
    // (Python's %b accepts full names; chrono's does not reliably).
    for (full, abbr) in MONTHS_FULL.iter().zip(MONTHS_ABBR.iter()) {
        if s.contains(full) {
            s = s.replacen(full, abbr, 1);
            break;
        }
    }
    // Two-digit years pivot like Python's %y (00-68 -> 2000s, 69-99 ->
    // 1900s). chrono's %y parses them literally as years 0-99, so handle
    // the m/d/yy shape explicitly before the format loop.
    if let Ok(d) = NaiveDate::parse_from_str(&s, "%m/%d/%y") {
        let y = d.year();
        if (0..100).contains(&y) {
            let pivoted = if y <= 68 { 2000 + y } else { 1900 + y };
            if let Some(fixed) = NaiveDate::from_ymd_opt(pivoted, d.month(), d.day()) {
                return Some(fixed);
            }
        }
        return Some(d);
    }
    for fmt in [
        "%Y-%m-%d",
        "%m/%d/%Y",
        "%Y/%m/%d",
        "%d-%b-%Y",
        "%b %d, %Y",
        "%m-%d-%Y",
    ] {
        if let Ok(d) = NaiveDate::parse_from_str(&s, fmt) {
            return Some(d);
        }
    }
    // Prefix fallback: "2026-11-10T..." still yields the date part.
    if let Some(caps) = res().iso_prefix.captures(&s) {
        let y: i32 = caps[1].parse().ok()?;
        let m: u32 = caps[2].parse().ok()?;
        let d: u32 = caps[3].parse().ok()?;
        return NaiveDate::from_ymd_opt(y, m, d);
    }
    None
}

/// `'November 6'` + message date -> date (handles the Dec/Jan boundary).
/// Port of `receipt_ingest.month_day_to_date`.
pub fn month_day_to_date(text: &str, msg_date: NaiveDate) -> Option<NaiveDate> {
    let caps = res().month_day.captures(text.trim())?;
    let month_name = &caps[1];
    let day: u32 = caps[2].parse().ok()?;
    let month = MONTHS_FULL.iter().position(|m| m == &month_name)? as u32 + 1;
    let mut year = msg_date.year();
    if month_name == "December" && msg_date.month() == 1 {
        year -= 1;
    } else if month_name == "January" && msg_date.month() == 12 {
        year += 1;
    }
    NaiveDate::from_ymd_opt(year, month, day)
}

// ── Vendors ─────────────────────────────────────────────────────────────────

// (substring to match in the raw merchant string, canonical vendor, category)
// Categories are the 10 in Financial_Tracker.xlsx. Unknown vendors ingest
// as Uncategorized + a flag.
const VENDOR_TABLE: &[(&str, &str, &str)] = &[
    ("STARLINK", "Starlink", "Utilities"),
    ("VERIZON", "Verizon", "Utilities"),
    ("CONSUMERS", "Consumers Energy", "Utilities"),
    ("FERRELLGAS", "Ferrellgas", "Utilities"),
    ("GROK", "Grok xAI", "Subscriptions"),
    ("SPACEXSI", "SpaceXSI", "Other"),
    ("AMAZON", "Amazon", "Shopping"),
    ("RESSUPPLY", "RESsupply", "Housing"),
    ("SUN SUPPLY", "Sun Supply PV", "Housing"),
    ("ZED", "Zed Industries", "Subscriptions"),
    ("ESURANCE", "Esurance", "Transport"),
    ("OSCODAHERALD", "Oscoda County Herald", "Subscriptions"),
    ("X CORP", "X Corp", "Subscriptions"),
    ("PRIVACY", "Privacy.com", "Other"),
];

/// Source-family priority for dedup: bank-side evidence wins over a
/// merchant receipt for the same charge.
fn family_priority(family: &str) -> u32 {
    match family {
        "privacy_settled" | "consumers_posted" | "ferrellgas_confirmed" | "privacy_refund" => 0,
        "stripe_receipt" => 1,
        _ => 9,
    }
}

/// -> (canonical vendor, category, known).
pub fn categorize(raw_vendor: &str) -> (String, String, bool) {
    let mut up = raw_vendor.to_uppercase();
    up = res().in_prefix.replace(&up, "").into_owned();
    up = res().ws_collapse.replace_all(&up, " ").trim().to_string();
    for (sub, vendor, cat) in VENDOR_TABLE {
        if up.contains(sub) {
            return (vendor.to_string(), cat.to_string(), true);
        }
    }
    let mut clean = raw_vendor.trim().to_string();
    clean = res().in_prefix_ci.replace(&clean, "").into_owned();
    clean = res().inc_suffix.replace(&clean, "").into_owned();
    clean = clean.trim().to_string();
    if clean.is_empty() {
        clean = "Unknown".to_string();
    }
    (clean, "Uncategorized".to_string(), false)
}

// ── Regexes ─────────────────────────────────────────────────────────────────

struct Res {
    ordinal: Regex,
    iso_prefix: Regex,
    month_day: Regex,
    ws_collapse: Regex,
    in_prefix: Regex,
    in_prefix_ci: Regex,
    inc_suffix: Regex,
    auth: Regex,
    decline: Regex,
    refund: Regex,
    stripe_receipt: Regex,
    stripe_paid: Regex,
    stripe_date: Regex,
    consumers_posted: Regex,
    consumers_conf: Regex,
    consumers_due: Regex,
    consumers_due_date: Regex,
    ferrellgas_amt: Regex,
    ferrellgas_date: Regex,
    ferrellgas_conf: Regex,
    spacexsi_amt: Regex,
    spacexsi_date: Regex,
    spacexsi_period: Regex,
    res_order_no: Regex,
    res_order_date: Regex,
    res_item: Regex,
    res_track: Regex,
    settled_total: Regex,
    bill_ready: Regex,
}

fn res() -> &'static Res {
    static RES: OnceLock<Res> = OnceLock::new();
    RES.get_or_init(|| Res {
        ordinal: Regex::new(r"(\d+)(st|nd|rd|th)\b").unwrap(),
        iso_prefix: Regex::new(r"^(\d{4})-(\d{2})-(\d{2})").unwrap(),
        month_day: Regex::new(
            r"^(January|February|March|April|May|June|July|August|September|October|November|December) (\d{1,2})$",
        )
        .unwrap(),
        ws_collapse: Regex::new(r"\s+").unwrap(),
        in_prefix: Regex::new(r"^IN\s*\*\s*").unwrap(),
        in_prefix_ci: Regex::new(r"(?i)^IN\s*\*\s*").unwrap(),
        inc_suffix: Regex::new(r"(?i),?\s*INC\.?$").unwrap(),
        auth: Regex::new(r"\$([0-9,]+\.[0-9]{2}) was authorized at (.+?) on your").unwrap(),
        decline: Regex::new(r"\$([0-9,]+\.[0-9]{2}) charge at (.+?) was declined on your")
            .unwrap(),
        refund: Regex::new(r"\$([0-9,]+\.[0-9]{2}) was refunded by (.+?) on your").unwrap(),
        stripe_receipt: Regex::new(r"(?i)receipt from (.+?)(?:\s*\[#([^\]]+)\]|\s*$|\s*\n)").unwrap(),
        stripe_paid: Regex::new(r"(?i)(?:amount paid|total paid|paid)\s*:?\s*(?:USD\s*)?\$([0-9,]+\.[0-9]{2})").unwrap(),
        stripe_date: Regex::new(r"(?i)date paid\s*:?\s+([A-Z][a-z]{2,8}\.? \d{1,2}, \d{4}|\d{4}-\d{2}-\d{2})").unwrap(),
        consumers_posted: Regex::new(
            r"in the amount of \$([0-9,]+\.[0-9]{2}) has been applied on ([A-Z][a-z]+ \d{1,2}, \d{4})",
        )
        .unwrap(),
        consumers_conf: Regex::new(r"(?i)confirmation number is: (\d+)").unwrap(),
        consumers_due: Regex::new(r"Amount Due\s*\$([0-9,]+\.[0-9]{2})").unwrap(),
        consumers_due_date: Regex::new(r"Due Date:\s*([A-Z][a-z]+ \d{1,2}(?:st|nd|rd|th)?, \d{4})")
            .unwrap(),
        ferrellgas_amt: Regex::new(r"Payment Amount:\s*\$([0-9,]+\.[0-9]{2})").unwrap(),
        ferrellgas_date: Regex::new(r"Scheduled Payment Date:\s*(\d{2}/\d{2}/\d{4})").unwrap(),
        ferrellgas_conf: Regex::new(r"Confirmation Number:\s*(\d+)").unwrap(),
        spacexsi_amt: Regex::new(r"Total usage amount for the period:\s*([0-9,]+\.[0-9]{2}) USD")
            .unwrap(),
        spacexsi_date: Regex::new(r"Invoice date:\s*([A-Z][a-z]+ \d{2}, \d{4})").unwrap(),
        spacexsi_period: Regex::new(r"Period:\s*(\d{2}/\d{4})").unwrap(),
        res_order_no: Regex::new(r"Order Number:\s*(\d+)").unwrap(),
        res_order_date: Regex::new(r"Order Date:\s*(\d{1,2}/\d{2}/\d{2})").unwrap(),
        res_item: Regex::new(r"(\d+) x \$([0-9,]+\.[0-9]{2})").unwrap(),
        res_track: Regex::new(r"Tracking Number\(s\):\s*(\d+)").unwrap(),
        settled_total: Regex::new(r"Amount paid to Privacy\.com:").unwrap(),
        bill_ready: Regex::new(r"(?i)bill( is)? ready").unwrap(),
    })
}

// ── Types ───────────────────────────────────────────────────────────────────

/// One ingested register row. `amount` is signed: expenses negative,
/// refunds positive.
#[derive(Debug, Clone, PartialEq)]
pub struct ReceiptRow {
    pub date: NaiveDate,
    pub vendor: String,
    pub category: String,
    pub description: String,
    pub amount: f64,
    pub family: &'static str,
    pub message_id: String,
    pub known_vendor: bool,
    pub raw_vendor: String,
}

impl ReceiptRow {
    /// One register line: `Date,Category,Description,Amount` (ISO date,
    /// amount with exactly two decimals).
    pub fn to_csv(&self) -> String {
        format!(
            "{},{},{},{:.2}",
            self.date.format("%Y-%m-%d"),
            csv_escape(&self.category),
            csv_escape(&self.description),
            self.amount
        )
    }
}

/// Minimal CSV quoting: quote fields containing a comma, quote, or newline.
pub(crate) fn csv_escape(field: &str) -> String {
    if field.contains(',') || field.contains('"') || field.contains('\n') {
        format!("\"{}\"", field.replace('"', "\"\""))
    } else {
        field.to_string()
    }
}

/// One review-queue item: a message that was NOT ingested, with the reason.
#[derive(Debug, Clone)]
pub struct ReviewItem {
    pub message_id: String,
    pub subject: String,
    pub from: String,
    pub date: String,
    pub reason: String,
    pub detail: Value,
    pub attachments: Vec<String>,
}

/// The full result of parsing a batch of messages.
#[derive(Debug, Default)]
pub struct ParseOutput {
    pub rows: Vec<ReceiptRow>,
    pub reviews: Vec<ReviewItem>,
    /// Ingested-but-uncategorized flags (unknown vendor — needs a rule).
    pub flags: Vec<Value>,
}

// ── Message helpers ─────────────────────────────────────────────────────────

fn sender(msg: &Value) -> String {
    match msg.get("from") {
        Some(Value::Object(f)) => f
            .get("email")
            .and_then(|e| e.as_str())
            .unwrap_or("")
            .to_string(),
        Some(Value::String(f)) => {
            if let Some(start) = f.find('<')
                && let Some(end) = f.find('>')
                && end > start
            {
                return f[start + 1..end].to_string();
            }
            f.clone()
        }
        _ => String::new(),
    }
}

fn msg_date(msg: &Value) -> NaiveDate {
    let local = msg
        .get("message_sent_at")
        .and_then(|m| m.get("user_local"))
        .and_then(|s| s.as_str())
        .unwrap_or("");
    if let Some(d) = parse_date(&local[..local.len().min(10)]) {
        return d;
    }
    if let Some(d) = msg
        .get("date")
        .and_then(|d| d.as_str())
        .and_then(parse_date)
    {
        return d;
    }
    chrono::Local::now().date_naive()
}

fn attachments(msg: &Value) -> Vec<String> {
    msg.get("attachments")
        .and_then(|a| a.as_array())
        .map(|arr| {
            arr.iter()
                .map(|a| {
                    a.get("filename")
                        .and_then(|f| f.as_str())
                        .map(|f| f.to_string())
                        .unwrap_or_else(|| "?".to_string())
                })
                .collect()
        })
        .unwrap_or_default()
}

fn review(msg: &Value, reason: &str, detail: Value) -> ReviewItem {
    ReviewItem {
        message_id: msg
            .get("id")
            .and_then(|i| i.as_str())
            .unwrap_or("")
            .to_string(),
        subject: msg
            .get("subject")
            .and_then(|s| s.as_str())
            .unwrap_or("")
            .to_string(),
        from: sender(msg),
        date: msg_date(msg).format("%Y-%m-%d").to_string(),
        reason: reason.to_string(),
        detail,
        attachments: attachments(msg),
    }
}

/// HTML mail renders non-breaking / hair spaces that break literal regexes
/// (e.g. Privacy declines have `charge at\xa0IN *SUN ...`). Collapse each
/// run of them to a single space, exactly like the Python port.
fn normalize_ws(body: &str) -> String {
    let mut out = String::with_capacity(body.len());
    let mut in_run = false;
    for c in body.chars() {
        let odd = c == '\u{a0}' || ('\u{2000}'..='\u{200b}').contains(&c) || c == '\u{202f}';
        if odd {
            if !in_run {
                out.push(' ');
                in_run = true;
            }
        } else {
            out.push(c);
            in_run = false;
        }
    }
    out
}

fn row(
    msg: &Value,
    txn_date: NaiveDate,
    raw_vendor: &str,
    description: String,
    amount: f64,
    family: &'static str,
) -> ReceiptRow {
    let (vendor, cat, known) = categorize(raw_vendor);
    ReceiptRow {
        date: txn_date,
        vendor,
        category: cat,
        description,
        amount: round_cents(amount),
        family,
        message_id: msg
            .get("id")
            .and_then(|i| i.as_str())
            .unwrap_or("")
            .to_string(),
        known_vendor: known,
        raw_vendor: raw_vendor.to_string(),
    }
}

// ── Per-family parsers ──────────────────────────────────────────────────────
// Each returns (rows, review_or_None), mirroring the Python parsers.

fn parse_privacy(
    msg: &Value,
    body: &str,
    msg_date: NaiveDate,
) -> (Vec<ReceiptRow>, Option<ReviewItem>) {
    let subj = msg.get("subject").and_then(|s| s.as_str()).unwrap_or("");
    if subj == "Transaction notification" {
        let Some(caps) = res().auth.captures(body) else {
            return (
                vec![],
                Some(review(
                    msg,
                    "unrecognized_format",
                    json!({"note": "auth mail without amount/vendor"}),
                )),
            );
        };
        let amt = parse_money(&caps[1]);
        return (
            vec![],
            Some(review(
                msg,
                "authorization_pending",
                json!({
                    "amount": amt.map(|a| -a),
                    "vendor": categorize(&caps[2]).0,
                    "raw_vendor": caps[2].trim(),
                    "note": "authorization only; settles later as a 'processed a payment' row -- never ingested as-is",
                }),
            )),
        );
    }
    if subj == "Transaction decline notification" {
        // The full decline sentence is the reason (keeps the 'because').
        let mut sentence = String::new();
        for line in body.lines() {
            if line.contains("was declined") {
                sentence = line.trim().trim_matches('|').trim().to_string();
                break;
            }
        }
        let Some(caps) = res().decline.captures(body) else {
            return (
                vec![],
                Some(review(
                    msg,
                    "declined",
                    json!({"note": if sentence.is_empty() { "unparseable decline".to_string() } else { sentence }}),
                )),
            );
        };
        let amt = parse_money(&caps[1]);
        return (
            vec![],
            Some(review(
                msg,
                "declined",
                json!({
                    "amount": amt.map(|a| -a),
                    "vendor": categorize(&caps[2]).0,
                    "raw_vendor": caps[2].trim(),
                    "decline_reason": sentence,
                }),
            )),
        );
    }
    if subj.starts_with("We just processed a payment")
        || subj.to_lowercase().contains("summary")
        || body.contains("Amount paid to Privacy.com")
    {
        return parse_privacy_settled(msg, body, msg_date);
    }
    if subj.starts_with("Woo! You've got a refund") {
        let Some(caps) = res().refund.captures(body) else {
            return (
                vec![],
                Some(review(
                    msg,
                    "unrecognized_format",
                    json!({"note": "refund mail without amount/vendor"}),
                )),
            );
        };
        let amt = parse_money(&caps[1]).unwrap_or(0.0);
        let raw = caps[2].trim();
        let r = row(
            msg,
            msg_date,
            raw,
            format!("{} refund (Privacy)", categorize(raw).0),
            amt.abs(),
            "privacy_refund",
        );
        return (vec![r], None);
    }
    (
        vec![],
        Some(review(
            msg,
            "not_a_transaction",
            json!({"note": "Privacy admin mail (e.g. card expiry)"}),
        )),
    )
}

fn parse_privacy_settled(
    msg: &Value,
    body: &str,
    msg_date: NaiveDate,
) -> (Vec<ReceiptRow>, Option<ReviewItem>) {
    // One row per (month-day, merchant, card, amount) block; the
    // 'Amount paid to Privacy.com' total is a checksum.
    let mut lines: Vec<&str> = Vec::new();
    for ln in body.lines() {
        let s = ln.trim();
        if s.is_empty() {
            continue;
        }
        if s.trim_matches(|c| c == '|' || c == ' ').is_empty() {
            continue;
        }
        lines.push(s);
    }
    let mut rows: Vec<ReceiptRow> = Vec::new();
    let mut i = 0usize;
    while i < lines.len() {
        if res().month_day.is_match(lines[i]) {
            if i + 3 >= lines.len() {
                return (
                    vec![],
                    Some(review(
                        msg,
                        "settlement_total_mismatch",
                        json!({"note": format!("settled row truncated at line {}", i)}),
                    )),
                );
            }
            let txn_date = month_day_to_date(lines[i], msg_date);
            let merchant = lines[i + 1];
            let amt = parse_money(lines[i + 3]);
            if txn_date.is_none() || amt.is_none() || !lines[i + 3].contains('$') {
                return (
                    vec![],
                    Some(review(
                        msg,
                        "settlement_total_mismatch",
                        json!({"note": format!("unparseable settled row near '{}'", lines[i])}),
                    )),
                );
            }
            // Register sign: charge (positive in the email) is an expense
            // (negative); a negative amount in the email is a refund.
            rows.push(row(
                msg,
                txn_date.unwrap(),
                merchant,
                format!("{} (Privacy settled)", merchant),
                -amt.unwrap(),
                "privacy_settled",
            ));
            i += 4;
        } else {
            i += 1;
        }
    }
    if rows.is_empty() {
        // Summary variant: "Nov 25  GROK XAI  $23.46" inline rows.
        let inline =
            Regex::new(r"(?m)^([A-Z][a-z]{2,8} \d{1,2})\s{2,}(.+?)\s{2,}\$([0-9,]+\.[0-9]{2})$")
                .unwrap();
        for c in inline.captures_iter(body) {
            if let (Some(d), Some(a)) = (
                month_day_to_date(&c[1], msg_date)
                    .or_else(|| parse_date(&format!("{} {}", &c[1], msg_date.format("%Y")))),
                parse_money(&c[3]),
            ) {
                rows.push(row(
                    msg,
                    d,
                    c[2].trim(),
                    format!("{} (Privacy settled)", c[2].trim()),
                    -a,
                    "privacy_settled",
                ));
            }
        }
    }
    if rows.is_empty() {
        return (
            vec![],
            Some(review(
                msg,
                "unrecognized_format",
                json!({"note": "settled mail with no row blocks"}),
            )),
        );
    }
    let mut total: Option<f64> = None;
    for (j, ln) in lines.iter().enumerate() {
        if res().settled_total.is_match(ln) {
            for line in &lines[(j + 1)..(j + 3).min(lines.len())] {
                if line.contains('$') {
                    total = parse_money(line);
                    break;
                }
            }
            break;
        }
    }
    let Some(total) = total else {
        return (
            vec![],
            Some(review(
                msg,
                "settlement_total_mismatch",
                json!({"note": "no 'Amount paid to Privacy.com' total"}),
            )),
        );
    };
    let sum: f64 = rows.iter().map(|r| r.amount).sum();
    if (sum + total).abs() > 0.01 {
        return (
            vec![],
            Some(review(
                msg,
                "settlement_total_mismatch",
                json!({"note": format!("row sum {:.2} != total {:.2}", -sum, total)}),
            )),
        );
    }
    (rows, None)
}

fn parse_stripe(
    msg: &Value,
    body: &str,
    msg_date: NaiveDate,
) -> (Vec<ReceiptRow>, Option<ReviewItem>) {
    let m = res().stripe_receipt.captures(body);
    let paid = res().stripe_paid.captures(body);
    let when = res().stripe_date.captures(body);
    let subj = msg.get("subject").and_then(|s| s.as_str()).unwrap_or("");
    let subj_vendor = res().stripe_receipt.captures(subj);
    let m = m.or(subj_vendor);
    let (Some(m), Some(paid)) = (m, paid) else {
        return (
            vec![],
            Some(review(
                msg,
                "unrecognized_format",
                json!({"note": "Stripe receipt missing vendor/amount/date"}),
            )),
        );
    };
    let txn_date = when.and_then(|w| parse_date(&w[1])).unwrap_or(msg_date);
    let amt = parse_money(&paid[1]).unwrap_or(0.0);
    let raw = m[1].trim();
    let r = row(
        msg,
        txn_date,
        raw,
        match m.get(2) {
            Some(n) => format!("{} receipt #{}", categorize(raw).0, n.as_str()),
            None => format!("{} receipt", categorize(raw).0),
        },
        -amt.abs(),
        "stripe_receipt",
    );
    (vec![r], None)
}

fn parse_consumers(
    msg: &Value,
    body: &str,
    msg_date: NaiveDate,
) -> (Vec<ReceiptRow>, Option<ReviewItem>) {
    let subj = msg.get("subject").and_then(|s| s.as_str()).unwrap_or("");
    if subj.contains("Payment Posted") {
        let Some(m) = res().consumers_posted.captures(body) else {
            return (
                vec![],
                Some(review(
                    msg,
                    "unrecognized_format",
                    json!({"note": "Payment Posted without amount/date"}),
                )),
            );
        };
        let txn_date = parse_date(&m[2]).unwrap_or(msg_date);
        let amt = parse_money(&m[1]).unwrap_or(0.0);
        let conf = res().consumers_conf.captures(body);
        let r = row(
            msg,
            txn_date,
            "Consumers Energy",
            format!(
                "Consumers Energy payment{}",
                conf.map(|c| format!(" conf {}", &c[1])).unwrap_or_default()
            ),
            -amt.abs(),
            "consumers_posted",
        );
        return (vec![r], None);
    }
    if subj.contains("Bill Ready") {
        let amt_m = res().consumers_due.captures(body);
        let due_m = res().consumers_due_date.captures(body);
        return (
            vec![],
            Some(review(
                msg,
                "bill_not_yet_paid",
                json!({
                    "amount": amt_m.and_then(|c| parse_money(&c[1]).map(|a| -a)),
                    "due_date": due_m.and_then(|c| parse_date(&c[1]).map(|d| d.format("%Y-%m-%d").to_string())),
                    "note": "bill issued, not yet paid -- will ingest when the payment posts",
                }),
            )),
        );
    }
    (
        vec![],
        Some(review(
            msg,
            "unrecognized_format",
            json!({"note": "unrecognized Consumers Energy mail"}),
        )),
    )
}

fn parse_ferrellgas(
    msg: &Value,
    body: &str,
    msg_date: NaiveDate,
) -> (Vec<ReceiptRow>, Option<ReviewItem>) {
    let amt_m = res().ferrellgas_amt.captures(body);
    let date_m = res().ferrellgas_date.captures(body);
    let (Some(amt_m), Some(date_m)) = (amt_m, date_m) else {
        return (
            vec![],
            Some(review(
                msg,
                "unrecognized_format",
                json!({"note": "Ferrellgas confirmation without amount/date"}),
            )),
        );
    };
    let txn_date = parse_date(&date_m[1]).unwrap_or(msg_date);
    let amt = parse_money(&amt_m[1]).unwrap_or(0.0);
    let conf = res().ferrellgas_conf.captures(body);
    let r = row(
        msg,
        txn_date,
        "Ferrellgas",
        format!(
            "Ferrellgas payment{}",
            conf.map(|c| format!(" conf {}", &c[1])).unwrap_or_default()
        ),
        -amt.abs(),
        "ferrellgas_confirmed",
    );
    (vec![r], None)
}

fn parse_ressupply(
    msg: &Value,
    body: &str,
    _msg_date: NaiveDate,
) -> (Vec<ReceiptRow>, Option<ReviewItem>) {
    let subj = msg.get("subject").and_then(|s| s.as_str()).unwrap_or("");
    if subj.contains("Tracking") {
        let tr = res().res_track.captures(body);
        return (
            vec![],
            Some(review(
                msg,
                "order_shipped_charge_pending",
                json!({
                    "tracking": tr.map(|c| c[1].to_string()),
                    "note": "order shipped; the charge settles separately via the payment card -- no amount in the body, invoice is the attached PDF (no OCR yet)",
                }),
            )),
        );
    }
    if subj.contains("Order") {
        let no = res().res_order_no.captures(body);
        let when = res().res_order_date.captures(body);
        let total: f64 = res()
            .res_item
            .captures_iter(body)
            .map(|c| {
                let q: f64 = c[1].parse().unwrap_or(0.0);
                q * parse_money(&c[2]).unwrap_or(0.0)
            })
            .sum();
        return (
            vec![],
            Some(review(
                msg,
                "order_not_charged",
                json!({
                    "order": no.map(|c| c[1].to_string()),
                    "order_date": when.and_then(|c| parse_date(&c[1]).map(|d| d.format("%Y-%m-%d").to_string())),
                    "amount": if total != 0.0 { Some(-round_cents(total)) } else { None },
                    "note": "order placed, card only authorized -- not charged until it ships",
                }),
            )),
        );
    }
    (
        vec![],
        Some(review(
            msg,
            "unrecognized_format",
            json!({"note": "unrecognized RESsupply mail"}),
        )),
    )
}

fn parse_spacexsi(
    msg: &Value,
    body: &str,
    _msg_date: NaiveDate,
) -> (Vec<ReceiptRow>, Option<ReviewItem>) {
    let amt_m = res().spacexsi_amt.captures(body);
    let date_m = res().spacexsi_date.captures(body);
    let per_m = res().spacexsi_period.captures(body);
    (
        vec![],
        Some(review(
            msg,
            "invoice_not_yet_charged",
            json!({
                "amount": amt_m.and_then(|c| parse_money(&c[1]).map(|a| -a)),
                "invoice_date": date_m.and_then(|c| parse_date(&c[1]).map(|d| d.format("%Y-%m-%d").to_string())),
                "period": per_m.map(|c| c[1].to_string()),
                "note": "invoice for usage; 'will be charged' -- the charge posts separately (Stripe receipt / Privacy settled)",
            }),
        )),
    )
}

/// Parse one Gmail message. -> (rows, review_or_None). Never panics on a
/// single message: an unparseable message becomes a review item.
pub fn parse_message(msg: &Value) -> (Vec<ReceiptRow>, Option<ReviewItem>) {
    let body = normalize_ws(msg.get("body_text").and_then(|b| b.as_str()).unwrap_or(""));
    let sender = sender(msg);
    let subj = msg.get("subject").and_then(|s| s.as_str()).unwrap_or("");
    let msg_date = msg_date(msg);
    if sender.contains("privacy.com") {
        return parse_privacy(msg, &body, msg_date);
    }
    if (sender.contains("stripe.com") || body.to_lowercase().contains("receipt from"))
        && subj.to_lowercase().contains("receipt")
    {
        return parse_stripe(msg, &body, msg_date);
    }
    if sender == "noreply@alerts.consumersenergy.com" {
        return parse_consumers(msg, &body, msg_date);
    }
    if sender == "noreply@speedpay.com" {
        return parse_ferrellgas(msg, &body, msg_date);
    }
    if sender == "noreply@ressupply.com" {
        return parse_ressupply(msg, &body, msg_date);
    }
    if sender == "noreply@x.ai" {
        return parse_spacexsi(msg, &body, msg_date);
    }
    if res().bill_ready.is_match(subj) {
        return (
            vec![],
            Some(review(
                msg,
                "bill_portal_only",
                json!({"note": "bill-ready notice with no amount in the body; amount lives in the vendor portal"}),
            )),
        );
    }
    if !body.is_empty() && !body.contains('$') && attachments(msg).is_empty() {
        return (
            vec![],
            Some(review(
                msg,
                "not_a_transaction",
                json!({"note": "no amount in body, no attachments"}),
            )),
        );
    }
    (
        vec![],
        Some(review(
            msg,
            "unrecognized_format",
            json!({"note": format!("no parser for sender {} / subject {:?}", sender, subj)}),
        )),
    )
}

// ── Dedup + full pipeline ───────────────────────────────────────────────────

/// Drop cross-family duplicates of the same charge (merchant receipt vs
/// bank settlement). Returns (kept, duplicates as (dropped, kept)).
pub fn dedup(rows: Vec<ReceiptRow>) -> (Vec<ReceiptRow>, Vec<(ReceiptRow, ReceiptRow)>) {
    let mut ordered = rows;
    ordered.sort_by(|a, b| {
        family_priority(a.family)
            .cmp(&family_priority(b.family))
            .then(a.date.cmp(&b.date))
            .then(a.message_id.cmp(&b.message_id))
    });
    let mut kept: Vec<ReceiptRow> = Vec::new();
    let mut dups: Vec<(ReceiptRow, ReceiptRow)> = Vec::new();
    for r in ordered {
        let clash = kept.iter().find(|k| {
            k.vendor == r.vendor && k.amount == r.amount && k.date == r.date && k.family != r.family
        });
        match clash {
            Some(k) => dups.push((r, k.clone())),
            None => kept.push(r),
        }
    }
    (kept, dups)
}

/// Parse a batch of messages: rows + review queue + flags. Mirrors the
/// `receipt_ingest.py` main loop (dedup, duplicate_of reviews, the
/// authorization-settled post-pass, uncategorized flags, chronological sort).
pub fn parse_messages(messages: &[Value]) -> ParseOutput {
    let mut rows: Vec<ReceiptRow> = Vec::new();
    let mut reviews: Vec<ReviewItem> = Vec::new();
    for msg in messages {
        let (msg_rows, review) = parse_message(msg);
        rows.extend(msg_rows);
        if let Some(review) = review {
            reviews.push(review);
        }
    }
    let (mut kept, dups) = dedup(rows);
    for (dup_row, kept_row) in dups {
        reviews.push(ReviewItem {
            message_id: dup_row.message_id.clone(),
            subject: String::new(),
            from: String::new(),
            date: dup_row.date.format("%Y-%m-%d").to_string(),
            reason: "duplicate_of".to_string(),
            detail: json!({
                "amount": dup_row.amount,
                "vendor": dup_row.vendor,
                "kept_message_id": kept_row.message_id,
                "note": format!("same charge already ingested from {} ({})", kept_row.family, kept_row.message_id),
            }),
            attachments: vec![],
        });
    }
    // Auths whose charge has settled are info, not pending.
    for rev in reviews.iter_mut() {
        if rev.reason != "authorization_pending" {
            continue;
        }
        let amt = rev.detail.get("amount").and_then(|a| a.as_f64());
        let vendor = rev
            .detail
            .get("vendor")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let d = parse_date(&rev.date);
        let mut matched: Option<&ReceiptRow> = None;
        for r in kept.iter() {
            if r.vendor == vendor && Some(r.amount) == amt {
                let delta = match d {
                    Some(d) => (r.date - d).num_days().abs(),
                    None => 99,
                };
                if delta <= 2 {
                    matched = Some(r);
                    break;
                }
            }
        }
        if let Some(m) = matched {
            let settled_id = m.message_id.clone();
            rev.reason = "authorization_settled".to_string();
            if let Some(detail) = rev.detail.as_object_mut() {
                detail.insert(
                    "settled_message_id".to_string(),
                    Value::String(settled_id.clone()),
                );
                detail.insert(
                    "note".to_string(),
                    Value::String(format!(
                        "charge settled as {}; authorization kept for the record only",
                        settled_id
                    )),
                );
            }
        }
    }
    let mut flags: Vec<Value> = Vec::new();
    for r in kept.iter() {
        if !r.known_vendor {
            flags.push(json!({
                "message_id": r.message_id,
                "reason": "ingested_uncategorized",
                "detail": {
                    "date": r.date.format("%Y-%m-%d").to_string(),
                    "vendor": r.vendor,
                    "raw_vendor": r.raw_vendor,
                    "amount": r.amount,
                    "note": "settled transaction ingested as Uncategorized -- add a vendor rule",
                },
            }));
        }
    }
    kept.sort_by(|a, b| a.date.cmp(&b.date).then(a.vendor.cmp(&b.vendor)));
    ParseOutput {
        rows: kept,
        reviews,
        flags,
    }
}

/// Render the register as CSV text (header + one line per row), the same
/// shape `receipt_ingest.py` writes to `receipts_register_<tag>.csv`.
pub fn render_register_csv(rows: &[ReceiptRow]) -> String {
    let mut out = String::from("Date,Category,Description,Amount\n");
    for r in rows {
        out.push_str(&r.to_csv());
        out.push('\n');
    }
    out
}

// ── Model tool entry ────────────────────────────────────────────────────────

/// parse_receipts(messages | messages_json) — task 425.5.
///
/// Deterministically parse Gmail receipt messages (the `+read` export
/// shape: id, subject, from, body_text, message_sent_at, attachments)
/// into register rows + a review queue, using the ported
/// `receipt_ingest.py` rules. The agent calls this ONCE per batch with the
/// messages it already read via gmail_search/gmail_read — it must not
/// hand-parse amounts or vendors itself. Returns a text report: summary
/// counts, the register CSV block, and the review list.
pub fn parse_receipts(args: &Value) -> String {
    let messages: Vec<Value> = match args.get("messages") {
        Some(Value::Array(arr)) => arr.clone(),
        _ => match args.get("messages_json").and_then(|v| v.as_str()) {
            Some(text) => match serde_json::from_str::<Value>(text) {
                Ok(Value::Array(arr)) => arr,
                Ok(Value::Object(_)) => {
                    return "Error: 'messages_json' must hold a JSON array of messages."
                        .to_string();
                }
                _ => {
                    return "Error: 'messages_json' is not valid JSON.".to_string();
                }
            },
            None => {
                return "Error: parse_receipts needs 'messages' (a JSON array of Gmail messages) or 'messages_json' (a string holding one).".to_string();
            }
        },
    };
    let out = parse_messages(&messages);
    let spent: f64 = -out
        .rows
        .iter()
        .filter(|r| r.amount < 0.0)
        .map(|r| r.amount)
        .sum::<f64>();
    let refunded: f64 = out
        .rows
        .iter()
        .filter(|r| r.amount > 0.0)
        .map(|r| r.amount)
        .sum::<f64>();
    let mut reasons: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for rev in &out.reviews {
        *reasons.entry(rev.reason.as_str()).or_default() += 1;
    }
    let mut reason_list: Vec<(&str, usize)> = reasons.into_iter().collect();
    reason_list.sort();
    let reason_str = reason_list
        .iter()
        .map(|(k, v)| format!("{}={}", k, v))
        .collect::<Vec<_>>()
        .join(", ");
    let mut text = format!(
        "Receipts parsed: {} messages -> {} ingested, {} review, {} flags. Spent ${:.2}, refunded ${:.2}.\nReview reasons: {}.\nREGISTER CSV (Date,Category,Description,Amount):\n{}",
        messages.len(),
        out.rows.len(),
        out.reviews.len(),
        out.flags.len(),
        spent,
        refunded,
        reason_str,
        render_register_csv(&out.rows)
    );
    if !out.reviews.is_empty() {
        text.push_str("REVIEW:\n");
        for rev in &out.reviews {
            text.push_str(&format!(
                "- [{}] {} {} — {}: {}\n",
                rev.message_id,
                rev.date,
                rev.subject,
                rev.reason,
                rev.detail
                    .get("note")
                    .and_then(|n| n.as_str())
                    .unwrap_or("")
            ));
        }
    }
    if !out.flags.is_empty() {
        text.push_str("FLAGS:\n");
        for f in &out.flags {
            text.push_str(&format!("- {}\n", f));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_messages() -> Vec<Value> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/receipts_sample_30.json"
        );
        let data = std::fs::read_to_string(path).expect("fixture must exist");
        let v: Value = serde_json::from_str(&data).unwrap();
        v["messages"].as_array().unwrap().clone()
    }

    fn ground_truth_lines() -> Vec<String> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/receipts_register_ground_truth.csv"
        );
        let data = std::fs::read_to_string(path).expect("fixture must exist");
        data.lines()
            .skip(1)
            .map(|l| l.trim_end_matches('\r').to_string())
            .filter(|l| !l.is_empty())
            .collect()
    }

    // ── Task 425.7 (sandbox pre-proof): the same 30 messages must produce
    // the same 11 register rows and the same review reasons as
    // receipt_ingest.py did on 2026-12-02. This test IS the pre-proof: it
    // diffs the Rust tool's output against the ground-truth CSV by reading
    // the files, never by a backend saying done. The live R630 re-proof
    // (425.7) repeats this diff on the R630 after the 425.6 install.
    #[test]
    fn ground_truth_sample_matches_register() {
        let msgs = sample_messages();
        assert_eq!(msgs.len(), 30);
        let out = parse_messages(&msgs);
        assert_eq!(out.rows.len(), 11, "expected 11 ingested rows");
        let got: Vec<String> = out.rows.iter().map(|r| r.to_csv()).collect();
        let want = ground_truth_lines();
        assert_eq!(
            got, want,
            "register rows must match the ground truth exactly"
        );
        let spent: f64 = -out
            .rows
            .iter()
            .filter(|r| r.amount < 0.0)
            .map(|r| r.amount)
            .sum::<f64>();
        let refunded: f64 = out
            .rows
            .iter()
            .filter(|r| r.amount > 0.0)
            .map(|r| r.amount)
            .sum::<f64>();
        assert!((spent - 1401.89).abs() < 0.01, "spent {spent}");
        assert!((refunded - 81.61).abs() < 0.01, "refunded {refunded}");
        assert!(out.flags.is_empty(), "no uncategorized flags expected");

        // Review reasons must match the Python run exactly.
        assert_eq!(out.reviews.len(), 19, "expected 19 review items");
        let mut reasons: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for rev in &out.reviews {
            *reasons.entry(rev.reason.as_str()).or_default() += 1;
        }
        let expected: [(&str, usize); 8] = [
            ("authorization_settled", 7),
            ("declined", 6),
            ("duplicate_of", 1),
            ("bill_not_yet_paid", 1),
            ("order_not_charged", 1),
            ("order_shipped_charge_pending", 1),
            ("invoice_not_yet_charged", 1),
            ("not_a_transaction", 1),
        ];
        for (reason, count) in expected {
            assert_eq!(
                reasons.get(reason).copied().unwrap_or(0),
                count,
                "reason {}: got {:?}",
                reason,
                reasons
            );
        }
        assert_eq!(
            reasons.len(),
            expected.len(),
            "no extra reasons: {reasons:?}"
        );

        // The Grok trap: the $23.46 Stripe receipt must NOT double-count.
        // The Privacy settled row is the one ingested; the Stripe receipt
        // is the duplicate_of review.
        assert!(
            out.rows.iter().filter(|r| r.vendor == "Grok xAI").count() == 1,
            "Grok must appear exactly once in the register"
        );
        let stripe_id = "1a1c7b0f6babfad5";
        assert!(
            !out.rows.iter().any(|r| r.message_id == stripe_id),
            "the Stripe receipt must not be ingested"
        );
        let dup = out
            .reviews
            .iter()
            .find(|r| r.reason == "duplicate_of")
            .expect("a duplicate_of review must exist");
        assert_eq!(dup.message_id, stripe_id);
        assert_eq!(
            dup.detail["vendor"].as_str(),
            Some("Grok xAI"),
            "duplicate detail must name the vendor"
        );
    }

    #[test]
    fn parse_receipts_tool_entry_reports_counts() {
        let msgs = sample_messages();
        let out = parse_receipts(&json!({ "messages": msgs }));
        assert!(
            out.contains("30 messages -> 11 ingested, 19 review"),
            "got: {out}"
        );
        assert!(
            out.contains("Spent $1401.89, refunded $81.61"),
            "got: {out}"
        );
        assert!(
            out.contains("ESURANCE CAR INSURANCE (Privacy settled),-411.50"),
            "got: {out}"
        );
        let bad = parse_receipts(&json!({}));
        assert!(bad.starts_with("Error:"), "got: {bad}");
        let empty = parse_receipts(&json!({ "messages": [] }));
        assert!(empty.contains("0 messages -> 0 ingested"), "got: {empty}");
    }

    #[test]
    fn parse_money_cases() {
        assert_eq!(parse_money("$1,234.56"), Some(1234.56));
        assert_eq!(parse_money("(45.00)"), Some(-45.0));
        assert_eq!(parse_money("123.45-"), Some(-123.45));
        assert_eq!(parse_money("-$12.34"), Some(-12.34));
        assert_eq!(parse_money(""), None);
        assert_eq!(parse_money("abc"), None);
        assert_eq!(parse_money("."), None);
    }

    #[test]
    fn parse_date_formats_and_ordinals() {
        let d = |s: &str| parse_date(s).unwrap().format("%Y-%m-%d").to_string();
        assert_eq!(d("November 10, 2026"), "2026-11-10");
        assert_eq!(d("Nov 10, 2026"), "2026-11-10");
        assert_eq!(d("11/04/2026"), "2026-11-04");
        assert_eq!(d("December 14th, 2026"), "2026-12-14");
        assert_eq!(d("2026-11-10"), "2026-11-10");
        assert_eq!(d("10-Nov-2026"), "2026-11-10");
        assert_eq!(d("11/25/26"), "2026-11-25");
        assert_eq!(d("11/25/99"), "1999-11-25"); // Python %y pivot: 69-99 -> 1900s
        assert_eq!(parse_date("not a date"), None);
    }

    #[test]
    fn month_day_handles_dec_jan_boundary() {
        let jan5 = NaiveDate::from_ymd_opt(2027, 1, 5).unwrap();
        assert_eq!(
            month_day_to_date("December 31", jan5),
            NaiveDate::from_ymd_opt(2026, 12, 31)
        );
        let dec30 = NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        assert_eq!(
            month_day_to_date("January 2", dec30),
            NaiveDate::from_ymd_opt(2027, 1, 2)
        );
        assert_eq!(month_day_to_date("Not a date", dec30), None);
    }

    #[test]
    fn nbsp_decline_parses() {
        // The NBSP case that broke the Python decline regex before the
        // whitespace-normalization fix: "charge at\xa0IN *SUN SUPPLY ...".
        let msg = json!({
            "id": "decline-nbsp",
            "subject": "Transaction decline notification",
            "from": "support@privacy.com",
            "date": "2026-11-28",
            "message_sent_at": {"user_local": "2026-11-28T10:00:00.000-05:00"},
            "body_text": "| |\n\n| $492.94 charge at IN *SUN SUPPLY PV, INC was declined on your 556310XXXXXX5542 card because the transaction is over the card spend limit. |\n",
            "attachments": [],
        });
        let (rows, review) = parse_message(&msg);
        assert!(rows.is_empty());
        let review = review.expect("a decline must produce a review");
        assert_eq!(review.reason, "declined");
        assert_eq!(review.detail["vendor"].as_str(), Some("Sun Supply PV"));
        assert_eq!(review.detail["amount"].as_f64(), Some(-492.94));
    }

    #[test]
    fn dedup_keeps_bank_record_and_never_merges_same_family() {
        let date = NaiveDate::from_ymd_opt(2026, 11, 10).unwrap();
        let mk = |family: &'static str, id: &str| ReceiptRow {
            date,
            vendor: "Grok xAI".to_string(),
            category: "Subscriptions".to_string(),
            description: "x".to_string(),
            amount: -23.46,
            family,
            message_id: id.to_string(),
            known_vendor: true,
            raw_vendor: "GROK XAI".to_string(),
        };
        // Cross-family: bank record wins, merchant receipt drops.
        let (kept, dups) = dedup(vec![
            mk("stripe_receipt", "s1"),
            mk("privacy_settled", "p1"),
        ]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].family, "privacy_settled");
        assert_eq!(dups.len(), 1);
        assert_eq!(dups[0].0.family, "stripe_receipt");
        // Same family: two real charges, never merged.
        let (kept, dups) = dedup(vec![
            mk("privacy_settled", "p1"),
            mk("privacy_settled", "p2"),
        ]);
        assert_eq!(kept.len(), 2);
        assert!(dups.is_empty());
    }

    #[test]
    fn settled_checksum_mismatch_goes_to_review() {
        let msg = json!({
            "id": "settled-bad",
            "subject": "We just processed a payment for your recent Privacy.com transactions",
            "from": "support@privacy.com",
            "date": "2026-11-28",
            "message_sent_at": {"user_local": "2026-11-28T18:00:00.000-05:00"},
            "body_text": "November 25\n\nAMAZON RETA* 5A69C0SW3\n\nAmazon••••4794\n\n$13.62\n\nAmount paid to Privacy.com:\n\n$99.99\n",
            "attachments": [],
        });
        let (rows, review) = parse_message(&msg);
        assert!(rows.is_empty(), "mismatched rows must not ingest");
        assert_eq!(
            review.expect("mismatch must produce a review").reason,
            "settlement_total_mismatch"
        );
    }

    #[test]
    fn categorize_table_and_unknown() {
        assert_eq!(
            categorize("IN *SUN SUPPLY PV, INC"),
            ("Sun Supply PV".to_string(), "Housing".to_string(), true)
        );
        assert_eq!(
            categorize("GROK XAI"),
            ("Grok xAI".to_string(), "Subscriptions".to_string(), true)
        );
        let (v, c, known) = categorize("Some Random Shop LLC");
        assert_eq!(c, "Uncategorized");
        assert!(!known);
        assert_eq!(v, "Some Random Shop LLC");
    }

    #[test]
    fn authorization_settles_within_two_days() {
        let date = NaiveDate::from_ymd_opt(2026, 11, 10).unwrap();
        let auth = json!({
            "id": "auth-1",
            "subject": "Transaction notification",
            "from": "support@privacy.com",
            "date": "2026-11-09",
            "message_sent_at": {"user_local": "2026-11-09T10:00:00.000-05:00"},
            "body_text": "$23.46 was authorized at GROK XAI on your card.",
            "attachments": [],
        });
        let settled = json!({
            "id": "set-1",
            "subject": "We just processed a payment for your recent Privacy.com transactions",
            "from": "support@privacy.com",
            "date": "2026-11-10",
            "message_sent_at": {"user_local": "2026-11-10T18:00:00.000-05:00"},
            "body_text": "November 10\n\nGROK XAI\n\nGrok••••1234\n\n$23.46\n\nAmount paid to Privacy.com:\n\n$23.46\n",
            "attachments": [],
        });
        let out = parse_messages(&[auth, settled]);
        assert_eq!(out.rows.len(), 1);
        assert_eq!(out.rows[0].date, date);
        let reasons: Vec<&str> = out.reviews.iter().map(|r| r.reason.as_str()).collect();
        assert_eq!(reasons, vec!["authorization_settled"]);
    }
    #[test]
    fn privacy_summary_inline_rows_parse() {
        let msg = json!({"id":"p1","from":"notifications@privacy.com","subject":"Your Privacy.com summary","date":"2026-12-01","body_text":"November 25  GROK XAI  $23.46\nAmount paid to Privacy.com:\n$23.46\n"});
        let (rows, review) = parse_message(&msg);
        assert!(review.is_none(), "{review:?}");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].amount, -23.46);
    }
    #[test]
    fn stripe_xai_variant_parses() {
        let msg = json!({"id":"s1","from":"invoice+statements@stripe.com","subject":"Your receipt from xAI","date":"2026-12-02","body_text":"Receipt from xAI\nAmount paid: $30.00\nDate paid Dec 1, 2026\n"});
        let (rows, review) = parse_message(&msg);
        assert!(review.is_none(), "{review:?}");
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].amount, -30.0);
        assert_eq!(rows[0].date.format("%Y-%m-%d").to_string(), "2026-12-01");
    }
}
