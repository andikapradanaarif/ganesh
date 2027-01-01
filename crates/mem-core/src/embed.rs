//! Local dense bi-encoder embedder — INT8 ONNX Runtime edition (M2).
//!
//! Frozen configuration:
//! - Model: BAAI/bge-small-en-v1.5 (384-dim), dynamic INT8 ONNX
//!   (Xenova/bge-small-en-v1.5 onnx/model_quantized.onnx, sha256 logged per report).
//! - Runtime: ONNX Runtime CPU execution provider via `ort`, zero network at
//!   runtime, no provider calls.
//! - Input: single text, truncated to 384 whitespace tokens, sequence capped
//!   at 512. CLS pooling + L2 normalization (BGE convention). Queries use the
//!   BGE short query directly (no instruction prefix needed for short
//!   query-to-passage retrieval of this class; kept symmetric for simplicity).
//! - Batched inference: all texts embedded in one padded forward pass.

use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::Tensor;
use std::sync::{Mutex, OnceLock};
use tokenizers::Tokenizer;

/// Geometry invariant of every embedding this engine ever emits or compares:
/// non-empty, every element finite, unit length within tolerance. Dense recall
/// cosine math is only meaningful on L2-normalized vectors — a raw hidden
/// state (norm ~8) or a NaN-poisoned vector is not an embedding and must
/// never reach the store, the deduplication path, or a calibration probe.
pub fn is_valid_unit_vector(v: &[f32]) -> bool {
    if v.is_empty() {
        return false;
    }
    if v.iter().any(|x| !x.is_finite()) {
        return false;
    }
    let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    (norm - 1.0).abs() <= 1e-3
}

/// Validate the ONNX graph's input signature for transformer encoder models
/// and report whether it takes token_type_ids. The contract is exact:
/// input_ids and attention_mask MUST be present, no other inputs beyond the
/// optional token_type_ids are supported, and every input must be an integer
/// tensor (we feed i64). Named binding makes input ORDER irrelevant, but a
/// graph requiring inputs we do not produce (position_ids, segment weirdness)
/// or non-integer types can never be driven correctly — refuse loudly.
pub(crate) fn validate_onnx_inputs(session: &Session, model_kind: &str) -> Option<bool> {
    use ort::value::ValueType;
    let names: Vec<&str> = session.inputs.iter().map(|i| i.name.as_str()).collect();
    for required in ["input_ids", "attention_mask"] {
        if !names.contains(&required) {
            eprintln!("{model_kind} graph lacks required input {required:?} (has {names:?}) — refusing to load");
            return None;
        }
    }
    for input in &session.inputs {
        if !matches!(input.name.as_str(), "input_ids" | "attention_mask" | "token_type_ids") {
            eprintln!("{model_kind} graph requires unsupported input {:?} — refusing to load", input.name);
            return None;
        }
        let integer = matches!(
            &input.input_type,
            ValueType::Tensor { ty: ort::tensor::TensorElementType::Int64, .. }
        );
        if !integer {
            eprintln!("{model_kind} input {:?} is not an Int64 tensor — refusing to load", input.name);
            return None;
        }
    }
    Some(names.contains(&"token_type_ids"))
}

pub struct LocalEmbedder {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
    /// Whether the ONNX graph takes token_type_ids as a third input
    /// (BERT-style yes; RoBERTa/DeBERTa-style no).
    has_types: bool,
    /// Effective emitted vector width — hidden size, or the Matryoshka
    /// truncation width when the manifest sets truncate_dim. Drives
    /// dimension-aware pooling and the store's re-embed-on-dim-change logic.
    dim: usize,
    /// Output tensor name resolved at load time (the first output unless
    /// the manifest names a specific tensor) — SessionOutputs lookups are
    /// name-keyed, so the position is resolved once at load.
    output_tensor: String,
    /// Resolved portability manifest — the exact legacy defaults when the
    /// model directory carries no mem_model.json.
    manifest: crate::model_manifest::EmbedderManifest,
    /// Bundle identity of the directory this instance actually loaded from.
    /// LocalEmbedder instances are not necessarily the process-default model —
    /// load_from_dir builds isolated instances whose identity must certify
    /// THEIR OWN directory (matching LocalReranker::artifact_hash), never
    /// the process default's.
    bundle_hash: String,
    /// Query prefix resolved ONCE at load time (env override wins, else the
    /// manifest value). Immutable for the instance's lifetime, so on-disk or
    /// environment edits after startup cannot drift behavior away from the
    /// certified bundle identity.
    effective_query_prefix: String,
    /// Whether the directory carried a mem_model.json AT LOAD TIME. Captured
    /// immutably so status certification never re-reads the disk — moving or
    /// editing files after startup cannot drift the reported identity.
    manifest_present: bool,
    /// Resolved weights path at load time — status material only, captured
    /// once so post-load filesystem changes cannot drift the status line.
    weights_path: String,
    /// sha256 prefix of the weights file measured ONCE at load time. Status
    /// certification performs zero post-load disk reads (and zero repeated
    /// 34 MB hashing) — this digest IS the load-time measurement.
    weights_digest: String,
    /// Whether the loaded model references external ONNX tensor data files.
    /// Captured at load time so `status_summary()` stays zero-disk-read.
    has_external_data: bool,
}

static MODEL: OnceLock<Option<LocalEmbedder>> = OnceLock::new();

const DEFAULT_THREADS: usize = 6;
pub const DIM: usize = 384;

fn model_dir() -> String {
    mem_brand::env_var("EMBEDDER_MODEL_DIR")
        .unwrap_or_else(|_| "fixtures/embedder-model".to_string())
}

fn load() -> Option<LocalEmbedder> {
    load_from_dir(&model_dir())
}

