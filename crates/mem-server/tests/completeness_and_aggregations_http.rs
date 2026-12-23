//! M4-C integration contract tests: opt-in completeness certificates and
//! advisory aggregations over HTTP and MCP — byte-identical default
//! behavior, query-cache isolation, REST=MCP parity, malformed-input
//! surfacing, key/project stripping, citation-open verification and
//! oracle-free cross-project invisibility.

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

fn entry(revision: &str, article: &str, project: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(), title: article.into(), pageid: 0,
        revision: revision.into(), revision_url: String::new(), publisher: "t".into(), url: String::new(),
        license: "CC0".into(), license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some("2025-03-01".into()),
        author: "seed".into(), source_type: "log".into(), project: project.into(), scope: String::new(),
        authority: 0, supersedes: None, supersede_mode: String::new(), claim_key: String::new(),
        audience: String::new(), supports: vec![],
    }
}

fn imp(store: &mut Store, revision: &str, article: &str, project: &str, text: &str) {
    let mut e = entry(revision, article, project);
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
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

fn post_raw(rest: &str, path: &str, key: &str, body: Value) -> (u16, String) {
    let mut req = ureq::post(&format!("{rest}{path}"));
    if !key.is_empty() {
        req = req.set(mem_brand::AUTH_HEADER, key);
    }
    match req.send_json(body) {
        Ok(r) => (r.status(), r.into_string().unwrap_or_default()),
        Err(ureq::Error::Status(code, r)) => (code, r.into_string().unwrap_or_default()),
        Err(e) => (599, format!("{{\"error\": \"{e}\"}}")),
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

fn spawn(db: &std::path::Path, policy: &std::path::Path) -> Server {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mem-server"));
    cmd.arg("--db").arg(db).arg("--bind").arg("127.0.0.1:0").arg("--policy").arg(policy)
        .current_dir(workspace_root()).stdout(Stdio::piped()).stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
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
    Server { child, rest: format!("http://{addr}") }
}

fn policy_file(dir: &std::path::Path) -> std::path::PathBuf {
    let policy = dir.join("policy.json");
    std::fs::write(&policy, json!({"keys":{
        "key-alpha":{"installation":"alpha-owner","projects":["alpha"],"owner":true},
        "key-beta":{"installation":"beta-owner","projects":["beta"],"owner":true}
    }}).to_string()).unwrap();
    policy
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

fn mcp_payload(resp: &Value) -> Value {
    let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
    serde_json::from_str(text).unwrap_or(json!({}))
}

fn revision_passage(rest: &str, revision: &str) -> (String, String) {
    let (st, detail) = get(rest, &format!("/v1/revisions/{revision}"), "key-alpha");
    assert_eq!(st, 200, "{detail}");
    let p = detail["passages"].as_array().unwrap().first().unwrap().clone();
    (p["passage_id"].as_str().unwrap().to_string(), p["text"].as_str().unwrap().to_string())
}

fn support_json(passage_id: &str, text: &str, needle: &str) -> Value {
    let start = text.find(needle).unwrap();
    let end = start + needle.len();
    json!({"passage_id": passage_id, "span_start": start, "span_end": end,
        "span_digest": sha256_span_prefix(&text.as_bytes()[start..end])})
}

fn write_fact(rest: &str, key: &str, spec: Value) -> (u16, Value) {
    post(rest, "/v1/facts", key, spec)
}

fn training_spec(key: &str, object: &str, valid_from: &str, supports: Vec<Value>) -> Value {
    json!({
        "idempotency_key": key, "project": "alpha", "scope": "",
        "subject": "Alice", "subject_aliases": [], "entity_kind": "person",
        "predicate": "trained_for", "object_text": object, "object_entity": null,
        "object_entity_aliases": [], "slot_cardinality": "multi",
        "valid_from": valid_from, "authority": 0, "extractor_id": "test",
        "tags": [], "fact_semantics": "episode", "supports": supports, "support_groups": []
    })
}

/// Boot the shared fixture: three alpha revisions with training evidence
/// plus one beta revision, and two training episode facts in alpha.
fn boot() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m4c.db");
    let mut store = Store::open(&db).unwrap();
    imp(&mut store, "r-train-1", "training-log", "alpha", "Alice trained for 3 hours on Saturday morning. The session covered intervals and endurance.");
    imp(&mut store, "r-train-2", "training-log-2", "alpha", "Alice trained for 1.5 hrs on Tuesday evening with the club.");
    imp(&mut store, "r-violin", "violin", "alpha", "Alice enjoys playing violin in Paris. She practices every weekend.");
    imp(&mut store, "r-beta", "beta-notes", "beta", "Alice trained for 99 hours in the foreign beta project.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    let server = spawn(&db, &policy);

    // Two training episodes in alpha, grounded in the alpha passages.
    let (pid1, text1) = revision_passage(&server.rest, "r-train-1");
    let (pid2, text2) = revision_passage(&server.rest, "r-train-2");
    let (st, body) = write_fact(&server.rest, "key-alpha", training_spec("ep-3h", "3 hours", "2025-03-01", vec![support_json(&pid1, &text1, "3 hours")]));
    assert_eq!(st, 200, "{body}");
    let (st, body) = write_fact(&server.rest, "key-alpha", training_spec("ep-15h", "1.5 hrs", "2025-04-15", vec![support_json(&pid2, &text2, "1.5 hrs")]));
    assert_eq!(st, 200, "{body}");
    // Foreign-project measurement fact, invisible to alpha reads.
    let foreign = json!({
        "idempotency_key": "ep-foreign", "project": "beta", "scope": "",
        "subject": "Alice", "subject_aliases": [], "entity_kind": "person",
        "predicate": "trained_for", "object_text": "99 hours", "object_entity": null,
        "object_entity_aliases": [], "slot_cardinality": "multi",
        "valid_from": "2025-03-05", "authority": 0, "extractor_id": "test",
        "tags": [], "fact_semantics": "episode",
        "supports": [], "support_groups": []
    });
    // beta write needs beta support — use the beta revision passage.
    let beta_key = "key-beta";
    let beta_rev = get(&server.rest, "/v1/revisions/r-beta", beta_key);
    if beta_rev.0 == 200 {
        let p = beta_rev.1["passages"].as_array().unwrap().first().unwrap().clone();
        let bpid = p["passage_id"].as_str().unwrap().to_string();
        let btext = p["text"].as_str().unwrap().to_string();
        let mut f = foreign.clone();
        f["supports"] = json!([support_json(&bpid, &btext, "99 hours")]);
        let (st, body) = write_fact(&server.rest, beta_key, f);
        assert_eq!(st, 200, "{body}");
    }
    (server, dir)
}

// -------------------------------------------------------------------
// T13: default requests omit both fields byte-identically
// -------------------------------------------------------------------

#[test]
fn default_requests_omit_completeness_and_aggregations() {
    let (server, _dir) = boot();
    // Passage search default: no completeness key at all.
    let (st, body) = post(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "Where does Alice play violin?", "key": "key-alpha", "as_of": "2026-01-15", "top_k": 3
    }));
    assert_eq!(st, 200, "{body}");
    assert!(body.get("completeness").is_none(), "default search has no completeness field: {body}");
    // Opt-in: present and structurally sound.
    let (st, body) = post(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "Where does Alice play violin?", "key": "key-alpha", "as_of": "2026-01-15", "top_k": 3,
        "include_completeness": true
    }));
    assert_eq!(st, 200, "{body}");
    let cert = body.get("completeness").expect("opt-in certificate present");
    assert!(cert.get("status").is_some() && cert.get("obligations").is_some(), "{cert}");
    assert_eq!(cert["dimensions"]["completeness"], cert["status"], "dimensions mirror the roll-up");

    // Fact search default: no aggregations key at all.
    let (st, body) = post(&server.rest, "/v1/facts/search", "key-alpha", json!({
        "query": "Alice trained_for", "key": "key-alpha", "as_of": "2026-01-15"
    }));
    assert_eq!(st, 200, "{body}");
    assert!(body.get("aggregations").is_none(), "default fact search has no aggregations field: {body}");
    // Opt-in: present, advisory, never closed-world.
    let (st, body) = post(&server.rest, "/v1/facts/search", "key-alpha", json!({
        "query": "Alice trained_for", "key": "key-alpha", "as_of": "2026-01-15",
        "include_aggregations": true
    }));
    assert_eq!(st, 200, "{body}");
    let aggs = body.get("aggregations").expect("opt-in aggregations present");
    assert_eq!(aggs["advisory"], json!(true));
    let groups = aggs["groups"].as_array().unwrap();
    let training = groups.iter().find(|g| g["predicate"] == json!("trained_for")).expect("training group");
    assert_eq!(training["advisory"], json!(true));
    assert_eq!(training["operand_count"], json!(2), "foreign 99-hour fact invisible: {training}");
    assert_eq!(training["completeness"], json!("complete_within_known_memory"));
    // Strict numeric summary across normalized units.
    let summary = training["numeric_summary"].clone();
    assert!(summary.is_object(), "same-unit episodes summarize: {training}");
    assert_eq!(summary["unit"], json!("hour"));
    assert!((summary["sum"].as_f64().unwrap() - 4.5).abs() < 1e-9, "{summary}");
}

