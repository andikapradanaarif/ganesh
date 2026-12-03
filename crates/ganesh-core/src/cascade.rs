//! Cascade reranker (issue #228, opt-in): a cheap fast cross-encoder scores
//! the whole candidate pool and a precise cross-encoder rescores only the
//! top few — the standard retrieval-cascade latency trade. The cross-encoder
//! is the dominant per-query inference cost and its work scales linearly
//! with pool size, so restricting the precise model to a small top-N cuts
//! end-to-end latency roughly proportionally at retrieval scale.
//!
//! Activation is strictly opt-in (`GANESH_RERANK_FAST_MODEL_DIR`): with the
//! env unset the single `LocalReranker` runs exactly as before and every
//! frozen gate stays bit-identical.

use crate::models::Reranker;
use std::sync::Arc;

/// Two-stage reranker over two `Arc<dyn Reranker>` backends. Stage 1 (`fast`)
/// scores the full pool; stage 2 (`precise`) rescores only the top
/// `stage2_top_n` by stage-1 score.
pub struct CascadeReranker {
    fast: Arc<dyn Reranker>,
    precise: Arc<dyn Reranker>,
    stage2_top_n: usize,
}

impl CascadeReranker {
    pub fn new(fast: Arc<dyn Reranker>, precise: Arc<dyn Reranker>, stage2_top_n: usize) -> Self {
        CascadeReranker { fast, precise, stage2_top_n: stage2_top_n.max(1) }
    }
}

impl Reranker for CascadeReranker {
    fn score_batch(&self, query: &str, passages: &[String]) -> Option<Vec<f32>> {
        if passages.is_empty() {
            return Some(Vec::new());
        }
        let s1 = match self.fast.score_batch(query, passages) {
            Some(scores) if scores.len() == passages.len() => scores,
            // Stage-1 failure degrades cleanly to precise-only scoring — the
            // exact non-cascade behavior — never to absent reranking: a dead
            // fast model must not silently strip the rerank stage out of
            // retrieval.
            _ => return self.precise.score_batch(query, passages),
        };
        // Deterministic top-N selection: descending stage-1 score, ties broken
        // by pool position (the sort is stable over index order).
        let mut order: Vec<usize> = (0..passages.len()).collect();
        order.sort_by(|&a, &b| {
            s1[b]
                .partial_cmp(&s1[a])
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.cmp(&b))
        });
        let n = self.stage2_top_n.min(passages.len());
        let top: Vec<usize> = order.iter().take(n).cloned().collect();
        let top_texts: Vec<String> = top.iter().map(|&i| passages[i].clone()).collect();
        let s2 = self.precise.score_batch(query, &top_texts)?;
        if s2.len() != top.len() {
            return None;
        }
        // Monotonicity guarantee: rescored candidates carry their exact
        // stage-2 scores; every un-rescored candidate is shifted strictly
        // below the minimum stage-2 score minus 1.0, with spacing that
        // preserves their relative stage-1 order. An un-rescored passage can
        // never jump ahead of a rescored one regardless of how extreme its
        // stage-1 score was.
        // The floor must clear the maximum ADDITIVE adjustment the pipeline
        // applies downstream (PR #229 review round 6): the temporal boost is
        // added to rescored and un-rescored candidates alike in select.rs, so
        // a floor only 1.0 below the minimum stage-2 score let a temporally
        // matching un-rescored candidate (boost 1.5 > margin 1.0) jump above
        // precisely rescored ones — breaking the monotonicity guarantee and
        // letting synthetic floor values influence ordering as though they
        // were model scores. Reading the same env var keeps the guarantee
        // under configuration.
        let temporal_boost: f32 = std::env::var("GANESH_TEMPORAL_BOOST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.5);
        let min_s2 = s2.iter().cloned().fold(f32::INFINITY, f32::min);
        let floor = min_s2 - 1.0 - temporal_boost.max(0.0);
        let mut out = vec![0f32; passages.len()];
        for (rank, &idx) in top.iter().enumerate() {
            out[idx] = s2[rank];
        }
        let mut position = 0usize;
        for &idx in order.iter().skip(n) {
            position += 1;
            out[idx] = floor - position as f32 * 1e-4;
        }
        Some(out)
    }

