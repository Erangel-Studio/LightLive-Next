//! Local sanitized crash summary store and 3-choice opt-in upload consent (V3-06).
//!
//! Privacy invariants:
//! - Default consent is [`CrashConsentChoice::AskEveryTime`] (NEVER auto-upload).
//! - Crash text is strictly sanitized before touching disk: strips room keys, tokens/passwords,
//!   IPv4/IPv6 addresses, macOS `/Users/<name>`, Linux `/home/<name>`, Windows `C:\Users\<name>`,
//!   and email addresses, and truncates to at most 8 KiB per summary.
//! - Local store is capped at [`MAX_CRASH_REPORTS`] (20) and [`MAX_CRASH_STORE_BYTES`] (256 KiB)
//!   with FIFO eviction of the oldest entries.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use ll_proto::{ErrorCode, LlError};
use serde_json::{json, Value};

/// Maximum number of local sanitized crash summaries retained on disk.
pub const MAX_CRASH_REPORTS: usize = 20;

/// Maximum serialized size of the local crash report JSON store (256 KiB).
pub const MAX_CRASH_STORE_BYTES: usize = 256 * 1024;

/// Maximum byte length of a single sanitized crash summary text (8 KiB).
pub const MAX_CRASH_SUMMARY_BYTES: usize = 8 * 1024;

const TRUNCATION_SUFFIX: &str = "\n...[truncated]";

static CRASH_ID_SEQ: AtomicU64 = AtomicU64::new(1);

/// Persisted user consent preference for crash summary reporting.
/// Default is [`CrashConsentChoice::AskEveryTime`] — NEVER auto-upload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CrashConsentChoice {
    #[default]
    AskEveryTime,
    AlwaysAllow,
    NeverUpload,
}

impl CrashConsentChoice {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AskEveryTime => "askEveryTime",
            Self::AlwaysAllow => "alwaysAllow",
            Self::NeverUpload => "neverUpload",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "askEveryTime" => Some(Self::AskEveryTime),
            "alwaysAllow" => Some(Self::AlwaysAllow),
            "neverUpload" => Some(Self::NeverUpload),
            _ => None,
        }
    }
}

/// Per-report user action selected inside the 3-choice crash consent modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CrashUploadDecision {
    AllowOnce,
    AlwaysAllow,
    Deny,
}

/// Sanitized local crash summary record stored in JSON.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashSummaryRecord {
    pub id: String,
    pub created_at_ms: u64,
    pub app_version: String,
    pub platform: String,
    pub panic_location: String,
    pub sanitized_message: String,
    pub backtrace_frames: Vec<String>,
}

impl CrashSummaryRecord {
    pub fn to_json_value(&self) -> Value {
        json!({
            "id": self.id,
            "createdAtMs": self.created_at_ms,
            "appVersion": self.app_version,
            "platform": self.platform,
            "panicLocation": self.panic_location,
            "sanitizedMessage": self.sanitized_message,
            "backtraceFrames": self.backtrace_frames,
        })
    }

    pub fn from_json_value(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        let id = obj.get("id")?.as_str()?.to_owned();
        let created_at_ms = obj.get("createdAtMs")?.as_u64()?;
        let app_version = obj.get("appVersion")?.as_str()?.to_owned();
        let platform = obj.get("platform")?.as_str()?.to_owned();
        let panic_location = obj.get("panicLocation")?.as_str()?.to_owned();
        let sanitized_message = obj.get("sanitizedMessage")?.as_str()?.to_owned();
        let backtrace_frames = obj
            .get("backtraceFrames")?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str().map(str::to_owned))
            .collect();
        Some(Self {
            id,
            created_at_ms,
            app_version,
            platform,
            panic_location,
            sanitized_message,
            backtrace_frames,
        })
    }
}

/// Sanitized payload prepared for opt-in crash upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CrashUploadPayload {
    pub record: CrashSummaryRecord,
    pub consent_after: CrashConsentChoice,
    pub payload_json: String,
}

#[derive(Debug, Clone, Default)]
struct CrashStoreData {
    consent: CrashConsentChoice,
    reports: Vec<CrashSummaryRecord>,
}

impl CrashStoreData {
    fn to_json_bytes(&self) -> Result<Vec<u8>, LlError> {
        let value = json!({
            "schemaVersion": 1,
            "consent": self.consent.as_str(),
            "reports": self.reports.iter().map(CrashSummaryRecord::to_json_value).collect::<Vec<_>>(),
        });
        serde_json::to_vec_pretty(&value).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("serialize crash store: {e}"))
        })
    }

    fn from_json_bytes(bytes: &[u8]) -> Option<Self> {
        let val: Value = serde_json::from_slice(bytes).ok()?;
        let obj = val.as_object()?;
        let consent = obj
            .get("consent")
            .and_then(Value::as_str)
            .and_then(CrashConsentChoice::parse)
            .unwrap_or_default();
        let reports = obj
            .get("reports")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(CrashSummaryRecord::from_json_value)
                    .collect()
            })
            .unwrap_or_default();
        Some(Self { consent, reports })
    }
}

