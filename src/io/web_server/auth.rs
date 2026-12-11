//! Authentication and token handling for the web server.
//!
//! Extracted from the monolithic `mod.rs` as part of the structural
//! decomposition (Task 318). This module is the single home for all web
//! auth helpers (task 321 dedupe): `mod.rs` must not re-define them.
//!
//! Behavior preserved from `mod.rs` (the richer side — do not regress):
//! - `http_token_ok` accepts both `Bearer ` and lowercase `bearer `.
//! - `require_okf_write_token` accepts the web token OR grok-cli's OKF
//!   `auth_token` (dual-token). A single-token check would break
//!   grok-cli OKF writes.
//! - `require_web_token` returns `(StatusCode, &'static str)` with a body.
//! - Redaction uses `***REDACTED***`, the wide fragment list, and preserves
//!   comments / formatting / indentation.

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode, header::AUTHORIZATION},
    middleware::Next,
    response::Response,
};
use std::sync::Arc;
use subtle::ConstantTimeEq;

/// Placeholder substituted for secret values in config text sent to clients.
pub const REDACTED: &str = "***REDACTED***";

/// Constant-time token comparison.
///
/// Plain `==` bails on the first mismatched byte, leaking the token
/// byte-by-byte to a timing oracle. On a loopback homelab service this is
/// theoretical — but the fix is one line, so there's no excuse.
pub fn constant_time_token_eq(provided: &str, expected: &str) -> bool {
    if provided.len() != expected.len() {
        return false;
    }
    provided.as_bytes().ct_eq(expected.as_bytes()).into()
}

/// Extract a `Bearer <token>` (or lowercase `bearer `) credential from
/// request headers. M19: shared by `http_token_ok` and
/// `require_okf_write_token` so the two token paths cannot drift apart
/// (the extraction was copy-pasted in both). The two middlewares stay
/// separate on purpose: the OKF path accepts EITHER the web token or
/// grok-cli's OKF `auth_token` (task 208), and collapsing them into one
/// single-token check would break grok-cli OKF writes.
fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|s| {
            s.strip_prefix("Bearer ")
                .or_else(|| s.strip_prefix("bearer "))
        })
}

/// Check an HTTP request's token against the configured web token.
/// `Authorization: Bearer <token>` (or lowercase `bearer `) or
/// `X-Web-Token: <token>` are accepted.
/// When no token is configured this returns true (startup logs a warning).
pub fn http_token_ok(token: &str, headers: &HeaderMap) -> bool {
    if token.is_empty() {
        return true;
    }
    let bearer = bearer_token(headers);
    let x_token = headers.get("X-Web-Token").and_then(|v| v.to_str().ok());
    bearer
        .or(x_token)
        .is_some_and(|t| constant_time_token_eq(t, token))
}

/// Axum middleware: gate mutating routes behind the web token.
pub async fn require_web_token(
    State(token): State<Arc<String>>,
    req: Request<Body>,
    next: Next,
) -> Result<Response, (StatusCode, &'static str)> {
    if http_token_ok(&token, req.headers()) {
        Ok(next.run(req).await)
    } else {
        Err((StatusCode::UNAUTHORIZED, "missing or invalid web token"))
    }
}

/// Auth state for the v1 OKF write endpoints (task 208).
/// grok-cli sends the OKF `auth_token` as a Bearer token; it never sees the web
/// token, so these endpoints accept EITHER credential.
#[derive(Clone)]
pub struct OkfWriteAuth {
    pub web_token: Arc<String>,
    pub okf_token: String,
}

/// Axum middleware: gate POST /okf/traces and POST /okf/bundles/{bundle}/concepts
/// behind the web token OR the OKF auth_token Bearer. Fail-open when neither is
/// configured, matching the house posture (same as http_token_ok).
pub async fn require_okf_write_token(
    State(auth): State<OkfWriteAuth>,
    req: Request<Body>,
    next: Next,
) -> Result<Response, (StatusCode, &'static str)> {
    if auth.web_token.is_empty() && auth.okf_token.is_empty() {
        return Ok(next.run(req).await);
    }
    if http_token_ok(&auth.web_token, req.headers()) {
        return Ok(next.run(req).await);
    }
    let bearer = bearer_token(req.headers());
    if !auth.okf_token.is_empty()
        && bearer.is_some_and(|b| constant_time_token_eq(b, &auth.okf_token))
    {
        return Ok(next.run(req).await);
    }
    Err((StatusCode::UNAUTHORIZED, "missing or invalid token"))
}

