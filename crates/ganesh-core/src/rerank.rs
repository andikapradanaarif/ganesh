//! Local cross-encoder passage reranker — INT8 ONNX Runtime edition.
//!
//! Frozen configuration:
//! - Model: cross-encoder/ms-marco-MiniLM-L-12-v2, dynamic INT8 ONNX
//!   (sha256 logged per report).
//! - Runtime: ONNX Runtime CPU execution provider via `ort`, zero network at
//!   runtime, no provider calls.
//! - Input pair: [CLS] question [SEP] passage [SEP]. Question truncated to 64
//!   whitespace tokens; passage to 384; total sequence capped at 512.
//! - Batched inference: the whole candidate pool is scored in as few forward
//!   passes as possible (padding to the batch maximum length).
//! - Selection policy is unchanged: greedy slots in cross-encoder order with
//!   token-Jaccard >= 0.7 diversity skip; hybrid coverage final slot.

use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::Tensor;
use std::sync::{Mutex, OnceLock};
use tokenizers::Tokenizer;

pub struct LocalReranker {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
    /// Whether the ONNX graph takes token_type_ids (MiniLM yes; Jina/RoBERTa/
    /// DeBERTa no) — input tuples are built accordingly.
    has_types: bool,
    /// Positional embedding ceiling from config.json (512 MiniLM, 8192 jina).
    max_positions: usize,
    /// Artifact identity of the directory THIS instance loaded from (PR #229
    /// review): hashing the process-default directory instead certifies the
    /// wrong weights for cascade stages loaded via load_reranker_from.
    artifact_hash: String,
}

static MODEL: OnceLock<Option<LocalReranker>> = OnceLock::new();

/// The reranker batches the whole candidate pool in one padded forward
/// pass; larger batches favor more intra-op threads. Overridable for
/// calibration.
const DEFAULT_THREADS: usize = 6;

fn model_dir() -> String {
    std::env::var("GANESH_RERANKER_MODEL_DIR")
        .unwrap_or_else(|_| "fixtures/reranker-model".to_string())
}

/// The default model directory resolution, exposed for cascade assembly
/// (issue #228): the precise stage is exactly the model the single-reranker
/// path would load.
pub fn default_model_dir() -> String {
    model_dir()
}

/// Load a reranker backend from an explicit directory. Outside the OnceLock
/// singleton: cascade stages are independent instances, so opting into the
/// cascade never disturbs the certified default path's lazily-initialized
/// model.
pub fn load_reranker_from(dir: &str) -> Option<LocalReranker> {
    load_from_dir(dir)
}

fn load() -> Option<LocalReranker> {
    load_from_dir(&model_dir())
}

fn load_from_dir(dir: &str) -> Option<LocalReranker> {
    let dir = dir.to_string();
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
    // Model positional capacity: ms-marco MiniLM families cap at 512 while
    // long-context rerankers (jina-turbo, 8192) accept far longer sequences.
    // The sequence cap honors the model ceiling so raising the passage-token
    // budget cannot silently push positions beyond the embedding table.
    let max_positions: usize = std::fs::read_to_string(format!("{dir}/config.json"))
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|v| v["max_position_embeddings"].as_u64())
        .map(|n| n as usize)
        .unwrap_or(512);
    let artifact_hash = sha256_prefix(&format!("{dir}/model-int8.onnx"));
    Some(LocalReranker { session: Mutex::new(session), tokenizer, has_types, max_positions, artifact_hash })
}