/// Strictly sanitizes crash text before saving or uploading.
///
/// Strips:
/// - macOS `/Users/<name>` and Linux `/home/<name>` paths
/// - Windows `<Drive>:\Users\<name>` / `<Drive>:/Users/<name>` paths
/// - Room keys (`roomKey=...`, `room_key=...`, 4-group hyphenated room keys)
/// - Tokens, passwords, secrets, Bearer/Basic authorization headers
/// - Email addresses
/// - IPv4 and IPv6 addresses (preserving Rust `crate::module::fn` paths)
/// - Truncates safely on UTF-8 boundary to [`MAX_CRASH_SUMMARY_BYTES`] (8 KiB).
pub fn sanitize_crash_text(raw: &str) -> String {
    let step1 = redact_user_paths(raw);
    let step2 = redact_auth_headers_and_secrets(&step1);
    let step3 = redact_emails_ips_and_room_keys(&step2);
    truncate_utf8_bytes(&step3, MAX_CRASH_SUMMARY_BYTES)
}

fn is_path_terminator(c: char) -> bool {
    c == '/'
        || c == '\\'
        || c.is_whitespace()
        || matches!(
            c,
            '"' | '\'' | ')' | ']' | '}' | ',' | ';' | ':' | '>' | '<'
        )
}

fn redact_user_paths(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    let bytes = input.as_bytes();

    while idx < bytes.len() {
        let rest = &input[idx..];

        // macOS `/Users/<name>` or Linux `/home/<name>`
        if let Some(prefix_len) = match_posix_home_prefix(rest) {
            out.push_str(&rest[..prefix_len]);
            let after = &rest[prefix_len..];
            let user_len = after.find(is_path_terminator).unwrap_or(after.len());
            if user_len > 0 {
                out.push_str("[REDACTED]");
                idx += prefix_len + user_len;
                continue;
            }
            idx += prefix_len;
            continue;
        }

        // Windows `<Drive>:\Users\<name>` or `<Drive>:/Users/<name>` (case-insensitive)
        if let Some(prefix_len) = match_windows_home_prefix(rest) {
            out.push_str(&rest[..prefix_len]);
            let after = &rest[prefix_len..];
            let user_len = after.find(is_path_terminator).unwrap_or(after.len());
            if user_len > 0 {
                out.push_str("[REDACTED]");
                idx += prefix_len + user_len;
                continue;
            }
            idx += prefix_len;
            continue;
        }

        let ch = rest.chars().next().unwrap_or('\0');
        out.push(ch);
        idx += ch.len_utf8();
    }

    out
}

fn match_posix_home_prefix(s: &str) -> Option<usize> {
    for prefix in ["/Users/", "/home/"] {
        if s.starts_with(prefix) {
            return Some(prefix.len());
        }
    }
    None
}

fn match_windows_home_prefix(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.len() < 10 {
        return None;
    }
    if !bytes[0].is_ascii_alphabetic() || bytes[1] != b':' {
        return None;
    }
    let sep1 = bytes[2];
    if sep1 != b'\\' && sep1 != b'/' {
        return None;
    }
    // Check "Users" case-insensitively followed by `\` or `/`
    if bytes[3..8].eq_ignore_ascii_case(b"users") && (bytes[8] == b'\\' || bytes[8] == b'/') {
        return Some(9);
    }
    None
}

const SENSITIVE_KEYS: &[&str] = &[
    "room_key",
    "roomkey",
    "room-key",
    "access_token",
    "refresh_token",
    "auth_token",
    "id_token",
    "token",
    "api_key",
    "apikey",
    "api-key",
    "password",
    "passwd",
    "passphrase",
    "secret",
    "private_key",
    "signing_key",
    "authorization",
    "cookie",
    "credential",
];

fn is_key_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

