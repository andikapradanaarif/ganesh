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
    // Race-free seam: the fast-cascade directory is a parameter here so tests
    // can drive disjoint namespaces without mutating process-wide env.
    let fast_dir = mem_brand::env_var("RERANK_FAST_MODEL_DIR").ok().filter(|d| !d.is_empty());
    fingerprint_with_fast_dir(kind, top_k, runtime, data_sha256, fast_dir.as_deref())
}

fn fingerprint_with_fast_dir(
    kind: &str,
    top_k: usize,
    runtime: &mode2::Mode2Runtime,
    data_sha256: &str,
    fast_dir: Option<&str>,
) -> String {
    let prov = benchutil::artifact_provenance();
    let mut material = Vec::new();
    material.extend_from_slice(b"qa-checkpoint-v3\0");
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
    // F6: command transports are indirections — the same `--reader-cmd
    // "python3 /tmp/reader.py"` string produces different scoring behavior
    // after the script is edited in place, so the command string alone
    // cannot key provenance. Hash the exact bytes of every file the command
    // line references: a stale checkpoint must never survive a script edit.
    for cmd in command_transports(runtime) {
        material.extend_from_slice(b"cmd\0");
        for (position, token) in cmd.split_whitespace().enumerate() {
            hash_command_token(&mut material, token, position == 0);
        }
        material.push(0xff);
    }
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
    // ONNX model bundles: digests of the exact files retrieval will load —
    // manifest-aware, so an in-place mem_model.json edit, a config.json or
    // tokenizer change, or a custom weights_file swap always yields a
    // strictly disjoint checkpoint namespace.
    for (var, rel) in [
        ("EMBEDDER_MODEL_DIR", "fixtures/embedder-model"),
        ("RERANKER_MODEL_DIR", "fixtures/reranker-model"),
        ("QA_VERIFIER_MODEL_DIR", "fixtures/qa-verifier-model"),
    ] {
        let dir = mem_brand::env_var(var).unwrap_or_else(|_| rel.into());
        model_dir_material(&mut material, &dir);
    }
    // Cascade fast-stage provenance: when a fast reranker is configured, its
    // full bundle material AND the cascade depth join the fingerprint — an
    // in-place mem_model.json edit inside the fast directory (or a cascade
    // knob turn) must yield a strictly disjoint checkpoint namespace, exactly
    // like a primary-model edit.
    if let Some(fast_dir) = fast_dir {
        material.extend_from_slice(b"rerank-fast\0");
        model_dir_material(&mut material, fast_dir);
    }
    material.extend_from_slice(b"cascade-top-n\0");
    material.extend_from_slice(mem_brand::env_var("RERANK_CASCADE_TOP_N").unwrap_or_default().as_bytes());
    material.push(0);
    // Installed override backends: their identities ARE the model provenance
    // when they drive retrieval — a bench harness swapping backends must
    // never resume checkpoints scored by a different backend.
    for (label, identity) in [
        ("embedder-override", mem_core::models::embedder_override().map(|b| b.identity())),
        ("reranker-override", mem_core::models::reranker_override().map(|b| b.identity())),
        ("verifier-override", mem_core::models::verifier_override().map(|b| b.identity())),
    ] {
        material.extend_from_slice(label.as_bytes());
        material.push(0);
        material.extend_from_slice(identity.unwrap_or_else(|| "none".to_string()).as_bytes());
        material.push(0);
    }
    mem_core::citation::sha256_hex(&material)
}

