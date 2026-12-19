//! HTTP contract tests for durable facts: credential-derived write/read
//! authority, deterministic grounding failures, Tier-1 citations and
//! owner-only staleness maintenance.

use mem_core::citation::sha256_hex;
use mem_core::facts::sha256_span_prefix;
use mem_core::store::Store;
use mem_core::types::ManifestEntry;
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
        req = req.set(mem_brand::AUTH_HEADER, key);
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
        req = req.set(mem_brand::AUTH_HEADER, key);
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
        "key-beta":{"installation":"beta-user","projects":["beta"],"owner":false},
        "key-alpha-nonowner":{"installation":"alpha-nonowner","projects":["alpha"],"owner":false}
    }}).to_string()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_mem-server"))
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

fn sibling_binary(name: &str) -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    for dir in exe.ancestors().skip(1) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return candidate;
        }
        if dir.file_name().is_some_and(|n| n == "target") {
            break;
        }
    }
    panic!("sibling binary {name} not found beside {}", exe.display());
}

fn mcp_session(rest: &str, key: &str) -> (Child, std::process::ChildStdin, std::io::Lines<BufReader<std::process::ChildStdout>>) {
    let mut child = Command::new(sibling_binary("mem-mcp"))
        .env("MEM_REST_URL", rest)
        .env("MEM_API_KEY", key)
        .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null())
        .spawn().unwrap();
    let stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    (child, stdin, BufReader::new(stdout).lines())
}

fn mcp_call(
    stdin: &mut std::process::ChildStdin,
    lines: &mut std::io::Lines<BufReader<std::process::ChildStdout>>,
    id: u64, name: &str, args: Value,
) -> Value {
    use std::io::Write;
    let msg = json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}});
    writeln!(stdin, "{}", msg).unwrap();
    stdin.flush().unwrap();
    for line in lines.by_ref() {
        let line = line.unwrap();
        if line.trim().is_empty() { continue; }
        let v: Value = serde_json::from_str(&line).unwrap_or(json!({}));
        if v["id"] == json!(id) { return v; }
    }
    json!({"error":"no response"})
}

