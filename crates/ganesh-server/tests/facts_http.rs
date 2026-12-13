//! HTTP contract tests for durable facts: credential-derived write/read
//! authority, deterministic grounding failures, Tier-1 citations and
//! owner-only staleness maintenance.

use ganesh_core::citation::sha256_hex;
use ganesh_core::facts::sha256_span_prefix;
use ganesh_core::store::Store;
use ganesh_core::types::ManifestEntry;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().unwrap()
}

fn entry(revision: &str, project: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: "fact-article".into(), title: "Fact article".into(), pageid: 0,
        revision: revision.into(), revision_url: String::new(), publisher: "t".into(), url: String::new(),
        license: "CC0".into(), license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
        author: "seed".into(), source_type: "log".into(), project: project.into(), scope: String::new(),
        authority: 0, supersedes: None, supersede_mode: String::new(), claim_key: String::new(),
        audience: String::new(), supports: vec![],
    }
}

struct Server {
    child: Child,
    rest: String,
}
impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn post(rest: &str, path: &str, key: &str, body: Value) -> (u16, Value) {
    let mut req = ureq::post(&format!("{rest}{path}"));
    if !key.is_empty() {
        req = req.set("X-Ganesh-Key", key);
    }
    match req.send_json(body) {
        Ok(r) => (r.status(), r.into_json::<Value>().unwrap_or(json!({}))),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json::<Value>().unwrap_or(json!({}))),
        Err(e) => (599, json!({"error": format!("{e}")})),
    }
}

fn get(rest: &str, path: &str, key: &str) -> (u16, Value) {
    let mut req = ureq::get(&format!("{rest}{path}"));
    if !key.is_empty() {
        req = req.set("X-Ganesh-Key", key);
    }
    match req.call() {
        Ok(r) => (r.status(), r.into_json::<Value>().unwrap_or(json!({}))),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json::<Value>().unwrap_or(json!({}))),
        Err(e) => (599, json!({"error": format!("{e}")})),
    }
}

fn boot() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("facts.db");
    let text = "Alice lives in Paris.\nAlice uses Postgres as primary database.";
    let mut store = Store::open(&db).unwrap();
    let mut e = entry("fact-ev-r1", "alpha");
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
    store.rebuild_index().unwrap();
    drop(store);
    let policy = dir.path().join("policy.json");
    std::fs::write(&policy, json!({"keys":{
        "key-alpha":{"installation":"alpha-owner","projects":["alpha"],"owner":true},
        "key-beta":{"installation":"beta-user","projects":["beta"],"owner":false}
    }}).to_string()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_ganesh-server"))
        .arg("--db").arg(&db).arg("--bind").arg("127.0.0.1:0").arg("--policy").arg(&policy)
        .current_dir(workspace_root()).stdout(Stdio::piped()).stderr(Stdio::null()).spawn().unwrap();
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).unwrap();
    let addr = line.trim().strip_prefix("listening ").unwrap().to_string();
    std::thread::spawn(move || {
        let mut sink = String::new();
        loop {
            sink.clear();
            match stdout.read_line(&mut sink) {
                Ok(0) | Err(_) => break,
                Ok(_) => {}
            }
        }
    });
    (Server { child, rest: format!("http://{addr}") }, dir)
}

fn passage(rest: &str) -> (String, String) {
    let (st, detail) = get(rest, "/v1/revisions/fact-ev-r1", "key-alpha");
    assert_eq!(st, 200, "{detail}");
    let p = detail["passages"].as_array().unwrap().first().unwrap();
    (p["passage_id"].as_str().unwrap().to_string(), p["text"].as_str().unwrap().to_string())
}

fn support(passage_id: &str, text: &str, needle: &str, digest: Option<String>) -> Value {
    let start = text.find(needle).unwrap();
    let end = start + needle.len();
    json!({"passage_id": passage_id, "span_start": start, "span_end": end,
        "span_digest": digest.unwrap_or_else(|| sha256_span_prefix(&text.as_bytes()[start..end]))})
}

fn fact_body(passage_id: &str, text: &str, digest: Option<String>) -> Value {
    json!({
        "idempotency_key":"http-fact-1", "project":"alpha", "subject":"Alice", "predicate":"lives_in",
        "object_text":"Paris", "slot_cardinality":"single", "valid_from":"2026-01-01",
        "supports":[support(passage_id, text, "Alice lives in Paris", digest)]
    })
}

