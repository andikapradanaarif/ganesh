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
use std::sync::{Arc, Mutex, OnceLock};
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
    /// Output tensor name resolved at load time (first output unless the
    /// manifest names a tensor).
    output_tensor: String,
    /// Multi-logit score column (None = single-logit / last-column default).
    score_index: Option<usize>,
    /// Resolved portability manifest — exact legacy defaults when absent.
    manifest: crate::model_manifest::RerankerManifest,
    /// Passage token budget resolved ONCE at load time (explicit env override
    /// wins over the manifest default). Frozen into the instance so later
    /// environment edits cannot drift behavior away from the certified
    /// artifact identity.
    /// Passage token budget resolved once at load time (env override wins
    /// over the manifest value). Exposed for certification tests.
    pub effective_passage_tokens: usize,
    /// Whether the directory carried a mem_model.json AT LOAD TIME — captured
    /// immutably so status certification performs zero post-load disk reads
    /// and never drifts when files are moved or edited after startup.
    manifest_present: bool,
}

static PARALLEL_MODEL: OnceLock<Option<ParallelLocalReranker>> = OnceLock::new();

pub(crate) fn wide_precise_rerank_n() -> usize {
    mem_brand::env_var("WIDE_PRECISE_RERANK_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(12)
        .max(1)
}

/// Exact-model wide-retrieval reranker. It uses the same MiniLM weights and
/// scoring function but distributes independent batches across a few
/// single-threaded model sessions. This backend is reachable only through
/// `score_batch_wide`; frozen top_k = 3 retrieval continues to use the
/// one-session `score_batch` path unchanged.
struct ParallelLocalReranker {
    workers: Vec<Arc<LocalReranker>>,
}

fn cost_balanced_assignments(lengths: &[usize], score_n: usize, worker_count: usize) -> Vec<Vec<usize>> {
    let worker_count = worker_count.min(score_n).max(1);
    let mut order: Vec<usize> = (0..score_n).collect();
    order.sort_by_key(|&i| std::cmp::Reverse(lengths[i]));
    let mut batches: Vec<Vec<usize>> = vec![Vec::new(); worker_count];
    let mut max_lens = vec![0usize; worker_count];
    for i in order {
        let len = lengths[i];
        let mut best = 0usize;
        let mut best_cost = usize::MAX;
        for w in 0..worker_count {
            let new_len = batches[w].len() + 1;
            let new_max = max_lens[w].max(len);
            let cost = new_len.saturating_mul(new_max).saturating_mul(new_max);
            if cost < best_cost {
                best_cost = cost;
                best = w;
            }
        }
        max_lens[best] = max_lens[best].max(len);
        batches[best].push(i);
    }
    batches.retain(|batch| !batch.is_empty());
    batches
}

impl ParallelLocalReranker {
    /// Exact parallel scoring with no wide-cascade floor. Fact strings are
    /// short and capped by the caller, so every row receives a real MiniLM
    /// score; unlike passage retrieval there is no large unrescored tail
    /// whose deterministic backfill order must be preserved.
    fn score_batch_exact(&self, question: &str, passages: &[String]) -> Option<Vec<f32>> {
        if passages.is_empty() {
            return Some(Vec::new());
        }
        if passages.len() < 2 || self.workers.len() == 1 {
            return crate::models::Reranker::score_batch(self.workers.first()?.as_ref(), question, passages);
        }
        let worker_count = self.workers.len().min(passages.len()).max(1);
        let lengths: Vec<usize> = passages
            .iter()
            .map(|p| p.split_whitespace().count().min(384) + 32)
            .collect();
        let assignments = cost_balanced_assignments(&lengths, passages.len(), worker_count);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for (wi, chunk) in assignments.into_iter().enumerate() {
                let worker = Arc::clone(&self.workers[wi % worker_count]);
                handles.push((chunk.clone(), scope.spawn(move || {
                    let texts: Vec<String> = chunk.iter().map(|&i| passages[i].clone()).collect();
                    crate::models::Reranker::score_batch(worker.as_ref(), question, &texts)
                })));
            }
            let mut out = vec![f32::MIN; passages.len()];
            for (chunk, handle) in handles {
                let scores = handle.join().ok().flatten()?;
                if scores.len() != chunk.len() {
                    return None;
                }
                for (orig, score) in chunk.into_iter().zip(scores) {
                    out[orig] = score;
                }
            }
            Some(out)
        })
    }
}

fn load_parallel() -> Option<ParallelLocalReranker> {
    let n: usize = mem_brand::env_var("RERANK_WIDE_WORKERS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(8)
        .clamp(1, 8);
    if n == 1 {
        return None;
    }
    let dir = model_dir();
    let manifest = load_reranker_manifest_or_log(&dir)?;
    let external_files = verify_reranker_external_or_log(&dir, &manifest)?;
    let artifact_hash = artifact_hash_for_dir_with_external(&dir, &manifest, &external_files);
    let mut workers = Vec::new();
    let logical_threads = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(DEFAULT_THREADS);
    let worker_threads = (logical_threads / n).clamp(1, 2);
    for _ in 0..n {
        workers.push(Arc::new(load_reranker_session(&dir, worker_threads, manifest.clone(), artifact_hash.clone())?));
    }
    Some(ParallelLocalReranker { workers })
}

impl crate::models::Reranker for ParallelLocalReranker {
    fn score_batch(&self, question: &str, passages: &[String]) -> Option<Vec<f32>> {
        crate::models::Reranker::score_batch_traced(self, question, passages).map(|exec| exec.scores)
    }

    fn score_batch_traced(&self, question: &str, passages: &[String]) -> Option<crate::models::RerankExecution> {
        if passages.len() <= 8 || self.workers.len() == 1 {
            let scores = self.workers.first()?.score_batch(question, passages)?;
            let n = scores.len();
            return Some(crate::models::RerankExecution { scores, fast_pairs: 0, precise_pairs: n, backfill_rows: 0, wide_precise_window: None });
        }
        // Wide retrieval already has a deterministic lexical/dense RRF first
        // stage. Profiling showed precise MiniLM rescoring dominates wall time
        // linearly with pool width, so the wide path acts as a cascade: the
        // first-stage ordering admits a bounded precise set and the same
        // MiniLM model rescored those candidates exactly. Unrescored rows stay
        // in deterministic fusion order strictly below every precise score;
        // selection can still backfill breadth without synthetic rows ever
        // outranking model-scored evidence.
        let precise_n = wide_precise_rerank_n();
        let score_n = passages.len().min(precise_n);
        let worker_count = self.workers.len().min(score_n).max(1);
        let first = self.workers.first()?;
        let chunk_size = score_n.div_ceil(worker_count);
        let lengths = std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for start in (0..score_n).step_by(chunk_size) {
                let end = (start + chunk_size).min(score_n);
                let tokenizer = &first.tokenizer;
                let max_positions = first.max_positions;
                let pt = first.effective_passage_tokens;
                handles.push(scope.spawn(move || {
                    (start..end)
                        .map(|i| (i, encode_pair(tokenizer, max_positions, question, &passages[i], pt).0.len()))
                        .collect::<Vec<_>>()
                }));
            }
            let mut lengths = vec![0usize; score_n];
            for handle in handles {
                for (i, len) in handle.join().ok()? {
                    lengths[i] = len;
                }
            }
            Some(lengths)
        })?;
        let assignments = cost_balanced_assignments(&lengths, score_n, worker_count);
        std::thread::scope(|scope| {
            let mut handles = Vec::new();
            for (wi, chunk) in assignments.into_iter().enumerate() {
                let worker = Arc::clone(&self.workers[wi % worker_count]);
                handles.push((chunk.clone(), scope.spawn(move || {
                    let texts: Vec<String> = chunk.iter().map(|&i| passages[i].clone()).collect();
                    worker.score_batch(question, &texts)
                })));
            }
            let mut out = vec![f32::MIN; passages.len()];
            let mut min_scored = f32::INFINITY;
            for (chunk, handle) in handles {
                let scores = handle.join().ok().flatten()?;
                if scores.len() != chunk.len() {
                    return None;
                }
                for (orig, score) in chunk.into_iter().zip(scores) {
                    min_scored = min_scored.min(score);
                    out[orig] = score;
                }
            }
            if score_n < passages.len() {
                let temporal_boost: f32 = mem_brand::env_var("TEMPORAL_BOOST")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .unwrap_or(1.5);
                let floor = min_scored - 1.0 - temporal_boost.max(0.0);
                for (offset, val) in out.iter_mut().skip(score_n).enumerate() {
                    *val = floor - (offset + 1) as f32 * 1e-4;
                }
            }
            // Execution truth at the boundary: the first score_n rows carry
            // genuine MiniLM logits, the remainder is the synthetic floor —
            // and the precise-window certificate exists exactly when rows
            // were actually floored, never inferred from batch shape alone.
            Some(crate::models::RerankExecution {
                scores: out,
                fast_pairs: 0,
                precise_pairs: score_n,
                backfill_rows: passages.len() - score_n,
                wide_precise_window: (score_n < passages.len()).then_some(precise_n),
            })
        })
    }

    fn identity(&self) -> String {
        format!(
            "parallel-wide({}, workers={})",
            self.workers.first().map(|w| w.identity()).unwrap_or_default(),
            self.workers.len()
        )
    }
}

