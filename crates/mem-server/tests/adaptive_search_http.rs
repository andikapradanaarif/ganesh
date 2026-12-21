//! M4-B adaptive execution tiers — HTTP/MCP integration contract tests:
//! tier ladder observability, cap enforcement, oracle-free L4 bridging,
//! query-cache isolation, REST=MCP parity and the byte-identical legacy
//! control.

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

/// Neural-dependent scenarios (semantic multi-hop intent classification,
/// cross-encoder decoy disqualification, QA verification) behave differently
/// on the degraded fresh-clone path by design, exactly like the mem-core
/// `adaptive_models` integration tests — so they skip unless the gitignored
/// ONNX weights are present on disk.
/// H15: model detection honors the configured env dirs exactly like the
/// runtime does — an explicitly disabled path (`MEM_*_MODEL_DIR=/nonexistent`)
/// means the model is absent and neural-dependent scenarios skip cleanly
/// instead of failing on a fresh clone.
fn model_dir_present(suffix: &str, default_dir: &str) -> bool {
    let dir = mem_brand::env_var(suffix)
        .ok()
        .filter(|v| !v.is_empty())
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| workspace_root().join("fixtures").join(default_dir));
    dir.join("model-int8.onnx").exists()
}

fn models_present() -> bool {
    model_dir_present("EMBEDDER_MODEL_DIR", "embedder-model")
        && model_dir_present("RERANKER_MODEL_DIR", "reranker-model")
        && model_dir_present("QA_VERIFIER_MODEL_DIR", "qa-verifier-model")
}

fn entry(revision: &str, article: &str, project: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(), title: article.into(), pageid: 0,
        revision: revision.into(), revision_url: String::new(), publisher: "t".into(), url: String::new(),
        license: "CC0".into(), license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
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
    spawn_env(db, policy, &[])
}

fn spawn_env(db: &std::path::Path, policy: &std::path::Path, envs: &[(&str, &str)]) -> Server {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_mem-server"));
    cmd.arg("--db").arg(db).arg("--bind").arg("127.0.0.1:0").arg("--policy").arg(policy)
        .current_dir(workspace_root()).stdout(Stdio::piped()).stderr(Stdio::null());
    for (k, v) in envs {
        cmd.env(k, v);
    }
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
    // MCP wraps tool output as content[0].text holding the REST JSON.
    let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
    serde_json::from_str(text).unwrap_or(json!({}))
}

fn support_json(passage_id: &str, text: &str, needle: &str) -> Value {
    let start = text.find(needle).unwrap();
    let end = start + needle.len();
    json!({"passage_id": passage_id, "span_start": start, "span_end": end,
        "span_digest": sha256_span_prefix(&text.as_bytes()[start..end])})
}

fn revision_passage(rest: &str, revision: &str) -> (String, String) {
    let (st, detail) = get(rest, &format!("/v1/revisions/{revision}"), "key-alpha");
    assert_eq!(st, 200, "{detail}");
    let p = detail["passages"].as_array().unwrap().first().unwrap().clone();
    (p["passage_id"].as_str().unwrap().to_string(), p["text"].as_str().unwrap().to_string())
}

// -------------------------------------------------------------------
// Fixture boots
// -------------------------------------------------------------------

/// Simple lexical fixture: one dominant exact answer + distractors.
fn boot_simple() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("simple.db");
    let mut store = Store::open(&db).unwrap();
    imp(&mut store, "r-node", "node", "alpha", "Ryan Dahl created Node.js in 2009. Node.js is a JavaScript runtime built on the V8 engine.");
    imp(&mut store, "r-deno", "deno", "alpha", "Deno is a modern runtime for JavaScript and TypeScript built in Rust.");
    imp(&mut store, "r-bun", "bun", "alpha", "Bun is a fast all-in-one JavaScript runtime with a bundler and test runner.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    (spawn(&db, &policy), dir)
}

/// The cat1 multi-hop chain fixture. `link_project` controls who owns the
/// Alice→Harbor Quartet linking fact; `link_valid_from` its valid time.
fn boot_chain(link_project: &str, link_valid_from: &str, retract_link: bool) -> (Server, tempfile::TempDir) {
    boot_chain_opt(Some((link_project, link_valid_from, retract_link)))
}

/// The no-link baseline: identical corpus and award fact, but the Alice
/// linking fact does not exist at all — the oracle-free reference world.
fn boot_chain_no_link() -> (Server, tempfile::TempDir) {
    boot_chain_opt(None)
}

