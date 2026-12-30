use crate::store::{Store, StoreError};
use super::*;

type PassageRow = (String, String, String, String, String, String, String, String, String, String, String, String);


/// Everything the retrieval pipeline reads from SQLite for one query,
/// materialized up front. The server holds its store mutex only while this
/// snapshot is built; cross-encoder reranking, acceptance, and QA verification
/// then run lock-free on plain memory. All field values are byte-identical to
/// what the interleaved implementation read: the same queries, the same
/// `unwrap_or_default` semantics for missing rows.
pub struct CorpusView {
    /// FTS-matched candidates in bm25 rank order.
    pub candidates: Vec<CandidateRow>,
    /// (article_id, title) rows of the sources table.
    pub sources: Vec<(String, String)>,
    /// Document frequency per stemmed token over the whole corpus.
    pub df: std::collections::HashMap<String, usize>,
    /// Total passage count backing `df`.
    pub npass: usize,
    /// The exact hybrid intent plan that sized and ordered this recall pool.
    /// Carrying it in the snapshot keeps fetch, evaluation, debugging and the
    /// server adapter in parity without embedding the query a second time.
    pub plan: crate::search::plan::QueryPlan,
    pub funnel: Option<crate::search::RetrievalFunnel>,
}


#[derive(Clone)]
pub struct CandidateRow {
    pub passage_id: String,
    pub score: f64,
    pub index_text: String,
    pub article_id: String,
    pub revision: String,
    pub section: String,
    pub text: String,
    pub title: String,
    /// Rank in the dense cosine list when this candidate came in through or
    /// was also seen by the embedding retriever (None = pure BM25 hit).
    pub dense_rank: Option<usize>,
    pub occurred_at: String,
    pub source_type: String,
    pub author: String,
    pub claim_key: String,
    pub authority: i64,
    /// Transitive supersession ancestors, computed from FULL revision
    /// metadata (live rows union deletion tombstones) — never from the
    /// truncated retrieval pool, which often lacks the intermediate links
    /// needed to prove ancestry. Lineal relatives (one revision descending
    /// from the other) are resolved evolution, not independent contradictory
    /// evidence — but branches sharing an ancestor remain independent, since
    /// neither descends from the other.
    pub ancestors: std::collections::HashSet<String>,
    /// True when this candidate genuinely lexically matched the query (came
    /// through the bm25 scan), as opposed to dense-floor/hop-2/graph pool
    /// entry. Explicit provenance — deliberately not inferred from the
    /// floating-point score, because high-df terms legitimately score
    /// near-zero.
    pub lexically_matched: bool,
    /// Rank in the BM25 stream when lexically matched (usize::MAX otherwise)
    /// — the exact value fusion already carried; exposed for adaptive-tier
    /// consensus checks (M4-B). Read-only observability, zero behavior change.
    pub bm_rank: usize,
    pub scope: String,
    pub effective_from: String,
    pub effective_until: String,
}




/// Revision component of a passage id (`revision#pN`); used by diversity
/// capping so overlapping windows from one session cannot fill every slot.
/// Per-revision admission decision for diversity-capped selection: true when
/// the revision still has budget and the admission is recorded. Purely a
/// function of the revision count map so the capping rule is unit-testable
/// independent of the retrieval pipeline.
pub(crate) fn rev_cap_admits(counts: &mut std::collections::HashMap<String, usize>, revision: &str, max_per_rev: usize) -> bool {
    let n = counts.entry(revision.to_string()).or_insert(0);
    if *n >= max_per_rev {
        return false;
    }
    *n += 1;
    true
}

type FusionRow = (String, f64, usize, Option<usize>, f64);

/// Wide precision-window ordering. The leading fused hits keep the head of
/// the precise MiniLM window, while the remaining slots rescue a bounded mix
/// of evidence classes that RRF systematically strands below it: up to two
/// strong pure-dense paraphrases, up to three temporal-window reserve rows,
/// and up to two MultiHop/PreferenceInference hop-2 bridges. Those class caps
/// share one total rescue budget of at most precise_n / 3 rows. Frozen
/// top_k <= 3 retrieval uses the historical quota ordering unchanged, bit for
/// bit.
fn wide_precision_order(
    quota: Vec<FusionRow>,
    temporalq: Vec<FusionRow>,
    hop2q: Vec<FusionRow>,
    rest: Vec<FusionRow>,
    top_k: usize,
    precise_n: usize,
    plan: &crate::search::plan::QueryPlan,
) -> Vec<FusionRow> {
    if top_k <= 3 {
        let mut out = quota;
        out.extend(temporalq);
        out.extend(hop2q);
        out.extend(rest);
        return out;
    }

    let dense_candidates: Vec<FusionRow> = quota
        .iter()
        .filter(|r| r.2 == usize::MAX && r.3.is_some_and(|rank| rank < 3))
        .cloned()
        .collect();
    let temporal_candidates: Vec<FusionRow> = temporalq.iter().take(3).cloned().collect();
    let hop_candidates: Vec<FusionRow> = if matches!(
        plan.intent,
        crate::search::plan::QueryIntent::MultiHop
            | crate::search::plan::QueryIntent::PreferenceInference
    ) {
        hop2q.iter().take(2).cloned().collect()
    } else {
        Vec::new()
    };

    let rescue_cap = precise_n / 3;
    let mut quota_rest = quota;
    let mut promoted: Vec<FusionRow> = Vec::new();
    let head: Vec<FusionRow>;
    loop {
        let head_n = precise_n.saturating_sub(promoted.len()).min(quota_rest.len());
        let candidate_head: Vec<FusionRow> = quota_rest[..head_n].to_vec();
        let head_ids: std::collections::HashSet<&str> = candidate_head.iter().map(|r| r.0.as_str()).collect();
        let mut next: Vec<FusionRow> = Vec::new();
        for round in 0..3 {
            for class in 0..3 {
                if next.len() >= rescue_cap {
                    break;
                }
                let (source, limit) = match class {
                    0 => (&dense_candidates, 2),
                    1 => (&temporal_candidates, 3),
                    _ => (&hop_candidates, 2),
                };
                if round >= limit {
                    continue;
                }
                if let Some(row) = source.iter().filter(|r| !head_ids.contains(r.0.as_str())).nth(round) {
                    if !next.iter().any(|r| r.0 == row.0) {
                        next.push(row.clone());
                    }
                }
            }
        }
        if next.iter().map(|r| r.0.as_str()).eq(promoted.iter().map(|r| r.0.as_str())) {
            head = candidate_head;
            break;
        }
        promoted = next;
    }
    let head_len = head.len();
    quota_rest.drain(..head_len);
    let mut seen: std::collections::HashSet<String> = head.iter().map(|r| r.0.clone()).collect();
    for row in &promoted {
        seen.insert(row.0.clone());
    }

    let mut out = head;
    out.extend(promoted);
    for group in [quota_rest, temporalq, hop2q, rest] {
        for row in group {
            if seen.insert(row.0.clone()) {
                out.push(row);
            }
        }
    }
    out
}

