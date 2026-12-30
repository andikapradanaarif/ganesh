//! Local SQuAD 2.0 extractive-QA unanswerability verifier — INT8 ONNX edition.
//!
//! Frozen configuration:
//! - Model: deepset/minilm-uncased-squad2, dynamically quantized INT8 ONNX
//!   (quantized locally with onnxruntime dynamic quantization; sha256 logged).
//! - Runtime: ONNX Runtime CPU execution provider via `ort`, zero network.
//! - Input: [CLS] question [SEP] "{title} — {section}\n{text}" [SEP], question
//!   capped at 64 wordpiece tokens, passage at 384, total capped at 512.
//! - Scoring per selected passage: null_score = start[0]+end[0] over the CLS
//!   position; best_span = max start[i]+end[j] over passage positions
//!   (token_type==1, excluding special tokens), i<=j, j-i<30.
//!   margin = best_span - null_score.
//! - Runs ONLY on the final top-3 selected passages inside acceptance.

use ort::session::{builder::GraphOptimizationLevel, Session};
use ort::value::Tensor;
use std::sync::{Mutex, OnceLock};
use tokenizers::Tokenizer;

pub struct LocalQaVerifier {
    session: Mutex<Session>,
    tokenizer: Tokenizer,
    /// Whether the ONNX graph takes token_type_ids as a third input.
    has_types: bool,
    /// Resolved output tensor names fetched by name (never positional).
    start_output: String,
    end_output: String,
    /// Validated portability manifest (frozen MiniLM defaults when absent).
    manifest: crate::model_manifest::QaManifest,
    /// Immutable load-time certification material — zero post-load disk reads.
    bundle_hash: String,
    weights_path: String,
    manifest_present: bool,
}

static MODEL: OnceLock<Option<LocalQaVerifier>> = OnceLock::new();

/// QA verifier runs single-pass scoring on at most 3 passages per query;
/// small batches favor fewer threads. Overridable for calibration.
const DEFAULT_THREADS: usize = 6;

fn model_dir() -> String {
    // Explicit configuration always wins and fails loud when wrong.
    if let Ok(d) = mem_brand::env_var("QA_VERIFIER_MODEL_DIR") {
        return d;
    }
    // Otherwise prefer the cwd-relative deployment path, falling back to the
    // compile-time workspace location so test processes (whose cwd is the
    // crate dir, not the workspace root) load deterministically instead of
    // silently running vacuous.
    let cwd_rel = "fixtures/qa-verifier-model".to_string();
    if std::path::Path::new(&format!("{cwd_rel}/model-int8.onnx")).exists() {
        return cwd_rel;
    }
    let manifest = concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/qa-verifier-model").to_string();
    if std::path::Path::new(&format!("{manifest}/model-int8.onnx")).exists() {
        return manifest;
    }
    cwd_rel
}

pub(crate) fn load() -> Option<LocalQaVerifier> {
    let dir = model_dir();
    load_from_dir(&dir)
}

/// Artifact identity of one QA verifier directory:
/// - No `mem_model.json`, no external tensor data, and no QA threshold env
///   overrides: exact legacy weights SHA-256 prefix (bit-identical).
/// - Otherwise: streamed full bundle (`config.json`, `tokenizer.json`,
///   `<weights_file>`, sorted external data files, and `mem_model.json` when
///   present) plus effective QA threshold env overrides.
pub fn artifact_hash_for_dir(dir: &str, manifest: &crate::model_manifest::QaManifest) -> String {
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
    manifest: &crate::model_manifest::QaManifest,
    external_files: &[String],
) -> String {
    let manifest_present = std::path::Path::new(&format!("{dir}/mem_model.json")).exists();
    let qa_env_unans = mem_brand::env_var("QA_UNANSWERABLE_THRESHOLD").ok();
    let qa_env_margin = mem_brand::env_var("SUPPORTED_MARGIN").ok();
    let qa_env_hard = mem_brand::env_var("QA_HARD_ABSTAIN").ok();
    let qa_env_early = mem_brand::env_var("QA_EARLY_EXIT").ok();
    let qa_env_early_margin = mem_brand::env_var("QA_EARLY_EXIT_MARGIN").ok();
    let env_set = qa_env_unans.is_some()
        || qa_env_margin.is_some()
        || qa_env_hard.is_some()
        || qa_env_early.is_some()
        || qa_env_early_margin.is_some();
    if !manifest_present && external_files.is_empty() && !env_set {
        return sha256_prefix(&format!("{dir}/{}", manifest.weights_file));
    }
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
        return "missing".to_string();
    }
    h.update(b"qa_unanswerable_threshold\0");
    h.update(qa_env_unans.unwrap_or_default().as_bytes());
    h.update(b"\0supported_margin\0");
    h.update(qa_env_margin.unwrap_or_default().as_bytes());
    h.update(b"\0qa_hard_abstain\0");
    h.update(qa_env_hard.unwrap_or_default().as_bytes());
    h.update(b"\0qa_early_exit\0");
    h.update(qa_env_early.unwrap_or_default().as_bytes());
    h.update(b"\0qa_early_exit_margin\0");
    h.update(qa_env_early_margin.unwrap_or_default().as_bytes());
    format!("{:x}", h.finalize())[..12].to_string()
}

/// Resolve QA start/end output tensor names cleanly: explicit manifest name
/// must exist; otherwise prefer `"start_logits"` / `"end_logits"`, falling
/// back to positional `outputs[0]` / `outputs[1]` only when `len == 2`.
pub(crate) fn resolve_qa_outputs(
    output_names: &[&str],
    start_cfg: Option<&str>,
    end_cfg: Option<&str>,
) -> Result<(String, String), String> {
    let start = match start_cfg {
        Some(name) => {
            if !output_names.contains(&name) {
                return Err(format!("start_output_name {name:?} not found in model outputs {output_names:?}"));
            }
            name.to_string()
        }
        None if output_names.contains(&"start_logits") => "start_logits".to_string(),
        None if output_names.len() == 2 => output_names[0].to_string(),
        None => {
            return Err(format!(
                "cannot auto-resolve QA start output from {output_names:?}; declare start_output_name in mem_model.json"
            ));
        }
    };
    let end = match end_cfg {
        Some(name) => {
            if !output_names.contains(&name) {
                return Err(format!("end_output_name {name:?} not found in model outputs {output_names:?}"));
            }
            name.to_string()
        }
        None if output_names.contains(&"end_logits") => "end_logits".to_string(),
        None if output_names.len() == 2 => output_names[1].to_string(),
        None => {
            return Err(format!(
                "cannot auto-resolve QA end output from {output_names:?}; declare end_output_name in mem_model.json"
            ));
        }
    };
    if start == end {
        return Err(format!("QA start and end output names must differ ({start:?})"));
    }
    Ok((start, end))
}