/// Feed one model directory's complete input-affecting bundle into the
/// fingerprint material: mem_model.json (exact bytes, or "absent"), the
/// resolved effective weights file (the manifest's weights_file when a valid
/// manifest declares one), config.json, tokenizer.json, and the resolved
/// effective runtime parameters (env prefix/passage-token overrides included).
/// Pure in the directory argument so tests can drive it with tempdirs.
pub(crate) fn model_dir_material(material: &mut Vec<u8>, dir: &str) {
    let base = std::path::Path::new(dir);
    // mem_model.json raw bytes first — any in-place edit is captured even
    // before semantic resolution.
    let manifest_bytes = std::fs::read(base.join("mem_model.json")).ok();
    material.extend_from_slice(b"mem_model.json");
    match &manifest_bytes {
        Some(bytes) => {
            material.extend_from_slice(bytes.len().to_le_bytes().as_slice());
            material.extend_from_slice(mem_core::citation::sha256_hex(bytes).as_bytes());
        }
        None => material.extend_from_slice(b"absent"),
    }
    material.push(0);
    // Resolved effective weights file: a valid manifest's weights_file wins,
    // otherwise the legacy default.
    let weights_file = manifest_bytes
        .as_deref()
        .and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok())
        .and_then(|v| v["weights_file"].as_str().map(|s| s.to_string()))
        .filter(|w| mem_core::model_manifest::validate_weights_file(w).is_ok())
        .unwrap_or_else(|| "model-int8.onnx".to_string());
    let mut files = vec![
        weights_file.clone(),
        "config.json".to_string(),
        "tokenizer.json".to_string(),
    ];
    let weights_path = base.join(&weights_file);
    if weights_path.is_file() {
        match mem_core::model_manifest::onnx_external_data_files(&weights_path) {
            Ok(ext) => files.extend(ext),
            Err(e) => {
                material.extend_from_slice(b"external-data-error\0");
                material.extend_from_slice(e.as_bytes());
                material.push(0);
            }
        }
    }
    for file in &files {
        let path = base.join(file);
        material.extend_from_slice(file.as_bytes());
        match mem_core::model_manifest::stream_sha256_file_with_len(&path) {
            Ok((len, hex)) => {
                material.extend_from_slice(len.to_le_bytes().as_slice());
                material.extend_from_slice(hex.as_bytes());
            }
            Err(_) => material.extend_from_slice(b"missing"),
        }
        material.push(0);
    }
    // Resolved effective runtime parameters: pooling/prefixes/truncation/
    // calibration/passage budgets as the loader would resolve them, plus the
    // env overrides that win over manifest values at load time.
    let params = serde_json::json!({
        "embed_query_prefix_env": mem_brand::env_var("EMBED_QUERY_PREFIX").ok(),
        "rerank_passage_tokens_env": mem_brand::env_var("RERANK_PASSAGE_TOKENS").ok(),
        "qa_unanswerable_threshold_env": mem_brand::env_var("QA_UNANSWERABLE_THRESHOLD").ok(),
        "supported_margin_env": mem_brand::env_var("SUPPORTED_MARGIN").ok(),
        "qa_hard_abstain_env": mem_brand::env_var("QA_HARD_ABSTAIN").ok(),
        "qa_early_exit_env": mem_brand::env_var("QA_EARLY_EXIT").ok(),
        "qa_early_exit_margin_env": mem_brand::env_var("QA_EARLY_EXIT_MARGIN").ok(),
        "manifest": manifest_bytes.as_deref().and_then(|b| serde_json::from_slice::<serde_json::Value>(b).ok()),
    });
    material.extend_from_slice(serde_json::to_string(&params).unwrap_or_default().as_bytes());
    material.push(0);
}

/// Every command line backing a Command transport of the runtime config
/// (reader, judge, consolidator), in deterministic order.
fn command_transports(runtime: &mode2::Mode2Runtime) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(mode2::Transport::Command(cmd)) = &runtime.reader {
        out.push(cmd.clone());
    }
    if let Some(mode2::JudgeTransport::Command(cmd)) = &runtime.judge {
        out.push(cmd.clone());
    }
    if let Some(mode2::Transport::Command(cmd)) = &runtime.consolidator {
        out.push(cmd.clone());
    }
    out
}

