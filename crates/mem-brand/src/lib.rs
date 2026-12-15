//! Centralized brand constants, environment-variable resolution and key
//! masking for the memory workspace. Zero dependencies — `std` only — so
//! every crate (including the lightweight zero-model binaries) can import
//! brand identifiers from exactly one file, and any future rebrand edits
//! one small crate instead of the whole tree.
//!
//! Environment resolution is dual-prefix: every lookup honors the primary
//! `MEM_*` variable first and falls back to the legacy `GANESH_*` variable,
//! so pre-rename deployments, scripts and CI keep working unchanged.

/// Display / application name.
pub const APP_NAME: &str = "mem";
/// Primary environment-variable prefix.
pub const ENV_PREFIX: &str = "MEM";
/// Legacy environment-variable prefix, honored as fallback everywhere.
pub const LEGACY_ENV_PREFIX: &str = "GANESH";
/// Canonical wire header name for API-key authentication (clients/UI).
pub const AUTH_HEADER: &str = "X-Api-Key";
/// Lowercase canonical wire header, for case-normalized comparisons.
pub const AUTH_HEADER_LOWER: &str = "x-api-key";
/// Legacy pre-rename wire header, still accepted as a fallback.
pub const LEGACY_AUTH_HEADER: &str = "X-Ganesh-Key";
/// Lowercase legacy wire header.
pub const LEGACY_AUTH_HEADER_LOWER: &str = "x-ganesh-key";
/// Generated API-key prefix.
pub const KEY_PREFIX: &str = "mem_";
/// Legacy generated API-key prefix, recognized when masking.
pub const LEGACY_KEY_PREFIX: &str = "gns_";
/// Default per-user home state directory name.
pub const DEFAULT_HOME_DIR_NAME: &str = ".mem";
/// Default SQLite database filename.
pub const DEFAULT_DB_FILENAME: &str = "mem.db";
/// Server binary name.
pub const SERVER_BIN: &str = "mem-server";
/// MCP bridge binary name.
pub const MCP_BIN: &str = "mem-mcp";
/// Capture binary name.
pub const CAPTURE_BIN: &str = "mem-capture";
/// Bench harness binary name.
pub const BENCH_BIN: &str = "mem-bench";
/// Corpus-tool binary name.
pub const CORPUS_TOOL_BIN: &str = "mem-corpus-tool";
/// Capture client user-agent.
pub const CAPTURE_USER_AGENT: &str = "mem-capture/0.1";
/// Corpus snapshot user-agent.
pub const CORPUS_USER_AGENT: &str = "mem-corpus-snapshot/2.0 (offline retrieval research fixture)";

/// Resolve an environment variable by suffix: `MEM_<suffix>` first, then
/// the legacy `GANESH_<suffix>`. Returns the first variable that is set —
/// including an empty value, matching `std::env::var` semantics exactly;
/// use [`env_var_nonempty`] when empty should mean unset.
pub fn env_var(suffix: &str) -> Result<String, std::env::VarError> {
    let primary = format!("{ENV_PREFIX}_{suffix}");
    match std::env::var(&primary) {
        Ok(value) => Ok(value),
        Err(primary_err) => {
            let legacy = format!("{LEGACY_ENV_PREFIX}_{suffix}");
            match std::env::var(&legacy) {
                Ok(value) => Ok(value),
                Err(_) => Err(primary_err),
            }
        }
    }
}

/// Resolve an environment variable by suffix, treating empty or
/// whitespace-only values as unset: trimmed non-empty `MEM_<suffix>` first,
/// then trimmed non-empty legacy `GANESH_<suffix>`.
pub fn env_var_nonempty(suffix: &str) -> Option<String> {
    for name in [format!("{ENV_PREFIX}_{suffix}"), format!("{LEGACY_ENV_PREFIX}_{suffix}")] {
        if let Ok(value) = std::env::var(&name) {
            let trimmed = value.trim();
            if !trimmed.is_empty() {
                return Some(value);
            }
        }
    }
    None
}