/// Strictly validate and extract `[1, seq_len]` finite start/end logit rows.
pub(crate) fn decode_qa_logits(
    start_shape: &[usize],
    start_data: &[f32],
    end_shape: &[usize],
    end_data: &[f32],
    seq_len: usize,
) -> Result<(Vec<f32>, Vec<f32>), String> {
    if start_shape.len() != 2 || end_shape.len() != 2 {
        return Err(format!("QA outputs must be rank 2 (got start {start_shape:?}, end {end_shape:?})"));
    }
    if start_shape != end_shape {
        return Err(format!("QA output shapes differ (start {start_shape:?}, end {end_shape:?})"));
    }
    if start_shape[0] != 1 || start_shape[1] != seq_len {
        return Err(format!("QA output shape {start_shape:?} does not match [1, {seq_len}]"));
    }
    if start_data.len() != seq_len || end_data.len() != seq_len {
        return Err(format!(
            "QA output payload length mismatch (expected {seq_len}, got start {}, end {})",
            start_data.len(),
            end_data.len()
        ));
    }
    if start_data.iter().chain(end_data.iter()).any(|x| !x.is_finite()) {
        return Err("QA output logits contain non-finite value (NaN/Inf)".to_string());
    }
    Ok((start_data.to_vec(), end_data.to_vec()))
}

/// Tokenizer-independent passage-token masking: uses `get_sequence_ids()`
/// and `get_special_tokens_mask()` rather than BERT's `token_type_ids == 1`
/// or hardcoded `[SEP]` id `102`, so RoBERTa/DeBERTa/ModernBERT/Ettin QA
/// models work identically to BERT WordPiece.
pub(crate) fn passage_candidate_positions(
    seq_ids: &[Option<usize>],
    special_mask: &[u32],
    mask: &[i64],
) -> Vec<usize> {
    let len = seq_ids.len().min(special_mask.len()).min(mask.len());
    (0..len)
        .filter(|&p| seq_ids[p] == Some(1) && special_mask[p] == 0 && mask[p] == 1)
        .collect()
}

/// Terminator-preserving truncation keeping `seq_ids` and `special_mask`
/// aligned with `ids`/`types`/`mask`.
pub(crate) fn truncate_qa_keep_terminator(
    ids: &mut Vec<i64>,
    types: &mut Vec<i64>,
    mask: &mut Vec<i64>,
    seq_ids: &mut Vec<Option<usize>>,
    special_mask: &mut Vec<u32>,
    cap: usize,
) {
    if ids.len() > cap && cap > 0 {
        let term_seq = seq_ids.last().copied().unwrap_or(None);
        let term_spec = special_mask.last().copied().unwrap_or(1);
        crate::embed::truncate_keep_terminator(ids, types, mask, cap);
        seq_ids.truncate(cap);
        special_mask.truncate(cap);
        seq_ids[cap - 1] = term_seq;
        special_mask[cap - 1] = term_spec;
    }
}

/// Directory-explicit load, separated from environment resolution so tests
/// can exercise arbitrary manifests, custom outputs, and missing/broken
/// models without mutating process-global env state.
pub fn load_from_dir(dir: &str) -> Option<LocalQaVerifier> {
    let mut manifest = match crate::model_manifest::load_qa_manifest(dir) {
        Ok(m) => m.unwrap_or_default(),
        Err(e) => {
            eprintln!("qa-verifier manifest invalid — refusing to load model: {e}");
            return None;
        }
    };
    // Cap max_seq_len to config.json max_position_embeddings even when no
    // mem_model.json exists.
    if let Some(cap) = std::fs::read_to_string(format!("{dir}/config.json"))
        .ok()
        .and_then(|c| serde_json::from_str::<serde_json::Value>(&c).ok())
        .and_then(|v| v["max_position_embeddings"].as_u64())
    {
        manifest.max_seq_len = manifest.max_seq_len.min(cap as usize);
        if manifest.max_seq_len < 32 {
            eprintln!("qa-verifier max_seq_len {} is degenerate (< 32) — refusing to load", manifest.max_seq_len);
            return None;
        }
    }
    let mut tokenizer = Tokenizer::from_file(format!("{dir}/tokenizer.json")).ok()?;
    tokenizer.with_padding(None);
    let _ = tokenizer.with_truncation(None);
    let weights = format!("{dir}/{}", manifest.weights_file);
    if !std::path::Path::new(&weights).exists() {
        return None;
    }
    let external_files = match crate::model_manifest::verify_external_data_files(dir, &manifest.weights_file) {
        Ok(ext) => ext,
        Err(e) => {
            eprintln!("qa-verifier external data invalid — refusing to load model: {e}");
            return None;
        }
    };
    let session = Session::builder().ok()?
        .with_optimization_level(GraphOptimizationLevel::Level3).ok()?
        .with_intra_threads(mem_brand::env_var("ORT_THREADS").ok().and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_THREADS)).ok()?
        .commit_from_file(&weights).ok()?;
    let has_types = crate::embed::validate_onnx_inputs(&session, "qa-verifier")?;
    let output_names: Vec<&str> = session.outputs.iter().map(|o| o.name.as_str()).collect();
    let (start_output, end_output) = match resolve_qa_outputs(
        &output_names,
        manifest.start_output_name.as_deref(),
        manifest.end_output_name.as_deref(),
    ) {
        Ok(pair) => pair,
        Err(e) => {
            eprintln!("qa-verifier output resolution failed — refusing to load model: {e}");
            return None;
        }
    };
    let manifest_present = std::path::Path::new(&format!("{dir}/mem_model.json")).exists();
    let bundle_hash = artifact_hash_for_dir_with_external(dir, &manifest, &external_files);
    let instance = LocalQaVerifier {
        session: Mutex::new(session),
        tokenizer,
        has_types,
        start_output,
        end_output,
        manifest,
        bundle_hash,
        weights_path: weights,
        manifest_present,
    };
    if let Err(e) = instance.smoke_test() {
        eprintln!("qa-verifier smoke test failed — refusing to load model: {e}");
        return None;
    }
    Some(instance)
}