// -------------------------------------------------------------------
// T14: qcache isolation — certified and uncertified never cross-contaminate
// -------------------------------------------------------------------

#[test]
fn qcache_isolates_certified_and_uncached_entries() {
    let (server, _dir) = boot();
    let query = json!({"query": "Where does Alice play violin?", "key": "key-alpha", "as_of": "2026-01-15", "top_k": 3});
    let cache_stats = || {
        let (st, health) = get(&server.rest, "/v1/health", "");
        assert_eq!(st, 200);
        (health["search_cache"]["hits"].as_u64().unwrap(), health["search_cache"]["misses"].as_u64().unwrap())
    };
    let (h0, m0) = cache_stats();
    // First default query: miss. Second identical: hit.
    let (st, default_body) = post(&server.rest, "/v1/search", "key-alpha", query.clone());
    assert_eq!(st, 200);
    let (h, m) = cache_stats();
    assert_eq!((h - h0, m - m0), (0, 1), "first default query is exactly one miss");
    let (st, repeat) = post(&server.rest, "/v1/search", "key-alpha", query.clone());
    assert_eq!(st, 200);
    assert_eq!(repeat, default_body, "cache hit is bit-identical");
    let (h, m) = cache_stats();
    assert_eq!((h - h0, m - m0), (1, 1), "second default query is exactly one hit");
    // Same query WITH the opt-in: a distinct cache entry — miss, never
    // contaminated by the uncertified entry.
    let mut certified_query = query.clone();
    certified_query["include_completeness"] = json!(true);
    let (st, certified) = post(&server.rest, "/v1/search", "key-alpha", certified_query.clone());
    assert_eq!(st, 200);
    assert!(certified.get("completeness").is_some(), "certified response carries the certificate");
    let (h, m) = cache_stats();
    assert_eq!((h - h0, m - m0), (1, 2), "certified variant is a fresh miss — zero cross-contamination");
    // And its exact repeat hits with the certificate intact.
    let (st, certified_repeat) = post(&server.rest, "/v1/search", "key-alpha", certified_query.clone());
    assert_eq!(st, 200);
    assert_eq!(certified_repeat, certified, "certified cache hit is bit-identical");
    let (h, m) = cache_stats();
    assert_eq!((h - h0, m - m0), (2, 2), "certified repeat is exactly one hit");
    // The uncertified entry is uncontaminated in the other direction too.
    let (st, default_again) = post(&server.rest, "/v1/search", "key-alpha", query.clone());
    assert_eq!(st, 200);
    assert!(default_again.get("completeness").is_none(), "default entry never gains the certificate");
    assert_eq!(default_again, default_body);
}

// -------------------------------------------------------------------
// T15: REST = MCP parity, malformed surfacing, key/project stripping
// -------------------------------------------------------------------

