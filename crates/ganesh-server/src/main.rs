mod owner;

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
struct Policy {
    #[serde(default)]
    pub keys: HashMap<String, KeyEntry>,
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct KeyEntry {
    #[serde(default)]
    installation: String,
    #[serde(default)]
    projects: Vec<String>,
    /// Owner keys may use the owner inspection/correction/deletion API and UI.
    #[serde(default)]
    pub owner: bool,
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
}

pub struct AppState {
    pub store: Mutex<Store>,
    config: RetrievalConfig,
    pub policy: Policy,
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
    let state = Arc::new(AppState {
        store: Mutex::new(store),
        config: RetrievalConfig::default(),
        policy,
    });

    let app = Router::new()
        .route("/v1/search", post(search_handler))
        .route("/v1/citations/:token", get(citation_handler))
        .route("/v1/health", get(|| async { "ok" }))
        .route("/v1/revisions", get(owner::list_revisions_handler))
        .route("/v1/revisions/:id", get(owner::revision_detail_handler))
        .route("/v1/revisions/:id/timeline", get(owner::revision_timeline_handler))
        .route("/v1/revisions/:id/correct", post(owner::correct_revision_handler))
        .route("/v1/revisions/:id/withdraw", post(owner::withdraw_revision_handler))
        .route("/v1/sources/:id", axum::routing::delete(owner::delete_source_handler))
        .route("/ui", get(owner::ui_handler))
        .with_state(state);

    let listener = tokio::net::TcpListener::bind(bind).await.expect("bind");
    let addr = listener.local_addr().expect("local addr");
    // Machine-readable readiness line consumed by the bench harness.
    println!("listening {addr}");
    axum::serve(listener, app).await.expect("serve");
}

/// Environment scope mentioned in the query, for scoped supersession. Kept
/// deliberately minimal: exact lowercase word match on known scope terms.
fn query_scope_of(query: &str) -> String {
    let low = query.to_lowercase();
    for scope in ["staging", "production", "prod", "dev", "development"] {
        if low.split(|c: char| !c.is_alphanumeric()).any(|w| w == scope) {
            return if scope == "prod" { "production".to_string() } else { scope.to_string() };
        }
    }
    String::new()
}

async fn search_handler(
    State(state): State<Arc<AppState>>,
    Json(req): Json<SearchRequest>,
) -> Json<ganesh_core::types::SearchResponse> {
    // Access resolution is credential-only. `caller` remains an informational
    // label; `key` is resolved against the server policy. No request field can
    // widen the project set.
    let projects = state.policy.resolve(req.key.as_deref());
    let as_of = req.as_of.clone().unwrap_or_else(ganesh_core::types::now_iso);
    let top_k = req.top_k.unwrap_or(3);
    let query_scope = query_scope_of(&req.query);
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
        let view = {
            let guard = state2.store.lock().unwrap();
            ganesh_core::search::fetch_phase(&guard, &query, &projects, &as_of2, top_k, &query_scope, &cfg)
        };
        match view.0 {
            Some(v) => ganesh_core::search::evaluate_phase(&v, &query, &as_of2, &view.1),
            None => insufficient(&query, &as_of2),
        }
    })
    .await
    .unwrap_or_else(|_| ganesh_core::types::SearchResponse {
        status: "insufficient_context".to_string(),
        query: req.query.clone(),
        passages: vec![],
        confidence: "insufficient_context".to_string(),
        top_margin: None,
        effective_time: as_of.clone(),
        qa_margin: None,
        idf_union_coverage: None,
            qa_passages: None,
    });
    Json(response)
}

#[derive(serde::Deserialize)]
struct CitationQuery {
    key: Option<String>,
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

async fn citation_handler(
    State(state): State<Arc<AppState>>,
    Path(token): Path<String>,
    headers: axum::http::HeaderMap,
    Query(q): Query<CitationQuery>,
) -> Result<Json<ganesh_core::types::CitationOpen>, (StatusCode, Json<ErrorBody>)> {
    let key = key_from_headers(&headers, q.key.as_deref());
    let projects = state.policy.resolve(key.as_deref());
    let caller = projects.join(",");
    let store = state.store.lock().unwrap();
    match store.open_citation(&token, &caller) {
        Ok(Some(open)) => Ok(Json(open)),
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