fn encode_pair(tok: &Tokenizer, max_positions: usize, question: &str, passage: &str) -> (Vec<i64>, Vec<i64>, Vec<i64>) {
    let q_trunc: String = question.split_whitespace().take(64).collect::<Vec<_>>().join(" ");
    // Passage truncation is env-parameterized: longer-context rerankers
    // (jina-reranker-v1-turbo-en handles 1024+ tokens) can ingest whole
    // passages instead of clipping at 384 words.
    let p_take: usize = std::env::var("GANESH_RERANK_PASSAGE_TOKENS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(384);
    let p_trunc: String = passage.split_whitespace().take(p_take).collect::<Vec<_>>().join(" ");
    let encoding = match tok.encode((q_trunc.as_str(), p_trunc.as_str()), true) {
        Ok(e) => e,
        Err(_) => return (vec![], vec![], vec![]),
    };
    let mut ids: Vec<i64> = encoding.get_ids().iter().map(|&x| x as i64).collect();
    let mut types: Vec<i64> = encoding.get_type_ids().iter().map(|&x| x as i64).collect();
    let mut mask: Vec<i64> = encoding.get_attention_mask().iter().map(|&x| x as i64).collect();
    // Sequence cap: the word-budgeted passage plus query and special tokens
    // must actually reach the model — a hardcoded 512 silently nullified any
    // raised passage budget for long-context rerankers. Cap at the larger of
    // 512 and the passage budget plus overhead, never beyond the model's own
    // positional embedding table.
    let seq_cap = (p_take + 96).max(512).min(max_positions);
    crate::embed::truncate_keep_terminator(&mut ids, &mut types, &mut mask, seq_cap);
    (ids, types, mask)
}


/// Highest-overlap trailing 300-word window for a long passage, or None when
/// no later window carries query evidence. Window 0 is always scored
/// separately; this helper chooses at most one additional window.
fn best_late_window(question: &str, passage: &str) -> Option<String> {
    let words: Vec<&str> = passage.split_whitespace().collect();
    if words.len() <= 300 {
        return None;
    }
    // Overlap is measured in the same stemmed content-term space as
    // retrieval. Raw lexical matching would let stopwords such as "the"
    // trigger a second neural batch for almost every long passage and would
    // miss ordinary morphological variants.
    let query_terms: std::collections::BTreeSet<String> = crate::search::tokenize::stemmed_tokens(question).into_iter().collect();
    if query_terms.is_empty() {
        return None;
    }
    let mut best: Option<(usize, usize)> = None;
    let mut start = 150usize;
    while start < words.len() {
        let end = (start + 300).min(words.len());
        let window_terms: std::collections::BTreeSet<String> = words[start..end]
            .iter()
            .flat_map(|w| crate::search::tokenize::stemmed_tokens(w))
            .collect();
        let overlap = window_terms.intersection(&query_terms).count();
        if overlap > 0 && best.map(|(_, score)| overlap > score).unwrap_or(true) {
            best = Some((start, overlap));
        }
        start += 150;
    }
    best.map(|(start, _)| {
        let end = (start + 300).min(words.len());
        words[start..end].join(" ")
    })
}

fn merge_late_window_scores(
    backend: &dyn crate::models::Reranker,
    question: &str,
    passages: &[String],
) -> Option<Vec<f32>> {
    // First score window 0 in the original order. Passages at or below the
    // 300-word boundary are passed through byte-for-byte; longer passages use
    // exactly words 0..300 as the base window required by the late-window
    // contract. Short-passage batch composition, padding and backend behavior
    // therefore remain bit-identical.
    let initial: Vec<String> = passages
        .iter()
        .map(|passage| {
            let words: Vec<&str> = passage.split_whitespace().collect();
            if words.len() <= 300 { passage.clone() } else { words[..300].join(" ") }
        })
        .collect();
    let mut out = backend.score_batch(question, &initial)?;
    let mut late_passages = Vec::new();
    let mut late_positions = Vec::new();
    for (idx, passage) in passages.iter().enumerate() {
        if let Some(window) = best_late_window(question, passage) {
            late_positions.push(idx);
            late_passages.push(window);
        }
    }
    if late_passages.is_empty() {
        return Some(out);
    }
    // Long-passage windows are a trailing micro-batch, never mixed into the
    // original short-passage batch where padding composition could perturb
    // frozen INT8 scores.
    let late = backend.score_batch(question, &late_passages)?;
    for (pos, score) in late_positions.into_iter().zip(late) {
        if score > out[pos] {
            out[pos] = score;
        }
    }
    Some(out)
}

/// Score a batch of (question, passage) pairs sharing one question in a
/// single padded forward pass. None when the model is unavailable.
pub fn score_batch(question: &str, passages: &[String]) -> Option<Vec<f32>> {
    if let Some(backend) = crate::models::reranker_override() {
        return merge_late_window_scores(backend.as_ref(), question, passages);
    }
    merge_late_window_scores(MODEL.get_or_init(load).as_ref()?, question, passages)
}

impl crate::models::Reranker for LocalReranker {
    fn score_batch(&self, question: &str, passages: &[String]) -> Option<Vec<f32>> {
    let enc = self;
    if passages.is_empty() {
        return Some(Vec::new());
    }
    let mut items: Vec<(Vec<i64>, Vec<i64>, Vec<i64>)> = passages
        .iter()
        .map(|p| encode_pair(&enc.tokenizer, enc.max_positions, question, p))
        .collect();
    if items.iter().any(|(ids, _, _)| ids.is_empty()) {
        return None;
    }
    // Length-sorted batching: score in ascending-length order so padding waste
    // stays minimal, then restore the caller's original ordering. Attention
    // masks make padded positions exact no-ops, so scores are unchanged.
    let mut order: Vec<usize> = (0..items.len()).collect();
    order.sort_by_key(|&i| items[i].0.len());
    let mut sorted: Vec<(Vec<i64>, Vec<i64>, Vec<i64>)> = Vec::with_capacity(items.len());
    for &i in &order {
        sorted.push(std::mem::take(&mut items[i]));
    }
    let mut items = sorted;
    // Chunked batching: cross-encoder scoring is per-passage independent, so
    // chunks of at most 8 produce identical scores while capping transient
    // activation memory (batch x seq x hidden dominates peak RSS).
    const CHUNK: usize = 8;
    if items.len() > CHUNK {
        let mut out = vec![0f32; items.len()];
        let mut start = 0;
        while start < items.len() {
            let end = (start + CHUNK).min(items.len());
            let chunk_items: Vec<(Vec<i64>, Vec<i64>, Vec<i64>)> = items[start..end].iter().map(|(a, b, c)| (a.clone(), b.clone(), c.clone())).collect();
            let maxlen = chunk_items.iter().map(|(ids, _, _)| ids.len()).max().unwrap_or(1);
            let mut ids_flat: Vec<i64> = Vec::new();
            let mut types_flat: Vec<i64> = Vec::new();
            let mut mask_flat: Vec<i64> = Vec::new();
            for (ids, types, mask) in chunk_items.into_iter() {
                let pad = maxlen - ids.len();
                ids_flat.extend(ids.iter().cloned().chain(std::iter::repeat_n(0, pad)));
                types_flat.extend(types.iter().cloned().chain(std::iter::repeat_n(0, pad)));
                mask_flat.extend(mask.iter().cloned().chain(std::iter::repeat_n(0, pad)));
            }
            let shape = vec![end - start, maxlen];
            let ids_t = Tensor::from_array((shape.clone(), ids_flat)).ok()?;
            let types_t = Tensor::from_array((shape.clone(), types_flat)).ok()?;
            let mask_t = Tensor::from_array((shape, mask_flat)).ok()?;
            let mut session = enc.session.lock().ok()?;
            let outputs = if enc.has_types {
                session.run(ort::inputs![ids_t, mask_t, types_t]).ok()?
            } else {
                session.run(ort::inputs![ids_t, mask_t]).ok()?
            };
            let (_shape, data) = outputs[0].try_extract_tensor::<f32>().ok()?;
            for pos in 0..(end - start) {
                out[start + pos] = data.get(pos).cloned().unwrap_or(0.0);
            }
            start = end;
        }
        let mut final_out = vec![0f32; items.len()];
        for (pos, &orig) in order.iter().enumerate() {
            final_out[orig] = out[pos];
        }
        return Some(final_out);
    }
    let batch = items.len();
    let maxlen = items.iter().map(|(ids, _, _)| ids.len()).max().unwrap_or(1);
    let mut ids_flat: Vec<i64> = Vec::with_capacity(batch * maxlen);
    let mut types_flat: Vec<i64> = Vec::with_capacity(batch * maxlen);
    let mut mask_flat: Vec<i64> = Vec::with_capacity(batch * maxlen);
    for (ids, types, mask) in items.drain(..) {
        let pad = maxlen - ids.len();
        ids_flat.extend(ids.iter().cloned().chain(std::iter::repeat_n(0, pad)));
        types_flat.extend(types.iter().cloned().chain(std::iter::repeat_n(0, pad)));
        mask_flat.extend(mask.iter().cloned().chain(std::iter::repeat_n(0, pad)));
    }
    let shape = vec![batch, maxlen];
    let ids_t = Tensor::from_array((shape.clone(), ids_flat)).ok()?;
    let types_t = Tensor::from_array((shape.clone(), types_flat)).ok()?;
    let mask_t = Tensor::from_array((shape, mask_flat)).ok()?;
    // Honor the model's input signature in the non-chunked path exactly as
    // the chunked path does: RoBERTa/jina-style encoders have no
    // token_type_ids input and fail inference if one is passed.
    let mut session = enc.session.lock().ok()?;
    let outputs = if enc.has_types {
        session.run(ort::inputs![ids_t, mask_t, types_t]).ok()?
    } else {
        session.run(ort::inputs![ids_t, mask_t]).ok()?
    };
    let (_shape, data) = outputs[0].try_extract_tensor::<f32>().ok()?;
    let mut out = vec![0f32; batch];
    for (pos, &orig) in order.iter().enumerate() {
        out[orig] = data.get(pos).cloned().unwrap_or(0.0);
    }
    Some(out)
    }
    fn identity(&self) -> String {
        self.artifact_hash.clone()
    }

}

pub fn available() -> bool {
    if crate::models::reranker_override().is_some() {
        return true;
    }
    MODEL.get_or_init(load).is_some()
}

/// Status line for report certification, reusing the OnceLock.
pub fn status_summary() -> String {
    if let Some(backend) = crate::models::reranker_override() {
        return format!("reranker: active (override backend, identity {})", backend.identity());
    }
    let dir = model_dir();
    let weights = format!("{dir}/model-int8.onnx");
    if std::path::Path::new(&weights).exists() && available() {
        let digest = sha256_prefix(&weights);
        format!("reranker: active (model {dir}/model-int8.onnx int8-onnx, sha256 {digest})")
    } else {
        "reranker: absent".to_string()
    }
}

fn sha256_prefix(path: &str) -> String {
    use std::io::Read;
    let mut f = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(_) => return "unknown".to_string(),
    };
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return "unknown".to_string();
    }
    crate::citation::sha256_hex(&buf).chars().take(12).collect()
}

