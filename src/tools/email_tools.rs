//! Email tools — SMTP send (lettre + rustls) and IMAP read (native-tls).
//!
//! ## Configuration — add to .env
//!
//! ```text
//! # SMTP (sending)
//! SMTP_HOST=smtp.gmail.com
//! SMTP_PORT=587            # 587 = STARTTLS  |  465 = SSL
//! SMTP_USER=you@gmail.com
//! SMTP_PASSWORD=app-password
//! SMTP_FROM=you@gmail.com  # optional, defaults to SMTP_USER
//!
//! # IMAP (reading)
//! IMAP_HOST=imap.gmail.com
//! IMAP_PORT=993
//! IMAP_USER=you@gmail.com
//! IMAP_PASSWORD=app-password
//! ```
//!
//! Gmail: enable 2-FA and create an App Password at
//! <https://myaccount.google.com/apppasswords>.
//! See `Doc's/email_setup.md` for full setup instructions.

// lettre imports with minimal features (builder + smtp-transport + rustls-tls)
// "builder" feature is required for Message, Mailbox, ContentType etc.
use lettre::message::{Mailbox, header::ContentType};
use lettre::transport::smtp::authentication::Credentials;
use lettre::{Message, SmtpTransport, Transport};
use log::{error, info, warn};
use serde_json::Value;
use std::cell::Cell;
use std::fs;
use std::io::Write;
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

// ── send guard (task 483) ───────────────────────────────────────────────────
//
// Dec 27 2026: support@ bounced mail to customer@example.com while
// [support] auto_send = false. Trace: auto_send only gates the support
// draft poll tick; a model session could invoke send_email or the MCP
// mail send tool directly through tools::execute with no recipient check
// and no approval. The guard below is enforced in tools::execute for
// every mail-send tool, and again here for direct callers.

thread_local! {
    /// Depth of the internal approved-send scope. Set ONLY by
    /// support_watch::drafts::send_draft after John's approve tap (or
    /// auto_send_draft when John opted into [support] auto_send = true).
    /// A model cannot set this: it is not an argument, env var, or config.
    static APPROVED_SEND_DEPTH: Cell<u32> = const { Cell::new(0) };
}

/// Run `f` inside the approved-send scope (see above).
pub(crate) fn with_approved_send_scope<T>(f: impl FnOnce() -> T) -> T {
    APPROVED_SEND_DEPTH.with(|d| d.set(d.get() + 1));
    let out = f();
    APPROVED_SEND_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
    out
}

pub(crate) fn approved_send_scope_active() -> bool {
    APPROVED_SEND_DEPTH.with(|d| d.get() > 0)
}

/// Extract bare addresses from a recipient field: handles
/// "Name <a@b.c>", comma/semicolon lists, and bare addresses.
pub fn extract_recipients(raw: &str) -> Vec<String> {
    raw.split([',', ';'])
        .filter_map(|part| {
            let part = part.trim();
            if part.is_empty() {
                return None;
            }
            if let Some(a) = part.find('<')
                && let Some(b) = part[a..].find('>')
            {
                let inner = part[a + 1..a + b].trim();
                if !inner.is_empty() {
                    return Some(inner.to_string());
                }
            }
            part.split_whitespace()
                .find(|t| t.contains('@'))
                .map(|t| {
                    t.trim_matches(|c| c == '<' || c == '>' || c == '"')
                        .to_string()
                })
                .or_else(|| Some(part.to_string()))
        })
        .collect()
}