#[test]
fn feedback_and_explain_rest_auth_matrix_and_mcp_parity() {
    let (server, _tmp) = boot();
    let rest = server.rest.clone();
    let (pid, text) = passage(&rest);
    let good = fact_body(&pid, &text, None);
    let (st, receipt) = post(&rest, "/v1/facts", "key-alpha", good.clone());
    assert_eq!(st, 200, "{receipt}");
    let fact_id = receipt["fact_id"].as_str().unwrap().to_string();

    // ---- Ranking feedback: any authenticated project caller, clamped ----
    let ranking = |target: &str, signal: &str| json!({
        "kind":"ranking","project":"alpha","target_kind":"fact","target_id":target,"signal":signal
    });
    let (st, _) = post(&rest, "/v1/feedback", "", ranking(&fact_id, "helpful"));
    assert_eq!(st, 403, "anonymous ranking feedback rejected");
    for _ in 0..6 {
        let (st, r) = post(&rest, "/v1/feedback", "key-alpha", ranking(&fact_id, "helpful"));
        assert_eq!(st, 200, "{r}");
    }
    let (st, r) = post(&rest, "/v1/feedback", "key-alpha", ranking(&fact_id, "helpful"));
    assert_eq!(st, 200);
    assert_eq!(r["bias"], json!(4.5), "bias hard-clamped at +4.5: {r}");
    let (st, _) = post(&rest, "/v1/feedback", "key-alpha", ranking("fact-nope", "helpful"));
    assert_eq!(st, 404, "missing target is oracle-free 404");
    let (st, _) = post(&rest, "/v1/feedback", "key-alpha", json!({
        "kind":"ranking","project":"alpha","target_kind":"fact","target_id":fact_id,"signal":"love"}));
    assert_eq!(st, 400, "invalid signal rejected");

    // ---- Belief feedback: owner-only, grounding enforced ----
    let retract = json!({"kind":"belief","project":"alpha","fact_id":fact_id,"action":"retract","reason":"wrong"});
    let (st, _) = post(&rest, "/v1/feedback", "key-beta", retract.clone());
    assert_eq!(st, 403, "non-owner belief feedback forbidden (poisoning control)");
    let mut ungrounded = retract.clone();
    ungrounded["action"] = json!("correct");
    ungrounded["object_text"] = json!("Lyon");
    let (st, _) = post(&rest, "/v1/feedback", "key-alpha", ungrounded);
    assert_eq!(st, 400, "ungrounded correct rejected");
    let (st, _) = post(&rest, "/v1/feedback", "key-alpha", json!({
        "kind":"belief","project":"alpha","fact_id":"fact-nonexistent","action":"retract"}));
    assert_eq!(st, 404, "foreign/missing fact oracle-free 404");
    // Key-beta cannot even retract its way into alpha: the project itself is foreign.
    let (st, _) = post(&rest, "/v1/feedback", "key-beta", json!({
        "kind":"belief","project":"alpha","fact_id":fact_id,"action":"retract"}));
    assert_eq!(st, 403, "cross-project belief write forbidden");

    // Owner retract succeeds and immediately withdraws the fact from reads.
    let (st, r) = post(&rest, "/v1/feedback", "key-alpha", retract);
    assert_eq!(st, 200, "{r}");
    assert_eq!(r["status"], json!("retracted"));
    let (st, search) = post(&rest, "/v1/facts/search", "key-alpha",
        json!({"query":"Alice lives in Paris","as_of":"2026-01-15","top_k":5}));
    assert_eq!(st, 200);
    assert!(search["facts"].as_array().unwrap().is_empty(), "retracted fact withdrawn from reads: {search}");

    // ---- explain: parity + oracle-free denial ----
    let (st, explanation) = post(&rest, "/v1/explain", "key-alpha", json!({"fact_id": fact_id, "as_of":"2026-01-15"}));
    assert_eq!(st, 200, "{explanation}");
    assert_eq!(explanation["status"], json!("ok"));
    assert_eq!(explanation["belief_status"], json!("retracted"), "explain sees retracted state: {explanation}");
    let (st, denied) = post(&rest, "/v1/explain", "key-beta", json!({"fact_id": fact_id}));
    assert_eq!(st, 200);
    assert_eq!(denied["status"], json!("not_found_or_ineligible"), "oracle-free denial: {denied}");
    assert!(denied.get("belief_status").is_none() || denied["belief_status"].is_null(), "zero metadata leak");

    // ---- Restoration over HTTP: confirm with grounded support lifts the retraction ----
    let confirm = json!({
        "kind":"belief","project":"alpha","fact_id":fact_id,"action":"confirm",
        "valid_from":"2026-01-10",
        "supports":[support(&pid, &text, "Alice lives in Paris", None)]
    });
    let (st, r) = post(&rest, "/v1/feedback", "key-alpha", confirm);
    assert_eq!(st, 200, "{r}");
    let (st, search) = post(&rest, "/v1/facts/search", "key-alpha",
        json!({"query":"Alice lives in Paris","as_of":"2026-01-15","top_k":5}));
    assert_eq!(st, 200);
    assert!(!search["facts"].as_array().unwrap().is_empty(), "grounded confirm restores: {search}");

    // ---- MCP parity: explain_fact and submit_feedback forward verbatim ----
    let (mut mcp, mut stdin, mut lines) = mcp_session(&rest, "key-alpha");
    let explained = mcp_call(&mut stdin, &mut lines, 1, "explain_fact", json!({"fact_id": fact_id, "as_of":"2026-01-15"}));
    let text = explained["result"]["content"][0]["text"].as_str().unwrap_or("");
    let parsed: Value = serde_json::from_str(text).unwrap_or(json!({}));
    assert_eq!(parsed["status"], json!("ok"), "mcp explain parity: {text}");
    assert_eq!(parsed["belief_status"], json!("active"), "restored through MCP: {text}");
    let fb = mcp_call(&mut stdin, &mut lines, 2, "submit_feedback", json!({
        "kind":"ranking","project":"alpha","target_kind":"fact","target_id":fact_id,"signal":"helpful"}));
    let text = fb["result"]["content"][0]["text"].as_str().unwrap_or("");
    let parsed: Value = serde_json::from_str(text).unwrap_or(json!({}));
    assert_eq!(parsed["status"], json!("recorded"), "mcp feedback parity: {text}");
    // search_facts forwards stale_premise_alerts verbatim through MCP.
    let sf = mcp_call(&mut stdin, &mut lines, 3, "search_facts", json!({"query":"Alice Paris","as_of":"2026-01-15"}));
    let text = sf["result"]["content"][0]["text"].as_str().unwrap_or("");
    let parsed: Value = serde_json::from_str(text).unwrap_or(json!({}));
    assert!(parsed.get("facts").is_some(), "mcp search_facts forwards response: {text}");
    let _ = mcp.kill();
}


