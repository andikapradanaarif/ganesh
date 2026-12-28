mod owner;

/// Poisoned-mutex handling for every HTTP handler: a poisoned store mutex
/// means a previous request panicked mid-write, so the correct response is a
/// clean 500 — never a second panic inside the handler. The LockErr newtype
/// converts into both handler error shapes, so `lock_store(&state)?` works
/// uniformly across the JSON-error and ErrorBody-error handlers.
pub(crate) struct LockErr;

impl From<LockErr> for (StatusCode, Json<serde_json::Value>) {
    fn from(_: LockErr) -> Self {
        (StatusCode::INTERNAL_SERVER_ERROR, Json(serde_json::json!({"error": "internal_error"})))
    }
}

impl From<LockErr> for (StatusCode, Json<mem_core::types::ErrorBody>) {
    fn from(_: LockErr) -> Self {
        (StatusCode::INTERNAL_SERVER_ERROR, Json(mem_core::types::ErrorBody { error: "internal_error".to_string() }))
    }
}

pub(crate) fn lock_store(state: &AppState) -> Result<std::sync::MutexGuard<'_, Store>, LockErr> {
    state.store.lock().map_err(|_| LockErr)
}

mod factsapi;
mod memoryapi;
mod qcache;
mod tier2api;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::Json,
    routing::{delete, get, post},
    Router,
};
use mem_core::search::RetrievalConfig;
use mem_core::store::Store;
use mem_core::types::{ErrorBody, SearchRequest};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

/// Credential policy: the ONLY source of caller identity and permitted
/// audience. A request's self-asserted project or caller label can never
/// expand access; the key resolves to a fixed installation and project set.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct Policy {
    #[serde(default)]
    pub keys: HashMap<String, KeyEntry>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct KeyEntry {
    /// Non-secret installation label — the ONLY caller identity ever
    /// recorded in revision authorship or audit detail. The bearer key
    /// string itself must never be persisted or exposed.
    #[serde(default)]
    pub installation: String,
    #[serde(default)]
    projects: Vec<String>,
    /// Owner keys may use the owner inspection/correction/deletion API and UI.
    #[serde(default)]
    pub owner: bool,
    /// The owner's standing sharing rule: projects this key may publish
    /// tier-2 lessons TO. Publishing is disclosure — an audience target
    /// outside owned_projects ∪ publish_targets is rejected, so writing in
    /// one project can never leak distilled memory into an unapproved one.
    #[serde(default)]
    pub publish_targets: Vec<String>,
}

impl Policy {
    /// Credential policy load-time validation: project identity is sequence
    /// shaped end-to-end, so comma-bearing names are configuration errors.
    pub fn validate_project_names(&self) -> Result<(), String> {
        for entry in self.keys.values() {
            for p in entry.projects.iter().chain(entry.publish_targets.iter()) {
                if mem_core::store::project_name_invalid(p) {
                    return Err(format!("invalid project name {p:?}: commas are not allowed"));
                }
            }
        }
        Ok(())
    }

    pub fn resolve(&self, key: Option<&str>) -> Vec<String> {
        let mut projects = vec!["public".to_string()];
        if let Some(k) = key {
            if let Some(entry) = self.keys.get(k) {
                for p in &entry.projects {
                    if !projects.contains(p) {
                        projects.push(p.clone());
                    }
                }
            }
        }
        projects
    }

    /// Owned projects: the key's raw project list with NO implicit "public".
    /// Ownership is the mutation authority primitive for correct/withdraw/
    /// revoke/delete — distinct from read visibility (`resolve`), because
    /// public is a visibility domain, not an ownership domain. A key that
    /// legitimately administers public content must list "public" explicitly.
    pub fn owned_projects(&self, key: Option<&str>) -> Vec<String> {
        key.and_then(|k| self.keys.get(k)).map(|e| e.projects.clone()).unwrap_or_default()
    }

    /// Standing sharing authority: owned projects plus the owner's explicit
    /// publish targets. Every lesson audience entry must be in this set —
    /// "public" is never implicit here either.
    pub fn publish_permitted(&self, key: Option<&str>) -> Vec<String> {
        key.and_then(|k| self.keys.get(k))
            .map(|e| {
                let mut v = e.projects.clone();
                for t in &e.publish_targets {
                    if !v.contains(t) {
                        v.push(t.clone());
                    }
                }
                v
            })
            .unwrap_or_default()
    }
}

pub struct AppState {
    pub store: Mutex<Store>,
    config: RetrievalConfig,
    pub policy: Policy,
    /// Generation-keyed search response cache (issue #228) — see qcache.rs.
    pub qcache: qcache::QueryCache,
    /// Active backend identities captured once at startup, after any cascade
    /// installation: process-fixed thereafter, so they cost nothing per query
    /// while still keying the cache on the true inference path.
    pub model_identities: String,
    /// Sticky degradation flag: set when a post-mutation index rebuild fails
    /// (the error is also logged to stderr at failure time), cleared when a
    /// rebuild succeeds. Surfaced on /v1/health so operators can see degraded
    /// search freshness instead of the failure vanishing into a `.ok()`.
    pub index_degraded: std::sync::atomic::AtomicBool,
}