static MODEL: OnceLock<Option<LocalReranker>> = OnceLock::new();

/// The reranker batches the whole candidate pool in one padded forward
/// pass; larger batches favor more intra-op threads. Overridable for
/// calibration.
const DEFAULT_THREADS: usize = 6;

fn model_dir() -> String {
    mem_brand::env_var("RERANKER_MODEL_DIR")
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
    load_from_dir_with_threads(
        dir,
        mem_brand::env_var("ORT_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_THREADS),
    )
}

/// Artifact identity of one reranker directory: exactly the weights digest
/// when no mem_model.json exists (bit-identical certification of the legacy
/// artifact); the manifest bytes join the identity when present because
/// score extraction and sequence budgets change scoring behavior.
pub fn artifact_hash_for_dir(dir: &str, manifest: &crate::model_manifest::RerankerManifest) -> String {
    let weights_path = std::path::Path::new(dir).join(&manifest.weights_file);
    let external_files = if weights_path.is_file() {
        match crate::model_manifest::onnx_external_data_files(&weights_path) {
            Ok(ext) => ext,
            Err(_) => return "error".to_string(),
        }
    } else {
        Vec::new()
    };
    artifact_hash_for_dir_with_external(dir, manifest, &external_files)
}

fn artifact_hash_for_dir_with_external(
    dir: &str,
    manifest: &crate::model_manifest::RerankerManifest,
    external_files: &[String],
) -> String {
    let manifest_present = std::path::Path::new(&format!("{dir}/mem_model.json")).exists();
    let base = if manifest_present || !external_files.is_empty() {
        use sha2::Digest;
        let mut h = sha2::Sha256::new();
        let mut files = vec![
            "config.json".to_string(),
            "tokenizer.json".to_string(),
            manifest.weights_file.clone(),
        ];
        let external_set: std::collections::HashSet<String> = external_files.iter().cloned().collect();
        files.extend(external_files.iter().cloned());
        if manifest_present {
            files.push("mem_model.json".to_string());
        }
        let mut any = false;
        for name in &files {
            let path = std::path::Path::new(dir).join(name);
            if !path.is_file() {
                if external_set.contains(name) {
                    return "error".to_string();
                }
                continue;
            }
            any = true;
            h.update(name.as_bytes());
            if crate::model_manifest::stream_sha256_update(&mut h, &path).is_err() {
                return "error".to_string();
            }
        }
        if !any {
            "missing".to_string()
        } else {
            let bundle = format!("{:x}", h.finalize())[..12].to_string();
            if manifest_present {
                let manifest_digest = sha256_prefix(&format!("{dir}/mem_model.json"));
                format!("{bundle}+manifest-{manifest_digest}")
            } else {
                bundle
            }
        }
    } else {
        sha256_prefix(&format!("{dir}/{}", manifest.weights_file))
    };
    // Preprocessing is part of the behavioral contract: the loader strips
    // baked-in tokenizer padding/truncation, so a directory whose
    // tokenizer.json DECLARES such defaults encodes pairs differently than
    // the artifact claims — and differently than the pre-strip
    // implementation did. Version that stripping into the identity ONLY when
    // the artifact carries baked-in defaults; frozen null/null tokenizers
    // add nothing, keeping the certified baseline hash bit-identical.
    let tok_path = std::path::Path::new(dir).join("tokenizer.json");
    let strip_tag = if tok_path.is_file() {
        match crate::embed::tokenizer_has_baked_in_defaults(&tok_path) {
            Ok(true) => "+tokstrip1",
            Ok(false) => "",
            Err(_) => return "error".to_string(),
        }
    } else {
        ""
    };
    let base = format!("{base}{strip_tag}");
    // The passage-token budget changes scoring inputs, so an explicit env
    // override must change the certified identity even without a manifest;
    // when the manifest is present the effective budget is part of the
    // behavioral contract either way. Absent-manifest + unset-env adds
    // nothing — bit-identical legacy artifact identity.
    let env_set = mem_brand::env_var("RERANK_PASSAGE_TOKENS").is_ok();
    if manifest_present || env_set {
        let effective = mem_brand::env_var("RERANK_PASSAGE_TOKENS")
            .ok()
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(manifest.passage_tokens);
        format!("{base}+pt{effective}")
    } else {
        base
    }
}

fn load_reranker_manifest_or_log(dir: &str) -> Option<crate::model_manifest::RerankerManifest> {
    match crate::model_manifest::load_reranker_manifest(dir) {
        Ok(m) => Some(m.unwrap_or_default()),
        Err(e) => {
            eprintln!("reranker manifest invalid — refusing to load model: {e}");
            None
        }
    }
}

fn verify_reranker_external_or_log(dir: &str, manifest: &crate::model_manifest::RerankerManifest) -> Option<Vec<String>> {
    if !std::path::Path::new(dir).join(&manifest.weights_file).is_file() {
        return Some(Vec::new());
    }
    match crate::model_manifest::verify_external_data_files(dir, &manifest.weights_file) {
        Ok(ext) => Some(ext),
        Err(e) => {
            eprintln!("reranker external data invalid — refusing to load model: {e}");
            None
        }
    }
}

fn load_reranker_session(
    dir: &str,
    threads: usize,
    manifest: crate::model_manifest::RerankerManifest,
    artifact_hash: String,
) -> Option<LocalReranker> {
    // Strip baked-in tokenizer.json padding/truncation for the same reason
    // as embed.rs: candidate rerankers (e.g. ettin max_length 7999) must be
    // controlled strictly by encode_pair and config.json
    // max_position_embeddings, never by artifact-level inference defaults.
    // Frozen baseline tokenizer is None/None — bit-identical.
    let tokenizer = crate::embed::load_tokenizer_stripped(&format!("{dir}/tokenizer.json"))?;
    let weights = format!("{dir}/{}", manifest.weights_file);
    if !std::path::Path::new(&weights).exists() {
        return None;
    }
    let session = Session::builder().ok()?
        .with_optimization_level(GraphOptimizationLevel::Level3).ok()?
        .with_intra_threads(threads).ok()?
        .commit_from_file(weights).ok()?;
    let has_types = crate::embed::validate_onnx_inputs(&session, "reranker")?;
    // Model positional capacity: ms-marco MiniLM families cap at 512 while
    // long-context rerankers (jina-turbo, 8192) accept far longer sequences.
    // The sequence cap honors the model ceiling so raising the passage-token
    // budget cannot silently push positions beyond the embedding table. A
    // manifest max_seq_len tightens the ceiling further (never widens beyond
    // the positional table — the loader already caps it there).
    let config_positions: usize = std::fs::read_to_string(format!("{dir}/config.json"))
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|v| v["max_position_embeddings"].as_u64())
        .map(|n| n as usize)
        .unwrap_or(512);
    let max_positions = manifest.max_seq_len.map(|cap| cap.min(config_positions)).unwrap_or(config_positions);
    let output_tensor = match &manifest.output_name {
        Some(name) => {
            if !session.outputs.iter().any(|o| &o.name == name) {
                eprintln!("reranker manifest output_name {name:?} not present in model outputs — refusing to load");
                return None;
            }
            name.clone()
        }
        None => session.outputs.first().map(|o| o.name.clone())?,
    };
    let score_index = manifest.score_index;
    // The passage-token budget is resolved ONCE here: an explicit positive
    // env override wins over the manifest, and the result is frozen into
    // the instance so later environment edits cannot drift scoring behavior
    // away from the certified artifact identity.
    let effective_passage_tokens = mem_brand::env_var("RERANK_PASSAGE_TOKENS")
        .ok()
        .and_then(|v| v.parse::<usize>().ok())
        .filter(|&n| n > 0)
        .unwrap_or(manifest.passage_tokens);
    let manifest_present = std::path::Path::new(&format!("{dir}/mem_model.json")).exists();
    let instance = LocalReranker { session: Mutex::new(session), tokenizer, has_types, max_positions, artifact_hash, output_tensor, score_index, manifest, effective_passage_tokens, manifest_present };
    // Load-time compatibility proof: a two-row inference smoke test over
    // distinct-length passages must yield a rank-1 or rank-2 score tensor
    // (rank >= 3 is a token-level encoder masquerading as a cross-encoder),
    // exact cardinality, in-bounds score_index, and finite scores. Failure
    // is loud on stderr and fails the load.
    if let Err(reason) = instance.smoke_test() {
        eprintln!("reranker smoke test failed — refusing to load: {reason}");
        return None;
    }
    Some(instance)
}