fn boot_chain_opt(link: Option<(&str, &str, bool)>) -> (Server, tempfile::TempDir) {
    let (link_project, link_valid_from, retract_link) = link.unwrap_or(("alpha", "2025-01-01", false));
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("chain.db");
    {
        let mut store = Store::open(&db).unwrap();
        imp(&mut store, "r-s1", "session1", "alpha", "Alice plays cello with the Harbor Quartet. The ensemble rehearses every Thursday evening.");
        if link.is_some() && link_project != "alpha" {
            // Foreign grounding: the beta fact needs beta evidence. The beta
            // revision is invisible to key-alpha, so the oracle comparison
            // stays exact.
            imp(&mut store, "r-s1-beta", "session1-beta", link_project, "Alice plays cello with the Harbor Quartet. The ensemble rehearses every Thursday evening.");
        }
        imp(&mut store, "r-s2", "session2", "alpha", "The Harbor Quartet won the 2025 Pacific Chamber Prize in Portland. The jury praised their precision.");
        for i in 0..15 {
            imp(&mut store, &format!("r-distract-{i}"), &format!("distract{i}"), "alpha",
                match i % 5 {
                    0 => "The city council approved a new cycling lane along the riverfront in March.",
                    1 => "A bakery on Fifth Street introduced a sourdough subscription service this spring.",
                    2 => "The botanical garden extended its orchid exhibition through the summer season.",
                    3 => "Local historians published a survey of railway architecture in the valley.",
                    _ => "The community pool opened registration for beginner swimming lessons in June.",
                });
        }
        store.rebuild_index().unwrap();
        drop(store);
    }
    let policy = policy_file(dir.path());
    // Tight recall pool (candidate_limit 1): in a 17-passage fixture corpus
    // the default pool of 32 trivially contains Session 2, so bridging could
    // never be observed. The cap reproduces what production corpus density
    // does naturally — the weak single-term match falls outside the pool.
    let server = spawn_env(&db, &policy, &[("MEM_RERANK_POOL", "1"), ("MEM_EXPANDED_POOL_FLOOR", "1")]);
    let rest = server.rest.clone();
    // Write the graph state through the real owner-facing write path.
    let (p1, t1) = revision_passage(&rest, "r-s1");
    let (p2, t2) = revision_passage(&rest, "r-s2");
    if link.is_none() {
        let won = json!({
            "idempotency_key": "fact-won", "project": "alpha", "subject": "Harbor Quartet",
            "predicate": "won_award", "object_text": "Pacific Chamber Prize", "object_entity": "Pacific Chamber Prize",
            "slot_cardinality": "multi", "valid_from": "2025-01-01",
            "supports": [support_json(&p2, &t2, "The Harbor Quartet won the 2025 Pacific Chamber Prize")]
        });
        let (st, receipt2) = post(&rest, "/v1/facts", "key-alpha", won);
        assert_eq!(st, 200, "award fact write: {receipt2}");
        return (server, dir);
    }
    let owner_key = if link_project == "beta" { "key-beta" } else { "key-alpha" };
    let (lp, lt) = if link_project == "beta" {
        let (st, detail) = get(&rest, "/v1/revisions/r-s1-beta", "key-beta");
        assert_eq!(st, 200, "{detail}");
        let p = detail["passages"].as_array().unwrap().first().unwrap().clone();
        (p["passage_id"].as_str().unwrap().to_string(), p["text"].as_str().unwrap().to_string())
    } else {
        (p1.clone(), t1.clone())
    };
    let member = json!({
        "idempotency_key": "link-member", "project": link_project, "subject": "Alice",
        "predicate": "member_of", "object_text": "Harbor Quartet", "object_entity": "Harbor Quartet",
        "slot_cardinality": "multi", "valid_from": link_valid_from,
        "supports": [support_json(&lp, &lt, "Alice plays cello with the Harbor Quartet")]
    });
    let (st, receipt) = post(&rest, "/v1/facts", owner_key, member.clone());
    assert_eq!(st, 200, "linking fact write: {receipt}");
    let link_fact_id = receipt["fact_id"].as_str().unwrap().to_string();
    let won = json!({
        "idempotency_key": "fact-won", "project": "alpha", "subject": "Harbor Quartet",
        "predicate": "won_award", "object_text": "Pacific Chamber Prize", "object_entity": "Pacific Chamber Prize",
        "slot_cardinality": "multi", "valid_from": "2025-01-01",
        "supports": [support_json(&p2, &t2, "The Harbor Quartet won the 2025 Pacific Chamber Prize")]
    });
    let (st, receipt2) = post(&rest, "/v1/facts", "key-alpha", won);
    assert_eq!(st, 200, "award fact write: {receipt2}");
    if retract_link {
        let retract = json!({"kind":"belief","project":link_project,"fact_id":link_fact_id,"action":"retract","reason":"oracle test"});
        let (st, r) = post(&rest, "/v1/feedback", owner_key, retract);
        assert!(st == 200 || st == 201, "retraction: {r}");
    }
    (server, dir)
}

fn chain_query() -> Value {
    json!({"query": "What award did Alice's quartet win?", "as_of": "2026-06-01", "top_k": 6,
        "include_abstained_passages": true, "adaptive": true, "include_execution_trace": true})
}

fn passage_ids(resp: &Value) -> Vec<String> {
    resp["passages"].as_array().map(|a| a.iter().filter_map(|p| p["passage_id"].as_str().map(String::from)).collect()).unwrap_or_default()
}

// -------------------------------------------------------------------
// 1. Tier ladder observability + cap enforcement over HTTP
// -------------------------------------------------------------------