/// Deterministic salient-entity extraction for hop-2 expansion: capitalized
/// mid-sentence tokens (skipping sentence-initial position heuristically),
/// 4-digit years, and ISO dates, minus anything already in the query. Purely
/// lexical, zero LLM.
pub fn salient_entities(text: &str, query_tokens: &std::collections::HashSet<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (pos, raw) in text.split_whitespace().enumerate() {
        let tok = raw.trim_matches(|c: char| !c.is_alphanumeric());
        if tok.len() < 2 {
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        if query_tokens.contains(&lower) {
            continue;
        }
        let is_year = tok.len() == 4 && tok.bytes().all(|b| b.is_ascii_digit()) && tok.starts_with(['1', '2']);
        let is_capital = tok.chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false) && pos > 0;
        if (is_year || is_capital) && !out.contains(&lower) {
            out.push(lower);
        }
        if out.len() >= 12 {
            break;
        }
    }
    out
}


pub(crate) fn eligible_passage_count(store: &Store, eligible_revs: &std::collections::HashMap<String, crate::store::RevisionMeta>) -> Result<usize, StoreError> {
    let revisions: Vec<&str> = eligible_revs.keys().map(String::as_str).collect();
    let mut total = 0usize;
    for chunk in revisions.chunks(500) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT COUNT(*) FROM passages WHERE revision IN ({marks})");
        let params: Vec<&dyn rusqlite::types::ToSql> = chunk.iter().map(|r| r as &dyn rusqlite::types::ToSql).collect();
        let count: i64 = store.conn.query_row(&sql, params.as_slice(), |row| row.get(0))?;
        total += count as usize;
    }
    Ok(total)
}

impl CorpusView {
    /// Runs every SQLite read the pipeline needs. `terms` are the already-
    /// normalized query terms (the FTS MATCH expression derives from them).
    /// Eligibility (M2): only passages whose revision is visible to the
    /// caller's projects, inside its effective window at `as_of`, and not
    /// superseded in scope enter EITHER retriever — lexical or dense — so no
    /// restricted or retired candidate can ever reach the reranker.
    pub fn fetch(
        store: &Store,
        terms: &[String],
        qvec: Option<&[f32]>,
        cfg: &RetrievalConfig,
        projects: &[String],
        as_of: &str,
        query_scope: &str,
    ) -> Result<Option<CorpusView>, StoreError> {
        Self::fetch_with_temporal(store, terms, qvec, cfg, projects, as_of, query_scope, None, crate::search::plan::QueryPlan::narrow())
    }

    /// Fetch with an optional soft temporal recall window. The window only
    /// reserves already lexical/dense-matched candidates for reranking; it is
    /// never a hard filter.
    #[allow(clippy::too_many_arguments)]
    pub fn fetch_with_temporal(
        store: &Store,
        terms: &[String],
        qvec: Option<&[f32]>,
        cfg: &RetrievalConfig,
        projects: &[String],
        as_of: &str,
        query_scope: &str,
        temporal_window: Option<&crate::temporal::TemporalWindow>,
        plan: crate::search::plan::QueryPlan,
    ) -> Result<Option<CorpusView>, StoreError> {
        Self::fetch_with_temporal_traced(store, terms, qvec, cfg, projects, as_of, query_scope, temporal_window, plan, None)
    }