/// Resolve a boolean feature flag by suffix, preserving the workspace's
/// established semantics: when the flag defaults on (`default_on == true`),
/// anything except `"0"` enables it; when it defaults off, only a truthy
/// value (`"1"` or a non-zero-ish non-empty value other than `"0"` —
/// matching the historical opt-in parse) enables it. `MEM_<suffix>` takes
/// precedence over `GANESH_<suffix>`; the first variable that is set at all
/// decides, so a primary `"0"` correctly overrides a legacy `"1"`.
pub fn env_flag_enabled(suffix: &str, default_on: bool) -> bool {
    let value = [format!("{ENV_PREFIX}_{suffix}"), format!("{LEGACY_ENV_PREFIX}_{suffix}")]
        .iter()
        .find_map(|name| std::env::var(name).ok());
    match (value, default_on) {
        (Some(v), true) => v != "0",
        (Some(v), false) => !v.is_empty() && v != "0",
        (None, default) => default,
    }
}

/// Mask an API key for display: `mem_*` keys as `mem_****<tail>`, legacy
/// `gns_*` keys as `gns_****<tail>`, and any other shape without leaking
/// the prefix or the secret body — only the final four characters survive,
/// and short keys mask to a bare asterisk run.
pub fn mask_key(key: &str) -> String {
    let tail = |k: &str| {
        if k.len() > 4 {
            k[k.len() - 4..].to_string()
        } else {
            String::new()
        }
    };
    if let Some(rest) = key.strip_prefix(KEY_PREFIX) {
        let _ = rest;
        return format!("{KEY_PREFIX}****{}", tail(key));
    }
    if key.starts_with(LEGACY_KEY_PREFIX) {
        return format!("{LEGACY_KEY_PREFIX}****{}", tail(key));
    }
    if key.len() > 4 {
        format!("****{}", tail(key))
    } else {
        "****".to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Env-var tests mutate process state, so they run serialized within
    /// this one test function — never in parallel siblings.
    #[test]
    fn dual_prefix_resolution_and_precedence() {
        let suffix = "BRAND_TEST_RESOLUTION";
        let primary = format!("{ENV_PREFIX}_{suffix}");
        let legacy = format!("{LEGACY_ENV_PREFIX}_{suffix}");
        std::env::remove_var(&primary);
        std::env::remove_var(&legacy);

        // Neither set: resolution fails, nonempty is None, flags default.
        assert!(env_var(suffix).is_err());
        assert_eq!(env_var_nonempty(suffix), None);
        assert!(env_flag_enabled(suffix, true));
        assert!(!env_flag_enabled(suffix, false));

        // Legacy fallback works when primary is unset.
        std::env::set_var(&legacy, "legacy-value");
        assert_eq!(env_var(suffix).unwrap(), "legacy-value");
        assert_eq!(env_var_nonempty(suffix).unwrap(), "legacy-value");

        // Primary takes precedence over legacy.
        std::env::set_var(&primary, "primary-value");
        assert_eq!(env_var(suffix).unwrap(), "primary-value");
        assert_eq!(env_var_nonempty(suffix).unwrap(), "primary-value");

        // Whitespace-only values count as unset for nonempty resolution.
        std::env::set_var(&primary, "   ");
        assert_eq!(env_var_nonempty(suffix).unwrap(), "legacy-value");
        std::env::remove_var(&legacy);
        assert_eq!(env_var_nonempty(suffix), None);

        // Flags: primary decides even when it disables over a legacy enable.
        std::env::set_var(&legacy, "1");
        std::env::set_var(&primary, "0");
        assert!(!env_flag_enabled(suffix, true), "primary 0 overrides legacy 1");
        std::env::remove_var(&primary);
        assert!(env_flag_enabled(suffix, true), "legacy 1 keeps default-on flag on");
        assert!(env_flag_enabled(suffix, false), "legacy 1 enables default-off flag");
        std::env::set_var(&legacy, "0");
        assert!(!env_flag_enabled(suffix, true), "explicit 0 disables even a default-on flag");

        std::env::remove_var(&primary);
        std::env::remove_var(&legacy);
    }

    #[test]
    fn mask_key_shapes() {
        assert_eq!(mask_key("mem_abcdefghijkl"), "mem_****ijkl");
        assert_eq!(mask_key("gns_abcdefghijkl"), "gns_****ijkl");
        assert_eq!(mask_key("some-other-secret-value"), "****alue");
        assert_eq!(mask_key("abc"), "****");
        // The masked forms never leak the secret body.
        let masked = mask_key("mem_secret-body-here");
        assert!(!masked.contains("secret"));
    }
}
