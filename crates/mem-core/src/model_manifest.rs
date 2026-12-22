//! Optional per-model portability manifest (`mem_model.json`).
//!
//! Every ONNX model directory MAY carry a `mem_model.json` file that
//! declares its pooling convention, asymmetric-retrieval prefixes, sequence
//! budget, Matryoshka truncation, output tensor layout and retrieval
//! calibration constants. When the file is absent every consumer falls back
//! to the frozen bge-small-en-v1.5 / ms-marco-MiniLM legacy defaults,
//! bit-for-bit. When the file IS present but malformed, unknown-keyed, or
//! out of range, model loading fails loudly (the module returns `Err` and
//! the loader degrades to `None` with a stderr explanation — which becomes
//! a hard exit 2 under MEM_REQUIRE_EMBEDDER/ MEM_REQUIRE_RERANKER) rather
//! than silently running a mispooled or mis-pooled model.

use serde::Deserialize;

/// Token-level pooling applied to the bi-encoder output tensor.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PoolingMode {
    /// First token of the sequence (BERT/BGE convention) — the legacy default.
    #[default]
    Cls,
    /// Attention-mask-weighted mean over active tokens.
    Mean,
    /// The last active token (mask-aware; correct for both right- and
    /// left-padded sequences) — causal-LM embedders such as Qwen3-Embedding.
    LastToken,
    /// The model emits a pre-pooled `[n, dim]` vector — no token reduction.
    Pooled,
}

impl PoolingMode {
    pub fn as_str(self) -> &'static str {
        match self {
            PoolingMode::Cls => "cls",
            PoolingMode::Mean => "mean",
            PoolingMode::LastToken => "last_token",
            PoolingMode::Pooled => "pooled",
        }
    }
}

/// Retrieval calibration constants carried by the embedder manifest. Every
/// value defaults to the exact frozen bge-small constants, so a manifest
/// that sets only pooling/prefixes never perturbs thresholds.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct EmbedderCalibration {
    /// Raw cosine floor for strict intents (Single/Temporal/CurrentState);
    /// scaled x6.0 at the pack.rs comparison site. Default 0.70 -> exact 4.2.
    pub profile_dense_floor_strict: f64,
    /// Raw cosine floor for broad intents (ListOrCount/MultiHop/
    /// PreferenceInference). Default 0.65 -> exact 3.9. Never above strict.
    pub profile_dense_floor_broad: f64,
    /// Semantic intent-routing margin scale. Default 0.05.
    pub intent_margin_scale: f32,
    /// Minimum winner/runner-up separation for semantic-only routing.
    /// Default 0.01.
    pub intent_min_separation: f32,
    /// Cosine threshold for durable write-side fact merging — deliberately
    /// separate from the retrieval floors: a false retrieval hit is noise,
    /// a false merge is permanent data loss. Default the exact legacy 0.92
    /// (f32, matching the historical comparison bit-for-bit).
    pub fact_merge_threshold: f32,
}