#[tokio::main]
async fn main() {
    mem_core::rerank::enforce_requirement("mem-server");
    mem_core::qa_verify::enforce_requirement("mem-server");
    mem_core::embed::enforce_requirement("mem-server");
    let mut db_path = None;
    let mut policy_path = None;
    let mut bind: SocketAddr = "127.0.0.1:0".parse().unwrap();
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--db" => db_path = args.next(),
            "--bind" => bind = args.next().expect("--bind value").parse().expect("bind addr"),
            "--policy" => policy_path = args.next(),
            other => {
                eprintln!("unknown argument: {other}");
                std::process::exit(2);
            }
        }
    }
    let db_path = db_path.expect("--db is required");
    let policy: Policy = match policy_path {
        Some(p) => serde_json::from_str(&std::fs::read_to_string(&p).expect("read policy")).expect("parse policy"),
        None => Policy { keys: HashMap::new() },
    };
    if let Err(e) = policy.validate_project_names() {
        eprintln!("invalid policy: {e}");
        std::process::exit(2);
    }
    let store = Store::open(std::path::Path::new(&db_path)).expect("open store");
    // Pre-fix credential remediation: databases written before the credential
    // -hygiene round can carry raw bearer keys in revisions.author and audit
    // detail. Exact configured-key matches are redacted to the key's
    // installation label once at startup — upgrade remediation is automatic
    // rather than operator-manual. Keys are installation-scoped secrets, so
    // exact-match replacement cannot collide with legitimate content.
    {
        let key_labels: Vec<(String, String)> = policy
            .keys
            .iter()
            .map(|(key, entry)| {
                let t = entry.installation.trim();
                (key.clone(), if t.is_empty() { "owner".to_string() } else { t.to_string() })
            })
            .collect();
        let redacted = mem_core::store::redact_leaked_keys(&store, &key_labels).expect("credential remediation audit scan");
        if redacted > 0 {
            eprintln!("credential remediation: redacted {redacted} pre-fix row(s) bearing raw key material");
            // The redaction mutates revisions.author, which is an INPUT to
            // the derived FTS/entity/embedding indexes (PR #229 review round
            // 6). With hot-path rebuilds removed, stale credential-bearing
            // derived rows would persist indefinitely — the bearer material
            // would remain searchable even though canonical rows are clean.
            // Rebuild before serving: remediation is not complete until the
            // derived copies are regenerated from redacted inputs.
            store.rebuild_index().expect("post-redaction derived-index rebuild");
        }
    }
    // Stale-index recovery: the post-correction rebuild is best-effort, so a
    // crash or failure there must not leave content permanently invisible to
    // FTS/dense retrieval. Passage rows are the system of record; when the
    // FTS index diverges (including a missing table after a failed DROP), the
    // index is rebuilt once at startup. Steady state costs one count query.
    {
        let passages: i64 = store.passage_count().unwrap_or(0);
        let fts: i64 = mem_core::store::fts_passage_count(&store);
        if passages > 0 && fts != passages {
            eprintln!("index stale (passages {passages}, fts {fts}) — rebuilding");
            store.rebuild_index().expect("startup index rebuild");
        }
        // Embedding-validity validation: import-time checks only fire when a
        // rebuild happens to run, so a model swap — or a store indexed while
        // the embedder was unavailable — would silently keep serving stale or
        // absent vectors with the FTS count still matching. An ABSENT or
        // unparsable watermark is the dangerous uncertain state, not a valid
        // one: there is no evidence the embeddings were ever correct, so the
        // only sound response is the (idempotent) rebuild that establishes
        // it. Validity is the pair (width, model identity) — dimension alone
        // cannot detect a same-dimension model swap.
        if mem_core::embed::available() {
            let stored_dim: Option<usize> = mem_core::store::kv_meta_get(&store, "embed_dim")
                .and_then(|v| v.parse().ok());
            let stored_model: Option<String> = mem_core::store::kv_meta_get(&store, "embed_model");
            let stored_fact_wm: Option<String> = mem_core::store::kv_meta_get(&store, "fact_embed_text");
            let active_dim = mem_core::embed::model_dim();
            let active_model = mem_core::embed::model_hash();
            let fact_count = store.fact_count().unwrap_or(0);
            // Completeness is part of validity: correct watermarks over
            // partial embeddings is exactly what a crash between batch start
            // and finish leaves behind, and watermark comparison alone can
            // never see it. Every passage must carry an embedding row, and
            // every row must be exactly dim*4 bytes (f32 width) — a truncated
            // or foreign-width blob is silently wrong recall.
            let (missing, malformed) = mem_core::store::embedding_integrity_counts(&store, active_dim);
            let facts_need_rebuild = mem_core::store::fact_embeddings_need_rebuild(&store, active_dim, &active_model);
            let expected_fact_wm = format!("fact-semantic-v3|{active_model}");
            let active_watermarks_match = active_dim > 0
                && stored_dim == Some(active_dim)
                && stored_model.as_deref() == Some(active_model.as_str())
                && stored_fact_wm.as_deref().is_none_or(|wm| wm == expected_fact_wm.as_str());
            let integrity_clean = missing == 0 && malformed == 0 && !facts_need_rebuild;
            let status = store.embedding_space_status();
            let rollback_abandoned = matches!(
                &status,
                mem_core::store::EmbeddingSpaceStatus::MigrationInProgress { target_model, .. }
                    if *target_model != active_model && active_watermarks_match && integrity_clean
            );
            let empty_store_stale_watermarks = passages == 0
                && fact_count == 0
                && (stored_dim.is_some() || stored_model.is_some() || stored_fact_wm.is_some());
            if rollback_abandoned {
                eprintln!("abandoned embedding migration targets a non-active model; rolling back staged state");
                store.rollback_embedding_migration().expect("startup embedding-migration rollback");
                if empty_store_stale_watermarks {
                    store.rebuild_index().expect("startup empty-store watermark reconciliation");
                }
            } else {
                let invalid = active_dim > 0
                    && (matches!(
                        status,
                        mem_core::store::EmbeddingSpaceStatus::Unestablished { .. }
                            | mem_core::store::EmbeddingSpaceStatus::ModelMismatch { .. }
                            | mem_core::store::EmbeddingSpaceStatus::MixedWidths { .. }
                            | mem_core::store::EmbeddingSpaceStatus::MigrationInProgress { .. }
                    ) || missing > 0
                        || malformed > 0
                        || facts_need_rebuild
                        || empty_store_stale_watermarks);
                if invalid {
                    eprintln!(
                        "embedding validity unestablished, stale or incomplete (dim {stored_dim:?} vs {active_dim}, model {stored_model:?} vs {active_model}, missing rows {missing}, malformed rows {malformed}) — rebuilding index"
                    );
                    store.rebuild_index().expect("startup embedding-validity rebuild");
                }
            }
        }
    }
    // Opt-in cascade reranker (issue #228): no-op unless
    // MEM_RERANK_FAST_MODEL_DIR is set; default single-reranker behavior
    // is bit-identical either way.
    mem_core::cascade::install_from_env();
    if mem_brand::env_var("PREWARM_WIDE").ok().as_deref() == Some("1") {
        mem_core::rerank::prewarm_wide();
    }
    let model_identities = format!(
        "{}|{}|{}",
        mem_core::embed::model_hash(),
        mem_core::rerank::status_summary(),
        mem_core::qa_verify::status_summary()
    );
    let state = Arc::new(AppState {
        store: Mutex::new(store),
        config: RetrievalConfig::default(),
        policy,
        qcache: qcache::QueryCache::new(),
        model_identities,
        index_degraded: std::sync::atomic::AtomicBool::new(false),
    });

    let app = Router::new()
        .route("/v1/search", post(search_handler))
        .route("/v1/brief", post(brief_handler))
        .route("/v1/events/use", post(use_event_handler))
        .route("/v1/evidence", post(tier2api::evidence_handler))
        .route("/v1/checkpoints", post(tier2api::checkpoint_handler))
        .route("/v1/lessons", post(tier2api::lesson_handler))
        .route("/v1/facts", post(factsapi::write_fact_handler))
        .route("/v1/facts/edges", post(factsapi::write_fact_edge_handler))
        .route("/v1/feedback", post(factsapi::feedback_handler))
        .route("/v1/explain", post(factsapi::explain_handler))
        .route("/v1/facts/search", post(factsapi::search_facts_handler))
        .route("/v1/facts/profile", post(factsapi::profile_facts_handler))
        .route("/v1/memory/timeline", post(memoryapi::timeline_handler))
        .route("/v1/memory/diff", post(memoryapi::diff_handler))
        .route("/v1/memory/recall", post(memoryapi::recall_handler))
        .route("/v1/facts/archive-stale", post(factsapi::archive_stale_handler))
        .route("/v1/citations/:token", get(citation_handler))
        .route("/v1/health", get(health_handler))
        .route("/v1/revisions", get(owner::list_revisions_handler))
        .route("/v1/value", get(owner::value_handler))
        .route("/v1/revisions/:id", get(owner::revision_detail_handler))
        .route("/v1/revisions/:id", delete(owner::delete_revision_handler))
        .route("/v1/revisions/:id/timeline", get(owner::revision_timeline_handler))
        .route("/v1/revisions/:id/correct", post(owner::correct_revision_handler))
        .route("/v1/revisions/:id/withdraw", post(owner::withdraw_revision_handler))
        .route("/v1/revisions/:id/revoke", post(owner::revoke_revision_handler))
        .route("/v1/sources/:id", axum::routing::delete(owner::delete_source_handler))
        .route("/ui", get(owner::ui_handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(bind).await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    // Machine-readable readiness line consumed by the bench harness.
    println!("listening {addr}");
    axum::serve(listener, app).await.expect("serve");
}

/// Environment/applicability scope mentioned in the query, for scoped
/// supersession. Corpus-derived: any non-empty scope value actually present
/// in the stored revisions is recognized (exact lowercase word match), so
/// owner-defined scopes like "canary" or "eu" work without code changes. The
/// `prod` -> `production` alias is kept as a convenience shorthand.
fn query_scope_of(query: &str, known_scopes: &[String]) -> String {
    let low = query.to_lowercase();
    let words: std::collections::HashSet<String> = low
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect();
    // Recognized scopes are the union of corpus-present values (owner-defined
    // scopes like "canary" or "eu" work without code changes) and the
    // well-known environment vocabulary: a query about "production" is a
    // production-scoped read even when the corpus only carries staging-scoped
    // corrections — scoped reads must still filter non-matching content.
    let mut recognized: Vec<String> = known_scopes.iter().map(|s| s.to_lowercase()).collect();
    for w in ["staging", "production", "dev", "development"] {
        if !recognized.iter().any(|s| s == w) {
            recognized.push(w.to_string());
        }
    }
    // Multi-scope ambiguity is broad, not arbitrary: a query mentioning two
    // distinct recognized scopes ("compare staging and production") is a
    // cross-scope read. Picking whichever scope happened to be recognized
    // first silently applies one scope's supersession semantics to a question
    // about both — exactly the arbitrary-choice defect branched correction
    // heads exposed in the concurrency layer.
    let mut matched: Vec<String> = Vec::new();
    for scope in &recognized {
        if words.contains(scope) && !matched.iter().any(|m| m == scope) {
            matched.push(scope.clone());
        }
    }
    if words.contains("prod") && !matched.iter().any(|m| m == "production") {
        matched.push("production".to_string());
    }
    if matched.len() == 1 {
        return matched.into_iter().next().unwrap_or_default();
    }
    String::new()
}

async fn search_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<SearchRequest>,
) -> Result<Json<mem_core::types::SearchResponse>, (StatusCode, Json<ErrorBody>)> {
    // Access resolution is credential-only; `caller` remains an informational
    // label. Headers preferred (X-Api-Key / Bearer) so keys stay out of
    // URL logs; the request body's `key` remains as a backward-compatible
    // fallback. No request field can widen the project set.
    let key = key_from_headers(&headers, req.key.as_deref());
    let projects = state.policy.resolve(key.as_deref());
    // active_project attestation is validated before ANY search work: the
    // check is independent of results, and an invalid attestation is a
    // client bug that must fail loudly even when the query would have
    // returned insufficient_context or zero hits.
    if req.active_project.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_some() {
        recipient_project(&state.policy, key.as_deref(), req.active_project.as_deref())?;
    }
    // Historical reads must be date-formatted; arbitrary strings would be
    // lexicographically compared with undefined boundary semantics.
    if let Some(a) = req.as_of.as_deref() {
        // Same real-calendar rule as owner corrections and the import
        // boundary — 2026-02-31 satisfies shape plus broad ranges yet never
        // occurs, and lexicographic windows silently mis-order it.
        let valid = mem_core::types::valid_calendar_date(a);
        if !valid {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    error: "invalid as_of: expected YYYY-MM-DD".to_string(),
                }),
            ));
        }
    }
    // M4-B contract: a tier cap only means something when the adaptive
    // ladder actually runs. Reject the combination loudly so no caller can
    // believe retrieval was capped while the legacy pipeline executed.
    if req.max_tier.is_some() && !req.adaptive {
        return Err((
            StatusCode::BAD_REQUEST,
            Json(ErrorBody {
                error: "max_tier requires adaptive: true".to_string(),
            }),
        ));
    }
    // Validation complete — delegate to the shared execution core exactly
    // as /v1/memory/recall does: zero drift between the two endpoints.
    execute_search_pipeline(&state, SearchExecutionInput {
        query: req.query.clone(),
        key,
        projects,
        as_of: req.as_of.clone().unwrap_or_else(mem_core::types::now_iso),
        scope: req.scope.clone(),
        top_k: req.top_k.unwrap_or(3),
        adaptive: req.adaptive,
        max_tier: req.max_tier,
        include_abstained_passages: req.include_abstained_passages,
        include_completeness: req.include_completeness,
        include_execution_trace: req.include_execution_trace,
        active_project: req.active_project.clone(),
        record_delivery: true,
    }).await.map(|res| Json(res.response))
}