fn load_from_dir_with_threads(dir: &str, threads: usize) -> Option<LocalReranker> {
    let manifest = load_reranker_manifest_or_log(dir)?;
    let external_files = verify_reranker_external_or_log(dir, &manifest)?;
    // Artifact identity: exactly the weights digest when no mem_model.json
    // exists (bit-identical certification of the legacy artifact); the
    // manifest bytes join the identity when present because score extraction
    // and sequence budgets change scoring behavior.
    let artifact_hash = artifact_hash_for_dir_with_external(dir, &manifest, &external_files);
    load_reranker_session(dir, threads, manifest, artifact_hash)
}

impl LocalReranker {
    /// Multi-batch-size inference smoke test: proves at load time that the
    /// graph is a cross-encoder producing one finite score per row for BOTH
    /// a 1-row and a 2-row batch — never a token-level encoder (rank >= 3)
    /// masquerading as a reranker, never a fixed-shape static export (a
    /// hard-coded `[1, 2]` output batch dimension fails the 2-row cardinality
    /// check instantly), never a width/score_index mismatch discovered
    /// mid-query. Both batches decode through the one strict decoder.
    fn smoke_test(&self) -> Result<(), String> {
        self.probe_batch(&["short".to_string()]).map_err(|e| format!("1-row: {e}"))?;
        self.probe_batch(&["short".to_string(), "a slightly longer second probe passage".to_string()]).map_err(|e| format!("2-row: {e}"))?;
        Ok(())
    }

    /// One inference probe over `passages`, asserting the strict output
    /// contract: rank 1 or 2, exact batch cardinality, exact payload length,
    /// in-bounds score_index, finite scores — all enforced inside
    /// `decode_reranker_output`.
    fn probe_batch(&self, passages: &[String]) -> Result<Vec<f32>, String> {
        let items: Vec<(Vec<i64>, Vec<i64>, Vec<i64>)> = passages
            .iter()
            .map(|p| encode_pair(&self.tokenizer, self.max_positions, "probe", p, self.effective_passage_tokens))
            .collect();
        if items.iter().any(|(ids, _, _)| ids.is_empty()) {
            return Err("tokenizer produced empty encoding".to_string());
        }
        let batch = items.len();
        let maxlen = items.iter().map(|(ids, _, _)| ids.len()).max().unwrap_or(1);
        let mut ids_flat: Vec<i64> = Vec::with_capacity(batch * maxlen);
        let mut types_flat: Vec<i64> = Vec::with_capacity(batch * maxlen);
        let mut mask_flat: Vec<i64> = Vec::with_capacity(batch * maxlen);
        for (ids, types, mask) in items.iter() {
            let pad = maxlen - ids.len();
            ids_flat.extend(ids.iter().cloned().chain(std::iter::repeat_n(0, pad)));
            types_flat.extend(types.iter().cloned().chain(std::iter::repeat_n(0, pad)));
            mask_flat.extend(mask.iter().cloned().chain(std::iter::repeat_n(0, pad)));
        }
        let shape = vec![batch, maxlen];
        let ids_t = Tensor::from_array((shape.clone(), ids_flat)).map_err(|e| format!("tensor: {e}"))?;
        let types_t = Tensor::from_array((shape.clone(), types_flat)).map_err(|e| format!("tensor: {e}"))?;
        let mask_t = Tensor::from_array((shape, mask_flat)).map_err(|e| format!("tensor: {e}"))?;
        let mut session = self.session.lock().map_err(|e| format!("lock: {e}"))?;
        let outputs = if self.has_types {
            session.run(ort::inputs!["input_ids" => ids_t, "attention_mask" => mask_t, "token_type_ids" => types_t]).map_err(|e| format!("inference: {e}"))?
        } else {
            session.run(ort::inputs!["input_ids" => ids_t, "attention_mask" => mask_t]).map_err(|e| format!("inference: {e}"))?
        };
        let output = outputs.get(self.output_tensor.as_str()).ok_or_else(|| format!("output tensor {:?} missing", self.output_tensor))?;
        let (shape, data) = output.try_extract_tensor::<f32>().map_err(|e| format!("extract: {e}"))?;
        let shape_usize: Vec<usize> = shape.iter().map(|d| *d as usize).collect();
        crate::model_manifest::decode_reranker_output(&shape_usize, data, batch, self.score_index)
            .ok_or_else(|| format!("output shape {shape_usize:?} violates the cross-encoder contract for batch {batch} (rank/static-shape/cardinality/payload/score_index/finiteness)"))
    }
}