/// Validate one recipient. Err(reason) for malformed, reserved, test, or
/// placeholder addresses — those must never reach SMTP/MCP, approved or
/// not. This is the customer@example.com bounce class.
pub fn validate_recipient(raw: &str) -> Result<String, String> {
    let addrs = extract_recipients(raw);
    if addrs.len() != 1 {
        return Err(format!(
            "recipient {:?} is not a single address",
            raw.trim()
        ));
    }
    let addr = addrs.into_iter().next().unwrap();
    let lower = addr.to_lowercase();
    let Some((local, domain)) = lower.rsplit_once('@') else {
        return Err(format!("recipient {:?} has no @", addr));
    };
    let domain = domain.trim_end_matches('.');
    if local.is_empty()
        || domain.is_empty()
        || lower.chars().any(|c| c.is_whitespace() || c.is_control())
        || lower.matches('@').count() != 1
    {
        return Err(format!("recipient {:?} is malformed", addr));
    }
    let labels: Vec<&str> = domain.split('.').collect();
    let tld = labels.last().copied().unwrap_or("");
    if labels.len() < 2
        || tld.len() < 2
        || !tld.chars().all(|c| c.is_ascii_alphabetic())
        || labels.iter().any(|l| {
            l.is_empty()
                || l.starts_with('-')
                || l.ends_with('-')
                || !l.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
        })
    {
        return Err(format!("recipient {:?} has an invalid domain", addr));
    }
    // Reserved / documentation / test domains (RFC 2606/6761) and
    // placeholder shapes a model invents when it has no real address.
    let reserved = domain == "example.com"
        || domain == "example.net"
        || domain == "example.org"
        || domain.ends_with(".example.com")
        || domain.ends_with(".example.net")
        || domain.ends_with(".example.org")
        || labels.first() == Some(&"example")
        || matches!(
            tld,
            "example" | "test" | "invalid" | "localhost" | "local" | "internal"
        )
        || domain == "localhost"
        || matches!(
            domain,
            "test.com"
                | "domain.com"
                | "yourdomain.com"
                | "your-domain.com"
                | "placeholder.com"
                | "example"
                | "test"
        );
    let placeholder_local =
        matches!(
            local,
            "customer"
                | "user"
                | "test"
                | "placeholder"
                | "example"
                | "recipient"
                | "someone"
                | "name"
                | "your-email"
                | "youremail"
                | "john.doe"
                | "jane.doe"
                | "foo"
                | "bar"
        ) && (reserved || domain.contains("example") || domain.contains("placeholder"));
    if reserved || placeholder_local || lower.contains("placeholder") {
        return Err(format!(
            "recipient {:?} is a placeholder/test address — refusing to send.              Use the real recipient address from the original message.",
            addr
        ));
    }
    Ok(addr)
}

/// Validate every recipient in a field (lists allowed).
pub fn validate_recipients(raw: &str) -> Result<Vec<String>, String> {
    let addrs = extract_recipients(raw);
    if addrs.is_empty() {
        return Err("no recipient address given".to_string());
    }
    addrs.iter().map(|a| validate_recipient(a)).collect()
}

// ── send_email ────────────────────────────────────────────────────────────────