/// Key-name fragments (case-insensitive) treated as secrets for redaction.
/// Bare "key" / "credential" / "pass" are included deliberately: a redactor
/// would rather over-redact ("monkey", "bypass" get masked — harmless) than
/// leak `api-key` or `MAIL_PASS` (task 440: the old list had "password" /
/// "passwd" but not bare "pass", so `MAIL_PASS`-style keys reached the
/// browser unredacted). "session" covers `BW_SESSION`-style env entries.
pub fn is_secret_key(key: &str) -> bool {
    let k = key.to_lowercase();
    [
        "token",
        "secret",
        "pass",
        "pwd",
        "key",
        "credential",
        "auth",
        "private",
        "session",
        "cookie",
        "bearer",
    ]
    .iter()
    .any(|frag| k.contains(frag))
}

/// A `key = value` assignment found on one config line. Byte ranges are
/// within that line; `open` is set when the value continues past end of
/// line (multi-line string or unbalanced array / inline table).
struct Assignment {
    key: String,
    value_start: usize,
    value_end: usize,
    open: Option<OpenValue>,
}

#[derive(Clone, Copy)]
enum OpenValue {
    /// Unterminated `"""` / `'''` string; payload is the delimiter.
    Triple(&'static str),
    /// Unbalanced `[` / `{`; payload is the outstanding bracket depth.
    Brackets(i32),
}

/// Scan a bracketed value starting at `start` (which points at `[` or `{`
/// when called for a value, or at a continuation line when resuming).
/// Returns the outstanding depth and, if the brackets closed, the byte
/// index just past the closing bracket. String-aware; a `#` outside a
/// string starts a comment and ends the scan.
fn bracket_scan(line: &str, start: usize, mut depth: i32) -> (i32, Option<usize>) {
    let bytes = line.as_bytes();
    let mut i = start;
    while i < bytes.len() {
        let rest = &line[i..];
        if rest.starts_with("\"\"\"") || rest.starts_with("'''") {
            let delim = &rest[..3];
            match rest[3..].find(delim) {
                Some(pos) => i += 3 + pos + 3,
                None => return (depth, None),
            }
            continue;
        }
        match bytes[i] {
            b'"' | b'\'' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    if quote == b'"' && bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1; // past the closing quote (or EOL)
            }
            b'#' => return (depth, None),
            b'[' | b'{' => {
                depth += 1;
                i += 1;
            }
            b']' | b'}' => {
                depth -= 1;
                i += 1;
                if depth <= 0 {
                    return (0, Some(i));
                }
            }
            // Advance a whole char: bytewise stepping lands inside a
            // multi-byte UTF-8 char (em dash, box drawing in comments)
            // and the &line[i..] slice above panics (task 445).
            _ => i += line[i..].chars().next().map_or(1, |c| c.len_utf8()),
        }
    }
    (depth, None)
}

/// Find the span of the value starting at `start` (first non-whitespace
/// byte after `=`). Returns (value_end, open) where `open` marks a value
/// that continues on following lines.
fn scan_value(line: &str, start: usize) -> (usize, Option<OpenValue>) {
    let bytes = line.as_bytes();
    if start >= bytes.len() {
        return (start, None);
    }
    let rest = &line[start..];
    for delim in ["\"\"\"", "'''"] {
        if let Some(after) = rest.strip_prefix(delim) {
            return match after.find(delim) {
                Some(pos) => (start + 3 + pos + 3, None),
                None => (line.len(), Some(OpenValue::Triple(delim))),
            };
        }
    }
    match bytes[start] {
        b'"' | b'\'' => {
            let quote = bytes[start];
            let mut i = start + 1;
            while i < bytes.len() && bytes[i] != quote {
                if quote == b'"' && bytes[i] == b'\\' {
                    i += 1;
                }
                i += 1;
            }
            ((i + 1).min(line.len()), None)
        }
        b'[' | b'{' => match bracket_scan(line, start, 0) {
            (_, Some(end)) => (end, None),
            (depth, None) => (line.len(), Some(OpenValue::Brackets(depth))),
        },
        _ => {
            // Bare value (number, bool, datetime, unquoted word): runs to
            // the next inline-table/array delimiter or comment.
            let mut end = line.len();
            for (off, ch) in rest.char_indices() {
                if matches!(ch, ',' | '}' | ']' | '#') {
                    end = start + off;
                    break;
                }
            }
            while end > start && line.as_bytes()[end - 1].is_ascii_whitespace() {
                end -= 1;
            }
            (end, None)
        }
    }
}