    /// Traced twin of `fetch_with_temporal`: identical retrieval, plus an
    /// empty-recall funnel preservation channel. An empty recall — zero
    /// eligible revisions, or zero fused candidates — is itself funnel
    /// evidence: the dense scan may genuinely have EXECUTED and found
    /// nothing, the store may be a model mismatch, or the embedder may be
    /// missing. When `cfg.capture_funnel` is on and the recall comes back
    /// empty, the partially built funnel is moved into `empty_funnel` so
    /// debug callers report the typed truth instead of a default
    /// `NotRequested` shell. Zero extra work when capture is off.
    #[allow(clippy::too_many_arguments)]
    pub fn fetch_with_temporal_traced(
        store: &Store,
        terms: &[String],
        qvec: Option<&[f32]>,
        cfg: &RetrievalConfig,
        projects: &[String],
        as_of: &str,
        query_scope: &str,
        temporal_window: Option<&crate::temporal::TemporalWindow>,
        plan: crate::search::plan::QueryPlan,
        mut empty_funnel: Option<&mut crate::search::RetrievalFunnel>,
    ) -> Result<Option<CorpusView>, StoreError> {
        let recall_timer = crate::profiling::timer(crate::profiling::Stage::FetchFtsDense);
        let eligibility_timer = crate::profiling::timer(crate::profiling::Stage::Eligibility);
        let mut funnel = cfg.capture_funnel.then(crate::search::RetrievalFunnel::default);
        let eligible_revs = crate::store::eligible_revisions(store, projects, as_of, query_scope)?;
        drop(eligibility_timer);
        if eligible_revs.is_empty() {
            // Nothing was ever eligible: recall genuinely never ran, so the
            // preserved funnel honestly reports zero eligibility and
            // `NotRequested` dense execution.
            if let Some(f) = funnel.take() {
                if let Some(slot) = empty_funnel.as_mut() {
                    **slot = f;
                }
            }
            return Ok(None);
        }
        if let Some(f) = funnel.as_mut() {
            f.eligible_revisions = eligible_revs.len();
        }

        // ---- lexical recall: BM25 over FTS5, overfetched then filtered ----
        // Access-correct scanning: SQLite orders the FTS matches, while Rust
        // consumes that ordered row stream and applies eligibility before
        // admission. A fixed pre-filter SQL LIMIT would let ineligible
        // (hidden, revoked, superseded) hits crowd out permitted evidence.
        // Iteration breaks only after enough ELIGIBLE winners fill the
        // candidate budget; it is not a capped pre-filtered SQL scan.
        let q = fts_query(terms);
        // Temporal queries overfetch the lexical stream so an in-window hit
        // ranked just beyond the selected candidate budget can still claim
        // its small reserve below. Wide-only: frozen top_k = 3 never parses
        // a temporal window, so its candidate stream is unchanged.
        let bm25_budget = if cfg.top_k > 3 && temporal_window.is_some() {
            cfg.candidate_limit.saturating_mul(4).max(cfg.candidate_limit)
        } else {
            cfg.candidate_limit
        };
        let lexical_timer = crate::profiling::timer(crate::profiling::Stage::LexicalBm25);
        let mut stmt = store.conn.prepare(
            "SELECT f.passage_id, bm25(passages_fts) AS score, p.revision FROM passages_fts f
             JOIN passages p ON p.id = f.passage_id
             WHERE passages_fts MATCH ?1
             ORDER BY score ASC, f.passage_id ASC",
        )?;
        let mut bm25_hits: Vec<(String, f64)> = Vec::new();
        let mut bm25_rev: std::collections::HashMap<String, String> = std::collections::HashMap::new();
        let rows = stmt.query_map(rusqlite::params![q], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?, row.get::<_, String>(2)?))
        })?;
        for row in rows {
            let row = row?;
            if eligible_revs.contains_key(&row.2) {
                bm25_rev.insert(row.0.clone(), row.2.clone());
                bm25_hits.push((row.0, row.1));
                if bm25_hits.len() >= bm25_budget {
                    break;
                }
            }
        }

        drop(lexical_timer);
        if let Some(f) = funnel.as_mut() {
            f.lexical_ids = bm25_hits.iter().map(|(pid, _)| pid.clone()).collect();
        }

        // ---- dense recall: cosine over eligible embeddings only ----
        let mut dense_order: Vec<String> = Vec::new();
        // Typed execution truth at the scan boundary: the funnel must
        // distinguish an intentionally skipped scan (no embedding requested)
        // from a skipped scan caused by a vector-space mismatch or a missing
        // matrix — all three produce empty dense_ids but only the first is
        // by design. `dense_ran` reports exactly `Executed` now: a mismatched
        // store never scanned anything, so it must not look like it did.
        let mut dense_execution = crate::search::funnel::DenseExecution::NotRequested;
        if !crate::embed::available() {
            dense_execution = crate::search::funnel::DenseExecution::EmbedderUnavailable;
        } else if let Some(qvec) = qvec {
            // Dense recall uses the RAW query embedded by the caller BEFORE
            // the store lock is taken: bge-small expects natural text with
            // question structure and word order intact, matching how passages
            // are embedded. Stemmed/alphabetized term-soup destroys both.
            // Generation-keyed dense matrix cache (issue #228): the flat
            // vectors are scanned slice-wise with zero per-row heap
            // allocation. Row order is the SQLite scan order the uncached
            // path used, so the stable sort below breaks ties identically.
            // Score by matrix row index first: cloning every passage id at
            // 50k rows was pure allocation waste. The stable descending
            // sort preserves scan order for ties exactly as the pre-change
            // implementation did, and ids are cloned only for the final
            // candidate-limit winners.
            let dense_timer = crate::profiling::timer(crate::profiling::Stage::DenseScan);
            let matrix = store.dense_matrix();
            if let Some(m) = matrix.as_ref() {
                let mut scored: Vec<(f32, usize)> = Vec::new();
                for (row_index, (_pid, rev, start, len)) in m.rows.iter().enumerate() {
                    if !eligible_revs.contains_key(rev) {
                        continue;
                    }
                    let slice = &m.flat[*start..*start + *len];
                    scored.push((crate::embed::dot(qvec, slice), row_index));
                }
                scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
                dense_order = scored
                    .into_iter()
                    .take(cfg.candidate_limit)
                    .map(|(_, row_index)| m.rows[row_index].0.clone())
                    .collect();
                dense_execution = crate::search::funnel::DenseExecution::Executed;
            } else if !store.embedding_space_matches_active() {
                dense_execution = crate::search::funnel::DenseExecution::ModelMismatch;
            } else {
                dense_execution = crate::search::funnel::DenseExecution::MatrixUnavailable;
            }
            drop(dense_timer);
        }

        if let Some(f) = funnel.as_mut() {
            f.dense_ids = dense_order.clone();
            f.dense_execution = dense_execution;
            f.dense_ran = dense_execution == crate::search::funnel::DenseExecution::Executed;
        }

        drop(recall_timer);

        // Observability SQL is never part of the fetch hot path: the passage
        // count exists purely for funnel reporting, so it must not inflate
        // fetch_fts_dense_ms even when profiling is enabled.
        if let Some(f) = funnel.as_mut() {
            f.eligible_passages = eligible_passage_count(store, &eligible_revs)?;
        }

        // Graph expansion timing only exists when expansion genuinely runs —
        // starting the timer unconditionally would report a zero-work stage
        // on every legacy narrow read. Both feature env vars are resolved
        // exactly once here and shared by the timer guard and the expansion
        // arms below: no duplicate `format!` allocation on the hot path.
        let hop2_enabled = mem_brand::env_var("HOP2").ok().as_deref() == Some("1");
        let graph_enabled = mem_brand::env_var("ENTITY_GRAPH").ok().as_deref() == Some("1");
        let graph_expand_timer = if (hop2_enabled || graph_enabled) && cfg.top_k > 3 && !bm25_hits.is_empty() {
            crate::profiling::timer(crate::profiling::Stage::GraphExpand)
        } else {
            None
        };

        // ---- lightweight local 2-hop entity expansion (workstream 2D) ----
        // Conversational/multi-hop mode only (top_k > 3, so strict top_k = 3
        // factual gates stay bit-identical): extract salient non-query entity
        // terms from the hop-1 top-3 lexical passages, run ONE local lexical
        // expansion query, and admit up to 10 connected eligible passages
        // into the fusion pool at a floor rank — the cross-encoder decides
        // whether they matter, recall is what improves.
        let mut hop2_pids: Vec<String> = Vec::new();
        // Measured on 2-conv LoCoMo dev (dev2.json): cat1 R@10 flat at 27.9%
        // with expansion active — the dominant cat1 failure mode is upstream
        // (wh-form past-tense aggregation queries die in retrieval/acceptance
        // before expansion can matter), so the expansion pass is opt-in via
        // MEM_HOP2=1 rather than default: no recall lift, real latency cost.
        if hop2_enabled && cfg.top_k > 3 && !bm25_hits.is_empty() {
            let top3: Vec<String> = bm25_hits.iter().take(3).map(|(p, _)| p.clone()).collect();
            let mut entity_terms: Vec<String> = Vec::new();
            if !top3.is_empty() {
                let marks = top3.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!(
                    "SELECT p.id, p.text FROM passages p WHERE p.id IN ({marks})"
                );
                let mut estmt = store.conn.prepare(&sql)?;
                let params: Vec<&dyn rusqlite::types::ToSql> = top3.iter().map(|p| p as &dyn rusqlite::types::ToSql).collect();
                let erows = estmt.query_map(params.as_slice(), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                let query_tokens: std::collections::HashSet<String> = terms.iter().cloned().collect();
                for row in erows {
                    let row = row?;
                    for ent in salient_entities(&row.1, &query_tokens) {
                        if !entity_terms.contains(&ent) {
                            entity_terms.push(ent);
                        }
                    }
                }
            }
            entity_terms.truncate(6);
            if !entity_terms.is_empty() {
                let eq = entity_terms
                    .iter()
                    .map(|t| format!("\"{t}\""))
                    .collect::<Vec<_>>()
                    .join(" OR ");
                let mut xstmt = store.conn.prepare(
                    "SELECT f.passage_id, bm25(passages_fts) AS score, p.revision FROM passages_fts f
                     JOIN passages p ON p.id = f.passage_id
                     WHERE passages_fts MATCH ?1
                     ORDER BY score ASC, f.passage_id ASC
                     LIMIT 40",
                )?;
                let xrows = xstmt.query_map(rusqlite::params![eq], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?, row.get::<_, String>(2)?))
                })?;
                let direct: std::collections::HashSet<String> =
                    bm25_hits.iter().map(|(p, _)| p.clone()).collect();
                for row in xrows {
                    let row = row?;
                    if hop2_pids.len() >= 10 {
                        break;
                    }
                    if eligible_revs.contains_key(&row.2) && !direct.contains(&row.0) {
                        hop2_pids.push(row.0);
                    }
                }
            }
        }

        if let Some(f) = funnel.as_mut() {
            f.hop2_ids = hop2_pids.clone();
        }

        // ---- SQLite entity-passage graph expansion (borrow-3, zero-LLM) ----
        // Conversational/multi-hop mode only (top_k > 3 — strict top_k = 3
        // factual gates stay bit-identical). Salient entities of the query
        // plus hop-1 top-3 passages select passages from DIFFERENT revisions
        // sharing at least one entity — structured cross-session evidence
        // linking rather than full-text expansion. Injected at fusion floor
        // like hop-2: recall material for the cross-encoder, never outranking
        // direct evidence on fusion score alone.
        let mut graph_pids: Vec<String> = Vec::new();
        // Env-gated off pending dev measurement (borrow-3 acceptance rule:
        // default-on only if multi-hop/multi-session recall improves without
        // hurting single-hop, cat-5 abstention, or latency).
        if graph_enabled && cfg.top_k > 3 && !bm25_hits.is_empty() {
            // Seed entities come from hop-1 top passages only: the raw query
            // string is not in scope here (fetch sees stemmed terms), and
            // query-entity matches are already direct retrieval hits — the
            // graph's value is the second hop.
            let query_tokens: std::collections::HashSet<String> = terms.iter().cloned().collect();
            let mut seed_ents: Vec<String> = Vec::new();
            let top3: Vec<String> = bm25_hits.iter().take(3).map(|(p, _)| p.clone()).collect();
            if !top3.is_empty() {
                let marks = top3.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!("SELECT p.id, p.text FROM passages p WHERE p.id IN ({marks})");
                let mut estmt = store.conn.prepare(&sql)?;
                let params: Vec<&dyn rusqlite::types::ToSql> = top3.iter().map(|p| p as &dyn rusqlite::types::ToSql).collect();
                let erows = estmt.query_map(params.as_slice(), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })?;
                for row in erows {
                    let row = row?;
                    for ent in salient_entities(&row.1, &query_tokens) {
                        if !seed_ents.contains(&ent) {
                            seed_ents.push(ent);
                        }
                    }
                }
            }
            seed_ents.truncate(8);
            if !seed_ents.is_empty() {
                let marks = seed_ents.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                // Count shared entities per candidate passage; require >= 2
                // shared entities when the seed set is large enough to mean
                // something, else 1. Prefer passages from revisions not already
                // in the direct hit set — cross-session links are the point.
                let sql = format!(
                    "SELECT pe.passage_id, COUNT(DISTINCT pe.entity) AS shared, p.revision FROM passage_entities pe
                     JOIN passages p ON p.id = pe.passage_id
                     WHERE pe.entity IN ({marks}) GROUP BY pe.passage_id ORDER BY shared DESC, pe.passage_id ASC LIMIT 60"
                );
                let mut gstmt = store.conn.prepare(&sql)?;
                let params: Vec<&dyn rusqlite::types::ToSql> = seed_ents.iter().map(|e| e as &dyn rusqlite::types::ToSql).collect();
                let grows = gstmt.query_map(params.as_slice(), |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?, row.get::<_, String>(2)?))
                })?;
                let direct: std::collections::HashSet<String> = bm25_hits.iter().map(|(p, _)| p.clone()).collect();
                let direct_revs: std::collections::HashSet<String> = bm25_hits.iter().take(5).filter_map(|(p, _)| bm25_rev.get(p).cloned()).collect();
                let min_shared: i64 = if seed_ents.len() >= 3 { 2 } else { 1 };
                let mut cross: Vec<String> = Vec::new();
                let mut same: Vec<String> = Vec::new();
                for row in grows {
                    let (pid, shared, rev) = row?;
                    if shared < min_shared || direct.contains(&pid) {
                        continue;
                    }
                    if !eligible_revs.contains_key(&rev) {
                        continue;
                    }
                    if direct_revs.contains(&rev) {
                        same.push(pid);
                    } else {
                        cross.push(pid);
                    }
                }
                for pid in cross.into_iter().chain(same) {
                    if graph_pids.len() >= 10 {
                        break;
                    }
                    graph_pids.push(pid);
                }
            }
        }

        if let Some(f) = funnel.as_mut() {
            f.graph_expanded_ids = graph_pids.clone();
        }

        drop(graph_expand_timer);

        // ---- reciprocal rank fusion of the two recall lists ----
        let fusion_timer = crate::profiling::timer(crate::profiling::Stage::Fusion);
        const RRF_K: f64 = 60.0;
        let mut rrf: std::collections::HashMap<String, (f64, usize, Option<usize>, f64)> = std::collections::HashMap::new();
        for (rank, (pid, score)) in bm25_hits.iter().enumerate() {
            rrf.insert(pid.clone(), (1.0 / (RRF_K + rank as f64 + 1.0), rank, None, *score));
        }
        for (rank, pid) in dense_order.iter().enumerate() {
            rrf.entry(pid.clone())
                .and_modify(|e| {
                    e.0 += 1.0 / (RRF_K + rank as f64 + 1.0);
                    e.2 = Some(rank);
                })
                .or_insert((1.0 / (RRF_K + rank as f64 + 1.0), usize::MAX, Some(rank), 0.0));
        }
        // Hop-2 expansion passages enter fusion at the floor: present in the
        // pool for the cross-encoder, never outranking direct lexical/dense
        // evidence on fusion score alone.
        for pid in &hop2_pids {
            rrf.entry(pid.clone()).or_insert((1.0 / (RRF_K + 500.0), usize::MAX, None, 0.0));
        }
        for pid in &graph_pids {
            rrf.entry(pid.clone()).or_insert((1.0 / (RRF_K + 500.0), usize::MAX, None, 0.0));
        }
        let mut fused: Vec<(String, f64, usize, Option<usize>, f64)> = rrf
            .into_iter()
            .map(|(pid, (s, brank, drank, bm))| (pid, s, brank, drank, bm))
            .collect();
        fused.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.2.cmp(&b.2))
                .then(a.0.cmp(&b.0))
        });
        // Quota-protected hybrid recall: pure RRF truncation lets dense
        // semantic neighbors evict strong BM25 exact-fact hits when the query
        // is topically narrow (the v4 pool-25 regression). Guarantee a
        // protected floor of the top-15 BM25 and top-15 dense candidates
        // (deduplicated), then fill any remaining capacity in fused RRF
        // order. Retriever-independent exact evidence can never be crowded
        // out by semantic similarity alone.
        const PROTECT: usize = 15;
        let mut protected: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (pid, _) in bm25_hits.iter().take(PROTECT) {
            protected.insert(pid.clone());
        }
        let dense_protect = if cfg.top_k > 3 && plan.intent == crate::search::plan::QueryIntent::PreferenceInference {
            20
        } else {
            PROTECT
        };
        for pid in dense_order.iter().take(dense_protect) {
            protected.insert(pid.clone());
        }
        // Hop-2 expansion passages carry a small reserved quota of their own:
        // entering fusion at the floor rank otherwise leaves them permanently
        // crowded out of the rerank pool in lexically dense conversational
        // corpora, which is exactly where multi-hop evidence lives. The
        // cross-encoder still decides whether they matter — recall is what
        // the quota protects.
        const HOP2_RESERVE: usize = 6;
        const TEMPORAL_RESERVE: usize = 8;
        let hop2_set: std::collections::HashSet<String> = hop2_pids.iter().cloned().collect();
        let mut temporal_set: std::collections::HashSet<String> = std::collections::HashSet::new();
        if cfg.top_k > 3 {
            if let Some(window) = temporal_window {
                let ids: Vec<String> = fused.iter().map(|x| x.0.clone()).collect();
                if !ids.is_empty() {
                    let mut occurred: std::collections::HashMap<String, String> = std::collections::HashMap::new();
                    for chunk in ids.chunks(500) {
                        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                        let sql = format!("SELECT p.id, COALESCE(r.occurred_at,'') FROM passages p JOIN revisions r ON r.revision = p.revision WHERE p.id IN ({marks})");
                        let mut stmt = store.conn.prepare(&sql)?;
                        let params: Vec<&dyn rusqlite::types::ToSql> = chunk.iter().map(|p| p as &dyn rusqlite::types::ToSql).collect();
                        let rows = stmt.query_map(params.as_slice(), |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
                        for row in rows {
                            let (pid, occ) = row?;
                            occurred.insert(pid, occ);
                        }
                    }
                    // `fused` is already score-ranked by the RRF/BM25/dense
                    // fusion order, so taking in-window candidates in that
                    // order is the soft quota's score ranking.
                    for item in &fused {
                        if temporal_set.len() >= TEMPORAL_RESERVE { break; }
                        if occurred.get(&item.0).is_some_and(|occ| crate::search::temporal_in_window(occ, window)) {
                            temporal_set.insert(item.0.clone());
                        }
                    }
                }
            }
        }
        let mut quota: Vec<(String, f64, usize, Option<usize>, f64)> = Vec::new();
        let mut temporalq: Vec<(String, f64, usize, Option<usize>, f64)> = Vec::new();
        let mut hop2q: Vec<(String, f64, usize, Option<usize>, f64)> = Vec::new();
        let mut rest: Vec<(String, f64, usize, Option<usize>, f64)> = Vec::new();
        for item in fused.into_iter() {
            if protected.contains(&item.0) {
                quota.push(item);
            } else if temporal_set.contains(&item.0) {
                temporalq.push(item);
            } else if hop2_set.contains(&item.0) && hop2q.len() < HOP2_RESERVE {
                hop2q.push(item);
            } else {
                rest.push(item);
            }
        }
        let mut fused = wide_precision_order(quota, temporalq, hop2q, rest, cfg.top_k, crate::rerank::wide_precise_rerank_n(), &plan);
        if let Some(f) = funnel.as_mut() {
            f.fused_pre_truncate_ids = fused.iter().map(|row| row.0.clone()).collect();
        }
        fused.truncate(cfg.candidate_limit);
        drop(fusion_timer);
        if fused.is_empty() {
            // Recall RAN and found nothing: the preserved funnel carries the
            // real eligibility counts, the typed dense execution status and
            // every recall-stage id set exactly as they were measured.
            if let Some(f) = funnel.take() {
                if let Some(slot) = empty_funnel.as_mut() {
                    **slot = f;
                }
            }
            return Ok(None);
        }

        // Hydrate the fused candidates first, then resolve chain lineage
        // ONLY for their distinct revisions: the full-store ancestor
        // materialization was quadratic on correction-heavy corpora while
        // this loop never inspects ancestry for anything outside the
        // truncated pool. Lineage still comes from the store's full
        // revision linkage — the truncated pool can never prove ancestry on
        // its own.
        let mut hydrated = Vec::new();
        for (passage_id, _rrf_score, _bm_rank, dense_rank, bm25_score) in fused {
            // Hydration accelerates through passage_fts_map, but the map is
            // a derived cache: a stale in-session entry must never hydrate
            // the WRONG row (the `f.passage_id = p.id` identity guard makes
            // a stale rowid miss rather than misjoin) and must never make an
            // intact passage unsearchable. On a miss the identity-inherent
            // direct join — a full virtual-table scan, exactly why the map
            // exists — is the correct degradation: slow, never wrong.
            let cols = "f.index_text, p.revision, p.section, p.text, r.article_id, s.title,
                            COALESCE(r.occurred_at,''), r.source_type, r.author,
                            COALESCE(r.scope,''), COALESCE(r.effective_from,''), COALESCE(r.effective_until,'')";
            let read_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<PassageRow> {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?, row.get(10)?, row.get(11)?))
            };
            let fast = format!(
                "SELECT {cols}
                     FROM passages p
                     JOIN revisions r ON p.revision = r.revision
                     JOIN sources s ON r.article_id = s.article_id
                     JOIN passage_fts_map m ON m.passage_id = p.id
                     JOIN passages_fts f ON f.rowid = m.fts_rowid
                     WHERE p.id = ?1 AND f.passage_id = p.id"
            );
            let row: PassageRow = match store
                .conn
                .query_row(&fast, rusqlite::params![passage_id], read_row)
            {
                Ok(row) => row,
                Err(rusqlite::Error::QueryReturnedNoRows) => {
                    let fallback = format!(
                        "SELECT {cols}
                             FROM passages p
                             JOIN revisions r ON p.revision = r.revision
                             JOIN sources s ON r.article_id = s.article_id
                             JOIN passages_fts f ON f.passage_id = p.id
                             WHERE p.id = ?1"
                    );
                    store
                        .conn
                        .query_row(&fallback, rusqlite::params![passage_id], read_row)?
                }
                Err(e) => return Err(e.into()),
            };
            hydrated.push((passage_id, dense_rank, bm25_score, _bm_rank, row));
        }
        let chain_ancestors = crate::store::chain_ancestors_for(
            store,
            hydrated.iter().map(|(_, _, _, _, row): &(_, _, _, _, PassageRow)| row.1.as_str()),
        )?;
        let mut candidates = Vec::new();
        for (passage_id, dense_rank, bm25_score, _bm_rank, row) in hydrated {
            let (index_text, revision, section, text, article_id, title, occurred, stype, author, scope, eff_from, eff_until) = row;
            let (claim_key, authority) = eligible_revs
                .get(&revision)
                .map(|m| (m.claim_key.clone(), m.authority))
                .unwrap_or_default();
            let ancestors = chain_ancestors.get(&revision).cloned().unwrap_or_default();
            candidates.push(CandidateRow {
                passage_id,
                score: bm25_score,
                index_text,
                article_id,
                revision,
                section,
                text,
                title,
                dense_rank,
                occurred_at: occurred,
                source_type: stype,
                author,
                claim_key,
                authority,
                ancestors,
                lexically_matched: _bm_rank != usize::MAX,
                bm_rank: _bm_rank,
                scope,
                effective_from: eff_from,
                effective_until: eff_until,
            });
        }
        if candidates.is_empty() {
            if let Some(f) = funnel.take() {
                if let Some(slot) = empty_funnel.as_mut() {
                    **slot = f;
                }
            }
            return Ok(None);
        }
        // One-access-decision statistics: corpus statistics (document
        // frequencies, source title inventory) are computed over the
        // caller-ELIGIBLE rows only. Global statistics would let hidden
        // corpus composition shift IDF-weighted acceptance — a behavioral
        // side channel even though no restricted text is returned.
        // Source inventory keyed on ELIGIBILITY, not candidate membership:
        // titles drive subject detection in acceptance, and making that
        // vocabulary rank-dependent would let acceptance behavior flip based
        // on which articles happened to make the candidate cut. Still a
        // caller-visible subset — never the whole corpus.
        let eligible_articles: std::collections::HashSet<String> = eligible_revs
            .values()
            .map(|m| m.article_id.clone())
            .collect();
        let mut sources = Vec::new();
        let mut stmt = store.conn.prepare("SELECT article_id, title FROM sources")?;
        let source_rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        for row in source_rows {
            let row = row?;
            if eligible_articles.contains(&row.0) {
                sources.push(row);
            }
        }
        // Corpus statistics are exact for the caller-visible corpus, but
        // computed only for this query's terms. The FTS inverted index supplies
        // the matching row set per term; filtering by the already-computed
        // eligible revision map preserves the same access boundary without
        // scanning every indexed word in the store.
        let mut npass = 0usize;
        {
            let counts = store.passage_counts();
            if let Some(c) = counts.as_ref() {
                npass = eligible_revs
                    .keys()
                    .map(|rev| c.counts.get(rev).copied().unwrap_or(0))
                    .sum();
            }
        }
        let mut df: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let unique_terms: std::collections::BTreeSet<&String> = terms.iter().collect();
        for term in unique_terms {
            let mut count = 0usize;
            let pattern = format!("\"{}\"", term.replace('"', ""));
            if term.is_ascii() {
                // ASCII query/index terms are already lowercase by construction,
                // so unicode61 case/diacritic folding cannot widen this row set.
                let mut stmt = store.conn.prepare(
                    "SELECT f.passage_id, p.revision FROM passages_fts f JOIN passages p ON f.passage_id = p.id WHERE passages_fts MATCH ?1"
                )?;
                let rows = stmt.query_map(rusqlite::params![pattern], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
                let mut seen = std::collections::HashSet::new();
                for row in rows {
                    let row = row?;
                    if eligible_revs.contains_key(&row.1) && seen.insert(row.0) {
                        count += 1;
                    }
                }
            } else {
                let mut stmt = store.conn.prepare(
                    "SELECT f.passage_id, f.index_text, p.revision FROM passages_fts f JOIN passages p ON f.passage_id = p.id WHERE passages_fts MATCH ?1"
                )?;
                let rows = stmt.query_map(rusqlite::params![pattern], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?)))?;
                let mut seen = std::collections::HashSet::new();
                for row in rows {
                    let row = row?;
                    // FTS5's unicode61 tokenizer folds diacritics, so the
                    // inverted-index row set is a superset for accented
                    // terms. Filter the stored stemmed index text by exact
                    // whitespace token before counting; this preserves the
                    // pre-optimization scan semantics exactly while still
                    // scanning only the folded-match superset.
                    if eligible_revs.contains_key(&row.2) && row.1.split_whitespace().any(|tok| tok == term) && seen.insert(row.0) {
                        count += 1;
                    }
                }
            }
            df.insert(term.clone(), count);
        }
        if let Some(f) = funnel.as_mut() {
            f.pool_ids = candidates.iter().map(|c| c.passage_id.clone()).collect();
        }
        Ok(Some(CorpusView { candidates, sources, df, npass, plan, funnel }))
    }
}