    fn identity(&self) -> String {
        // Certification names BOTH stages: a status line reporting only one
        // backend would certify inference that actually routes through two.
        format!(
            "cascade(fast={}, precise={}, top_n={})",
            self.fast.identity(),
            self.precise.identity(),
            self.stage2_top_n
        )
    }
}

/// Opt-in cascade installation shared by server and bench startup: when
/// `GANESH_RERANK_FAST_MODEL_DIR` names a loadable model directory and the
/// main reranker also loads, install the cascade as the process-wide backend
/// and return true. When the env is unset, returns false and nothing changes
/// — bit-identical default behavior. A set-but-unloadable directory is a
/// loud operator-visible warning, then the single local reranker continues:
/// silent absence would falsely certify single-model operation, but a hard
/// failure would make a typo'd experiment path fatal to production serving.
pub fn install_from_env() -> bool {
    let fast_dir = match std::env::var("GANESH_RERANK_FAST_MODEL_DIR") {
        Ok(d) if !d.trim().is_empty() => d,
        _ => return false,
    };
    let top_n: usize = std::env::var("GANESH_RERANK_CASCADE_TOP_N")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10);
    let fast = crate::rerank::load_reranker_from(&fast_dir);
    let precise = crate::rerank::load_reranker_from(&crate::rerank::default_model_dir());
    match (fast, precise) {
        (Some(f), Some(p)) => {
            let cascade = CascadeReranker::new(Arc::new(f), Arc::new(p), top_n);
            eprintln!("cascade reranker installed: {}", cascade.identity());
            crate::models::install_reranker(Arc::new(cascade));
            true
        }
        _ => {
            eprintln!(
                "WARNING: GANESH_RERANK_FAST_MODEL_DIR={fast_dir} is set but the cascade could not be assembled \
                 (fast or precise model failed to load) — continuing with the single local reranker"
            );
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct MockReranker {
        id: String,
        scores: Vec<f32>,
        fail: bool,
        /// Records batch sizes the mock was asked to score.
        seen: std::sync::Mutex<Vec<usize>>,
    }

    impl MockReranker {
        fn new(id: &str, scores: Vec<f32>) -> Self {
            MockReranker { id: id.to_string(), scores, fail: false, seen: std::sync::Mutex::new(Vec::new()) }
        }
    }

    impl Reranker for MockReranker {
        fn score_batch(&self, _query: &str, passages: &[String]) -> Option<Vec<f32>> {
            self.seen.lock().unwrap().push(passages.len());
            if self.fail {
                return None;
            }
            // Scores cycle deterministically per position so batch composition
            // is observable in the output.
            Some((0..passages.len()).map(|i| self.scores[i % self.scores.len()]).collect())
        }
        fn identity(&self) -> String {
            self.id.clone()
        }
    }

    fn pool(n: usize) -> Vec<String> {
        (0..n).map(|i| format!("passage {i}")).collect()
    }

    #[test]
    fn stage2_receives_only_top_n() {
        // fast scores descending by position: index 0 highest — top_n picks
        // the FIRST positions deterministically.
        let fast = Arc::new(MockReranker::new("fast-x", vec![10.0, 9.0, 8.0, 7.0, 6.0, 5.0]));
        let precise = Arc::new(MockReranker::new("precise-y", vec![1.0, 2.0]));
        let cascade = CascadeReranker::new(fast.clone(), precise.clone(), 2);
        let out = cascade.score_batch("q", &pool(6)).expect("scored");
        // precise was asked to score exactly 2 passages.
        assert_eq!(precise.seen.lock().unwrap().as_slice(), &[2]);
        // fast scored the full pool.
        assert_eq!(fast.seen.lock().unwrap().as_slice(), &[6]);
        // The two rescored carry exact stage-2 scores (cycled: 1.0, 2.0).
        assert_eq!(out[0], 1.0);
        assert_eq!(out[1], 2.0);
        // Every un-rescored score is strictly below min(s2) - 1.0 = 0.0.
        for &score in &out[2..] {
            assert!(score < 0.0, "un-rescored must stay below the stage-2 floor: {score}");
        }
        // Relative stage-1 order preserved among un-rescored: positions 2,3,4,5
        // had descending stage-1 scores, so output scores must descend.
        for w in out[2..].windows(2) {
            assert!(w[0] > w[1], "stage-1 relative order must be preserved: {:?}", &out[2..]);
        }
    }

    #[test]
    fn monotonic_floor_holds_with_extreme_stage1() {
        // Inverted fast ordering: the last passage scores highest in stage 1
        // but only the first top_n by stage-1 order get rescored.
        let fast = Arc::new(MockReranker::new("f", vec![0.1, 100.0]));
        let precise = Arc::new(MockReranker::new("p", vec![-5.0]));
        let cascade = CascadeReranker::new(fast, precise, 1);
        let out = cascade.score_batch("q", &pool(2)).expect("scored");
        // Passage 1 (stage-1 100.0) was rescored to exactly -5.0; passage 0
        // un-rescored sits strictly below -6.0 even though the precise model
        // never saw it.
        assert_eq!(out[1], -5.0);
        assert!(out[0] < -6.0, "un-rescored below min(s2)-1 even with extreme stage-1: {}", out[0]);
    }

    #[test]
    fn identity_names_both_stages() {
        let fast = Arc::new(MockReranker::new("fast-id", vec![1.0]));
        let precise = Arc::new(MockReranker::new("precise-id", vec![1.0]));
        let cascade = CascadeReranker::new(fast, precise, 7);
        assert_eq!(cascade.identity(), "cascade(fast=fast-id, precise=precise-id, top_n=7)");
    }

    #[test]
    fn stage1_failure_degrades_to_precise_only() {
        let mut fast = MockReranker::new("f", vec![1.0]);
        fast.fail = true;
        let precise = Arc::new(MockReranker::new("p", vec![3.0, 4.0, 5.0]));
        let cascade = CascadeReranker::new(Arc::new(fast), precise.clone(), 1);
        let out = cascade.score_batch("q", &pool(3)).expect("precise fallback");
        // Fallback scored the WHOLE pool with the precise model — exact
        // non-cascade behavior.
        assert_eq!(precise.seen.lock().unwrap().as_slice(), &[3]);
        assert_eq!(out, vec![3.0, 4.0, 5.0]);
    }

    #[test]
    fn unrescored_floor_clears_temporal_boost() {
        // Round-6 regression: the downstream temporal boost (default 1.5) is
        // added to rescored and un-rescored candidates alike. A floor only
        // 1.0 below the minimum stage-2 score lets a temporally matching
        // un-rescored candidate jump above precisely rescored ones — the
        // floor must subtract the boost as well.
        let fast = Arc::new(MockReranker::new("fast-b", vec![10.0, 9.0, 8.0, 7.0, 6.0, 5.0]));
        let precise = Arc::new(MockReranker::new("precise-b", vec![4.0, 4.2]));
        let c = CascadeReranker::new(fast, precise, 2);
        let out = c.score_batch("q", &pool(5)).expect("scores");
        // positions 0,1 rescored to 4.0/4.2; positions 2.. un-rescored.
        let min_rescored = out[0].min(out[1]);
        let boost: f32 = std::env::var("GANESH_TEMPORAL_BOOST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.5);
        for (i, v) in out.iter().enumerate().skip(2) {
            assert!(
                v + boost < min_rescored,
                "un-rescored position {i} plus maximum temporal boost ({}) must stay below the minimum rescored score: {} + {} !< {}",
                boost, v, boost, min_rescored
            );
        }
    }
}