impl Default for EmbedderCalibration {
    fn default() -> Self {
        EmbedderCalibration {
            profile_dense_floor_strict: 0.70,
            profile_dense_floor_broad: 0.65,
            intent_margin_scale: 0.05,
            intent_min_separation: 0.01,
            fact_merge_threshold: 0.92,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawCalibration {
    profile_dense_floor_strict: Option<f64>,
    profile_dense_floor_broad: Option<f64>,
    intent_margin_scale: Option<f32>,
    intent_min_separation: Option<f32>,
    fact_merge_threshold: Option<f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawEmbedderManifest {
    weights_file: Option<String>,
    pooling: Option<PoolingMode>,
    normalize: Option<bool>,
    query_prefix: Option<String>,
    doc_prefix: Option<String>,
    max_seq_len: Option<usize>,
    max_words: Option<usize>,
    truncate_dim: Option<usize>,
    output_name: Option<String>,
    calibration: Option<RawCalibration>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawRerankerManifest {
    weights_file: Option<String>,
    max_seq_len: Option<usize>,
    passage_tokens: Option<usize>,
    output_name: Option<String>,
    score_index: Option<usize>,
}

/// Validated embedder manifest. `Default` reproduces the exact legacy
/// bge-small-en-v1.5 behavior, so consumers can use one code path for both
/// the absent-manifest and present-manifest cases.
#[derive(Clone, Debug)]
pub struct EmbedderManifest {
    pub weights_file: String,
    pub pooling: PoolingMode,
    pub normalize: bool,
    pub query_prefix: String,
    pub doc_prefix: String,
    pub max_seq_len: usize,
    /// Whitespace-word pre-clip. `None` means no artificial pre-clip — the
    /// tokenizer budget alone bounds input (long-context models).
    pub max_words: Option<usize>,
    pub truncate_dim: Option<usize>,
    pub output_name: Option<String>,
    pub calibration: EmbedderCalibration,
}

impl Default for EmbedderManifest {
    fn default() -> Self {
        EmbedderManifest {
            weights_file: "model-int8.onnx".to_string(),
            pooling: PoolingMode::Cls,
            normalize: true,
            query_prefix: String::new(),
            doc_prefix: String::new(),
            max_seq_len: 512,
            max_words: Some(384),
            truncate_dim: None,
            output_name: None,
            calibration: EmbedderCalibration::default(),
        }
    }
}

/// Validated reranker manifest; `Default` is the exact legacy MiniLM shape.
#[derive(Clone, Debug)]
pub struct RerankerManifest {
    pub weights_file: String,
    /// Additional sequence cap beyond the model's own positional ceiling —
    /// the effective cap is min(this, config max_position_embeddings).
    pub max_seq_len: Option<usize>,
    pub passage_tokens: usize,
    pub output_name: Option<String>,
    pub score_index: Option<usize>,
}

impl Default for RerankerManifest {
    fn default() -> Self {
        RerankerManifest {
            weights_file: "model-int8.onnx".to_string(),
            max_seq_len: None,
            passage_tokens: 384,
            output_name: None,
            score_index: None,
        }
    }
}

/// A weights filename must be a single relative file name — no empty string,
/// no path separators, no parent traversal. The model directory is the
/// security boundary; a manifest must never reach outside it.
fn validate_weights_file(name: &str) -> Result<String, String> {
    // A weights file is exactly one normal path component: no separators,
    // no "." / ".." navigation, no drive prefixes, no whitespace padding.
    // The component decomposition is the idiomatic host-aware check — it
    // rejects platform separators and prefix forms by construction rather
    // than by hand-maintained character denialists.
    if name.is_empty() {
        return Err("weights_file must not be empty".to_string());
    }
    if name.trim() != name {
        return Err(format!("weights_file {name:?} must not carry leading or trailing whitespace"));
    }
    // Backslash is a legal Unix filename character but a separator on
    // Windows — a manifest must never mean two different paths on two
    // platforms, so it is rejected explicitly beyond the component check.
    if name.contains('\\') {
        return Err(format!("weights_file {name:?} must be a single file name inside the model directory (no path separators)"));
    }
    let mut components = std::path::Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(std::path::Component::Normal(_)), None) => Ok(name.to_string()),
        _ => Err(format!(
            "weights_file {name:?} must be a single file name inside the model directory (no path separators, '.', '..' or prefixes)"
        )),
    }
}

fn validate_calibration(raw: Option<RawCalibration>) -> Result<EmbedderCalibration, String> {
    let mut out = EmbedderCalibration::default();
    if let Some(raw) = raw {
        if let Some(v) = raw.profile_dense_floor_strict {
            if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                return Err(format!("profile_dense_floor_strict {v} must be a finite cosine in 0.0..=1.0"));
            }
            out.profile_dense_floor_strict = v;
        }
        if let Some(v) = raw.profile_dense_floor_broad {
            if !v.is_finite() || !(0.0..=1.0).contains(&v) {
                return Err(format!("profile_dense_floor_broad {v} must be a finite cosine in 0.0..=1.0"));
            }
            out.profile_dense_floor_broad = v;
        }
        if let Some(v) = raw.intent_margin_scale {
            if !v.is_finite() || v <= 0.0 {
                return Err(format!("intent_margin_scale {v} must be finite and > 0.0"));
            }
            out.intent_margin_scale = v;
        }
        if let Some(v) = raw.intent_min_separation {
            if !v.is_finite() || v < 0.0 {
                return Err(format!("intent_min_separation {v} must be finite and >= 0.0"));
            }
            out.intent_min_separation = v;
        }
        if let Some(v) = raw.fact_merge_threshold {
            // Durable merging is write-side data loss when wrong — tighter
            // than any retrieval floor: never below 0.50, never above 1.0.
            if !v.is_finite() || !(0.50..=1.0).contains(&v) {
                return Err(format!("fact_merge_threshold {v} must be a finite cosine in 0.50..=1.0"));
            }
            out.fact_merge_threshold = v;
        }
    }
    if out.profile_dense_floor_broad > out.profile_dense_floor_strict {
        return Err(format!(
            "profile_dense_floor_broad ({}) must not exceed profile_dense_floor_strict ({})",
            out.profile_dense_floor_broad, out.profile_dense_floor_strict
        ));
    }
    Ok(out)
}

/// Read config.json values relevant to manifest resolution. Absent or
/// unparsable config simply yields (None, None) — legacy fallback behavior.
fn config_values(dir: &str) -> (Option<usize>, Option<usize>) {
    let parsed = std::fs::read_to_string(format!("{dir}/config.json"))
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok());
    match parsed {
        Some(v) => (
            v["max_position_embeddings"].as_u64().map(|n| n as usize),
            v["hidden_size"].as_u64().map(|n| n as usize),
        ),
        None => (None, None),
    }
}

/// Load and validate `<dir>/mem_model.json` as an embedder manifest.
/// - `Ok(None)`: no manifest file — caller uses `EmbedderManifest::default()`.
/// - `Ok(Some(..))`: validated manifest, config-capped where applicable.
/// - `Err(..)`: the file exists but is broken — fail model loading loudly.
pub fn load_embedder_manifest(dir: &str) -> Result<Option<EmbedderManifest>, String> {
    let path = format!("{dir}/mem_model.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{path}: unreadable ({e})")),
    };
    let raw: RawEmbedderManifest =
        serde_json::from_str(&text).map_err(|e| format!("{path}: invalid JSON or schema: {e}"))?;
    let (max_positions, hidden_size) = config_values(dir);
    let mut out = EmbedderManifest::default();
    if let Some(w) = raw.weights_file.as_deref() {
        out.weights_file = validate_weights_file(w).map_err(|m| format!("{path}: {m}"))?;
    }
    if let Some(p) = raw.pooling {
        out.pooling = p;
    }
    if let Some(n) = raw.normalize {
        out.normalize = n;
    }
    if let Some(p) = raw.query_prefix {
        out.query_prefix = p;
    }
    if let Some(p) = raw.doc_prefix {
        out.doc_prefix = p;
    }
    // Never present the model positions beyond its own embedding table —
    // unconditionally, whether the budget is the manifest's explicit value
    // or the 512 default: a config.json declaring a smaller positional table
    // is authoritative either way.
    let raw_seq = match raw.max_seq_len {
        Some(0) => return Err(format!("{path}: max_seq_len must be >= 1")),
        Some(seq) => seq,
        None => 512,
    };
    out.max_seq_len = max_positions.map(|cap| raw_seq.min(cap)).unwrap_or(raw_seq);
    if out.max_seq_len < 16 {
        // Degenerate budget: max_seq_len 2 fits only [CLS][SEP] — every
        // input would collapse onto identical embeddings, silently merging
        // distinct durable facts. Refuse loudly at manifest load.
        return Err(format!("{path}: max_seq_len {} is degenerate (< 16) — no real content fits", out.max_seq_len));
    }
    if raw.max_seq_len.is_some() && raw.max_words.is_none() {
        // A manifest that sizes the token budget explicitly opts the model
        // out of the 384-word bge pre-clip unless it also opts back in.
        out.max_words = None;
    }
    if let Some(words) = raw.max_words {
        if words == 0 {
            return Err(format!("{path}: max_words must be >= 1"));
        }
        out.max_words = Some(words);
    }
    if let Some(td) = raw.truncate_dim {
        if td < 32 {
            // Degenerate width: at a handful of dimensions unrelated texts
            // collapse onto near-identical vectors — half of all distinct
            // facts would spuriously merge. MRL widths below 32 are never
            // a legitimate retrieval configuration.
            return Err(format!("{path}: truncate_dim {td} is degenerate (< 32) — vectors cannot separate distinct inputs"));
        }
        if let Some(hidden) = hidden_size {
            if td > hidden {
                return Err(format!("{path}: truncate_dim {td} exceeds hidden_size {hidden}"));
            }
        }
        out.truncate_dim = Some(td);
    }
    if let Some(name) = raw.output_name {
        out.output_name = Some(name);
    }
    out.calibration = validate_calibration(raw.calibration).map_err(|m| format!("{path}: {m}"))?;
    Ok(Some(out))
}