#[cfg(test)]
mod wide_precision_order_tests {
    use super::{wide_precision_order, FusionRow};
    use crate::search::plan::{plan_query, QueryPlan};

    fn row(id: &str) -> FusionRow {
        (id.to_string(), 0.0, usize::MAX, None, 0.0)
    }

    fn dense_row(id: &str, dense_rank: usize) -> FusionRow {
        (id.to_string(), 0.0, usize::MAX, Some(dense_rank), 0.0)
    }

    fn weak_bm_dense_row(id: &str, dense_rank: usize) -> FusionRow {
        (id.to_string(), 0.0, 5, Some(dense_rank), 0.0)
    }

    fn rows(prefix: &str, n: usize) -> Vec<FusionRow> {
        (0..n).map(|i| row(&format!("{prefix}{i}"))).collect()
    }

    fn ids(rows: &[FusionRow]) -> Vec<&str> {
        rows.iter().map(|r| r.0.as_str()).collect()
    }

    #[test]
    fn wide_temporal_hits_enter_precise_window_after_quota_head() {
        for precise_n in [12, 6] {
            let ordered = wide_precision_order(rows("q", 20), rows("t", 5), rows("h", 2), rows("r", 2), 10, precise_n, &QueryPlan::narrow());
            let ids = ids(&ordered);
            let reserve = (precise_n / 3).min(3);
            let head = precise_n - reserve;
            for (i, id) in ids.iter().enumerate().take(head) {
                assert_eq!(*id, format!("q{i}"));
            }
            for k in 0..reserve {
                assert_eq!(ids[head + k], format!("t{k}"));
            }
            let temporal_pos = ids.iter().position(|id| *id == "t0").unwrap();
            assert!(temporal_pos < precise_n, "temporal hit must enter positions 0..{precise_n}: {ids:?}");
            assert_eq!(ids[precise_n], format!("q{head}"));
        }
    }