#[test]
fn facts_rest_auth_grounding_visibility_citations_and_archival() {
    let (server, _tmp) = boot();
    let rest = server.rest.clone();
    let (pid, text) = passage(&rest);
    let good = fact_body(&pid, &text, None);

    let (st, _) = post(&rest, "/v1/facts", "", good.clone());
    assert_eq!(st, 403, "unauthenticated write must be forbidden");
    let (st, _) = post(&rest, "/v1/facts", "key-beta", good.clone());
    assert_eq!(st, 403, "non-owner write must be forbidden");

    let bad = fact_body(&pid, &text, Some("0".repeat(24)));
    let (st, body) = post(&rest, "/v1/facts", "key-alpha", bad);
    assert_eq!(st, 400, "digest mismatch must be HTTP 400: {body}");

    let (st, receipt) = post(&rest, "/v1/facts", "key-alpha", good.clone());
    assert_eq!(st, 200, "grounded owner write: {receipt}");
    assert_eq!(receipt["status"].as_str(), Some("inserted"));
    let fact_id = receipt["fact_id"].as_str().unwrap().to_string();
    let (st, repeat) = post(&rest, "/v1/facts", "key-alpha", good);
    assert_eq!(st, 200);
    assert_eq!(repeat["status"].as_str(), Some("already_present"));
    assert_eq!(repeat["fact_id"].as_str(), Some(fact_id.as_str()));

    let search = json!({"query":"Where does Alice live?","as_of":"2026-01-15"});
    let (st, alpha) = post(&rest, "/v1/facts/search", "key-alpha", search.clone());
    assert_eq!(st, 200, "{alpha}");
    assert_eq!(alpha["status"].as_str(), Some("ok"));
    assert_eq!(alpha["facts"][0]["object"].as_str(), Some("Paris"));
    let token = alpha["facts"][0]["citations"][0].as_str().expect("tier1 citation");
    let (ct, opened) = get(&rest, &format!("/v1/citations/{token}"), "key-alpha");
    assert_eq!(ct, 200, "fact citation opens through the immutable tier1 ledger: {opened}");
    assert_eq!(opened["revision"].as_str(), Some("fact-ev-r1"));

    let (st, beta) = post(&rest, "/v1/facts/search", "key-beta", search);
    assert_eq!(st, 200);
    assert_eq!(beta["status"].as_str(), Some("insufficient_context"), "project visibility is credential-derived");

    let profile_q = json!({"query":"Where does Alice live?","as_of":"2026-01-15"});
    let (st, alpha_profile) = post(&rest, "/v1/facts/profile", "key-alpha", profile_q.clone());
    assert_eq!(st, 200, "{alpha_profile}");
    assert_eq!(alpha_profile["status"].as_str(), Some("ok"));
    assert_eq!(alpha_profile["entity_profiles"][0]["entity"].as_str(), Some("Alice"));
    let ptoken = alpha_profile["entity_profiles"][0]["categories"][0]["items"][0]["citations"][0].as_str().expect("profile citation");
    let (ct, opened) = get(&rest, &format!("/v1/citations/{ptoken}"), "key-alpha");
    assert_eq!(ct, 200, "profile citation opens through tier1: {opened}");
    let (st, beta_profile) = post(&rest, "/v1/facts/profile", "key-beta", profile_q);
    assert_eq!(st, 200);
    assert_eq!(beta_profile["status"].as_str(), Some("insufficient_context"), "profile visibility is fail-closed: {beta_profile}");

    let (st, _) = post(&rest, "/v1/facts/archive-stale", "key-beta", json!({"as_of":"2035-01-01","stale_after_days":30}));
    assert_eq!(st, 403, "archive is owner-only");
    let (st, report) = post(&rest, "/v1/facts/archive-stale", "key-alpha", json!({"as_of":"2035-01-01","stale_after_days":30,"project":"alpha"}));
    assert_eq!(st, 200, "{report}");
    assert_eq!(report["archived"].as_u64(), Some(1));
    let (st, hidden) = post(&rest, "/v1/facts/search", "key-alpha", json!({"query":"Alice lives in","as_of":"2035-01-02"}));
    assert_eq!(st, 200);
    assert_eq!(hidden["status"].as_str(), Some("insufficient_context"));
    let (st, explicit) = post(&rest, "/v1/facts/search", "key-alpha", json!({"query":"Alice lives in","as_of":"2035-01-02","include_archived":true}));
    assert_eq!(st, 200);
    assert_eq!(explicit["status"].as_str(), Some("ok"));
    assert_eq!(explicit["facts"][0]["staleness_tier"].as_str(), Some("archived"));
    let (st, hidden_profile) = post(&rest, "/v1/facts/profile", "key-alpha", json!({"query":"Alice lives in","as_of":"2035-01-02"}));
    assert_eq!(st, 200);
    assert_eq!(hidden_profile["status"].as_str(), Some("insufficient_context"), "archived fact hidden from default profile");
}