/// Load an embedder from an explicit directory, outside the process-wide
/// OnceLock — the testable/cascade-shaped entry point (same contract as
/// `rerank::load_reranker_from`). A broken mem_model.json fails the load
/// loudly on stderr, exactly like a missing or corrupt weights file.
pub fn load_from_dir(dir: &str) -> Option<LocalEmbedder> {
    let mut manifest = match crate::model_manifest::load_embedder_manifest(dir) {
        Ok(m) => m.unwrap_or_default(),
        Err(e) => {
            eprintln!("embedder manifest invalid — refusing to load model: {e}");
            return None;
        }
    };
    // The positional embedding table is the hard ceiling whether or not a
    // manifest exists (the manifest loader already caps its own resolution;
    // this covers the absent-manifest default path). For the frozen
    // bge-small the table IS 512, so legacy behavior is bit-identical.
    if let Some(cap) = std::fs::read_to_string(format!("{dir}/config.json"))
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|v| v["max_position_embeddings"].as_u64())
    {
        manifest.max_seq_len = manifest.max_seq_len.min(cap as usize);
    }
    // Strip any padding/truncation baked into tokenizer.json: candidate
    // artifacts ship inference-time defaults (e.g. LEAF-IR Fixed(128) padding
    // + max_length 128 truncation) that would silently truncate long inputs
    // and pad short ones. Sequence control belongs to encode_text and the
    // manifest/config caps, mirroring qa_verify.rs. Frozen baseline
    // tokenizers carry None/None already, so this is bit-identical there.
    let tokenizer = load_tokenizer_stripped(&format!("{dir}/tokenizer.json"))?;
    let weights = format!("{dir}/{}", manifest.weights_file);
    if !std::path::Path::new(&weights).exists() {
        return None;
    }
    let external_files = match crate::model_manifest::verify_external_data_files(dir, &manifest.weights_file) {
        Ok(ext) => ext,
        Err(e) => {
            eprintln!("embedder external data invalid — refusing to load model: {e}");
            return None;
        }
    };
    let has_external_data = !external_files.is_empty();
    let session = Session::builder().ok()?
        .with_optimization_level(GraphOptimizationLevel::Level3).ok()?
        .with_intra_threads(mem_brand::env_var("ORT_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_THREADS)).ok()?
        .commit_from_file(&weights).ok()?;
    let has_types = validate_onnx_inputs(&session, "embedder")?;
    let output_tensor = match &manifest.output_name {
        Some(name) => {
            if !session.outputs.iter().any(|o| &o.name == name) {
                eprintln!("embedder manifest output_name {name:?} not present in model outputs — refusing to load");
                return None;
            }
            name.clone()
        }
        None => session.outputs.first().map(|o| o.name.clone())?,
    };
    // The effective query prefix is resolved ONCE here: the explicit env
    // override (even empty) wins over the manifest, and the result is frozen
    // into the instance so later environment or disk edits cannot drift the
    // behavior away from the certified bundle identity.
    let effective_query_prefix = mem_brand::env_var("EMBED_QUERY_PREFIX").unwrap_or_else(|_| manifest.query_prefix.clone());
    let (bundle_hash, weights_digest) = local_model_hash_and_weights_digest_with_external(dir, &external_files);
    // Immutable status certification material — measured once here so the
    // status line can never drift when files are moved or edited post-load
    // (and never re-hashes 34 MB of weights per report).
    let manifest_present = std::path::Path::new(&format!("{dir}/mem_model.json")).exists();
    let weights_path = weights.clone();
    let mut instance = LocalEmbedder {
        session: Mutex::new(session),
        tokenizer,
        has_types,
        dim: 0, // provisional — the smoke test measures the real width
        output_tensor,
        manifest,
        bundle_hash,
        effective_query_prefix,
        manifest_present,
        weights_path,
        weights_digest,
        has_external_data,
    };
    // Prefix headroom proof: a doc/query prefix that swallows the token
    // budget leaves no room for real content — every input would collapse
    // onto the prefix's own embedding. Refuse loudly at startup.
    for (label, prefix) in [("doc_prefix", instance.manifest.doc_prefix.as_str()), ("query_prefix", instance.effective_query_prefix.as_str())] {
        if prefix.is_empty() {
            continue;
        }
        let prefix_tokens = instance
            .tokenizer
            .encode(prefix, true)
            .map(|e| e.get_ids().len())
            .unwrap_or(usize::MAX);
        if prefix_tokens + 8 > instance.manifest.max_seq_len {
            eprintln!(
                "embedder {label} consumes {prefix_tokens} of {} token budget — content would be truncated away, refusing to load",
                instance.manifest.max_seq_len
            );
            return None;
        }
    }
    // Load-time compatibility proof through the REAL preprocessing paths:
    // distinct-length unrelated inputs (exercising padding AND the actual
    // doc/query prefix pipelines) must emit finite unit vectors of identical
    // non-zero width, the output rank must match the declared pooling
    // contract, truncation must fit the raw width — and the unrelated inputs
    // must NOT collapse onto near-identical vectors. The non-collapse check
    // is what makes degenerate geometry (a truncate_dim of a handful of
    // dimensions, or truncation erasing all distinguishing content) a
    // load-time refusal rather than a durable-fact-corrupting runtime
    // surprise. Failure is loud on stderr and fails the load.
    let doc_probe = ["Alice enjoys playing violin in Paris.".to_string(), "Bob repaired the wooden sailboat engine.".to_string()];
    let query_probe = ["Where does Alice live?".to_string(), "How does a sailboat engine work?".to_string()];
    let doc_emitted = match crate::models::Embedder::embed_batch(&instance, &doc_probe) {
        Some(v) if v.len() == 2 => v,
        other => {
            eprintln!(
                "embedder smoke test failed ({} rows emitted, expected 2) — manifest pooling/normalize contract does not match the model graph",
                other.as_ref().map(|v| v.len()).unwrap_or(0)
            );
            return None;
        }
    };
    let query_emitted = match instance.embed_queries(&query_probe) {
        Some(v) if v.len() == 2 => v,
        other => {
            eprintln!(
                "embedder query smoke test failed ({} rows emitted, expected 2) — query preprocessing does not match the model graph",
                other.as_ref().map(|v| v.len()).unwrap_or(0)
            );
            return None;
        }
    };
    for v in doc_emitted.iter().chain(query_emitted.iter()) {
        if !is_valid_unit_vector(v) {
            eprintln!("embedder smoke test emitted non-unit or non-finite vectors — refusing to load");
            return None;
        }
    }
    if doc_emitted[0].len() != query_emitted[0].len() {
        eprintln!("embedder smoke test doc/query widths differ — refusing to load");
        return None;
    }
    if dot(&doc_emitted[0], &doc_emitted[1]) >= 0.99 || dot(&query_emitted[0], &query_emitted[1]) >= 0.99 {
        eprintln!("embedder smoke test: unrelated inputs collapse onto near-identical vectors — degenerate geometry, refusing to load");
        return None;
    }
    // dim() reports the EMITTED width measured from the real graph output —
    // never a stale config.json hidden_size. Matryoshka truncation narrows
    // the vector before normalization, so store watermarks key on the
    // truncated width or the rows and the watermark never agree.
    instance.dim = doc_emitted[0].len();
    if instance.dim == 0 {
        eprintln!("embedder smoke test emitted zero-width vectors — refusing to load");
        return None;
    }
    Some(instance)
}

/// Truncate encoded sequences to `cap`, preserving the template's terminal
/// token (the final [SEP] for BERT-family pair/single templates). Naive
/// truncation chops the terminator off over-cap inputs and presents malformed
/// sequences to the model — and whitespace-word pre-caps do not guarantee
/// subword budgets, so over-cap inputs are real (384 mixed-vocabulary words
/// can exceed 512 WordPiece tokens).
pub(crate) fn truncate_keep_terminator(ids: &mut Vec<i64>, types: &mut Vec<i64>, mask: &mut Vec<i64>, cap: usize) {
    if ids.len() > cap && cap > 0 {
        let term_id = *ids.last().unwrap();
        let term_type = types.last().copied().unwrap_or(0);
        ids.truncate(cap);
        types.truncate(cap);
        mask.truncate(cap);
        ids[cap - 1] = term_id;
        if types.len() == ids.len() {
            types[cap - 1] = term_type;
        }
    }
}

/// Load a HF tokenizer.json with any baked-in inference-time padding and
/// truncation stripped. Candidate artifacts ship defaults (e.g. LEAF-IR
/// Fixed(128) padding + max_length 128 truncation, ettin max_length 7999)
/// that would otherwise silently truncate long inputs and pad short ones;
/// sequence control belongs to the encode paths and the manifest/config
/// caps. Frozen baseline tokenizers carry None/None already, so this is
/// bit-identical on the certified baseline.
pub(crate) fn load_tokenizer_stripped(path: &str) -> Option<Tokenizer> {
    let mut tokenizer = Tokenizer::from_file(path).ok()?;
    tokenizer.with_padding(None);
    let _ = tokenizer.with_truncation(None);
    Some(tokenizer)
}

fn encode_text(tok: &Tokenizer, prefix: &str, content: &str, max_words: Option<usize>, max_seq_len: usize) -> (Vec<i64>, Vec<i64>, Vec<i64>) {
    // The 384-whitespace-word pre-clip is a bge-small legacy budget. Manifests
    // that size the token budget explicitly (max_seq_len) drop the artificial
    // pre-clip unless they opt back in with max_words. The clip applies to
    // CONTENT ONLY — the prefix is prepended afterward, so a doc/query prefix
    // can never consume the content word budget (a long prefix would otherwise
    // eat the very words that distinguish one fact from another).
    let clipped: String;
    let input_content: &str = match max_words {
        Some(cap) => {
            clipped = content.split_whitespace().take(cap).collect::<Vec<_>>().join(" ");
            &clipped
        }
        None => content,
    };
    let owned: String;
    let input: &str = if prefix.is_empty() {
        input_content
    } else {
        owned = format!("{prefix}{input_content}");
        &owned
    };
    let encoding = match tok.encode(input, true) {
        Ok(e) => e,
        Err(_) => return (vec![], vec![], vec![]),
    };
    let mut ids: Vec<i64> = encoding.get_ids().iter().map(|&x| x as i64).collect();
    let mut types: Vec<i64> = encoding.get_type_ids().iter().map(|&x| x as i64).collect();
    let mut mask: Vec<i64> = encoding.get_attention_mask().iter().map(|&x| x as i64).collect();
    truncate_keep_terminator(&mut ids, &mut types, &mut mask, max_seq_len);
    (ids, types, mask)
}

/// Pure, unit-testable pooling over the raw output tensor of a bi-encoder
/// forward pass. `shape` is the tensor shape (`[n, dim]` pre-pooled or
/// `[n, maxlen, dim]` token-level), `data` the flat f32 payload, `masks` the
/// flat row-major attention mask (`n * maxlen`). Matryoshka truncation is
/// applied BEFORE L2 normalization (the exact MRL spec). Every bounds
/// violation — short tensor, zero-active-token rows, truncate_dim wider than
/// the raw width — is a clean `None`, never a panic inside the locked
/// inference region.
// The signature is the spec'd pure-testable contract — the parameters are
// genuinely orthogonal (tensor shape, payload, mask, batch geometry, mode,
// truncation, normalization) and bundling them would only obscure the test
// call sites.
#[allow(clippy::too_many_arguments)]
pub fn pool_embeddings(
    shape: &[usize],
    data: &[f32],
    masks: &[i64],
    n: usize,
    maxlen: usize,
    mode: crate::model_manifest::PoolingMode,
    truncate_dim: Option<usize>,
    normalize: bool,
) -> Option<Vec<Vec<f32>>> {
    use crate::model_manifest::PoolingMode;
    fn finish(mut v: Vec<f32>, truncate_dim: Option<usize>, normalize: bool) -> Option<Vec<f32>> {
        if v.iter().any(|x| !x.is_finite()) {
            // NaN/inf in a model output is a broken model, not an embedding.
            return None;
        }
        if let Some(td) = truncate_dim {
            if td > v.len() {
                return None;
            }
            v.truncate(td);
        }
        if normalize {
            let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            if !norm.is_finite() || norm <= 1e-6 {
                // A zero/near-zero vector has no direction — normalizing it
                // would amplify noise into a unit vector masquerading as an
                // embedding.
                return None;
            }
            for x in v.iter_mut() {
                *x /= norm;
            }
        } else if !crate::embed::is_valid_unit_vector(&v) {
            // normalize:false means the ONNX graph itself emits L2-normalized
            // vectors (sentence-transformer Normalize modules). Raw hidden
            // states (norm ~8 for unnormalized BGE) are NOT embeddings — the
            // manifest is simply wrong for this model, so refuse the vector
            // rather than corrupting dense recall geometry.
            return None;
        }
        Some(v)
    }
    let raw_dim = *shape.last()?;
    if n == 0 {
        // An empty batch is a vacuous success regardless of tensor shape.
        return Some(Vec::new());
    }
    if raw_dim == 0 || shape.first().copied() != Some(n) {
        // A non-empty batch against a zero-width or row-mismatched tensor is
        // malformed output — fail cleanly rather than fabricate rows.
        return None;
    }
    let mut out: Vec<Vec<f32>> = Vec::with_capacity(n);
    if shape.len() == 2 {
        // Pre-pooled output: rows are contiguous width-dim vectors. Only the
        // Pooled contract may consume a rank-2 tensor — Cls/Mean/LastToken
        // need token-level (rank-3) activations, and silently passing rows
        // through would certify a manifest/model mismatch as embeddings.
        if mode != PoolingMode::Pooled {
            return None;
        }
        for row in 0..n {
            let slice = data.get(row * raw_dim..row * raw_dim + raw_dim)?;
            out.push(finish(slice.to_vec(), truncate_dim, normalize)?);
        }
        return Some(out);
    }
    if shape.len() != 3 {
        return None;
    }
    if maxlen == 0 || shape[1] != maxlen {
        return None;
    }
    for row in 0..n {
        let row_base = row * maxlen * raw_dim;
        // Panic-free slicing: an unexpected tensor shape must yield no
        // embedding rather than panic inside the locked inference region
        // (a poisoned mutex would abort every subsequent search/open).
        data.get(row_base..row_base + maxlen * raw_dim)?;
        let mask_at = |col: usize| -> i64 {
            masks.get(row * maxlen + col).copied().unwrap_or(0)
        };
        let v: Vec<f32> = match mode {
            PoolingMode::Cls => {
                let slice = data.get(row_base..row_base + raw_dim)?;
                slice.to_vec()
            }
            PoolingMode::Mean => {
                let mut acc = vec![0f32; raw_dim];
                let mut active = 0usize;
                for col in 0..maxlen {
                    if mask_at(col) > 0 {
                        active += 1;
                        let cell = data.get(row_base + col * raw_dim..row_base + col * raw_dim + raw_dim)?;
                        for (a, x) in acc.iter_mut().zip(cell.iter()) {
                            *a += *x;
                        }
                    }
                }
                if active == 0 {
                    // A zero-active-token row has no mean — fail cleanly
                    // rather than emit a zero vector masquerading as an
                    // embedding (it would cosine-match everything at 0.0
                    // and silently corrupt dense recall).
                    return None;
                }
                for a in acc.iter_mut() {
                    *a /= active as f32;
                }
                acc
            }
            PoolingMode::LastToken => {
                // The last ACTIVE token. Right-padded sequences end at the
                // final mask>0 cell; left-padded sequences cluster active
                // tokens at the end — scanning backwards for the first
                // active cell is correct for both.
                let mut col = maxlen;
                loop {
                    if col == 0 {
                        return None;
                    }
                    col -= 1;
                    if mask_at(col) > 0 {
                        break;
                    }
                }
                let slice = data.get(row_base + col * raw_dim..row_base + col * raw_dim + raw_dim)?;
                slice.to_vec()
            }
            PoolingMode::Pooled => {
                // A pre-pooled model must emit a 2D tensor — a token-level
                // tensor contradicts the manifest contract.
                return None;
            }
        };
        out.push(finish(v, truncate_dim, normalize)?);
    }
    Some(out)
}

/// Embed a batch of texts, internally chunked into padded forward passes of
/// at most 32 texts so large imports stay within the memory envelope.
/// Returns one L2-normalized 384-dim vector per input (CLS pooling).
/// None when the model is unavailable.
pub fn embed_batch(texts: &[String]) -> Option<Vec<Vec<f32>>> {
    // Backend resolution happens exactly once per call — the registry read
    // takes a lock and the override clones an Arc, neither of which belongs
    // doubled on the import hot path. Timing/counting starts only once a
    // real backend is confirmed: an unavailable embedder performs zero
    // inference work, so it must report zero calls.
    if let Some(backend) = crate::models::embedder_override() {
        let timed = !texts.is_empty();
        let _embed_doc_timer = if timed { crate::profiling::timer(crate::profiling::Stage::EmbedDoc) } else { None };
        if timed {
            crate::profiling::record_embed_doc_batch(texts.len());
        }
        // Override output validation: a buggy remote backend must degrade to
        // the well-understood unavailable state (None), never write malformed
        // rows that trigger endless validity rebuilds. Cardinality is exact;
        // width is checked whenever the backend reports a nonzero dimension.
        let vectors = backend.embed_batch(texts)?;
        if vectors.len() != texts.len() {
            eprintln!("embedder override returned {} vectors for {} texts — treating as unavailable", vectors.len(), texts.len());
            return None;
        }
        let dim = backend.dim();
        if dim > 0 && vectors.iter().any(|v| v.len() != dim) {
            eprintln!("embedder override returned vectors of width != dim {dim} — treating as unavailable");
            return None;
        }
        if vectors.iter().any(|v| !is_valid_unit_vector(v)) {
            eprintln!("embedder override returned non-unit or non-finite vectors — treating as unavailable");
            return None;
        }
        return Some(vectors);
    }
    let model = MODEL.get_or_init(load).as_ref()?;
    let timed = !texts.is_empty();
    let _embed_doc_timer = if timed { crate::profiling::timer(crate::profiling::Stage::EmbedDoc) } else { None };
    if timed {
        crate::profiling::record_embed_doc_batch(texts.len());
    }
    crate::models::Embedder::embed_batch(model, texts)
}

/// Peak padded token budget per forward pass: rows * chunk_maxlen stays
/// within 16,384 tokens so the FP32 output tensor never exceeds ~64 MiB even
/// for 8k-context models (32 rows x 8192 tokens x 1024 dim x 4B would
/// otherwise spike past 1 GiB). For <= 512-token models 32 * 512 == 16,384
/// exactly, so chunk boundaries are bit-identical to the legacy fixed 32-row
/// batching.
const CHUNK_TOKEN_BUDGET: usize = 16_384;
const CHUNK_MAX_ROWS: usize = 32;

/// Greedy sub-batch packing: accumulate rows while the chunk stays within
/// CHUNK_MAX_ROWS and rows * chunk_maxlen <= token_budget, where chunk_maxlen
/// is the longest row IN the chunk (padding is uniform). A single row larger
/// than the budget always forms its own chunk — never dropped.
/// The single chunk-fit predicate shared by the precomputed planner and the
/// streaming encoder: a row candidate fits its chunk iff the row count stays
/// within CHUNK_MAX_ROWS AND the padded token volume (rows x chunk maxlen)
/// stays within CHUNK_TOKEN_BUDGET. Both callers special-case the first row
/// of a chunk (always accepted, however large) before consulting this.
fn chunk_would_exceed(candidate_rows: usize, candidate_maxlen: usize, token_budget: usize) -> bool {
    candidate_rows > CHUNK_MAX_ROWS || candidate_rows * candidate_maxlen > token_budget
}

/// Incremental chunk boundary tracker — the pure, testable core of the
/// streaming encoder. `push` returns the number of buffered rows to flush
/// BEFORE the current row when the row would exceed either chunk bound.
/// Uses the exact same predicate and greedy control flow as `plan_chunks`,
/// so streaming boundaries are bit-identical to precomputed planning (the
/// parity test pins this over adversarial length sequences).
struct Chunker {
    rows: usize,
    maxlen: usize,
}

impl Chunker {
    fn new() -> Self {
        Chunker { rows: 0, maxlen: 0 }
    }

    /// Register one row of `len` tokens. Returns `Some(rows_to_flush)` when
    /// the buffer must flush first, `None` when the row joins the buffer.
    fn push(&mut self, len: usize) -> Option<usize> {
        let candidate_rows = self.rows + 1;
        let candidate_maxlen = self.maxlen.max(len);
        if self.rows > 0 && chunk_would_exceed(candidate_rows, candidate_maxlen, CHUNK_TOKEN_BUDGET) {
            let flush = self.rows;
            self.rows = 1;
            self.maxlen = len;
            return Some(flush);
        }
        self.rows = candidate_rows;
        self.maxlen = candidate_maxlen;
        None
    }
}

#[cfg(test)]
fn plan_chunks(lengths: &[usize], token_budget: usize) -> Vec<(usize, usize)> {
    let mut chunks = Vec::new();
    let mut start = 0usize;
    while start < lengths.len() {
        let mut end = start;
        let mut maxlen = 0usize;
        while end < lengths.len() {
            let candidate_maxlen = maxlen.max(lengths[end]);
            let candidate_rows = end - start + 1;
            if end > start && chunk_would_exceed(candidate_rows, candidate_maxlen, token_budget) {
                break;
            }
            maxlen = candidate_maxlen;
            end += 1;
        }
        chunks.push((start, end));
        start = end;
    }
    chunks
}

impl LocalEmbedder {
    /// Streaming batched inference: rows are encoded lazily one at a time
    /// (prefix prepended AFTER max_words clips the raw content) into a small
    /// working buffer, flushing a chunk as soon as the next row would exceed
    /// either bound — never materializing every encoding for a corpus-scale
    /// batch nor a full-slice prefixed Vec<String>. Peak memory is one
    /// chunk's worth of token ids plus the output vectors. The flush policy
    /// is exactly `plan_chunks`' greedy logic over the same shared predicate,
    /// so chunk boundaries are bit-identical to the precomputed planner
    /// (pinned by a parity test).
    fn run_batch_prefixed(&self, texts: &[String], prefix: &str) -> Option<Vec<Vec<f32>>> {
    if texts.is_empty() {
        return Some(vec![]);
    }
    let mut out = Vec::with_capacity(texts.len());
    let mut buf: Vec<(Vec<i64>, Vec<i64>, Vec<i64>)> = Vec::new();
    let mut chunker = Chunker::new();
    for text in texts {
        let row = encode_text(&self.tokenizer, prefix, text, self.manifest.max_words, self.manifest.max_seq_len);
        if chunker.push(row.0.len()).is_some() {
            out.extend(self.run_encoded_chunk(&buf)?);
            buf.clear();
        }
        buf.push(row);
    }
    if !buf.is_empty() {
        out.extend(self.run_encoded_chunk(&buf)?);
    }
    Some(out)
    }

    /// One padded forward pass over pre-encoded rows. Inputs bind BY NAME —
    /// positional binding silently scrambles graphs whose input order differs
    /// from the bge/ms-marco convention (input_ids, attention_mask,
    /// token_type_ids), while named binding is order-invariant by
    /// construction.
    fn run_encoded_chunk(&self, encoded: &[(Vec<i64>, Vec<i64>, Vec<i64>)]) -> Option<Vec<Vec<f32>>> {
    let enc = self;
    let maxlen = encoded.iter().map(|(i, _, _)| i.len()).max().unwrap_or(0);
    if maxlen == 0 || encoded.is_empty() {
        return None;
    }
    let n = encoded.len();
    let mut ids: Vec<i64> = vec![0; n * maxlen];
    let mut types: Vec<i64> = vec![0; n * maxlen];
    let mut mask: Vec<i64> = vec![0; n * maxlen];
    for (row, (i, t, m)) in encoded.iter().enumerate() {
        for (col, v) in i.iter().enumerate() {
            ids[row * maxlen + col] = *v;
        }
        for (col, v) in t.iter().enumerate() {
            types[row * maxlen + col] = *v;
        }
        for (col, v) in m.iter().enumerate() {
            mask[row * maxlen + col] = *v;
        }
    }
    let ids_t = Tensor::from_array(([n, maxlen], ids)).ok()?;
    let mask_t = Tensor::from_array(([n, maxlen], mask.clone())).ok()?;
    let types_t = Tensor::from_array(([n, maxlen], types)).ok()?;
    let mut session = enc.session.lock().ok()?;
    let outputs = if enc.has_types {
        session.run(ort::inputs!["input_ids" => ids_t, "attention_mask" => mask_t, "token_type_ids" => types_t]).ok()?
    } else {
        session.run(ort::inputs!["input_ids" => ids_t, "attention_mask" => mask_t]).ok()?
    };
    // The output tensor shape is read per-batch so 384-dim and 768-dim
    // bi-encoders both work without recompilation; pooling/truncation/
    // normalization follow the resolved manifest (legacy CLS+L2 when no
    // mem_model.json exists — bit-identical to the frozen baseline).
    let output = outputs.get(enc.output_tensor.as_str())?;
    let (shape, data) = output.try_extract_tensor::<f32>().ok()?;
    let shape_usize: Vec<usize> = shape.iter().map(|d| *d as usize).collect();
    pool_embeddings(&shape_usize, data, &mask, n, maxlen, enc.manifest.pooling, enc.manifest.truncate_dim, enc.manifest.normalize)
    }

    /// Query-side batch under the asymmetric-retrieval convention: the env
    /// override wins when explicitly set, otherwise the manifest prefix.
    fn embed_queries(&self, queries: &[String]) -> Option<Vec<Vec<f32>>> {
        // A/B verdict (v4 + 2-conv LoCoMo dev, commit-line 2e76b55): the BGE
        // asymmetric prefix REGRESSED v4 24/24 -> 23/24 (w12 miss) against this
        // engine's heavily formatted conversational passages, so it is OFF by
        // default for bge-small; set MEM_EMBED_QUERY_PREFIX to force a value
        // (including empty) or declare query_prefix in mem_model.json.
        // Streaming encode: the prefix is applied INSIDE the encoder after
        // max_words clips raw content, never consuming the content budget.
        let prefix = self.effective_query_prefix.clone();
        self.run_batch_prefixed(queries, &prefix)
    }
}

impl crate::models::Embedder for LocalEmbedder {
    fn dim(&self) -> usize {
        self.dim
    }

    fn calibration(&self) -> crate::model_manifest::EmbedderCalibration {
        self.manifest.calibration
    }

    fn identity(&self) -> String {
        self.bundle_hash.clone()
    }

    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
        // Document/passage/fact embedding under the manifest's doc_prefix
        // (empty for the legacy bge-small configuration — bit-identical).
        // Streaming encode with the zero-alloc empty-prefix fast path inside
        // the encoder: no full-slice Vec<String> copy in any configuration.
        let prefix = self.manifest.doc_prefix.clone();
        self.run_batch_prefixed(texts, &prefix)
    }

    fn embed_query(&self, query: &str) -> Option<Vec<f32>> {
        self.embed_queries(&[query.to_string()]).and_then(|v| v.into_iter().next())
    }
}