fn redact_auth_headers_and_secrets(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;
    let bytes = input.as_bytes();

    while idx < bytes.len() {
        let rest = &input[idx..];

        // Bearer / Basic header values
        if let Some(auth_prefix_len) = match_auth_scheme_prefix(rest, idx, bytes) {
            out.push_str(&rest[..auth_prefix_len]);
            let after = &rest[auth_prefix_len..];
            let val_len = after
                .find(|c: char| {
                    c.is_whitespace() || matches!(c, '"' | '\'' | ',' | ';' | ')' | ']' | '}')
                })
                .unwrap_or(after.len());
            if val_len > 0 {
                out.push_str("[REDACTED]");
                idx += auth_prefix_len + val_len;
                continue;
            }
            idx += auth_prefix_len;
            continue;
        }

        // Key-value secrets: `roomKey=xxx`, `"token": "xxx"`, `password: xxx`
        if let Some((prefix_end, val_end)) = match_sensitive_kv(input, idx) {
            out.push_str(&input[idx..prefix_end]);
            out.push_str("[REDACTED]");
            idx = val_end;
            continue;
        }

        let ch = rest.chars().next().unwrap_or('\0');
        out.push(ch);
        idx += ch.len_utf8();
    }

    out
}

fn match_auth_scheme_prefix(rest: &str, idx: usize, full: &[u8]) -> Option<usize> {
    if idx > 0 && is_key_char(full[idx - 1]) {
        return None;
    }
    let bytes = rest.as_bytes();
    for scheme in [b"bearer ".as_slice(), b"basic ".as_slice()] {
        if bytes.len() > scheme.len() && bytes[..scheme.len()].eq_ignore_ascii_case(scheme) {
            return Some(scheme.len());
        }
    }
    None
}

/// If `input[idx..]` begins with a sensitive key name followed by `=` or `:`, returns
/// `Some((value_start_abs, value_end_abs))` so the value can be replaced with `[REDACTED]`.
fn match_sensitive_kv(input: &str, idx: usize) -> Option<(usize, usize)> {
    let bytes = input.as_bytes();
    if idx > 0 && is_key_char(bytes[idx - 1]) {
        return None;
    }

    let rest = &input[idx..];
    let matched_key_len = SENSITIVE_KEYS.iter().find_map(|key| {
        let kb = key.as_bytes();
        if rest.len() >= kb.len() && rest.as_bytes()[..kb.len()].eq_ignore_ascii_case(kb) {
            let after_key = idx + kb.len();
            if after_key < bytes.len() && is_key_char(bytes[after_key]) {
                return None;
            }
            Some(kb.len())
        } else {
            None
        }
    })?;

    let mut pos = idx + matched_key_len;
    // Allow optional closing quote on JSON key (e.g. `"roomKey": "abc"`)
    if pos < bytes.len() && (bytes[pos] == b'"' || bytes[pos] == b'\'') {
        pos += 1;
    }
    while pos < bytes.len() && bytes[pos] == b' ' {
        pos += 1;
    }
    if pos >= bytes.len() || (bytes[pos] != b'=' && bytes[pos] != b':') {
        return None;
    }
    pos += 1;
    while pos < bytes.len() && bytes[pos] == b' ' {
        pos += 1;
    }
    if pos >= bytes.len() {
        return None;
    }

    if bytes[pos] == b'"' || bytes[pos] == b'\'' {
        let quote = bytes[pos];
        let val_start = pos + 1;
        let mut cursor = val_start;
        while cursor < bytes.len() && bytes[cursor] != quote && bytes[cursor] != b'\n' {
            if bytes[cursor] == b'\\' && cursor + 1 < bytes.len() {
                cursor += 2;
            } else {
                cursor += 1;
            }
        }
        return Some((val_start, cursor));
    }

    let mut val_start = pos;
    let rest_val = &bytes[val_start..];
    for scheme in [b"bearer ".as_slice(), b"basic ".as_slice()] {
        if rest_val.len() > scheme.len() && rest_val[..scheme.len()].eq_ignore_ascii_case(scheme) {
            val_start += scheme.len();
            while val_start < bytes.len() && bytes[val_start] == b' ' {
                val_start += 1;
            }
            break;
        }
    }
    let mut cursor = val_start;
    while cursor < bytes.len() {
        let b = bytes[cursor];
        if b.is_ascii_whitespace()
            || matches!(b, b'&' | b',' | b';' | b')' | b']' | b'}' | b'"' | b'\'')
        {
            break;
        }
        cursor += 1;
    }
    if cursor == val_start {
        return None;
    }
    Some((val_start, cursor))
}

fn redact_emails_ips_and_room_keys(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut idx = 0;

    while idx < input.len() {
        let rest = &input[idx..];
        let ch = rest.chars().next().unwrap_or('\0');
        if ch.is_whitespace() {
            out.push(ch);
            idx += ch.len_utf8();
            continue;
        }

        // Extract a whitespace-delimited token and inspect inner punctuation-trimmed slices.
        let tok_len = rest.find(char::is_whitespace).unwrap_or(rest.len());
        let token = &rest[..tok_len];
        out.push_str(&sanitize_token(token));
        idx += tok_len;
    }

    out
}