#[test]
fn rest_mcp_parity_and_malformed_surfacing() {
    let (server, _dir) = boot();
    let (mut mcp, mut stdin, mut lines) = mcp_session(&server.rest, "key-alpha");

    // search_context with include_completeness in BOTH legacy and adaptive.
    for adaptive in [false, true] {
        let args = json!({
            "query": "Where does Alice play violin?", "as_of": "2026-01-15", "top_k": 3,
            "include_completeness": true, "adaptive": adaptive
        });
        let (st, rest_body) = post(&server.rest, "/v1/search", "key-alpha", {
            let mut b = args.clone();
            b["key"] = json!("key-alpha");
            b
        });
        assert_eq!(st, 200, "{rest_body}");
        let wire = mcp_call(&mut stdin, &mut lines, if adaptive { 2 } else { 1 }, "search_context", args.clone());
        let mcp_body = mcp_payload(&wire);
        assert_eq!(mcp_body, rest_body, "REST=MCP semantic JSON parity — parsed serde_json::Value equality, not raw-byte field order (adaptive={adaptive})");
        assert!(mcp_body.get("completeness").is_some());
    }

    // search_facts with include_aggregations parity.
    let args = json!({"query": "Alice trained_for", "as_of": "2026-01-15", "include_aggregations": true});
    let (st, rest_body) = post(&server.rest, "/v1/facts/search", "key-alpha", {
        let mut b = args.clone();
        b["key"] = json!("key-alpha");
        b
    });
    assert_eq!(st, 200, "{rest_body}");
    let wire = mcp_call(&mut stdin, &mut lines, 3, "search_facts", args.clone());
    let mcp_body = mcp_payload(&wire);
    assert_eq!(mcp_body, rest_body, "REST=MCP semantic JSON parity for search_facts (parsed Value equality)");
    assert!(mcp_body.get("aggregations").is_some());

    // Malformed types surface as MCP tool errors carrying the REST 4xx —
    // never silently coerced or dropped.
    let bad = json!({"query": "q", "as_of": "2026-01-15", "include_completeness": "yes"});
    let wire = mcp_call(&mut stdin, &mut lines, 4, "search_context", bad);
    let text = wire["result"]["content"][0]["text"].as_str().unwrap_or("").to_string();
    let is_error = wire["result"]["isError"].as_bool().unwrap_or(false);
    assert!(is_error || text.contains("400") || wire.get("error").is_some(), "malformed include_completeness surfaces as a tool error: {wire}");

    let bad = json!({"query": "q", "as_of": "2026-01-15", "include_aggregations": "yes"});
    let wire = mcp_call(&mut stdin, &mut lines, 5, "search_facts", bad);
    let text = wire["result"]["content"][0]["text"].as_str().unwrap_or("").to_string();
    let is_error = wire["result"]["isError"].as_bool().unwrap_or(false);
    assert!(is_error || text.contains("400") || wire.get("error").is_some(), "malformed include_aggregations surfaces as a tool error: {wire}");

    // key/project smuggling is stripped: a foreign project argument never
    // widens visibility — response identical to the clean call.
    let smuggled = json!({
        "query": "Alice trained_for", "as_of": "2026-01-15", "include_aggregations": true,
        "project": "beta", "key": "key-beta"
    });
    let wire = mcp_call(&mut stdin, &mut lines, 6, "search_facts", smuggled);
    let smuggled_body = mcp_payload(&wire);
    assert_eq!(smuggled_body, mcp_body, "key/project stripping: smuggled fields change nothing");
    let _ = mcp.kill();
}

// -------------------------------------------------------------------
// T16: every certificate/aggregation citation opens via REST and MCP
// -------------------------------------------------------------------

#[test]
fn every_certificate_and_operand_citation_opens_via_rest_and_mcp() {
    let (server, _dir) = boot();
    let (st, search) = post(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "Where does Alice play violin?", "key": "key-alpha", "as_of": "2026-01-15", "top_k": 3,
        "include_completeness": true
    }));
    assert_eq!(st, 200, "{search}");
    let cert = search["completeness"].clone();
    // Every obligation citation is a subset of the returned passages' own
    // citations — and every one opens.
    let returned: std::collections::HashSet<String> = search["passages"].as_array().unwrap().iter().map(|p| p["citation"].as_str().unwrap().to_string()).collect();
    let mut tokens: Vec<String> = Vec::new();
    for ob in cert["obligations"].as_array().unwrap() {
        for c in ob["supporting_citations"].as_array().unwrap() {
            let c = c.as_str().unwrap().to_string();
            assert!(returned.contains(&c), "phantom citation {c} — subset invariant violated");
            tokens.push(c);
        }
    }
    let (st, facts) = post(&server.rest, "/v1/facts/search", "key-alpha", json!({
        "query": "Alice trained_for", "key": "key-alpha", "as_of": "2026-01-15", "include_aggregations": true
    }));
    assert_eq!(st, 200, "{facts}");
    for g in facts["aggregations"]["groups"].as_array().unwrap() {
        for op in g["operands"].as_array().unwrap() {
            for c in op["citations"].as_array().unwrap() {
                tokens.push(c.as_str().unwrap().to_string());
            }
        }
    }
    assert!(!tokens.is_empty(), "fixture must produce citations to verify");
    tokens.sort();
    tokens.dedup();

    let (mut mcp, mut stdin, mut lines) = mcp_session(&server.rest, "key-alpha");
    for (i, token) in tokens.iter().enumerate() {
        let (st, rest_open) = get(&server.rest, &format!("/v1/citations/{token}"), "key-alpha");
        assert_eq!(st, 200, "citation {token} opens via REST: {rest_open}");
        let wire = mcp_call(&mut stdin, &mut lines, 100 + i as u64, "open_citation", json!({"citation": token}));
        let mcp_open = mcp_payload(&wire);
        assert_eq!(
            mcp_open["passage_id"], rest_open["passage_id"],
            "REST=MCP passage identity parity for {token}"
        );
        assert_eq!(mcp_open["text"], rest_open["text"], "REST=MCP text parity for {token}");
    }
    let _ = mcp.kill();
}

// -------------------------------------------------------------------
// T16b: foreign-project facts are completely invisible (oracle-free)
// -------------------------------------------------------------------

#[test]
fn foreign_project_facts_invisible_oracle_free() {
    let (server, _dir) = boot();
    // beta reads its own fact fine (control: the foreign fact exists).
    let (st, beta_view) = post(&server.rest, "/v1/facts/search", "key-beta", json!({
        "query": "Alice trained_for", "key": "key-beta", "as_of": "2026-01-15", "include_aggregations": true
    }));
    assert_eq!(st, 200, "{beta_view}");
    let beta_objects: Vec<String> = beta_view["aggregations"]["groups"].as_array().unwrap().iter()
        .flat_map(|g| g["operands"].as_array().unwrap().iter().map(|o| o["object_text"].as_str().unwrap().to_string()))
        .collect();
    assert!(beta_objects.iter().any(|o| o == "99 hours"), "control: beta sees its own fact: {beta_objects:?}");

    // alpha's aggregation never mentions it — object text, operand count
    // and numeric summary exactly as if the fact had never been written.
    let (st, alpha_view) = post(&server.rest, "/v1/facts/search", "key-alpha", json!({
        "query": "Alice trained_for", "key": "key-alpha", "as_of": "2026-01-15", "include_aggregations": true
    }));
    assert_eq!(st, 200);
    let training = alpha_view["aggregations"]["groups"].as_array().unwrap().iter()
        .find(|g| g["predicate"] == json!("trained_for")).expect("group");
    assert_eq!(training["operand_count"], json!(2));
    assert!((training["numeric_summary"]["sum"].as_f64().unwrap() - 4.5).abs() < 1e-9, "foreign fact never changes the sum: {training}");
    let objects: Vec<&str> = training["operands"].as_array().unwrap().iter().map(|o| o["object_text"].as_str().unwrap()).collect();
    assert!(!objects.contains(&"99 hours"), "foreign fact invisible: {objects:?}");
}

// -------------------------------------------------------------------
// V1: production lexical coverage, open-world breadth, abstention honesty
// -------------------------------------------------------------------