fn encode_pair(tok: &Tokenizer, max_positions: usize, question: &str, passage: &str, manifest_pt: usize) -> (Vec<i64>, Vec<i64>, Vec<i64>) {
    let q_trunc: String = question.split_whitespace().take(64).collect::<Vec<_>>().join(" ");
    // Passage truncation is env-parameterized: longer-context rerankers
    // (jina-reranker-v1-turbo-en handles 1024+ tokens) can ingest whole
    // passages instead of clipping at 384 words. The env override wins over
    // the manifest default; neither present means the legacy 384.
    // The budget arrives already resolved at load time (env override applied
    // there exactly once) — per-call env reads would let mid-process edits
    // drift scoring away from the certified artifact identity.
    let p_take: usize = manifest_pt;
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

#[cfg(test)]
fn merge_late_window_scores(
    backend: &dyn crate::models::Reranker,
    question: &str,
    passages: &[String],
) -> Option<Vec<f32>> {
    merge_late_window_scores_traced(backend, question, passages).map(|exec| exec.scores)
}

fn merge_late_window_scores_traced(
    backend: &dyn crate::models::Reranker,
    question: &str,
    passages: &[String],
) -> Option<crate::models::RerankExecution> {
    merge_late_window_scores_cap(backend, question, passages, None)
}

fn merge_late_window_scores_cap(
    backend: &dyn crate::models::Reranker,
    question: &str,
    passages: &[String],
    late_window_cap: Option<usize>,
) -> Option<crate::models::RerankExecution> {
    crate::profiling::record_rerank_batch(passages.len());
    // First score the exact original batch. Short passages therefore retain
    // bit-identical batch composition, padding and backend behavior; long
    // passages retain the frozen front-truncated baseline score as window 0.
    let base_timer = crate::profiling::timer(crate::profiling::Stage::RerankBase);
    let mut exec = backend.score_batch_traced(question, passages)?;
    drop(base_timer);
    // Execution-truth counters: the backend reports how many pairs were
    // genuinely inferred per stage and how many rows are synthetic backfill.
    crate::profiling::record_rerank_execution(exec.fast_pairs, exec.precise_pairs, 0, exec.backfill_rows);
    let late_timer = crate::profiling::timer(crate::profiling::Stage::RerankLateWindow);
    let out = &mut exec.scores;
    let mut late_passages = Vec::new();
    let mut late_positions = Vec::new();
    for (idx, passage) in passages.iter().enumerate() {
        if late_window_cap.is_some_and(|cap| idx >= cap) {
            continue;
        }
        if passage.split_whitespace().count() > 300 {
            crate::profiling::record_rerank_long_passage();
        }
        if let Some(window) = best_late_window(question, passage) {
            crate::profiling::record_rerank_late_window();
            late_positions.push(idx);
            late_passages.push(window);
        }
    }
    if let Some(cap) = late_window_cap {
        let mut base_order: Vec<usize> = (0..out.len()).collect();
        base_order.sort_by(|&a, &b| out[b].total_cmp(&out[a]).then(a.cmp(&b)));
        let allowed: std::collections::HashSet<usize> = base_order.into_iter().take(cap).collect();
        let mut kept_positions = Vec::new();
        let mut kept_passages = Vec::new();
        for (pos, window) in late_positions.into_iter().zip(late_passages) {
            if allowed.contains(&pos) {
                kept_positions.push(pos);
                kept_passages.push(window);
            }
        }
        late_positions = kept_positions;
        late_passages = kept_passages;
    }
    if late_passages.is_empty() {
        return Some(exec);
    }
    // Long-passage windows are a trailing micro-batch, never mixed into the
    // original short-passage batch where padding composition could perturb
    // frozen INT8 scores. The micro-batch is traced like any other execution:
    // every pair it genuinely infers lands in the orthogonal model counters
    // (fast/precise — and therefore scored) exactly once, while the SAME
    // count is tracked in `rerank_late_window_pairs` as the late-window
    // subset. Zero double counting, zero invisible inference.
    let late_exec = backend.score_batch_traced(question, &late_passages)?;
    crate::profiling::record_rerank_execution(
        late_exec.fast_pairs,
        late_exec.precise_pairs,
        late_exec.fast_pairs + late_exec.precise_pairs,
        late_exec.backfill_rows,
    );
    for (pos, score) in late_positions.into_iter().zip(late_exec.scores) {
        if score > out[pos] {
            out[pos] = score;
        }
    }
    drop(late_timer);
    Some(exec)
}

/// Score a batch of (question, passage) pairs sharing one question in a
/// single padded forward pass. None when the model is unavailable.
pub fn score_batch(question: &str, passages: &[String]) -> Option<Vec<f32>> {
    score_batch_traced(question, passages).map(|exec| exec.scores)
}

/// Crate-internal traced twin of `score_batch`: identical scoring, plus the
/// execution metadata the funnel certifies.
pub(crate) fn score_batch_traced(question: &str, passages: &[String]) -> Option<crate::models::RerankExecution> {
    if let Some(backend) = crate::models::reranker_override() {
        return merge_late_window_scores_traced(backend.as_ref(), question, passages);
    }
    merge_late_window_scores_traced(MODEL.get_or_init(load).as_ref()?, question, passages)
}

/// Initialize the wide backend outside a measured query path. Server startup
/// uses this when requested so per-question benchmark latency measures
/// retrieval, not lazy construction of the worker sessions.
pub fn prewarm_wide() {
    if crate::models::reranker_override().is_none() {
        let _ = PARALLEL_MODEL.get_or_init(load_parallel);
    }
}

/// Wide-retrieval scoring entry point. It is intentionally separate from
/// `score_batch` so the frozen top_k = 3 path cannot accidentally acquire
/// parallel scheduling or any future wide-pool latency heuristic.
pub fn score_batch_wide(question: &str, passages: &[String]) -> Option<Vec<f32>> {
    score_batch_wide_traced(question, passages).map(|exec| exec.scores)
}

/// Crate-internal traced twin of `score_batch_wide`: the wide cascade's
/// precise window and backfill split arrive as execution metadata rather
/// than being inferred from batch shape downstream.
pub(crate) fn score_batch_wide_traced(question: &str, passages: &[String]) -> Option<crate::models::RerankExecution> {
    if let Some(backend) = crate::models::reranker_override() {
        return merge_late_window_scores_traced(backend.as_ref(), question, passages);
    }
    if passages.len() > 8 {
        if let Some(backend) = PARALLEL_MODEL.get_or_init(load_parallel).as_ref() {
            return merge_late_window_scores_cap(backend, question, passages, Some(wide_precise_rerank_n()));
        }
    }
    score_batch_traced(question, passages)
}

/// Small-batch exact parallel scoring for adaptive bridge rescoring: fans
/// out across the prewarmed wide workers whenever they exist (2-8 passages
/// would otherwise serialize on one session at ~150ms each), falling back
/// to the single-session exact scorer. Never used by any frozen path —
/// narrow and legacy reads keep their exact historical batch composition.
pub fn score_batch_parallel_small(question: &str, passages: &[String]) -> Option<Vec<f32>> {
    score_batch_parallel_small_traced(question, passages).map(|exec| exec.scores)
}

/// Crate-internal traced twin of `score_batch_parallel_small`: exact scoring
/// always reports every row as precisely inferred — there is no cascade
/// truncation on this path, so the window certificate is always absent.
pub(crate) fn score_batch_parallel_small_traced(question: &str, passages: &[String]) -> Option<crate::models::RerankExecution> {
    if passages.is_empty() {
        return Some(crate::models::RerankExecution::default());
    }
    // H7: the adaptive path must preserve the exact same late-window rescue
    // semantics as the legacy pipeline — a long passage whose answer sits
    // in the trailing window receives the identical merged score in both,
    // or adaptive and legacy rankings diverge on the same evidence.
    if let Some(backend) = crate::models::reranker_override() {
        return merge_late_window_scores_traced(backend.as_ref(), question, passages);
    }
    if passages.len() >= 2 {
        if let Some(backend) = PARALLEL_MODEL.get_or_init(load_parallel).as_ref() {
            return merge_late_window_scores_traced(&ExactParallelAdapter(backend), question, passages);
        }
    }
    merge_late_window_scores_traced(MODEL.get_or_init(load).as_ref()?, question, passages)
}

/// H7 adapter: `merge_late_window_scores` drives its backend through the
/// `models::Reranker` trait, but this callsite needs EXACT parallel scoring
/// (`score_batch_exact`) rather than the wide-cascade `Reranker for
/// ParallelLocalReranker` implementation. The tiny wrapper delegates the
/// trait method to the exact scorer so late-window merging composes.
struct ExactParallelAdapter<'a>(&'a ParallelLocalReranker);