fn sanitize_token(token: &str) -> String {
    // Preserve leading/trailing wrappers like `(`, `[`, `"`, `,`, `;`, `)`, `]`, `.`
    // Note: keep `[` and `]` around bracketed IPv6 checked specially first.
    let leading_trim = |c: char| matches!(c, '(' | '{' | '"' | '\'' | '<' | ',');
    let trailing_trim = |c: char| matches!(c, ')' | '}' | '"' | '\'' | '>' | ',' | ';' | '.');

    let start = token
        .find(|c: char| !leading_trim(c))
        .unwrap_or(token.len());
    let end = token
        .rfind(|c: char| !trailing_trim(c))
        .map(|i| i + token[i..].chars().next().map_or(0, char::len_utf8))
        .unwrap_or(start);

    if start >= end {
        return token.to_owned();
    }

    let lead = &token[..start];
    let core = &token[start..end];
    let trail = &token[end..];

    let sanitized_core = sanitize_core_token(core);
    format!("{lead}{sanitized_core}{trail}")
}

fn sanitize_core_token(core: &str) -> String {
    // 1. Bracketed IPv6 with optional port: `[2001:db8::1]:443` or `[::1]`
    if let Some(after_open) = core.strip_prefix('[') {
        if let Some(close_idx) = after_open.find(']') {
            let inside = &after_open[..close_idx];
            let suffix = &after_open[close_idx + 1..];
            let inside_no_zone = inside.split('%').next().unwrap_or(inside);
            if looks_like_ipv6(inside_no_zone) {
                return format!("[REDACTED_IP]{suffix}");
            }
        }
    }

    // 2. Email address: `user@example.com`
    if looks_like_email(core) {
        return "[REDACTED_EMAIL]".to_owned();
    }

    // 3. Hyphenated 4-group room key (e.g. `ABCD-EFGH-JKLM-NPQR`)
    if looks_like_hyphenated_room_key(core) {
        return "[REDACTED_ROOM_KEY]".to_owned();
    }

    // 4. Bare IPv4 or IPv4:port (e.g. `192.168.1.42`, `10.0.0.1:8080`)
    if let Some(replaced) = redact_ipv4_or_host_port(core) {
        return replaced;
    }

    // 5. Bare IPv6 (e.g. `2001:db8::1`, `fe80::1%en0`, `::1`) — never matches Rust paths like `ll_updater::resume`
    let core_no_zone = core.split('%').next().unwrap_or(core);
    if looks_like_ipv6(core_no_zone) {
        return "[REDACTED_IP]".to_owned();
    }

    // 6. Key=Value tokens (e.g. `peer=192.168.1.42:8443`, `ipv6=[2001:db8::1]:443`, `email=a@b.com`)
    if let Some((lhs, rhs)) = core.split_once('=') {
        if !lhs.is_empty() && !rhs.is_empty() && !lhs.contains("://") {
            let clean_rhs = sanitize_token(rhs);
            if clean_rhs != rhs {
                return format!("{lhs}={clean_rhs}");
            }
        }
    }

    // 7. URL containing IPv4/IPv6 host (e.g. `https://192.168.1.10:8443/path` or `wss://[2001:db8::1]/ws`)
    if let Some(scheme_pos) = core.find("://") {
        let scheme = &core[..scheme_pos + 3];
        let after_scheme = &core[scheme_pos + 3..];
        let host_end = after_scheme.find('/').unwrap_or(after_scheme.len());
        let host_port = &after_scheme[..host_end];
        let rest_path = &after_scheme[host_end..];
        if let Some(redacted_host) = redact_url_host_ip(host_port) {
            return format!("{scheme}{redacted_host}{rest_path}");
        }
    }

    core.to_owned()
}

fn redact_url_host_ip(host_port: &str) -> Option<String> {
    if let Some(after_open) = host_port.strip_prefix('[') {
        if let Some(close_idx) = after_open.find(']') {
            let inside = &after_open[..close_idx];
            let suffix = &after_open[close_idx + 1..];
            if looks_like_ipv6(inside.split('%').next().unwrap_or(inside)) {
                return Some(format!("[REDACTED_IP]{suffix}"));
            }
        }
    }
    redact_ipv4_or_host_port(host_port)
}

