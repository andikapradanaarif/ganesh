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
    let manifest = match crate::model_manifest::load_embedder_manifest(dir) {
        Ok(m) => m.unwrap_or_default(),
        Err(e) => {
            eprintln!("embedder manifest invalid — refusing to load model: {e}");
            return None;
        }
    };
    let tokenizer = Tokenizer::from_file(format!("{dir}/tokenizer.json")).ok()?;
    let weights = format!("{dir}/{}", manifest.weights_file);
    if !std::path::Path::new(&weights).exists() {
        return None;
    }
    let session = Session::builder().ok()?
        .with_optimization_level(GraphOptimizationLevel::Level3).ok()?
        .with_intra_threads(mem_brand::env_var("ORT_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_THREADS)).ok()?
        .commit_from_file(weights).ok()?;
    let has_types = session.inputs.iter().any(|i| i.name == "token_type_ids");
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
    let hidden = std::fs::read_to_string(format!("{dir}/config.json"))
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|v| v["hidden_size"].as_u64())
        .map(|d| d as usize)
        .unwrap_or(DIM);
    // dim() reports the EMITTED width: Matryoshka truncation narrows the
    // vector before normalization, so store watermarks must key on the
    // truncated width or the rows and the watermark never agree.
    let dim = manifest.truncate_dim.unwrap_or(hidden);
    let bundle_hash = local_model_hash_for_dir(dir);
    Some(LocalEmbedder { session: Mutex::new(session), tokenizer, has_types, dim, output_tensor, manifest, bundle_hash })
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

fn encode_text(tok: &Tokenizer, text: &str, max_words: Option<usize>, max_seq_len: usize) -> (Vec<i64>, Vec<i64>, Vec<i64>) {
    // The 384-whitespace-word pre-clip is a bge-small legacy budget. Manifests
    // that size the token budget explicitly (max_seq_len) drop the artificial
    // pre-clip unless they opt back in with max_words.
    let owned: String;
    let input: &str = match max_words {
        Some(cap) => {
            owned = text.split_whitespace().take(cap).collect::<Vec<_>>().join(" ");
            &owned
        }
        None => text,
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
        if let Some(td) = truncate_dim {
            if td > v.len() {
                return None;
            }
            v.truncate(td);
        }
        if normalize {
            let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
            if norm > 0.0 {
                for x in v.iter_mut() {
                    *x /= norm;
                }
            }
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
        // Pre-pooled output: rows are contiguous width-dim vectors.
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
    if let Some(backend) = crate::models::embedder_override() {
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
        return Some(vectors);
    }
    crate::models::Embedder::embed_batch(MODEL.get_or_init(load).as_ref()?, texts)
}

impl LocalEmbedder {
    /// Raw batched inference over already-final input strings — the one
    /// place the ONNX session is driven. Prefix policy lives in the callers
    /// (`embed_batch` documents vs `embed_query_batch` queries).
    fn run_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
    if texts.len() > 32 {
        let mut out = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(32) {
            out.extend(self.run_batch(chunk)?);
        }
        return Some(out);
    }
    let enc = self;
    if texts.is_empty() {
        return Some(vec![]);
    }
    let encoded: Vec<(Vec<i64>, Vec<i64>, Vec<i64>)> =
        texts.iter().map(|t| encode_text(&enc.tokenizer, t, enc.manifest.max_words, enc.manifest.max_seq_len)).collect();
    let maxlen = encoded.iter().map(|(i, _, _)| i.len()).max().unwrap_or(0);
    if maxlen == 0 {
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
        session.run(ort::inputs![ids_t, mask_t, types_t]).ok()?
    } else {
        session.run(ort::inputs![ids_t, mask_t]).ok()?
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
        let prefix = mem_brand::env_var("EMBED_QUERY_PREFIX").unwrap_or_else(|_| self.manifest.query_prefix.clone());
        let texts: Vec<String> = queries.iter().map(|q| format!("{prefix}{q}")).collect();
        self.run_batch(&texts)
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
        let prefix = &self.manifest.doc_prefix;
        let owned: Vec<String> = texts.iter().map(|t| format!("{prefix}{t}")).collect();
        self.run_batch(&owned)
    }

    fn embed_query(&self, query: &str) -> Option<Vec<f32>> {
        self.embed_queries(&[query.to_string()]).and_then(|v| v.into_iter().next())
    }
}

/// Embed a raw query for asymmetric retrieval: BGE-v1.5 expects the query
/// prefixed while passages stay unprefixed. The prefix is env-configurable so
/// model swaps stay clean (set MEM_EMBED_QUERY_PREFIX="" to disable).
pub fn embed_query(query: &str) -> Option<Vec<f32>> {
    if let Some(backend) = crate::models::embedder_override() {
        let vector = backend.embed_query(query)?;
        let dim = backend.dim();
        if dim > 0 && vector.len() != dim {
            eprintln!("embedder override query vector width != dim {dim} — treating as unavailable");
            return None;
        }
        return Some(vector);
    }
    crate::models::Embedder::embed_query(MODEL.get_or_init(load).as_ref()?, query)
}

/// Batched query embedding under the asymmetric-retrieval convention — one
/// padded forward pass per 32 queries instead of one pass each. Used by
/// intent-centroid construction, where the exemplars are QUERIES and must
/// embed in query space for asymmetric models (bit-identical to per-text
/// embed_query calls either way: the prefix is uniform).
pub fn embed_query_batch(queries: &[String]) -> Option<Vec<Vec<f32>>> {
    if let Some(backend) = crate::models::embedder_override() {
        let dim = backend.dim();
        let mut out = Vec::with_capacity(queries.len());
        for q in queries {
            let vector = backend.embed_query(q)?;
            if dim > 0 && vector.len() != dim {
                eprintln!("embedder override query vector width != dim {dim} — treating as unavailable");
                return None;
            }
            out.push(vector);
        }
        return Some(out);
    }
    MODEL.get_or_init(load).as_ref()?.embed_queries(queries)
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

/// sha256 prefix of the active embedder weights — the model-identity half of
/// embedding validity. Dimension alone cannot detect a same-dimension model
/// swap; the hash can. "missing"/empty when unavailable.
/// sha256 bundle identity of the LOCAL model — the fallback when no override
/// is installed, and the identity implementation of LocalEmbedder itself.
fn local_model_hash() -> String {
    local_model_hash_for_dir(&model_dir())
}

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
    let mut files = vec!["config.json".to_string(), weights, "tokenizer.json".to_string()];
    if manifest_present {
        files.push("mem_model.json".to_string());
    }
    let mut h = sha2::Sha256::new();
    use std::io::Read;
    let mut any = false;
    for name in &files {
        let path = format!("{dir}/{name}");
        let mut f = match std::fs::File::open(&path) {
            Ok(f) => f,
            Err(_) => continue,
        };
        any = true;
        h.update(name.as_bytes());
        let mut buf = [0u8; 65536];
        loop {
            match f.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => h.update(&buf[..n]),
                Err(_) => return "error".to_string(),
            }
        }
    }
    // The explicit env prefix overrides ANY manifest/default prefix, so it
    // is an input-affecting bundle component whenever it is non-empty —
    // regardless of whether a manifest exists. Unset or empty preserves the
    // exact legacy hash bit-for-bit.
    if let Ok(prefix) = mem_brand::env_var("EMBED_QUERY_PREFIX") {
        if !prefix.is_empty() {
            h.update(b"MEM_EMBED_QUERY_PREFIX".as_slice());
            h.update(prefix.as_bytes());
        }
    }
    if !any {
        return "missing".to_string();
    }
    format!("{:x}", h.finalize())[..12].to_string()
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
    // Memoized (issue #228): the dense matrix cache's validity token reads
    // this per query, and the uncached computation re-hashes ~100MB of model
    // bundle files. Process-lifetime memoization is sound because the local
    // model itself is a OnceLock — the weights this hash describes can never
    // be reloaded within the process, so the identity cannot go stale.
    static HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    HASH.get_or_init(local_model_hash).clone()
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
    let dir = model_dir();
    let manifest = crate::model_manifest::load_embedder_manifest(&dir).ok().flatten();
    let weights_file = manifest.as_ref().map(|m| m.weights_file.clone()).unwrap_or_else(|| "model-int8.onnx".to_string());
    let weights = format!("{dir}/{weights_file}");
    let digest = sha256_prefix(&weights);
    if let Some(backend) = crate::models::embedder_override() {
        return format!("embedder: active (override backend, identity {}, dim {})", backend.identity(), backend.dim());
    }
    // The legacy status line is byte-preserved when no mem_model.json
    // exists — frozen reports embed it verbatim. Manifest details append
    // only in the manifest-present configuration they describe.
    let suffix = match &manifest {
        Some(m) => format!(
            ", mem_model.json(pooling={}, dim={}, max_seq_len={}, query_prefix={:?}, doc_prefix={:?})",
            m.pooling.as_str(),
            m.truncate_dim.map(|t| t.to_string()).unwrap_or_else(|| "full".to_string()),
            m.max_seq_len,
            m.query_prefix,
            m.doc_prefix
        ),
        None => String::new(),
    };
    match available() {
        true if manifest.is_some() => format!("embedder: active (model {weights} int8-onnx, sha256 {digest}{suffix})"),
        true => format!("embedder: active (model {weights} int8-onnx, sha256 {digest})"),
        false => format!("embedder: unavailable (model {weights})"),
    }
}

fn sha256_prefix(path: &str) -> String {
    use std::io::Read;
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return "missing".to_string(),
    };
    let mut h = sha2::Sha256::new();
    use sha2::Digest;
    let mut buf = [0u8; 65536];
    loop {
        match f.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => h.update(&buf[..n]),
            Err(_) => return "error".to_string(),
        }
    }
    format!("{:x}", h.finalize())[..12].to_string()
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
    let present = std::path::Path::new(&format!("{}/mem_model.json", model_dir())).exists();
    let effective_query_prefix = mem_brand::env_var("EMBED_QUERY_PREFIX").unwrap_or_else(|_| m.query_prefix.clone());
    serde_json::json!({
        "present": present,
        "pooling": m.pooling.as_str(),
        "effective_query_prefix": effective_query_prefix,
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
        let (shape, data) = token_fixture(1, 4, 2);
        // Only the first two tokens active; trailing padding must NOT dilute
        // the mean (a naive mean over maxlen would quarter the magnitude).
        let mask = vec![1i64, 1, 0, 0];
        let out = super::pool_embeddings(&shape, &data, &mask, 1, 4, PoolingMode::Mean, None, false).expect("mean pools");
        // token0 = (0,1), token1 = (10,11) — mean = (5,6)
        assert_eq!(out[0], vec![5.0, 6.0], "mean over ACTIVE tokens only, padding excluded");
    }

    #[test]
    fn pool_last_token_right_and_left_padded() {
        let (shape, data) = token_fixture(2, 4, 2);
        // row 0 right-padded: active tokens 0,1 — last active is token 1.
        // row 1 left-padded: active tokens 2,3 — last active is token 3.
        let mask = vec![1i64, 1, 0, 0, /**/ 0, 0, 1, 1];
        let out = super::pool_embeddings(&shape, &data, &mask, 2, 4, PoolingMode::LastToken, None, false).expect("last-token pools");
        assert_eq!(out[0], vec![10.0, 11.0], "right-padded: last ACTIVE token, not the padded tail");
        assert_eq!(out[1], vec![130.0, 131.0], "left-padded: final position is the last active token");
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
        let out = super::pool_embeddings(&shape, &data, &[], 1, 0, PoolingMode::Pooled, None, false).expect("unnormalized");
        assert_eq!(out[0], vec![3.0, 4.0], "normalize:false emits the raw pooled vector");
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
        let pooled2d = vec![0.1f32, 0.2, 0.3, 0.4];
        assert!(super::pool_embeddings(&[2, 2], &pooled2d, &[], 1, 3, PoolingMode::Pooled, None, false).is_none());
        assert!(super::pool_embeddings(&[2, 2], &pooled2d, &[], 2, 3, PoolingMode::Pooled, None, false).is_some());
        // n == 0 stays a vacuous success even with zero-width tensors
        assert_eq!(super::pool_embeddings(&[0, 0], &[], &[], 0, 3, PoolingMode::Pooled, None, false), Some(Vec::new()));
    }

    #[test]
    fn bundle_identity_legacy_exact_and_manifest_sensitive() {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().to_str().unwrap();
        std::fs::write(format!("{d}/config.json"), b"cfg").unwrap();
        std::fs::write(format!("{d}/model-int8.onnx"), b"weights").unwrap();
        std::fs::write(format!("{d}/tokenizer.json"), b"tok").unwrap();
        let legacy = super::local_model_hash_for_dir(d);
        // Exact legacy formula: sha256 over name-framed file bytes, first 12 hex.
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        for (name, bytes) in [("config.json", b"cfg".as_slice()), ("model-int8.onnx", b"weights"), ("tokenizer.json", b"tok")] {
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