/// Resolve a bare executable name (no path separators) through PATH the way
/// execvp would. Returns the first existing regular file.
fn resolve_on_path(exe: &str) -> Option<std::path::PathBuf> {
    if exe.contains('/') || exe.contains('\\') {
        return None;
    }
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(exe);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Feed one command-line token into the fingerprint material. Any token
/// resolving to an existing file contributes its exact path plus the SHA-256
/// and byte length of its contents; a bare first-position executable name
/// (python3, bash, node) resolves through PATH and contributes the resolved
/// binary the same way — an in-place script edit or interpreter upgrade then
/// always yields a disjoint checkpoint namespace. Non-file tokens (flags,
/// inline arguments) contribute nothing beyond the command string already
/// covered by the runtime JSON.
fn hash_command_token(material: &mut Vec<u8>, token: &str, is_first: bool) {
    let direct = std::path::Path::new(token);
    // PATH resolution applies to the first token only — the executable
    // position, exactly how execvp interprets the command. Argument tokens
    // are never PATH-resolved: a bare argument that happens to share a name
    // with a PATH executable is data, not logic.
    let resolved: Option<std::path::PathBuf> = if direct.is_file() {
        Some(direct.to_path_buf())
    } else if is_first {
        resolve_on_path(token)
    } else {
        None
    };
    let Some(path) = resolved else { return };
    // Only tokens that plausibly carry logic are hashed: skip tokens that do
    // not exist as files entirely (covered above) — but once a file is
    // implicated, its contents are ALWAYS material, never just its name.
    match std::fs::read(&path) {
        Ok(bytes) => {
            material.extend_from_slice(path.to_string_lossy().as_bytes());
            material.push(0);
            material.extend_from_slice(bytes.len().to_le_bytes().as_slice());
            material.extend_from_slice(mem_core::citation::sha256_hex(&bytes).as_bytes());
            material.push(0);
        }
        Err(e) => {
            // Unreadable script files are still provenance-relevant: include
            // the error so permission flips change the fingerprint too.
            material.extend_from_slice(format!("{}:unreadable:{e}", path.display()).as_bytes());
            material.push(0);
        }
    }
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
    // Human-readable prefix plus an 8-hex digest suffix of the RAW id:
    // sanitization maps punctuation to underscores, so distinct ids like
    // "q/1" and "q:1" would otherwise collide on one checkpoint file and
    // silently share scored work. The digest suffix keeps the mapping
    // injective while the file name stays greppable.
    dir.join(format!("{}-{}.json", sanitize_unit_id(unit_id), &mem_core::citation::sha256_hex(unit_id.as_bytes())[..8]))
}

/// Reject unit identity sets that can never checkpoint safely: empty or
/// whitespace-only ids (which sanitize to indistinguishable paths and are
/// always data bugs), and duplicate raw ids (which collide on one checkpoint
/// file, silently inflating resumed scores — the second unit's scored work
/// would be credited to the first's checkpoint). Returns the exact offending
/// id and positions for operator diagnosis. Called before ANY checkpoint
/// read or write; a violation is a hard exit-2 configuration error, never a
/// skipped unit.
pub(crate) fn validate_unit_ids(kind: &str, ids: &[&str]) -> Result<(), String> {
    let mut seen: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    for (idx, id) in ids.iter().enumerate() {
        if id.trim().is_empty() {
            return Err(format!("{kind} unit at position {idx} has an empty or whitespace-only identifier — every unit needs a distinct non-empty id before --resume-qa can be used safely"));
        }
        if let Some(first) = seen.insert(id, idx) {
            return Err(format!("{kind} unit id {id:?} is duplicated at positions {first} and {idx} — duplicate ids would collide on one checkpoint file and silently inflate resumed scores; fix the dataset or selection"));
        }
    }
    Ok(())
}

/// serde_json's float parser is not correctly rounded for every input: a
/// ryu-serialized shortest form like 12.914639000000001 can parse back one
/// ULP away from the original f64. Checkpoint replay must reproduce the exact
/// final aggregate bit-for-bit, so every f64 inside a checkpoint payload is
/// stored as its IEEE-754 bit pattern in a tagged string — lossless in both
/// directions regardless of parser precision. Integers and strings are
/// untouched; the tag is long enough that benchmark content never collides.
const F64_TAG: &str = "__membench_qa_checkpoint_f64bits_v1:";

fn encode_floats(v: &mut Value) {
    match v {
        Value::Number(n) => {
            if n.is_f64() {
                if let Some(f) = n.as_f64() {
                    *v = Value::String(format!("{F64_TAG}{:016x}", f.to_bits()));
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(encode_floats),
        Value::Object(o) => o.values_mut().for_each(encode_floats),
        _ => {}
    }
}

fn decode_floats(v: &mut Value) {
    match v {
        Value::String(s) => {
            if let Some(hex) = s.strip_prefix(F64_TAG) {
                if let Ok(bits) = u64::from_str_radix(hex, 16) {
                    *v = serde_json::json!(f64::from_bits(bits));
                }
            }
        }
        Value::Array(a) => a.iter_mut().for_each(decode_floats),
        Value::Object(o) => o.values_mut().for_each(decode_floats),
        _ => {}
    }
}

/// Atomically persist one unit's checkpoint payload. The payload envelope
/// carries schema version, fingerprint and unit id so a later load can
/// validate provenance without trusting the file name.
pub(crate) fn write_unit(dir: &std::path::Path, unit_id: &str, fingerprint: &str, payload: &Value) {
    if let Err(e) = std::fs::create_dir_all(dir) {
        eprintln!("qa-checkpoint: cannot create {}: {e}", dir.display());
        return;
    }
    let mut payload = payload.clone();
    encode_floats(&mut payload);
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
    let mut payload = v["payload"].clone();
    decode_floats(&mut payload);
    Some(payload)
}

#[cfg(test)]
mod tests {
    /// Manifest edits, weights_file swaps, and config changes must each yield
    /// a strictly disjoint checkpoint namespace; unchanged inputs must be
    /// byte-identical.
    #[test]
    fn model_dir_material_manifest_mutations_change_fingerprint() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap().to_string();
        std::fs::write(dir.path().join("model-int8.onnx"), b"weights-v1").unwrap();
        std::fs::write(dir.path().join("config.json"), br#"{"hidden_size":384}"#).unwrap();
        std::fs::write(dir.path().join("tokenizer.json"), b"tok").unwrap();

        let hash_of = |d: &str| {
            let mut material = Vec::new();
            super::model_dir_material(&mut material, d);
            mem_core::citation::sha256_hex(&material)
        };

        // Baseline: no manifest. Deterministic when unchanged.
        let base = hash_of(&d);
        assert_eq!(base, hash_of(&d), "unchanged inputs must be byte-identical");

        // Adding a manifest changes the namespace.
        std::fs::write(dir.path().join("mem_model.json"), br#"{"pooling":"cls","truncate_dim":384}"#).unwrap();
        let cls384 = hash_of(&d);
        assert_ne!(cls384, base, "adding mem_model.json must change the fingerprint");

        // Mutating it in place (cls/384 -> mean/128 + query_prefix) changes it again.
        std::fs::write(
            dir.path().join("mem_model.json"),
            br#"{"pooling":"mean","truncate_dim":128,"query_prefix":"query: "}"#,
        )
        .unwrap();
        let mean128 = hash_of(&d);
        assert_ne!(mean128, cls384, "in-place manifest mutation must change the fingerprint");
        assert_eq!(mean128, hash_of(&d), "unchanged manifest stays identical");

        // Switching weights_file (with the referenced file present) changes it.
        std::fs::write(dir.path().join("custom-v2.onnx"), b"weights-v2").unwrap();
        std::fs::write(dir.path().join("mem_model.json"), br#"{"weights_file":"custom-v2.onnx"}"#).unwrap();
        let custom = hash_of(&d);
        assert_ne!(custom, mean128, "weights_file switch must change the fingerprint");

        // And the weights content itself feeds the hash.
        std::fs::write(dir.path().join("custom-v2.onnx"), b"weights-v2-edited").unwrap();
        assert_ne!(hash_of(&d), custom, "in-place weights edit must change the fingerprint");
    }
    /// Q3: an in-place mem_model.json edit inside the cascade FAST reranker
    /// directory must strictly change the checkpoint fingerprint — cascade
    /// stages score retrieval exactly like the primary reranker, so their
    /// provenance is equally load-bearing. Driven through the fast-dir seam
    /// so no process-wide env mutation can race parallel tests.
    #[test]
    fn fast_cascade_manifest_edit_changes_fingerprint() {
        let fast = tempfile::tempdir().unwrap();
        std::fs::write(fast.path().join("model-int8.onnx"), b"fast-weights").unwrap();
        std::fs::write(fast.path().join("config.json"), br#"{"hidden_size":384}"#).unwrap();
        std::fs::write(fast.path().join("tokenizer.json"), b"tok").unwrap();
        std::fs::write(fast.path().join("mem_model.json"), br#"{"passage_tokens":384}"#).unwrap();
        let runtime = crate::mode2::Mode2Runtime::default();
        let fast_str = fast.path().to_str().unwrap().to_string();
        let fp = |fast_dir: Option<&str>| super::fingerprint_with_fast_dir("qa", 3, &runtime, "data-sha", fast_dir);
        let without = fp(None);
        let with1 = fp(Some(&fast_str));
        // In-place edit: passage_tokens 384 -> 1.
        std::fs::write(fast.path().join("mem_model.json"), br#"{"passage_tokens":1}"#).unwrap();
        let with2 = fp(Some(&fast_str));
        let with2again = fp(Some(&fast_str));
        assert_ne!(without, with1, "configuring a fast cascade stage must yield a disjoint namespace");
        assert_ne!(with1, with2, "editing the fast-stage manifest must yield a disjoint checkpoint namespace");
        assert_eq!(with2, with2again, "unchanged input must be byte-identical");
    }

    #[test]
    fn model_dir_material_tracks_external_onnx_data_files() {
        let pb_varint = |out: &mut Vec<u8>, mut v: u64| {
            while v >= 0x80 {
                out.push(((v as u8) & 0x7f) | 0x80);
                v >>= 7;
            }
            out.push(v as u8);
        };
        let pb_bytes = |out: &mut Vec<u8>, field: u32, bytes: &[u8]| {
            pb_varint(out, ((field as u64) << 3) | 2);
            pb_varint(out, bytes.len() as u64);
            out.extend_from_slice(bytes);
        };
        let mut entry = Vec::new();
        pb_bytes(&mut entry, 1, b"location");
        pb_bytes(&mut entry, 2, b"ext.onnx_data");
        let mut tensor = Vec::new();
        pb_bytes(&mut tensor, 13, &entry);
        pb_varint(&mut tensor, 14u64 << 3);
        pb_varint(&mut tensor, 1);
        let mut graph = Vec::new();
        pb_bytes(&mut graph, 5, &tensor);
        let mut model = Vec::new();
        pb_bytes(&mut model, 7, &graph);

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("model-int8.onnx"), &model).unwrap();
        std::fs::write(dir.path().join("config.json"), b"{}").unwrap();
        std::fs::write(dir.path().join("tokenizer.json"), b"{}").unwrap();
        std::fs::write(dir.path().join("ext.onnx_data"), b"v1").unwrap();
        let d = dir.path().to_str().unwrap();

        let hash_of = |p: &str| {
            let mut material = Vec::new();
            super::model_dir_material(&mut material, p);
            mem_core::citation::sha256_hex(&material)
        };
        let h1 = hash_of(d);
        std::fs::write(dir.path().join("ext.onnx_data"), b"v2").unwrap();
        let h2 = hash_of(d);
        assert_ne!(h1, h2, "mutating external ONNX tensor data must invalidate checkpoint fingerprint");
    }
}