/// Embed a raw query for asymmetric retrieval: BGE-v1.5 expects the query
/// prefixed while passages stay unprefixed. The prefix is env-configurable so
/// model swaps stay clean (set MEM_EMBED_QUERY_PREFIX="" to disable).
pub fn embed_query(query: &str) -> Option<Vec<f32>> {
    // Backend resolution happens exactly once per call (see embed_batch).
    // Timing/counting starts only once a real backend is confirmed: an
    // unavailable embedder performs zero inference work, so it must report
    // zero calls rather than fabricate cost.
    if let Some(backend) = crate::models::embedder_override() {
        let _embed_query_timer = crate::profiling::timer(crate::profiling::Stage::EmbedQuery);
        crate::profiling::record_embed_query_call();
        let vector = backend.embed_query(query)?;
        let dim = backend.dim();
        if dim > 0 && vector.len() != dim {
            eprintln!("embedder override query vector width != dim {dim} — treating as unavailable");
            return None;
        }
        if !is_valid_unit_vector(&vector) {
            eprintln!("embedder override query vector is not unit-length — treating as unavailable");
            return None;
        }
        return Some(vector);
    }
    let model = MODEL.get_or_init(load).as_ref()?;
    let _embed_query_timer = crate::profiling::timer(crate::profiling::Stage::EmbedQuery);
    crate::profiling::record_embed_query_call();
    crate::models::Embedder::embed_query(model, query)
}

