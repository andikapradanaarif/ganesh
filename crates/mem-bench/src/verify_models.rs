//! `mem-bench verify-models`: certified-model checksum verification shared by
//! local development and CI. Uses the workspace's streamed sha256 helper so
//! macOS and Linux verify byte-identical artifacts with zero shell tooling
//! differences.

use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Debug, Deserialize)]
pub(crate) struct CertifiedManifest {
    pub version: String,
    pub models: std::collections::BTreeMap<String, CertifiedModel>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct CertifiedModel {
    pub default_dir: String,
    pub files: Vec<CertifiedFile>,
}

#[derive(Debug, Deserialize)]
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

fn verify_one_file(dir: &str, entry: &CertifiedFile) -> Result<(), String> {
    if !path_is_safe(&entry.path) {
        return Err(format!("unsafe manifest path rejected: `{}`", entry.path));
    }
    let full = std::path::Path::new(dir).join(&entry.path);
    let meta = std::fs::metadata(&full).map_err(|e| format!("{}: missing or unreadable ({e})", full.display()))?;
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
pub(crate) fn verify_manifest(manifest_path: &str, dirs: &VerifyDirs) -> Result<Value, Vec<String>> {
    let text = std::fs::read_to_string(manifest_path).map_err(|e| vec![format!("{manifest_path}: unreadable manifest ({e})")])?;
    let manifest: CertifiedManifest = serde_json::from_str(&text).map_err(|e| vec![format!("{manifest_path}: invalid JSON ({e})")])?;
    if manifest.version != "certified-models.v1" {
        return Err(vec![format!("{manifest_path}: unsupported version `{}`", manifest.version)]);
    }
    let mut errors = Vec::new();
    let mut model_reports = serde_json::Map::new();
    for (name, model) in &manifest.models {
        let env_key = match name.as_str() {
            "embedder" => "EMBEDDER_MODEL_DIR",
            "reranker" => "RERANKER_MODEL_DIR",
            "qa_verifier" => "QA_VERIFIER_MODEL_DIR",
            _ => "",
        };
        let explicit = match name.as_str() {
            "embedder" => &dirs.embedder,
            "reranker" => &dirs.reranker,
            "qa_verifier" => &dirs.qa_verifier,
            _ => &None,
        };
        let dir = resolve_dir(explicit, env_key, &model.default_dir);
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
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }
    match verify_manifest(&manifest, &dirs) {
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
        let receipt = verify_manifest(&mpath, &explicit_dirs(tmp.path())).expect("valid manifest verifies");
        assert_eq!(receipt["status"].as_str(), Some("verified"));
        assert_eq!(receipt["models"]["embedder"]["files_verified"].as_u64(), Some(2));
    }

    #[test]
    fn tampered_file_fails_with_exact_diagnostic() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_mtmp, mpath) = manifest_for(tmp.path(), &[("a.bin", b"hello")]);
        write_file(tmp.path(), "a.bin", b"hellp"); // one-byte tamper, same length
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path())).expect_err("tamper must fail");
        assert!(errors.iter().any(|e| e.contains("sha256 mismatch")), "diagnostic names the checksum: {errors:?}");
    }

    #[test]
    fn missing_file_fails() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_mtmp, mpath) = manifest_for(tmp.path(), &[("a.bin", b"hello"), ("b.bin", b"world")]);
        std::fs::remove_file(tmp.path().join("b.bin")).expect("remove");
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path())).expect_err("missing file must fail");
        assert!(errors.iter().any(|e| e.contains("missing") && e.contains("b.bin")), "{errors:?}");
    }

    #[test]
    fn size_mismatch_fails() {
        let tmp = tempfile::tempdir().expect("tmp");
        let (_mtmp, mpath) = manifest_for(tmp.path(), &[("a.bin", b"hello")]);
        write_file(tmp.path(), "a.bin", b"hello, world");
        let errors = verify_manifest(&mpath, &explicit_dirs(tmp.path())).expect_err("size mismatch must fail");
        assert!(errors.iter().any(|e| e.contains("size mismatch")), "{errors:?}");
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
            let errors = verify_manifest(&mpath.to_string_lossy(), &explicit_dirs(tmp.path())).expect_err("traversal must fail");
            assert!(errors.iter().any(|e| e.contains("unsafe manifest path")), "{bad}: {errors:?}");
        }
    }
}