/// Shared search execution core (M4-D): the exact pipeline `/v1/search` and
/// `/v1/memory/recall` both run — validation happens in each handler, then
/// this helper executes scope derivation, the qcache boundary, the adaptive
/// ladder or legacy fetch/evaluate, certification, caching and delivery
/// telemetry with zero drift between the two endpoints.
pub(crate) struct SearchExecutionInput {
    pub query: String,
    pub key: Option<String>,
    pub projects: Vec<String>,
    pub as_of: String,
    pub scope: Option<String>,
    pub top_k: usize,
    pub adaptive: bool,
    pub max_tier: Option<mem_core::types::ExecutionTier>,
    pub include_abstained_passages: bool,
    pub include_completeness: bool,
    pub include_execution_trace: bool,
    pub active_project: Option<String>,
    pub record_delivery: bool,
}

/// The pipeline result plus the exact scope and store generation the
/// response was computed from: recall composition keys its profile and
/// aggregation sections on the SAME derived scope and refuses to mix
/// generations across sections.
pub(crate) struct SearchExecutionResult {
    pub response: mem_core::types::SearchResponse,
    pub effective_scope: String,
    pub generation: (u64, i64),
}

pub(crate) async fn execute_search_pipeline(
    state: &Arc<AppState>,
    input: SearchExecutionInput,
) -> Result<SearchExecutionResult, (StatusCode, Json<ErrorBody>)> {
    let key = input.key.clone();
    let projects = input.projects.clone();
    let as_of = input.as_of.clone();
    let top_k = input.top_k;
    // Explicit scope takes precedence; otherwise derive from corpus-known
    // scopes inside the store closure below.
    let explicit_scope = input.scope.clone().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let query = input.query.clone();
    let as_of2 = as_of.clone();
    let adaptive = input.adaptive;
    let max_tier = input.max_tier;
    let include_trace = input.include_execution_trace;
    let include_completeness = input.include_completeness;
    let mut cfg = state.config.clone();
    cfg.include_abstained_passages = input.include_abstained_passages;
    let state2 = Arc::clone(state);
    let response = tokio::task::spawn_blocking(move || -> Result<(mem_core::types::SearchResponse, String, (u64, i64)), LockErr> {
        // Lock only for the store-backed candidate fetch; neural inference
        // (dense scan already inside fetch is the exception — it is one pass
        // over SQLite-blob embeddings) — reranking and QA verification run
        // lock-free on the fetched view so concurrent searches do not
        // serialize behind the SQLite mutex.
        // Shared orchestration with search_full (no drift): fetch under the
        // store lock, neural evaluation lock-free. Note: inside fetch the
        // query embedding and the dense cosine scan still run under the lock
        // (single pass, fixture-scale fine), and throughput across concurrent
        // searches remains bounded by the per-model Mutex<Session> in
        // embed/rerank/qa_verify — the wins here are that citation opens no
        // longer block behind inference and the acceptance phase parallelizes.
        let insufficient = |q: &str, t: &str| mem_core::types::SearchResponse {
            status: "insufficient_context".to_string(),
            query: q.to_string(),
            passages: vec![],
            confidence: "insufficient_context".to_string(),
            top_margin: None,
            effective_time: t.to_string(),
            qa_margin: None,
            idf_union_coverage: None,
            qa_passages: None,
            abstention_reasons: vec![],
            execution: None,
            completeness: None,
        };
        // Scope resolution and the cache validity token share one short
        // lock: the token must describe exactly the store state the scope
        // derivation saw. The fetch below REVALIDATES this token under its
        // own lock (PR #229 review): a write committing between the two
        // acquisitions otherwise mixes pre-write scopes with post-write rows
        // — neither the correct pre-write nor post-write answer.
        let (scope, token) = {
            let guard = lock_store(&state2)?;
            let scope = match &explicit_scope {
                Some(s) => s.clone(),
                None => query_scope_of(&query, &mem_core::store::distinct_scopes(&guard)),
            };
            (scope, guard.storage_version_token())
        };
        let mut token = token;
        // The scope the response is actually computed from — re-derived
        // generations replace it exactly where the fetch scope is replaced.
        let mut effective_scope = scope.clone();
        // Generation-keyed query cache (issue #228): a hit is bit-identical
        // to recomputation by key construction — store generation, data
        // version, query, sorted resolved projects, as_of, scope, top_k and
        // active model identities. Delivery telemetry is outside this
        // boundary (the handler records it identically for hits and misses).
        let mut cache_key = qcache::QueryKey::new(token, &query, &projects, &as_of2, &scope, top_k, input.include_abstained_passages, adaptive, max_tier, include_trace, input.include_completeness, &state2.model_identities);
        // Optimistic probe only: a miss here is not final (the post-lock
        // recheck below still runs) and must not increment misses — the
        // recheck is the single authoritative counting point per query.
        if let Some(cached) = state2.qcache.get_if_present(&cache_key) {
            return Ok((cached, effective_scope.clone(), token));
        }
        let (mut out, certify_plan) = if adaptive {
            // M4-B: the adaptive ladder runs in rounds — SQL fetch rounds
            // under the lock, neural evaluation rounds lock-free, with a
            // generation revalidation at every acquisition. A write that
            // commits mid-escalation restarts the driver so no response ever
            // mixes generations.
            use mem_core::search::adaptive::{AdaptiveDriver, AdaptiveNeed};
            let cap = max_tier.unwrap_or(mem_core::types::ExecutionTier::L4);
            // S5: a cap at or below L1 never executes hybrid/dense work, so
            // the request must never pay embedding or semantic-centroid
            // planning costs — not even under mutation-pressure restarts.
            // (The driver can never reach AdaptiveNeed::HybridView under
            // this cap, so `needs_query_embedding` is structurally false and
            // the prep-expect below is unreachable.)
            let lexical_only_cap = cap <= mem_core::types::ExecutionTier::L1;
            let mut driver = AdaptiveDriver::new(&query, &as_of2, top_k, &cfg, cap);
            let mut restarts = 0usize;
            let mut cache_checked = false;
            let mut fetch_scope = scope.clone();
            // Generation-independent query preparation (embedding + semantic
            // plan) is computed OFF the store lock at most ONCE per request
            // and reused by both the driver's hybrid fetch and the rare
            // restart-exhaustion fallback — never recomputed per round.
            let mut prep: Option<(Option<Vec<f32>>, mem_core::search::plan::QueryPlan)> = None;
            loop {
                if driver.need() == AdaptiveNeed::Done {
                    break;
                }
                // The raw-query embedding AND the semantic query plan run
                // OFF the store lock, exactly like the legacy fetch path:
                // plan_query_with_embedding may initialize cold exemplar
                // centroids (ONNX inference over 30 exemplars) and must never
                // serialize against the store. Computed at most once per
                // request: the mutation-pressure fallback reuses the same
                // generation-independent inputs.
                if prep.is_none() && !lexical_only_cap && (driver.needs_query_embedding() || restarts >= 1) {
                    let qvec = mem_core::embed::embed_query(&query);
                    let plan = mem_core::search::plan::plan_query_with_embedding(&query, driver.top_k(), qvec.as_deref());
                    prep = Some((qvec, plan));
                }
                if driver.needs_query_embedding() {
                    let (qvec, plan) = prep.as_ref().expect("prep computed when the driver needs it");
                    driver.set_query_embedding_and_plan(qvec.clone(), *plan);
                }
                {
                    let guard = lock_store(&state2)?;
                    let live_token = guard.storage_version_token();
                    if live_token != token && restarts < 3 {
                        token = live_token;
                        fetch_scope = match &explicit_scope {
                            Some(s) => s.clone(),
                            None => query_scope_of(&query, &mem_core::store::distinct_scopes(&guard)),
                        };
                        effective_scope = fetch_scope.clone();
                        driver.restart();
                        restarts += 1;
                        cache_key = qcache::QueryKey::new(token, &query, &projects, &as_of2, &fetch_scope, top_k, input.include_abstained_passages, adaptive, max_tier, include_trace, input.include_completeness, &state2.model_identities);
                        // A generation-scoped recompute needs its own
                        // authoritative cache check: exactly one counted
                        // lookup per generation actually recomputed.
                        cache_checked = false;
                        // If the restart reset the driver to a state that
                        // still needs off-lock preparation (the embedding was
                        // never computed, e.g. a narrow query restarted before
                        // reaching the hybrid tier), go back to the off-lock
                        // prep step instead of fetching without it. The lock
                        // guard drops here, so no work happens under it.
                        if driver.needs_query_embedding() {
                            continue;
                        }
                    }
                    if live_token != token && restarts >= 3 {
                        // Restart exhaustion (K5): NEVER evaluate over a
                        // driver whose accumulated snapshots span multiple
                        // store generations. Capture ONE fresh consistent
                        // legacy snapshot under THIS held lock, then evaluate
                        // it off-lock — zero mixed generations, and the
                        // trace says exactly what happened.
                        token = live_token;
                        fetch_scope = match &explicit_scope {
                            Some(s) => s.clone(),
                            None => query_scope_of(&query, &mem_core::store::distinct_scopes(&guard)),
                        };
                        effective_scope = fetch_scope.clone();
                        cache_key = qcache::QueryKey::new(token, &query, &projects, &as_of2, &fetch_scope, top_k, input.include_abstained_passages, adaptive, max_tier, include_trace, input.include_completeness, &state2.model_identities);
                        if let Some(cached) = state2.qcache.get(&cache_key) {
                            return Ok((cached, effective_scope.clone(), token));
                        }
                        // Honor the caller's max_tier cap (M3/S5): a cap at
                        // or below L1 forbids dense work entirely, so the
                        // fallback never even computes the embedding — the
                        // fetch is lexical-only and the plan is pure grammar
                        // (zero ONNX).
                        // U4: prep is reused VERBATIM — including
                        // Some((None, plan)) when the embedder is absent.
                        // embed_query must NEVER run here: this block holds
                        // the store lock, and ONNX inference under the
                        // Mutex<Store> serializes every other reader behind
                        // a mutation-storm fallback. Any gap degrades to a
                        // pure-grammar plan instead.
                        let qvec = if lexical_only_cap {
                            None
                        } else {
                            prep.as_ref().and_then(|(q, _)| q.clone())
                        };
                        let plan = prep.map(|(_, p)| p).unwrap_or_else(|| {
                            mem_core::search::plan::plan_query_with_embedding(&query, top_k.clamp(1, 24), None)
                        });
                        let fetch_qvec = if lexical_only_cap { None } else { qvec.as_deref() };
                        let view = mem_core::search::fetch_phase_with_plan(&guard, &query, fetch_qvec, &projects, &as_of2, top_k, &fetch_scope, &cfg, plan)
                            .map_err(|e| {
                                eprintln!("search storage error: {e}");
                                LockErr
                            })?;
                        let had_candidates = view.0.as_ref().is_some_and(|v| !v.candidates.is_empty());
                        drop(guard);
                        let out = match view.0 {
                            Some(v) => {
                                let dense_used = had_candidates && fetch_qvec.is_some();
                                let (resp, trace) = mem_core::search::capped_snapshot_evaluation(&v, &query, &as_of2, &view.1, cap, dense_used);
                                let mut resp = resp;
                                resp.execution = Some(trace);
                                resp
                            }
                            None => {
                                let mut resp = insufficient(&query, &as_of2);
                                let tier = if cap >= mem_core::types::ExecutionTier::L3 { mem_core::types::ExecutionTier::L3 } else { cap };
                                resp.execution = Some(mem_core::types::ExecutionTrace {
                                    tier_executed: tier,
                                    max_tier: Some(cap),
                                    steps: vec![mem_core::types::ExecutionStep {
                                        tier,
                                        outcome: mem_core::types::ExecutionOutcome::Satisfied,
                                        reason: "concurrent_mutation_fallback".to_string(),
                                    }],
                                    l4_candidates_found: 0,
                                    l4_passages_selected: 0,
                                    dense_used: false,
                                    rerank_used: false,
                                });
                                resp
                            }
                        };
                        // M4-C: even the degraded fallback is certified when
                        // the caller opted in — the certificate is a pure
                        // function of the response and the exact plan the
                        // fallback itself used.
                        let mut out = out;
                        if include_completeness {
                            out.completeness = Some(mem_core::search::completeness::build_completeness_certificate(&out, &query, &as_of2, &plan));
                        }
                        // H10: the degraded fallback response is NEVER
                        // inserted into qcache — caching a
                        // concurrent_mutation_fallback would poison normal
                        // adaptive serving for every later calm reader of
                        // this generation.
                        return Ok((out, effective_scope.clone(), token));
                    }
                    if !cache_checked {
                        cache_checked = true;
                        // The single authoritative counting point per
                        // generation-scoped recompute: exactly one miss per
                        // cold recompute, exactly one hit per serve.
                        if let Some(cached) = state2.qcache.get(&cache_key) {
                            return Ok((cached, effective_scope.clone(), token));
                        }
                    }
                    driver.fetch_round(&guard, &projects, &as_of2, &fetch_scope).map_err(|e| {
                        eprintln!("search storage error: {e}");
                        LockErr
                    })?;
                }
                driver.evaluate_round();
            }
            // Key the cache entry on the generation the response was actually
            // computed from — restarts may have advanced the token.
            cache_key = qcache::QueryKey::new(token, &query, &projects, &as_of2, &fetch_scope, top_k, input.include_abstained_passages, adaptive, max_tier, include_trace, input.include_completeness, &state2.model_identities);
            let (mut resp, trace, certify_plan) = match driver.take_result_with_plan() {
                Some((resp, trace, plan)) => (resp, trace, Some(plan)),
                None => (insufficient(&query, &as_of2), mem_core::types::ExecutionTrace {
                    tier_executed: mem_core::types::ExecutionTier::L0,
                    max_tier: Some(cap),
                    steps: vec![],
                    l4_candidates_found: 0,
                    l4_passages_selected: 0,
                    dense_used: false,
                    rerank_used: false,
                }, None),
            };
            resp.execution = Some(trace);
            // The exact plan the terminating tier evaluated with — recorded
            // inside the driver at finish time, so a generation restart can
            // never leak the stale pre-restart preparation plan into the
            // certificate.
            (resp, certify_plan)
        } else {
            // Embed OUTSIDE the store lock: ONNX inference is the expensive part
            // of the fetch phase and must not serialize against other readers.
            // The semantic query plan is computed here too (M3/K9): cold
            // exemplar-centroid initialization is ONNX inference and must
            // never run under the store lock.
            let qvec = mem_core::embed::embed_query(&query);
            let query_plan = mem_core::search::plan::plan_query_with_embedding(&query, top_k.clamp(1, 24), qvec.as_deref());
            let view = {
                let guard = lock_store(&state2)?;
                // Consistent-snapshot revalidation: if a write committed since
                // the scope derivation, the derived scope describes a different
                // generation than the rows fetch would read. Re-derive under THIS
                // held lock instead, so scope and rows always describe one
                // generation; the cache key below then keys on the generation the
                // response was actually computed from.
                let live_token = guard.storage_version_token();
                let (fetch_scope, fetch_token) = if live_token == token {
                    (scope.clone(), token)
                } else {
                    let fs = match &explicit_scope {
                        Some(s) => s.clone(),
                        None => query_scope_of(&query, &mem_core::store::distinct_scopes(&guard)),
                    };
                    (fs, live_token)
                };
                token = fetch_token;
                effective_scope = fetch_scope.clone();
                cache_key = qcache::QueryKey::new(fetch_token, &query, &projects, &as_of2, &fetch_scope, top_k, input.include_abstained_passages, adaptive, max_tier, include_trace, input.include_completeness, &state2.model_identities);
                // A concurrent request may already have computed this generation:
                // a hit here is exact, and costs one hash lookup.
                if let Some(cached) = state2.qcache.get(&cache_key) {
                    return Ok((cached, effective_scope.clone(), token));
                }
                mem_core::search::fetch_phase_with_plan(&guard, &query, qvec.as_deref(), &projects, &as_of2, top_k, &fetch_scope, &cfg, query_plan)
                    .map_err(|e| {
                        eprintln!("search storage error: {e}");
                        LockErr
                    })?
            };
            let had_candidates = view.0.as_ref().is_some_and(|v| !v.candidates.is_empty());
            let view_present = view.0.is_some();
            let (mut out, rerank_scored) = match view.0 {
                Some(v) => {
                    let (resp, debug) = mem_core::search::evaluate_with_debug(&v, &query, &as_of2, &view.1);
                    (resp, !debug.rerank_scores.is_empty())
                }
                None => (insufficient(&query, &as_of2), false),
            };
            if include_trace {
                // Non-adaptive observability: the legacy pipeline is the L3
                // gold standard — the trace records the ACTUAL evaluation
                // reality, never a boilerplate success. dense/rerank only
                // count as used when candidates actually flowed through
                // them, and the terminal reason mirrors the response status.
                let reason = if !had_candidates {
                    "no_candidates"
                } else if out.status == "insufficient_context" {
                    "abstained"
                } else if out.status == "conflicting_evidence" {
                    "conflicting_evidence"
                } else if rerank_scored {
                    "reranked_sufficient"
                } else {
                    "sufficient"
                };
                out.execution = Some(mem_core::types::ExecutionTrace {
                    tier_executed: mem_core::types::ExecutionTier::L3,
                    max_tier: None,
                    steps: vec![mem_core::types::ExecutionStep {
                        tier: mem_core::types::ExecutionTier::L3,
                        outcome: mem_core::types::ExecutionOutcome::Satisfied,
                        reason: reason.to_string(),
                    }],
                    l4_candidates_found: 0,
                    l4_passages_selected: 0,
                    dense_used: view_present && qvec.is_some(),
                    // Honest trace: the cross-encoder only counts as used
                    // when it actually produced scores — an available but
                    // failing reranker never reports reranked usage.
                    rerank_used: view_present && rerank_scored,
                });
            }
            (out, Some(query_plan))
        };
        // M4-C: certify BEFORE the cache boundary so a stored entry is
        // exactly the certified response its key promises — a hit is then
        // bit-identical to recomputation including the certificate. Pure
        // in-memory computation over the already-authorized response: zero
        // SQLite, zero lock hold. The plan is the one retrieval itself used
        // whenever it exists; a never-hybrid adaptive narrow query falls
        // back to the same pure-grammar plan the ladder effectively assumed
        // (zero inference cost — lexical-capped requests never pay embedding
        // or centroid costs, S5).
        if include_completeness {
            let plan = certify_plan.unwrap_or_else(|| {
                mem_core::search::plan::plan_query_with_embedding(&query, top_k.clamp(1, 24), None)
            });
            out.completeness = Some(mem_core::search::completeness::build_completeness_certificate(&out, &query, &as_of2, &plan));
        }
        // Cache only when the store did not mutate across the unlocked
        // compute: a response assembled over a mutation boundary belongs to
        // no single generation and must not be cached under either one.
        if let Ok(guard) = lock_store(&state2) {
            if guard.storage_version_token() == token {
                state2.qcache.insert(cache_key, out.clone());
            }
        }
        Ok((out, effective_scope, token))
    })
    .await;
    // Internal failure (panic, poisoned store mutex, cancelled blocking task)
    // must never masquerade as honest abstention: insufficient_context is a
    // semantic verdict about evidence, not a disposition for operational
    // failure.
    match response {
        Ok(Err(_)) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                error: "internal_error".to_string(),
            }),
        )),
        Ok(Ok((r, effective_scope, generation))) => {
            if input.record_delivery {
                record_search_delivery(state, key.as_deref(), input.active_project.as_deref(), &r)?;
            }
            Ok(SearchExecutionResult { response: r, effective_scope, generation })
        }
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                error: format!("internal_error: search evaluation failed ({e})"),
            }),
        )),
    }
}

