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

fn ipv6_re() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:[0-9a-f]{0,4}:){2,}[0-9a-f:.]*(?:%[A-Za-z0-9_.-]+)?")
            .expect("ipv6 candidate regex")
    })
}

fn redact_text(text: &str, secrets: &SensitiveSecrets, hits: &mut usize) -> String {
    let mut out = text.to_owned();
    for secret in secrets
        .raw_key
        .iter()
        .chain(secrets.nicknames.iter())
        .chain(secrets.chat_snippets.iter())
    {
        if !secret.is_empty() && out.contains(secret.as_str()) {
            *hits += 1;
            out = out.replace(secret.as_str(), "[REDACTED]");
        }
    }

    out = ipv6_re()
        .replace_all(&out, |capture: &regex::Captures<'_>| {
            let candidate = capture.get(0).expect("entire match").as_str();
            let address = candidate.split('%').next().unwrap_or(candidate);
            if address.parse::<std::net::Ipv6Addr>().is_ok() {
                *hits += 1;
                "[REDACTED]".to_owned()
            } else {
                candidate.to_owned()
            }
        })
        .into_owned();

    for re in [ipv4_re(), user_path_re(), turn_cred_re()] {
        if re.is_match(&out) {
            *hits += 1;
            out = re.replace_all(&out, "[REDACTED]").into_owned();
        }
    }
    out
}

fn sensitive_field(name: &str) -> bool {
    let normalized: String = name
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(char::to_lowercase)
        .collect();
    matches!(
        normalized.as_str(),
        "credential"
            | "password"
            | "resumetoken"
            | "roomkey"
            | "rawroomkey"
            | "authorization"
            | "icepwd"
            | "secret"
            | "accesstoken"
    )
}

fn redact_value(value: &mut serde_json::Value, secrets: &SensitiveSecrets, hits: &mut usize) {
    match value {
        serde_json::Value::String(text) => *text = redact_text(text, secrets, hits),
        serde_json::Value::Array(items) => {
            for item in items {
                redact_value(item, secrets, hits);
            }
        }
        serde_json::Value::Object(fields) => {
            for (key, value) in fields {
                if sensitive_field(key) {
                    if !value.is_null() {
                        *hits += 1;
                        *value = serde_json::Value::String("[REDACTED]".to_owned());
                    }
                } else {
                    redact_value(value, secrets, hits);
                }
            }
        }
        _ => {}
    }
}

/// Audits and redacts serialized diagnostic JSON. Parses first so escaped
/// strings and credentials cannot leak or corrupt the exported JSON structure.
pub fn audit_and_redact(raw_json: &str, secrets: &SensitiveSecrets) -> (String, usize) {
    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(raw_json) else {
        return ("{}".to_owned(), 1);
    };
    let mut hits = 0usize;
    redact_value(&mut value, secrets, &mut hits);
    (
        serde_json::to_string_pretty(&value).unwrap_or_else(|_| "{}".to_owned()),
        hits,
    )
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
        for forbidden in [
            "ABCD-1234",
            "KingShing",
            "203.0.113.42",
            "/Users/admin",
            "C:\\\\Users\\\\bob",
            "supersecret",
        ] {
            assert!(!clean.contains(forbidden), "Leaked {forbidden}: {clean}");
        }
    }

    #[test]
    fn escaped_secrets_ipv6_and_credentials_remain_valid_json() {
        let raw = serde_json::json!({
            "note": "guest Alice\\guest at [2001:db8::1] /home/private/test and text: secret\nline",
            "authorization": "Bearer synthetic",
            "nested": {"credential":"dummy-token"},
            "time": "12:30:45",
        })
        .to_string();
        let secrets = SensitiveSecrets {
            raw_key: None,
            nicknames: vec!["Alice\\guest".into()],
            chat_snippets: vec!["secret\nline".into()],
        };
        let (clean, hits) = audit_and_redact(&raw, &secrets);
        assert!(hits >= 5);
        let parsed: serde_json::Value =
            serde_json::from_str(&clean).expect("redacted report remains JSON");
        assert_eq!(parsed["time"], "12:30:45");
        assert_eq!(parsed["authorization"], "[REDACTED]");
        assert_eq!(parsed["nested"]["credential"], "[REDACTED]");
        for forbidden in [
            "Alice",
            "2001:db8",
            "/home/private",
            "secret",
            "dummy-token",
            "Bearer synthetic",
        ] {
            assert!(
                !clean.contains(forbidden),
                "leaked synthetic secret {forbidden}"
            );
        }
        assert_eq!(
            audit_and_redact("invalid raw secret", &secrets),
            ("{}".to_owned(), 1)
        );
    }

    #[test]
    fn clean_allowlist_report_has_zero_hits() {
        let report = DiagnosticReport {
            schema_version: 1,
            generated_at_utc: "2026-12-25T10:30:00Z".into(),
            app_version: "1.0.0".into(),
            commit_id: "test-commit".into(),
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
            voice_processing: None,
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
