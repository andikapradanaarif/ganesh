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
    /// Hidden width of the model output, read from config.json — drives
    /// dimension-aware pooling and the store's re-embed-on-dim-change logic.
    dim: usize,
}

static MODEL: OnceLock<Option<LocalEmbedder>> = OnceLock::new();

const DEFAULT_THREADS: usize = 6;
pub const DIM: usize = 384;

fn model_dir() -> String {
    std::env::var("GANESH_EMBEDDER_MODEL_DIR")
        .unwrap_or_else(|_| "fixtures/embedder-model".to_string())
}

fn load() -> Option<LocalEmbedder> {
    let dir = model_dir();
    let tokenizer = Tokenizer::from_file(format!("{dir}/tokenizer.json")).ok()?;
    let weights = format!("{dir}/model-int8.onnx");
    if !std::path::Path::new(&weights).exists() {
        return None;
    }
    let session = Session::builder().ok()?
        .with_optimization_level(GraphOptimizationLevel::Level3).ok()?
        .with_intra_threads(std::env::var("GANESH_ORT_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_THREADS)).ok()?
        .commit_from_file(weights).ok()?;
    let has_types = session.inputs.iter().any(|i| i.name == "token_type_ids");
    let dim = std::fs::read_to_string(format!("{dir}/config.json"))
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|v| v["hidden_size"].as_u64())
        .map(|d| d as usize)
        .unwrap_or(DIM);
    Some(LocalEmbedder { session: Mutex::new(session), tokenizer, has_types, dim })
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

fn encode_text(tok: &Tokenizer, text: &str) -> (Vec<i64>, Vec<i64>, Vec<i64>) {
    let t_trunc: String = text.split_whitespace().take(384).collect::<Vec<_>>().join(" ");
    let encoding = match tok.encode(t_trunc.as_str(), true) {
        Ok(e) => e,
        Err(_) => return (vec![], vec![], vec![]),
    };
    let mut ids: Vec<i64> = encoding.get_ids().iter().map(|&x| x as i64).collect();
    let mut types: Vec<i64> = encoding.get_type_ids().iter().map(|&x| x as i64).collect();
    let mut mask: Vec<i64> = encoding.get_attention_mask().iter().map(|&x| x as i64).collect();
    truncate_keep_terminator(&mut ids, &mut types, &mut mask, 512);
    (ids, types, mask)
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

impl crate::models::Embedder for LocalEmbedder {
    fn dim(&self) -> usize {
        self.dim
    }

    fn identity(&self) -> String {
        local_model_hash()
    }

    fn embed_batch(&self, texts: &[String]) -> Option<Vec<Vec<f32>>> {
    if texts.len() > 32 {
        let mut out = Vec::with_capacity(texts.len());
        for chunk in texts.chunks(32) {
            out.extend(crate::models::Embedder::embed_batch(self, chunk)?);
        }
        return Some(out);
    }
    let enc = self;
    if texts.is_empty() {
        return Some(vec![]);
    }
    let encoded: Vec<(Vec<i64>, Vec<i64>, Vec<i64>)> =
        texts.iter().map(|t| encode_text(&enc.tokenizer, t)).collect();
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
    let mask_t = Tensor::from_array(([n, maxlen], mask)).ok()?;
    let types_t = Tensor::from_array(([n, maxlen], types)).ok()?;
    let mut session = enc.session.lock().ok()?;
    let outputs = if enc.has_types {
        session.run(ort::inputs![ids_t, mask_t, types_t]).ok()?
    } else {
        session.run(ort::inputs![ids_t, mask_t]).ok()?
    };
    // Output 0: last_hidden_state [n, maxlen, dim]; CLS pooling = index 0.
    // The width is read from the tensor shape so 384-dim and 768-dim
    // bi-encoders both work without recompilation.
    let (shape, data) = outputs[0].try_extract_tensor::<f32>().ok()?;
    let dim = shape.last().map(|d| *d as usize).unwrap_or(enc.dim);
    let mut out: Vec<Vec<f32>> = Vec::with_capacity(n);
    for row in 0..n {
        let base = row * maxlen * dim;
        // Panic-free slicing: an unexpected tensor shape must yield no
        // embedding rather than panic inside the locked inference region
        // (a poisoned mutex would abort every subsequent search/open).
        let mut v: Vec<f32> = {
            let slice = data.get(base..base + dim)?;
            slice.to_vec()
        };
        let norm: f32 = v.iter().map(|x| x * x).sum::<f32>().sqrt();
        if norm > 0.0 {
            for x in v.iter_mut() {
                *x /= norm;
            }
        }
        out.push(v);
    }
    Some(out)
    }

    fn embed_query(&self, query: &str) -> Option<Vec<f32>> {
    // A/B verdict (v4 + 2-conv LoCoMo dev, commit-line 2e76b55): the BGE
    // asymmetric prefix REGRESSED v4 24/24 -> 23/24 (w12 miss) against this
    // engine's heavily formatted conversational passages, so it is OFF by
    // default; set GANESH_EMBED_QUERY_PREFIX to re-enable for model swaps.
    let prefix = std::env::var("GANESH_EMBED_QUERY_PREFIX").unwrap_or_default();
    crate::models::Embedder::embed_batch(self, &[format!("{prefix}{query}")]).and_then(|v| v.into_iter().next())
    }
}

/// Embed a raw query for asymmetric retrieval: BGE-v1.5 expects the query
/// prefixed while passages stay unprefixed. The prefix is env-configurable so
/// model swaps stay clean (set GANESH_EMBED_QUERY_PREFIX="" to disable).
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
    // Model identity is the input-affecting BUNDLE, not the weights alone:
    // a tokenizer or config change alters embedding inputs just as surely as
    // a weights swap, so all three feed the hash in fixed order, each framed
    // by its file name so ordering is unambiguous.
    use sha2::Digest;
    let dir = model_dir();
    let mut h = sha2::Sha256::new();
    use std::io::Read;
    let mut any = false;
    for name in ["config.json", "model-int8.onnx", "tokenizer.json"] {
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
    if !any {
        return "missing".to_string();
    }
    format!("{:x}", h.finalize())[..12].to_string()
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
    let weights = format!("{dir}/model-int8.onnx");
    let digest = sha256_prefix(&weights);
    if let Some(backend) = crate::models::embedder_override() {
        return format!("embedder: active (override backend, identity {}, dim {})", backend.identity(), backend.dim());
    }
    match available() {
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

pub fn enforce_requirement(caller: &str) {
    if std::env::var("GANESH_REQUIRE_EMBEDDER").ok().as_deref() == Some("1") && !available() {
        eprintln!("{caller}: GANESH_REQUIRE_EMBEDDER=1 but embedder model unavailable");
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    use super::truncate_keep_terminator;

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