/// Send a real email via SMTP (lettre + rustls).
///
/// Falls back to `logs/email_outbox.md` when SMTP env vars are absent.
pub fn send_email(args: &Value) -> String {
    let to = args["to"].as_str().unwrap_or("").trim().to_string();
    let subject = args["subject"]
        .as_str()
        .unwrap_or("(no subject)")
        .to_string();
    let body = args["body"].as_str().unwrap_or("").to_string();

    if to.is_empty() {
        return "Error: 'to' address is required.".to_string();
    }
    if let Err(reason) = validate_recipients(&to) {
        warn!("send_email blocked: {}", reason);
        return format!("Blocked by email guard: {}", reason);
    }
    if !approved_send_scope_active() {
        // Defense in depth: tools::execute stages direct sends as pending
        // drafts before dispatch; a direct caller gets the same refusal.
        return "Approval required: direct email sends are staged for John's                 approval and never sent immediately. Nothing was sent."
            .to_string();
    }

    // ── Read SMTP config from environment ─────────────────────────────────
    let smtp_host = std::env::var("SMTP_HOST").unwrap_or_default();
    let smtp_user = std::env::var("SMTP_USER").unwrap_or_default();
    let smtp_pass = std::env::var("SMTP_PASSWORD").unwrap_or_default();
    let smtp_from = std::env::var("SMTP_FROM")
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| smtp_user.clone());
    let smtp_port: u16 = std::env::var("SMTP_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(587);

    // ── Fallback when SMTP not configured ─────────────────────────────────
    if smtp_host.is_empty() || smtp_user.is_empty() || smtp_pass.is_empty() {
        warn!("SMTP not configured — saving email to outbox file");
        let entry = format!("---\nTo: {}\nSubject: {}\n\n{}\n\n", to, subject, body);
        let _ = fs::create_dir_all("logs");
        let _ = append_to_file("logs/email_outbox.md", &entry);
        return "⚠️  SMTP not configured — email saved to logs/email_outbox.md\n\n\
             To enable real sending, add to .env:\n\
             SMTP_HOST=smtp.gmail.com\n\
             SMTP_PORT=587\n\
             SMTP_USER=you@gmail.com\n\
             SMTP_PASSWORD=your-app-password\n\
             SMTP_FROM=you@gmail.com"
            .to_string();
    }

    // ── Parse mailbox addresses ───────────────────────────────────────────
    let from_box = match smtp_from.parse::<Mailbox>() {
        Ok(m) => m,
        Err(e) => return format!("Invalid SMTP_FROM '{}': {}", smtp_from, e),
    };
    let to_box = match to.parse::<Mailbox>() {
        Ok(m) => m,
        Err(e) => return format!("Invalid 'to' address '{}': {}", to, e),
    };

    // ── Build the email message ───────────────────────────────────────────
    let email = match Message::builder()
        .from(from_box)
        .to(to_box)
        .subject(&subject)
        .header(ContentType::TEXT_PLAIN)
        .body(body)
    {
        Ok(m) => m,
        Err(e) => return format!("Error building email: {}", e),
    };

    // ── Connect via SMTP ──────────────────────────────────────────────────
    let creds = Credentials::new(smtp_user, smtp_pass);

    // Port 465 = direct TLS (SSL), everything else = STARTTLS
    let mailer = if smtp_port == 465 {
        match SmtpTransport::relay(&smtp_host) {
            Ok(b) => b.port(smtp_port).credentials(creds).build(),
            Err(e) => return format!("SMTP relay error: {}", e),
        }
    } else {
        match SmtpTransport::starttls_relay(&smtp_host) {
            Ok(b) => b.port(smtp_port).credentials(creds).build(),
            Err(e) => return format!("SMTP STARTTLS error: {}", e),
        }
    };

    match mailer.send(&email) {
        Ok(_) => {
            info!("Email sent → to='{}' subject='{}'", to, subject);
            format!("✅ Email sent to '{}' (subject: '{}')", to, subject)
        }
        Err(e) => {
            error!("SMTP send failed: {}", e);
            format!(
                "❌ SMTP error: {}\n\n\
                 Check SMTP_HOST / SMTP_USER / SMTP_PASSWORD in .env.\n\
                 See Doc's/email_setup.md for help.",
                e
            )
        }
    }
}

// ── check_inbox ───────────────────────────────────────────────────────────────

/// Return the message count for a folder (defaults to INBOX).
pub fn check_inbox(args: &Value) -> String {
    let folder = args["folder"].as_str().unwrap_or("INBOX");

    let (host, user, pass, port) = match imap_config() {
        Ok(cfg) => cfg,
        Err(msg) => return msg,
    };

    let mut session = match imap_connect(&host, port, &user, &pass) {
        Ok(s) => s,
        Err(e) => return e,
    };

    let result = session.select(folder);
    let _ = session.logout();

    match result {
        Ok(mb) => format!(
            "📬 {} — {} total messages, {} recent",
            folder, mb.exists, mb.recent
        ),
        Err(e) => format!("Error selecting '{}': {}", folder, e),
    }
}

// ── read_email ────────────────────────────────────────────────────────────────