/// Delivery telemetry for one committed search response: one event per
/// distinct shipped revision, attributed to the validated recipient project
/// with the non-secret installation actor. Recall retries suppress per-attempt
/// recording and invoke this exactly once for the final response.
pub(crate) fn record_search_delivery(
    state: &AppState,
    key: Option<&str>,
    active_project: Option<&str>,
    resp: &mem_core::types::SearchResponse,
) -> Result<(), (StatusCode, Json<ErrorBody>)> {
    if resp.passages.is_empty() {
        return Ok(());
    }
    let actor = key
        .and_then(|k| state.policy.keys.get(k))
        .map(|e| {
            let t = e.installation.trim();
            if t.is_empty() { "agent".to_string() } else { t.to_string() }
        })
        .unwrap_or_else(|| "agent".to_string());
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let guard = lock_store(state)?;
    for hit in &resp.passages {
        if seen.insert(hit.revision.clone()) {
            let recipient = recipient_project(&state.policy, key, active_project)?;
            let detail = if resp.status == "insufficient_context" { "search-soft-abstained" } else { "search" };
            mem_core::brief::record_usage(&guard, "delivered", &hit.revision, &recipient, &actor, detail);
        }
    }
    Ok(())
}

#[derive(serde::Deserialize)]
struct CitationQuery {
    key: Option<String>,
    active_project: Option<String>,
}