    #[test]
    fn dense_paraphrase_temporal_and_multihop_bridge_land_inside_precise_window() {
        let mut quota = rows("q", 20);
        quota[10] = dense_row("q10", 0);
        quota[11] = dense_row("q11", 2);
        let plan = plan_query("what do both friends enjoy?", 10);
        assert_eq!(plan.intent, crate::search::plan::QueryIntent::MultiHop);
        let ordered = wide_precision_order(quota, rows("t", 2), rows("h", 3), rows("r", 2), 10, 12, &plan);
        let ids = ids(&ordered);
        for id in ["q10", "q11", "t0", "h0"] {
            let pos = ids.iter().position(|x| *x == id).unwrap_or_else(|| panic!("missing {id}: {ids:?}"));
            assert!(pos < 12, "{id} must receive a real MiniLM score inside positions 0..12, got {pos}: {ids:?}");
        }
        assert_eq!(&ids[..8], ["q0", "q1", "q2", "q3", "q4", "q5", "q6", "q7"], "core fused head stays first");
    }

    #[test]
    fn list_without_rescue_preserves_full_precision_window_quota() {
        let plan = plan_query("what activities did they do?", 10);
        assert_eq!(plan.intent, crate::search::plan::QueryIntent::ListOrCount);
        let ordered = wide_precision_order(rows("q", 20), vec![], rows("h", 3), rows("r", 2), 10, 12, &plan);
        let ids = ids(&ordered);
        let expected: Vec<String> = (0..12).map(|i| format!("q{i}")).collect();
        assert_eq!(&ids[..12], expected.iter().map(String::as_str).collect::<Vec<_>>(), "ListOrCount must not evict top RRF hits for hop-2 rows");
    }