#[test]
fn adaptive_l0_hit_caps_and_validation_over_http() {
    let (server, _tmp) = boot_simple();
    let rest = server.rest.clone();

    // L0 fast path: dominant exact lexical hit.
    let body = json!({"query": "Who created Node.js?", "as_of": "2026-06-01", "top_k": 3,
        "include_abstained_passages": true, "adaptive": true, "include_execution_trace": true});
    let (st, resp) = post(&rest, "/v1/search", "key-alpha", body);
    assert_eq!(st, 200, "{resp}");
    let exec = &resp["execution"];
    assert_eq!(exec["tier_executed"].as_str(), Some("L0"), "exact hit terminates at L0: {exec}");
    assert_eq!(exec["dense_used"].as_bool(), Some(false));
    assert_eq!(exec["rerank_used"].as_bool(), Some(false));
    assert!(resp["passages"].as_array().unwrap().iter().any(|p| p["text"].as_str().unwrap_or("").contains("Ryan Dahl created Node.js")));

    // Caps: every cap tier terminates at or below itself, with a capped or
    // satisfied terminal step.
    for cap in ["L0", "L1", "L2", "L3", "L4"] {
        let body = json!({"query": "Who created Node.js?", "as_of": "2026-06-01", "top_k": 3,
            "include_abstained_passages": true, "adaptive": true, "include_execution_trace": true, "max_tier": cap});
        let (st, resp) = post(&rest, "/v1/search", "key-alpha", body);
        assert_eq!(st, 200, "cap {cap}: {resp}");
        let exec = &resp["execution"];
        let executed = exec["tier_executed"].as_str().unwrap();
        let order = |t: &str| match t { "L0" => 0, "L1" => 1, "L2" => 2, "L3" => 3, _ => 4 };
        assert!(order(executed) <= order(cap), "executed {executed} must not exceed cap {cap}");
        let steps = exec["steps"].as_array().unwrap();
        assert!(!steps.is_empty(), "steps populated even on the simplest hit");
    }

    // max_tier without adaptive is a loud HTTP 400 — never a silent ignore.
    let body = json!({"query": "Who created Node.js?", "max_tier": "L0"});
    let (st, resp) = post(&rest, "/v1/search", "key-alpha", body);
    assert_eq!(st, 400, "max_tier without adaptive must be 400: {resp}");
    assert!(resp["error"].as_str().unwrap_or("").contains("max_tier requires adaptive"), "{resp}");

    // Malformed tier values are 4xx deserialization rejections.
    let body = json!({"query": "Who created Node.js?", "adaptive": true, "max_tier": "L99"});
    let (st, _) = post(&rest, "/v1/search", "key-alpha", body);
    assert!((400..500).contains(&st), "L99 rejected: {st}");
    let body = json!({"query": "Who created Node.js?", "adaptive": "yes"});
    let (st, _) = post(&rest, "/v1/search", "key-alpha", body);
    assert!((400..500).contains(&st), "string adaptive rejected: {st}");
}

// -------------------------------------------------------------------
// 2. Trace presence contract: populated on every adaptive response,
//    omitted in legacy mode.
// -------------------------------------------------------------------

#[test]
fn trace_present_when_requested_absent_by_default() {
    let (server, _tmp) = boot_simple();
    let rest = server.rest.clone();
    // Default: no execution key at all.
    let body = json!({"query": "Who created Node.js?", "as_of": "2026-06-01", "top_k": 3});
    let (st, resp) = post(&rest, "/v1/search", "key-alpha", body);
    assert_eq!(st, 200);
    assert!(resp.get("execution").is_none(), "legacy default omits execution: {resp}");
    // Trace-only: legacy pipeline with observability.
    let body = json!({"query": "Who created Node.js?", "as_of": "2026-06-01", "top_k": 3, "include_execution_trace": true});
    let (st, resp) = post(&rest, "/v1/search", "key-alpha", body);
    assert_eq!(st, 200);
    assert_eq!(resp["execution"]["tier_executed"].as_str(), Some("L3"), "non-adaptive trace describes the legacy L3 standard: {resp}");
    // Adaptive on an unanswerable query: trace still populated.
    let body = json!({"query": "zzqwxvv nonexistent entity nothing matches", "as_of": "2026-06-01", "top_k": 3, "adaptive": true, "include_execution_trace": true});
    let (st, resp) = post(&rest, "/v1/search", "key-alpha", body);
    assert_eq!(st, 200);
    assert_eq!(resp["status"].as_str(), Some("insufficient_context"));
    assert!(resp.get("execution").is_some(), "trace populated even on zero-candidate abstention: {resp}");
}

// -------------------------------------------------------------------
// 3. Byte-identical legacy control: the default wire shape is exactly
//    the pre-M4-B contract.
// -------------------------------------------------------------------

#[test]
fn legacy_default_response_is_byte_identical() {
    let (server, _tmp) = boot_simple();
    let rest = server.rest.clone();
    let body = json!({"query": "Who created Node.js?", "as_of": "2026-06-01", "top_k": 3});
    let (st, first) = post(&rest, "/v1/search", "key-alpha", body.clone());
    assert_eq!(st, 200);
    // The pre-M4-B wire shape: optional fields are omitted when absent, and
    // no new keys may ever appear for default callers.
    let mut keys: Vec<&str> = first.as_object().unwrap().keys().map(String::as_str).collect();
    keys.sort();
    assert_eq!(keys, vec!["confidence", "effective_time", "passages", "query", "status", "top_margin"], "no new keys may appear in the legacy wire shape: {keys:?}");
    // Repeat: the qcache path returns the identical body.
    let (_, second) = post(&rest, "/v1/search", "key-alpha", body);
    assert_eq!(first, second, "cached legacy responses are identical");
}

// -------------------------------------------------------------------
// 4. L4 multi-hop rescue over HTTP: the entity chain bridges Session 2.
// -------------------------------------------------------------------