impl LocalQaVerifier {
    /// Startup compatibility proof: one clearly answerable pair and one
    /// clearly unrelated pair run through the real scoring pipeline must
    /// produce finite scores, a non-empty answerable span, and
    /// `supported.margin > unrelated.margin`.
    fn smoke_test(&self) -> Result<(), String> {
        let supported = score_with(
            self,
            "When was Curiosity launched?",
            "Mars — Launch\nCuriosity was launched from Cape Canaveral on November 26, 2011.",
        )
        .map_err(|e| format!("answerable probe failed: {e}"))?;
        let unrelated = score_with(
            self,
            "What is the diameter of the James Webb primary mirror in inches?",
            "Saxophone — History\nThe saxophone was invented by Adolphe Sax in the early 1840s in Belgium.",
        )
        .map_err(|e| format!("unrelated probe failed: {e}"))?;
        if !supported.margin.is_finite()
            || !supported.null_score.is_finite()
            || !supported.best_span_score.is_finite()
            || !unrelated.margin.is_finite()
            || !unrelated.null_score.is_finite()
            || !unrelated.best_span_score.is_finite()
        {
            return Err("smoke test returned non-finite QA scores".to_string());
        }
        let span_lc = supported.span.to_ascii_lowercase();
        if supported.span.trim().is_empty() {
            return Err("smoke test answerable pair produced an empty span".to_string());
        }
        // Checking both month and year catches swapped start_logits/end_logits:
        // when swapped, `start` peaks after `end` on the multi-token date and
        // valid spans (j >= i) collapse to a single token (e.g., "2011").
        if !span_lc.contains("november") || !span_lc.contains("2011") {
            return Err(format!(
                "smoke test answerable span {:?} missing expected date tokens (check start/end output mapping)",
                supported.span
            ));
        }
        if supported.margin <= unrelated.margin {
            return Err(format!(
                "smoke test margin ordering inverted (supported {:.4} <= unrelated {:.4})",
                supported.margin, unrelated.margin
            ));
        }
        Ok(())
    }

    pub fn status_line(&self) -> String {
        let suffix = if self.manifest_present {
            let m = &self.manifest;
            format!(
                ", mem_model.json(max_seq_len={}, start={}, end={})",
                m.max_seq_len, self.start_output, self.end_output
            )
        } else {
            String::new()
        };
        format!(
            "qa-verifier: active (model {} int8-onnx, sha256 {}{})",
            self.weights_path, self.bundle_hash, suffix
        )
    }
}

pub struct QaVerdict {
    pub margin: f32,
    pub span: String,
    pub null_score: f32,
    pub best_span_score: f32,
}

/// Verify one (question, passage) pair. None when the model is unavailable.
pub fn verify_pair(question: &str, passage: &str) -> Option<QaVerdict> {
    if let Some(backend) = crate::models::verifier_override() {
        return backend.verify_pair(question, passage);
    }
    crate::models::QaVerifier::verify_pair(MODEL.get_or_init(load).as_ref()?, question, passage)
}

/// Wide conversational retrieval latency guard: same verifier, but caps the
/// sliding-window rescans. Used only when the final selection itself is wider
/// than the frozen top_k=3 contract, so M1 gates remain bit-identical.
pub fn verify_pair_window_cap(question: &str, passage: &str, cap: usize) -> Option<QaVerdict> {
    if crate::models::verifier_override().is_some() || cap == usize::MAX {
        return verify_pair(question, passage);
    }
    score_with_cap(MODEL.get_or_init(load).as_ref()?, question, passage, cap).ok()
}

impl crate::models::QaVerifier for LocalQaVerifier {
    fn verify_pair(&self, question: &str, passage: &str) -> Option<QaVerdict> {
        score_with(self, question, passage).ok()
    }
    fn identity(&self) -> String {
        self.bundle_hash.clone()
    }
    fn calibration(&self) -> crate::model_manifest::QaCalibration {
        self.manifest.calibration
    }
}

/// SQuAD 2.0 sliding-window scoring: passages of at most 300 whitespace words
/// score in a single pass. Longer passages are scored over 300-word windows
/// with a 150-word stride, taking the maximum margin (and its span) across
/// windows. To bound worst-case CPU latency on huge passages, at most 4
/// windows run: window 0 always, then the windows with the largest query-term
/// overlap. This replaces blind front-truncation, which silently discarded
/// evidence past word 384 (the acc-xfer-v6 q06 root cause).
/// Compute the scoring windows for one passage: keeps exact frozen
/// `WIN=300, STRIDE=150` when `passage_max_words == 384`; otherwise uses
/// `win = passage_max_words`, `stride = (win / 2).max(1)` so small-budget
/// models never leave blind gaps and long-context models unlock wider windows.
fn windows_for(question: &str, passage: &str, passage_max_words: usize) -> Vec<String> {
    let (win, stride) = if passage_max_words == 384 {
        (300usize, 150usize)
    } else {
        let w = passage_max_words.max(1);
        (w, (w / 2).max(1))
    };
    const MAX_WINDOWS: usize = 4;
    let words: Vec<&str> = passage.split_whitespace().collect();
    if words.len() <= win {
        return vec![passage.to_string()];
    }
    let mut starts: Vec<usize> = Vec::new();
    let mut s = 0usize;
    loop {
        starts.push(s);
        if s + win >= words.len() {
            break;
        }
        s += stride;
        if starts.len() > 64 {
            break;
        }
    }
    let qterms: std::collections::BTreeSet<String> = question
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect();
    let overlap = |start: usize| -> usize {
        let end = (start + win).min(words.len());
        let mut seen = std::collections::BTreeSet::new();
        let mut n = 0;
        for w in &words[start..end] {
            let lw = w.to_lowercase();
            if qterms.contains(&lw) && seen.insert(lw) {
                n += 1;
            }
        }
        n
    };
    let mut rest: Vec<usize> = starts.iter().skip(1).copied().collect();
    rest.sort_by_key(|&st| std::cmp::Reverse(overlap(st)));
    let mut order: Vec<usize> = vec![starts[0]];
    order.extend(rest);
    order.truncate(MAX_WINDOWS);
    order.iter()
        .map(|&start| {
            let end = (start + win).min(words.len());
            words[start..end].join(" ")
        })
        .collect()
}