/// Batched query embedding under the asymmetric-retrieval convention — one
/// padded forward pass per sub-batch instead of one pass each. Used by
/// intent-centroid construction, where the exemplars are QUERIES and must
/// embed in query space for asymmetric models. Padding is mathematically
/// masked out, but dynamic-INT8 quantization scales activations per-batch,
/// so batched inference can differ slightly (~0.003 cosine) from single-query
/// inference — close enough for centroid routing, never claimed bit-identical.
pub fn embed_query_batch(queries: &[String]) -> Option<Vec<Vec<f32>>> {
    if let Some(backend) = crate::models::embedder_override() {
        let timed = !queries.is_empty();
        let _embed_query_timer = if timed { crate::profiling::timer(crate::profiling::Stage::EmbedQuery) } else { None };
        if timed {
            crate::profiling::record_embed_query_call();
        }
        let dim = backend.dim();
        let mut out = Vec::with_capacity(queries.len());
        for q in queries {
            let vector = backend.embed_query(q)?;
            if dim > 0 && vector.len() != dim {
                eprintln!("embedder override query vector width != dim {dim} — treating as unavailable");
                return None;
            }
            if !is_valid_unit_vector(&vector) {
                eprintln!("embedder override query vector is not unit-length — treating as unavailable");
                return None;
            }
            out.push(vector);
        }
        return Some(out);
    }
    let model = MODEL.get_or_init(load).as_ref()?;
    let timed = !queries.is_empty();
    let _embed_query_timer = if timed { crate::profiling::timer(crate::profiling::Stage::EmbedQuery) } else { None };
    if timed {
        crate::profiling::record_embed_query_call();
    }
    model.embed_queries(queries)
}

/// Write-side truncation-erasure guard: would encoding `a` and `b` through
/// the active document preprocessor produce identical token ID sequences?
/// Returns `false` (NOT distinct) only when a local embedder is active and
/// the two encodings collide exactly — the signature durable-merge hazard of
/// long objects that differ only beyond the truncation horizon. Override
/// backends (opaque preprocessing) and absent models conservatively report
/// distinct — they never exhibit THIS failure mode in a way we can inspect.
pub fn doc_inputs_distinct_after_encoding(a: &str, b: &str) -> bool {
    if crate::models::embedder_override().is_some() {
        return true;
    }
    let Some(e) = MODEL.get_or_init(load).as_ref() else {
        return true;
    };
    let prefix = e.manifest.doc_prefix.clone();
    let ea = encode_text(&e.tokenizer, &prefix, a, e.manifest.max_words, e.manifest.max_seq_len);
    let eb = encode_text(&e.tokenizer, &prefix, b, e.manifest.max_words, e.manifest.max_seq_len);
    ea.0 != eb.0
}

/// Cosine similarity of L2-normalized vectors = dot product.
/// Mismatched lengths return 0.0 rather than silently computing a truncated
/// dot: a truncated comparison of different-width vectors is not a cosine
/// similarity of anything and must never rank as one.
pub fn dot(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() {
        return 0.0;
    }
    a.iter().zip(b.iter()).map(|(x, y)| x * y).sum()
}

pub fn dot_le_bytes(a: &[f32], blob: &[u8]) -> f32 {
    if !blob.len().is_multiple_of(4) || a.len() != blob.len() / 4 {
        return 0.0;
    }
    a.iter()
        .zip(blob.as_chunks::<4>().0.iter())
        .map(|(x, c)| *x * f32::from_le_bytes(*c))
        .sum()
}

/// Hidden width of the active embedder (0 when unavailable) — the store
/// keys its embedding table validity on this.
pub fn model_dim() -> usize {
    if let Some(backend) = crate::models::embedder_override() {
        return backend.dim();
    }
    MODEL.get_or_init(load).as_ref().map(|e| e.dim).unwrap_or(0)
}

/// Detect whether a `tokenizer.json` carries baked-in preprocessing defaults
/// (`padding` or `truncation` non-null) that the loader strips. Deserializes
/// only the two fields of interest; unreadable or malformed JSON is an error
/// so callers fail closed rather than silently mis-certifying identity.
pub(crate) fn tokenizer_has_baked_in_defaults(path: &std::path::Path) -> std::io::Result<bool> {
    let raw = std::fs::read_to_string(path)?;
    let spec: serde_json::Value = serde_json::from_str(&raw)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    let baked = |key: &str| spec.get(key).map(|v| !v.is_null()).unwrap_or(false);
    Ok(baked("padding") || baked("truncation"))
}