/// Load and validate `<dir>/mem_model.json` as a reranker manifest, same
/// fail-loud contract as the embedder variant.
pub fn load_reranker_manifest(dir: &str) -> Result<Option<RerankerManifest>, String> {
    let path = format!("{dir}/mem_model.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{path}: unreadable ({e})")),
    };
    let raw: RawRerankerManifest =
        serde_json::from_str(&text).map_err(|e| format!("{path}: invalid JSON or schema: {e}"))?;
    let (max_positions, _) = config_values(dir);
    let mut out = RerankerManifest::default();
    if let Some(w) = raw.weights_file.as_deref() {
        out.weights_file = validate_weights_file(w).map_err(|m| format!("{path}: {m}"))?;
    }
    if let Some(seq) = raw.max_seq_len {
        if seq == 0 {
            return Err(format!("{path}: max_seq_len must be >= 1"));
        }
        out.max_seq_len = Some(max_positions.map(|cap| seq.min(cap)).unwrap_or(seq));
    }
    if let Some(pt) = raw.passage_tokens {
        if pt == 0 {
            return Err(format!("{path}: passage_tokens must be >= 1"));
        }
        out.passage_tokens = pt;
    }
    if let Some(name) = raw.output_name {
        out.output_name = Some(name);
    }
    if let Some(idx) = raw.score_index {
        out.score_index = Some(idx);
    }
    Ok(Some(out))
}