/// Extract the key from the text before an `=`. Handles bare, dotted and
/// quoted keys, and comment prose (`# MAIL_PASS = ...`, `the password =`).
fn extract_key(segment: &str) -> Option<String> {
    let seg = segment.trim().trim_start_matches('#').trim();
    if seg.is_empty() {
        return None;
    }
    // Quoted key: take the quoted span.
    if let Some(qpos) = seg.find(['"', '\'']) {
        let quote = seg.as_bytes()[qpos] as char;
        if let Some(end) = seg[qpos + 1..].find(quote) {
            let key = &seg[qpos + 1..qpos + 1 + end];
            if !key.is_empty() {
                return Some(key.to_string());
            }
        }
        return None;
    }
    let key = seg.split_whitespace().last()?;
    if key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '.'))
    {
        Some(key.to_string())
    } else {
        None
    }
}

/// Find every `key = value` assignment on a line, including assignments
/// nested in inline tables (`env = { BW_SESSION = "..." }`) and in
/// comments. `=` inside a string value is not an assignment.
fn scan_assignments(line: &str) -> Vec<Assignment> {
    let bytes = line.as_bytes();
    let mut out = Vec::new();
    let mut seg_start = 0usize;
    let mut i = 0usize;
    while i < bytes.len() {
        let rest = &line[i..];
        if rest.starts_with("\"\"\"") || rest.starts_with("'''") {
            // A multi-line string opening outside an assignment value
            // (array element etc.): skip to its close on this line, or
            // stop — the rest of the line is string content.
            let delim = &rest[..3];
            match rest[3..].find(delim) {
                Some(pos) => {
                    i += 3 + pos + 3;
                    seg_start = i;
                    continue;
                }
                None => break,
            }
        }
        match bytes[i] {
            b'"' | b'\'' => {
                let quote = bytes[i];
                i += 1;
                while i < bytes.len() && bytes[i] != quote {
                    if quote == b'"' && bytes[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i = (i + 1).min(bytes.len());
                seg_start = i;
            }
            b'{' | b'[' | b',' => {
                i += 1;
                seg_start = i;
            }
            b'=' => {
                let Some(key) = extract_key(&line[seg_start..i]) else {
                    i += 1;
                    continue;
                };
                let mut value_start = i + 1;
                while value_start < bytes.len() && bytes[value_start].is_ascii_whitespace() {
                    value_start += 1;
                }
                let (value_end, open) = scan_value(line, value_start);
                let bracket_value =
                    value_start < bytes.len() && matches!(bytes[value_start], b'[' | b'{');
                out.push(Assignment {
                    key,
                    value_start,
                    value_end,
                    open,
                });
                if open.is_some() {
                    break; // rest of the line is this value
                }
                if bracket_value {
                    // Keep scanning inside the table/array for nested
                    // assignments; the delimiters reset seg_start.
                    i += 1;
                } else {
                    i = value_end;
                    seg_start = i;
                }
            }
            // Advance a whole char: bytewise stepping lands inside a
            // multi-byte UTF-8 char (em dash, box drawing in comments)
            // and the &line[i..] slice above panics (task 445).
            _ => i += line[i..].chars().next().map_or(1, |c| c.len_utf8()),
        }
    }
    out
}

/// Render a display-safe copy of the raw config TOML with secret values
/// replaced by `***REDACTED***` (task 440).
///
/// Line-based (not a TOML re-serialize) so comments, ordering, and
/// formatting survive for the config editor, but assignment-aware: secret
/// keys are masked wherever they appear — top level, nested in inline
/// tables (`env = { BW_SESSION = ... }`), in comments, and across
/// multi-line string / array values (continuation lines are blanked).
/// This is the ONLY form of the config that may reach a browser; there is
/// no authenticated unredacted push. Residual, by design: a secret hidden
/// inside a non-secret-named string/array (e.g. a password inside a URL
/// value, or a flag value in `args = [...]`) is not detected — keep
/// secrets under secret-named keys.
pub fn redacted_config_str(config_str: &str) -> String {
    let mut out: Vec<String> = Vec::new();
    // Continuation state: masking a secret multi-line value, or passing
    // through a non-secret multi-line string untouched.
    let mut mask: Option<OpenValue> = None;
    let mut in_string: Option<&'static str> = None;
    for line in config_str.lines() {
        if let Some(open) = mask {
            match open {
                OpenValue::Triple(delim) => {
                    if line.contains(delim) {
                        mask = None;
                    }
                }
                OpenValue::Brackets(depth) => {
                    let (depth, closed) = bracket_scan(line, 0, depth);
                    mask = if closed.is_some() {
                        None
                    } else {
                        Some(OpenValue::Brackets(depth))
                    };
                }
            }
            out.push(String::new());
            continue;
        }
        if let Some(delim) = in_string {
            if line.contains(delim) {
                in_string = None;
            }
            out.push(line.to_string());
            continue;
        }
        let assignments = scan_assignments(line);
        // Decide replacements left-to-right (an outer secret table wins
        // over secrets nested inside it), apply right-to-left so byte
        // ranges stay valid.
        let mut replacements: Vec<(usize, usize)> = Vec::new();
        let mut covered_until = 0usize;
        for a in &assignments {
            if let Some(open) = a.open {
                if is_secret_key(&a.key) {
                    mask = Some(open);
                } else if let OpenValue::Triple(delim) = open {
                    in_string = Some(delim);
                }
            }
            if is_secret_key(&a.key) && a.value_start >= covered_until {
                replacements.push((a.value_start, a.value_end));
                covered_until = a.value_end;
            }
        }
        let mut redacted = line.to_string();
        for (start, end) in replacements.into_iter().rev() {
            redacted.replace_range(start..end, &format!("\"{REDACTED}\""));
        }
        out.push(redacted);
    }
    out.join("\n")
}

/// Parse a `[section]` / `[[section]]` header line; returns the section name.
fn section_of(line: &str) -> Option<String> {
    let t = line.trim();
    if t.starts_with('[') && t.ends_with(']') {
        Some(
            t.trim_matches(|c| c == '[' || c == ']')
                .trim()
                .trim_matches('"')
                .to_string(),
        )
    } else {
        None
    }
}

/// Collect (section, key, raw value text) for every secret assignment in
/// `text`, in order. Multi-line values are captured whole.
fn collect_secret_values(text: &str) -> Vec<(String, String, String)> {
    let lines: Vec<&str> = text.lines().collect();
    let mut out = Vec::new();
    let mut section = String::new();
    let mut in_string: Option<&'static str> = None;
    let mut idx = 0usize;
    while idx < lines.len() {
        let line = lines[idx];
        idx += 1;
        if let Some(delim) = in_string {
            if line.contains(delim) {
                in_string = None;
            }
            continue;
        }
        if let Some(s) = section_of(line) {
            section = s;
            continue;
        }
        for a in scan_assignments(line) {
            if !is_secret_key(&a.key) {
                if let Some(OpenValue::Triple(delim)) = a.open {
                    in_string = Some(delim);
                }
                continue;
            }
            let mut raw = line[a.value_start..a.value_end].to_string();
            match a.open {
                Some(OpenValue::Triple(delim)) => {
                    while idx < lines.len() {
                        let cont = lines[idx];
                        idx += 1;
                        raw.push('\n');
                        match cont.find(delim) {
                            Some(pos) => {
                                raw.push_str(&cont[..pos + delim.len()]);
                                break;
                            }
                            None => raw.push_str(cont),
                        }
                    }
                }
                Some(OpenValue::Brackets(mut depth)) => {
                    while idx < lines.len() {
                        let cont = lines[idx];
                        idx += 1;
                        raw.push('\n');
                        let (d, closed) = bracket_scan(cont, 0, depth);
                        depth = d;
                        match closed {
                            Some(end) => {
                                raw.push_str(&cont[..end]);
                                break;
                            }
                            None => raw.push_str(cont),
                        }
                    }
                }
                None => {}
            }
            out.push((section.clone(), a.key.clone(), raw));
        }
    }
    out
}

/// Restore `***REDACTED***` placeholders in `new_text` (what the config
/// editor was shown and saved back) from the on-disk `orig_text`, so a
/// save can never overwrite real secrets with placeholders (task 440).
/// Matching is section-aware and occurrence-aware: the nth secret
/// assignment for a (section, key) in the new text takes the nth on-disk
/// value for that (section, key) — this covers repeated tables such as
/// `[[mcp.servers]]` env entries. Values the operator actually changed
/// are kept as-is. A placeholder with no on-disk match is left in place;
/// the caller must refuse the save if any placeholder survives.
pub fn restore_redacted_config(orig_text: &str, new_text: &str) -> String {
    if !new_text.contains(REDACTED) {
        return new_text.to_string();
    }
    let orig_values = collect_secret_values(orig_text);
    let placeholder = format!("\"{REDACTED}\"");
    let mut counters: std::collections::HashMap<(String, String), usize> =
        std::collections::HashMap::new();
    let mut section = String::new();
    let mut in_string: Option<&'static str> = None;
    let mut out: Vec<String> = Vec::new();
    for line in new_text.lines() {
        if let Some(delim) = in_string {
            if line.contains(delim) {
                in_string = None;
            }
            out.push(line.to_string());
            continue;
        }
        if let Some(s) = section_of(line) {
            section = s;
            out.push(line.to_string());
            continue;
        }
        let assignments = scan_assignments(line);
        // Count occurrences left-to-right; apply replacements
        // right-to-left so byte ranges stay valid.
        let mut replacements: Vec<(usize, usize, String)> = Vec::new();
        for a in &assignments {
            if !is_secret_key(&a.key) {
                if let Some(OpenValue::Triple(delim)) = a.open {
                    in_string = Some(delim);
                }
                continue;
            }
            let counter = counters
                .entry((section.clone(), a.key.clone()))
                .or_insert(0);
            let occurrence = *counter;
            *counter += 1;
            if &line[a.value_start..a.value_end] == placeholder.as_str() {
                let orig = orig_values
                    .iter()
                    .filter(|(s, k, _)| s == &section && k == &a.key)
                    .nth(occurrence);
                if let Some((_, _, raw)) = orig {
                    replacements.push((a.value_start, a.value_end, raw.clone()));
                }
            }
        }
        let mut restored = line.to_string();
        for (start, end, raw) in replacements.into_iter().rev() {
            restored.replace_range(start..end, &raw);
        }
        out.push(restored);
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    // NOTE: no `use axum::http::HeaderMap;` here — `super::*` already
    // brings it in (it is imported at the top of this module), so a
    // redundant import would warn as unused (task 321).

    #[test]
    fn constant_time_eq_matches() {
        assert!(constant_time_token_eq("abc", "abc"));
        assert!(!constant_time_token_eq("abc", "abd"));
        assert!(!constant_time_token_eq("abc", "ab"));
    }

    #[test]
    fn http_token_ok_accepts_lowercase_bearer() {
        // mod.rs behavior (task 321): lowercase `bearer ` is accepted too.
        let mut headers = HeaderMap::new();
        headers.insert("authorization", "bearer s3cret".parse().unwrap());
        assert!(http_token_ok("s3cret", &headers));
        assert!(!http_token_ok("other", &headers));
    }

    #[test]
    fn bearer_token_extraction_shared_by_both_paths() {
        // M19: the helper both token paths use — Bearer, lowercase
        // bearer, missing header, and a non-Bearer scheme.
        let mut headers = HeaderMap::new();
        assert_eq!(bearer_token(&headers), None);
        headers.insert("authorization", "Bearer s3cret".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("s3cret"));
        headers.insert("authorization", "bearer s3cret".parse().unwrap());
        assert_eq!(bearer_token(&headers), Some("s3cret"));
        headers.insert("authorization", "Basic abc".parse().unwrap());
        assert_eq!(bearer_token(&headers), None);
    }

    #[tokio::test]
    async fn okf_write_token_accepts_either_token() {
        // M19: both token paths behave identically after the dedupe —
        // the OKF middleware accepts the web token OR the OKF token
        // (task 208 dual-token), rejects anything else, and honors
        // lowercase `bearer ` on the OKF path too (shared helper).
        use axum::{Router, routing::get};
        use tower::ServiceExt;
        async fn ok() -> &'static str {
            "ok"
        }
        let auth = OkfWriteAuth {
            web_token: Arc::new("web-secret".to_string()),
            okf_token: "okf-secret".to_string(),
        };
        let app = Router::new()
            .route("/x", get(ok))
            .layer(axum::middleware::from_fn_with_state(
                auth,
                require_okf_write_token,
            ));
        let get = |auth_header: Option<&str>| {
            let mut b = axum::http::Request::builder().uri("/x");
            if let Some(h) = auth_header {
                b = b.header("authorization", h);
            }
            b.body(axum::body::Body::empty()).unwrap()
        };
        let resp = app
            .clone()
            .oneshot(get(Some("Bearer web-secret")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = app
            .clone()
            .oneshot(get(Some("Bearer okf-secret")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = app
            .clone()
            .oneshot(get(Some("bearer okf-secret")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = app
            .clone()
            .oneshot(get(Some("Bearer wrong")))
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
        let resp = app.oneshot(get(None)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn secret_detection() {
        assert!(is_secret_key("api_key"));
        assert!(is_secret_key("auth_token"));
        assert!(is_secret_key("db_password"));
        assert!(is_secret_key("api-key"));
        assert!(is_secret_key("credential"));
        // Task 440 regression: bare PASS-style names were missed.
        assert!(is_secret_key("MAIL_PASS"));
        assert!(is_secret_key("mail_pass"));
        assert!(is_secret_key("passphrase"));
        assert!(is_secret_key("BW_SESSION"));
        assert!(is_secret_key("session_cookie"));
        assert!(!is_secret_key("timeout"));
        assert!(!is_secret_key("port"));
        assert!(!is_secret_key("theme"));
    }

    #[test]
    fn redaction_replaces_secrets() {
        let cfg = r#"
[web]
token = "s3cr3t"
port = 8080
"#;
        let red = redacted_config_str(cfg);
        assert!(red.contains("token = \"***REDACTED***\""));
        assert!(red.contains("port = 8080"));
        assert!(!red.contains("s3cr3t"));
    }

    #[test]
    fn redaction_covers_mail_pass_regression() {
        // Task 440: MAIL_PASS reached the browser because the fragment
        // list had "password"/"passwd" but not bare "pass".
        let cfg =
            "[support]\nMAIL_PASS = \"fake-mail-pass-value\"\nmail_user = \"a@example.com\"\n";
        let red = redacted_config_str(cfg);
        assert!(!red.contains("fake-mail-pass-value"), "leaked: {red}");
        assert!(red.contains("MAIL_PASS = \"***REDACTED***\""));
        assert!(red.contains("mail_user = \"a@example.com\""));
    }

    #[test]
    fn redaction_covers_inline_table_and_comment_secrets() {
        let cfg = "[[mcp.servers]]\nname = \"bitwarden\"\nenv = { BW_SESSION = \"fake-session-value\", FOO = \"bar\" }\n# GOOGLE_CLIENT_SECRET = \"fake-comment-secret\"\n";
        let red = redacted_config_str(cfg);
        assert!(!red.contains("fake-session-value"), "leaked: {red}");
        assert!(!red.contains("fake-comment-secret"), "leaked: {red}");
        assert!(red.contains("FOO = \"bar\""), "non-secret lost: {red}");
        assert!(red.contains("name = \"bitwarden\""));
    }

    #[test]
    fn redaction_masks_multiline_secret_values() {
        let cfg = "[x]\nprivate_key = \"\"\"\nfake-multiline-secret\n\"\"\"\nname = \"ok\"\napi_keys = [\n  \"fake-array-secret\",\n]\nport = 1\n";
        let red = redacted_config_str(cfg);
        assert!(!red.contains("fake-multiline-secret"), "leaked: {red}");
        assert!(!red.contains("fake-array-secret"), "leaked: {red}");
        assert!(red.contains("name = \"ok\""));
        assert!(red.contains("port = 1"));
    }

    #[test]
    fn restore_round_trip_never_clobbers_secrets() {
        // The editor shows the redacted text; saving it back untouched
        // must reproduce the on-disk secrets, not the placeholders.
        let cfg = "[support]\nMAIL_PASS = \"fake-mail-pass-value\"\nport = 8443\n[[mcp.servers]]\nenv = { BW_SESSION = \"fake-session-value\" }\n";
        let shown = redacted_config_str(cfg);
        assert!(!shown.contains("fake-"));
        let merged = restore_redacted_config(cfg, &shown);
        assert_eq!(merged, cfg.trim_end());
        assert!(!merged.contains(REDACTED));
    }

    #[test]
    fn restore_keeps_operator_changes_and_unmatched_placeholders() {
        let orig = "[web]\nauth_token = \"old-fake\"\nport = 8443\n";
        // Operator typed a new secret: kept. Port change: kept.
        let new = "[web]\nauth_token = \"new-fake\"\nport = 9999\n";
        assert_eq!(restore_redacted_config(orig, new), new);
        // Placeholder with no on-disk match stays, so the caller can
        // refuse the save instead of persisting the placeholder.
        let orphan = "[other]\nauth_token = \"***REDACTED***\"\n";
        let merged = restore_redacted_config(orig, orphan);
        assert!(merged.contains(REDACTED));
    }

    #[test]
    fn redaction_non_ascii_comments_and_values_no_panic() {
        // Task 445: live config comments carry em dashes and box-drawing
        // rules; the scanner stepped bytewise into a multi-byte char and
        // panicked slicing &line[i..] on every web poll, blanking the page.
        let cfg = "# note \u{2014} rejected by security\n# \u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\u{2500}\n[web]\nauth_token = \"fake-secret-\u{2014}-value\" # trailing \u{2014} comment\nname = \"caf\u{e9} \u{2014} ok\"\nport = 8443\n";
        let red = redacted_config_str(cfg);
        assert!(!red.contains("fake-secret"), "leaked: {red}");
        assert!(
            red.contains("auth_token = \"***REDACTED***\""),
            "got: {red}"
        );
        assert!(
            red.contains("# note \u{2014} rejected"),
            "comment lost: {red}"
        );
        assert!(red.contains("\u{2500}\u{2500}\u{2500}"), "rule lost: {red}");
        assert!(
            red.contains("name = \"caf\u{e9} \u{2014} ok\""),
            "got: {red}"
        );
        assert!(red.contains("port = 8443"));
        // Restore path scans the same lines; must not panic either.
        let merged = restore_redacted_config(cfg, &red);
        assert_eq!(merged, cfg.trim_end());
    }

    #[test]
    fn redaction_non_ascii_inline_and_bracket_values() {
        // Non-ASCII inside inline tables and multi-line bracket values
        // exercises bracket_scan, which had the same bytewise slice.
        let cfg = "[[mcp.servers]]\nenv = { BW_SESSION = \"fake-\u{2014}-session\", LABEL = \"\u{2500} ok\" }\napi_keys = [\n  \"fake-\u{2500}-array-secret\", # \u{2014} note\n]\nname = \"ok\"\n";
        let red = redacted_config_str(cfg);
        assert!(!red.contains("fake-"), "leaked: {red}");
        assert!(red.contains("name = \"ok\""), "got: {red}");
        let merged = restore_redacted_config(cfg, &red);
        assert!(merged.contains("fake-\u{2014}-session"), "got: {merged}");
        assert!(!merged.contains(REDACTED), "got: {merged}");
    }

    #[test]
    fn restore_multiline_secret_round_trip() {
        let cfg = "[x]\nprivate_key = \"\"\"\nfake-multiline-secret\n\"\"\"\nname = \"ok\"\n";
        let shown = redacted_config_str(cfg);
        let merged = restore_redacted_config(cfg, &shown);
        assert!(merged.contains("fake-multiline-secret"), "got: {merged}");
        assert!(!merged.contains(REDACTED), "got: {merged}");
        assert!(merged.contains("name = \"ok\""));
    }
}