impl crate::models::Reranker for ExactParallelAdapter<'_> {
    fn score_batch(&self, question: &str, passages: &[String]) -> Option<Vec<f32>> {
        self.0.score_batch_exact(question, passages)
    }

    fn identity(&self) -> String {
        crate::models::Reranker::identity(self.0)
    }
}

/// Exact fact-reranking entry point. Fact strings are already short, so this
/// path performs no front-window/late-window rescue and no wide precision
/// truncation: every supplied row (the caller caps the shortlist at 20) gets
/// a genuine cross-encoder score. When the parallel workers are available it
/// reuses their prewarmed sessions; the frozen passage `score_batch` path is
/// untouched.
pub fn score_batch_facts(question: &str, passages: &[String]) -> Option<Vec<f32>> {
    if let Some(backend) = crate::models::reranker_override() {
        return backend.score_batch(question, passages);
    }
    if passages.len() <= 10 {
        return crate::models::Reranker::score_batch(MODEL.get_or_init(load).as_ref()?, question, passages);
    }
    if let Some(backend) = PARALLEL_MODEL.get_or_init(load_parallel).as_ref() {
        if let Some(scores) = backend.score_batch_exact(question, passages) {
            return Some(scores);
        }
    }
    crate::models::Reranker::score_batch(MODEL.get_or_init(load).as_ref()?, question, passages)
}

impl crate::models::Reranker for LocalReranker {
    fn score_batch(&self, question: &str, passages: &[String]) -> Option<Vec<f32>> {
    let enc = self;
    if passages.is_empty() {
        return Some(Vec::new());
    }
    let mut items: Vec<(Vec<i64>, Vec<i64>, Vec<i64>)> = passages
        .iter()
        .map(|p| encode_pair(&enc.tokenizer, enc.max_positions, question, p, enc.effective_passage_tokens))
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
                session.run(ort::inputs!["input_ids" => ids_t, "attention_mask" => mask_t, "token_type_ids" => types_t]).ok()?
            } else {
                session.run(ort::inputs!["input_ids" => ids_t, "attention_mask" => mask_t]).ok()?
            };
            let (shape, data) = outputs.get(enc.output_tensor.as_str())?.try_extract_tensor::<f32>().ok()?;
            // The ONE strict decoder: exact batch cardinality, exact payload
            // length, rank 1/2 only, in-bounds score column, finite scores —
            // no unwrap_or(0.0) shortcut can ever fabricate a missing row.
            // For the well-formed legacy model this is bit-identical to the
            // old positional read (the payload always satisfies the contract).
            let row_count = end - start;
            let shape_usize: Vec<usize> = shape.iter().map(|d| *d as usize).collect();
            let scores = crate::model_manifest::decode_reranker_output(&shape_usize, data, row_count, enc.score_index)?;
            for (pos, score) in scores.into_iter().enumerate() {
                out[start + pos] = score;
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
        session.run(ort::inputs!["input_ids" => ids_t, "attention_mask" => mask_t, "token_type_ids" => types_t]).ok()?
    } else {
        session.run(ort::inputs!["input_ids" => ids_t, "attention_mask" => mask_t]).ok()?
    };
    let (shape, data) = outputs.get(enc.output_tensor.as_str())?.try_extract_tensor::<f32>().ok()?;
    // The ONE strict decoder — bit-identical to the legacy positional read
    // for the well-formed frozen model, and incapable of fabricating rows
    // from missing or malformed payloads.
    let shape_usize: Vec<usize> = shape.iter().map(|d| *d as usize).collect();
    let scores = crate::model_manifest::decode_reranker_output(&shape_usize, data, batch, enc.score_index)?;
    let mut out = vec![0f32; batch];
    for (&orig, score) in order.iter().zip(scores) {
        out[orig] = score;
    }
    Some(out)
    }
    fn identity(&self) -> String {
        self.artifact_hash.clone()
    }

}