/// sha256 prefix of the active embedder weights — the model-identity half of
/// embedding validity. Dimension alone cannot detect a same-dimension model
/// swap; the hash can. "missing"/empty when unavailable.
/// sha256 bundle identity of the LOCAL model — the fallback when no override
/// is installed, and the identity implementation of LocalEmbedder itself.
/// Bundle identity for one model directory. Model identity is the
/// input-affecting BUNDLE, not the weights alone: a tokenizer or config
/// change alters embedding inputs just as surely as a weights swap, so the
/// inputs feed the hash in fixed order, each framed by its file name so
/// ordering is unambiguous.
///
/// - mem_model.json ABSENT: exactly the legacy triple
///   [config.json, model-int8.onnx, tokenizer.json] — bit-identical to the
///   frozen baseline, so existing stores keep their watermarks.
/// - mem_model.json PRESENT: [config.json, <manifest weights_file>,
///   tokenizer.json, mem_model.json] — pooling, prefixes, truncation or
///   calibration edits all change embedding inputs or the vector space, so
///   they must invalidate stored embeddings, dense matrices, intent
///   centroids and query caches rather than silently compare across vector
///   spaces.
/// - MEM_EMBED_QUERY_PREFIX, when explicitly set non-empty, joins the hash
///   in EITHER configuration because it overrides the active query prefix
///   input; unset or empty leaves both hashes bit-identical to the file-only
///   computation.
pub fn local_model_hash_for_dir(dir: &str) -> String {
    let manifest_present = std::path::Path::new(&format!("{dir}/mem_model.json")).exists();
    let weights = if manifest_present {
        crate::model_manifest::load_embedder_manifest(dir)
            .ok()
            .flatten()
            .map(|m| m.weights_file)
            .unwrap_or_else(|| "model-int8.onnx".to_string())
    } else {
        "model-int8.onnx".to_string()
    };
    let weights_path = std::path::Path::new(dir).join(&weights);
    let external_files = if weights_path.is_file() {
        match crate::model_manifest::onnx_external_data_files(&weights_path) {
            Ok(ext) => ext,
            Err(_) => return "error".to_string(),
        }
    } else {
        Vec::new()
    };
    local_model_hash_and_weights_digest_with_external(dir, &external_files).0
}