#[test]
fn fact_edges_rest_owner_only_validation_and_zero_oracle_leak() {
    let (server, _tmp) = boot();
    let rest = server.rest.clone();
    let (pid, text) = passage(&rest);

    // Two grounded facts in project alpha.
    let mut f1 = fact_body(&pid, &text, None);
    f1["idempotency_key"] = json!("edge-f1");
    let (st, r1) = post(&rest, "/v1/facts", "key-alpha", f1);
    assert_eq!(st, 200, "{r1}");
    let fact1 = r1["fact_id"].as_str().unwrap().to_string();
    let mut f2 = fact_body(&pid, &text, None);
    f2["idempotency_key"] = json!("edge-f2");
    f2["predicate"] = json!("uses");
    f2["object_text"] = json!("Postgres");
    f2["slot_cardinality"] = json!("multi");
    f2["supports"] = json!([support(&pid, &text, "Alice uses Postgres as primary database", None)]);
    let (st, r2) = post(&rest, "/v1/facts", "key-alpha", f2);
    assert_eq!(st, 200, "{r2}");
    let fact2 = r2["fact_id"].as_str().unwrap().to_string();

    let edge = |from: &str, to: &str, ty: &str| json!({
        "project": "alpha", "from_fact_id": from, "to_fact_id": to, "edge_type": ty
    });

    // Non-owner / unauthorized credentials are rejected with 403.
    let (st, _) = post(&rest, "/v1/facts/edges", "key-beta", edge(&fact2, &fact1, "depends_on"));
    assert_eq!(st, 403, "non-owner edge write forbidden");
    let (st, _) = post(&rest, "/v1/facts/edges", "", edge(&fact2, &fact1, "depends_on"));
    assert_eq!(st, 403, "anonymous edge write forbidden");

    // Malformed shapes are 400: self-loop, unknown edge type, missing revision.
    let (st, _) = post(&rest, "/v1/facts/edges", "key-alpha", edge(&fact1, &fact1, "depends_on"));
    assert_eq!(st, 400, "self-loop rejected");
    let (st, _) = post(&rest, "/v1/facts/edges", "key-alpha", edge(&fact2, &fact1, "bogus_type"));
    assert_eq!(st, 400, "invalid edge type rejected");
    let mut missing_rev = edge(&fact2, &fact1, "depends_on");
    missing_rev["revision"] = json!("rev-does-not-exist");
    let (st, _) = post(&rest, "/v1/facts/edges", "key-alpha", missing_rev);
    assert_eq!(st, 400, "missing establishing revision rejected");

    // Unknown fact endpoints are 404 with zero oracle leak about existence.
    let (st, _) = post(&rest, "/v1/facts/edges", "key-alpha", edge(&fact2, "fact-nonexistent", "depends_on"));
    assert_eq!(st, 404, "missing endpoint is oracle-free 404");

    // Owner write succeeds and is idempotent.
    let (st, receipt) = post(&rest, "/v1/facts/edges", "key-alpha", edge(&fact2, &fact1, "depends_on"));
    assert_eq!(st, 200, "{receipt}");
    assert_eq!(receipt["status"], json!("inserted"));
    let (st, repeat) = post(&rest, "/v1/facts/edges", "key-alpha", edge(&fact2, &fact1, "depends_on"));
    assert_eq!(st, 200);
    assert_eq!(repeat["status"], json!("already_present"));
}