fn score_with(m: &LocalQaVerifier, question: &str, passage: &str) -> ort::Result<QaVerdict> {
    score_with_cap(m, question, passage, usize::MAX)
}

/// Dual word- and token-budget sliding windows for non-default QA manifests:
/// measures the encoded question length, reserves 4 special-token slots, and
/// slides over the original whitespace words with half-window overlap. Every
/// window is bounded by both `passage_max_words` and the encoded token budget,
/// preserving original punctuation/casing without a tokenizer decode round-trip.
fn token_windows_for(m: &LocalQaVerifier, question: &str, passage: &str) -> Vec<String> {
    const MAX_WINDOWS: usize = 4;
    let q_trunc: String = question
        .split_whitespace()
        .take(m.manifest.question_max_words)
        .collect::<Vec<_>>()
        .join(" ");
    let q_tokens = m
        .tokenizer
        .encode(q_trunc.as_str(), false)
        .map(|e| e.get_ids().len())
        .unwrap_or(0);
    let avail_tokens = m.manifest.max_seq_len.saturating_sub(q_tokens + 4).max(8);
    let words: Vec<&str> = passage.split_whitespace().collect();
    if words.is_empty() {
        return vec![passage.to_string()];
    }
    let Ok(full_encoding) = m.tokenizer.encode(passage, false) else {
        return windows_for(question, passage, m.manifest.passage_max_words);
    };
    if words.len() <= m.manifest.passage_max_words && full_encoding.get_ids().len() <= avail_tokens {
        return vec![passage.to_string()];
    }

    let token_count = |start: usize, end: usize| -> usize {
        let text = words[start..end].join(" ");
        m.tokenizer
            .encode(text.as_str(), false)
            .map(|e| e.get_ids().len())
            .unwrap_or(usize::MAX)
    };
    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    while start < words.len() {
        let max_end = (start + m.manifest.passage_max_words.max(1)).min(words.len());
        let mut end = start + 1;
        if token_count(start, max_end) <= avail_tokens {
            end = max_end;
        } else if token_count(start, end) <= avail_tokens {
            let mut lo = end;
            let mut hi = max_end;
            while lo < hi {
                let mid = (lo + hi).div_ceil(2);
                if token_count(start, mid) <= avail_tokens {
                    lo = mid;
                } else {
                    hi = mid - 1;
                }
            }
            end = lo;
        }
        spans.push((start, end));
        if end >= words.len() || spans.len() >= 128 {
            break;
        }
        start += ((end - start) / 2).max(1);
    }

    let qterms: std::collections::BTreeSet<String> = question
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect();
    let overlap = |start: usize, end: usize| -> usize {
        let mut seen = std::collections::BTreeSet::new();
        let mut n = 0usize;
        for w in &words[start..end] {
            for tok in w.to_lowercase().split(|c: char| !c.is_alphanumeric()) {
                if !tok.is_empty() && qterms.contains(tok) && seen.insert(tok.to_string()) {
                    n += 1;
                }
            }
        }
        n
    };
    let mut rest: Vec<usize> = (1..spans.len()).collect();
    rest.sort_by_key(|&idx| std::cmp::Reverse(overlap(spans[idx].0, spans[idx].1)));
    let mut order: Vec<usize> = vec![0];
    order.extend(rest);
    order.truncate(MAX_WINDOWS);
    order.into_iter()
        .map(|idx| {
            let (start, end) = spans[idx];
            words[start..end].join(" ")
        })
        .collect()
}

fn score_with_cap(m: &LocalQaVerifier, question: &str, passage: &str, cap: usize) -> ort::Result<QaVerdict> {
    let windows = if m.manifest.max_seq_len == 512 && m.manifest.passage_max_words == 384 {
        windows_for(question, passage, m.manifest.passage_max_words)
    } else {
        token_windows_for(m, question, passage)
    };
    let mut best: Option<QaVerdict> = None;
    for window_text in windows.into_iter().take(cap) {
        let v = score_window(m, question, &window_text)?;
        let better = best.as_ref().map(|b| v.margin > b.margin).unwrap_or(true);
        if better {
            best = Some(v);
        }
    }
    Ok(best.expect("at least one window"))
}