/// Identity of the ACTIVE reranker — the override backend when one is
/// installed, otherwise the loaded instance's artifact hash computed once at
/// load time. Zero post-load disk reads: editing mem_model.json or moving
/// weights after startup can never drift the certified identity away from
/// the model actually in memory.
pub fn model_hash() -> String {
    if let Some(backend) = crate::models::reranker_override() {
        return backend.identity();
    }
    if let Some(r) = MODEL.get_or_init(load).as_ref() {
        return r.artifact_hash.clone();
    }
    static UNAVAILABLE_HASH: OnceLock<String> = OnceLock::new();
    UNAVAILABLE_HASH.get_or_init(|| "unavailable".to_string()).clone()
}

/// Manifest parameters of the active local reranker as a JSON summary,
/// sourced immutably from the loaded instance: `effective_passage_tokens`
/// reflects the load-time env override resolution, so certification observes
/// the budget actually driving scoring rather than re-reading the directory.
pub fn active_manifest_params() -> serde_json::Value {
    if crate::models::reranker_override().is_some() {
        return serde_json::json!({"present": false, "backend": "override"});
    }
    let Some(r) = MODEL.get_or_init(load).as_ref() else {
        return serde_json::json!({"present": false, "backend": "unavailable"});
    };
    let m = &r.manifest;
    serde_json::json!({
        "present": r.manifest_present,
        "weights_file": m.weights_file,
        "max_seq_len": m.max_seq_len,
        "passage_tokens": m.passage_tokens,
        "effective_passage_tokens": r.effective_passage_tokens,
        "output_name": m.output_name,
        "score_index": m.score_index,
    })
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
    // Single source of truth: the loaded instance carries the artifact
    // identity and resolved manifest captured at load time — re-reading the
    // directory after startup would drift if mem_model.json is edited on
    // disk, and re-hashing the weights wastes disk IO on every report.
    let dir = model_dir();
    let Some(r) = MODEL.get_or_init(load).as_ref() else {
        return "reranker: absent".to_string();
    };
    // Zero post-load disk reads: manifest presence was captured immutably at
    // load time, so moving/editing files after startup cannot drift the
    // certified status away from the model actually in memory.
    let weights = format!("{dir}/{}", r.manifest.weights_file);
    if r.manifest_present {
        let m = &r.manifest;
        format!(
            "reranker: active (model {weights} int8-onnx, artifact {}, mem_model.json(max_seq_len={:?}, passage_tokens={}, score_index={:?}))",
            r.artifact_hash, m.max_seq_len, r.effective_passage_tokens, m.score_index
        )
    } else {
        // Legacy byte format preserved exactly — frozen reports embed it
        // verbatim. The artifact hash IS the weights sha256 in this
        // configuration by construction.
        format!("reranker: active (model {dir}/model-int8.onnx int8-onnx, sha256 {})", r.artifact_hash)
    }
}

/// Manifest-aware status line for one reranker directory. When mem_model.json
/// is ABSENT the exact legacy string is byte-preserved — frozen reports embed
/// it verbatim. When PRESENT and the reranker loads, certification switches
/// to the artifact identity (weights + manifest digests) plus the effective
/// manifest parameters, so custom weights filenames and manifest edits are
/// visible in reports and qcache model_identities. Exposed for isolated-dir
/// integration tests; production certification uses the process directory.
pub fn status_summary_for_dir(dir: &str) -> String {
    let manifest = crate::model_manifest::load_reranker_manifest(dir).ok().flatten();
    let weights_file = manifest.as_ref().map(|m| m.weights_file.clone()).unwrap_or_else(|| "model-int8.onnx".to_string());
    let weights = format!("{dir}/{weights_file}");
    if !std::path::Path::new(&weights).exists() {
        return "reranker: absent".to_string();
    }
    let loaded = if dir == model_dir() {
        available()
    } else {
        load_from_dir_with_threads(dir, 1).is_some()
    };
    if !loaded {
        return "reranker: absent".to_string();
    }
    match manifest {
        Some(m) => {
            let artifact = artifact_hash_for_dir(dir, &m);
            format!(
                "reranker: active (model {weights} int8-onnx, artifact {artifact}, mem_model.json(max_seq_len={:?}, passage_tokens={}, score_index={:?}))",
                m.max_seq_len, m.passage_tokens, m.score_index
            )
        }
        None => {
            let digest = sha256_prefix(&weights);
            format!("reranker: active (model {dir}/model-int8.onnx int8-onnx, sha256 {digest})")
        }
    }
}

fn sha256_prefix(path: &str) -> String {
    match crate::model_manifest::stream_sha256_file_with_len(std::path::Path::new(path)) {
        Ok((_, hex)) => hex[..12].to_string(),
        Err(_) => "unknown".to_string(),
    }
}

/// Fail-loud guard: refuse to run silently degraded when the operator
/// explicitly requires the neural reranker.
pub fn enforce_requirement(caller: &str) {
    if mem_brand::env_var("REQUIRE_RERANKER").ok().as_deref() == Some("1") && !available() {
        eprintln!(
            "FATAL: MEM_REQUIRE_RERANKER=1 but the reranker model failed to load from `{}` ({caller}). Refusing silent skip.",
            model_dir()
        );
        std::process::exit(2);
    }
}