/// C1 hardening regression: owner-flag authorization and the
/// secret-never-persisted invariant.
///
/// (a) a same-project key WITHOUT the owner flag is denied edge writes and
///     belief feedback exactly like a foreign key — project listing alone
///     never confers truth-maintenance authority — while still ranking;
/// (b) an unregistered garbage key cannot write ranking feedback even on
///     "public" (which resolve() otherwise adds for any key);
/// (c) raw bearer keys never appear in any durable audit or feedback table.
#[test]
fn owner_flag_auth_and_secret_never_persisted() {
    let (server, tmp) = boot();
    let rest = server.rest.clone();
    let (pid, text) = passage(&rest);
    let mut f1 = fact_body(&pid, &text, None);
    f1["idempotency_key"] = json!("c1-f1");
    let (st, r1) = post(&rest, "/v1/facts", "key-alpha", f1);
    assert_eq!(st, 200, "{r1}");
    let fact1 = r1["fact_id"].as_str().unwrap().to_string();
    let mut f2 = fact_body(&pid, &text, None);
    f2["idempotency_key"] = json!("c1-f2");
    f2["predicate"] = json!("uses");
    f2["object_text"] = json!("Postgres");
    f2["slot_cardinality"] = json!("multi");
    f2["supports"] = json!([support(&pid, &text, "Alice uses Postgres as primary database", None)]);
    let (st, r2) = post(&rest, "/v1/facts", "key-alpha", f2);
    assert_eq!(st, 200, "{r2}");
    let fact2 = r2["fact_id"].as_str().unwrap().to_string();

    // (a) same-project non-owner key: truth maintenance is forbidden.
    let edge = json!({"project":"alpha","from_fact_id":fact2,"to_fact_id":fact1,"edge_type":"depends_on"});
    let (st, _) = post(&rest, "/v1/facts/edges", "key-alpha-nonowner", edge);
    assert_eq!(st, 403, "same-project non-owner edge write must be 403");
    let retract = json!({"kind":"belief","project":"alpha","fact_id":fact1,"action":"retract","reason":"x"});
    let (st, _) = post(&rest, "/v1/feedback", "key-alpha-nonowner", retract);
    assert_eq!(st, 403, "same-project non-owner belief feedback must be 403");
    // ... while ranking feedback — a bounded retrieval tie-breaker — stays open.
    let ranking = json!({"kind":"ranking","project":"alpha","target_kind":"fact","target_id":fact1,"signal":"helpful"});
    let (st, r) = post(&rest, "/v1/feedback", "key-alpha-nonowner", ranking);
    assert_eq!(st, 200, "registered non-owner may still rank: {r}");

    // (b) unregistered garbage key: resolve() would add "public", so the
    // registration check is the only thing standing between a bogus key and
    // ranking-feedback spam.
    let spam = json!({"kind":"ranking","project":"public","target_kind":"fact","target_id":fact1,"signal":"helpful"});
    let (st, _) = post(&rest, "/v1/feedback", "bogus-key", spam);
    assert_eq!(st, 403, "unregistered key must be 403 even on public");

    // (c) exercise every actor-carrying write path with the owner key, then
    // scan the durable tables for the raw bearer secret.
    let (st, _) = post(&rest, "/v1/feedback", "key-alpha",
        json!({"kind":"ranking","project":"alpha","target_kind":"fact","target_id":fact1,"signal":"helpful"}));
    assert_eq!(st, 200);
    let (st, _) = post(&rest, "/v1/feedback", "key-alpha",
        json!({"kind":"belief","project":"alpha","fact_id":fact1,"action":"retract","reason":"audit probe"}));
    assert_eq!(st, 200);
    let (st, _) = post(&rest, "/v1/facts/edges", "key-alpha",
        json!({"project":"alpha","from_fact_id":fact2,"to_fact_id":fact1,"edge_type":"depends_on"}));
    assert_eq!(st, 200);

    // Direct read-only audit connection: WAL permits concurrent readers, and
    // the assertion target is durable on-disk state rather than any read API.
    let conn = rusqlite::Connection::open(tmp.path().join("facts.db")).unwrap();
    let conn = &conn;
    for table in ["audit_events", "ranking_feedback", "fact_retractions"] {
        let sql = match table {
            "audit_events" => "SELECT COUNT(*) FROM audit_events WHERE detail LIKE '%key-alpha%' OR detail LIKE '%key-beta%' OR detail LIKE '%key-alpha-nonowner%'".to_string(),
            "ranking_feedback" => "SELECT COUNT(*) FROM ranking_feedback WHERE actor LIKE '%key-alpha%' OR actor LIKE '%key-beta%' OR actor LIKE '%key-alpha-nonowner%'".to_string(),
            _ => "SELECT COUNT(*) FROM fact_retractions WHERE actor LIKE '%key-alpha%' OR actor LIKE '%key-beta%' OR actor LIKE '%key-alpha-nonowner%'".to_string(),
        };
        let leaks: i64 = conn.query_row(&sql, [], |r| r.get(0)).unwrap();
        assert_eq!(leaks, 0, "raw bearer key material persisted in {table}");
    }
    // Positive control: the non-secret installation labels ARE recorded.
    let actor_rows: i64 = conn.query_row(
        "SELECT COUNT(*) FROM ranking_feedback WHERE actor = 'alpha-owner'", [], |r| r.get(0)).unwrap();
    assert!(actor_rows >= 1, "installation label recorded as ranking actor");
    let retract_actor: i64 = conn.query_row(
        "SELECT COUNT(*) FROM fact_retractions WHERE actor = 'alpha-owner'", [], |r| r.get(0)).unwrap();
    assert_eq!(retract_actor, 1, "installation label recorded as retraction actor");
}