#[test]
fn l4_entity_chain_bridges_across_sessions_http() {
    if !models_present() {
        eprintln!("ONNX weights unavailable — skipping neural-dependent scenario");
        return;
    }
    let (server, _tmp) = boot_chain("alpha", "2025-01-01", false);
    let rest = server.rest.clone();
    let (st, resp) = post(&rest, "/v1/search", "key-alpha", chain_query());
    assert_eq!(st, 200, "{resp}");
    let exec = &resp["execution"];
    assert_eq!(exec["tier_executed"].as_str(), Some("L4"), "multi-hop gap reaches L4: {exec}");
    assert!(exec["l4_candidates_found"].as_u64().unwrap_or(0) >= 1, "bridge discovers candidates: {exec}");
    let ids = passage_ids(&resp);
    let s1 = ids.iter().any(|p| p.starts_with("r-s1#"));
    let s2 = ids.iter().any(|p| p.starts_with("r-s2#"));
    assert!(s1, "Session 1 in final passages: {ids:?}");
    assert!(s2, "Session 2 bridged into final passages: {ids:?}");
    assert!(exec["l4_passages_selected"].as_u64().unwrap_or(0) >= 1, "a bridge survived selection: {exec}");
    // 100% citation verification: every citation opens.
    for p in resp["passages"].as_array().unwrap() {
        let token = p["citation"].as_str().unwrap();
        let (ct, opened) = get(&rest, &format!("/v1/citations/{token}"), "key-alpha");
        assert_eq!(ct, 200, "citation {token} opens: {opened}");
    }
}

// -------------------------------------------------------------------
// 5. Oracle-free ACL/retraction/future isolation over HTTP
// -------------------------------------------------------------------

fn oracle_shape(resp: &Value) -> Value {
    // Everything observable that could encode the restricted fact's
    // existence: status, passage identity, and the L4 counters.
    json!({
        "status": resp["status"],
        "passages": passage_ids(resp),
        "confidence": resp["confidence"],
        "tier_executed": resp["execution"]["tier_executed"],
        "steps": resp["execution"]["steps"],
        "l4_found": resp["execution"]["l4_candidates_found"],
        "l4_selected": resp["execution"]["l4_passages_selected"],
        "dense_used": resp["execution"]["dense_used"],
        "rerank_used": resp["execution"]["rerank_used"],
    })
}

#[test]
fn restricted_linking_fact_is_oracle_free_over_http() {
    if !models_present() {
        eprintln!("ONNX weights unavailable — skipping neural-dependent scenario");
        return;
    }
    // Baseline: the linking fact exists in alpha — positive control that
    // the bridge fires when everything is visible.
    let (visible_server, _t0) = boot_chain("alpha", "2025-01-01", false);
    let (st, visible) = post(&visible_server.rest, "/v1/search", "key-alpha", chain_query());
    assert_eq!(st, 200, "{visible}");
    assert!(visible["execution"]["l4_candidates_found"].as_u64().unwrap_or(0) >= 1, "visible control bridges: {}", visible["execution"]);

    // Foreign-project link: the key-alpha caller must observe exactly the
    // no-link world.
    let (foreign_server, _t1) = boot_chain("beta", "2025-01-01", false);
    let (st, foreign) = post(&foreign_server.rest, "/v1/search", "key-alpha", chain_query());
    assert_eq!(st, 200, "{foreign}");
    // Retracted link.
    let (retracted_server, _t2) = boot_chain("alpha", "2025-01-01", true);
    let (st, retracted) = post(&retracted_server.rest, "/v1/search", "key-alpha", chain_query());
    assert_eq!(st, 200, "{retracted}");
    // Future-dated link.
    let (future_server, _t3) = boot_chain("alpha", "2027-01-01", false);
    let (st, future) = post(&future_server.rest, "/v1/search", "key-alpha", chain_query());
    assert_eq!(st, 200, "{future}");

    // The no-link baseline: the world where the linking fact does not exist.
    let (baseline_server, _t4) = boot_chain_no_link();
    let (st, baseline) = post(&baseline_server.rest, "/v1/search", "key-alpha", chain_query());
    assert_eq!(st, 200, "{baseline}");

    // Every restricted world must be indistinguishable from the no-link
    // baseline — passage identity, status and every L4 counter — zero
    // existence oracle through any channel. Bridge B (passage-level entity
    // co-occurrence, no fact graph) may fire identically in all worlds;
    // what must never differ is anything the restricted fact could influence.
    assert_eq!(oracle_shape(&baseline), oracle_shape(&foreign), "foreign link indistinguishable from absence");
    assert_eq!(oracle_shape(&baseline), oracle_shape(&retracted), "retracted link indistinguishable from absence");
    assert_eq!(oracle_shape(&baseline), oracle_shape(&future), "future-dated link indistinguishable from absence");
    // Positive control sanity: the visible world bridges through the
    // structured chain (the rescue test above proves the mechanism).
    assert!(visible["execution"]["l4_candidates_found"].as_u64().unwrap_or(0) >= 1);
}

// -------------------------------------------------------------------
// 6. Query-cache isolation across mode/cap/trace shapes
// -------------------------------------------------------------------