#[test]
fn production_lexical_coverage_and_intent_honesty() {
    let (server, _dir) = boot();
    // Accepted production response WITHOUT MEM_DEBUG_RESPONSE: the stemmed
    // union fallback must produce real coverage, never the silent 0.0.
    let (st, body) = post(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "Where does Alice play violin?", "key": "key-alpha", "as_of": "2026-01-15", "top_k": 3,
        "include_completeness": true
    }));
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["status"], json!("ok"));
    assert!(body["idf_union_coverage"].is_null(), "debug field absent in production: {body}");
    let coverage = body["completeness"]["dimensions"]["lexical_coverage"].as_f64().expect("numeric coverage");
    assert!(coverage > 0.0, "accepted response with matching passages never reports silent 0.0 coverage: {coverage}");

    // ListOrCount: open-world enumeration can never certify complete, even
    // with passages returned and everything else satisfied.
    let (st, body) = post(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "How many hours did Alice train?", "key": "key-alpha", "as_of": "2026-01-15", "top_k": 3,
        "include_completeness": true
    }));
    assert_eq!(st, 200, "{body}");
    let cert = &body["completeness"];
    assert_ne!(cert["status"], json!("complete"), "open-world ListOrCount never falsely complete: {cert}");
    // Non-vacuous by construction: the fixture MUST produce an accepted
    // passage-bearing list/count response for these assertions to mean
    // anything at all.
    assert_eq!(body["status"], json!("ok"), "list/count query must be accepted in this fixture: {body}");
    assert!(!body["passages"].as_array().unwrap().is_empty(), "passages required for the breadth verdict to exist");
    let breadth = cert["obligations"].as_array().unwrap().iter().find(|o| o["kind"] == json!("multi_source_breadth"))
        .expect("breadth obligation generated for list/count intent");
    assert_eq!(breadth["status"], json!("unknown"), "open-world honesty: {breadth}");
    assert!(breadth["detail"].as_str().unwrap().contains("open_world_enumeration"), "{breadth}");

    // Abstention honesty: a query with zero corpus overlap abstains, and
    // the certificate is insufficient with acceptance_verified missing.
    let (st, body) = post(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "quantum chromodynamics lagrangian field", "key": "key-alpha", "as_of": "2026-01-15", "top_k": 3,
        "include_completeness": true
    }));
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["status"], json!("insufficient_context"), "{body}");
    let cert = &body["completeness"];
    assert_eq!(cert["status"], json!("insufficient"), "strict abstention is always insufficient: {cert}");
    let acceptance = cert["obligations"].as_array().unwrap().iter().find(|o| o["kind"] == json!("acceptance_verified")).unwrap();
    assert_eq!(acceptance["status"], json!("missing"), "{acceptance}");
    assert_eq!(cert["dimensions"]["lexical_coverage"].as_f64().unwrap(), 0.0, "empty passages mean zero coverage");
    assert_eq!(cert["dimensions"]["consistency"], json!("abstained"));
}

// -------------------------------------------------------------------
// F2: orthogonal evidence requirements over HTTP — enumerating queries
// never certify Complete regardless of the primary intent routing.
// -------------------------------------------------------------------

fn boot_f2() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("f2.db");
    let mut store = Store::open(&db).unwrap();
    imp(&mut store, "r-hob-1", "hobbies-1", "alpha", "Alice's favorite hobbies include violin and painting. She practices every weekend in Paris.");
    imp(&mut store, "r-hob-2", "hobbies-2", "alpha", "Bob enjoys painting and gardening at the community studio.");
    imp(&mut store, "r-rest-1", "restaurants", "alpha", "Alice and Bob visited their favorite restaurants last year, including Chez Panisse in Berkeley.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    (spawn(&db, &policy), dir)
}

fn f2_cert(server: &Server, query: &str) -> Value {
    let (st, body) = post(&server.rest, "/v1/search", "key-alpha", json!({
        "query": query, "key": "key-alpha", "as_of": "2026-01-15", "top_k": 3,
        "include_completeness": true
    }));
    assert_eq!(st, 200, "{query}: {body}");
    body["completeness"].clone()
}

fn obligation<'c>(cert: &'c Value, label: &str) -> Option<&'c Value> {
    cert["obligations"].as_array().unwrap().iter().find(|o| o["label"] == json!(label))
}

#[test]
fn f2_enumerating_queries_never_certify_complete_over_http() {
    let (server, _dir) = boot_f2();
    // Every probe: never complete, and the enumeration obligation exists
    // with an honest non-satisfied verdict.
    for query in [
        "List Alice hobbies",
        "What are Alice's hobbies?",
        "List the favorite hobbies of Alice",
        "What are Alice's favorite hobbies?",
    ] {
        let cert = f2_cert(&server, query);
        assert_ne!(cert["status"], json!("complete"), "{query} never falsely complete: {cert}");
        let enumeration = obligation(&cert, "open_world_enumeration").unwrap_or_else(|| panic!("{query}: enumeration obligation present: {cert}"));
        assert!(
            matches!(enumeration["status"].as_str().unwrap(), "unknown" | "missing"),
            "{query}: enumeration honestly unsatisfied: {enumeration}"
        );
    }

    // Multi-hop + enumeration: BOTH the support-gated breadth obligation and
    // the explicitly labeled open-world enumeration obligation are carried.
    let cert = f2_cert(&server, "List hobbies both Alice and Bob enjoy");
    assert_ne!(cert["status"], json!("complete"), "{cert}");
    assert!(obligation(&cert, "multi_source_breadth").is_some(), "breadth present: {cert}");
    let enumeration = obligation(&cert, "open_world_enumeration").unwrap_or_else(|| panic!("open-world enumeration obligation present: {cert}"));
    // Honestly non-satisfied in every environment: Unknown when passages
    // return (open-world detail wording, pinned non-vacuously in the unit
    // tests), Missing when the environment's retrieval abstains entirely —
    // model-less CI can abstain where a full local pipeline accepts.
    assert!(
        matches!(enumeration["status"].as_str().unwrap(), "unknown" | "missing"),
        "enumeration honestly unsatisfied: {enumeration}"
    );
    if enumeration["status"] == json!("unknown") {
        assert!(enumeration["detail"].as_str().unwrap().contains("open_world_enumeration"), "{enumeration}");
    }

    // Temporal + enumeration + multi-hop: temporal_window AND the explicitly
    // labeled open_world_enumeration obligation. The structural "both" cue
    // makes multi-hop fire orthogonally regardless of which single intent
    // the router picks — the exact-label path is routing-independent.
    // (The spec's exact "favorite restaurants" string is covered in the
    // mem-core unit test with a MultiHop plan; over HTTP its semantic
    // routing legitimately varies with the classifier.)
    let cert = f2_cert(&server, "List all the restaurants both Alice and Bob visited last year");
    assert_ne!(cert["status"], json!("complete"), "{cert}");
    assert!(obligation(&cert, "temporal_window").is_some(), "temporal_window present: {cert}");
    assert!(obligation(&cert, "open_world_enumeration").is_some(), "open-world enumeration present: {cert}");
}

// -------------------------------------------------------------------
// T18: R3 polite & imperative enumeration over HTTP
// -------------------------------------------------------------------