/// Return the last N emails (subject + from + date) from a folder.
///
/// Args:
/// - `folder`  — IMAP folder name (default: `"INBOX"`)
/// - `count`   — number of messages to return (default: `5`, max: `20`)
pub fn read_email(args: &Value) -> String {
    let folder = args["folder"].as_str().unwrap_or("INBOX");
    let count: u32 = args["count"]
        .as_u64()
        .map(|n| n.min(20) as u32)
        .unwrap_or(5);

    let (host, user, pass, port) = match imap_config() {
        Ok(cfg) => cfg,
        Err(msg) => return msg,
    };

    let mut session = match imap_connect(&host, port, &user, &pass) {
        Ok(s) => s,
        Err(e) => return e,
    };

    // Select folder to get total count
    let exists: u32 = match session.select(folder) {
        Ok(mb) => mb.exists,
        Err(e) => {
            let _ = session.logout();
            return format!("Error selecting '{}': {}", folder, e);
        }
    };

    if exists == 0 {
        let _ = session.logout();
        return format!("📭 {} is empty.", folder);
    }

    // Fetch the last `count` messages by sequence number
    let start = if exists > count {
        exists - count + 1
    } else {
        1
    };
    let fetch_range = format!("{}:{}", start, exists);

    let messages = match session.fetch(&fetch_range, "RFC822.HEADER") {
        Ok(m) => m,
        Err(e) => {
            let _ = session.logout();
            return format!("Error fetching messages: {}", e);
        }
    };

    let _ = session.logout();

    if messages.is_empty() {
        return format!("📭 No messages found in {}.", folder);
    }

    let mut lines = vec![format!(
        "📬 {} — showing {} of {} messages (newest first):\n",
        folder,
        messages.len(),
        exists
    )];

    for (i, msg) in messages.iter().rev().enumerate() {
        let headers = msg
            .header()
            .and_then(|b| std::str::from_utf8(b).ok())
            .unwrap_or("");

        let from = extract_header(headers, "From").unwrap_or_else(|| "(unknown sender)".into());
        let subject = extract_header(headers, "Subject").unwrap_or_else(|| "(no subject)".into());
        let date = extract_header(headers, "Date").unwrap_or_else(|| "(no date)".into());

        lines.push(format!(
            "{}. From:    {}\n   Subject: {}\n   Date:    {}",
            i + 1,
            from,
            subject,
            date
        ));
    }

    lines.join("\n")
}

// ── internal helpers ──────────────────────────────────────────────────────────

fn imap_config() -> Result<(String, String, String, u16), String> {
    let host = std::env::var("IMAP_HOST").unwrap_or_default();
    let user = std::env::var("IMAP_USER").unwrap_or_default();
    let pass = std::env::var("IMAP_PASSWORD").unwrap_or_default();
    let port: u16 = std::env::var("IMAP_PORT")
        .ok()
        .and_then(|s| s.parse().ok())
        .unwrap_or(993);

    if host.is_empty() || user.is_empty() || pass.is_empty() {
        return Err("⚠️  IMAP not configured.\n\n\
             Add to .env:\n\
             IMAP_HOST=imap.gmail.com\n\
             IMAP_PORT=993\n\
             IMAP_USER=you@gmail.com\n\
             IMAP_PASSWORD=your-app-password\n\n\
             Gmail: enable 2-FA and use an App Password.\n\
             See Doc's/email_setup.md for full setup instructions."
            .to_string());
    }
    Ok((host, user, pass, port))
}

type ImapSession = imap::Session<native_tls::TlsStream<TcpStream>>;

/// Seconds to wait for the IMAP TCP connection (H5, task 374). A
/// `TcpStream::connect` with no timeout can hang indefinitely on a dead
/// route; 10 s is enough for a healthy server and bounds a wedged one.
const IMAP_CONNECT_TIMEOUT_SECS: u64 = 10;