#[test]
fn qcache_isolates_adaptive_shapes() {
    let (server, _tmp) = boot_simple();
    let rest = server.rest.clone();
    let query = "Who created Node.js?";
    let legacy = json!({"query": query, "as_of": "2026-06-01", "top_k": 3});
    let adaptive = json!({"query": query, "as_of": "2026-06-01", "top_k": 3, "adaptive": true, "include_execution_trace": true});
    let capped = json!({"query": query, "as_of": "2026-06-01", "top_k": 3, "adaptive": true, "include_execution_trace": true, "max_tier": "L2"});
    let traced = json!({"query": query, "as_of": "2026-06-01", "top_k": 3, "include_execution_trace": true});

    let (_, r_legacy) = post(&rest, "/v1/search", "key-alpha", legacy);
    let (_, r_adaptive) = post(&rest, "/v1/search", "key-alpha", adaptive);
    let (_, r_capped) = post(&rest, "/v1/search", "key-alpha", capped);
    let (_, r_traced) = post(&rest, "/v1/search", "key-alpha", traced);

    // Distinct shapes: legacy has no trace; traced-legacy is L3; adaptive
    // exact hit is L0/L1/L2-family; capped is never above L2.
    assert!(r_legacy.get("execution").is_none());
    assert_eq!(r_traced["execution"]["tier_executed"].as_str(), Some("L3"));
    assert_ne!(r_adaptive["execution"]["tier_executed"].as_str(), Some("L3"), "adaptive exact hit exits before L3: {}", r_adaptive["execution"]);
    let order = |t: &str| match t { "L0" => 0, "L1" => 1, "L2" => 2, "L3" => 3, _ => 4 };
    assert!(order(r_capped["execution"]["tier_executed"].as_str().unwrap()) <= 2);
    // Re-reading each shape must return its own cached entry — no
    // cross-contamination where e.g. the capped entry serves the uncapped
    // key.
    let (_, r_legacy2) = post(&rest, "/v1/search", "key-alpha", json!({"query": query, "as_of": "2026-06-01", "top_k": 3}));
    let (_, r_adaptive2) = post(&rest, "/v1/search", "key-alpha", json!({"query": query, "as_of": "2026-06-01", "top_k": 3, "adaptive": true, "include_execution_trace": true}));
    assert!(r_legacy2.get("execution").is_none(), "legacy re-read never gains a trace from the cache");
    assert_eq!(r_adaptive, r_adaptive2, "adaptive re-read is cache-exact");
}

// -------------------------------------------------------------------
// 7. REST = MCP parity: valid shapes byte-identical, malformed surface
//    as tool errors carrying the REST 4xx, key/project stripped.
// -------------------------------------------------------------------