/// Recipient-project attribution for delivery telemetry. The explicit
/// active_project is validated against the credential's OWNED projects —
/// the caller attests the project context they are acting in, and a
/// credential can only attest what it owns (anonymous callers may attest
/// only "public"). When unspecified, a single-project credential is
/// unambiguous — it IS that project's agent — while multi-project callers
/// fall back to the memory's home project, the legacy approximation.
/// Validation failure is a loud 400: attribution is a contract, and silent
/// correction would hide client bugs.
pub(crate) fn recipient_project(
    policy: &Policy,
    key: Option<&str>,
    active_project: Option<&str>,
) -> Result<String, (StatusCode, Json<ErrorBody>)> {
    if let Some(ap) = active_project.map(str::trim).filter(|s| !s.is_empty()) {
        let owned = policy.owned_projects(key);
        let permitted = owned.iter().any(|p| p == ap) || (key.is_none() && ap == "public");
        if !permitted {
            return Err((StatusCode::BAD_REQUEST, Json(ErrorBody {
                error: "active_project must be a project this credential owns".into(),
            })));
        }
        return Ok(ap.to_string());
    }
    let owned = policy.owned_projects(key);
    if owned.len() == 1 {
        return Ok(owned[0].clone());
    }
    // Multi-project callers without an explicit attestation are genuinely
    // ambiguous: attributing the delivery to the memory's home project
    // would FABRICATE a recipient the telemetry cannot know — exactly the
    // misattribution this mechanism exists to correct. Honest unknowns,
    // never guesses.
    Ok("unknown".to_string())
}