fn boot_r3() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("r3.db");
    let mut store = Store::open(&db).unwrap();
    imp(&mut store, "r-hobby", "hobbies", "alpha", "Alice enjoys playing violin in Paris. She practices every weekend.");
    imp(&mut store, "r-list", "shopping-list", "alpha", "Alice left the shopping list on the kitchen counter before leaving.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    (spawn(&db, &policy), dir)
}

#[test]
fn r3_polite_and_imperative_enumeration_never_complete_over_http() {
    let (server, _dir) = boot_r3();
    // Every polite/imperative framing of the enumeration request carries
    // the open-world enumeration obligation end-to-end and never certifies
    // Complete — regardless of which single intent the router picks.
    for query in [
        "Please list Alice's favorite hobbies",
        "Could you list Alice's hobbies?",
        "Can you please list all hobbies of Alice?",
        "Give me a list of Alice's favorite hobbies",
        "Please enumerate Alice's hobbies",
        "Show all of Alice's favorite hobbies",
        "Name all Alice's favorite hobbies",
        "Please briefly list Alice's favorite hobbies",
    ] {
        let cert = f2_cert(&server, query);
        assert_ne!(cert["status"], json!("complete"), "{query} never falsely complete: {cert}");
        let enumeration = obligation(&cert, "open_world_enumeration")
            .unwrap_or_else(|| panic!("{query}: open-world enumeration obligation present end-to-end: {cert}"));
        assert!(
            matches!(enumeration["status"].as_str().unwrap(), "unknown" | "missing"),
            "{query}: enumeration honestly unsatisfied: {enumeration}"
        );
    }
    // Negative controls: the bare noun "list" in a plain lookup carries no
    // enumeration obligation at all through the real HTTP stack.
    for query in [
        "Where did Alice leave the shopping list?",
        "Did Alice finish the grocery list?",
        "Where is Alice's reading list stored?",
    ] {
        let cert = f2_cert(&server, query);
        assert!(obligation(&cert, "open_world_enumeration").is_none(), "{query}: no enumeration obligation for a plain lookup: {cert}");
        assert!(obligation(&cert, "multi_source_breadth").is_none(), "{query}: no breadth obligation either: {cert}");
    }
}


// -------------------------------------------------------------------
// S9: exact raw-byte REST=MCP forwarding, incl. fractional coverage
// -------------------------------------------------------------------

fn boot_s9() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s9.db");
    let mut store = Store::open(&db).unwrap();
    // One passage covering exactly 14 of the 15 probe terms; nothing in the
    // fixture ever mentions xg15, so union coverage is exactly 14/15.
    imp(&mut store, "r-nonce", "nonce-log", "alpha",
        "The xq1 xw2 xe3 xr4 xt5 xy6 xu7 xi8 xo9 xp10 xa11 xs12 xd13 xf14 configuration was recorded in the archive.");
    imp(&mut store, "r-filler", "filler", "alpha", "Alice enjoys playing violin in Paris. She practices every weekend.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    (spawn(&db, &policy), dir)
}

