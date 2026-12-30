//! `mem-bench verify-models`: certified-model checksum verification shared by
//! local development and CI. Uses the workspace's streamed sha256 helper so
//! macOS and Linux verify byte-identical artifacts with zero shell tooling
//! differences.

use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CertifiedManifest {
    pub version: String,
    pub models: std::collections::BTreeMap<String, CertifiedModel>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CertifiedModel {
    pub default_dir: String,
    pub files: Vec<CertifiedFile>,
    /// Whether a `mem_model.json` manifest inside the model directory is a
    /// certified part of the artifact set. Default false: an uncertified
    /// manifest silently overrides inference-affecting parameters (passage
    /// tokens, thresholds, prefixes), so its mere presence must fail
    /// certification unless the manifest explicitly certifies it.
    #[serde(default)]
    pub allow_manifest: bool,
    /// The exact runtime identity (`mem_core::{embed,rerank,qa_verify}::model_hash`)
    /// the certified artifacts must produce — pins the EFFECTIVE
    /// configuration, not just the bytes on disk.
    #[serde(default)]
    pub expected_runtime_hash: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct CertifiedFile {
    pub path: String,
    pub bytes: u64,
    pub sha256: String,
}

/// Manifest entries are plain file names inside the model directory — any
/// separator or parent reference is a path-traversal attack against the
/// verifier and rejected before a single byte is read.
fn path_is_safe(name: &str) -> bool {
    !name.is_empty()
        && !name.contains("..")
        && !name.contains('/')
        && !name.contains('\\')
        && !std::path::Path::new(name).is_absolute()
}

fn sha256_is_canonical(hex: &str) -> bool {
    hex.len() == 64 && hex.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// Structural validation happens once up front — a malformed manifest fails
/// wholesale before any file byte is read, so a corrupted manifest can never
/// produce a confusing partial verification receipt.
fn validate_manifest_structure(manifest: &CertifiedManifest) -> Vec<String> {
    let mut errors = Vec::new();
    if manifest.models.is_empty() {
        errors.push("manifest has an empty `models` map — nothing to certify".to_string());
    }
    for (name, model) in &manifest.models {
        if !matches!(name.as_str(), "embedder" | "reranker" | "qa_verifier") {
            errors.push(format!("unknown model key `{name}` — only embedder, reranker, qa_verifier are certified"));
        }
        if model.files.is_empty() {
            errors.push(format!("model `{name}` has an empty `files` list — a vacuous certification is not a certification"));
        }
        if model.allow_manifest && !model.files.iter().any(|f| f.path == "mem_model.json") {
            errors.push(format!(
                "model `{name}` sets allow_manifest=true but does not list `mem_model.json` in `files` — an allowed manifest must be checksummed like every other artifact"
            ));
        }
        let mut seen = std::collections::HashSet::new();
        for entry in &model.files {
            if !seen.insert(entry.path.clone()) {
                errors.push(format!("model `{name}` lists duplicate file path `{}`", entry.path));
            }
            if !sha256_is_canonical(&entry.sha256) {
                errors.push(format!("model `{name}` file `{}` has malformed sha256 — must be 64 lowercase hex characters", entry.path));
            }
        }
    }
    errors
}

fn verify_one_file(dir: &str, entry: &CertifiedFile) -> Result<(), String> {
    if !path_is_safe(&entry.path) {
        return Err(format!("unsafe manifest path rejected: `{}`", entry.path));
    }
    let full = std::path::Path::new(dir).join(&entry.path);
    // symlink_metadata: a symlink inside the model directory can point
    // outside it and have its target's bytes certified as the artifact's —
    // reject links outright rather than follow them.
    let meta = std::fs::symlink_metadata(&full).map_err(|e| format!("{}: missing or unreadable ({e})", full.display()))?;
    if meta.file_type().is_symlink() {
        return Err(format!("{}: symlinks are never certified artifacts", full.display()));
    }
    if !meta.is_file() {
        return Err(format!("{}: not a regular file", full.display()));
    }
    if meta.len() != entry.bytes {
        return Err(format!("{}: size mismatch — expected {} bytes, found {}", full.display(), entry.bytes, meta.len()));
    }
    let (len, hex) = mem_core::model_manifest::stream_sha256_file_with_len(&full)
        .map_err(|e| format!("{}: sha256 streaming failed ({e})", full.display()))?;
    if len != entry.bytes {
        return Err(format!("{}: streamed length {} != expected {}", full.display(), len, entry.bytes));
    }
    if hex != entry.sha256 {
        return Err(format!("{}: sha256 mismatch — expected {}, found {}", full.display(), entry.sha256, hex));
    }
    Ok(())
}

pub(crate) struct VerifyDirs {
    pub embedder: Option<String>,
    pub reranker: Option<String>,
    pub qa_verifier: Option<String>,
}

fn resolve_dir(explicit: &Option<String>, env_key: &str, default_dir: &str) -> String {
    if let Some(d) = explicit {
        return d.clone();
    }
    if let Ok(d) = mem_brand::env_var(env_key) {
        return d;
    }
    default_dir.to_string()
}

/// Verify every listed file in every listed model directory. Returns the
/// verification receipt on success or the full list of diagnostics — a partial
/// pass is impossible by construction because errors accumulate instead of
/// short-circuiting into a confusing single first-failure.
/// `require_all_roles` makes certification exhaustive: a manifest missing
/// any of the three inference roles would silently certify a degraded
/// pipeline (no dense recall, no reranking, or no QA verification) as clean.
pub(crate) fn verify_manifest(manifest_path: &str, dirs: &VerifyDirs, require_all_roles: bool) -> Result<Value, Vec<String>> {
    let text = std::fs::read_to_string(manifest_path).map_err(|e| vec![format!("{manifest_path}: unreadable manifest ({e})")])?;
    let manifest: CertifiedManifest = serde_json::from_str(&text).map_err(|e| vec![format!("{manifest_path}: invalid JSON ({e})")])?;
    if manifest.version != "certified-models.v1" {
        return Err(vec![format!("{manifest_path}: unsupported version `{}`", manifest.version)]);
    }
    let mut errors = validate_manifest_structure(&manifest);
    if require_all_roles {
        for role in ["embedder", "reranker", "qa_verifier"] {
            if !manifest.models.contains_key(role) {
                errors.push(format!("manifest is missing required role `{role}` (--require-all-roles)"));
                continue;
            }
            // Strict certification also pins the EFFECTIVE runtime identity:
            // a role without a non-empty `expected_runtime_hash` would
            // certify whatever configuration happened to load — including
            // inference-affecting env overrides — as clean.
            let pin = manifest.models[role].expected_runtime_hash.as_deref().unwrap_or("");
            if pin.trim().is_empty() {
                errors.push(format!(
                    "role `{role}` must declare a non-empty expected_runtime_hash under --require-all-roles"
                ));
            }
        }
    }
    let mut model_reports = serde_json::Map::new();
    for (name, model) in &manifest.models {
        // Unknown keys are structural errors reported above; verification
        // skips them rather than consulting an empty env-var name.
        let Some((env_key, explicit)) = (match name.as_str() {
            "embedder" => Some(("EMBEDDER_MODEL_DIR", &dirs.embedder)),
            "reranker" => Some(("RERANKER_MODEL_DIR", &dirs.reranker)),
            "qa_verifier" => Some(("QA_VERIFIER_MODEL_DIR", &dirs.qa_verifier)),
            _ => None,
        }) else {
            continue;
        };
        let dir = resolve_dir(explicit, env_key, &model.default_dir);
        // Uncertified manifest rejection: a `mem_model.json` appearing in a
        // directory whose certification does not allow it silently rewrites
        // inference-affecting parameters at load time. symlink_metadata
        // catches even a symlinked manifest — a link to an outside file is
        // still an uncertified override.
        if !model.allow_manifest {
            let manifest_path_in_dir = std::path::Path::new(&dir).join("mem_model.json");
            if let Ok(meta) = std::fs::symlink_metadata(&manifest_path_in_dir) {
                let kind = if meta.file_type().is_symlink() { "symlinked" } else { "uncertified" };
                errors.push(format!(
                    "[{name}] {kind} mem_model.json present in {} while allow_manifest=false — remove it or certify it in the manifest",
                    manifest_path_in_dir.display()
                ));
            }
        }
        let mut verified = 0usize;
        for entry in &model.files {
            match verify_one_file(&dir, entry) {
                Ok(()) => verified += 1,
                Err(e) => errors.push(format!("[{name}] {e}")),
            }
        }
        model_reports.insert(
            name.clone(),
            json!({
                "dir": dir,
                "files_verified": verified,
                "files_expected": model.files.len(),
                "verified": verified == model.files.len(),
                "allow_manifest": model.allow_manifest,
                "expected_runtime_hash": model.expected_runtime_hash,
            }),
        );
    }
    if errors.is_empty() {
        Ok(json!({
            "version": "certified-models-verification.v1",
            "status": "verified",
            "manifest": manifest_path,
            "models": Value::Object(model_reports),
        }))
    } else {
        Err(errors)
    }
}

pub(crate) fn run_verify_models(args: &[String]) -> i32 {
    let mut manifest = ".github/certified-models.json".to_string();
    let mut dirs = VerifyDirs { embedder: None, reranker: None, qa_verifier: None };
    let mut require_all_roles = false;
    let mut j = 0;
    let value = |j: usize, flag: &str| -> String {
        args.get(j + 1).cloned().unwrap_or_else(|| {
            eprintln!("missing value for {flag}");
            std::process::exit(2);
        })
    };
    while j < args.len() {
        match args[j].as_str() {
            "--manifest" => {
                manifest = value(j, "--manifest");
                j += 2;
            }
            "--embedder-dir" => {
                dirs.embedder = Some(value(j, "--embedder-dir"));
                j += 2;
            }
            "--reranker-dir" => {
                dirs.reranker = Some(value(j, "--reranker-dir"));
                j += 2;
            }
            "--qa-dir" => {
                dirs.qa_verifier = Some(value(j, "--qa-dir"));
                j += 2;
            }
            "--require-all-roles" => {
                require_all_roles = true;
                j += 1;
            }
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }
    match verify_manifest(&manifest, &dirs, require_all_roles) {
        Ok(receipt) => {
            println!("{}", serde_json::to_string_pretty(&receipt).expect("serialize receipt"));
            0
        }
        Err(errors) => {
            for e in &errors {
                eprintln!("verify-models: {e}");
            }
            eprintln!("verify-models: FAILED ({} problem{})", errors.len(), if errors.len() == 1 { "" } else { "s" });
            2
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_file(dir: &std::path::Path, name: &str, bytes: &[u8]) {
        std::fs::write(dir.join(name), bytes).expect("write fixture");
    }

    fn manifest_for(dir: &std::path::Path, entries: &[(&str, &[u8])]) -> (tempfile::TempDir, String) {
        let tmp = tempfile::tempdir().expect("tmp");
        let mut files = Vec::new();
        for (name, bytes) in entries {
            write_file(dir, name, bytes);
            let (_, hex) = mem_core::model_manifest::stream_sha256_file_with_len(&dir.join(name)).expect("hash");
            files.push(json!({"path": name, "bytes": bytes.len(), "sha256": hex}));
        }
        let manifest = json!({
            "version": "certified-models.v1",
            "models": {"embedder": {"default_dir": dir.to_string_lossy(), "files": files}},
        });
        let mpath = tmp.path().join("manifest.json");
        std::fs::write(&mpath, serde_json::to_string(&manifest).unwrap()).expect("write manifest");
        (tmp, mpath.to_string_lossy().to_string())
    }

    /// Tests must pass the temp dir EXPLICITLY: the process-wide
    /// MEM_EMBEDDER_MODEL_DIR fallback is legitimately set by unrelated
    /// parallel tests in the same binary (factscale), and env overrides are
    /// part of the production contract under test — not a bug to work
    /// around by unsetting shared state.
    fn explicit_dirs(dir: &std::path::Path) -> VerifyDirs {
        VerifyDirs { embedder: Some(dir.to_string_lossy().to_string()), reranker: None, qa_verifier: None }
    }

    #[test]
    fn valid_manifest_verifies_cleanly() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_mtmp, mpath) = manifest_for(tmp.path(), &[("a.bin", b"hello"), ("b.bin", b"world")]);
        let receipt = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect("valid manifest verifies");
        assert_eq!(receipt["status"].as_str(), Some("verified"));
        assert_eq!(receipt["models"]["embedder"]["files_verified"].as_u64(), Some(2));
    }

    #[test]
    fn tampered_file_fails_with_exact_diagnostic() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_mtmp, mpath) = manifest_for(tmp.path(), &[("a.bin", b"hello")]);
        write_file(tmp.path(), "a.bin", b"hellp"); // one-byte tamper, same length
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("tamper must fail");
        assert!(errors.iter().any(|e| e.contains("sha256 mismatch")), "diagnostic names the checksum: {errors:?}");
    }

    #[test]
    fn missing_file_fails() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_mtmp, mpath) = manifest_for(tmp.path(), &[("a.bin", b"hello"), ("b.bin", b"world")]);
        std::fs::remove_file(tmp.path().join("b.bin")).expect("remove");
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("missing file must fail");
        assert!(errors.iter().any(|e| e.contains("missing") && e.contains("b.bin")), "{errors:?}");
    }

    #[test]
    fn size_mismatch_fails() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_mtmp, mpath) = manifest_for(tmp.path(), &[("a.bin", b"hello")]);
        write_file(tmp.path(), "a.bin", b"hello, world");
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("size mismatch must fail");
        assert!(errors.iter().any(|e| e.contains("size mismatch")), "{errors:?}");
    }

    fn write_raw_manifest(mtmp: &tempfile::TempDir, manifest: Value) -> String {
        let mpath = mtmp.path().join("m.json");
        std::fs::write(&mpath, serde_json::to_string(&manifest).unwrap()).expect("write");
        mpath.to_string_lossy().to_string()
    }

    fn good_file_entry() -> Value {
        json!({"path": "a.bin", "bytes": 5, "sha256": "0".repeat(64)})
    }

    #[test]
    fn empty_models_map_is_rejected() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1", "models": {}}));
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("empty models must fail");
        assert!(errors.iter().any(|e| e.contains("empty `models`")), "{errors:?}");
    }

    #[test]
    fn empty_files_list_is_rejected() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1",
            "models": {"embedder": {"default_dir": tmp.path().to_string_lossy(), "files": []}}}));
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("empty files must fail");
        assert!(errors.iter().any(|e| e.contains("empty `files`")), "{errors:?}");
    }

    #[test]
    fn duplicate_file_paths_are_rejected() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        write_file(tmp.path(), "a.bin", b"hello");
        let entry = good_file_entry();
        let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1",
            "models": {"embedder": {"default_dir": tmp.path().to_string_lossy(), "files": [entry.clone(), entry]}}}));
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("duplicate paths must fail");
        assert!(errors.iter().any(|e| e.contains("duplicate file path")), "{errors:?}");
    }

    #[test]
    fn malformed_sha256_is_rejected() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        write_file(tmp.path(), "a.bin", b"hello");
        for bad in ["0".repeat(63), "0".repeat(65), "A".repeat(64), "g".repeat(64)] {
            let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1",
                "models": {"embedder": {"default_dir": tmp.path().to_string_lossy(), "files": [
                    {"path": "a.bin", "bytes": 5, "sha256": bad}
                ]}}}));
            let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("malformed sha must fail");
            assert!(errors.iter().any(|e| e.contains("malformed sha256")), "sha len {}: {errors:?}", bad.len());
        }
    }

    #[test]
    fn unknown_model_key_is_rejected() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        write_file(tmp.path(), "a.bin", b"hello");
        let (_, hex) = mem_core::model_manifest::stream_sha256_file_with_len(&tmp.path().join("a.bin")).expect("hash");
        let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1",
            "models": {"rogue_model": {"default_dir": tmp.path().to_string_lossy(), "files": [
                {"path": "a.bin", "bytes": 5, "sha256": hex}
            ]}}}));
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("unknown key must fail");
        assert!(errors.iter().any(|e| e.contains("unknown model key")), "{errors:?}");
    }

    #[cfg(unix)]
    #[test]
    fn symlink_inside_model_dir_is_rejected() {
        let tmp = tempfile::tempdir().expect("tmp");
        let outside = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        write_file(outside.path(), "real.bin", b"hello");
        std::os::unix::fs::symlink(outside.path().join("real.bin"), tmp.path().join("a.bin")).expect("symlink");
        let (_, hex) = mem_core::model_manifest::stream_sha256_file_with_len(&outside.path().join("real.bin")).expect("hash");
        let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1",
            "models": {"embedder": {"default_dir": tmp.path().to_string_lossy(), "files": [
                {"path": "a.bin", "bytes": 5, "sha256": hex}
            ]}}}));
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("symlink must fail even when bytes match");
        assert!(errors.iter().any(|e| e.contains("symlink")), "{errors:?}");
    }

    #[test]
    fn unknown_fields_in_manifest_are_rejected() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1", "surprise": true,
            "models": {"embedder": {"default_dir": tmp.path().to_string_lossy(), "files": [good_file_entry()]}}}));
        assert!(verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).is_err(), "unknown top-level fields must fail parsing");
    }

    #[test]
    fn uncertified_mem_model_json_is_rejected_when_allow_manifest_false() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        write_file(tmp.path(), "a.bin", b"hello");
        write_file(tmp.path(), "mem_model.json", b"{}");
        let (_, hex) = mem_core::model_manifest::stream_sha256_file_with_len(&tmp.path().join("a.bin")).expect("hash");
        let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1",
            "models": {"embedder": {"default_dir": tmp.path().to_string_lossy(), "files": [
                {"path": "a.bin", "bytes": 5, "sha256": hex}
            ]}}}));
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("uncertified manifest must fail");
        assert!(errors.iter().any(|e| e.contains("mem_model.json") && e.contains("allow_manifest=false")), "{errors:?}");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_mem_model_json_is_rejected_when_allow_manifest_false() {
        let tmp = tempfile::tempdir().expect("tmp");
        let outside = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        write_file(tmp.path(), "a.bin", b"hello");
        write_file(outside.path(), "mem_model.json", b"{}");
        std::os::unix::fs::symlink(outside.path().join("mem_model.json"), tmp.path().join("mem_model.json")).expect("symlink");
        let (_, hex) = mem_core::model_manifest::stream_sha256_file_with_len(&tmp.path().join("a.bin")).expect("hash");
        let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1",
            "models": {"embedder": {"default_dir": tmp.path().to_string_lossy(), "files": [
                {"path": "a.bin", "bytes": 5, "sha256": hex}
            ]}}}));
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("symlinked manifest must fail");
        assert!(errors.iter().any(|e| e.contains("symlinked mem_model.json")), "{errors:?}");
    }

    #[test]
    fn allow_manifest_true_requires_mem_model_json_in_files() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        write_file(tmp.path(), "a.bin", b"hello");
        let (_, hex) = mem_core::model_manifest::stream_sha256_file_with_len(&tmp.path().join("a.bin")).expect("hash");
        let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1",
            "models": {"embedder": {"default_dir": tmp.path().to_string_lossy(), "allow_manifest": true, "files": [
                {"path": "a.bin", "bytes": 5, "sha256": hex}
            ]}}}));
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect_err("allow_manifest without listing must fail");
        assert!(errors.iter().any(|e| e.contains("allow_manifest=true") && e.contains("mem_model.json")), "{errors:?}");
    }

    #[test]
    fn allow_manifest_true_verifies_when_manifest_is_certified() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        write_file(tmp.path(), "a.bin", b"hello");
        write_file(tmp.path(), "mem_model.json", b"{}");
        let entry = |name: &str| {
            let (_, hex) = mem_core::model_manifest::stream_sha256_file_with_len(&tmp.path().join(name)).expect("hash");
            let len = std::fs::metadata(tmp.path().join(name)).expect("meta").len();
            json!({"path": name, "bytes": len, "sha256": hex})
        };
        let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1",
            "models": {"embedder": {"default_dir": tmp.path().to_string_lossy(), "allow_manifest": true,
                "expected_runtime_hash": "abc123", "files": [entry("a.bin"), entry("mem_model.json")]}}}));
        let receipt = verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).expect("certified manifest passes");
        assert_eq!(receipt["models"]["embedder"]["allow_manifest"].as_bool(), Some(true));
        assert_eq!(receipt["models"]["embedder"]["expected_runtime_hash"].as_str(), Some("abc123"));
    }

    /// Manifest with all three roles present (sharing one trivial file), the
    /// embedder's runtime pin parameterized — the other two roles always
    /// carry a valid pin so ONLY the parameterized one can trip the diagnostic.
    fn write_manifest_with_roles(dir: &std::path::Path, embedder_pin: Option<&str>) -> String {
        write_file(dir, "a.bin", b"hello");
        let (_, hex) = mem_core::model_manifest::stream_sha256_file_with_len(&dir.join("a.bin")).expect("hash");
        let role = |pin: Option<&str>| {
            let mut r = json!({"default_dir": dir.to_string_lossy(), "files": [
                {"path": "a.bin", "bytes": 5, "sha256": hex}
            ]});
            if let Some(pin) = pin {
                r["expected_runtime_hash"] = json!(pin);
            }
            r
        };
        let manifest = json!({"version": "certified-models.v1", "models": {
            "embedder": role(embedder_pin),
            "reranker": role(Some("c5551b3e4463")),
            "qa_verifier": role(Some("209727cb5bfa")),
        }});
        let mpath = dir.join("manifest.json");
        std::fs::write(&mpath, serde_json::to_string(&manifest).unwrap()).expect("write");
        mpath.to_string_lossy().to_string()
    }

    #[test]
    fn require_all_roles_rejects_missing_runtime_hash_pin() {
        // F13: strict mode must fail loud when a role omits the runtime pin
        // (or sets it empty/whitespace) — otherwise certification would pass
        // whatever effective configuration happened to load.
        for pin in [None, Some(""), Some("   ")] {
            let tmp = tempfile::tempdir().unwrap();
            let mpath = write_manifest_with_roles(tmp.path(), pin);
            let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), true)
                .expect_err("missing/empty pin must fail under --require-all-roles");
            assert!(
                errors.iter().any(|e| e.contains("expected_runtime_hash")),
                "pin {pin:?} must produce a pin diagnostic: {errors:?}"
            );
        }
        // A genuinely pinned manifest does not produce the pin diagnostic.
        let tmp = tempfile::tempdir().unwrap();
        let mpath = write_manifest_with_roles(tmp.path(), Some("abc123def456"));
        let result = verify_manifest(&mpath, &explicit_dirs(tmp.path()), true);
        if let Err(errors) = &result {
            assert!(
                !errors.iter().any(|e| e.contains("expected_runtime_hash")),
                "a pinned role never raises the pin diagnostic: {errors:?}"
            );
        }
    }

    #[test]
    fn require_all_roles_rejects_incomplete_manifest() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        write_file(tmp.path(), "a.bin", b"hello");
        let (_, hex) = mem_core::model_manifest::stream_sha256_file_with_len(&tmp.path().join("a.bin")).expect("hash");
        let mpath = write_raw_manifest(&mtmp, json!({"version": "certified-models.v1",
            "models": {"embedder": {"default_dir": tmp.path().to_string_lossy(), "files": [
                {"path": "a.bin", "bytes": 5, "sha256": hex}
            ]}}}));
        // Without the flag a partial manifest verifies structurally fine.
        assert!(verify_manifest(&mpath, &explicit_dirs(tmp.path()), false).is_ok());
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path()), true).expect_err("missing roles must fail under --require-all-roles");
        assert!(errors.iter().any(|e| e.contains("missing required role `reranker`")), "{errors:?}");
        assert!(errors.iter().any(|e| e.contains("missing required role `qa_verifier`")), "{errors:?}");
    }

    #[test]
    fn path_traversal_entries_are_rejected() {
        let tmp = tempfile::tempdir().expect("tmp");
        let mtmp = tempfile::tempdir().expect("tmp");
        for bad in ["../escape.bin", "..\\escape.bin", "/absolute.bin", "sub/nested.bin"] {
            let manifest = json!({
                "version": "certified-models.v1",
                "models": {"embedder": {"default_dir": tmp.path().to_string_lossy(), "files": [
                    {"path": bad, "bytes": 1, "sha256": "0".repeat(64)}
                ]}},
            });
            let mpath = mtmp.path().join("m.json");
            std::fs::write(&mpath, serde_json::to_string(&manifest).unwrap()).expect("write");
            let errors = verify_manifest(&mpath.to_string_lossy(), &explicit_dirs(tmp.path()), false).expect_err("traversal must fail");
            assert!(errors.iter().any(|e| e.contains("unsafe manifest path")), "{bad}: {errors:?}");
        }
    }
}
