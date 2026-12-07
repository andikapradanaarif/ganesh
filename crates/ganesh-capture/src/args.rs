//! Minimal CLI flag parser shared by every ganesh-capture subcommand.
//! Unknown flags are hard errors — silent drops are how capture loses memory.

/// Minimal flag parser: --flag value pairs and presence flags. Unknown flags
/// are errors — silent drops are how capture loses memory.
pub(crate) struct Args {
    pub(crate) map: std::collections::HashMap<String, String>,
}

/// Strict parsing: every flag requires a value UNLESS it is declared
/// boolean. A value flag followed by another flag or end-of-input is a hard
/// error — the pre-split parser rejected these as malformed, and silently
/// substituting a value ("true" or the next flag's name) writes meaningless
/// memory durably, the exact failure capture exists to prevent.
pub(crate) fn parse(args: &[String], booleans: &[&str]) -> Result<Args, String> {
    parse_repeatable(args, booleans, &[])
}

/// `repeatable` declares flags whose repeated occurrences accumulate
/// (comma-joined, matching csv() semantics) rather than silently
/// overwriting — a HashMap overwrite drops the earlier value with no sign
/// of loss. Non-repeatable duplicates are hard errors for the same reason.
pub(crate) fn parse_repeatable(args: &[String], booleans: &[&str], repeatable: &[&str]) -> Result<Args, String> {
    let mut map = std::collections::HashMap::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if !a.starts_with("--") {
            return Err(format!("unexpected positional argument: {a}"));
        }
        let key = a.trim_start_matches('-').to_string();
        if booleans.contains(&key.as_str()) {
            map.insert(key, "true".to_string());
            i += 1;
        } else {
            if i + 1 >= args.len() || args[i + 1].starts_with("--") {
                return Err(format!("flag --{key} requires a value"));
            }
            let value = args[i + 1].clone();
            if let Some(existing) = map.get(&key) {
                if repeatable.contains(&key.as_str()) {
                    let merged = format!("{existing},{value}");
                    map.insert(key, merged);
                } else {
                    return Err(format!("flag --{key} given twice"));
                }
            } else {
                map.insert(key, value);
            }
            i += 2;
        }
    }
    Ok(Args { map })
}

impl Args {
    pub(crate) fn get(&self, k: &str) -> Option<&str> {
        self.map.get(k).map(String::as_str)
    }
    pub(crate) fn need(&self, k: &str) -> Result<&str, String> {
        self.get(k).ok_or_else(|| format!("--{k} is required"))
    }
    pub(crate) fn has(&self, k: &str) -> bool {
        self.map.contains_key(k)
    }
    pub(crate) fn csv(&self, k: &str) -> Vec<String> {
        self.get(k)
            .map(|v| v.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect())
            .unwrap_or_default()
    }
}


pub(crate) fn unknown_flag(kind: &str, parsed: &Args) -> Option<String> {
    let (_, allowed) = KIND_FLAGS.iter().find(|(k, _)| *k == kind)?;
    parsed
        .map
        .keys()
        .find(|key| !COMMON_FLAGS.contains(&key.as_str()) && !allowed.contains(&key.as_str()))
        .cloned()
}

/// Dead-letter classification: true when the failure is provably permanent
/// and retrying can never deliver the event. The server's structured
/// error_kind is authoritative — validation is byte-state (permanent),
/// grounding is world-state ordering-transience (retry). Substring matching
/// on human error text is spoofable through user-controlled input echoed
/// into messages, so it survives only as a fallback for pre-contract servers.
pub(crate) fn permanent_failure(last_error: &str, error_kind: Option<&str>) -> bool {
    let is400 = last_error.starts_with("http 400");
    let conflict = last_error.starts_with("http 409");
    let validation400 = match error_kind {
        Some("validation") => is400,
        Some("grounding") => false,
        _ => is400 && !last_error.contains("not usable"),
    };
    validation400 || conflict
}

pub(crate) const COMMON_FLAGS: &[&str] = &["spool", "project", "event-id", "url"];

pub(crate) const KIND_FLAGS: &[(&str, &[&str])] = &[
    ("checkpoint", &["objective", "verification-status", "scope", "completed-work", "last-verified-action", "blocker", "next-step", "workspace-rev", "supersedes", "supports", "occurred-at"]),
    ("lesson", &["category", "scope", "use-when", "check-locally", "what-was-tried", "outcome", "verification-status", "audience", "supports", "supersedes", "claim-key", "occurred-at"]),
    ("evidence", &["article-id", "title", "occurred-at", "text", "text-file", "scope", "source-type", "supersedes", "claim-key"]),
];

pub(crate) fn validate_header_name(name: &str, flag: &str) -> Result<(), String> {
    if name.is_empty() || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(format!("{flag} must be an ASCII header token using only [A-Za-z0-9-]"));
    }
    let lower = name.to_ascii_lowercase();
    let auth_or_reserved = lower.contains("authorization")
        || lower.contains("api-key")
        || lower.contains("apikey")
        || lower == "auth"
        || lower.starts_with("x-auth")
        || matches!(lower.as_str(), "cookie" | "set-cookie" | "content-type" | "user-agent" | "host" | "content-length");
    if auth_or_reserved {
        return Err(format!("{flag} must not override authentication or reserved HTTP headers"));
    }
    Ok(())
}

pub(crate) fn validate_session_id(value: &str, flag: &str) -> Result<(), String> {
    if value.is_empty() || value.len() > 200 || !value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        return Err(format!("{flag} must be 1-200 ASCII characters using only [A-Za-z0-9-]"));
    }
    Ok(())
}

pub(crate) fn validate_session_flags(parsed: &Args) -> Result<(), String> {
    match (parsed.get("session-header"), parsed.get("session-id")) {
        (Some(header), Some(id)) => {
            validate_header_name(header, "--session-header")?;
            validate_session_id(id, "--session-id")?;
            Ok(())
        }
        (None, None) => Ok(()),
        _ => Err("--session-header and --session-id must be provided together".to_string()),
    }
}