/// Credential resolution: prefer `X-Api-Key` or `Authorization: Bearer`
/// headers so API keys never leak into URL query logs; the `?key=` query
/// parameter remains as a final backward-compatible fallback.
pub(crate) fn key_from_headers(headers: &axum::http::HeaderMap, query_key: Option<&str>) -> Option<String> {
    if let Some(v) = headers.get(mem_brand::AUTH_HEADER_LOWER).and_then(|v| v.to_str().ok()) {
        if !v.is_empty() {
            return Some(v.to_string());
        }
    }
    if let Some(v) = headers.get("authorization").and_then(|v| v.to_str().ok()) {
        if let Some(tok) = v.strip_prefix("Bearer ") {
            if !tok.is_empty() {
                return Some(tok.to_string());
            }
        }
    }
    query_key.map(|s| s.to_string())
}

#[derive(serde::Deserialize)]
struct BriefRequest {
    project: String,
    #[serde(default)]
    as_of: Option<String>,
    #[serde(default)]
    scope: Option<String>,
    #[serde(default)]
    key: Option<String>,
}

/// Compact startup brief: pure-SQL eligibility + metadata projection. The
/// caller must hold the requested project in their credential-resolved set —
/// no request parameter can widen access, and a project the caller cannot see
/// yields 403 rather than a uselessly empty brief.
async fn brief_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<BriefRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorBody>)> {
    let key = key_from_headers(&headers, req.key.as_deref());
    let projects = state.policy.resolve(key.as_deref());
    let project = req.project.trim().to_string();
    if project.is_empty() {
        return Err((StatusCode::BAD_REQUEST, Json(ErrorBody { error: "project required".into() })));
    }
    if !projects.contains(&project) {
        return Err((StatusCode::FORBIDDEN, Json(ErrorBody {
            error: "project not permitted for this credential".into(),
        })));
    }
    if let Some(a) = req.as_of.as_deref() {
        if !mem_core::types::valid_calendar_date(a) {
            return Err((StatusCode::BAD_REQUEST, Json(ErrorBody {
                error: "invalid as_of: expected YYYY-MM-DD".into(),
            })));
        }
    }
    let actor = key
        .as_deref()
        .and_then(|k| state.policy.keys.get(k))
        .map(|e| {
            let t = e.installation.trim();
            if t.is_empty() { "agent".to_string() } else { t.to_string() }
        })
        .unwrap_or_else(|| "agent".to_string());
    let scope = req.scope.clone().unwrap_or_default();
    let guard = lock_store(&state)?;
    // Same temporal contract as /v1/search: an omitted as_of means NOW, so
    // future-dated records stay invisible to current briefs. Explicit
    // historical or future as_of values still answer exactly as requested.
    let as_of = req.as_of.clone().unwrap_or_else(mem_core::types::now_iso);
    let (brief, surfaced) = mem_core::brief::build_brief(&guard, &projects, &project, Some(&as_of), &scope).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorBody { error: format!("store error: {e}") })))?;
    // Delivery telemetry: exactly one event per surfaced revision. The ledger
    // records the memory's home project so cross-project publications count
    // toward the project whose memory traveled, and the actor is the
    // non-secret installation label.
    // The ledger's project column is the ACTIVITY CONTEXT — the project whose
    // handoff received the memory — so a cross-project lesson delivered in B's
    // brief counts toward B's handoffs while its revision linkage still ties
    // it home. Search/citation events fall back to the memory's home project
    // because reads carry no active-project context.
    for rev in &surfaced {
        mem_core::brief::record_usage(&guard, "delivered", rev, &project, &actor, "brief");
    }
    Ok(Json(brief))
}

