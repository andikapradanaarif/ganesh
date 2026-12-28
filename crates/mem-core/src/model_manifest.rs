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
use std::io::Read as _;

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

/// Retrieval calibration constants carried by the optional QA verifier
/// manifest. Defaults match the frozen SQuAD 2.0 MiniLM constants bit-for-bit.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QaCalibration {
    /// Span-vs-null unanswerability threshold (default 0.0).
    pub unanswerable_threshold: f32,
    /// Minimum QA margin for `confidence: "supported"` (default 0.5).
    pub supported_margin: f64,
    /// Optional confident-extraction early-exit margin (default None = off).
    pub early_exit_margin: Option<f32>,
}

impl Default for QaCalibration {
    fn default() -> Self {
        QaCalibration {
            unanswerable_threshold: 0.0,
            supported_margin: 0.5,
            early_exit_margin: None,
        }
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawQaCalibration {
    unanswerable_threshold: Option<f32>,
    supported_margin: Option<f64>,
    early_exit_margin: Option<f32>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RawQaManifest {
    weights_file: Option<String>,
    max_seq_len: Option<usize>,
    question_max_words: Option<usize>,
    passage_max_words: Option<usize>,
    max_answer_tokens: Option<usize>,
    start_output_name: Option<String>,
    end_output_name: Option<String>,
    calibration: Option<RawQaCalibration>,
}

/// Validated QA verifier manifest. `Default` reproduces the exact frozen
/// MiniLM SQuAD 2.0 settings bit-for-bit.
#[derive(Clone, Debug)]
pub struct QaManifest {
    pub weights_file: String,
    pub max_seq_len: usize,
    pub question_max_words: usize,
    pub passage_max_words: usize,
    pub max_answer_tokens: usize,
    pub start_output_name: Option<String>,
    pub end_output_name: Option<String>,
    pub calibration: QaCalibration,
}

impl Default for QaManifest {
    fn default() -> Self {
        QaManifest {
            weights_file: "model-int8.onnx".to_string(),
            max_seq_len: 512,
            question_max_words: 64,
            passage_max_words: 384,
            max_answer_tokens: 30,
            start_output_name: None,
            end_output_name: None,
            calibration: QaCalibration::default(),
        }
    }
}

/// A weights filename must be a single relative file name — no empty string,
/// no path separators, no parent traversal. The model directory is the
/// security boundary; a manifest must never reach outside it.
pub fn validate_weights_file(name: &str) -> Result<String, String> {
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

/// Load and validate `<dir>/mem_model.json` as a QA verifier manifest, same
/// fail-loud contract as embedder and reranker manifests.
pub fn load_qa_manifest(dir: &str) -> Result<Option<QaManifest>, String> {
    let path = format!("{dir}/mem_model.json");
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("{path}: unreadable ({e})")),
    };
    let raw: RawQaManifest =
        serde_json::from_str(&text).map_err(|e| format!("{path}: invalid JSON or schema: {e}"))?;
    let (max_positions, _) = config_values(dir);
    let mut out = QaManifest::default();
    if let Some(w) = raw.weights_file.as_deref() {
        out.weights_file = validate_weights_file(w).map_err(|m| format!("{path}: {m}"))?;
    }
    let raw_seq = raw.max_seq_len.unwrap_or(512);
    out.max_seq_len = max_positions.map(|cap| raw_seq.min(cap)).unwrap_or(raw_seq);
    if out.max_seq_len < 32 {
        return Err(format!("{path}: max_seq_len {} is degenerate (< 32)", out.max_seq_len));
    }
    if let Some(q) = raw.question_max_words {
        if q == 0 {
            return Err(format!("{path}: question_max_words must be >= 1"));
        }
        out.question_max_words = q;
    }
    if let Some(p) = raw.passage_max_words {
        if p == 0 {
            return Err(format!("{path}: passage_max_words must be >= 1"));
        }
        out.passage_max_words = p;
    }
    if let Some(a) = raw.max_answer_tokens {
        if a == 0 {
            return Err(format!("{path}: max_answer_tokens must be >= 1"));
        }
        out.max_answer_tokens = a;
    }
    if let Some(s) = raw.start_output_name {
        if s.trim().is_empty() {
            return Err(format!("{path}: start_output_name must not be empty"));
        }
        out.start_output_name = Some(s);
    }
    if let Some(e) = raw.end_output_name {
        if e.trim().is_empty() {
            return Err(format!("{path}: end_output_name must not be empty"));
        }
        out.end_output_name = Some(e);
    }
    if let (Some(s), Some(e)) = (out.start_output_name.as_deref(), out.end_output_name.as_deref()) {
        if s == e {
            return Err(format!("{path}: start_output_name and end_output_name must differ ({s:?})"));
        }
    }
    if let Some(cal) = raw.calibration {
        if let Some(v) = cal.unanswerable_threshold {
            if !v.is_finite() {
                return Err(format!("{path}: unanswerable_threshold {v} must be finite"));
            }
            out.calibration.unanswerable_threshold = v;
        }
        if let Some(v) = cal.supported_margin {
            if !v.is_finite() {
                return Err(format!("{path}: supported_margin {v} must be finite"));
            }
            out.calibration.supported_margin = v;
        }
        if let Some(v) = cal.early_exit_margin {
            if !v.is_finite() {
                return Err(format!("{path}: early_exit_margin {v} must be finite"));
            }
            out.calibration.early_exit_margin = Some(v);
        }
    }
    Ok(Some(out))
}

// ---------------------------------------------------------------------------
// Streamed file hashing (64 KiB buffer — never loads full weights into RAM)
// ---------------------------------------------------------------------------

/// Feed `path` into an existing SHA-256 hasher using a fixed 64 KiB buffer.
/// Returns the exact byte length streamed.
pub fn stream_sha256_update(hasher: &mut sha2::Sha256, path: &std::path::Path) -> std::io::Result<u64> {
    use sha2::Digest;
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = [0u8; 65536];
    let mut total = 0u64;
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(total),
            Ok(n) => {
                hasher.update(&buf[..n]);
                total += n as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

/// Streamed `(byte_len, full_sha256_hex)` for a single file.
pub fn stream_sha256_file_with_len(path: &std::path::Path) -> std::io::Result<(u64, String)> {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    let len = stream_sha256_update(&mut hasher, path)?;
    Ok((len, format!("{:x}", hasher.finalize())))
}

/// Streamed 12-hex-char SHA-256 prefix matching the frozen report format.
/// Returns `"missing"` when absent and `"error"` on I/O failure.
pub fn sha256_file_prefix(path: &std::path::Path) -> String {
    match stream_sha256_file_with_len(path) {
        Ok((_, hex)) => hex[..12].to_string(),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => "missing".to_string(),
        Err(_) => "error".to_string(),
    }
}

// ---------------------------------------------------------------------------
// Zero-dependency ONNX external-data scanner (protobuf wire format)
// ---------------------------------------------------------------------------

const MAX_PROTO_DEPTH: usize = 32;

/// Streaming reader over a bounded sub-slice of a `File`, so scanning a large
/// single-file ONNX graph seeks past `raw_data` blobs instead of allocating
/// the full weights file in RAM.
type ProtoStream = std::io::BufReader<std::fs::File>;

struct ProtoReader<'a> {
    reader: &'a mut ProtoStream,
    pos: u64,
    end: u64,
}

impl<'a> ProtoReader<'a> {
    fn new(reader: &'a mut ProtoStream, start: u64, end: u64) -> Self {
        Self { reader, pos: start, end }
    }

    fn remaining(&self) -> u64 {
        self.end.saturating_sub(self.pos)
    }

    fn read_byte(&mut self) -> Result<u8, String> {
        if self.pos >= self.end {
            return Err("truncated protobuf data".to_string());
        }
        let mut b = [0u8; 1];
        self.reader.read_exact(&mut b).map_err(|e| format!("protobuf read error: {e}"))?;
        self.pos += 1;
        Ok(b[0])
    }

    fn read_varint(&mut self) -> Result<u64, String> {
        let mut out = 0u64;
        for shift in (0..64).step_by(7) {
            let b = self.read_byte()?;
            let val = (b & 0x7f) as u64;
            if shift == 63 && val > 1 {
                return Err("protobuf varint overflow".to_string());
            }
            out |= val << shift;
            if b & 0x80 == 0 {
                return Ok(out);
            }
        }
        Err("protobuf varint exceeds 10 bytes".to_string())
    }

    fn read_tag(&mut self) -> Result<Option<(u32, u8)>, String> {
        if self.remaining() == 0 {
            return Ok(None);
        }
        let tag = self.read_varint()?;
        let field = (tag >> 3) as u32;
        let wire = (tag & 0x07) as u8;
        if field == 0 {
            return Err("invalid protobuf field number 0".to_string());
        }
        Ok(Some((field, wire)))
    }

    fn read_len_delimited_bounds(&mut self) -> Result<(u64, u64), String> {
        let len = self.read_varint()?;
        if len > self.remaining() {
            return Err(format!("protobuf length {len} exceeds remaining {} bytes", self.remaining()));
        }
        let start = self.pos;
        let end = start + len;
        Ok((start, end))
    }

    fn seek_to(&mut self, pos: u64) -> Result<(), String> {
        if pos > self.end {
            return Err("protobuf seek past message boundary".to_string());
        }
        if pos == self.pos {
            return Ok(());
        }
        let delta = pos as i128 - self.pos as i128;
        let delta = i64::try_from(delta).map_err(|_| "protobuf seek distance overflows i64".to_string())?;
        self.reader
            .seek_relative(delta)
            .map_err(|e| format!("protobuf seek error: {e}"))?;
        self.pos = pos;
        Ok(())
    }

    fn skip_field(&mut self, wire: u8) -> Result<(), String> {
        match wire {
            0 => {
                let _ = self.read_varint()?;
                Ok(())
            }
            1 => {
                if self.remaining() < 8 {
                    return Err("truncated 64-bit protobuf field".to_string());
                }
                self.seek_to(self.pos + 8)
            }
            2 => {
                let (_, end) = self.read_len_delimited_bounds()?;
                self.seek_to(end)
            }
            5 => {
                if self.remaining() < 4 {
                    return Err("truncated 32-bit protobuf field".to_string());
                }
                self.seek_to(self.pos + 4)
            }
            other => Err(format!("unsupported protobuf wire type {other}")),
        }
    }

    fn read_string(&mut self) -> Result<String, String> {
        let (start, end) = self.read_len_delimited_bounds()?;
        let len = (end - start) as usize;
        let mut buf = vec![0u8; len];
        self.reader.read_exact(&mut buf).map_err(|e| format!("protobuf string read error: {e}"))?;
        self.pos = end;
        String::from_utf8(buf).map_err(|e| format!("invalid UTF-8 in protobuf string: {e}"))
    }
}

fn scan_string_entry(
    r: &mut ProtoStream,
    start: u64,
    end: u64,
) -> Result<(String, String), String> {
    let mut key = String::new();
    let mut value = String::new();
    let mut p = ProtoReader::new(r, start, end);
    while let Some((field, wire)) = p.read_tag()? {
        match (field, wire) {
            (1, 2) => key = p.read_string()?,
            (2, 2) => value = p.read_string()?,
            (_, w) => p.skip_field(w)?,
        }
    }
    Ok((key, value))
}

fn scan_tensor_proto(
    r: &mut ProtoStream,
    start: u64,
    end: u64,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let mut is_external = false;
    let mut locations: Vec<String> = Vec::new();
    let mut p = ProtoReader::new(r, start, end);
    while let Some((field, wire)) = p.read_tag()? {
        match (field, wire) {
            (13, 2) => {
                let (es, ee) = p.read_len_delimited_bounds()?;
                let (k, v) = scan_string_entry(p.reader, es, ee)?;
                p.pos = ee;
                if k == "location" {
                    let validated = validate_weights_file(&v)
                        .map_err(|m| format!("external_data location invalid: {m}"))?;
                    locations.push(validated);
                }
            }
            (14, 0) => {
                if p.read_varint()? == 1 {
                    is_external = true;
                }
            }
            (_, w) => p.skip_field(w)?,
        }
    }
    if is_external && locations.is_empty() {
        return Err("ONNX TensorProto sets data_location=EXTERNAL without a location entry".to_string());
    }
    out.extend(locations);
    Ok(())
}

fn scan_sparse_tensor_proto(
    r: &mut ProtoStream,
    start: u64,
    end: u64,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let mut p = ProtoReader::new(r, start, end);
    while let Some((field, wire)) = p.read_tag()? {
        match (field, wire) {
            (1 | 2, 2) => {
                let (ts, te) = p.read_len_delimited_bounds()?;
                scan_tensor_proto(p.reader, ts, te, out)?;
                p.pos = te;
            }
            (_, w) => p.skip_field(w)?,
        }
    }
    Ok(())
}

fn scan_attribute_proto(
    r: &mut ProtoStream,
    start: u64,
    end: u64,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<(), String> {
    if depth > MAX_PROTO_DEPTH {
        return Err("ONNX protobuf nesting exceeds depth limit".to_string());
    }
    let mut p = ProtoReader::new(r, start, end);
    while let Some((field, wire)) = p.read_tag()? {
        match (field, wire) {
            // Official onnx.proto AttributeProto field numbers:
            //   t = 5, g = 6, floats = 7, ints = 8 (may be packed wire 2),
            //   strings = 9, tensors = 10, graphs = 11,
            //   sparse_tensor = 22, sparse_tensors = 23.
            (5 | 10, 2) => {
                let (ts, te) = p.read_len_delimited_bounds()?;
                scan_tensor_proto(p.reader, ts, te, out)?;
                p.pos = te;
            }
            (6 | 11, 2) => {
                let (gs, ge) = p.read_len_delimited_bounds()?;
                scan_graph_proto(p.reader, gs, ge, depth + 1, out)?;
                p.pos = ge;
            }
            (22 | 23, 2) => {
                let (ss, se) = p.read_len_delimited_bounds()?;
                scan_sparse_tensor_proto(p.reader, ss, se, out)?;
                p.pos = se;
            }
            (_, w) => p.skip_field(w)?,
        }
    }
    Ok(())
}

fn scan_function_proto(
    r: &mut ProtoStream,
    start: u64,
    end: u64,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<(), String> {
    if depth > MAX_PROTO_DEPTH {
        return Err("ONNX protobuf nesting exceeds depth limit".to_string());
    }
    let mut p = ProtoReader::new(r, start, end);
    while let Some((field, wire)) = p.read_tag()? {
        match (field, wire) {
            // Official onnx.proto FunctionProto field numbers:
            //   attribute = 6 (repeated string parameter names — skipped),
            //   node = 7, attribute_proto = 11.
            (7, 2) => {
                let (ns, ne) = p.read_len_delimited_bounds()?;
                scan_node_proto(p.reader, ns, ne, depth, out)?;
                p.pos = ne;
            }
            (11, 2) => {
                let (as_, ae) = p.read_len_delimited_bounds()?;
                scan_attribute_proto(p.reader, as_, ae, depth, out)?;
                p.pos = ae;
            }
            (_, w) => p.skip_field(w)?,
        }
    }
    Ok(())
}

fn scan_node_proto(
    r: &mut ProtoStream,
    start: u64,
    end: u64,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<(), String> {
    let mut p = ProtoReader::new(r, start, end);
    while let Some((field, wire)) = p.read_tag()? {
        match (field, wire) {
            (5, 2) => {
                let (as_, ae) = p.read_len_delimited_bounds()?;
                scan_attribute_proto(p.reader, as_, ae, depth, out)?;
                p.pos = ae;
            }
            (_, w) => p.skip_field(w)?,
        }
    }
    Ok(())
}

fn scan_graph_proto(
    r: &mut ProtoStream,
    start: u64,
    end: u64,
    depth: usize,
    out: &mut Vec<String>,
) -> Result<(), String> {
    if depth > MAX_PROTO_DEPTH {
        return Err("ONNX protobuf nesting exceeds depth limit".to_string());
    }
    let mut p = ProtoReader::new(r, start, end);
    while let Some((field, wire)) = p.read_tag()? {
        match (field, wire) {
            (1, 2) => {
                let (ns, ne) = p.read_len_delimited_bounds()?;
                scan_node_proto(p.reader, ns, ne, depth, out)?;
                p.pos = ne;
            }
            (5, 2) => {
                let (ts, te) = p.read_len_delimited_bounds()?;
                scan_tensor_proto(p.reader, ts, te, out)?;
                p.pos = te;
            }
            (15, 2) => {
                let (ss, se) = p.read_len_delimited_bounds()?;
                scan_sparse_tensor_proto(p.reader, ss, se, out)?;
                p.pos = se;
            }
            (_, w) => p.skip_field(w)?,
        }
    }
    Ok(())
}

/// Discover all external tensor data filenames referenced by an ONNX model
/// graph (`TensorProto.external_data` / `data_location == EXTERNAL`), walking
/// `ModelProto.graph` initializers, sparse initializers, and nested subgraph
/// attributes. Every discovered filename is validated with
/// `validate_weights_file` (single filename inside the model directory — no
/// separators, `..`, or absolute paths). Returns sorted, deduplicated names.
pub fn onnx_external_data_files(onnx_path: &std::path::Path) -> Result<Vec<String>, String> {
    let file = std::fs::File::open(onnx_path)
        .map_err(|e| format!("{}: unreadable ONNX file ({e})", onnx_path.display()))?;
    let len = file
        .metadata()
        .map_err(|e| format!("{}: metadata failed ({e})", onnx_path.display()))?
        .len();
    let mut reader = std::io::BufReader::new(file);
    let mut out = Vec::new();
    {
        let mut p = ProtoReader::new(&mut reader, 0, len);
        while let Some((field, wire)) = p.read_tag()? {
            match (field, wire) {
                // ModelProto.graph (field 7)
                (7, 2) => {
                    let (gs, ge) = p.read_len_delimited_bounds()?;
                    scan_graph_proto(p.reader, gs, ge, 0, &mut out)?;
                    p.pos = ge;
                }
                // ModelProto.functions (field 25)
                (25, 2) => {
                    let (fs, fe) = p.read_len_delimited_bounds()?;
                    scan_function_proto(p.reader, fs, fe, 0, &mut out)?;
                    p.pos = fe;
                }
                (_, w) => p.skip_field(w)?,
            }
        }
    }
    out.sort();
    out.dedup();
    Ok(out)
}

/// Discover and verify that every external tensor data file referenced by
/// `<dir>/<weights_file>` exists as a regular file inside `dir`.
pub fn verify_external_data_files(dir: &str, weights_file: &str) -> Result<Vec<String>, String> {
    let onnx_path = std::path::Path::new(dir).join(weights_file);
    let external = onnx_external_data_files(&onnx_path)?;
    for name in &external {
        let full = std::path::Path::new(dir).join(name);
        if !full.is_file() {
            return Err(format!(
                "ONNX model {} references missing external data file {:?} in {dir}",
                onnx_path.display(),
                name
            ));
        }
    }
    Ok(external)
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

    // Minimal protobuf encoders for synthetic ONNX external-data tests.
    fn pb_varint(out: &mut Vec<u8>, mut v: u64) {
        while v >= 0x80 {
            out.push(((v as u8) & 0x7f) | 0x80);
            v >>= 7;
        }
        out.push(v as u8);
    }
    fn pb_tag(out: &mut Vec<u8>, field: u32, wire: u8) {
        pb_varint(out, ((field as u64) << 3) | (wire as u64));
    }
    fn pb_bytes(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
        pb_tag(out, field, 2);
        pb_varint(out, bytes.len() as u64);
        out.extend_from_slice(bytes);
    }
    fn pb_external_tensor(location: &str) -> Vec<u8> {
        let mut entry = Vec::new();
        pb_bytes(&mut entry, 1, b"location");
        pb_bytes(&mut entry, 2, location.as_bytes());
        let mut tensor = Vec::new();
        pb_bytes(&mut tensor, 13, &entry);
        pb_tag(&mut tensor, 14, 0);
        pb_varint(&mut tensor, 1); // EXTERNAL
        tensor
    }
    fn pb_model_with_graph(graph: &[u8]) -> Vec<u8> {
        let mut model = Vec::new();
        pb_bytes(&mut model, 7, graph);
        model
    }

    #[test]
    fn onnx_external_data_discovers_initializer_and_nested_subgraph() {
        let mut sub_graph = Vec::new();
        pb_bytes(&mut sub_graph, 5, &pb_external_tensor("weights_b.bin"));
        let mut attr_g = Vec::new();
        pb_bytes(&mut attr_g, 6, &sub_graph); // AttributeProto.g (field 6)
        let mut sub_graph_2 = Vec::new();
        pb_bytes(&mut sub_graph_2, 5, &pb_external_tensor("weights_d.bin"));
        let mut attr_graphs = Vec::new();
        pb_bytes(&mut attr_graphs, 11, &sub_graph_2); // AttributeProto.graphs (field 11)
        let mut attr_t = Vec::new();
        pb_bytes(&mut attr_t, 5, &pb_external_tensor("weights_a.bin")); // AttributeProto.t (field 5)
        let mut attr_tensors = Vec::new();
        pb_bytes(&mut attr_tensors, 10, &pb_external_tensor("weights_c.bin")); // AttributeProto.tensors (field 10)
        // Standard Resize/Split attributes that MUST be skipped cleanly, never misparsed:
        // proto3-packed ints = [0, 2, 1, 3] (field 8, wire 2) and strings = ["nearest"] (field 9, wire 2).
        let mut attr_packed_ints = Vec::new();
        pb_bytes(&mut attr_packed_ints, 8, &[0, 2, 1, 3]);
        let mut attr_strings = Vec::new();
        pb_bytes(&mut attr_strings, 9, b"nearest");
        let mut node = Vec::new();
        pb_bytes(&mut node, 5, &attr_g);
        pb_bytes(&mut node, 5, &attr_graphs);
        pb_bytes(&mut node, 5, &attr_t);
        pb_bytes(&mut node, 5, &attr_tensors);
        pb_bytes(&mut node, 5, &attr_packed_ints);
        pb_bytes(&mut node, 5, &attr_strings);

        // Official FunctionProto field numbers inside ModelProto.functions
        // (field 25): attribute = 6, node = 7, attribute_proto = 11.
        let mut fn_attr_t = Vec::new();
        pb_bytes(&mut fn_attr_t, 5, &pb_external_tensor("weights_fn.bin"));
        let mut fn_node = Vec::new();
        pb_bytes(&mut fn_node, 5, &fn_attr_t);
        let mut fn_default_attr = Vec::new();
        pb_bytes(&mut fn_default_attr, 5, &pb_external_tensor("default.bin"));
        let mut func = Vec::new();
        pb_bytes(&mut func, 6, b"alpha");
        pb_bytes(&mut func, 7, &fn_node);
        pb_bytes(&mut func, 11, &fn_default_attr);

        let mut sparse = Vec::new();
        pb_bytes(&mut sparse, 1, &pb_external_tensor("weights_a.bin")); // duplicate -> deduped

        let mut graph = Vec::new();
        pb_bytes(&mut graph, 5, &pb_external_tensor("model.onnx_data"));
        pb_bytes(&mut graph, 15, &sparse);
        pb_bytes(&mut graph, 1, &node);

        let mut model = pb_model_with_graph(&graph);
        pb_bytes(&mut model, 25, &func);

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("model.onnx");
        std::fs::write(&path, &model).unwrap();
        let found = onnx_external_data_files(&path).unwrap();
        assert_eq!(
            found,
            vec![
                "default.bin",
                "model.onnx_data",
                "weights_a.bin",
                "weights_b.bin",
                "weights_c.bin",
                "weights_d.bin",
                "weights_fn.bin",
            ]
        );

        // Missing external file fails verify_external_data_files loudly.
        assert!(verify_external_data_files(dir.path().to_str().unwrap(), "model.onnx").is_err());
        for f in &found {
            std::fs::write(dir.path().join(f), b"weights").unwrap();
        }
        assert_eq!(verify_external_data_files(dir.path().to_str().unwrap(), "model.onnx").unwrap(), found);
    }

    #[test]
    fn onnx_external_data_rejects_traversal_inside_g_subgraph() {
        let mut sub_graph = Vec::new();
        pb_bytes(&mut sub_graph, 5, &pb_external_tensor("../escape.bin"));
        let mut attr_g = Vec::new();
        pb_bytes(&mut attr_g, 6, &sub_graph); // AttributeProto.g
        let mut node = Vec::new();
        pb_bytes(&mut node, 5, &attr_g);
        let mut graph = Vec::new();
        pb_bytes(&mut graph, 1, &node);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub_escape.onnx");
        std::fs::write(&path, pb_model_with_graph(&graph)).unwrap();
        assert!(
            onnx_external_data_files(&path).is_err(),
            "traversal inside AttributeProto.g (field 6) must be rejected"
        );
    }

    #[test]
    fn onnx_external_data_rejects_traversal_inside_function_fields() {
        for field in [7u32, 11u32] {
            let mut attr_t = Vec::new();
            pb_bytes(&mut attr_t, 5, &pb_external_tensor("../escape.bin"));
            let payload = if field == 7 {
                let mut node = Vec::new();
                pb_bytes(&mut node, 5, &attr_t);
                node
            } else {
                attr_t
            };
            let mut func = Vec::new();
            pb_bytes(&mut func, 6, b"alpha");
            pb_bytes(&mut func, field, &payload);
            let mut model = pb_model_with_graph(&[]);
            pb_bytes(&mut model, 25, &func);
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("function_escape.onnx");
            std::fs::write(&path, model).unwrap();
            assert!(
                onnx_external_data_files(&path).is_err(),
                "traversal inside FunctionProto field {field} must be rejected"
            );
        }
    }

    #[test]
    fn onnx_external_data_rejects_traversal_abs_and_truncation() {
        let dir = tempfile::tempdir().unwrap();
        for bad in ["../escape.bin", "/abs/path.bin", "sub/nested.bin", ""] {
            let mut graph = Vec::new();
            pb_bytes(&mut graph, 5, &pb_external_tensor(bad));
            let path = dir.path().join("bad.onnx");
            std::fs::write(&path, pb_model_with_graph(&graph)).unwrap();
            assert!(
                onnx_external_data_files(&path).is_err(),
                "external_data location {bad:?} must be rejected"
            );
        }
        // data_location == EXTERNAL without a location entry.
        let mut t = Vec::new();
        pb_tag(&mut t, 14, 0);
        pb_varint(&mut t, 1);
        let mut g = Vec::new();
        pb_bytes(&mut g, 5, &t);
        let path = dir.path().join("noloc.onnx");
        std::fs::write(&path, pb_model_with_graph(&g)).unwrap();
        assert!(onnx_external_data_files(&path).is_err());

        // Truncated wire bytes fail cleanly without panicking.
        let trunc = dir.path().join("trunc.onnx");
        std::fs::write(&trunc, [0x3a, 0x10, 0x01, 0x02]).unwrap();
        assert!(onnx_external_data_files(&trunc).is_err());
    }

    #[test]
    fn qa_manifest_validation_enforces_schema_and_ranges() {
        let d = write_dir(None, None);
        assert!(load_qa_manifest(d.path().to_str().unwrap()).unwrap().is_none());

        for (body, what) in [
            (r#"{"unknown":1}"#, "unknown field"),
            (r#"{"weights_file":"../qa.onnx"}"#, "path traversal"),
            (r#"{"max_seq_len":16}"#, "degenerate max_seq_len < 32"),
            (r#"{"question_max_words":0}"#, "zero question_max_words"),
            (r#"{"passage_max_words":0}"#, "zero passage_max_words"),
            (r#"{"max_answer_tokens":0}"#, "zero max_answer_tokens"),
            (r#"{"start_output_name":"logits","end_output_name":"logits"}"#, "equal start/end names"),
            (r#"{"start_output_name":"   "}"#, "blank start_output_name"),
            (r#"{"calibration":{"unanswerable_threshold":1e400}}"#, "non-finite threshold"),
            (r#"{"calibration":{"supported_margin":1e400}}"#, "non-finite supported_margin"),
            (r#"{"calibration":{"early_exit_margin":1e400}}"#, "non-finite early_exit_margin"),
        ] {
            let dir = write_dir(Some(body), Some(r#"{"max_position_embeddings":512}"#));
            assert!(
                load_qa_manifest(dir.path().to_str().unwrap()).is_err(),
                "{what} must be rejected"
            );
        }

        let ok = write_dir(
            Some(r#"{"weights_file":"qa-v2.onnx","max_seq_len":1024,"question_max_words":48,"passage_max_words":256,"max_answer_tokens":20,"start_output_name":"s","end_output_name":"e","calibration":{"unanswerable_threshold":0.25,"supported_margin":1.2,"early_exit_margin":3.0}}"#),
            Some(r#"{"max_position_embeddings":512}"#),
        );
        let m = load_qa_manifest(ok.path().to_str().unwrap()).unwrap().unwrap();
        assert_eq!(m.weights_file, "qa-v2.onnx");
        assert_eq!(m.max_seq_len, 512, "capped by config.json");
        assert_eq!(m.question_max_words, 48);
        assert_eq!(m.passage_max_words, 256);
        assert_eq!(m.max_answer_tokens, 20);
        assert_eq!(m.start_output_name.as_deref(), Some("s"));
        assert_eq!(m.end_output_name.as_deref(), Some("e"));
        assert_eq!(m.calibration.unanswerable_threshold, 0.25);
        assert_eq!(m.calibration.supported_margin, 1.2);
        assert_eq!(m.calibration.early_exit_margin, Some(3.0));
    }

    #[test]
    fn mp2_external_data_mutates_embed_rerank_and_qa_hashes() {
        let mut graph = Vec::new();
        pb_bytes(&mut graph, 5, &pb_external_tensor("ext.bin"));
        let model_bytes = pb_model_with_graph(&graph);
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("model-int8.onnx"), &model_bytes).unwrap();
        std::fs::write(dir.path().join("config.json"), r#"{"max_position_embeddings":512}"#).unwrap();
        std::fs::write(dir.path().join("tokenizer.json"), "{}").unwrap();
        std::fs::write(dir.path().join("ext.bin"), b"version-1").unwrap();
        let d = dir.path().to_str().unwrap();

        let e1 = crate::embed::local_model_hash_for_dir(d);
        let r1 = crate::rerank::artifact_hash_for_dir(d, &RerankerManifest::default());
        let q1 = crate::qa_verify::artifact_hash_for_dir(d, &QaManifest::default());

        std::fs::write(dir.path().join("ext.bin"), b"version-2").unwrap();
        let e2 = crate::embed::local_model_hash_for_dir(d);
        let r2 = crate::rerank::artifact_hash_for_dir(d, &RerankerManifest::default());
        let q2 = crate::qa_verify::artifact_hash_for_dir(d, &QaManifest::default());

        assert_ne!(e1, e2, "embedder hash must change when external data bytes change");
        assert_ne!(r1, r2, "reranker hash must change when external data bytes change");
        assert_ne!(q1, q2, "QA hash must change when external data bytes change");
    }
}