/// Resolve `host:port` and connect with a timeout, trying each resolved
/// address in turn. H5 (task 374): a plain `TcpStream::connect` can hang
/// indefinitely on a dead route; `connect_timeout` bounds it.
fn tcp_connect_timeout(host: &str, port: u16, timeout: Duration) -> Result<TcpStream, String> {
    let addrs: Vec<std::net::SocketAddr> = (host, port)
        .to_socket_addrs()
        .map(|iter| iter.collect())
        .map_err(|e| format!("DNS resolve for {}:{} failed: {}", host, port, e))?;
    let mut last_err: Option<std::io::Error> = None;
    for addr in &addrs {
        match TcpStream::connect_timeout(addr, timeout) {
            Ok(tcp) => return Ok(tcp),
            Err(e) => last_err = Some(e),
        }
    }
    Err(format!(
        "TCP connect to {}:{} failed: {}",
        host,
        port,
        last_err
            .map(|e| e.to_string())
            .unwrap_or_else(|| "no address".to_string())
    ))
}

fn imap_connect(host: &str, port: u16, user: &str, pass: &str) -> Result<ImapSession, String> {
    let tls = native_tls::TlsConnector::builder()
        .build()
        .map_err(|e| format!("TLS error: {}", e))?;

    // H3 (task 372) + H5 (task 374): retry the TCP connect + TLS handshake
    // with the shared backoff. The handshake runs over the connected
    // stream; a transient drop during either is retried. The login below
    // is NOT retried: a failed login is almost always bad credentials, and
    // retrying it could lock the account.
    let policy = crate::io::retry::RetryPolicy::default();
    let tls_stream = crate::io::retry::retry_with_backoff_sync(&policy, |attempt| {
        match tcp_connect_timeout(host, port, Duration::from_secs(IMAP_CONNECT_TIMEOUT_SECS)) {
            Ok(tcp) => match tls.connect(host, tcp) {
                Ok(stream) => Ok(stream),
                Err(e) => Err(crate::io::retry::RetryError::Retryable {
                    source: format!("TLS handshake to {} failed: {}", host, e),
                    delay: policy.backoff_delay(attempt),
                }),
            },
            Err(msg) => Err(crate::io::retry::RetryError::Retryable {
                source: msg,
                delay: policy.backoff_delay(attempt),
            }),
        }
    })?;

    let client = imap::Client::new(tls_stream);

    client
        .login(user, pass)
        .map_err(|(e, _)| format!("IMAP login failed for '{}': {}", user, e))
}

/// Extract a named header value (case-insensitive) from a raw header block.
fn extract_header(headers: &str, name: &str) -> Option<String> {
    let search = format!("{}:", name.to_lowercase());
    for line in headers.lines() {
        if line.to_lowercase().starts_with(&search) {
            return Some(line[search.len()..].trim().to_string());
        }
    }
    None
}

fn append_to_file(path: &str, content: &str) -> std::io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?;
    file.write_all(content.as_bytes())
}

