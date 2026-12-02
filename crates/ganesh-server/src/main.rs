mod owner;
mod tier2api;

use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::Json,
    routing::{get, post},
    Router,
};
use ganesh_core::search::RetrievalConfig;
use ganesh_core::store::Store;
use ganesh_core::types::{ErrorBody, SearchRequest};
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
    /// Sticky degradation flag: set when a post-mutation index rebuild fails
    /// (the error is also logged to stderr at failure time), cleared when a
    /// rebuild succeeds. Surfaced on /v1/health so operators can see degraded
    /// search freshness instead of the failure vanishing into a `.ok()`.
    pub index_degraded: std::sync::atomic::AtomicBool,
}

#[tokio::main]
async fn main() {
    ganesh_core::rerank::enforce_requirement("ganesh-server");
    ganesh_core::qa_verify::enforce_requirement("ganesh-server");
    ganesh_core::embed::enforce_requirement("ganesh-server");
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
    let store = Store::open(std::path::Path::new(&db_path)).expect("open store");
    // Pre-fix credential remediation: databases written before the credential
    // -hygiene round can carry raw bearer keys in revisions.author and audit
    // detail. Exact configured-key matches are redacted to the key's
    // installation label once at startup — upgrade remediation is automatic
    // rather than operator-manual. Keys are installation-scoped secrets, so
    // exact-match replacement cannot collide with legitimate content.
    {
        let mut redacted = 0usize;
        for (key, entry) in &policy.keys {
            let label = {
                let t = entry.installation.trim();
                if t.is_empty() { "owner".to_string() } else { t.to_string() }
            };
            redacted += store
                .conn
                .execute("UPDATE revisions SET author = ?1 WHERE author = ?2", rusqlite::params![label, key])
                .unwrap_or(0);
            // Audit detail is prose, not a column exact-match — but naive
            // substring REPLACE would also rewrite the key when it appears
            // inside a LONGER token (key-alpha inside key-alphabet), altering
            // unrelated audit text. Token-boundary replacement: only exact
            // key occurrences delimited by non-token characters count.
            let mut stmt = store
                .conn
                .prepare("SELECT rowid, detail FROM audit_events WHERE instr(detail, ?1) > 0")
                .expect("audit scan");
            let rows: Vec<(i64, String)> = stmt
                .query_map(rusqlite::params![key], |r| Ok((r.get(0)?, r.get(1)?)))
                .expect("audit rows")
                .flatten()
                .collect();
            for (rowid, detail) in rows {
                let redacted_detail = redact_token(&detail, key, &label);
                if redacted_detail != detail {
                    redacted += store
                        .conn
                        .execute(
                            "UPDATE audit_events SET detail = ?1 WHERE rowid = ?2",
                            rusqlite::params![redacted_detail, rowid],
                        )
                        .unwrap_or(0);
                }
            }
        }
        if redacted > 0 {
            eprintln!("credential remediation: redacted {redacted} pre-fix row(s) bearing raw key material");
        }
    }
    // Stale-index recovery: the post-correction rebuild is best-effort, so a
    // crash or failure there must not leave content permanently invisible to
    // FTS/dense retrieval. Passage rows are the system of record; when the
    // FTS index diverges (including a missing table after a failed DROP), the
    // index is rebuilt once at startup. Steady state costs one count query.
    {
        let passages: i64 = store.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0)).unwrap_or(0);
        let fts: i64 = store.conn.query_row("SELECT COUNT(*) FROM passages_fts", [], |r| r.get(0)).unwrap_or(-1);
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
        if passages > 0 && ganesh_core::embed::available() {
            let stored_dim: Option<usize> = store
                .conn
                .query_row("SELECT value FROM kv_meta WHERE key = 'embed_dim'", [], |r| r.get::<_, String>(0))
                .ok()
                .and_then(|v| v.parse().ok());
            let stored_model: Option<String> = store
                .conn
                .query_row("SELECT value FROM kv_meta WHERE key = 'embed_model'", [], |r| r.get::<_, String>(0))
                .ok();
            let active_dim = ganesh_core::embed::model_dim();
            let active_model = ganesh_core::embed::model_hash();
            // Completeness is part of validity: correct watermarks over
            // partial embeddings is exactly what a crash between batch start
            // and finish leaves behind, and watermark comparison alone can
            // never see it. Every passage must carry an embedding row, and
            // every row must be exactly dim*4 bytes (f32 width) — a truncated
            // or foreign-width blob is silently wrong recall.
            let missing: i64 = store
                .conn
                .query_row(
                    "SELECT COUNT(*) FROM passages p LEFT JOIN embeddings e ON e.passage_id = p.id WHERE e.passage_id IS NULL",
                    [],
                    |r| r.get(0),
                )
                .unwrap_or(0);
            let malformed: i64 = if active_dim > 0 {
                store
                    .conn
                    .query_row(
                        "SELECT COUNT(*) FROM embeddings WHERE length(vector) != ?1",
                        rusqlite::params![(active_dim * 4) as i64],
                        |r| r.get(0),
                    )
                    .unwrap_or(0)
            } else {
                0
            };
            let invalid = active_dim > 0
                && (stored_dim != Some(active_dim)
                    || stored_model.as_deref() != Some(active_model.as_str())
                    || missing > 0
                    || malformed > 0);
            if invalid {
                eprintln!(
                    "embedding validity unestablished, stale or incomplete (dim {stored_dim:?} vs {active_dim}, model {stored_model:?} vs {active_model}, missing rows {missing}, malformed rows {malformed}) — rebuilding index"
                );
                store.rebuild_index().expect("startup embedding-validity rebuild");
            }
        }
    }
    let state = Arc::new(AppState {
        store: Mutex::new(store),
        config: RetrievalConfig::default(),
        policy,
        index_degraded: std::sync::atomic::AtomicBool::new(false),
    });

    let app = Router::new()
        .route("/v1/search", post(search_handler))
        .route("/v1/brief", post(brief_handler))
        .route("/v1/events/use", post(use_event_handler))
        .route("/v1/evidence", post(tier2api::evidence_handler))
        .route("/v1/checkpoints", post(tier2api::checkpoint_handler))
        .route("/v1/lessons", post(tier2api::lesson_handler))
        .route("/v1/citations/:token", get(citation_handler))
        .route("/v1/health", get(health_handler))
        .route("/v1/revisions", get(owner::list_revisions_handler))
        .route("/v1/value", get(owner::value_handler))
        .route("/v1/revisions/:id", get(owner::revision_detail_handler))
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
) -> Result<Json<ganesh_core::types::SearchResponse>, (StatusCode, Json<ErrorBody>)> {
    // Access resolution is credential-only; `caller` remains an informational
    // label. Headers preferred (X-Ganesh-Key / Bearer) so keys stay out of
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
        let valid = ganesh_core::types::valid_calendar_date(a);
        if !valid {
            return Err((
                StatusCode::BAD_REQUEST,
                Json(ErrorBody {
                    error: "invalid as_of: expected YYYY-MM-DD".to_string(),
                }),
            ));
        }
    }
    let as_of = req.as_of.clone().unwrap_or_else(ganesh_core::types::now_iso);
    let top_k = req.top_k.unwrap_or(3);
    // Explicit scope takes precedence; otherwise derive from corpus-known
    // scopes inside the store closure below.
    let explicit_scope = req.scope.clone().map(|s| s.trim().to_string()).filter(|s| !s.is_empty());
    let query = req.query.clone();
    let as_of2 = as_of.clone();
    let cfg = state.config.clone();
    let state2 = Arc::clone(&state);
    let response = tokio::task::spawn_blocking(move || {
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
        let insufficient = |q: &str, t: &str| ganesh_core::types::SearchResponse {
            status: "insufficient_context".to_string(),
            query: q.to_string(),
            passages: vec![],
            confidence: "insufficient_context".to_string(),
            top_margin: None,
            effective_time: t.to_string(),
            qa_margin: None,
            idf_union_coverage: None,
            qa_passages: None,
        };
        // Embed OUTSIDE the store lock: ONNX inference is the expensive part
        // of the fetch phase and must not serialize against other readers.
        let qvec = ganesh_core::embed::embed_query(&query);
        let view = {
            let guard = state2.store.lock().unwrap();
            let scope = match &explicit_scope {
                Some(s) => s.clone(),
                None => query_scope_of(&query, &ganesh_core::store::distinct_scopes(&guard)),
            };
            ganesh_core::search::fetch_phase(&guard, &query, qvec.as_deref(), &projects, &as_of2, top_k, &scope, &cfg)
        };
        match view.0 {
            Some(v) => ganesh_core::search::evaluate_phase(&v, &query, &as_of2, &view.1),
            None => insufficient(&query, &as_of2),
        }
    })
    .await;
    // Internal failure (panic, poisoned store mutex, cancelled blocking task)
    // must never masquerade as honest abstention: insufficient_context is a
    // semantic verdict about evidence, not a disposition for operational
    // failure.
    match response {
        Ok(r) => {
            // Delivery telemetry: one event per distinct revision shipped in
            // this response, attributed to the memory's home project with the
            // non-secret installation actor.
            if !r.passages.is_empty() {
                let actor = key
                    .as_deref()
                    .and_then(|k| state.policy.keys.get(k))
                    .map(|e| {
                        let t = e.installation.trim();
                        if t.is_empty() { "agent".to_string() } else { t.to_string() }
                    })
                    .unwrap_or_else(|| "agent".to_string());
                let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
                let guard = state.store.lock().unwrap();
                for hit in &r.passages {
                    if seen.insert(hit.revision.clone()) {
                        let recipient = recipient_project(&state.policy, key.as_deref(), req.active_project.as_deref())?;
                        ganesh_core::brief::record_usage(&guard, "delivered", &hit.revision, &recipient, &actor, "search");
                    }
                }
            }
            Ok(Json(r))
        }
        Err(e) => Err((
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(ErrorBody {
                error: format!("internal_error: search evaluation failed ({e})"),
            }),
        )),
    }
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
fn recipient_project(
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

/// Credential resolution: prefer `X-Ganesh-Key` or `Authorization: Bearer`
/// headers so API keys never leak into URL query logs; the `?key=` query
/// parameter remains as a backward-compatible fallback for existing callers.
pub(crate) fn key_from_headers(headers: &axum::http::HeaderMap, query_key: Option<&str>) -> Option<String> {
    if let Some(v) = headers.get("x-ganesh-key").and_then(|v| v.to_str().ok()) {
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
    if !projects.iter().any(|p| *p == project) {
        return Err((StatusCode::FORBIDDEN, Json(ErrorBody {
            error: "project not permitted for this credential".into(),
        })));
    }
    if let Some(a) = req.as_of.as_deref() {
        if !ganesh_core::types::valid_calendar_date(a) {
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
    let guard = state.store.lock().unwrap();
    // Same temporal contract as /v1/search: an omitted as_of means NOW, so
    // future-dated records stay invisible to current briefs. Explicit
    // historical or future as_of values still answer exactly as requested.
    let as_of = req.as_of.clone().unwrap_or_else(ganesh_core::types::now_iso);
    let (brief, surfaced) = ganesh_core::brief::build_brief(&guard, &projects, &project, Some(&as_of), &scope);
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
        ganesh_core::brief::record_usage(&guard, "delivered", rev, &project, &actor, "brief");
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
    if project.is_empty() || !owned.iter().any(|p| *p == project) {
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
    let guard = state.store.lock().unwrap();
    // The report is accepted only for revisions visible to this caller —
    // outcome evidence attaches to what the caller could have received.
    let metas = ganesh_core::store::all_revision_meta(&guard);
    let visible = metas
        .iter()
        .any(|m| m.revision == req.revision && ganesh_core::store::visible_to(&guard, m, &projects));
    if !visible {
        return Err((StatusCode::NOT_FOUND, Json(ErrorBody {
            error: "revision not found or not permitted".into(),
        })));
    }
    let detail = req.note.clone().unwrap_or_default();
    ganesh_core::brief::record_usage(&guard, &outcome, &req.revision, &project, &actor, &detail);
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
    Json(serde_json::json!({
        "status": "ok",
        "index_status": if degraded { "degraded" } else { "rebuilt" },
    }))
}

async fn citation_handler(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
    headers: axum::http::HeaderMap,
    Query(q): Query<CitationQuery>,
) -> Result<Json<ganesh_core::types::CitationOpen>, (StatusCode, Json<ErrorBody>)> {
    let key = key_from_headers(&headers, q.key.as_deref());
    let projects = state.policy.resolve(key.as_deref());
    // Same upfront rule as search: an invalid attestation fails loudly even
    // when the citation itself would have been a 404.
    if q.active_project.as_deref().map(str::trim).filter(|s| !s.is_empty()).is_some() {
        recipient_project(&state.policy, key.as_deref(), q.active_project.as_deref())?;
    }
    let caller = projects.join(",");
    let store = state.store.lock().unwrap();
    match store.open_citation(&token, &caller) {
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
            ganesh_core::brief::record_usage(&store, "citation_opened", &open.revision, &recipient, &actor, "");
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
}

/// Replace occurrences of `key` in `text` with `label`, but only where the
/// key appears as a whole token — bounded on both sides by start/end of
/// string or a character outside the bearer-token alphabet. Substring
/// matches inside longer tokens (key-alpha inside key-alphabet2) are left
/// untouched: they are not the configured key.
fn redact_token(text: &str, key: &str, label: &str) -> String {
    fn token_char(c: char) -> bool {
        c.is_ascii_alphanumeric() || c == '-' || c == '_'
    }
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(pos) = rest.find(key) {
        let before_ok = rest[..pos].chars().last().map_or(true, |c| !token_char(c));
        let after = &rest[pos + key.len()..];
        let after_ok = after.chars().next().map_or(true, |c| !token_char(c));
        if before_ok && after_ok {
            out.push_str(&rest[..pos]);
            out.push_str(label);
        } else {
            out.push_str(&rest[..pos + key.len()]);
        }
        rest = after;
    }
    out.push_str(rest);
    out
}