/// HTTP surface contract for the structured explain resolution: transport
/// fidelity across representative reason classes, the strict oracle boundary,
/// include_metrics off/on, and MCP forwarding parity. The exhaustive
/// reason-class matrix lives in mem-core's unit tests; this proves the wire.
#[test]
fn explain_resolution_http_surface_and_mcp_parity() {
    let (server, _tmp) = boot();
    let rest = server.rest.clone();
    let (pid, text) = passage(&rest);

    // Active fact over HTTP: resolution present with coherent dimensions,
    // metrics absent by default.
    let mut body = fact_body(&pid, &text, None);
    body["idempotency_key"] = json!("http-res-active");
    let (st, receipt) = post(&rest, "/v1/facts", "key-alpha", body);
    assert_eq!(st, 200, "{receipt}");
    let active_id = receipt["fact_id"].as_str().unwrap().to_string();
    let (st, explanation) = post(&rest, "/v1/explain", "key-alpha", json!({"fact_id": active_id, "as_of": "2026-01-15"}));
    assert_eq!(st, 200, "{explanation}");
    assert_eq!(explanation["belief_status"], json!("active"));
    assert_eq!(explanation["resolution"]["reason"], json!("active"), "resolution rides the wire: {explanation}");
    assert_eq!(explanation["resolution"]["temporal"], json!("in_window"));
    assert_eq!(explanation["resolution"]["evidence"], json!("grounded"));
    assert_eq!(explanation["resolution"]["completeness"], json!("complete"));
    assert!(explanation.get("resolution_metrics").is_none() || explanation["resolution_metrics"].is_null(),
        "metrics absent by default: {explanation}");

    // include_metrics on: stage timings and deterministic counters attached.
    let (st, metered) = post(&rest, "/v1/explain", "key-alpha", json!({"fact_id": active_id, "as_of": "2026-01-15", "include_metrics": true}));
    assert_eq!(st, 200, "{metered}");
    let metrics = &metered["resolution_metrics"];
    assert!(metrics.is_object(), "opt-in metrics present: {metered}");
    for field in ["sql_load_ms", "truth_resolution_ms", "total_ms", "facts_loaded", "slot_members_processed", "component_edges_evaluated", "diagnostic_edges_examined", "diagnostic_rows_preloaded", "diagnostic_rows_consumed", "uncertainty_edge_visits", "correction_rounds", "uncertainty_rounds"] {
        assert!(metrics.get(field).is_some(), "metrics field {field} present: {metrics}");
    }
    assert!(metrics["total_ms"].as_f64().unwrap() >= metrics["sql_load_ms"].as_f64().unwrap(), "total covers sql phase");

    // Superseded: rewrite the same slot with a distinct key.
    let mut v2 = fact_body(&pid, &text, None);
    v2["idempotency_key"] = json!("http-res-active-v2");
    v2["object_text"] = json!("Berlin");
    v2["valid_from"] = json!("2026-01-10");
    let (st, _) = post(&rest, "/v1/facts", "key-alpha", v2);
    assert_eq!(st, 200);
    let (st, explanation) = post(&rest, "/v1/explain", "key-alpha", json!({"fact_id": active_id, "as_of": "2026-01-15"}));
    assert_eq!(st, 200);
    assert_eq!(explanation["belief_status"], json!("superseded"));
    assert_eq!(explanation["resolution"]["reason"], json!("superseded"), "{explanation}");

    // Retracted: owner belief feedback withdraws the successor.
    let (st, search) = post(&rest, "/v1/facts/search", "key-alpha", json!({"query":"Alice lives_in", "as_of":"2026-01-15"}));
    assert_eq!(st, 200);
    let current = search["facts"][0]["fact_id"].as_str().unwrap().to_string();
    let (st, _) = post(&rest, "/v1/feedback", "key-alpha", json!({
        "kind":"belief","project":"alpha","fact_id":current,"action":"retract","reason":"cleanup"}));
    assert_eq!(st, 200);
    let (st, explanation) = post(&rest, "/v1/explain", "key-alpha", json!({"fact_id": current, "as_of": "2026-01-15"}));
    assert_eq!(st, 200);
    assert_eq!(explanation["resolution"]["reason"], json!("retracted"), "{explanation}");
    assert_eq!(explanation["resolution"]["evidence"], json!("retracted"));

    // Oracle boundary: foreign caller gets the uniform denial with strictly
    // no resolution object — zero metadata leak over the wire.
    let (st, denied) = post(&rest, "/v1/explain", "key-beta", json!({"fact_id": active_id, "include_metrics": true}));
    assert_eq!(st, 200);
    assert_eq!(denied["status"], json!("not_found_or_ineligible"));
    assert!(denied.get("resolution").is_none() || denied["resolution"].is_null(), "resolution never leaks: {denied}");
    assert!(denied.get("resolution_metrics").is_none() || denied["resolution_metrics"].is_null(), "metrics never leak: {denied}");

    // MCP parity: include_metrics forwards through the bridge verbatim.
    let (mut mcp, mut stdin, mut lines) = mcp_session(&rest, "key-alpha");
    let explained = mcp_call(&mut stdin, &mut lines, 1, "explain_fact", json!({"fact_id": current, "as_of": "2026-01-15", "include_metrics": true}));
    let text = explained["result"]["content"][0]["text"].as_str().unwrap_or("");
    let parsed: Value = serde_json::from_str(text).unwrap_or(json!({}));
    assert_eq!(parsed["resolution"]["reason"], json!("retracted"), "mcp resolution parity: {text}");
    assert!(parsed["resolution_metrics"].is_object(), "mcp metrics forwarding: {text}");
    // Default compactness through MCP as well.
    let explained = mcp_call(&mut stdin, &mut lines, 2, "explain_fact", json!({"fact_id": current, "as_of": "2026-01-15"}));
    let text = explained["result"]["content"][0]["text"].as_str().unwrap_or("");
    let parsed: Value = serde_json::from_str(text).unwrap_or(json!({}));
    assert!(parsed.get("resolution_metrics").is_none() || parsed["resolution_metrics"].is_null(), "mcp compact default: {text}");
    let _ = mcp.kill();
}