fn looks_like_email(s: &str) -> bool {
    let mut parts = s.split('@');
    let local = match parts.next() {
        Some(v) if !v.is_empty() => v,
        _ => return false,
    };
    let domain = match parts.next() {
        Some(v) if !v.is_empty() => v,
        _ => return false,
    };
    if parts.next().is_some() {
        return false;
    }
    let valid_local = local
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'%' | b'+' | b'-'));
    if !valid_local {
        return false;
    }
    let domain_parts: Vec<&str> = domain.split('.').collect();
    if domain_parts.len() < 2 {
        return false;
    }
    let tld = domain_parts.last().copied().unwrap_or_default();
    if tld.len() < 2 || !tld.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    domain_parts.iter().all(|label| {
        !label.is_empty()
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    })
}

fn looks_like_hyphenated_room_key(s: &str) -> bool {
    let groups: Vec<&str> = s.split('-').collect();
    groups.len() == 4
        && groups
            .iter()
            .all(|g| g.len() == 4 && g.bytes().all(|b| b.is_ascii_alphanumeric()))
}

fn is_valid_ipv4(s: &str) -> bool {
    let octets: Vec<&str> = s.split('.').collect();
    if octets.len() != 4 {
        return false;
    }
    octets.iter().all(|o| {
        !o.is_empty()
            && o.len() <= 3
            && o.bytes().all(|b| b.is_ascii_digit())
            && o.parse::<u8>().is_ok()
    })
}

fn redact_ipv4_or_host_port(s: &str) -> Option<String> {
    if is_valid_ipv4(s) {
        return Some("[REDACTED_IP]".to_owned());
    }
    if let Some((host, port)) = s.rsplit_once(':') {
        if !port.is_empty()
            && port.len() <= 5
            && port.bytes().all(|b| b.is_ascii_digit())
            && is_valid_ipv4(host)
        {
            return Some(format!("[REDACTED_IP]:{port}"));
        }
    }
    None
}

fn looks_like_ipv6(s: &str) -> bool {
    if s.len() < 2 || !s.contains(':') {
        return false;
    }
    let colon_count = s.bytes().filter(|&b| b == b':').count();
    if colon_count < 2 {
        return false;
    }

    let double_colon_count = s.matches("::").count();
    if double_colon_count > 1 || s.contains(":::") {
        return false;
    }

    // Handle optional IPv4-mapped tail like `::ffff:192.168.1.1`
    let (v6_part, has_v4_tail) = if let Some((prefix, last)) = s.rsplit_once(':') {
        if is_valid_ipv4(last) {
            (prefix, true)
        } else {
            (s, false)
        }
    } else {
        (s, false)
    };

    let groups: Vec<&str> = v6_part.split(':').collect();
    let mut non_empty = 0usize;
    let mut has_digit = false;

    for g in &groups {
        if g.is_empty() {
            continue;
        }
        if g.len() > 4 || !g.bytes().all(|b| b.is_ascii_hexdigit()) {
            return false;
        }
        if g.bytes().any(|b| b.is_ascii_digit()) {
            has_digit = true;
        }
        non_empty += 1;
    }

    let max_groups = if has_v4_tail { 6 } else { 8 };
    if double_colon_count == 0 {
        non_empty == max_groups
    } else {
        if non_empty >= max_groups {
            return false;
        }
        // Avoid false positives on purely alphabetic 2-segment Rust paths like `cafe::babe`
        let starts_or_ends_dc = s.starts_with("::") || s.ends_with("::");
        starts_or_ends_dc || has_v4_tail || non_empty >= 3 || has_digit
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_owned();
    }
    if max_bytes <= TRUNCATION_SUFFIX.len() {
        let mut end = max_bytes;
        while end > 0 && !s.is_char_boundary(end) {
            end -= 1;
        }
        return s[..end].to_owned();
    }
    let mut end = max_bytes - TRUNCATION_SUFFIX.len();
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    let mut out = String::with_capacity(end + TRUNCATION_SUFFIX.len());
    out.push_str(&s[..end]);
    out.push_str(TRUNCATION_SUFFIX);
    out
}

/// Local JSON crash summary store with strict FIFO eviction caps (`20` items / `256 KiB`).
#[derive(Debug, Clone)]
pub struct CrashReportStore {
    store_path: PathBuf,
}

impl CrashReportStore {
    pub fn new(store_path: PathBuf) -> Self {
        Self { store_path }
    }

    pub fn store_path(&self) -> &Path {
        &self.store_path
    }

    /// Returns `true` only when the user must be prompted before uploading a crash report.
    pub const fn should_prompt_upload(consent: CrashConsentChoice) -> bool {
        matches!(consent, CrashConsentChoice::AskEveryTime)
    }

    pub fn consent(&self) -> Result<CrashConsentChoice, LlError> {
        Ok(self.load_data()?.consent)
    }

    pub fn set_consent(&self, consent: CrashConsentChoice) -> Result<(), LlError> {
        let mut data = self.load_data()?;
        data.consent = consent;
        self.save_data(&mut data)
    }