#[derive(serde::Deserialize)]
struct UseEventRequest {
    revision: String,
    project: String,
    outcome: String,
    #[serde(default)]
    note: Option<String>,
    #[serde(default)]
    key: Option<String>,
}

/// Outcome reporting: the caller records evidence of use (or unuse) for a
/// revision they could actually have received. Existence and permission
/// collapse into one uniform 404 — probing revision ids must not distinguish
/// "does not exist" from "not permitted".
async fn use_event_handler(
    State(state): State<Arc<AppState>>,
    headers: axum::http::HeaderMap,
    Json(req): Json<UseEventRequest>,
) -> Result<Json<serde_json::Value>, (StatusCode, Json<ErrorBody>)> {
    let key = key_from_headers(&headers, req.key.as_deref());
    // Outcome reporting is a telemetry MUTATION, so it keys on ownership,
    // not read visibility: a recognized credential is required, and the
    // project being recorded must be one the caller owns. Visibility of the
    // revision remains a separate anti-oracle check below — a recipient in
    // project B can still report use of a lesson shared from project A,
    // because what they record is THEIR project's outcome, not the memory's
    // home project. Anonymous keyless writes would let anyone fabricate
    // unlimited outcome rows against public revisions and corrupt the
    // owner's value view.
    let recognized = key.as_deref().map(|k| state.policy.keys.contains_key(k)).unwrap_or(false);
    if !recognized {
        return Err((StatusCode::UNAUTHORIZED, Json(ErrorBody {
            error: "outcome reporting requires a recognized credential".into(),
        })));
    }
    let projects = state.policy.resolve(key.as_deref());
    let owned = state.policy.owned_projects(key.as_deref());
    let outcome = req.outcome.trim().to_string();
    if !["used", "helpful", "unhelpful", "declined"].contains(&outcome.as_str()) {
        return Err((StatusCode::BAD_REQUEST, Json(ErrorBody {
            error: "outcome must be one of used|helpful|unhelpful|declined".into(),
        })));
    }
    let project = req.project.trim().to_string();
    if project.is_empty() || !owned.contains(&project) {
        return Err((StatusCode::FORBIDDEN, Json(ErrorBody {
            error: "project not owned by this credential".into(),
        })));
    }
    let actor = key
        .as_deref()
        .and_then(|k| state.policy.keys.get(k))
        .map(|e| {
            let t = e.installation.trim();
            if t.is_empty() { "agent".to_string() } else { t.to_string() }
        })
        .unwrap_or_else(|| "agent".to_string());
    let guard = lock_store(&state)?;
    // The report is accepted only for revisions visible to this caller —
    // outcome evidence attaches to what the caller could have received.
    let metas = mem_core::store::all_revision_meta(&guard).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorBody { error: format!("store error: {e}") })))?;
    let mut visible = false;
    for m in &metas {
        if m.revision == req.revision
            && mem_core::store::visible_to(&guard, m, &projects).map_err(|e| (StatusCode::INTERNAL_SERVER_ERROR, Json(ErrorBody { error: format!("store error: {e}") })))?
        {
            visible = true;
            break;
        }
    }
    if !visible {
        return Err((StatusCode::NOT_FOUND, Json(ErrorBody {
            error: "revision not found or not permitted".into(),
        })));
    }
    let detail = req.note.clone().unwrap_or_default();
    mem_core::brief::record_usage(&guard, &outcome, &req.revision, &project, &actor, &detail);
    Ok(Json(serde_json::json!({
        "status": "recorded",
        "revision": req.revision,
        "outcome": outcome,
    })))
}