/// B5: caller-facing `ExplainMetrics` carries strictly caller-scoped
/// per-read counters — never store-global state. Unrelated write traffic in
/// another project (which advances the mutation generation, invalidates
/// caches, and grows the global edge table) must not alter ANY non-timing
/// counter of the alpha explain, and the retired store-global fields must
/// be absent from the wire entirely.
#[test]
fn explain_metrics_project_isolation() {
    // Custom boot: beta gets an owner key and a pre-imported grounding
    // revision so the noise workload can run entirely over HTTP.
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("facts.db");
    let alpha_text = "Alice lives in Paris.\nAlice uses Postgres as primary database.";
    let beta_text = "BetaNoise0 carries noise value 0.".to_string();
    let mut store = Store::open(&db).unwrap();
    let mut e = entry("fact-ev-r1", "alpha");
    e.sha256 = sha256_hex(alpha_text.as_bytes());
    e.bytes = alpha_text.len() as u64;
    store.import_snapshot(&e, alpha_text.as_bytes()).unwrap();
    let mut be = entry("beta-noise-r1", "beta");
    be.sha256 = sha256_hex(beta_text.as_bytes());
    be.bytes = beta_text.len() as u64;
    store.import_snapshot(&be, beta_text.as_bytes()).unwrap();
    store.rebuild_index().unwrap();
    drop(store);
    let policy = dir.path().join("policy.json");
    std::fs::write(&policy, json!({"keys":{
        "key-alpha":{"installation":"alpha-owner","projects":["alpha"],"owner":true},
        "key-beta-owner":{"installation":"beta-owner","projects":["beta"],"owner":true}
    }}).to_string()).unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_mem-server"))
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
    let server = Server { child, rest: format!("http://{addr}") };
    let rest = server.rest.clone();

    // Alpha target: one grounded fact.
    let (st, detail) = get(&rest, "/v1/revisions/fact-ev-r1", "key-alpha");
    assert_eq!(st, 200, "{detail}");
    let p = detail["passages"].as_array().unwrap().first().unwrap();
    let (pid, text) = (p["passage_id"].as_str().unwrap().to_string(), p["text"].as_str().unwrap().to_string());
    let mut alpha_fact = fact_body(&pid, &text, None);
    alpha_fact["idempotency_key"] = json!("iso-alpha-target");
    let (st, receipt) = post(&rest, "/v1/facts", "key-alpha", alpha_fact);
    assert_eq!(st, 200, "{receipt}");
    let alpha_id = receipt["fact_id"].as_str().unwrap().to_string();

    let explain = |rest: &str| -> Value {
        let (st, body) = post(rest, "/v1/explain", "key-alpha",
            json!({"fact_id": alpha_id, "as_of": "2026-01-15", "include_metrics": true}));
        assert_eq!(st, 200, "{body}");
        assert_eq!(body["status"].as_str(), Some("ok"), "{body}");
        body["resolution_metrics"].clone()
    };

    let before = explain(&rest);
    assert!(before.is_object(), "metrics present: {before}");
    // The retired store-global fields never appear on the caller surface.
    for retired in ["edge_scans", "cached_edge_rows", "edge_rows_materialized", "slot_lookup_queries", "slot_metadata_scans"] {
        assert!(before.get(retired).is_none(), "store-global field {retired} must not leak to callers: {before}");
    }

    // Beta noise: 200 grounded facts plus 200 edges in the unrelated beta
    // project — mutation generations advance, caches invalidate, the global
    // edge table grows.
    let (st, bdetail) = get(&rest, "/v1/revisions/beta-noise-r1", "key-beta-owner");
    assert_eq!(st, 200, "{bdetail}");
    let bp = bdetail["passages"].as_array().unwrap().first().unwrap();
    let (bpid, btext) = (bp["passage_id"].as_str().unwrap().to_string(), bp["text"].as_str().unwrap().to_string());
    let mut beta_ids = Vec::new();
    for i in 0..200 {
        let body = json!({
            "idempotency_key": format!("beta-noise-{i}"), "project": "beta",
            "subject": format!("BetaNoise{i}"), "predicate": "carries_noise",
            "object_text": format!("noise value {i}"), "slot_cardinality": "single",
            "valid_from": "2026-01-01",
            "supports": [support(&bpid, &btext, "BetaNoise0 carries noise value 0", None)]
        });
        let (st, receipt) = post(&rest, "/v1/facts", "key-beta-owner", body);
        assert_eq!(st, 200, "beta noise write {i}: {receipt}");
        beta_ids.push(receipt["fact_id"].as_str().unwrap().to_string());
    }
    for i in 0..200 {
        let from = &beta_ids[i];
        let to = &beta_ids[(i + 1) % 200];
        let (st, receipt) = post(&rest, "/v1/facts/edges", "key-beta-owner", json!({
            "project": "beta", "from_fact_id": from, "to_fact_id": to, "edge_type": "depends_on"
        }));
        assert_eq!(st, 200, "beta noise edge {i}: {receipt}");
    }

    // Repeat the alpha explain: every non-timing counter is bit-identical —
    // beta's traffic cannot leak into alpha's caller-scoped measurement.
    let after = explain(&rest);
    for field in ["facts_loaded", "slot_members_processed", "component_edges_evaluated",
                  "diagnostic_edges_examined", "diagnostic_rows_preloaded", "diagnostic_rows_consumed",
                  "uncertainty_edge_visits", "correction_rounds", "uncertainty_rounds"] {
        assert_eq!(before.get(field), after.get(field),
            "caller-scoped counter {field} invariant across unrelated cross-project traffic: before={before} after={after}");
    }
    for retired in ["edge_scans", "cached_edge_rows", "edge_rows_materialized", "slot_lookup_queries", "slot_metadata_scans"] {
        assert!(after.get(retired).is_none(), "store-global field {retired} absent after noise: {after}");
    }
}