    #[test]
    fn weak_bm25_dense_pair_is_not_pure_dense_rescue() {
        let mut quota = rows("q", 20);
        quota[15] = weak_bm_dense_row("q15", 0);
        let plan = plan_query("what activities did they do?", 10);
        let ordered = wide_precision_order(quota, vec![], vec![], vec![], 10, 12, &plan);
        let ids = ids(&ordered);
        assert_eq!(ids.iter().position(|x| *x == "q15"), Some(15), "a hit with BM25 support must keep ordinary RRF position");
    }

    #[test]
    fn head_dense_hit_is_not_duplicated() {
        let mut quota = rows("q", 20);
        quota[2] = dense_row("q2", 0);
        let plan = plan_query("what activities did they do?", 10);
        let ordered = wide_precision_order(quota, vec![], rows("h", 2), vec![], 10, 12, &plan);
        let count = ordered.iter().filter(|r| r.0 == "q2").count();
        assert_eq!(count, 1, "a protected dense hit already in the head must not be duplicated");
        assert_eq!(ordered.len(), 22);
    }

    #[test]
    fn frozen_topk3_order_is_unchanged() {
        let plan = plan_query("what activities did they do?", 3);
        let ordered = wide_precision_order(rows("q", 20), rows("t", 5), rows("h", 2), rows("r", 2), 3, 12, &plan);
        let ids = ids(&ordered);
        assert_eq!(ids.iter().position(|id| *id == "t0"), Some(20));
        assert_eq!(ids.iter().position(|id| *id == "h0"), Some(25));
        assert_eq!(ids.iter().position(|id| *id == "r0"), Some(27));
    }
}