async fn health_handler(
    State(state): State<Arc<AppState>>,
) -> Json<serde_json::Value> {
    let degraded = state.index_degraded.load(std::sync::atomic::Ordering::Relaxed);
    let (hits, misses) = state.qcache.stats();
    Json(serde_json::json!({
        "status": "ok",
        "index_status": if degraded { "degraded" } else { "indexed" },
        "search_cache": {"hits": hits, "misses": misses},
    }))
}

async fn citation_handler(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
    headers: axum::http::HeaderMap,
    Query(q): Query<CitationQuery>,
) -> Result<Json<mem_core::types::CitationOpen>, (StatusCode, Json<ErrorBody>)> {
    let key = key_from_headers(&headers, q.key.as_deref());
    let projects = state.policy.resolve(key.as_deref());
    // Same upfront rule as search: an invalid attestation fails loudly even
    // when the citation itself would have been a 404.
    if q.active_project.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_some() {
        recipient_project(&state.policy, key.as_deref(), q.active_project.as_deref())?;
    }
    let store = lock_store(&state)?;
    match store.open_citation_for_projects(&token, &projects) {
        Ok(Some(open)) => {
            let actor = key
                .as_deref()
                .and_then(|k| state.policy.keys.get(k))
                .map(|e| {
                    let t = e.installation.trim();
                    if t.is_empty() { "agent".to_string() } else { t.to_string() }
                })
                .unwrap_or_else(|| "agent".to_string());
            let recipient = recipient_project(&state.policy, key.as_deref(), q.active_project.as_deref())?;
            mem_core::brief::record_usage(&store, "citation_opened", &open.revision, &recipient, &actor, "");
            Ok(Json(open))
        }
        Ok(None) => Err((
            StatusCode::NOT_FOUND,
            Json(ErrorBody {
                error: "citation not found or not permitted".to_string(),
            }),
        )),
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody { error: e.to_string() }),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::query_scope_of;

    fn scopes(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn corpus_derived_scope_recognizes_owner_defined_values() {
        let known = scopes(&["staging", "canary", "eu"]);
        assert_eq!(query_scope_of("is the canary deploy automated?", &known), "canary");
        assert_eq!(query_scope_of("what applies in the EU region?", &known), "eu");
        assert_eq!(query_scope_of("staging approval flow", &known), "staging");
    }

    #[test]
    fn unknown_scopes_are_not_invented() {
        let known = scopes(&["staging"]);
        // "canary" is not a corpus scope here: no derivation, no false scoped read.
        assert_eq!(query_scope_of("is the canary deploy automated?", &known), "");
        assert_eq!(query_scope_of("ordinary factual question", &known), "");
    }

    #[test]
    fn prod_alias_maps_to_production() {
        assert_eq!(query_scope_of("prod deployment rule", &scopes(&["production"])), "production");
        assert_eq!(query_scope_of("prod deployment rule", &scopes(&["staging"])), "production");
    }

    #[test]
    fn multi_scope_queries_are_broad_not_arbitrary() {
        // "compare staging and production" mentions two distinct recognized
        // scopes: the derivation must abstain to broad rather than picking
        // whichever scope the corpus ordering happened to return first.
        let known = scopes(&["staging", "production"]);
        assert_eq!(query_scope_of("compare staging and production deploy rules", &known), "");
        assert_eq!(query_scope_of("diff production vs staging", &known), "");
        // repeating ONE scope is still that scope — distinctness, not mention count
        assert_eq!(query_scope_of("staging staging staging", &known), "staging");
        // the prod alias participates in ambiguity: prod + staging = two scopes
        assert_eq!(query_scope_of("compare prod and staging", &known), "");
        // prod alone still aliases to production
        assert_eq!(query_scope_of("prod deployment rule", &known), "production");
    }

    #[test]
    fn environment_vocabulary_is_recognized_even_when_absent_from_corpus() {
        // A production query is production-scoped even if the corpus only
        // carries staging corrections — scoped reads must filter staging
        // content (lifecycle s3 semantics).
        let staging_only = scopes(&["staging"]);
        assert_eq!(query_scope_of("what happened in production", &staging_only), "production");
        assert_eq!(query_scope_of("staging deployment rule", &[]), "staging");
    }

    #[test]
    fn policy_rejects_comma_bearing_project_names() {
        let policy: super::Policy = serde_json::from_value(serde_json::json!({
            "keys": {
                "k": { "installation": "i", "projects": ["alpha", "bad,project"] }
            }
        })).expect("policy shape");
        let err = policy.validate_project_names().expect_err("comma-bearing project rejected");
        assert!(err.contains("bad,project"), "{err}");
    }

}
