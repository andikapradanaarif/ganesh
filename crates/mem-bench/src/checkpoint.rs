//! Strict provenance-keyed atomic QA checkpointing shared by the locomo and
//! longmemeval benchmarks. A checkpoint is only ever a *cache of correct
//! work*: any provenance or schema mismatch falls back to clean recomputation,
//! never to stale reuse. Files are written atomically (tmp + rename) so a
//! crash mid-write can never produce a half-truncated unit record.

use crate::benchutil;
use crate::mode2;
use serde_json::Value;

pub(crate) const SCHEMA_VERSION: u64 = 1;

/// SHA-256 fingerprint over every input that affects retrieval or scoring:
/// binary digests and git provenance, ONNX model weights, retrieval env
/// configuration, the full Mode-2 runtime config, benchmark kind, top_k and
/// the dataset digest. Any change to any of these yields a disjoint
/// checkpoint namespace, so cross-commit mixing is impossible by construction.
pub(crate) fn fingerprint(kind: &str, top_k: usize, runtime: &mode2::Mode2Runtime, data_sha256: &str) -> String {
    let prov = benchutil::artifact_provenance();
    let mut material = Vec::new();
    material.extend_from_slice(b"qa-checkpoint-v1\0");
    material.extend_from_slice(kind.as_bytes());
    material.push(0);
    material.extend_from_slice(top_k.to_string().as_bytes());
    material.push(0);
    material.extend_from_slice(serde_json::to_string(&prov).unwrap_or_default().as_bytes());
    material.push(0);
    // The full Mode-2 runtime config EXCEPT the two knobs that are
    // output-invariant by construction: eval scheduling concurrency and
    // checkpointing itself. Resuming an interrupted --eval-concurrency 1 run
    // at concurrency 8 is exactly the motivating use case, so those keys must
    // never invalidate provenance.
    let mut rt = mode2::runtime_json(runtime);
    if let Some(obj) = rt.as_object_mut() {
        obj.remove("eval_concurrency");
        obj.remove("qa_checkpoint_enabled");
    }
    material.extend_from_slice(serde_json::to_string(&rt).unwrap_or_default().as_bytes());
    material.push(0);
    material.extend_from_slice(data_sha256.as_bytes());
    material.push(0);
    // Every MEM_* retrieval/env knob, sorted for determinism.
    let mut envs: Vec<(String, String)> = std::env::vars().filter(|(k, _)| k.starts_with("MEM_")).collect();
    envs.sort();
    for (k, v) in envs {
        material.extend_from_slice(k.as_bytes());
        material.push(b'=');
        material.extend_from_slice(v.as_bytes());
        material.push(0);
    }
    // ONNX model weights: digests of the exact files retrieval will load.
    for (var, rel) in [
        ("MEM_EMBEDDER_MODEL_DIR", "fixtures/embedder-model"),
        ("MEM_RERANKER_MODEL_DIR", "fixtures/reranker-model"),
        ("MEM_QA_VERIFIER_MODEL_DIR", "fixtures/qa-verifier-model"),
    ] {
        let dir = std::env::var(var).unwrap_or_else(|_| rel.into());
        for file in ["model-int8.onnx", "tokenizer.json"] {
            let path = std::path::Path::new(&dir).join(file);
            material.extend_from_slice(file.as_bytes());
            match std::fs::read(&path) {
                Ok(bytes) => {
                    material.extend_from_slice(bytes.len().to_le_bytes().as_slice());
                    material.extend_from_slice(mem_core::citation::sha256_hex(&bytes).as_bytes());
                }
                Err(_) => material.extend_from_slice(b"missing"),
            }
            material.push(0);
        }
    }
    mem_core::citation::sha256_hex(&material)
}

/// Directory holding the per-unit checkpoint files for one fingerprinted run
/// configuration.
pub(crate) fn checkpoint_dir(cache_dir: &str, kind: &str, fingerprint: &str) -> std::path::PathBuf {
    let fp16: String = fingerprint.chars().take(16).collect();
    std::path::Path::new(cache_dir).join("qa-checkpoints").join(format!("{kind}-{fp16}"))
}

fn sanitize_unit_id(unit_id: &str) -> String {
    unit_id.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

pub(crate) fn unit_path(dir: &std::path::Path, unit_id: &str) -> std::path::PathBuf {
    dir.join(format!("{}.json", sanitize_unit_id(unit_id)))
}

/// Atomically persist one unit's checkpoint payload. The payload envelope
/// carries schema version, fingerprint and unit id so a later load can
/// validate provenance without trusting the file name.
pub(crate) fn write_unit(dir: &std::path::Path, unit_id: &str, fingerprint: &str, payload: &Value) {
    if let Err(e) = std::fs::create_dir_all(dir) {
        eprintln!("qa-checkpoint: cannot create {}: {e}", dir.display());
        return;
    }
    let envelope = serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "fingerprint": fingerprint,
        "unit_id": unit_id,
        "payload": payload,
    });
    let path = unit_path(dir, unit_id);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let tmp = path.with_extension(format!("json.tmp-{}-{nanos}", std::process::id()));
    let bytes = serde_json::to_vec(&envelope).unwrap_or_default();
    match std::fs::write(&tmp, &bytes) {
        Ok(()) => {
            if let Err(e) = std::fs::rename(&tmp, &path) {
                eprintln!("qa-checkpoint: rename failed for {unit_id}: {e}");
                let _ = std::fs::remove_file(&tmp);
            }
        }
        Err(e) => eprintln!("qa-checkpoint: write failed for {unit_id}: {e}"),
    }
}

/// Load and validate one unit's checkpoint. Returns Some(payload) only when
/// the file parses, matches the schema version, the run fingerprint, and the
/// requested unit id. Anything else — missing, corrupt, stale — is a clean
/// miss and the caller recomputes from scratch.
pub(crate) fn read_unit(dir: &std::path::Path, unit_id: &str, fingerprint: &str) -> Option<Value> {
    let path = unit_path(dir, unit_id);
    let bytes = std::fs::read(&path).ok()?;
    let v: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("qa-checkpoint: corrupt checkpoint {} ignored ({e}); recomputing", path.display());
            return None;
        }
    };
    if v["schema_version"].as_u64() != Some(SCHEMA_VERSION) {
        eprintln!("qa-checkpoint: schema mismatch in {} ignored; recomputing", path.display());
        return None;
    }
    if v["fingerprint"].as_str() != Some(fingerprint) {
        // Normal stale-cache case after any config/code change: not worth a
        // stderr line per unit, the fingerprinted directory name already
        // isolates it. A foreign fingerprint inside OUR directory means the
        // user copied files around — worth noting once per file.
        eprintln!("qa-checkpoint: fingerprint mismatch in {} ignored; recomputing", path.display());
        return None;
    }
    if v["unit_id"].as_str() != Some(unit_id) {
        eprintln!("qa-checkpoint: unit id mismatch in {} ignored; recomputing", path.display());
        return None;
    }
    Some(v["payload"].clone())
}