fn score_window(m: &LocalQaVerifier, question: &str, passage: &str) -> ort::Result<QaVerdict> {
    let q_trunc: String = question
        .split_whitespace()
        .take(m.manifest.question_max_words)
        .collect::<Vec<_>>()
        .join(" ");
    let p_trunc: String = passage
        .split_whitespace()
        .take(m.manifest.passage_max_words)
        .collect::<Vec<_>>()
        .join(" ");
    let encoding = m
        .tokenizer
        .encode((q_trunc.as_str(), p_trunc.as_str()), true)
        .map_err(|e| ort::Error::new(format!("tokenize: {e}")))?;
    let mut ids: Vec<i64> = encoding.get_ids().iter().map(|&x| x as i64).collect();
    let mut types: Vec<i64> = encoding.get_type_ids().iter().map(|&x| x as i64).collect();
    let mut mask: Vec<i64> = encoding.get_attention_mask().iter().map(|&x| x as i64).collect();
    let mut seq_ids: Vec<Option<usize>> = encoding.get_sequence_ids().to_vec();
    let mut special_mask: Vec<u32> = encoding.get_special_tokens_mask().to_vec();
    truncate_qa_keep_terminator(
        &mut ids,
        &mut types,
        &mut mask,
        &mut seq_ids,
        &mut special_mask,
        m.manifest.max_seq_len,
    );
    let len = ids.len();
    if len == 0 {
        return Err(ort::Error::new("QA tokenizer produced empty encoding"));
    }
    let shape = vec![1usize, len];
    let ids_t = Tensor::from_array((shape.clone(), ids.clone()))?;
    let types_t = Tensor::from_array((shape.clone(), types))?;
    let mask_t = Tensor::from_array((shape, mask.clone()))?;
    let (start, end) = {
        let mut session = m.session.lock().map_err(|e| ort::Error::new(format!("lock: {e}")))?;
        crate::profiling::record_qa_window_scored();
        let outputs = if m.has_types {
            session.run(ort::inputs!["input_ids" => ids_t, "attention_mask" => mask_t, "token_type_ids" => types_t])?
        } else {
            session.run(ort::inputs!["input_ids" => ids_t, "attention_mask" => mask_t])?
        };
        let s_out = outputs
            .get(m.start_output.as_str())
            .ok_or_else(|| ort::Error::new(format!("QA start output {:?} missing", m.start_output)))?;
        let e_out = outputs
            .get(m.end_output.as_str())
            .ok_or_else(|| ort::Error::new(format!("QA end output {:?} missing", m.end_output)))?;
        let (s_shape, s_data) = s_out.try_extract_tensor::<f32>()?;
        let (e_shape, e_data) = e_out.try_extract_tensor::<f32>()?;
        let s_shape_u: Vec<usize> = s_shape.iter().map(|d| *d as usize).collect();
        let e_shape_u: Vec<usize> = e_shape.iter().map(|d| *d as usize).collect();
        decode_qa_logits(&s_shape_u, s_data, &e_shape_u, e_data, len)
            .map_err(ort::Error::new)?
    };
    let null_score = start[0] + end[0];
    let cls_positions = passage_candidate_positions(&seq_ids, &special_mask, &mask);
    let mut best = f32::NEG_INFINITY;
    let mut best_ij = (0usize, 0usize);
    let max_span = m.manifest.max_answer_tokens;
    for (ai, &i) in cls_positions.iter().enumerate() {
        for &j in cls_positions.iter().skip(ai) {
            if j - i >= max_span {
                break;
            }
            let sc = start[i] + end[j];
            if sc > best {
                best = sc;
                best_ij = (i, j);
            }
        }
    }
    if best == f32::NEG_INFINITY {
        best = null_score;
    }
    let vocab_ids: Vec<u32> = ids[best_ij.0..=best_ij.1.min(len - 1)].iter().map(|&x| x as u32).collect();
    let span = m.tokenizer.decode(&vocab_ids[..], true).unwrap_or_default();
    Ok(QaVerdict { margin: best - null_score, span, null_score, best_span_score: best })
}

/// Active QA verifier calibration constants (frozen SQuAD 2.0 defaults when
/// absent or overridden by a backend without a manifest).
pub fn active_calibration() -> crate::model_manifest::QaCalibration {
    if let Some(backend) = crate::models::verifier_override() {
        return backend.calibration();
    }
    MODEL
        .get_or_init(load)
        .as_ref()
        .map(|m| m.manifest.calibration)
        .unwrap_or_default()
}

/// Identity of the ACTIVE QA verifier — the override backend when one is
/// installed, otherwise the loaded instance's bundle hash captured at load
/// time (including effective threshold env overrides, which
/// `artifact_hash_for_dir` folds into the identity). Zero post-load disk
/// reads, so post-startup file edits can never drift certification.
pub fn model_hash() -> String {
    if let Some(backend) = crate::models::verifier_override() {
        return backend.identity();
    }
    if let Some(m) = MODEL.get_or_init(load).as_ref() {
        return m.bundle_hash.clone();
    }
    static UNAVAILABLE_HASH: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    UNAVAILABLE_HASH.get_or_init(|| "unavailable".to_string()).clone()
}

/// Manifest parameters of the active local QA verifier as a JSON summary,
/// sourced immutably from the loaded instance — the exact resolved values
/// driving windowing and output resolution, never re-read from disk.
pub fn active_manifest_params() -> serde_json::Value {
    if crate::models::verifier_override().is_some() {
        return serde_json::json!({"present": false, "backend": "override"});
    }
    let Some(v) = MODEL.get_or_init(load).as_ref() else {
        return serde_json::json!({"present": false, "backend": "unavailable"});
    };
    let m = &v.manifest;
    serde_json::json!({
        "present": v.manifest_present,
        "weights_file": m.weights_file,
        "max_seq_len": m.max_seq_len,
        "question_max_words": m.question_max_words,
        "passage_max_words": m.passage_max_words,
        "max_answer_tokens": m.max_answer_tokens,
        "start_output": v.start_output,
        "end_output": v.end_output,
        "calibration": {
            "unanswerable_threshold": m.calibration.unanswerable_threshold,
            "supported_margin": m.calibration.supported_margin,
            "early_exit_margin": m.calibration.early_exit_margin,
        }
    })
}

pub fn available() -> bool {
    if crate::models::verifier_override().is_some() {
        return true;
    }
    MODEL.get_or_init(load).is_some()
}

/// Status line for report certification, reading strictly from the loaded
/// `OnceLock` instance (zero post-load disk reads / zero drift).
pub fn status_summary() -> String {
    if let Some(backend) = crate::models::verifier_override() {
        return format!("qa-verifier: active (override backend, identity {})", backend.identity());
    }
    if let Some(m) = MODEL.get_or_init(load).as_ref() {
        return m.status_line();
    }
    "qa-verifier: absent".to_string()
}

/// Directory-explicit status summary helper mirroring embed/rerank.
pub fn status_summary_for_dir(dir: &str) -> String {
    match load_from_dir(dir) {
        Some(m) => m.status_line(),
        None => "qa-verifier: absent".to_string(),
    }
}

fn sha256_prefix(path: &str) -> String {
    match crate::model_manifest::stream_sha256_file_with_len(std::path::Path::new(path)) {
        Ok((_, hex)) => hex[..12].to_string(),
        Err(_) => "unknown".to_string(),
    }
}