/// Fail-loud guard: refuse to run silently degraded when the operator
/// explicitly requires the neural reranker.
pub fn enforce_requirement(caller: &str) {
    if std::env::var("GANESH_REQUIRE_RERANKER").ok().as_deref() == Some("1") && !available() {
        eprintln!(
            "FATAL: GANESH_REQUIRE_RERANKER=1 but the reranker model failed to load from `{}` ({caller}). Refusing silent skip.",
            model_dir()
        );
        std::process::exit(2);
    }
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::Reranker as _;

    /// PR #229 review regression: identity() must certify the artifact THIS
    /// instance loaded from — hashing the process-default directory instead
    /// certifies the wrong weights for cascade stages loaded via
    /// load_reranker_from. Skips on no-model CI where the artifacts are absent.
    #[test]
    fn identity_reflects_loaded_artifact_not_process_default() {
        let default_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/reranker-model");
        let alt_dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/qa-verifier-model");
        if !std::path::Path::new(&format!("{default_dir}/model-int8.onnx")).exists()
            || !std::path::Path::new(&format!("{alt_dir}/model-int8.onnx")).exists()
        {
            return;
        }
        let a = load_reranker_from(default_dir).expect("default artifact loads");
        let b = load_reranker_from(alt_dir).expect("alternate artifact loads");
        assert_ne!(
            a.identity(),
            b.identity(),
            "two different valid artifacts must certify different identities"
        );
        assert_eq!(
            a.identity(),
            sha256_prefix(&format!("{default_dir}/model-int8.onnx")),
            "default-loaded instance certifies the default artifact"
        );
        assert_eq!(
            b.identity(),
            sha256_prefix(&format!("{alt_dir}/model-int8.onnx")),
            "explicitly-loaded instance must certify ITS artifact, not the process default"
        );
    }
    struct FrontOnlyReranker;
    impl crate::models::Reranker for FrontOnlyReranker {
        fn score_batch(&self, _question: &str, passages: &[String]) -> Option<Vec<f32>> {
            Some(passages.iter().map(|p| {
                if p.split_whitespace().count() <= 310 && p.contains("needle answer") { 10.0 } else { 0.0 }
            }).collect())
        }
        fn identity(&self) -> String { "front-only-test".into() }
    }

    #[test]
    fn long_passage_late_window_supplements_front_score() {
        let filler = "filler ".repeat(520);
        let long = format!("{} needle answer appears here", filler);
        assert!(long.split_whitespace().count() > 500);
        let backend = FrontOnlyReranker;
        let base = backend.score_batch("needle answer", std::slice::from_ref(&long)).unwrap()[0];
        assert_eq!(base, 0.0, "control: the front-only window must miss the answer");
        let merged = merge_late_window_scores(&backend, "needle answer", &[long]).unwrap();
        assert_eq!(merged[0], 10.0, "late overlapping window must promote the long passage");
    }

    #[test]
    fn short_passages_do_not_invoke_late_window_path() {
        let backend = FrontOnlyReranker;
        let passages = vec!["short needle answer".to_string()];
        assert_eq!(merge_late_window_scores(&backend, "needle", &passages).unwrap(), vec![10.0]);
    }

}
