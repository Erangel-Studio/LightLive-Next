use std::sync::OnceLock;

use ll_proto::DiagnosticReport;
use regex::Regex;

/// Sensitive runtime values that MUST NEVER appear in exported diagnostics.
#[derive(Debug, Default)]
pub struct SensitiveSecrets {
    pub raw_key: Option<String>,
    pub nicknames: Vec<String>,
    pub chat_snippets: Vec<String>,
}

fn ipv4_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(?:\d{1,3}\.){3}\d{1,3}\b").expect("ipv4 regex"))
}

fn user_path_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(/Users/[^/\s\x22]+|/home/[^/\s\x22]+|[A-Z]:\\+Users\\+[^\\\s\x22]+)")
            .expect("path regex")
    })
}

fn turn_cred_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(a=ice-pwd:[^\s\x22]+|credential\x22\s*:\s*\x22[^\x22]+\x22)")
            .expect("cred regex")
    })
}

/// Audits and redacts serialized diagnostic JSON. Returns `(sanitized_json, hit_count)`.
pub fn audit_and_redact(raw_json: &str, secrets: &SensitiveSecrets) -> (String, usize) {
    let mut out = raw_json.to_owned();
    let mut hits = 0usize;

    if let Some(key) = &secrets.raw_key {
        if !key.is_empty() && out.contains(key.as_str()) {
            hits += 1;
            out = out.replace(key.as_str(), "[REDACTED]");
        }
    }
    for nick in &secrets.nicknames {
        if nick.chars().count() >= 2 && out.contains(nick.as_str()) {
            hits += 1;
            out = out.replace(nick.as_str(), "[REDACTED]");
        }
    }
    for snippet in &secrets.chat_snippets {
        if snippet.chars().count() >= 4 && out.contains(snippet.as_str()) {
            hits += 1;
            out = out.replace(snippet.as_str(), "[REDACTED]");
        }
    }

    for re in [ipv4_re(), user_path_re(), turn_cred_re()] {
        if re.is_match(&out) {
            hits += 1;
            out = re.replace_all(&out, "[REDACTED]").into_owned();
        }
    }

    (out, hits)
}

/// Serializes an allowlisted `DiagnosticReport` and runs second-layer redaction audit.
pub fn export_sanitized_json(report: &DiagnosticReport, secrets: &SensitiveSecrets) -> String {
    let raw = serde_json::to_string_pretty(report).unwrap_or_else(|_| "{}".to_owned());
    let (sanitized, _) = audit_and_redact(&raw, secrets);
    sanitized
}

#[cfg(test)]
mod tests {
    use super::*;
    use ll_proto::{DiagTimelineEntry, MicPermState};

    #[test]
    fn redacts_keys_nicknames_paths_ips_and_turn_creds() {
        let dirty = r#"{"note":"key=ABCD-1234 nick=KingShing ip=203.0.113.42 path=/Users/admin/Desktop/a.txt win=C:\\Users\\bob\\foo a=ice-pwd:supersecret"}"#;
        let secrets = SensitiveSecrets {
            raw_key: Some("ABCD-1234".into()),
            nicknames: vec!["KingShing".into()],
            chat_snippets: vec![],
        };
        let (clean, hits) = audit_and_redact(dirty, &secrets);
        assert!(hits >= 5);
        for forbidden in ["ABCD-1234", "KingShing", "203.0.113.42", "/Users/admin", "C:\\\\Users\\\\bob", "supersecret"] {
            assert!(!clean.contains(forbidden), "Leaked {forbidden}: {clean}");
        }
    }

    #[test]
    fn clean_allowlist_report_has_zero_hits() {
        let report = DiagnosticReport {
            schema_version: 1,
            generated_at_utc: "2026-12-25T10:30:00Z".into(),
            app_version: "1.0.0".into(),
            os: "macos".into(),
            os_version: "15.2".into(),
            arch: "aarch64".into(),
            in_room: true,
            peer_count: 3,
            role: "viewer".into(),
            share_active: true,
            control_active: false,
            muted: true,
            mic_perm: MicPermState::Granted,
            aec_active: true,
            ns_active: true,
            agc_active: true,
            output_switched_count: 1,
            media: None,
            timeline: vec![DiagTimelineEntry {
                ts_offset_ms: 0,
                level: "info".into(),
                event: "room.joined".into(),
                code: None,
            }],
        };
        let secrets = SensitiveSecrets {
            raw_key: Some("MY-SECRET-KEY".into()),
            nicknames: vec!["rztong".into(), "sunowind".into()],
            chat_snippets: vec!["秘密聊天内容".into()],
        };
        let raw = serde_json::to_string_pretty(&report).unwrap();
        let (clean, hits) = audit_and_redact(&raw, &secrets);
        assert_eq!(hits, 0);
        assert!(!clean.contains("MY-SECRET-KEY"));
    }
}