#[test]
fn rest_mcp_adaptive_parity() {
    let (server, _tmp) = boot_simple();
    let rest = server.rest.clone();
    let (mut mcp, mut stdin, mut lines) = mcp_session(&rest, "key-alpha");

    // Valid adaptive request: byte-identical payloads.
    let args = json!({"query": "Who created Node.js?", "as_of": "2026-06-01", "top_k": 3,
        "adaptive": true, "include_execution_trace": true, "max_tier": "L2"});
    let wire = mcp_call(&mut stdin, &mut lines, 1, "search_context", args.clone());
    let mcp_body = mcp_payload(&wire);
    let mut rest_args = args.clone();
    rest_args["include_abstained_passages"] = json!(false);
    let (st, rest_body) = post(&rest, "/v1/search", "key-alpha", rest_args);
    assert_eq!(st, 200, "{rest_body}");
    assert!(wire.get("error").is_none() || wire["error"].is_null(), "valid call is not a tool error: {wire}");
    assert_eq!(mcp_body["execution"]["tier_executed"], rest_body["execution"]["tier_executed"], "tier parity");
    assert_eq!(mcp_body["status"], rest_body["status"], "status parity");
    assert_eq!(mcp_body["passages"], rest_body["passages"], "passage parity");
    // Full-payload byte parity: the second call is a qcache hit over the
    // identical shape, so the adapters must return the exact same body.
    assert_eq!(mcp_body, rest_body, "REST and MCP return byte-identical JSON");

    // Malformed inputs surface as MCP tool errors carrying the REST 4xx —
    // never silently dropped into a valid request.
    for (id, bad) in [
        (2u64, json!({"query": "Who created Node.js?", "adaptive": true, "max_tier": "L99"})),
        (3, json!({"query": "Who created Node.js?", "adaptive": "yes"})),
        (4, json!({"query": "Who created Node.js?", "max_tier": "L0"})),
    ] {
        let wire = mcp_call(&mut stdin, &mut lines, id, "search_context", bad.clone());
        let is_error = wire["result"]["isError"].as_bool().unwrap_or(false) || !wire["error"].is_null();
        assert!(is_error, "malformed {bad} must surface as a tool error: {wire}");
        let text = wire["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert!(text.contains("4") || text.contains("error"), "the tool error carries the REST rejection: {text}");
    }

    // key/project smuggling: stripped from the forward — the MCP session
    // credential governs, never the arguments. (key-alpha cannot read beta
    // passages; a smuggled project must not change that.)
    let args = json!({"query": "Who created Node.js?", "key": "key-beta", "project": "beta", "adaptive": true, "include_execution_trace": true});
    let wire = mcp_call(&mut stdin, &mut lines, 5, "search_context", args);
    let mcp_body = mcp_payload(&wire);
    assert!(wire.get("error").is_none() || wire["error"].is_null(), "smuggled fields are stripped, not errors: {wire}");
    let (st, rest_body) = post(&rest, "/v1/search", "key-alpha", json!({"query": "Who created Node.js?", "adaptive": true, "include_execution_trace": true}));
    assert_eq!(st, 200);
    assert_eq!(mcp_body["passages"], rest_body["passages"], "stripped smuggling yields the credential-exact response");
    let _ = mcp.kill();
}

// -------------------------------------------------------------------
// K1 (F1) adversarial L1 non-certification over HTTP: the exact
// reviewer reproduction with all three local models.
// -------------------------------------------------------------------
#[test]
fn adversarial_decoy_never_certifies_at_l1_over_http() {
    if !models_present() {
        eprintln!("ONNX weights unavailable — skipping neural-dependent scenario");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("k1.db");
    let policy = policy_file(dir.path());
    {
        let mut store = Store::open(&db).unwrap();
        imp(&mut store, "r-decoy", "decoy", "alpha", "Alice asked where Ben lives. Ben lives in Paris.");
        imp(&mut store, "r-answer", "answer", "alpha", "Alice lives in London and spends the weekends in the countryside.");
        store.rebuild_index().unwrap();
    }
    let server = spawn_env(&db, &policy, &[
        ("MEM_EMBEDDER_MODEL_DIR", concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/embedder-model")),
        ("MEM_RERANKER_MODEL_DIR", concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/reranker-model")),
        ("MEM_QA_VERIFIER_MODEL_DIR", concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/qa-verifier-model")),
    ]);
    let body = json!({"query": "Where does Alice live?", "as_of": "2026-06-01", "top_k": 1,
        "adaptive": true, "include_execution_trace": true});
    let (st, resp) = post(&server.rest, "/v1/search", "key-alpha", body);
    assert_eq!(st, 200, "{resp}");
    let steps = resp["execution"]["steps"].as_array().cloned().unwrap_or_default();
    for step in &steps {
        if step["tier"].as_str() == Some("L1") {
            assert_ne!(step["reason"].as_str(), Some("entity_temporal_direct_hit"),
                "zero-entity query must never certify at L1 as a direct hit: {}", resp["execution"]);
        }
    }
    if resp["status"].as_str() == Some("ok") {
        let texts: Vec<&str> = resp["passages"].as_array().map(|ps| ps.iter().map(|p| p["text"].as_str().unwrap_or("")).collect()).unwrap_or_default();
        assert!(texts.iter().all(|t| !t.contains("Ben lives in Paris")), "the decoy is never the certified answer: {texts:?}");
    }
}

// -------------------------------------------------------------------
// K10 (F8) exact qcache accounting over adaptive requests.
// -------------------------------------------------------------------
#[test]
fn adaptive_qcache_accounting_is_exact() {
    let (server, _tmp) = boot_simple();
    let health = |server: &Server| -> (u64, u64) {
        let (_st, resp) = get(&server.rest, "/v1/health", "key-alpha");
        (resp["search_cache"]["hits"].as_u64().unwrap_or(0), resp["search_cache"]["misses"].as_u64().unwrap_or(0))
    };
    let (h0, m0) = health(&server);
    // Two distinct tier configurations, each requested twice: exactly two
    // cold misses and two warm hits.
    for tier in ["L1", "L3"] {
        for _ in 0..2 {
            let body = json!({"query": "Who created Node.js?", "as_of": "2026-06-01", "top_k": 3,
                "include_abstained_passages": true, "adaptive": true, "include_execution_trace": true, "max_tier": tier});
            let (st, resp) = post(&server.rest, "/v1/search", "key-alpha", body);
            assert_eq!(st, 200, "{resp}");
        }
    }
    let (h1, m1) = health(&server);
    assert_eq!(h1 - h0, 2, "exactly two cache hits across repeated configs: {h0}->{h1}");
    assert_eq!(m1 - m0, 2, "exactly two cache misses across distinct configs: {m0}->{m1}");
}

// -------------------------------------------------------------------
// K10 (F8) honest legacy trace: an empty-term query never reports a
// boilerplate "reranked_sufficient".
// -------------------------------------------------------------------
#[test]
fn empty_term_query_trace_is_honest() {
    let (server, _tmp) = boot_simple();
    let body = json!({"query": "the of a", "as_of": "2026-06-01", "top_k": 3,
        "include_execution_trace": true});
    let (st, resp) = post(&server.rest, "/v1/search", "key-alpha", body);
    assert_eq!(st, 200, "{resp}");
    let exec = &resp["execution"];
    assert_eq!(exec["dense_used"].as_bool(), Some(false), "no candidates means dense never ran: {exec}");
    assert_eq!(exec["rerank_used"].as_bool(), Some(false), "no candidates means rerank never ran: {exec}");
    let reasons: Vec<&str> = exec["steps"].as_array().map(|ss| ss.iter().map(|s| s["reason"].as_str().unwrap_or("")).collect()).unwrap_or_default();
    assert!(reasons.contains(&"no_candidates"), "the honest reason surfaces: {reasons:?}");
    assert!(!reasons.contains(&"reranked_sufficient"), "never a boilerplate success: {reasons:?}");
}

// -------------------------------------------------------------------
// K5 (F3) concurrent-mutation boundary: writes hammering the store
// mid-query never produce a mixed-generation or failed response.
// -------------------------------------------------------------------
#[test]
fn concurrent_mutation_never_yields_mixed_or_failed_responses() {
    let (server, tmp) = boot_simple();
    let rest = server.rest.clone();
    // Grounded write template: real support spans against the boot passage,
    // exactly the owner-facing shape /v1/facts accepts — a bare
    // FactWriteSpec, never a {"writes": [...]} wrapper.
    let (bp, bt) = revision_passage(&rest, "r-node");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let restw = rest.clone();
    // Writer thread: continuous small fact writes bump the generation as
    // fast as the server accepts them. Every write asserts HTTP 200 and a
    // valid fact_id receipt — a silently failing write stream would make
    // the whole test vacuous.
    let writer = std::thread::spawn(move || {
        let mut n = 0usize;
        let mut committed = 0usize;
        while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
            n += 1;
            let body = json!({
                "idempotency_key": format!("churn-{n}"),
                "project": "alpha",
                "subject": "Churn", "entity_kind": "concept",
                "predicate": "notes", "object_text": format!("churn note {n}"),
                "slot_cardinality": "multi",
                "valid_from": "2026-01-01",
                "supports": [support_json(&bp, &bt, "Ryan Dahl created Node.js")]
            });
            let (st, receipt) = post(&restw, "/v1/facts", "key-alpha", body);
            assert_eq!(st, 200, "churn write {n} is accepted: {receipt}");
            assert!(receipt["fact_id"].as_str().is_some_and(|s| !s.is_empty()), "churn write {n} yields a fact_id: {receipt}");
            committed += 1;
            // Throttled pressure: mutation interleaving matters, not
            // connection volume — unthrottled writes exhaust ephemeral
            // ports on loopback and mask the property under test.
            std::thread::sleep(std::time::Duration::from_millis(15));
        }
        committed
    });
    // Reader: wide adaptive queries — the slowest, most round-intensive
    // shape — while mutations stream in.
    let mut saw_fallback = false;
    let mut ok_count = 0usize;
    for _ in 0..12 {
        let body = json!({"query": "What kinds of runtime projects were created?", "as_of": "2026-06-01", "top_k": 10,
            "include_abstained_passages": true, "adaptive": true, "include_execution_trace": true});
        let (st, resp) = post(&server.rest, "/v1/search", "key-alpha", body);
        assert_eq!(st, 200, "no response may fail under mutation pressure: {resp}");
        assert!(resp["status"].is_string(), "well-formed response envelope: {resp}");
        let steps = resp["execution"]["steps"].as_array().cloned().unwrap_or_default();
        for step in &steps {
            if step["reason"].as_str() == Some("concurrent_mutation_fallback") {
                saw_fallback = true;
                // The honest fallback is a single-generation legacy
                // snapshot: exactly one L3 step, nothing else.
                assert_eq!(steps.len(), 1, "fallback trace is exactly one honest step: {steps:?}");
            }
        }
        ok_count += 1;
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let writes = writer.join().expect("writer joins");
    assert!(ok_count == 12, "every query completed");
    // The mutation stream must genuinely have applied pressure — otherwise
    // the test is vacuous. Committed writes are visible through the facts
    // read path, proving they advanced the store generation (every accepted
    // non-replay write bumps storage_version_token server-side).
    assert!(writes > 0, "writer committed writes during the run: {writes}");
    let (st, fs) = post(&server.rest, "/v1/facts/search", "key-alpha",
        json!({"query": "churn note", "as_of": "2026-06-01", "top_k": 50}));
    assert_eq!(st, 200, "{fs}");
    let found = fs["facts"].as_array().map(|f| f.len()).unwrap_or(0);
    assert!(found > 0, "committed churn writes are visible post-run — the generation genuinely advanced: {fs}");
    let _ = (saw_fallback, tmp);
}

// -------------------------------------------------------------------
// H2a: one write between rounds — restart preserves neural preparation
// and the response equals a fresh query on the new generation.
// -------------------------------------------------------------------
#[test]
fn single_write_midflight_restarts_with_neural_prep_intact() {
    let (server, _tmp) = boot_simple();
    let rest = server.rest.clone();
    let query = json!({"query": "What kinds of runtime projects were created?", "as_of": "2026-06-01", "top_k": 10,
        "include_abstained_passages": true, "adaptive": true, "include_execution_trace": true});
    // Fire the wide adaptive query in the background and commit one write
    // immediately — the write lands while the query's early rounds are in
    // flight, forcing a generation restart mid-escalation.
    let restq = rest.clone();
    let qbody = query.clone();
    let reader = std::thread::spawn(move || post(&restq, "/v1/search", "key-alpha", qbody));
    let (bp, bt) = revision_passage(&rest, "r-node");
    let write = json!({
        "idempotency_key": "midflight-1", "project": "alpha", "subject": "Churn", "entity_kind": "concept",
        "predicate": "notes", "object_text": "midflight note", "slot_cardinality": "multi", "valid_from": "2026-01-01",
        "supports": [support_json(&bp, &bt, "Ryan Dahl created Node.js")]
    });
    let (wst, wreceipt) = post(&rest, "/v1/facts", "key-alpha", write);
    assert_eq!(wst, 200, "{wreceipt}");
    let (st, resp) = reader.join().expect("reader joins");
    assert_eq!(st, 200, "{resp}");
    let exec = &resp["execution"];
    // The restart never drops neural preparation: dense recall stays used
    // whenever embeddings are available, and the response is well-formed.
    if models_present() {
        assert_eq!(exec["dense_used"].as_bool(), Some(true), "restart preserves dense recall: {exec}");
    }
    // A fresh query on the now-current generation returns the identical
    // passages and status — the restarted response never mixed generations.
    let (st2, fresh) = post(&rest, "/v1/search", "key-alpha", query.clone());
    assert_eq!(st2, 200, "{fresh}");
    assert_eq!(resp["status"], fresh["status"], "restarted and fresh agree on status");
    let pids = |r: &Value| r["passages"].as_array().map(|a| a.iter().map(|p| p["passage_id"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>()).unwrap_or_default();
    assert_eq!(pids(&resp), pids(&fresh), "restarted response equals fresh-generation truth");
    // The cached repeat agrees exactly — the entry keys on the generation
    // actually used.
    let (st3, cached) = post(&rest, "/v1/search", "key-alpha", query.clone());
    assert_eq!(st3, 200, "{cached}");
    assert_eq!(pids(&fresh), pids(&cached), "cached repeat agrees");
}

// -------------------------------------------------------------------
// H2b: true restart exhaustion — the fallback fires under sustained
// mutation and never poisons qcache for a later calm read.
// -------------------------------------------------------------------
#[test]
fn restart_exhaustion_fallback_never_poisoned_qcache() {
    if !models_present() {
        eprintln!("ONNX weights unavailable — skipping neural-dependent scenario");
        return;
    }
    // The multi-hop chain fixture: its canonical query climbs the FULL
    // ladder (L0 → targeted L1 → hybrid L2/L3 → L4 bridge fetch), four
    // lock acquisitions per pass — the only query shape with enough round
    // boundaries for sustained mutation to genuinely exhaust restarts.
    let (server, _tmp) = boot_chain("alpha", "2025-01-01", false);
    let rest = server.rest.clone();
    let (bp, bt) = revision_passage(&rest, "r-s1");
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = stop.clone();
    let restw = rest.clone();
    // Sustained committer: generation bumps faster than any query round.
    let writer = std::thread::spawn(move || {
        let mut n = 0usize;
        let mut committed = 0usize;
        while !stop2.load(std::sync::atomic::Ordering::Relaxed) {
            n += 1;
            let body = json!({
                "idempotency_key": format!("exh-churn-{n}"), "project": "alpha", "subject": "Churn", "entity_kind": "concept",
                "predicate": "notes", "object_text": format!("exhaustion note {n}"), "slot_cardinality": "multi", "valid_from": "2026-01-01",
                "supports": [support_json(&bp, &bt, "Alice plays cello with the Harbor Quartet")]
            });
            let (st, receipt) = post(&restw, "/v1/facts", "key-alpha", body);
            if st == 200 && receipt["fact_id"].as_str().is_some() {
                committed += 1;
            } else {
                eprintln!("exhaustion write {n} rejected: {st} {receipt}");
            }
            // Light throttle: bump density only needs to exceed round-trip
            // granularity for exhaustion — unthrottled writes exhaust
            // ephemeral loopback ports and mask the property under test.
            std::thread::sleep(std::time::Duration::from_millis(3));
        }
        eprintln!("exhaustion writer committed {committed}/{n}");
        committed
    });
    // The chain query climbs the full ladder — wide reads execute a single
    // hybrid fetch per pass and structurally cannot accumulate restarts,
    // but this query's L0→targeted→hybrid→bridge round structure gives 4
    // lock acquisitions per pass, each a restart opportunity.
    let query = json!({"query": "What award did Alice's quartet win?", "as_of": "2026-06-01", "top_k": 6,
        "include_abstained_passages": true, "adaptive": true, "include_execution_trace": true});
    let mut saw_fallback = false;
    for _ in 0..60 {
        let (st, resp) = post(&rest, "/v1/search", "key-alpha", query.clone());
        assert_eq!(st, 200, "{resp}");
        let steps = resp["execution"]["steps"].as_array().cloned().unwrap_or_default();
        if steps.iter().any(|s| s["reason"].as_str() == Some("concurrent_mutation_fallback")) {
            saw_fallback = true;
            break;
        }
    }
    stop.store(true, std::sync::atomic::Ordering::Relaxed);
    let committed = writer.join().expect("writer joins");
    assert!(saw_fallback, "sustained mutation eventually exhausts restarts and fires the honest fallback (writer committed {committed})");
    // Calm reads on the final generation: the fallback must NOT have been
    // cached — the first calm read recomputes the full adaptive ladder and
    // the repeat serves exactly that, never the degraded trace.
    let mut full_ladder_seen = false;
    for _ in 0..2 {
        let (st, calm) = post(&rest, "/v1/search", "key-alpha", query.clone());
        assert_eq!(st, 200, "{calm}");
        let steps = calm["execution"]["steps"].as_array().cloned().unwrap_or_default();
        assert!(
            !steps.iter().any(|s| s["reason"].as_str() == Some("concurrent_mutation_fallback")),
            "a cached fallback must never surface on a calm generation: {steps:?}"
        );
        if steps.len() > 1 {
            full_ladder_seen = true;
        }
    }
    assert!(full_ladder_seen, "calm reads execute the real multi-round ladder: qcache was never poisoned");
}