    /// Sanitizes and records a new crash summary locally, applying FIFO eviction to satisfy
    /// [`MAX_CRASH_REPORTS`] and [`MAX_CRASH_STORE_BYTES`].
    pub fn record_sanitized(
        &self,
        app_version: &str,
        platform: &str,
        panic_location: &str,
        raw_message: &str,
        raw_backtrace: &[String],
        created_at_ms: u64,
    ) -> Result<CrashSummaryRecord, LlError> {
        let seq = CRASH_ID_SEQ.fetch_add(1, Ordering::Relaxed);
        let id = format!("crash-{created_at_ms}-{seq}");

        let sanitized_location = sanitize_crash_text(panic_location);
        let sanitized_message = sanitize_crash_text(raw_message);

        // Enforce 8 KiB budget across the summary's sanitized text + backtrace frames.
        let mut remaining_budget = MAX_CRASH_SUMMARY_BYTES
            .saturating_sub(sanitized_location.len())
            .saturating_sub(sanitized_message.len());
        let mut backtrace_frames = Vec::new();
        for frame in raw_backtrace {
            if remaining_budget == 0 {
                break;
            }
            let clean = sanitize_crash_text(frame);
            if clean.len() <= remaining_budget {
                remaining_budget -= clean.len();
                backtrace_frames.push(clean);
            } else {
                backtrace_frames.push(truncate_utf8_bytes(&clean, remaining_budget));
                break;
            }
        }

        let record = CrashSummaryRecord {
            id,
            created_at_ms,
            app_version: app_version.to_owned(),
            platform: platform.to_owned(),
            panic_location: sanitized_location,
            sanitized_message,
            backtrace_frames,
        };

        let mut data = self.load_data()?;
        data.reports.push(record.clone());
        self.save_data(&mut data)?;
        Ok(record)
    }

    pub fn list_reports(&self) -> Result<Vec<CrashSummaryRecord>, LlError> {
        Ok(self.load_data()?.reports)
    }

    pub fn delete_report(&self, id: &str) -> Result<bool, LlError> {
        let mut data = self.load_data()?;
        let before = data.reports.len();
        data.reports.retain(|r| r.id != id);
        let removed = data.reports.len() < before;
        if removed {
            self.save_data(&mut data)?;
        }
        Ok(removed)
    }

    pub fn clear_all(&self) -> Result<(), LlError> {
        let mut data = self.load_data()?;
        data.reports.clear();
        self.save_data(&mut data)
    }

    /// Prepares a sanitized upload payload for `id` given the user's explicit per-report decision.
    ///
    /// Returns `Ok(None)` when:
    /// - `decision == CrashUploadDecision::Deny`, OR
    /// - persisted consent is [`CrashConsentChoice::NeverUpload`], OR
    /// - `id` does not exist in the local store.
    pub fn prepare_upload_payload(
        &self,
        id: &str,
        decision: CrashUploadDecision,
    ) -> Result<Option<CrashUploadPayload>, LlError> {
        if decision == CrashUploadDecision::Deny {
            return Ok(None);
        }

        let mut data = self.load_data()?;
        if data.consent == CrashConsentChoice::NeverUpload {
            return Ok(None);
        }

        let Some(existing) = data.reports.iter().find(|r| r.id == id).cloned() else {
            return Ok(None);
        };

        let consent_after = match decision {
            CrashUploadDecision::AllowOnce => data.consent,
            CrashUploadDecision::AlwaysAllow => {
                data.consent = CrashConsentChoice::AlwaysAllow;
                self.save_data(&mut data)?;
                CrashConsentChoice::AlwaysAllow
            }
            CrashUploadDecision::Deny => unreachable!(),
        };

        // Defense-in-depth: ensure every string leaving the process is sanitized.
        let sanitized_record = CrashSummaryRecord {
            id: existing.id,
            created_at_ms: existing.created_at_ms,
            app_version: existing.app_version,
            platform: existing.platform,
            panic_location: sanitize_crash_text(&existing.panic_location),
            sanitized_message: sanitize_crash_text(&existing.sanitized_message),
            backtrace_frames: existing
                .backtrace_frames
                .iter()
                .map(|f| sanitize_crash_text(f))
                .collect(),
        };

        let payload_json =
            serde_json::to_string(&sanitized_record.to_json_value()).map_err(|e| {
                LlError::with_detail(
                    ErrorCode::Internal,
                    format!("serialize upload payload: {e}"),
                )
            })?;

        Ok(Some(CrashUploadPayload {
            record: sanitized_record,
            consent_after,
            payload_json,
        }))
    }