#[cfg(test)]
mod tests {
    /// F1: baked-in tokenizer padding/truncation versions the reranker
    /// artifact identity (the loader strips them, so scoring inputs differ
    /// from the artifact declaration and from pre-strip behavior), while
    /// null/null tokenizers keep the exact legacy hash.
    fn write_synthetic_reranker_dir(dir: &std::path::Path, tokenizer_json: &str) {
        std::fs::create_dir_all(dir).expect("mkdir");
        std::fs::write(dir.join("config.json"), br#"{"architectures":["BertForSequenceClassification"]}"#).expect("config");
        // Minimal valid ONNX ModelProto (empty GraphProto) so the external-data
        // scanner validates cleanly.
        std::fs::write(dir.join("model-int8.onnx"), b"\x3a\x00").expect("weights");
        assert!(dir.join("model-int8.onnx").is_file(), "synthetic weights must actually be written");
        std::fs::write(dir.join("tokenizer.json"), tokenizer_json).expect("tokenizer");
    }

    const TOK_NULL: &str = r#"{"padding":null,"truncation":null,"version":"1.0"}"#;
    const TOK_BAKED: &str = r#"{"padding":{"strategy":{"Fixed":128},"direction":"Right","pad_to_multiple_of":null,"pad_id":0,"pad_type_id":0,"pad_token":"[PAD]"},"truncation":{"direction":"Right","max_length":7999,"strategy":"LongestFirst","stride":0},"version":"1.0"}"#;

    #[test]
    fn baked_in_tokenizer_defaults_change_artifact_hash() {
        let base = std::env::temp_dir().join(format!("mem-f1-rerankhash-{}", std::process::id()));
        let dir_null = base.join("null");
        let dir_baked = base.join("baked");
        write_synthetic_reranker_dir(&dir_null, TOK_NULL);
        write_synthetic_reranker_dir(&dir_baked, TOK_BAKED);
        let manifest = crate::model_manifest::RerankerManifest::default();
        let h_null = super::artifact_hash_for_dir(dir_null.to_str().expect("utf8"), &manifest);
        let h_baked = super::artifact_hash_for_dir(dir_baked.to_str().expect("utf8"), &manifest);
        assert_ne!(h_null, h_baked, "baked-in preprocessing defaults must change the certified reranker identity");
        assert!(!h_null.contains("tokstrip"), "null/null tokenizer must not acquire the strip tag");
        assert!(h_baked.contains("tokstrip"), "baked-in defaults must acquire the strip tag");
        assert_ne!(h_null, "error");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn malformed_reranker_tokenizer_json_fails_hash_closed() {
        let base = std::env::temp_dir().join(format!("mem-f1-rerankbad-{}", std::process::id()));
        write_synthetic_reranker_dir(&base, "not json");
        let manifest = crate::model_manifest::RerankerManifest::default();
        assert_eq!(super::artifact_hash_for_dir(base.to_str().expect("utf8"), &manifest), "error");
        let _ = std::fs::remove_dir_all(&base);
    }

    /// F1: the frozen certified baseline reranker carries a null/null
    /// tokenizer, so its identity stays bit-identical. Requires the
    /// gitignored weights; skips when absent (CI checkouts).
    #[test]
    fn frozen_baseline_reranker_hash_unchanged() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/reranker-model");
        if !std::path::Path::new(&format!("{dir}/model-int8.onnx")).is_file() {
            eprintln!("reranker weights absent in this checkout — skipping exact-hash assertion");
            return;
        }
        let manifest = crate::model_manifest::RerankerManifest::default();
        assert_eq!(super::artifact_hash_for_dir(dir, &manifest), "c5551b3e4463", "frozen baseline reranker identity must stay bit-identical");
    }

    /// E1 regression: the reranker loader shares the stripped-tokenizer
    /// helper, so pair encoding is controlled by encode_pair and
    /// max_position_embeddings rather than baked-in artifact truncation.
    #[test]
    fn stripped_tokenizer_pair_encoding_not_truncated_by_artifact() {
        // NOTE: the embedder fixture tokenizer is the only tokenizer.json
        // committed to the repo (the reranker fixture directory is fully
        // gitignored, so CI checkouts lack it). It is a real BERT WordPiece
        // vocab with [PAD]/[CLS]/[SEP], which is all this length-behavior
        // test needs — the assertion targets encode_pair length control,
        // not reranker-specific vocabulary.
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
        let dir = std::env::temp_dir().join(format!("mem-e1-tokpair-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("tempdir");
        let path = dir.join("tokenizer.json");
        std::fs::write(&path, serde_json::to_string(&spec).expect("serialize")).expect("write");

        let baked = tokenizers::Tokenizer::from_file(&path).expect("baked");
        let long_passage: String = (0..300).map(|i| format!("passageword{i}")).collect::<Vec<_>>().join(" ");
        let probe = format!("question words here {long_passage}");
        assert_eq!(baked.encode(probe.as_str(), true).expect("enc").get_ids().len(), 128, "control: baked artifact truncates the pair to 128");

        let stripped = crate::embed::load_tokenizer_stripped(path.to_str().expect("utf8")).expect("stripped");
        let (ids, types, mask) = encode_pair(&stripped, 512, "question words here", long_passage.as_str(), 512);
        assert!(ids.len() > 250, "encode_pair must retain long passages up to the positional cap, got {}", ids.len());
        assert_eq!(ids.len(), types.len());
        assert_eq!(ids.len(), mask.len());
        let _ = std::fs::remove_dir_all(&dir);
    }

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

    /// F5: execution-truth counters at the merge boundary — a two-stage
    /// cascade scoring 20 passages with stage2_top_n = 4 must account 20 fast
    /// pairs, 4 precise pairs, 24 total inference pairs and 16 synthetic
    /// backfill rows; a stage-1 failure degrades to precise-only scoring with
    /// zero fast pairs and zero backfill.
    struct PositionalMock {
        fail: bool,
    }
    impl crate::models::Reranker for PositionalMock {
        fn score_batch(&self, _q: &str, passages: &[String]) -> Option<Vec<f32>> {
            if self.fail {
                return None;
            }
            Some((0..passages.len()).map(|i| 10.0 - i as f32 * 0.1).collect())
        }
        fn identity(&self) -> String {
            "positional-mock".into()
        }
    }

    #[test]
    fn cascade_execution_counters_at_merge_boundary() {
        use crate::cascade::CascadeReranker;
        crate::profiling::set_enabled(true);
        crate::profiling::reset();
        let passages: Vec<String> = (0..20).map(|i| format!("short neutral passage number {i}")).collect();
        let cascade = CascadeReranker::new(
            std::sync::Arc::new(PositionalMock { fail: false }),
            std::sync::Arc::new(PositionalMock { fail: false }),
            4,
        );
        let exec = merge_late_window_scores_cap(&cascade, "q", &passages, None).expect("cascade scored");
        assert_eq!(exec.scores.len(), 20);
        assert_eq!(exec.fast_pairs, 20);
        assert_eq!(exec.precise_pairs, 4);
        assert_eq!(exec.backfill_rows, 16);
        assert_eq!(exec.wide_precise_window, None);
        let snap = crate::profiling::snapshot();
        assert_eq!(snap.rerank_fast_pairs, 20, "stage 1 scored the full pool cheaply");
        assert_eq!(snap.rerank_precise_pairs, 4, "stage 2 rescored only the top rows");
        assert_eq!(snap.rerank_backfill_rows, 16, "the remainder is synthetic floor");
        assert_eq!(snap.rerank_scored_pairs, 24, "total inference pairs = fast + precise");
        // Stage-1 failure fallback: precise-only, no fast pairs, no backfill.
        crate::profiling::reset();
        let fallback = CascadeReranker::new(
            std::sync::Arc::new(PositionalMock { fail: true }),
            std::sync::Arc::new(PositionalMock { fail: false }),
            4,
        );
        let exec2 = merge_late_window_scores_cap(&fallback, "q", &passages, None).expect("fallback scored");
        assert_eq!(exec2.fast_pairs, 0);
        assert_eq!(exec2.precise_pairs, 20);
        assert_eq!(exec2.backfill_rows, 0);
        let snap2 = crate::profiling::snapshot();
        assert_eq!(snap2.rerank_fast_pairs, 0);
        assert_eq!(snap2.rerank_precise_pairs, 20);
        assert_eq!(snap2.rerank_scored_pairs, 20);
        assert_eq!(snap2.rerank_backfill_rows, 0);
        crate::profiling::set_enabled(false);
    }

    /// F11: the late-window micro-batch is traced through the same execution
    /// boundary as the front batch, with strictly orthogonal counters — every
    /// genuine ONNX pair lands in fast/precise (and therefore scored) exactly
    /// once, and `rerank_late_window_pairs` tracks the late-window SUBSET
    /// without ever inflating the total. Two-stage cascade, 20 long passages
    /// (every one produces a late window), stage2_top_n = 4: front pass
    /// (20 fast + 4 precise) plus late pass (20 fast + 4 precise) must yield
    /// fast 40 / precise 8 / scored 48 / late-window 24 with zero error.
    fn long_passage_with_late_hit(i: usize) -> String {
        // >300 words with the query term planted beyond the front window so
        // `best_late_window` always fires: 160 filler + needle + 150 filler.
        format!("{} needle {}", "filler ".repeat(160), format!("padding{i} ").repeat(150))
    }

    #[test]
    fn late_window_microbatch_counters_are_orthogonal() {
        use crate::cascade::CascadeReranker;
        crate::profiling::set_enabled(true);
        crate::profiling::reset();
        let passages: Vec<String> = (0..20).map(long_passage_with_late_hit).collect();
        for p in &passages {
            assert!(p.split_whitespace().count() > 300, "fixture passages must exceed the long-passage threshold");
        }
        let cascade = CascadeReranker::new(
            std::sync::Arc::new(PositionalMock { fail: false }),
            std::sync::Arc::new(PositionalMock { fail: false }),
            4,
        );
        let exec = merge_late_window_scores_cap(&cascade, "needle", &passages, None).expect("cascade scored");
        assert_eq!(exec.scores.len(), 20);
        let snap = crate::profiling::snapshot();
        assert_eq!(snap.rerank_fast_pairs, 40, "front 20 + late 20 cheap stage-1 pairs");
        assert_eq!(snap.rerank_precise_pairs, 8, "front 4 + late 4 precise stage-2 pairs");
        assert_eq!(snap.rerank_scored_pairs, 48, "every genuine pair counted exactly once");
        assert_eq!(snap.rerank_late_window_pairs, 24, "the late micro-batch's inference tracked as a subset, not added again");
        assert_eq!(
            snap.rerank_scored_pairs,
            snap.rerank_fast_pairs + snap.rerank_precise_pairs,
            "the orthogonality invariant holds with zero error"
        );

        // Single-stage control: 10 long passages, only 2 carrying a late
        // query hit — base precise 10, late micro-batch precise 2, totals
        // precise 12 / scored 12 / late-window 2 / fast 0.
        crate::profiling::reset();
        let mut control: Vec<String> = (0..10).map(|i| format!("{} {}", "filler ".repeat(160), format!("padding{i} ").repeat(150))).collect();
        for (i, p) in control.iter().enumerate() {
            assert!(p.split_whitespace().count() > 300, "control passages must be long — row {i}");
        }
        control[3] = long_passage_with_late_hit(3);
        control[7] = long_passage_with_late_hit(7);
        let single = PositionalMock { fail: false };
        let exec_single = merge_late_window_scores_cap(&single, "needle", &control, None).expect("single-stage scored");
        assert_eq!(exec_single.scores.len(), 10);
        let snap2 = crate::profiling::snapshot();
        assert_eq!(snap2.rerank_fast_pairs, 0);
        assert_eq!(snap2.rerank_precise_pairs, 12, "10 base + 2 late-window pairs");
        assert_eq!(snap2.rerank_scored_pairs, 12);
        assert_eq!(snap2.rerank_late_window_pairs, 2);
        assert_eq!(
            snap2.rerank_scored_pairs,
            snap2.rerank_fast_pairs + snap2.rerank_precise_pairs,
            "single-stage invariant: scored is exactly fast + precise"
        );
        crate::profiling::set_enabled(false);
    }

    /// F3 matrix: execution truth at the wide-cascade boundary with the real
    /// certified artifact. Skips cleanly when the weights are absent (plain
    /// CI); the certified gate exercises it fully.
    fn build_parallel_for_test(worker_count: usize) -> Option<ParallelLocalReranker> {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/reranker-model").to_string();
        if !std::path::Path::new(&format!("{dir}/model-int8.onnx")).exists() {
            return None;
        }
        let manifest = load_reranker_manifest_or_log(&dir)?;
        let external_files = verify_reranker_external_or_log(&dir, &manifest)?;
        let artifact_hash = artifact_hash_for_dir_with_external(&dir, &manifest, &external_files);
        let mut workers = Vec::new();
        for _ in 0..worker_count {
            workers.push(Arc::new(load_reranker_session(&dir, 1, manifest.clone(), artifact_hash.clone())?));
        }
        Some(ParallelLocalReranker { workers })
    }

    #[test]
    fn parallel_traced_execution_matrix() {
        let precise_n = wide_precise_rerank_n();
        let passages20: Vec<String> = (0..20).map(|i| format!("neutral calibration passage number {i} about everyday topics")).collect();
        if let Some(par2) = build_parallel_for_test(2) {
            // workers = 2, 20 candidates: the cascade floors rows past the
            // precise window and certifies it.
            let exec = crate::models::Reranker::score_batch_traced(&par2, "neutral question", &passages20).expect("traced");
            let score_n = 20.min(precise_n);
            assert_eq!(exec.fast_pairs, 0);
            assert_eq!(exec.precise_pairs, score_n);
            assert_eq!(exec.backfill_rows, 20 - score_n);
            assert_eq!(exec.wide_precise_window, if score_n < 20 { Some(precise_n) } else { None });
            assert_eq!(exec.scores.len(), 20);
            // workers = 2, 9 candidates: below the precise window, every row
            // is genuinely scored — no backfill, no certificate.
            let exec9 = crate::models::Reranker::score_batch_traced(&par2, "neutral question", &passages20[..9]).expect("traced");
            assert_eq!(exec9.precise_pairs, 9);
            assert_eq!(exec9.backfill_rows, 0);
            assert_eq!(exec9.wide_precise_window, None);
        }
        if let Some(par1) = build_parallel_for_test(1) {
            // workers = 1, 20 candidates: the single-worker path is exact —
            // every row precise, zero backfill, no window certificate, and
            // therefore (via the funnel's None window) zero stranded rows.
            let exec = crate::models::Reranker::score_batch_traced(&par1, "neutral question", &passages20).expect("traced");
            assert_eq!(exec.precise_pairs, 20);
            assert_eq!(exec.backfill_rows, 0);
            assert_eq!(exec.wide_precise_window, None);
        }
    }

    #[test]
    fn cost_balanced_partition_separates_long_stragglers_and_preserves_positions() {
        let mut passages = vec![
            "long-a ".repeat(390),
            "long-b ".repeat(380),
        ];
        passages.extend((0..10).map(|i| format!("short{i}")));
        let lengths: Vec<usize> = passages.iter().map(|p| p.split_whitespace().count().min(384) + 32).collect();
        let batches = cost_balanced_assignments(&lengths, passages.len(), 6);
        let worker_of = |target: usize| batches
            .iter()
            .position(|batch| batch.contains(&target))
            .expect("long row assigned");
        assert_ne!(worker_of(0), worker_of(1), "the two longest rows must not share a straggler worker");
        let mut positions: Vec<usize> = batches
            .iter()
            .flat_map(|batch| batch.iter().copied())
            .collect();
        positions.sort_unstable();
        assert_eq!(positions.len(), passages.len());
        assert_eq!(positions, (0..passages.len()).collect::<Vec<_>>(), "every original output position is preserved exactly once");
    }

}