/// Extract one relevance score per row from a cross-encoder output tensor.
/// - `width == 1` (single-logit MiniLM convention): the one logit per row —
///   the exact legacy extraction.
/// - `width > 1` without `score_index`: the LAST column (positive-logit
///   convention of `[neg, pos]` cross-encoders).
/// - `score_index = Some(i)`: column `i`; out-of-bounds is a clean `None`,
///   never a panic or a silently wrong column.
///
/// The ONE strict reranker output decoder, enforcing the full cross-encoder
/// output contract on every call — startup smoke tests, unchunked scoring,
/// and chunked scoring all decode through here so a malformed or static
/// output tensor can never be silently misread as scores:
/// 1. `batch == 0` is a vacuous `Some(Vec::new())`.
/// 2. Rank is strictly 1 (`[batch]`) or 2 (`[batch, width]`) — rank 0 and
///    rank >= 3 (token-level bi-encoder output) are rejected.
/// 3. `shape[0] == batch` exactly — never accept a `[2]` tensor for batch 1
///    or 4, nor `[3]` for batch 2: batch cardinality is part of the contract.
/// 4. `width >= 1` AND the payload length is EXACTLY `batch * width` — extra
///    trailing rows or truncated payloads are malformed output, never
///    partially readable.
/// 5. `score_index` (when set) is strictly `< width`; the default column is
///    `width - 1` (the positive logit of `[neg, pos]` cross-encoders, the
///    only logit of single-width outputs).
/// 6. Every extracted score is finite — NaN/Inf logits reject the batch.
pub fn decode_reranker_output(shape: &[usize], data: &[f32], batch: usize, score_index: Option<usize>) -> Option<Vec<f32>> {
    if batch == 0 {
        return Some(Vec::new());
    }
    if !(shape.len() == 1 || shape.len() == 2) {
        return None;
    }
    if shape[0] != batch {
        return None;
    }
    let width = if shape.len() == 2 { *shape.get(1)? } else { 1 };
    if width == 0 {
        return None;
    }
    if data.len() != batch.checked_mul(width)? {
        return None;
    }
    let col = match score_index {
        Some(i) if i < width => i,
        Some(_) => return None,
        None => width - 1,
    };
    let mut out = Vec::with_capacity(batch);
    for row in 0..batch {
        let s = data[row * width + col];
        if !s.is_finite() {
            return None;
        }
        out.push(s);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_dir(json: Option<&str>, config: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(j) = json {
            std::fs::write(dir.path().join("mem_model.json"), j).unwrap();
        }
        if let Some(c) = config {
            std::fs::write(dir.path().join("config.json"), c).unwrap();
        }
        dir
    }

    #[test]
    fn absent_manifest_yields_none_and_legacy_default() {
        let dir = write_dir(None, None);
        assert!(load_embedder_manifest(dir.path().to_str().unwrap()).unwrap().is_none());
        assert!(load_reranker_manifest(dir.path().to_str().unwrap()).unwrap().is_none());
        let d = EmbedderManifest::default();
        assert_eq!(d.weights_file, "model-int8.onnx");
        assert_eq!(d.pooling, PoolingMode::Cls);
        assert!(d.normalize);
        assert_eq!(d.query_prefix, "");
        assert_eq!(d.doc_prefix, "");
        assert_eq!(d.max_seq_len, 512);
        assert_eq!(d.max_words, Some(384));
        assert_eq!(d.truncate_dim, None);
        let c = EmbedderCalibration::default();
        assert_eq!(c.profile_dense_floor_strict, 0.70);
        assert_eq!(c.profile_dense_floor_broad, 0.65);
        assert_eq!(c.intent_margin_scale, 0.05);
        assert_eq!(c.intent_min_separation, 0.01);
    }

    #[test]
    fn malformed_json_fails_loudly() {
        let dir = write_dir(Some("{not json"), None);
        let err = load_embedder_manifest(dir.path().to_str().unwrap());
        assert!(err.is_err(), "malformed JSON must fail loading, never silently degrade");
    }

    #[test]
    fn unknown_field_fails_loudly() {
        let dir = write_dir(Some(r#"{"pooling":"mean","surprise":1}"#), None);
        assert!(load_embedder_manifest(dir.path().to_str().unwrap()).is_err());
        let dir2 = write_dir(Some(r#"{"passage_tokens":300,"bogus":true}"#), None);
        assert!(load_reranker_manifest(dir2.path().to_str().unwrap()).is_err());
    }

    #[test]
    fn path_traversal_weights_file_rejected() {
        for bad in ["../a.onnx", "sub/a.onnx", "a\\b.onnx", "", "/abs.onnx", "..\\x.onnx"] {
            let body = format!(r#"{{"weights_file":"{bad}"}}"#).replace('\\', "\\\\");
            let dir = write_dir(Some(&body), None);
            assert!(
                load_embedder_manifest(dir.path().to_str().unwrap()).is_err(),
                "weights_file {bad:?} must be rejected"
            );
        }
        let good = write_dir(Some(r#"{"weights_file":"model-q8.onnx"}"#), None);
        let m = load_embedder_manifest(good.path().to_str().unwrap()).unwrap().unwrap();
        assert_eq!(m.weights_file, "model-q8.onnx");
    }

    #[test]
    fn zero_and_out_of_range_values_rejected() {
        for (body, what) in [
            (r#"{"max_seq_len":0}"#, "max_seq_len 0"),
            (r#"{"max_words":0}"#, "max_words 0"),
            (r#"{"truncate_dim":0}"#, "truncate_dim 0"),
            (r#"{"passage_tokens":0}"#, "passage_tokens 0"),
        ] {
            let dir = write_dir(Some(body), Some(r#"{"hidden_size":384,"max_position_embeddings":512}"#));
            let err = load_embedder_manifest(dir.path().to_str().unwrap());
            let rerr = load_reranker_manifest(dir.path().to_str().unwrap());
            assert!(err.is_err() || rerr.is_err(), "{what} must be rejected");
        }
    }

    #[test]
    fn truncate_dim_above_hidden_rejected() {
        let dir = write_dir(Some(r#"{"truncate_dim":512}"#), Some(r#"{"hidden_size":384}"#));
        assert!(load_embedder_manifest(dir.path().to_str().unwrap()).is_err());
        let ok = write_dir(Some(r#"{"truncate_dim":128}"#), Some(r#"{"hidden_size":384}"#));
        assert_eq!(
            load_embedder_manifest(ok.path().to_str().unwrap()).unwrap().unwrap().truncate_dim,
            Some(128)
        );
    }

    #[test]
    fn calibration_ranges_enforced() {
        for (body, what) in [
            (r#"{"calibration":{"profile_dense_floor_strict":1.5}}"#, "floor above 1.0"),
            (r#"{"calibration":{"profile_dense_floor_strict":-0.1}}"#, "negative floor"),
            (r#"{"calibration":{"profile_dense_floor_strict":0.5,"profile_dense_floor_broad":0.6}}"#, "broad above strict"),
            (r#"{"calibration":{"intent_margin_scale":0.0}}"#, "zero margin scale"),
            (r#"{"calibration":{"intent_margin_scale":-1.0}}"#, "negative margin scale"),
            (r#"{"calibration":{"intent_min_separation":-0.5}}"#, "negative separation"),
            (r#"{"calibration":{"profile_dense_floor_strict":1e400}}"#, "non-finite floor"),
        ] {
            let dir = write_dir(Some(body), None);
            assert!(
                load_embedder_manifest(dir.path().to_str().unwrap()).is_err(),
                "{what} must be rejected"
            );
        }
        let ok = write_dir(Some(r#"{"calibration":{"profile_dense_floor_strict":0.6,"profile_dense_floor_broad":0.5}}"#), None);
        let m = load_embedder_manifest(ok.path().to_str().unwrap()).unwrap().unwrap();
        assert_eq!(m.calibration.profile_dense_floor_strict, 0.6);
        assert_eq!(m.calibration.profile_dense_floor_broad, 0.5);
    }

    #[test]
    fn max_seq_len_capped_by_position_table() {
        let dir = write_dir(Some(r#"{"max_seq_len":8192}"#), Some(r#"{"max_position_embeddings":512}"#));
        let m = load_embedder_manifest(dir.path().to_str().unwrap()).unwrap().unwrap();
        assert_eq!(m.max_seq_len, 512, "cap honors the model positional ceiling");
        // Explicit max_seq_len without max_words drops the 384-word pre-clip.
        assert_eq!(m.max_words, None);
        // Explicit max_words wins back the pre-clip.
        let dir2 = write_dir(Some(r#"{"max_seq_len":8192,"max_words":1000}"#), Some(r#"{"max_position_embeddings":8192}"#));
        let m2 = load_embedder_manifest(dir2.path().to_str().unwrap()).unwrap().unwrap();
        assert_eq!(m2.max_seq_len, 8192);
        assert_eq!(m2.max_words, Some(1000));
        // No max_seq_len in manifest: legacy word pre-clip is preserved.
        let dir3 = write_dir(Some(r#"{"pooling":"mean"}"#), None);
        let m3 = load_embedder_manifest(dir3.path().to_str().unwrap()).unwrap().unwrap();
        assert_eq!(m3.max_words, Some(384));
    }

    #[test]
    fn reranker_manifest_validates_and_defaults() {
        let dir = write_dir(Some(r#"{"max_seq_len":1024,"passage_tokens":512,"score_index":1}"#), Some(r#"{"max_position_embeddings":512}"#));
        let m = load_reranker_manifest(dir.path().to_str().unwrap()).unwrap().unwrap();
        assert_eq!(m.max_seq_len, Some(512), "capped by positional table");
        assert_eq!(m.passage_tokens, 512);
        assert_eq!(m.score_index, Some(1));
    }

    #[test]
    fn decode_reranker_output_strict_contract() {
        // 1-logit rows: legacy extraction, exact parity with the old path.
        let one = vec![0.5f32, -1.0, 2.0];
        assert_eq!(decode_reranker_output(&[3], &one, 3, None), Some(vec![0.5, -1.0, 2.0]));
        // 2-logit [neg, pos] rows: default is the last column.
        let two = vec![-3.0f32, 1.5, -2.0, 0.25];
        assert_eq!(decode_reranker_output(&[2, 2], &two, 2, None), Some(vec![1.5, 0.25]));
        // Explicit score_index 0 picks the negative column.
        assert_eq!(decode_reranker_output(&[2, 2], &two, 2, Some(0)), Some(vec![-3.0, -2.0]));
        // Out-of-bounds index is a clean None, never a panic.
        assert_eq!(decode_reranker_output(&[2, 2], &two, 2, Some(2)), None);
        // batch == 0 is a vacuous success regardless of shape.
        assert_eq!(decode_reranker_output(&[0], &[], 0, None), Some(Vec::new()));
        assert_eq!(decode_reranker_output(&[0, 2], &[], 0, None), Some(Vec::new()));

        // ── Q2 rejection table ──
        // [2] tensor against batch 1, 2, AND 4: batch cardinality is exact.
        assert_eq!(decode_reranker_output(&[2], &[0.5, -1.0], 1, None), None, "[2] must not serve batch 1");
        assert_eq!(decode_reranker_output(&[2], &[0.5, -1.0], 4, None), None, "[2] must not serve batch 4");
        assert_eq!(decode_reranker_output(&[2], &[0.5, -1.0], 2, None), Some(vec![0.5, -1.0]), "[2] IS batch 2");
        // [3] against batch 2 — never misread cardinality.
        assert_eq!(decode_reranker_output(&[3], &[0.5, -1.0, 2.0], 2, None), None);
        // Rank-3 token-level output is not a cross-encoder tensor.
        assert_eq!(decode_reranker_output(&[2, 4, 1], &[0.0; 8], 2, None), None);
        // Rank-0 scalar likewise.
        assert_eq!(decode_reranker_output(&[], &[0.5], 1, None), None);
        // Truncated payload: fewer elements than batch*width.
        assert_eq!(decode_reranker_output(&[2, 2], &two[..3], 2, None), None);
        // Extra trailing elements: payload length is EXACT.
        let mut extra = two.clone();
        extra.push(9.0);
        assert_eq!(decode_reranker_output(&[2, 2], &extra, 2, None), None, "trailing garbage is malformed");
        // Zero width is malformed for a non-empty batch.
        assert_eq!(decode_reranker_output(&[2, 0], &[], 2, None), None);
        // NaN/Inf logits reject the whole batch.
        assert_eq!(decode_reranker_output(&[2], &[f32::NAN, 1.0], 2, None), None);
        assert_eq!(decode_reranker_output(&[2], &[1.0, f32::INFINITY], 2, None), None);
    }

    #[test]
    fn max_seq_len_always_capped_by_position_embeddings() {
        // Manifest without explicit max_seq_len: the 512 default is still
        // capped by a smaller positional table — unconditionally.
        let dir = write_dir(Some(r#"{"pooling":"mean"}"#), Some(r#"{"hidden_size":384,"max_position_embeddings":128}"#));
        let m = load_embedder_manifest(dir.path().to_str().unwrap()).unwrap().unwrap();
        assert_eq!(m.max_seq_len, 128, "config.json positional table caps even the default budget");
        // And an explicit larger manifest value caps down as before.
        let dir2 = write_dir(Some(r#"{"max_seq_len":8192}"#), Some(r#"{"max_position_embeddings":128}"#));
        let m2 = load_embedder_manifest(dir2.path().to_str().unwrap()).unwrap().unwrap();
        assert_eq!(m2.max_seq_len, 128);
    }

    #[test]
    fn degenerate_geometry_rejected_loudly() {
        // max_seq_len 2 fits only [CLS][SEP] — every input would collapse.
        let dir = write_dir(Some(r#"{"max_seq_len":2}"#), Some(r#"{"hidden_size":384,"max_position_embeddings":512}"#));
        let err = load_embedder_manifest(dir.path().to_str().unwrap());
        assert!(err.is_err(), "max_seq_len 2 must be rejected: {err:?}");
        assert!(err.unwrap_err().contains("degenerate"), "the rejection says why");
        // Below-16 values are all degenerate; 16 itself is the floor.
        let dir = write_dir(Some(r#"{"max_seq_len":15}"#), Some(r#"{"hidden_size":384,"max_position_embeddings":512}"#));
        assert!(load_embedder_manifest(dir.path().to_str().unwrap()).is_err());
        let dir = write_dir(Some(r#"{"max_seq_len":16}"#), Some(r#"{"hidden_size":384,"max_position_embeddings":512}"#));
        assert!(load_embedder_manifest(dir.path().to_str().unwrap()).is_ok(), "16 is the accepted floor");
        // truncate_dim 1 collapses half of unrelated texts onto identical ±1 vectors.
        let dir = write_dir(Some(r#"{"truncate_dim":1}"#), Some(r#"{"hidden_size":384,"max_position_embeddings":512}"#));
        let err = load_embedder_manifest(dir.path().to_str().unwrap());
        assert!(err.is_err(), "truncate_dim 1 must be rejected: {err:?}");
        assert!(err.unwrap_err().contains("degenerate"), "the rejection says why");
        let dir = write_dir(Some(r#"{"truncate_dim":31}"#), Some(r#"{"hidden_size":384,"max_position_embeddings":512}"#));
        assert!(load_embedder_manifest(dir.path().to_str().unwrap()).is_err());
        let dir = write_dir(Some(r#"{"truncate_dim":32}"#), Some(r#"{"hidden_size":384,"max_position_embeddings":512}"#));
        assert!(load_embedder_manifest(dir.path().to_str().unwrap()).is_ok(), "32 is the accepted floor");
        // fact_merge_threshold validation: range 0.50..=1.0, finite.
        let dir = write_dir(Some(r#"{"calibration":{"fact_merge_threshold":0.3}}"#), None);
        assert!(load_embedder_manifest(dir.path().to_str().unwrap()).is_err(), "0.3 is too lossy for durable writes");
        let dir = write_dir(Some(r#"{"calibration":{"fact_merge_threshold":0.95}}"#), None);
        let m = load_embedder_manifest(dir.path().to_str().unwrap()).unwrap().unwrap();
        assert_eq!(m.calibration.fact_merge_threshold, 0.95);
        // The default is the exact legacy constant.
        assert_eq!(EmbedderCalibration::default().fact_merge_threshold, 0.92);
    }

    #[test]
    fn weights_file_validation_single_component_idioms() {
        // Plain file names pass through unchanged.
        assert_eq!(validate_weights_file("model-int8.onnx").as_deref(), Ok("model-int8.onnx"));
        assert_eq!(validate_weights_file("a b.onnx").as_deref(), Ok("a b.onnx"), "interior spaces are legal in file names");
        // "." and ".." are navigation, not file names.
        assert!(validate_weights_file(".").is_err());
        assert!(validate_weights_file("..").is_err());
        // Path separators in either direction.
        assert!(validate_weights_file("a/b").is_err());
        assert!(validate_weights_file("../a").is_err());
        assert!(validate_weights_file("sub/a.onnx").is_err());
        // Empty and whitespace-padded names.
        assert!(validate_weights_file("").is_err());
        assert!(validate_weights_file(" model.onnx").is_err(), "leading whitespace");
        assert!(validate_weights_file("model.onnx ").is_err(), "trailing whitespace");
    }
}