#[test]
fn s9_rest_mcp_raw_byte_parity_including_fractional_coverage() {
    let (server, _dir) = boot_s9();
    let (mut mcp, mut stdin, mut lines) = mcp_session(&server.rest, "key-alpha");

    // 15 distinct probe terms, passage union covering 14 — lexical coverage
    // exactly 14/15 = 0.9333…, an f64 value whose rendering must survive
    // the MCP hop byte-for-byte, never re-serialized.
    let query = "xq1 xw2 xe3 xr4 xt5 xy6 xu7 xi8 xo9 xp10 xa11 xs12 xd13 xf14 xg15";
    let args = json!({"query": query, "as_of": "2026-01-15", "top_k": 3, "include_completeness": true});
    let mut body = args.clone();
    body["key"] = json!("key-alpha");
    let (st, rest_raw) = post_raw(&server.rest, "/v1/search", "key-alpha", body);
    assert_eq!(st, 200, "{rest_raw}");
    let parsed: Value = serde_json::from_str(&rest_raw).unwrap();
    let coverage = parsed["completeness"]["dimensions"]["lexical_coverage"].as_f64().unwrap_or(0.0);
    // Tolerant of the exact 1-ULP parse drift this test exists to pin:
    // serde_json parsing of the wire decimal can land one ULP away from the
    // division result (0.9333333333333332 vs …333), which is precisely why
    // the raw-byte assertion below matters.
    assert!((coverage - 14.0 / 15.0).abs() < 1e-9, "non-vacuous fractional coverage fixture, got {coverage}: {rest_raw}");
    assert!(rest_raw.contains("0.93333333333333"), "fractional coverage rendered on the wire: {rest_raw}");
    let wire = mcp_call(&mut stdin, &mut lines, 1, "search_context", args);
    let mcp_raw = wire["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(!mcp_raw.is_empty(), "mcp payload present: {wire}");
    assert_eq!(mcp_raw, rest_raw, "raw-byte REST=MCP equality — zero re-serialization drift on a 14/15 coverage response");

    // Aggregations forwarding is raw-byte identical too.
    let args = json!({"query": "Alice trained_for", "as_of": "2026-01-15", "include_aggregations": true});
    let mut body = args.clone();
    body["key"] = json!("key-alpha");
    let (st, rest_raw) = post_raw(&server.rest, "/v1/facts/search", "key-alpha", body);
    assert_eq!(st, 200, "{rest_raw}");
    let wire = mcp_call(&mut stdin, &mut lines, 2, "search_facts", args);
    let mcp_raw = wire["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert_eq!(mcp_raw, rest_raw, "raw-byte REST=MCP equality for search_facts");
    let _ = mcp.kill();
}

// -------------------------------------------------------------------
// S1: measurement-sensitive folding + surviving-assertion projection
// -------------------------------------------------------------------

fn power_spec_json(key: &str, object: &str, valid_from: &str, supports: Vec<Value>) -> Value {
    json!({
        "idempotency_key": key, "project": "alpha", "scope": "",
        "subject": "Alice", "subject_aliases": [], "entity_kind": "person",
        "predicate": "drew_power", "object_text": object, "object_entity": null,
        "object_entity_aliases": [], "slot_cardinality": "multi",
        "valid_from": valid_from, "authority": 0, "extractor_id": "test",
        "tags": [], "fact_semantics": "episode",
        "supports": supports, "support_groups": []
    })
}

fn boot_power() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s1.db");
    let mut store = Store::open(&db).unwrap();
    imp(&mut store, "r1", "power-log", "alpha", "The device drew 1 mW during the morning test.");
    imp(&mut store, "r2", "power-log-2", "alpha", "The device drew 1 MW during the morning test.");
    imp(&mut store, "r3", "power-log-3", "alpha", "The device drew 2 mW during the overnight test.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    (spawn(&db, &policy), dir)
}

fn write_power_fact(rest: &str, revision: &str, key: &str, object: &str, valid_from: &str) {
    let (pid, text) = revision_passage(rest, revision);
    let (st, body) = write_fact(rest, "key-alpha", power_spec_json(key, object, valid_from, vec![support_json(&pid, &text, object)]));
    assert_eq!(st, 200, "{body}");
}

fn power_report(rest: &str) -> Value {
    let (st, body) = post(rest, "/v1/facts/search", "key-alpha", json!({
        "query": "Alice drew_power", "key": "key-alpha", "as_of": "2026-01-15", "include_aggregations": true
    }));
    assert_eq!(st, 200, "{body}");
    body["aggregations"].clone()
}

#[test]
fn s1_measurement_sensitive_projection_rest_mcp_oracle_free() {
    // Baseline: P1 was never written.
    let (base, _d1) = boot_power();
    write_power_fact(&base.rest, "r2", "p2", "1 MW", "2025-01-01");
    write_power_fact(&base.rest, "r3", "p3", "2 mW", "2025-01-02");
    let baseline = power_report(&base.rest);

    // Poisoned: P1 written then revoked — must be byte-identical (S1 exact
    // reproduction over the real HTTP stack, oracle-free).
    let (server, _d2) = boot_power();
    write_power_fact(&server.rest, "r1", "p1", "1 mW", "2025-01-01");
    write_power_fact(&server.rest, "r2", "p2", "1 MW", "2025-01-01");
    write_power_fact(&server.rest, "r3", "p3", "2 mW", "2025-01-02");
    let (st, revoke_body) = post(&server.rest, "/v1/revisions/r1/revoke", "key-alpha", json!({"project": "alpha"}));
    assert!(st == 200 || st == 204, "revoke succeeds: {st} {revoke_body}");

    let report = power_report(&server.rest);
    assert_eq!(
        serde_json::to_string(&report).unwrap(),
        serde_json::to_string(&baseline).unwrap(),
        "revoked-P1 report byte-identical to never-written-P1 baseline over REST"
    );
    let group = report["groups"].as_array().unwrap().iter().find(|g| g["predicate"] == json!("drew_power")).expect("power group").clone();
    let objects: Vec<String> = group["operands"].as_array().unwrap().iter().map(|o| o["object_text"].as_str().unwrap().to_string()).collect();
    assert!(objects.iter().any(|o| o == "1 MW") && objects.iter().any(|o| o == "2 mW"), "exactly the surviving measurements: {objects:?}");
    assert!(!objects.iter().any(|o| o == "1 mW" || o == "3 mW"), "phantom milliwatt never appears: {objects:?}");
    assert!(group["numeric_summary"].is_null(), "mixed units never sum: {group}");
    let caveats: Vec<String> = group["caveats"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
    assert!(caveats.iter().any(|c| c == "mixed_units"), "{caveats:?}");

    // MCP parity on the same query — plus every operand citation opens
    // through both adapters.
    let (mut mcp, mut stdin, mut lines) = mcp_session(&server.rest, "key-alpha");
    let wire = mcp_call(&mut stdin, &mut lines, 1, "search_facts", json!({
        "query": "Alice drew_power", "as_of": "2026-01-15", "include_aggregations": true
    }));
    let mcp_body = mcp_payload(&wire);
    let (st, rest_body) = post(&server.rest, "/v1/facts/search", "key-alpha", json!({
        "query": "Alice drew_power", "key": "key-alpha", "as_of": "2026-01-15", "include_aggregations": true
    }));
    assert_eq!(st, 200, "{rest_body}");
    assert_eq!(mcp_body, rest_body, "REST=MCP parity on the projected report");
    for g in mcp_body["aggregations"]["groups"].as_array().unwrap() {
        for op in g["operands"].as_array().unwrap() {
            for c in op["citations"].as_array().unwrap() {
                let token = c.as_str().unwrap();
                let (st, rest_open) = get(&server.rest, &format!("/v1/citations/{token}"), "key-alpha");
                assert_eq!(st, 200, "operand citation {token} opens via REST: {rest_open}");
                let wire = mcp_call(&mut stdin, &mut lines, 2, "open_citation", json!({"citation": token}));
                let mcp_open = mcp_payload(&wire);
                assert_eq!(mcp_open["passage_id"], rest_open["passage_id"], "REST=MCP passage identity for {token}");
                assert_eq!(mcp_open["text"], rest_open["text"], "REST=MCP text for {token}");
            }
        }
    }
    let _ = mcp.kill();
}


// -------------------------------------------------------------------
// S2/S5: multipart substantive-support and per-clause temporal honesty
// -------------------------------------------------------------------

fn imp_dated(store: &mut Store, revision: &str, article: &str, project: &str, occurred_at: &str, text: &str) {
    let mut e = entry(revision, article, project);
    e.occurred_at = Some(occurred_at.into());
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).unwrap();
}

fn cert_at(server: &Server, query: &str, as_of: &str) -> Value {
    let (st, body) = post(&server.rest, "/v1/search", "key-alpha", json!({
        "query": query, "key": "key-alpha", "as_of": as_of, "top_k": 3, "include_completeness": true
    }));
    assert_eq!(st, 200, "{body}");
    body
}

#[test]
fn s2_isolated_actor_mention_never_supports_multipart_clause_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s2.db");
    let mut store = Store::open(&db).unwrap();
    imp(&mut store, "r-bob", "bob-hobbies", "alpha", "Bob and Carol both enjoy painting and poetry.");
    imp(&mut store, "r-alice-transfer", "alice-transfer", "alpha", "Alice transferred 6 Mb while testing the planned rollout.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    let server = spawn(&db, &policy);

    let body = cert_at(&server, "What do both Alice and Bob enjoy?", "2026-01-10");
    let cert = body["completeness"].clone();
    assert_ne!(cert["status"], json!("complete"), "isolated actor mention never completes: {cert}");
    // The transfer passage may well ride along in recall, but it is cited
    // in NEITHER clause_1 NOR the breadth obligation.
    let transfer_citation = body["passages"].as_array().unwrap().iter()
        .find(|p| p["revision"] == json!("r-alice-transfer"))
        .map(|p| p["citation"].as_str().unwrap().to_string());
    let clause1 = obligation(&cert, "clause_1").expect("clause_1 obligation present end-to-end");
    assert_ne!(clause1["status"], json!("satisfied"), "alice-side never satisfied by a bare mention: {clause1}");
    if let Some(token) = transfer_citation {
        for label in ["clause_1", "multi_source_breadth"] {
            if let Some(ob) = obligation(&cert, label) {
                let cites: Vec<String> = ob["supporting_citations"].as_array().unwrap().iter().map(|c| c.as_str().unwrap().to_string()).collect();
                assert!(!cites.contains(&token), "{label} never cites the isolated actor mention: {ob}");
            }
        }
    }
    // Control: a genuine two-source split covers both clauses.
    let dir2 = tempfile::tempdir().unwrap();
    let db2 = dir2.path().join("s2c.db");
    let mut store2 = Store::open(&db2).unwrap();
    imp(&mut store2, "r-alice-paint", "alice-paints", "alpha", "Alice enjoys painting. Both friends exhibit their work weekly.");
    imp(&mut store2, "r-bob-paint", "bob-paints", "alpha", "Bob enjoys painting. Both friends exhibit their work weekly.");
    store2.rebuild_index().unwrap();
    drop(store2);
    let policy2 = policy_file(dir2.path());
    let server2 = spawn(&db2, &policy2);
    let body = cert_at(&server2, "What do both Alice and Bob enjoy?", "2026-01-10");
    let cert = body["completeness"].clone();
    let clause1 = obligation(&cert, "clause_1").expect("clause_1 present");
    let clause2 = obligation(&cert, "clause_2").expect("clause_2 present");
    assert_eq!(clause1["status"], json!("satisfied"), "genuine split covers alice-side: {clause1}");
    assert_eq!(clause2["status"], json!("satisfied"), "genuine split covers bob-side: {clause2}");
}

#[test]
fn s5_per_clause_temporal_alignment_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("s5.db");
    let mut store = Store::open(&db).unwrap();
    // Alice's finish evidence is half a year OUTSIDE the exact yesterday
    // window; Bob's is inside. One in-window clause can never carry its
    // out-of-window sibling.
    imp_dated(&mut store, "r-alice-audit", "alice-audit", "alpha", "2025-06-15", "Alice finished the audit yesterday. Both reviewers signed off on the findings.");
    imp_dated(&mut store, "r-bob-audit", "bob-audit", "alpha", "2026-01-09", "Bob finished the audit yesterday. Both reviewers signed off on the findings.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    let server = spawn(&db, &policy);

    let body = cert_at(&server, "What did both Alice and Bob finish yesterday?", "2026-01-10");
    let cert = body["completeness"].clone();
    assert_ne!(cert["status"], json!("complete"), "out-of-window clause never completes: {cert}");
    let temporal = obligation(&cert, "temporal_window").expect("temporal obligation present end-to-end");
    assert_eq!(temporal["status"], json!("missing"), "alice-side outside the exact window: {temporal}");
    assert!(temporal["detail"].as_str().unwrap().contains("clause_1"), "the failing clause is named: {temporal}");

    // Control: BOTH slices dated inside the exact window certify aligned.
    let dir2 = tempfile::tempdir().unwrap();
    let db2 = dir2.path().join("s5c.db");
    let mut store2 = Store::open(&db2).unwrap();
    imp_dated(&mut store2, "r-alice-audit", "alice-audit", "alpha", "2026-01-09", "Alice finished the audit yesterday. Both reviewers signed off on the findings.");
    imp_dated(&mut store2, "r-bob-audit", "bob-audit", "alpha", "2026-01-09", "Bob finished the audit yesterday. Both reviewers signed off on the findings.");
    store2.rebuild_index().unwrap();
    drop(store2);
    let policy2 = policy_file(dir2.path());
    let server2 = spawn(&db2, &policy2);
    let body = cert_at(&server2, "What did both Alice and Bob finish yesterday?", "2026-01-10");
    let cert = body["completeness"].clone();
    let temporal = obligation(&cert, "temporal_window").expect("temporal obligation present");
    assert_eq!(temporal["status"], json!("satisfied"), "both clauses inside the exact window: {temporal}");
    assert_eq!(temporal["supporting_citations"].as_array().unwrap().len(), 2, "both in-window slices cited: {temporal}");
}


// -------------------------------------------------------------------
// T1: multi-byte UTF-8 temporal queries never panic end-to-end
// -------------------------------------------------------------------

#[test]
fn t1_utf8_cafe_query_never_panics_over_http() {
    let (server, _dir) = boot_r3();
    // Exact T1 reproduction: multi-byte characters in a query carrying a
    // temporal-ish "from" frame must never panic the strict certification
    // parser — HTTP 200 in BOTH legacy and adaptive modes.
    for adaptive in [false, true] {
        let (st, body) = post(&server.rest, "/v1/search", "key-alpha", json!({
            "query": "What did Alice order from Caf\u{e9} Ren\u{e9}?",
            "key": "key-alpha", "as_of": "2026-01-15", "top_k": 3,
            "include_completeness": true, "adaptive": adaptive
        }));
        assert_eq!(st, 200, "adaptive={adaptive}: caf\u{e9} query never a 500/panic: {body}");
    }
    // Further multi-byte probes ride the same guarantee.
    for query in [
        "Between Caf\u{e9} and R\u{e9}sum\u{e9}",
        "From \u{6771}\u{4eac} to \u{5927}\u{962a}",
        "From 2025-06-01 to Caf\u{e9}",
    ] {
        let (st, body) = post(&server.rest, "/v1/search", "key-alpha", json!({
            "query": query, "key": "key-alpha", "as_of": "2026-01-15", "top_k": 3,
            "include_completeness": true
        }));
        assert_eq!(st, 200, "{query} never panics: {body}");
    }
}

// -------------------------------------------------------------------
// T2: legacy merged-row write healing end-to-end over HTTP
// -------------------------------------------------------------------

fn boot_t2() -> (Server, tempfile::TempDir, String) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t2.db");
    let mut store = Store::open(&db).unwrap();
    imp(&mut store, "r1", "power-log", "alpha", "The device drew 1 mW during the morning test.");
    imp(&mut store, "r2", "power-log-2", "alpha", "The device drew 1 MW during the morning test.");
    imp(&mut store, "r4", "power-log-4", "alpha", "Confirmed: the device drew 1 MW during the morning test.");
    store.rebuild_index().unwrap();

    // Pre-spawn fixture construction through the real write path: P1 "1 mW"
    // and P2 "1 MW" land as distinct rows (write-time measurement
    // sensitivity), then surgery folds them into the legacy pre-fix merged
    // shape — one row, write-time text "1 mW", both assertions.
    use mem_core::facts::{upsert_fact, FactSupportInput, FactWriteSpec};
    let power_write = |store: &mut Store, key: &str, object: &str, pid: &str, text: &str| {
        let start = text.find(object).unwrap();
        let spec = FactWriteSpec {
            idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
            subject: "Alice".into(), subject_aliases: vec![], entity_kind: "person".into(),
            predicate: "drew_power".into(), object_text: object.into(), object_entity: None,
            object_entity_aliases: vec![], slot_cardinality: "multi".into(),
            valid_from: Some("2025-01-01".into()), authority: 0, extractor_id: "test".into(), tags: vec![],
            fact_semantics: "episode".into(),
            supports: vec![FactSupportInput {
                passage_id: pid.to_string(), span_start: start, span_end: start + object.len(),
                span_digest: mem_core::facts::sha256_span_prefix(&text.as_bytes()[start..start + object.len()]),
            }],
            support_groups: vec![],
        };
        upsert_fact(store, &spec).unwrap()
    };
    let pid1 = mem_core::store::first_passage_id(&store, "r1").unwrap();
    let r1_receipt = power_write(&mut store, "p1", "1 mW", &pid1, "The device drew 1 mW during the morning test.");
    let pid2 = mem_core::store::first_passage_id(&store, "r2").unwrap();
    let r2_receipt = power_write(&mut store, "p2", "1 MW", &pid2, "The device drew 1 MW during the morning test.");
    mem_core::store::revoke(&store, "r1", "alpha").unwrap();
    let legacy_fact_id = r1_receipt.fact_id.clone();
    let r2_fact_id = r2_receipt.fact_id.clone();
    drop(store);
    // Legacy surgery through a standalone connection (the write path's rows
    // are already durable): fold the megawatt assertion onto the milliwatt
    // row and drop the megawatt row — exactly the pre-fix merged shape.
    // `assertion_id_for` is crate-private; its frozen v1 derivation is
    // replicated verbatim here.
    let a2 = format!("asrt-{}", &sha256_hex(b"ganesh-assertion-v1|alpha|p2")[..24]);
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute(
        "UPDATE fact_assertions SET fact_id = ?1 WHERE assertion_id = ?2",
        rusqlite::params![legacy_fact_id, a2],
    ).unwrap();
    for table in ["fact_supports", "fact_idempotency_keys"] {
        conn.execute(
            &format!("UPDATE {table} SET fact_id = ?1 WHERE fact_id = ?2"),
            rusqlite::params![legacy_fact_id, r2_fact_id],
        ).unwrap();
    }
    conn.execute("DELETE FROM facts_fts WHERE fact_id = ?1", rusqlite::params![r2_fact_id]).unwrap();
    conn.execute("DELETE FROM facts WHERE fact_id = ?1", rusqlite::params![r2_fact_id]).unwrap();
    drop(conn);
    let policy = policy_file(dir.path());
    (spawn(&db, &policy), dir, legacy_fact_id)
}

#[test]
fn t2_write_heals_legacy_row_and_projects_megawatt_over_http() {
    let (server, _dir, legacy_fact_id) = boot_t2();
    // P4 confirms the surviving megawatt measurement on the same date —
    // over real HTTP the write must MERGE into the healed legacy row.
    write_power_fact(&server.rest, "r4", "p4", "1 MW", "2025-01-01");
    // One hit, object exactly "1 MW", never the revoked milliwatt text.
    let (st, body) = post(&server.rest, "/v1/facts/search", "key-alpha", json!({
        "query": "Alice drew_power", "key": "key-alpha", "as_of": "2026-01-15", "include_aggregations": true
    }));
    assert_eq!(st, 200, "{body}");
    let facts = body["facts"].as_array().unwrap();
    assert_eq!(facts.len(), 1, "one consolidated hit: {body}");
    assert_eq!(facts[0]["object"], json!("1 MW"), "surviving measurement over HTTP: {body}");
    let aggs = body["aggregations"].clone();
    let group = aggs["groups"].as_array().unwrap().iter().find(|g| g["predicate"] == json!("drew_power")).expect("power group");
    assert_eq!(group["operand_count"], json!(1), "one operand: {group}");
    let operand = &group["operands"].as_array().unwrap()[0];
    assert_eq!(operand["object_text"], json!("1 MW"), "{operand}");
    assert!(operand["citations"].as_array().unwrap().len() >= 2, "P2 AND P4 citations ride the operand: {operand}");
    assert!(group["numeric_summary"].is_null(), "never a phantom 2 MW sum: {group}");
    // The merged target is the legacy row — durable healing included.
    assert_eq!(facts[0]["fact_id"], json!(legacy_fact_id), "merge healed the legacy row itself: {body}");
}

// -------------------------------------------------------------------
// T4: predicate-bound clauses + actor-bound temporal relevance over HTTP
// -------------------------------------------------------------------

#[test]
fn t4b_actor_bound_temporal_relevance_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t4b.db");
    let mut store = Store::open(&db).unwrap();
    // Bob's audit completion shares finish+audit but never the asked actor.
    imp(&mut store, "r-bob-audit", "bob-audit", "alpha", "Bob finished the audit yesterday. Alice was mentioned as the audit owner in passing.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    let server = spawn(&db, &policy);

    let body = cert_at(&server, "Did Alice finish the audit yesterday?", "2026-01-10");
    let cert = body["completeness"].clone();
    let temporal = obligation(&cert, "temporal_window").expect("temporal obligation present end-to-end");
    assert_ne!(temporal["status"], json!("satisfied"), "Bob's audit never satisfies Alice's temporal window: {temporal}");
    assert_ne!(cert["status"], json!("complete"), "never complete: {cert}");
}

#[test]
fn t4c_shared_predicate_binding_over_http() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("t4c.db");
    let mut store = Store::open(&db).unwrap();
    imp(&mut store, "r-swim", "swim-log", "alpha", "Alice and Bob went swimming yesterday. They finished the lake loop together.");
    imp(&mut store, "r-bob-audit", "bob-audit", "alpha", "Bob finished the audit yesterday. Alice reviewed the swimming photos meanwhile.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    let server = spawn(&db, &policy);

    let body = cert_at(&server, "What did both Alice and Bob finish yesterday?", "2026-01-10");
    let cert = body["completeness"].clone();
    let clause1 = obligation(&cert, "clause_1").expect("clause_1 present end-to-end");
    assert_ne!(clause1["status"], json!("satisfied"), "no passage has alic+finish in one slice: {clause1}");
    let temporal = obligation(&cert, "temporal_window").expect("temporal present");
    assert_ne!(temporal["status"], json!("satisfied"), "per-clause temporal alignment fails: {temporal}");
    assert_ne!(cert["status"], json!("complete"), "never complete: {cert}");

    // Positive control end-to-end: genuine in-window two-article split.
    let dir2 = tempfile::tempdir().unwrap();
    let db2 = dir2.path().join("t4cc.db");
    let mut store2 = Store::open(&db2).unwrap();
    imp(&mut store2, "r-alice-audit", "alice-audit", "alpha", "Alice finished the audit yesterday. Both auditors finished their sections.");
    imp(&mut store2, "r-bob-audit", "bob-audit", "alpha", "Bob finished the audit yesterday. Both auditors finished their sections.");
    store2.rebuild_index().unwrap();
    drop(store2);
    let policy2 = policy_file(dir2.path());
    let server2 = spawn(&db2, &policy2);
    let body = cert_at(&server2, "What did both Alice and Bob finish yesterday?", "2026-01-10");
    let cert = body["completeness"].clone();
    let clause1 = obligation(&cert, "clause_1").expect("clause_1");
    let clause2 = obligation(&cert, "clause_2").expect("clause_2");
    assert_eq!(clause1["status"], json!("satisfied"), "genuine split covers alice+finish: {clause1}");
    assert_eq!(clause2["status"], json!("satisfied"), "genuine split covers bob+finish: {clause2}");
}