/// Fail-loud guard mirroring the reranker guard, reusing the OnceLock.
pub fn enforce_requirement(caller: &str) {
    if mem_brand::env_var("REQUIRE_QA_VERIFIER").ok().as_deref() == Some("1") && !available() {
        eprintln!(
            "FATAL: MEM_REQUIRE_QA_VERIFIER=1 but the QA verifier model failed to load from `{}` ({caller}). Refusing silent skip.",
            model_dir()
        );
        std::process::exit(2);
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn activation_rule() {
        use crate::accept::qa_extractive_question as act;
        assert!(act("In what year did Apollo 11 land?"));
        assert!(act("What is the diameter in meters?"));
        assert!(act("On what exact date did construction begin?"));
        assert!(act("How many workers built it?"));
        assert!(!act("Did the bank collapse in 1929?"));
        assert!(!act("Was the bridge opened in 1937?"));
        assert!(!act("Is the river navigable?"));
    }
    #[test]
    fn fail_loud_missing_model() {
        // No env mutation: process-global env writes race with the parallel
        // QA tests that legitimately resolve the real model directory. The
        // failure path is exercised directly against an explicit directory.
        assert!(crate::qa_verify::load_from_dir("/nonexistent-qa-dir").is_none());
    }
    #[test]
    fn smoke_margins() {
        if !crate::qa_verify::available() { return; }
        let sup = crate::qa_verify::verify_pair(
            "When was Curiosity launched?",
            "Mars — Launch
Curiosity was launched from Cape Canaveral on November 26, 2011.").unwrap();
        assert!(sup.margin > 0.0, "supported margin {}", sup.margin);
        assert!(sup.span.contains("november 26"), "span {}", sup.span);
        // Topic-mismatched passages are correctly adjudicated unanswerable
        // with a strongly negative margin (measured −22.5).
        let unsup = crate::qa_verify::verify_pair(
            "What is the diameter of the James Webb primary mirror in inches?",
            "Saxophone — History
The saxophone was invented by Adolphe Sax in the early 1840s in Belgium.").unwrap();
        assert!(unsup.margin < 0.0, "topic-mismatch margin {}", unsup.margin);
        // Known model limitation, measured and documented: topical passages
        // that lack the asked detail still extract a positive-margin span
        // (missing-unit mirrorSegments case: margin +3.6, extracting "18").
        // The extractive verifier cannot be trusted as a hard unanswerability
        // gate on topical input — which is why acceptance treats its negative
        // margin as a confidence signal rather than a passage-suppression
        // hard gate. Assert only that scoring stays finite here.
        let weak = crate::qa_verify::verify_pair(
            "What is the diameter of the James Webb primary mirror in inches?",
            "JWST — Mirror
Webb's primary mirror consists of 18 hexagonal mirror segments made of gold-plated beryllium.").unwrap();
        assert!(weak.margin.is_finite(), "missing-unit margin not finite");
    }

    #[test]
    fn sliding_window_finds_answer_past_word_400() {
        if !crate::qa_verify::available() { return; }
        // 420 filler words push the answer sentence beyond the old 384-word
        // blind truncation boundary; the sliding window must still extract it.
        let filler = "the instrument workshop produced many parts over the years ".repeat(60);
        let passage = format!(
            "Saxophone — Unusual variants\n{filler}The Vibratosax is in current production as a low-cost alternative to metal saxophones."
        );
        assert!(passage.split_whitespace().count() > 400, "test passage must exceed 400 words");
        let v = crate::qa_verify::verify_pair(
            "Which polycarbonate saxophone is in current production as a low-cost alternative to metal saxophones?",
            &passage,
        ).unwrap();
        assert!(v.margin > 0.0, "past-word-400 margin {}", v.margin);
        assert!(!v.span.is_empty(), "past-word-400 span empty");
    }

    #[test]
    fn tokenizer_independent_masking_handles_roberta_all_zero_type_ids() {
        // Simulates RoBERTa/BPE pair encoding: `<s> q1 q2 </s> </s> p1 p2 </s> <pad>`
        // with token_type_ids ALL ZERO and separator != 102.
        let seq_ids = vec![
            None, Some(0), Some(0), None, None, Some(1), Some(1), None, None,
        ];
        let special_mask = vec![1, 0, 0, 1, 1, 0, 0, 1, 1];
        let mask = vec![1, 1, 1, 1, 1, 1, 1, 1, 0];
        let pos = super::passage_candidate_positions(&seq_ids, &special_mask, &mask);
        assert_eq!(pos, vec![5, 6], "only non-special unmasked sequence-1 tokens qualify");

        // Truncation keeps seq_ids & special_mask aligned and preserves terminator.
        let mut ids = vec![0i64, 10, 11, 2, 2, 20, 21, 22, 2];
        let mut types = vec![0i64; 9];
        let mut m = vec![1i64; 9];
        let mut s = seq_ids.clone();
        s[8] = None;
        let mut sp = vec![1, 0, 0, 1, 1, 0, 0, 0, 1];
        super::truncate_qa_keep_terminator(&mut ids, &mut types, &mut m, &mut s, &mut sp, 7);
        assert_eq!(ids.len(), 7);
        assert_eq!(s.len(), 7);
        assert_eq!(sp.len(), 7);
        assert_eq!(ids[6], 2);
        assert_eq!(s[6], None);
        assert_eq!(sp[6], 1);
        assert_eq!(super::passage_candidate_positions(&s, &sp, &m), vec![5]);
    }

    #[test]
    fn named_outputs_and_strict_logit_validation() {
        assert_eq!(
            super::resolve_qa_outputs(&["end_logits", "start_logits"], None, None).unwrap(),
            ("start_logits".to_string(), "end_logits".to_string())
        );
        assert_eq!(
            super::resolve_qa_outputs(&["a", "b"], None, None).unwrap(),
            ("a".to_string(), "b".to_string())
        );
        assert!(super::resolve_qa_outputs(&["a", "b", "c"], None, None).is_err());
        assert_eq!(
            super::resolve_qa_outputs(&["a", "b", "c"], Some("c"), Some("a")).unwrap(),
            ("c".to_string(), "a".to_string())
        );
        assert!(super::resolve_qa_outputs(&["a", "b"], Some("missing"), Some("b")).is_err());
        assert!(super::resolve_qa_outputs(&["a", "b"], Some("a"), Some("a")).is_err());

        // Strict tensor decode contract.
        assert!(super::decode_qa_logits(&[1, 3], &[0.0, 1.0, 2.0], &[1, 3], &[0.0, 1.0, 2.0], 3).is_ok());
        assert!(super::decode_qa_logits(&[3], &[0.0, 1.0, 2.0], &[3], &[0.0, 1.0, 2.0], 3).is_err());
        assert!(super::decode_qa_logits(&[2, 3], &[0.0; 6], &[2, 3], &[0.0; 6], 3).is_err());
        assert!(super::decode_qa_logits(&[1, 3], &[0.0, 1.0], &[1, 3], &[0.0, 1.0, 2.0], 3).is_err());
        assert!(super::decode_qa_logits(&[1, 3], &[0.0, f32::NAN, 2.0], &[1, 3], &[0.0, 1.0, 2.0], 3).is_err());
        assert!(super::decode_qa_logits(&[1, 2], &[0.0, 1.0], &[1, 3], &[0.0, 1.0, 2.0], 3).is_err());
    }

    #[test]
    fn swapped_start_end_outputs_fail_smoke_test_loudly() {
        let dir_str = super::model_dir();
        if !std::path::Path::new(&format!("{dir_str}/model-int8.onnx")).exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        for f in ["model-int8.onnx", "tokenizer.json", "config.json"] {
            std::fs::copy(format!("{dir_str}/{f}"), tmp.path().join(f)).unwrap();
        }
        // Swap start/end outputs: smoke test must reject loudly.
        std::fs::write(
            tmp.path().join("mem_model.json"),
            r#"{"start_output_name":"end_logits","end_output_name":"start_logits"}"#,
        )
        .unwrap();
        assert!(
            super::load_from_dir(tmp.path().to_str().unwrap()).is_none(),
            "swapped start/end outputs must fail smoke test loudly"
        );
    }

    #[test]
    fn legacy_qa_artifact_hash_matches_raw_weights_digest() {
        let dir_str = super::model_dir();
        let weights = format!("{dir_str}/model-int8.onnx");
        if !std::path::Path::new(&weights).exists() {
            return;
        }
        let has_env = mem_brand::env_var("QA_UNANSWERABLE_THRESHOLD").is_ok()
            || mem_brand::env_var("SUPPORTED_MARGIN").is_ok()
            || mem_brand::env_var("QA_HARD_ABSTAIN").is_ok()
            || mem_brand::env_var("QA_EARLY_EXIT").is_ok()
            || mem_brand::env_var("QA_EARLY_EXIT_MARGIN").is_ok();
        if has_env {
            return;
        }
        let expected = super::sha256_prefix(&weights);
        let actual = super::artifact_hash_for_dir(&dir_str, &crate::model_manifest::QaManifest::default());
        assert_eq!(actual, expected, "frozen QA dir without manifest/external data keeps bit-identical legacy hash");
    }

    #[test]
    fn qa_status_summary_reflects_calibration_changes() {
        let dir_str = super::model_dir();
        if !std::path::Path::new(&format!("{dir_str}/model-int8.onnx")).exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        for f in ["model-int8.onnx", "tokenizer.json", "config.json"] {
            let src = format!("{dir_str}/{f}");
            let dst = tmp.path().join(f);
            if std::os::unix::fs::symlink(&src, &dst).is_err() {
                std::fs::copy(&src, &dst).unwrap();
            }
        }
        std::fs::write(
            tmp.path().join("mem_model.json"),
            r#"{"calibration":{"supported_margin":0.5}}"#,
        )
        .unwrap();
        let s1 = super::status_summary_for_dir(tmp.path().to_str().unwrap());
        std::fs::write(
            tmp.path().join("mem_model.json"),
            r#"{"calibration":{"supported_margin":1.25}}"#,
        )
        .unwrap();
        let s2 = super::status_summary_for_dir(tmp.path().to_str().unwrap());
        assert!(!s1.contains("absent"), "s1 loaded: {s1}");
        assert!(!s2.contains("absent"), "s2 loaded: {s2}");
        assert_ne!(s1, s2, "QA status line must emit bundle_hash reflecting calibration edits");
    }

    #[test]
    fn windows_for_respects_small_and_large_passage_max_words() {
        // passage_max_words = 100: zero blind gap around word 120.
        let mut words: Vec<String> = (0..180).map(|i| format!("w{i}")).collect();
        words[120] = "needle".to_string();
        let text = words.join(" ");
        let wins = super::windows_for("needle", &text, 100);
        assert!(wins.len() >= 2, "must slide with win=100, stride=50");
        assert!(
            wins.iter().any(|w| w.contains("needle")),
            "small-budget windows must cover word 120 with zero blind gap"
        );
        assert!(wins.iter().all(|w| w.split_whitespace().count() <= 100));

        // passage_max_words = 500: single pass up to 500 words, wider windows above.
        let text450 = (0..450).map(|i| format!("t{i}")).collect::<Vec<_>>().join(" ");
        let wins450 = super::windows_for("t400", &text450, 500);
        assert_eq!(wins450.len(), 1, "450 words fits in a single 500-word window");
        assert_eq!(wins450[0].split_whitespace().count(), 450);

        let text700 = (0..700).map(|i| format!("u{i}")).collect::<Vec<_>>().join(" ");
        let wins700 = super::windows_for("u600", &text700, 500);
        assert!(wins700.iter().any(|w| w.contains("u600")));
        assert!(wins700[0].split_whitespace().count() == 500);

        // Frozen 384 default keeps exact WIN=300, STRIDE=150 behavior.
        let wins384 = super::windows_for("u350", &text700, 384);
        assert_eq!(wins384[0].split_whitespace().count(), 300);
    }

    #[test]
    fn missing_external_data_returns_error_across_all_hash_helpers() {
        let mut entry = Vec::new();
        entry.push((1u8 << 3) | 2);
        entry.push(8);
        entry.extend_from_slice(b"location");
        entry.push((2u8 << 3) | 2);
        entry.push(7);
        entry.extend_from_slice(b"ext.bin");
        let mut tensor = Vec::new();
        tensor.push((13u8 << 3) | 2);
        tensor.push(entry.len() as u8);
        tensor.extend_from_slice(&entry);
        tensor.push(14u8 << 3);
        tensor.push(1);
        let mut graph = Vec::new();
        graph.push((5u8 << 3) | 2);
        graph.push(tensor.len() as u8);
        graph.extend_from_slice(&tensor);
        let mut model = Vec::new();
        model.push((7u8 << 3) | 2);
        model.push(graph.len() as u8);
        model.extend_from_slice(&graph);

        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("model-int8.onnx"), &model).unwrap();
        std::fs::write(tmp.path().join("config.json"), "{}").unwrap();
        std::fs::write(tmp.path().join("tokenizer.json"), "{}").unwrap();
        let d = tmp.path().to_str().unwrap();

        assert_eq!(crate::embed::local_model_hash_for_dir(d), "error");
        assert_eq!(
            crate::rerank::artifact_hash_for_dir(d, &crate::model_manifest::RerankerManifest::default()),
            "error"
        );
        assert_eq!(
            super::artifact_hash_for_dir(d, &crate::model_manifest::QaManifest::default()),
            "error"
        );
    }

    #[test]
    fn token_aware_windows_extract_answer_under_max_seq_len_64() {
        let dir_str = super::model_dir();
        if !std::path::Path::new(&format!("{dir_str}/model-int8.onnx")).exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        for f in ["model-int8.onnx", "tokenizer.json", "config.json"] {
            let src = format!("{dir_str}/{f}");
            let dst = tmp.path().join(f);
            if std::os::unix::fs::symlink(&src, &dst).is_err() {
                std::fs::copy(&src, &dst).unwrap();
            }
        }
        std::fs::write(tmp.path().join("mem_model.json"), r#"{"max_seq_len":64}"#).unwrap();
        let qa = super::load_from_dir(tmp.path().to_str().unwrap())
            .expect("max_seq_len=64 QA model loads cleanly");
        let filler = "background note about unrelated workshop supplies ".repeat(14);
        let passage = format!(
            "{filler}Curiosity was launched from Cape Canaveral on November 26, 2011."
        );
        assert!(passage.split_whitespace().count() >= 80);
        let v = crate::models::QaVerifier::verify_pair(&qa, "When was Curiosity launched?", &passage)
            .expect("QA verdict succeeds");
        assert!(v.margin > 0.0, "expected positive margin, got {}", v.margin);
        let span_lc = v.span.to_ascii_lowercase();
        assert!(
            span_lc.contains("november") && span_lc.contains("26") && span_lc.contains("2011"),
            "expected November 26, 2011 extracted despite max_seq_len=64, got {:?}",
            v.span
        );
    }

    #[test]
    fn word_and_token_windows_extract_answer_under_passage_max_words_48() {
        let dir_str = super::model_dir();
        if !std::path::Path::new(&format!("{dir_str}/model-int8.onnx")).exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        for f in ["model-int8.onnx", "tokenizer.json", "config.json"] {
            let src = format!("{dir_str}/{f}");
            let dst = tmp.path().join(f);
            if std::os::unix::fs::symlink(&src, &dst).is_err() {
                std::fs::copy(&src, &dst).unwrap();
            }
        }
        std::fs::write(tmp.path().join("mem_model.json"), r#"{"passage_max_words":48}"#).unwrap();
        let qa = super::load_from_dir(tmp.path().to_str().unwrap())
            .expect("passage_max_words=48 QA model loads cleanly");
        let mut words: Vec<String> = (0..80).map(|i| format!("background{i}")).collect();
        words.extend("Curiosity was launched from Cape Canaveral on November 26, 2011.".split_whitespace().map(str::to_string));
        let passage = words.join(" ");
        assert_eq!(passage.split_whitespace().count(), 90);
        let v = crate::models::QaVerifier::verify_pair(&qa, "When was Curiosity launched?", &passage)
            .expect("QA verdict succeeds");
        assert!(v.margin > 0.0, "expected positive margin, got {}", v.margin);
        let span_lc = v.span.to_ascii_lowercase();
        assert!(
            span_lc.contains("november") && span_lc.contains("26") && span_lc.contains("2011"),
            "expected November 26, 2011 extracted despite passage_max_words=48, got {:?}",
            v.span
        );
    }

    #[test]
    fn load_strips_baked_tokenizer_padding_and_truncation_for_token_windows() {
        let dir_str = super::model_dir();
        if !std::path::Path::new(&format!("{dir_str}/model-int8.onnx")).exists() {
            return;
        }
        let tmp = tempfile::tempdir().unwrap();
        for f in ["model-int8.onnx", "config.json"] {
            let src = format!("{dir_str}/{f}");
            let dst = tmp.path().join(f);
            if std::os::unix::fs::symlink(&src, &dst).is_err() {
                std::fs::copy(&src, &dst).unwrap();
            }
        }
        let tokenizer_src = std::fs::read_to_string(format!("{dir_str}/tokenizer.json")).unwrap();
        let mut tokenizer_json: serde_json::Value = serde_json::from_str(&tokenizer_src).unwrap();
        tokenizer_json["padding"] = serde_json::json!({
            "strategy": {"Fixed": 128},
            "direction": "Right",
            "pad_to_multiple_of": null,
            "pad_id": 0,
            "pad_type_id": 0,
            "pad_token": "[PAD]"
        });
        tokenizer_json["truncation"] = serde_json::json!({
            "direction": "Right",
            "max_length": 8,
            "strategy": "LongestFirst",
            "stride": 0
        });
        std::fs::write(tmp.path().join("tokenizer.json"), serde_json::to_string(&tokenizer_json).unwrap()).unwrap();
        std::fs::write(tmp.path().join("mem_model.json"), r#"{"max_seq_len":64}"#).unwrap();

        let qa = super::load_from_dir(tmp.path().to_str().unwrap())
            .expect("QA model with baked tokenizer padding/truncation loads cleanly");
        assert!(qa.tokenizer.get_padding().is_none(), "loader must strip baked-in padding");
        assert!(qa.tokenizer.get_truncation().is_none(), "loader must strip baked-in truncation");

        let question = "Where is the needle?";
        let passage = (0..140).map(|i| format!("background{i}")).collect::<Vec<_>>().join(" ");
        let windows = super::token_windows_for(&qa, question, &passage);
        assert!(windows.len() > 1, "real token lengths must split the long passage, got {} window(s)", windows.len());
        assert!(
            windows[0].split_whitespace().count() > 10,
            "padding must not collapse every window to the one-word fallback: {:?}",
            windows[0]
        );
        let q_tokens = qa.tokenizer.encode(question, false).unwrap().get_ids().len();
        let avail_tokens = 64usize.saturating_sub(q_tokens + 4).max(8);
        for window in windows {
            let len = qa.tokenizer.encode(window.as_str(), false).unwrap().get_ids().len();
            assert!(len <= avail_tokens, "window exceeds real token budget: {len} > {avail_tokens}");
        }
    }
}