#[test]
fn pipe_in_predicate_or_scope_never_collides_claim_slots_over_rest() {
    // F2 REST-level regression: the two colliding claims — ("city",
    // "travel|prod") versus ("city|travel", "prod") — must live as
    // independent singletons through the HTTP surface: distinct fact ids,
    // distinct claim_slot encodings, both active in search and profile.
    let (server, _tmp) = boot();
    let rest = server.rest.clone();
    let (pid, text) = passage(&rest);

    let mut fa = fact_body(&pid, &text, None);
    fa["idempotency_key"] = json!("pipe-fa");
    fa["predicate"] = json!("city");
    fa["scope"] = json!("travel|prod");
    fa["object_text"] = json!("Paris");
    let (st, ra) = post(&rest, "/v1/facts", "key-alpha", fa);
    assert_eq!(st, 200, "{ra}");
    assert_eq!(ra["status"].as_str(), Some("inserted"));
    let id_a = ra["fact_id"].as_str().unwrap().to_string();

    let mut fb = fact_body(&pid, &text, None);
    fb["idempotency_key"] = json!("pipe-fb");
    fb["predicate"] = json!("city|travel");
    fb["scope"] = json!("prod");
    fb["object_text"] = json!("Berlin");
    fb["valid_from"] = json!("2026-01-02");
    let (st, rb) = post(&rest, "/v1/facts", "key-alpha", fb);
    assert_eq!(st, 200, "{rb}");
    assert_eq!(rb["status"].as_str(), Some("inserted"), "second write must be an independent insertion, never a merge or supersession: {rb}");
    let id_b = rb["fact_id"].as_str().unwrap().to_string();

    assert_ne!(id_a, id_b, "distinct claims must carry distinct fact ids");
    assert_ne!(ra["claim_slot"].as_str().unwrap(), rb["claim_slot"].as_str().unwrap(), "distinct claims must carry distinct claim_slot encodings");

    // Both remain active through REST search.
    let search = json!({"query":"Alice city","as_of":"2026-02-01"});
    let (st, out) = post(&rest, "/v1/facts/search", "key-alpha", search);
    assert_eq!(st, 200, "{out}");
    let objects: Vec<&str> = out["facts"].as_array().map(|fs| fs.iter().filter_map(|f| f["object"].as_str()).collect()).unwrap_or_default();
    assert!(objects.contains(&"Paris"), "first fact active in search: {objects:?}");
    assert!(objects.contains(&"Berlin"), "second fact active in search: {objects:?}");

    // Both remain present through REST profile.
    let profile_q = json!({"query":"Alice city","as_of":"2026-02-01"});
    let (st, prof) = post(&rest, "/v1/facts/profile", "key-alpha", profile_q);
    assert_eq!(st, 200, "{prof}");
    let prof_json = serde_json::to_string(&prof).unwrap();
    assert!(prof_json.contains("Paris"), "first fact in profile: {prof_json}");
    assert!(prof_json.contains("Berlin"), "second fact in profile: {prof_json}");

    // Equal-value write into the SECOND slot never merges into the first fact.
    let mut fc = fact_body(&pid, &text, None);
    fc["idempotency_key"] = json!("pipe-fc");
    fc["predicate"] = json!("city|travel");
    fc["scope"] = json!("prod");
    fc["object_text"] = json!("Paris");
    fc["valid_from"] = json!("2026-01-03");
    let (st, rc) = post(&rest, "/v1/facts", "key-alpha", fc);
    assert_eq!(st, 200, "{rc}");
    assert_ne!(rc["fact_id"].as_str().unwrap(), id_a, "equal-object write in a DIFFERENT claim slot must never merge into the first fact id: {rc}");
}