fn stream_sha256_update_pair(
    bundle: &mut sha2::Sha256,
    weights: &mut sha2::Sha256,
    path: &std::path::Path,
) -> std::io::Result<()> {
    use sha2::Digest;
    use std::io::Read;
    let mut file = std::fs::File::open(path)?;
    let mut buf = [0u8; 65536];
    loop {
        match file.read(&mut buf) {
            Ok(0) => return Ok(()),
            Ok(n) => {
                bundle.update(&buf[..n]);
                weights.update(&buf[..n]);
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
}

fn local_model_hash_and_weights_digest_with_external(dir: &str, external_files: &[String]) -> (String, String) {
    use sha2::Digest;
    let manifest_path = format!("{dir}/mem_model.json");
    let manifest_present = std::path::Path::new(&manifest_path).exists();
    let weights = if manifest_present {
        crate::model_manifest::load_embedder_manifest(dir)
            .ok()
            .flatten()
            .map(|m| m.weights_file)
            .unwrap_or_else(|| "model-int8.onnx".to_string())
    } else {
        "model-int8.onnx".to_string()
    };
    let mut files = vec!["config.json".to_string(), weights.clone(), "tokenizer.json".to_string()];
    if manifest_present {
        files.push("mem_model.json".to_string());
    }
    // External tensor data files (modern HF ONNX exports) change model
    // weights even when the wrapper .onnx graph is unchanged. Append them
    // sorted only when non-empty so frozen single-file directories keep
    // their exact legacy hash bit-for-bit.
    files.extend(external_files.iter().cloned());
    let external_set: std::collections::HashSet<String> = external_files.iter().cloned().collect();
    let mut h = sha2::Sha256::new();
    let mut weights_digest = "missing".to_string();
    let mut any = false;
    for name in &files {
        let path = std::path::Path::new(dir).join(name);
        if !path.is_file() {
            if external_set.contains(name) {
                return ("error".to_string(), "error".to_string());
            }
            continue;
        }
        any = true;
        h.update(name.as_bytes());
        if name == &weights {
            let mut wh = sha2::Sha256::new();
            if stream_sha256_update_pair(&mut h, &mut wh, &path).is_err() {
                return ("error".to_string(), "error".to_string());
            }
            weights_digest = format!("{:x}", wh.finalize())[..12].to_string();
        } else if crate::model_manifest::stream_sha256_update(&mut h, &path).is_err() {
            return ("error".to_string(), "error".to_string());
        }
    }
    // Preprocessing is part of the behavioral contract: the loader strips
    // baked-in tokenizer padding/truncation, so a directory whose
    // tokenizer.json DECLARES such defaults encodes differently than the
    // artifact claims — and differently than the pre-strip implementation
    // did. Version that stripping into the identity ONLY when the artifact
    // carries baked-in defaults; frozen null/null tokenizers add nothing,
    // keeping the certified baseline hash bit-identical.
    let tok_path = std::path::Path::new(dir).join("tokenizer.json");
    if tok_path.is_file() {
        match tokenizer_has_baked_in_defaults(&tok_path) {
            Ok(true) => {
                h.update(b"tokenizer_stripped_v1\0".as_slice());
            }
            Ok(false) => {}
            Err(_) => return ("error".to_string(), "error".to_string()),
        }
    }
    // The effective query prefix is an input-affecting bundle component.
    // Resolution matches the loader: an explicitly SET env var (even empty)
    // wins over the manifest value, so MEM_EMBED_QUERY_PREFIX="" overriding
    // a non-empty manifest query_prefix certifies a different vector-space
    // usage than leaving the env unset. Absent-manifest + empty effective
    // prefix adds nothing — the exact legacy hash, bit-for-bit.
    let manifest_prefix = if manifest_present {
        crate::model_manifest::load_embedder_manifest(dir)
            .ok()
            .flatten()
            .map(|m| m.query_prefix)
            .unwrap_or_default()
    } else {
        String::new()
    };
    let effective_prefix = mem_brand::env_var("EMBED_QUERY_PREFIX").unwrap_or(manifest_prefix);
    if manifest_present || !effective_prefix.is_empty() {
        h.update(b"effective_query_prefix\0".as_slice());
        h.update(effective_prefix.as_bytes());
    }
    if !any {
        return ("missing".to_string(), weights_digest);
    }
    (format!("{:x}", h.finalize())[..12].to_string(), weights_digest)
}

/// Retrieval calibration constants of the ACTIVE local embedder manifest —
/// the exact frozen defaults when the directory carries no mem_model.json,
/// when the model is unavailable, or when an override backend drives
/// embedding (an override carries no manifest contract).
pub fn active_calibration() -> crate::model_manifest::EmbedderCalibration {
    // The active backend IS the calibration authority: a LocalEmbedder
    // override carries its own directory's manifest, a foreign backend
    // falls back to the frozen defaults through the trait method.
    if let Some(backend) = crate::models::embedder_override() {
        return backend.calibration();
    }
    MODEL
        .get_or_init(load)
        .as_ref()
        .map(|e| e.manifest.calibration)
        .unwrap_or_default()
}

/// Identity of the ACTIVE embedder — the override backend when one is
/// installed, otherwise the local model bundle hash. Watermarking, startup
/// validation and rebuild bookkeeping all key on the active backend so rows
/// written by a remote backend are validated against that backend's width and
/// identity, never the local model's.
pub fn model_hash() -> String {
    if let Some(backend) = crate::models::embedder_override() {
        return backend.identity();
    }
    // Single source of truth: the loaded instance carries the bundle hash
    // computed once at load time — no repeated disk hashing per query (the
    // dense matrix cache's validity token reads this on the hot path), and
    // no drift if the manifest is edited on disk after startup. The local
    // model itself is a OnceLock, so the identity cannot go stale. Only an
    // unavailable model falls back to a disk computation.
    if let Some(e) = MODEL.get_or_init(load).as_ref() {
        return e.bundle_hash.clone();
    }
    // The local model is a OnceLock — a rejected/missing model stays rejected
    // for the process lifetime, so re-hashing 34 MB of weights from disk on
    // every call (the dense matrix cache reads this per query!) is pure
    // waste. Memoize the unavailable token once.
    static UNAVAILABLE_HASH: OnceLock<String> = OnceLock::new();
    UNAVAILABLE_HASH.get_or_init(|| "unavailable".to_string()).clone()
}

pub fn available() -> bool {
    // Availability describes the ACTIVE production path: an installed override
    // backend means embedding can happen even with no local weights — exactly
    // the remote-only deployment shape. Per-call failure still degrades
    // gracefully through the Option contract.
    if crate::models::embedder_override().is_some() {
        return true;
    }
    MODEL.get_or_init(load).is_some()
}

pub fn status_summary() -> String {
    if let Some(backend) = crate::models::embedder_override() {
        return format!("embedder: active (override backend, identity {}, dim {})", backend.identity(), backend.dim());
    }
    let dir = model_dir();
    // Read certification material from the LOADED instance — the status line
    // must describe the model actually driving retrieval. Everything is
    // captured immutably at load time: ZERO disk reads happen here, so
    // moving or editing model files after startup can never drift the
    // certified status away from the model actually in memory.
    if let Some(e) = MODEL.get_or_init(load).as_ref() {
        let weights = &e.weights_path;
        let digest = &e.weights_digest;
        // The legacy status line is byte-preserved when no mem_model.json
        // exists — frozen reports embed it verbatim. Manifest details append
        // only in the manifest-present configuration they describe.
        let suffix = if e.manifest_present {
            let m = &e.manifest;
            format!(
                ", mem_model.json(pooling={}, dim={}, max_seq_len={}, query_prefix={:?}, doc_prefix={:?})",
                m.pooling.as_str(),
                m.truncate_dim.map(|t| t.to_string()).unwrap_or_else(|| "full".to_string()),
                m.max_seq_len,
                m.query_prefix,
                m.doc_prefix
            )
        } else {
            String::new()
        };
        let bundle_suffix = if e.has_external_data {
            format!(", bundle {}", e.bundle_hash)
        } else {
            String::new()
        };
        return format!("embedder: active (model {weights} int8-onnx, sha256 {digest}{bundle_suffix}{suffix})");
    }
    let weights_file = crate::model_manifest::load_embedder_manifest(&dir)
        .ok()
        .flatten()
        .map(|m| m.weights_file)
        .unwrap_or_else(|| "model-int8.onnx".to_string());
    format!("embedder: unavailable (model {dir}/{weights_file})")
}

/// Manifest parameters of the active local embedder as a JSON summary —
/// `{"present": false}` when the directory carries no mem_model.json (or the
/// model is unavailable), the resolved effective parameters otherwise.
/// Report/certification tooling reads this rather than re-parsing the file
/// because the EFFECTIVE values include config.json caps and defaults.
pub fn active_manifest_params() -> serde_json::Value {
    if crate::models::embedder_override().is_some() {
        return serde_json::json!({"present": false, "backend": "override"});
    }
    let Some(e) = MODEL.get_or_init(load).as_ref() else {
        return serde_json::json!({"present": false, "backend": "unavailable"});
    };
    let m = &e.manifest;
    let present = e.manifest_present;
    serde_json::json!({
        "present": present,
        "pooling": m.pooling.as_str(),
        "effective_query_prefix": e.effective_query_prefix,
        "normalize": m.normalize,
        "query_prefix": m.query_prefix,
        "doc_prefix": m.doc_prefix,
        "max_seq_len": m.max_seq_len,
        "max_words": m.max_words,
        "truncate_dim": m.truncate_dim,
        "weights_file": m.weights_file,
        "effective_dim": e.dim,
        "calibration": {
            "profile_dense_floor_strict": m.calibration.profile_dense_floor_strict,
            "profile_dense_floor_broad": m.calibration.profile_dense_floor_broad,
            "intent_margin_scale": m.calibration.intent_margin_scale,
            "intent_min_separation": m.calibration.intent_min_separation,
        }
    })
}

pub fn enforce_requirement(caller: &str) {
    if mem_brand::env_var("REQUIRE_EMBEDDER").ok().as_deref() == Some("1") && !available() {
        eprintln!("{caller}: MEM_REQUIRE_EMBEDDER=1 but embedder model unavailable");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    /// E1 regression: candidate tokenizer.json files ship inference-time
    /// padding/truncation (LEAF-IR: Fixed(128) padding + max_length 128
    /// truncation). load_tokenizer_stripped must strip both so sequence
    /// control lives in encode_text and the manifest caps.
    #[test]
    fn stripped_tokenizer_defeats_baked_in_padding_and_truncation() {
        let fixture = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/embedder-model/tokenizer.json");
        let raw = std::fs::read_to_string(fixture).expect("fixture tokenizer");
        let mut spec: serde_json::Value = serde_json::from_str(&raw).expect("parse");
        spec["truncation"] = serde_json::json!({
            "direction": "Right",
            "max_length": 128,
            "strategy": "LongestFirst",
            "stride": 0
        });
        spec["padding"] = serde_json::json!({
            "strategy": {"Fixed": 128},
            "direction": "Right",
            "pad_to_multiple_of": null,
            "pad_id": 0,
            "pad_type_id": 0,
            "pad_token": "[PAD]"
        });
        let dir = std::env::temp_dir().join(format!("mem-e1-tok-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tempdir");
        let path = dir.join("tokenizer.json");
        std::fs::write(&path, serde_json::to_string(&spec).expect("serialize")).expect("write");

        // Control: the artifact as-shipped really is padded+truncated —
        // without stripping, a 10-word text pads out to exactly 128 tokens
        // and a 300-word text truncates down to exactly 128 tokens.
        let baked = super::Tokenizer::from_file(&path).expect("baked tokenizer");
        let short = "alpha beta gamma delta epsilon zeta eta theta iota kappa";
        let long: String = (0..300).map(|i| format!("w{i}")).collect::<Vec<_>>().join(" ");
        assert_eq!(baked.encode(short, true).expect("enc").get_ids().len(), 128, "control: baked artifact pads short input to 128");
        assert_eq!(baked.encode(long.as_str(), true).expect("enc").get_ids().len(), 128, "control: baked artifact truncates long input to 128");

        // Stripped load: short input stays short, long input survives up to
        // the encode-path cap rather than the artifact cap.
        let stripped = super::load_tokenizer_stripped(path.to_str().expect("utf8")).expect("stripped tokenizer");
        let short_len = stripped.encode(short, true).expect("enc").get_ids().len();
        assert!(short_len < 30, "short text must not be padded to 128, got {short_len}");
        let long_len = stripped.encode(long.as_str(), true).expect("enc").get_ids().len();
        assert!(long_len > 250, "300-word text must not be truncated to 128, got {long_len}");

        // Integration: encode_text over the stripped tokenizer honors the
        // manifest max_seq_len cap (512 default) rather than the artifact's
        // baked-in 128.
        let (ids, types, mask) = super::encode_text(&stripped, "", long.as_str(), None, 512);
        assert!(ids.len() > 250, "encode_text must retain long input up to max_seq_len, got {}", ids.len());
        assert_eq!(ids.len(), types.len());
        assert_eq!(ids.len(), mask.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// F1: a directory whose tokenizer.json carries baked-in padding or
    /// truncation MUST hash differently from the identical byte content
    /// without those defaults — the loader strips them, so the effective
    /// preprocessing (and thus the vector space) differs from what the
    /// artifact declares and from what pre-strip code produced. A null/null
    /// tokenizer adds nothing, preserving frozen baseline identity.
    fn write_synthetic_model_dir(dir: &std::path::Path, tokenizer_json: &str) {
        std::fs::create_dir_all(dir).expect("mkdir");
        std::fs::write(dir.join("config.json"), br#"{"architectures":["BertModel"]}"#).expect("config");
        // Minimal valid ONNX ModelProto (empty GraphProto) so the external-data
        // scanner validates cleanly.
        std::fs::write(dir.join("model-int8.onnx"), b"\x3a\x00").expect("weights");
        assert!(dir.join("model-int8.onnx").is_file(), "synthetic weights must actually be written");
        std::fs::write(dir.join("tokenizer.json"), tokenizer_json).expect("tokenizer");
    }

    const TOK_NULL: &str = r#"{"padding":null,"truncation":null,"version":"1.0"}"#;
    const TOK_BAKED: &str = r#"{"padding":{"strategy":{"Fixed":128},"direction":"Right","pad_to_multiple_of":null,"pad_id":0,"pad_type_id":0,"pad_token":"[PAD]"},"truncation":{"direction":"Right","max_length":128,"strategy":"LongestFirst","stride":0},"version":"1.0"}"#;

    #[test]
    fn tokenizer_has_baked_in_defaults_detection() {
        let dir = std::env::temp_dir().join(format!("mem-f1-detect-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("mkdir");
        let tok = dir.join("tokenizer.json");
        std::fs::write(&tok, TOK_NULL).expect("write");
        assert!(!super::tokenizer_has_baked_in_defaults(&tok).expect("ok"));
        std::fs::write(&tok, TOK_BAKED).expect("write");
        assert!(super::tokenizer_has_baked_in_defaults(&tok).expect("ok"));
        // Only padding baked in still counts.
        std::fs::write(&tok, r#"{"padding":{"strategy":{"Fixed":128}},"truncation":null}"#).expect("write");
        assert!(super::tokenizer_has_baked_in_defaults(&tok).expect("ok"));
        // Only truncation baked in still counts.
        std::fs::write(&tok, r#"{"padding":null,"truncation":{"max_length":128}}"#).expect("write");
        assert!(super::tokenizer_has_baked_in_defaults(&tok).expect("ok"));
        // Malformed JSON fails closed with Err, never a silent false.
        std::fs::write(&tok, b"not json").expect("write");
        assert!(super::tokenizer_has_baked_in_defaults(&tok).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn baked_in_tokenizer_defaults_change_bundle_hash() {
        let base = std::env::temp_dir().join(format!("mem-f1-hash-{}", std::process::id()));
        let dir_null = base.join("null");
        let dir_baked = base.join("baked");
        write_synthetic_model_dir(&dir_null, TOK_NULL);
        write_synthetic_model_dir(&dir_baked, TOK_BAKED);
        let h_null = super::local_model_hash_for_dir(dir_null.to_str().expect("utf8"));
        let h_baked = super::local_model_hash_for_dir(dir_baked.to_str().expect("utf8"));
        assert_ne!(h_null, h_baked, "baked-in preprocessing defaults must change the certified identity");
        assert_ne!(h_null, "error");
        assert_ne!(h_baked, "error");
        // The same baked-in content re-hashed is stable (deterministic).
        let h_baked2 = super::local_model_hash_for_dir(dir_baked.to_str().expect("utf8"));
        assert_eq!(h_baked, h_baked2);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn malformed_tokenizer_json_fails_hash_closed() {
        let base = std::env::temp_dir().join(format!("mem-f1-badjson-{}", std::process::id()));
        write_synthetic_model_dir(&base, "not json");
        let h = super::local_model_hash_for_dir(base.to_str().expect("utf8"));
        assert_eq!(h, "error", "unparseable tokenizer.json must fail closed to error identity");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// F1: the frozen certified baseline embedder directory carries a
    /// null/null tokenizer, so stripping versions nothing into its identity —
    /// the exact legacy hash survives. Requires the gitignored weights; skips
    /// in environments (CI checkouts) where they are absent.
    #[test]
    fn frozen_baseline_embedder_hash_unchanged() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/embedder-model");
        if !std::path::Path::new(&format!("{dir}/model-int8.onnx")).is_file() {
            eprintln!("embedder weights absent in this checkout — skipping exact-hash assertion");
            return;
        }
        assert_eq!(super::local_model_hash_for_dir(dir), "a32df1e962aa", "frozen baseline embedder identity must stay bit-identical");
    }

    use super::truncate_keep_terminator;
    use crate::model_manifest::PoolingMode;

    /// Build a 3D token-level fixture: n rows, maxlen tokens, dim width —
    /// row r token t cell d = (r*100 + t*10 + d) as f32.
    fn token_fixture(n: usize, maxlen: usize, dim: usize) -> (Vec<usize>, Vec<f32>) {
        let mut data = Vec::with_capacity(n * maxlen * dim);
        for r in 0..n {
            for t in 0..maxlen {
                for d in 0..dim {
                    data.push((r * 100 + t * 10 + d) as f32);
                }
            }
        }
        (vec![n, maxlen, dim], data)
    }

    #[test]
    fn pool_cls_takes_first_token_and_normalizes() {
        let (shape, data) = token_fixture(1, 3, 2);
        let mask = vec![1i64; 3];
        let out = super::pool_embeddings(&shape, &data, &mask, 1, 3, PoolingMode::Cls, None, true).expect("cls pools");
        assert_eq!(out.len(), 1);
        // token 0 cells: 0.0, 1.0 — L2 normalized: (0, 1)
        assert!((out[0][0] - 0.0).abs() < 1e-6);
        assert!((out[0][1] - 1.0).abs() < 1e-6);
        let norm: f32 = out[0].iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-5, "cls output is L2-normalized");
    }

    #[test]
    fn pool_mean_ignores_padded_positions() {
        // token0 = (sqrt2, 0), token1 = (0, sqrt2): the active-only mean is
        // (sqrt2/2, sqrt2/2), exactly unit length — so the normalize:false
        // contract passes IFF padding is excluded. A padding-diluted mean
        // (sqrt2/4, sqrt2/4) has norm 0.5 and would be rejected outright,
        // making this a non-vacuous dilution proof under the unit invariant.
        let sqrt2 = std::f32::consts::SQRT_2;
        let data = vec![sqrt2, 0.0, 0.0, sqrt2, 99.0, 99.0, 88.0, 88.0];
        let shape = vec![1usize, 4, 2];
        let mask = vec![1i64, 1, 0, 0];
        let out = super::pool_embeddings(&shape, &data, &mask, 1, 4, PoolingMode::Mean, None, false).expect("mean pools");
        let expect = std::f32::consts::FRAC_1_SQRT_2;
        assert!((out[0][0] - expect).abs() < 1e-5, "mean over ACTIVE tokens only, x: {}", out[0][0]);
        assert!((out[0][1] - expect).abs() < 1e-5, "mean over ACTIVE tokens only, y: {}", out[0][1]);
    }

    #[test]
    fn pool_last_token_right_and_left_padded() {
        // 2 rows x 4 positions x 2 dims. Unit vectors sit at the correct
        // last-active positions; clearly distinct non-unit sentinels fill
        // the positions a wrong implementation would pick.
        // row 0 right-padded: active 0,1 — last active token 1 = (0.6, 0.8).
        // row 1 left-padded: active 2,3 — last active token 3 = (0.8, 0.6).
        let data = vec![
            5.0, 5.0, 0.6, 0.8, 7.0, 7.0, 7.0, 7.0, // row 0
            9.0, 9.0, 9.0, 9.0, 4.0, 4.0, 0.8, 0.6, // row 1
        ];
        let shape = vec![2usize, 4, 2];
        let mask = vec![1i64, 1, 0, 0, /**/ 0, 0, 1, 1];
        let out = super::pool_embeddings(&shape, &data, &mask, 2, 4, PoolingMode::LastToken, None, false).expect("last-token pools");
        assert_eq!(out[0], vec![0.6, 0.8], "right-padded: last ACTIVE token, not the padded tail");
        assert_eq!(out[1], vec![0.8, 0.6], "left-padded: final position is the last active token");
    }

    #[test]
    fn pool_pooled_2d_rows_passthrough() {
        let data = vec![3.0f32, 4.0, 0.0, 2.0];
        let shape = vec![2usize, 2];
        let mask = vec![];
        let out = super::pool_embeddings(&shape, &data, &mask, 2, 0, PoolingMode::Pooled, None, true).expect("2d passthrough");
        assert!((out[0][0] - 0.6).abs() < 1e-6 && (out[0][1] - 0.8).abs() < 1e-6, "normalized row");
        assert!((out[1][0] - 0.0).abs() < 1e-6 && (out[1][1] - 1.0).abs() < 1e-6);
        // A 3D tensor contradicts the Pooled contract — clean None.
        let (shape3, data3) = token_fixture(1, 2, 2);
        assert!(super::pool_embeddings(&shape3, &data3, &[1, 1], 1, 2, PoolingMode::Pooled, None, false).is_none());
    }

    #[test]
    fn truncate_dim_applies_before_l2_normalization() {
        // MRL spec: truncate the RAW vector, then normalize the truncated
        // vector — never normalize-then-truncate. Vector (3, 4, 0, 0):
        // truncating to width 2 then normalizing yields (0.6, 0.8); the
        // wrong order would yield (0.6, 0.8) scaled by the full-width norm
        // first — identical here, so use (3, 4, 12, 0): wrong order gives
        // (0.6,0.8)*truncated-norm-after — distinguishable.
        let data = vec![3.0f32, 4.0, 12.0, 0.0];
        let shape = vec![1usize, 4];
        let out = super::pool_embeddings(&shape, &data, &[], 1, 0, PoolingMode::Pooled, Some(2), true).expect("mrl truncate");
        // correct order: truncate to (3,4), norm 5 → (0.6, 0.8)
        assert!((out[0][0] - 0.6).abs() < 1e-6, "truncate-before-normalize: x");
        assert!((out[0][1] - 0.8).abs() < 1e-6, "truncate-before-normalize: y");
        assert_eq!(out[0].len(), 2, "output width IS the truncation width");
        // normalize-first would have divided by 13 before truncating:
        // (0.2307, 0.3077) — assert we are NOT there.
        assert!((out[0][0] - 3.0 / 13.0).abs() > 1e-3, "not normalize-then-truncate");
    }

    #[test]
    fn normalize_false_preserves_raw_magnitudes() {
        let data = vec![3.0f32, 4.0];
        let shape = vec![1usize, 2];
        // normalize:false asserts the GRAPH emits unit vectors: already-unit
        // rows pass through byte-identical, non-unit rows are rejected.
        let unit = vec![0.6f32, 0.8];
        let out = super::pool_embeddings(&shape, &unit, &[], 1, 0, PoolingMode::Pooled, None, false).expect("already-unit passes");
        assert_eq!(out[0], vec![0.6, 0.8], "normalize:false emits the graph's own unit vector");
        assert!(
            super::pool_embeddings(&shape, &data, &[], 1, 0, PoolingMode::Pooled, None, false).is_none(),
            "raw unnormalized states (norm 5) are rejected under normalize:false"
        );
    }

    #[test]
    fn pool_fail_clean_zero_mask_short_data_and_bad_truncate() {
        let (shape, data) = token_fixture(1, 3, 2);
        // zero active tokens under Mean — clean None, no panic
        assert!(super::pool_embeddings(&shape, &data, &[0, 0, 0], 1, 3, PoolingMode::Mean, None, false).is_none());
        // zero active tokens under LastToken — clean None
        assert!(super::pool_embeddings(&shape, &data, &[0, 0, 0], 1, 3, PoolingMode::LastToken, None, false).is_none());
        // truncated tensor data — clean None
        assert!(super::pool_embeddings(&shape, &data[..data.len() - 1], &[1, 1, 1], 1, 3, PoolingMode::Cls, None, false).is_none());
        // truncate_dim beyond the raw width — clean None
        assert!(super::pool_embeddings(&shape, &data, &[1, 1, 1], 1, 3, PoolingMode::Cls, Some(99), false).is_none());
        // empty batch is a clean empty result, not an error
        assert_eq!(super::pool_embeddings(&shape, &data, &[], 0, 3, PoolingMode::Cls, None, true), Some(Vec::new()));
    }

    #[test]
    fn streaming_chunker_matches_precomputed_planner_exactly() {
        // Drive both boundary algorithms over adversarial length sequences —
        // mixed short/long rows, budget-breaking singletons, exact-boundary
        // rows — and assert the streaming Chunker produces byte-identical
        // chunk boundaries to the precomputed plan_chunks planner.
        let cases: Vec<Vec<usize>> = vec![
            vec![512; 100],
            vec![2048; 20],
            vec![8192; 5],
            vec![20_000, 10, 10],
            vec![100, 500, 100, 100],
            vec![1, 8192, 1, 1, 8192, 512, 512, 1],
            vec![16_384, 1, 1],
            vec![600, 600, 600, 100, 600],
            vec![1],
            vec![32, 512, 32, 512, 32, 512],
        ];
        for lengths in cases {
            // Planner boundaries.
            let planned = super::plan_chunks(&lengths, super::CHUNK_TOKEN_BUDGET);
            // Streaming boundaries: reconstruct (start, end) pairs from flush events.
            let mut chunker = super::Chunker::new();
            let mut streamed = Vec::new();
            let mut start = 0usize;
            for (i, &len) in lengths.iter().enumerate() {
                if let Some(rows) = chunker.push(len) {
                    streamed.push((start, start + rows));
                    start = i;
                }
            }
            streamed.push((start, lengths.len()));
            assert_eq!(planned, streamed, "streaming boundaries must match the planner for lengths {lengths:?}");
        }
    }

    #[test]
    fn chunk_planner_bounds_rows_and_token_budget() {
        // <= 512-token rows: exactly the legacy 32-row chunking (32*512 == 16384).
        let lens512 = vec![512usize; 100];
        let chunks = super::plan_chunks(&lens512, super::CHUNK_TOKEN_BUDGET);
        assert_eq!(chunks.len(), 4, "100 rows of 512 tokens pack 32/32/32/4");
        assert_eq!(chunks[0], (0, 32));
        assert_eq!(chunks[3], (96, 100));
        for &(s, e) in &chunks {
            let rows = e - s;
            let maxlen = lens512[s..e].iter().copied().max().unwrap();
            assert!(rows <= 32 && rows * maxlen <= 16_384, "chunk within both bounds");
        }
        // 2048-token rows: at most 8 per chunk (8*2048 == 16384).
        let lens2048 = vec![2048usize; 20];
        let chunks = super::plan_chunks(&lens2048, super::CHUNK_TOKEN_BUDGET);
        assert_eq!(chunks.len(), 3, "20 rows of 2048 tokens pack 8/8/4");
        assert_eq!(chunks[0], (0, 8));
        // 8192-token rows: at most 2 per chunk, memory stays bounded.
        let lens8192 = vec![8192usize; 5];
        let chunks = super::plan_chunks(&lens8192, super::CHUNK_TOKEN_BUDGET);
        assert_eq!(chunks.len(), 3, "5 rows of 8192 tokens pack 2/2/1");
        assert_eq!(chunks[0], (0, 2));
        // A single row beyond the whole budget forms its own chunk — never dropped.
        let lens_huge = vec![20_000usize, 10, 10];
        let chunks = super::plan_chunks(&lens_huge, super::CHUNK_TOKEN_BUDGET);
        assert_eq!(chunks[0], (0, 1), "oversized row chunks alone");
        // Mixed lengths: the chunk maxlen is the longest row IN the chunk.
        let mixed = vec![100usize, 500, 100, 100];
        let chunks = super::plan_chunks(&mixed, 1200);
        assert_eq!(chunks.len(), 2, "500-token row caps its chunk at 2 rows (2*500<=1200, 3*500>1200)");
        assert_eq!(chunks[0], (0, 2));
        assert_eq!(chunks[1], (2, 4));
        // Empty input yields no chunks.
        assert!(super::plan_chunks(&[], 16_384).is_empty());
    }

    #[test]
    fn pool_strict_shape_guards_reject_malformed_tensors() {
        let (shape, data) = token_fixture(1, 3, 2);
        // n > 0 against a zero-width tensor: malformed, never vacuous success
        assert!(super::pool_embeddings(&[1, 3, 0], &[], &[1, 1, 1], 1, 3, PoolingMode::Cls, None, false).is_none());
        assert!(super::pool_embeddings(&[1, 0], &[], &[], 1, 3, PoolingMode::Pooled, None, false).is_none());
        // declared batch rows must match shape[0] — both directions
        assert!(super::pool_embeddings(&shape, &data, &[1, 1, 1], 2, 3, PoolingMode::Cls, None, false).is_none());
        let (shape2, data2) = token_fixture(2, 3, 2);
        assert!(super::pool_embeddings(&shape2, &data2, &[1, 1, 1, 1, 1, 1], 1, 3, PoolingMode::Cls, None, false).is_none());
        // 3D token dimension must match the encoded maxlen
        assert!(super::pool_embeddings(&shape, &data, &[1, 1, 1], 1, 4, PoolingMode::Cls, None, false).is_none());
        assert!(super::pool_embeddings(&shape, &data, &[1, 1, 1], 1, 2, PoolingMode::Cls, None, false).is_none());
        // 2D pooled rows likewise keyed on shape[0]
        let pooled2d = vec![0.6f32, 0.8, 0.8, 0.6];
        assert!(super::pool_embeddings(&[2, 2], &pooled2d, &[], 1, 3, PoolingMode::Pooled, None, false).is_none());
        assert!(super::pool_embeddings(&[2, 2], &pooled2d, &[], 2, 3, PoolingMode::Pooled, None, false).is_some());
        // n == 0 stays a vacuous success even with zero-width tensors
        assert_eq!(super::pool_embeddings(&[0, 0], &[], &[], 0, 3, PoolingMode::Pooled, None, false), Some(Vec::new()));
    }

    #[test]
    fn bundle_identity_legacy_exact_and_manifest_sensitive() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        // Minimal valid ONNX ModelProto (empty GraphProto: field 7, wire 2, len 0)
        // so the external-data scanner validates it cleanly without false errors.
        let weights: &[u8] = b"\x3a\x00";
        std::fs::write(format!("{d}/config.json"), b"cfg").unwrap();
        std::fs::write(format!("{d}/model-int8.onnx"), weights).unwrap();
        std::fs::write(format!("{d}/tokenizer.json"), br#"{"padding":null,"truncation":null}"#).unwrap();
        let legacy = super::local_model_hash_for_dir(d);
        // Exact legacy formula: sha256 over name-framed file bytes, first 12 hex.
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        for (name, bytes) in [("config.json", b"cfg".as_slice()), ("model-int8.onnx", weights), ("tokenizer.json", br#"{"padding":null,"truncation":null}"#.as_slice())] {
            h.update(name.as_bytes());
            h.update(bytes);
        }
        let expect = format!("{:x}", h.finalize())[..12].to_string();
        assert_eq!(legacy, expect, "absent mem_model.json reproduces the exact legacy hash formula");
        // Adding a manifest MUST change the identity (vector-space inputs changed).
        std::fs::write(format!("{d}/mem_model.json"), br#"{"pooling":"mean"}"#).unwrap();
        let with_manifest = super::local_model_hash_for_dir(d);
        assert_ne!(with_manifest, legacy, "manifest presence invalidates the bundle identity");
        // Modifying the manifest changes it again.
        std::fs::write(format!("{d}/mem_model.json"), br#"{"pooling":"cls"}"#).unwrap();
        let modified = super::local_model_hash_for_dir(d);
        assert_ne!(modified, with_manifest, "manifest edits invalidate the bundle identity");
        // Removing it returns exactly to legacy.
        std::fs::remove_file(format!("{d}/mem_model.json")).unwrap();
        assert_eq!(super::local_model_hash_for_dir(d), legacy, "manifest removal restores bit-identical legacy identity");
    }

    #[test]
    fn truncation_preserves_terminal_sep() {
        // Synthetic BERT-style encoding: [CLS]=101, tokens, terminal [SEP]=102.
        let mut ids: Vec<i64> = vec![101];
        ids.extend(1000..1600);
        ids.push(102);
        let mut types: Vec<i64> = vec![0; ids.len()];
        let mut mask: Vec<i64> = vec![1; ids.len()];
        let full_len = ids.len();
        assert!(full_len > 512);
        truncate_keep_terminator(&mut ids, &mut types, &mut mask, 512);
        assert_eq!(ids.len(), 512);
        assert_eq!(ids[511], 102, "terminal [SEP] must survive truncation");
        assert_eq!(ids[0], 101, "[CLS] unaffected");
    }

    #[test]
    fn under_cap_sequences_are_untouched() {
        let mut ids: Vec<i64> = vec![101, 500, 501, 102];
        let mut types: Vec<i64> = vec![0, 0, 0, 0];
        let mut mask: Vec<i64> = vec![1, 1, 1, 1];
        truncate_keep_terminator(&mut ids, &mut types, &mut mask, 512);
        assert_eq!(ids, vec![101, 500, 501, 102], "under-cap input must be bit-identical");
    }

    #[test]
    fn pair_encoding_preserves_second_segment_sep_and_type() {
        // Pair template: [CLS] q [SEP] p ... [SEP](type 1 at the end).
        let mut ids: Vec<i64> = vec![101, 200, 102];
        ids.extend(3000..3600);
        ids.push(102);
        let mut types: Vec<i64> = vec![0, 0, 0];
        types.extend(vec![1; 600]);
        types.push(1);
        let mut mask: Vec<i64> = vec![1; ids.len()];
        truncate_keep_terminator(&mut ids, &mut types, &mut mask, 512);
        assert_eq!(ids[511], 102);
        assert_eq!(types[511], 1, "terminal token keeps its second-segment type id");
    }
    #[test]
    fn dot_mismatched_lengths_yield_zero_not_truncated_similarity() {
        let a = vec![1.0f32, 0.0, 0.0];
        let b = vec![1.0f32, 0.0];
        assert_eq!(super::dot(&a, &b), 0.0, "mismatched widths must not produce a partial dot");
        let c = vec![1.0f32, 0.0, 0.0];
        assert!((super::dot(&a, &c) - 1.0).abs() < 1e-6, "matched widths still compute the real dot");
    }

    #[test]
    fn dot_le_bytes_matches_decoded_dot() {
        let a = vec![0.5f32, -1.25, 2.0];
        let b = vec![2.0f32, 4.0, -0.25];
        let blob: Vec<u8> = b.iter().flat_map(|x| x.to_le_bytes()).collect();
        assert_eq!(super::dot_le_bytes(&a, &blob), super::dot(&a, &b));
        assert_eq!(super::dot_le_bytes(&a, &blob[..blob.len() - 1]), 0.0);
    }
}