    fn load_data(&self) -> Result<CrashStoreData, LlError> {
        if !self.store_path.exists() {
            return Ok(CrashStoreData::default());
        }
        let bytes = fs::read(&self.store_path).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("read crash store: {e}"))
        })?;
        Ok(CrashStoreData::from_json_bytes(&bytes).unwrap_or_default())
    }

    fn save_data(&self, data: &mut CrashStoreData) -> Result<(), LlError> {
        // FIFO eviction by count cap
        while data.reports.len() > MAX_CRASH_REPORTS {
            data.reports.remove(0);
        }

        // FIFO eviction by total serialized byte size cap (256 KiB)
        let mut bytes = data.to_json_bytes()?;
        while bytes.len() > MAX_CRASH_STORE_BYTES && !data.reports.is_empty() {
            data.reports.remove(0);
            bytes = data.to_json_bytes()?;
        }

        if let Some(parent) = self.store_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent).map_err(|e| {
                    LlError::with_detail(
                        ErrorCode::Internal,
                        format!("create crash store dir: {e}"),
                    )
                })?;
            }
        }

        let tmp_path = self.store_path.with_extension("json.tmp");
        fs::write(&tmp_path, &bytes).map_err(|e| {
            LlError::with_detail(ErrorCode::Internal, format!("write crash store tmp: {e}"))
        })?;
        fs::rename(&tmp_path, &self.store_path).map_err(|e| {
            let _ = fs::remove_file(&tmp_path);
            LlError::with_detail(ErrorCode::Internal, format!("commit crash store: {e}"))
        })?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_store_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("ll-crash-test-{tag}-{nanos}"))
            .join("crash-reports.json")
    }

    #[test]
    fn default_consent_is_ask_every_time_never_auto_upload() {
        assert_eq!(
            CrashConsentChoice::default(),
            CrashConsentChoice::AskEveryTime
        );
        assert!(CrashReportStore::should_prompt_upload(
            CrashConsentChoice::AskEveryTime
        ));
        assert!(!CrashReportStore::should_prompt_upload(
            CrashConsentChoice::AlwaysAllow
        ));
        assert!(!CrashReportStore::should_prompt_upload(
            CrashConsentChoice::NeverUpload
        ));

        let path = temp_store_path("default-consent");
        let store = CrashReportStore::new(path.clone());
        assert_eq!(store.consent().unwrap(), CrashConsentChoice::AskEveryTime);
        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn sanitize_crash_text_strips_all_pii_and_preserves_rust_frames() {
        let raw = concat!(
            "panicked at /Users/alice/dev/LightLive/crates/ll-updater/src/resume.rs:42\n",
            "win path: C:\\Users\\BobSmith\\AppData\\Local\\LightLive\\cache.db\n",
            "linux path: /home/charlie/config.json\n",
            "roomKey=ABCD-EFGH-JKLM-NPQR token=eyJhbGciOiJIUzI1NiJ9.secret password=\"hunter2\"\n",
            "Authorization: Bearer super_secret_token_999\n",
            "peer=192.168.1.42:8443 ipv6=[2001:db8::1]:443 raw_v6=fe80::1a2b:3c4d\n",
            "contact: alice.dev@example.com\n",
            "frame: ll_updater::resume::download_resumable at v1.2.3"
        );

        let clean = sanitize_crash_text(raw);

        assert!(!clean.contains("alice"), "macOS username leaked: {clean}");
        assert!(
            !clean.contains("BobSmith"),
            "Windows username leaked: {clean}"
        );
        assert!(!clean.contains("charlie"), "Linux username leaked: {clean}");
        assert!(
            !clean.contains("ABCD-EFGH-JKLM-NPQR"),
            "room key leaked: {clean}"
        );
        assert!(
            !clean.contains("eyJhbGciOiJIUzI1NiJ9"),
            "token leaked: {clean}"
        );
        assert!(!clean.contains("hunter2"), "password leaked: {clean}");
        assert!(
            !clean.contains("super_secret_token_999"),
            "bearer leaked: {clean}"
        );
        assert!(!clean.contains("192.168.1.42"), "IPv4 leaked: {clean}");
        assert!(
            !clean.contains("2001:db8::1"),
            "IPv6 bracketed leaked: {clean}"
        );
        assert!(
            !clean.contains("fe80::1a2b:3c4d"),
            "IPv6 raw leaked: {clean}"
        );
        assert!(
            !clean.contains("alice.dev@example.com"),
            "email leaked: {clean}"
        );

        // Useful technical context MUST survive
        assert!(clean.contains("/Users/[REDACTED]/dev/LightLive"));
        assert!(clean.contains("C:\\Users\\[REDACTED]\\AppData"));
        assert!(clean.contains("ll_updater::resume::download_resumable"));
        assert!(clean.contains("v1.2.3"));
    }

    #[test]
    fn sanitize_crash_text_truncates_utf8_to_8_kib() {
        let huge = "崩溃详情日志".repeat(2000);
        assert!(huge.len() > MAX_CRASH_SUMMARY_BYTES);
        let clean = sanitize_crash_text(&huge);
        assert!(clean.len() <= MAX_CRASH_SUMMARY_BYTES);
        assert!(clean.ends_with("...[truncated]"));
    }

    #[test]
    fn store_fifo_evicts_at_max_count_and_256kib_cap() {
        let path = temp_store_path("fifo-cap");
        let store = CrashReportStore::new(path.clone());

        for i in 0..25u64 {
            store
                .record_sanitized(
                    "3.0.0",
                    "macos",
                    "crates/ll-updater/src/lib.rs:10",
                    &format!("panic number {i}"),
                    &[format!("0: ll_updater::frame_{i}")],
                    1_700_000_000_000 + i,
                )
                .unwrap();
        }

        let reports = store.list_reports().unwrap();
        assert_eq!(reports.len(), MAX_CRASH_REPORTS);
        assert_eq!(reports.first().unwrap().sanitized_message, "panic number 5");
        assert_eq!(reports.last().unwrap().sanitized_message, "panic number 24");

        // Now test 256 KiB cap with large ~7.5 KiB records (40 * 7.5 KiB > 256 KiB)
        store.clear_all().unwrap();
        assert!(store.list_reports().unwrap().is_empty());

        let big_msg = "X".repeat(7_500);
        for i in 0..45u64 {
            store
                .record_sanitized(
                    "3.0.0",
                    "windows",
                    "src/main.rs:99",
                    &format!("entry-{i}-{big_msg}"),
                    &[],
                    1_700_000_001_000 + i,
                )
                .unwrap();
        }
        let disk_bytes = fs::read(&path).unwrap().len();
        assert!(
            disk_bytes <= MAX_CRASH_STORE_BYTES,
            "store exceeded 256 KiB cap: {disk_bytes} bytes"
        );
        assert!(store.list_reports().unwrap().len() <= MAX_CRASH_REPORTS);

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn consent_and_prepare_upload_payload_three_choices() {
        let path = temp_store_path("consent-upload");
        let store = CrashReportStore::new(path.clone());
        let rec = store
            .record_sanitized(
                "3.0.0",
                "macos",
                "/Users/alice/app.rs:12",
                "panic with roomKey=ABCD-1234-EFGH-5678",
                &["0: ll_updater::resume::step".to_owned()],
                1_700_000_000_100,
            )
            .unwrap();

        // 1. Deny -> None, consent remains AskEveryTime
        assert!(store
            .prepare_upload_payload(&rec.id, CrashUploadDecision::Deny)
            .unwrap()
            .is_none());
        assert_eq!(store.consent().unwrap(), CrashConsentChoice::AskEveryTime);

        // 2. AllowOnce -> returns sanitized payload, consent remains AskEveryTime
        let once = store
            .prepare_upload_payload(&rec.id, CrashUploadDecision::AllowOnce)
            .unwrap()
            .expect("AllowOnce should produce upload payload");
        assert_eq!(once.consent_after, CrashConsentChoice::AskEveryTime);
        assert!(!once.payload_json.contains("alice"));
        assert!(!once.payload_json.contains("ABCD-1234-EFGH-5678"));
        assert_eq!(store.consent().unwrap(), CrashConsentChoice::AskEveryTime);

        // 3. AlwaysAllow -> persists AlwaysAllow and returns payload
        let always = store
            .prepare_upload_payload(&rec.id, CrashUploadDecision::AlwaysAllow)
            .unwrap()
            .expect("AlwaysAllow should produce upload payload");
        assert_eq!(always.consent_after, CrashConsentChoice::AlwaysAllow);
        assert_eq!(store.consent().unwrap(), CrashConsentChoice::AlwaysAllow);

        // 4. NeverUpload -> blocks all uploads even if AllowOnce/AlwaysAllow is called
        store.set_consent(CrashConsentChoice::NeverUpload).unwrap();
        assert!(store
            .prepare_upload_payload(&rec.id, CrashUploadDecision::AllowOnce)
            .unwrap()
            .is_none());

        // 5. Delete single report
        assert!(store.delete_report(&rec.id).unwrap());
        assert!(!store.delete_report(&rec.id).unwrap());
        assert!(store.list_reports().unwrap().is_empty());

        let _ = fs::remove_dir_all(path.parent().unwrap());
    }
}