// ── tests ─────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn test_send_email_missing_to() {
        let result = send_email(&json!({"to": "", "subject": "Hi", "body": "Test"}));
        assert!(result.contains("Error"), "got: {}", result);
    }

    #[test]
    fn test_send_email_no_smtp_queues_to_outbox() {
        // M23: shared env lock — these remove_var calls race with any
        // parallel test that reads SMTP_*.
        let _tl = crate::tools::subagent_tool::test_env_lock();
        unsafe {
            std::env::remove_var("SMTP_HOST");
            std::env::remove_var("SMTP_USER");
            std::env::remove_var("SMTP_PASSWORD");
        }
        let result = with_approved_send_scope(|| {
            send_email(&json!({
                "to": "customer@micro-tech.xyz",
                "subject": "Test",
                "body": "Hello"
            }))
        });
        assert!(
            result.contains("SMTP not configured") || result.contains("email_outbox"),
            "got: {}",
            result
        );
    }

    #[test]
    fn placeholder_recipients_are_blocked() {
        for bad in [
            "customer@example.com",
            "test@example.com",
            "someone@example.org",
            "user@sub.example.net",
            "a@foo.test",
            "a@bar.invalid",
            "a@localhost",
            "a@yourdomain.com",
            "placeholder@micro-tech.xyz",
            "not-an-address",
            "a@nodot",
            "",
        ] {
            assert!(validate_recipient(bad).is_err(), "should block {bad:?}");
            let out = send_email(&json!({"to": bad, "subject": "x", "body": "y"}));
            assert!(
                out.contains("Blocked") || out.contains("Error"),
                "{bad}: {out}"
            );
        }
        assert!(validate_recipient("jeffmcconnell64@yahoo.com").is_ok());
        assert!(validate_recipient("Jeff <jeffmcconnell64@yahoo.com>").is_ok());
        assert!(validate_recipients("a@micro-tech.xyz, b@yahoo.com").is_ok());
        assert!(validate_recipients("a@micro-tech.xyz, customer@example.com").is_err());
    }

    #[test]
    fn direct_send_without_approval_is_refused() {
        let out = send_email(&json!({
            "to": "customer@micro-tech.xyz", "subject": "Hi", "body": "Test"
        }));
        assert!(out.contains("Approval required"), "got: {out}");
        assert!(out.contains("Nothing was sent"), "got: {out}");
    }

    #[test]
    fn test_check_inbox_no_config() {
        // M23: shared env lock (see test_send_email_no_smtp_queues_to_outbox).
        let _tl = crate::tools::subagent_tool::test_env_lock();
        unsafe {
            std::env::remove_var("IMAP_HOST");
            std::env::remove_var("IMAP_USER");
            std::env::remove_var("IMAP_PASSWORD");
        }
        let result = check_inbox(&json!({}));
        assert!(result.contains("IMAP not configured"), "got: {}", result);
    }

    #[test]
    fn test_read_email_no_config() {
        // M23: shared env lock (see test_send_email_no_smtp_queues_to_outbox).
        let _tl = crate::tools::subagent_tool::test_env_lock();
        unsafe {
            std::env::remove_var("IMAP_HOST");
            std::env::remove_var("IMAP_USER");
            std::env::remove_var("IMAP_PASSWORD");
        }
        let result = read_email(&json!({"count": 5}));
        assert!(result.contains("IMAP not configured"), "got: {}", result);
    }

    #[test]
    fn test_extract_header_subject() {
        let raw = "From: alice@example.com\r\nSubject: Hello World\r\nDate: Mon, 1 Jan 2024\r\n";
        assert_eq!(
            extract_header(raw, "Subject"),
            Some("Hello World".to_string())
        );
    }

    #[test]
    fn test_extract_header_missing() {
        let raw = "From: alice@example.com\r\n";
        assert_eq!(extract_header(raw, "X-Missing"), None);
    }

    // H5 (task 374): the IMAP TCP connect is bounded by a timeout — a
    // connect to a non-responsive host must fail instead of hanging
    // indefinitely. Note: this sandbox cannot blackhole a TCP SYN (its
    // proxy accepts outbound public IPs instantly, and private IPs fail
    // fast with EPERM), so a true blackhole test is not possible here; the
    // timeout itself is std's `connect_timeout`, and the live blackhole
    // behaviour is a drill for the R630. This test proves the helper
    // fails promptly (not hangs) on a refused port, and the loopback test
    // below proves a healthy connect still works.
    #[test]
    fn tcp_connect_timeout_fails_fast_on_refused_port() {
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
        let port = listener.local_addr().expect("listener addr").port();
        drop(listener); // close it so the port is refused
        let start = std::time::Instant::now();
        let out = tcp_connect_timeout("127.0.0.1", port, Duration::from_secs(5));
        assert!(out.is_err(), "expected a refused connect to fail");
        assert!(
            start.elapsed() < Duration::from_secs(5),
            "refused connect took {:?}, expected it fast",
            start.elapsed()
        );
    }

    #[test]
    fn tcp_connect_timeout_reaches_a_listening_socket() {
        // Sanity: the timeout helper does not break a healthy connect.
        let listener =
            std::net::TcpListener::bind("127.0.0.1:0").expect("bind a loopback listener");
        let port = listener.local_addr().expect("listener addr").port();
        let out = tcp_connect_timeout("127.0.0.1", port, Duration::from_secs(5));
        assert!(
            out.is_ok(),
            "expected a loopback connect to succeed: {:?}",
            out
        );
    }
}
