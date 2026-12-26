//! M4-D integration contract tests: memory-native verbs over REST and MCP —
//! raw-byte REST=MCP parity, malformed-input surfacing, key/project smuggle
//! stripping, citation openability through both adapters, recall composition
//! (evidence-gap profile dedup, completeness, aggregations), byte-identical
//! legacy /v1/search, and the mem-capture CLI smoke contract.

use mem_core::citation::sha256_hex;
use mem_core::facts::sha256_span_prefix;
use mem_core::store::Store;
use mem_core::types::ManifestEntry;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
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

/// The exact raw wire text the MCP tool forwarded — the raw-byte parity
/// surface. Tool errors surface as `isError: true` envelopes instead.
fn mcp_raw(resp: &Value) -> String {
    resp["result"]["content"][0]["text"].as_str().unwrap_or("").to_string()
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

fn lives_spec(key: &str, object: &str, valid_from: &str, supports: Vec<Value>) -> Value {
    json!({
        "idempotency_key": key, "project": "alpha", "scope": "",
        "subject": "Alice", "subject_aliases": ["Al"], "entity_kind": "person",
        "predicate": "lives_in", "object_text": object, "object_entity": null,
        "object_entity_aliases": [], "slot_cardinality": "single",
        "valid_from": valid_from, "authority": 0, "extractor_id": "test",
        "tags": [], "fact_semantics": "state", "supports": supports, "support_groups": []
    })
}

/// Boot the verbs fixture: the Paris→Berlin succession plus a hobby fact,
/// and one foreign-project write invisible to alpha.
fn boot() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m4d.db");
    let mut store = Store::open(&db).unwrap();
    imp(&mut store, "r-paris", "paris-notes", "alpha", "Alice lives in Paris since January. She enjoys the metro.");
    imp(&mut store, "r-berlin", "berlin-notes", "alpha", "Alice lives in Berlin now. The move happened in February.");
    imp(&mut store, "r-hobby", "hobby-notes", "alpha", "Alice enjoys playing violin on weekends.");
    imp(&mut store, "r-beta", "beta-notes", "beta", "Alice lives in Rome in the foreign beta project.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    let server = spawn(&db, &policy);

    let (pid1, text1) = revision_passage(&server.rest, "r-paris");
    let (pid2, text2) = revision_passage(&server.rest, "r-berlin");
    let (pid3, text3) = revision_passage(&server.rest, "r-hobby");
    let (st, body) = write_fact(&server.rest, "key-alpha", lives_spec("k-paris", "Paris", "2025-01-01", vec![support_json(&pid1, &text1, "Alice lives in Paris")]));
    assert_eq!(st, 200, "{body}");
    let (st, body) = write_fact(&server.rest, "key-alpha", lives_spec("k-berlin", "Berlin", "2025-02-01", vec![support_json(&pid2, &text2, "Alice lives in Berlin")]));
    assert_eq!(st, 200, "{body}");
    let mut hobby = lives_spec("k-violin", "playing violin", "2025-01-10", vec![support_json(&pid3, &text3, "playing violin")]);
    hobby["predicate"] = json!("enjoys");
    hobby["slot_cardinality"] = json!("multi");
    hobby["fact_semantics"] = json!("membership");
    let (st, body) = write_fact(&server.rest, "key-alpha", hobby);
    assert_eq!(st, 200, "{body}");
    // Foreign-project write, invisible to alpha.
    let beta_rev = get(&server.rest, "/v1/revisions/r-beta", "key-beta");
    if beta_rev.0 == 200 {
        let p = beta_rev.1["passages"].as_array().unwrap().first().unwrap().clone();
        let bpid = p["passage_id"].as_str().unwrap().to_string();
        let btext = p["text"].as_str().unwrap().to_string();
        let mut foreign = lives_spec("k-rome", "Rome", "2025-01-15", vec![support_json(&bpid, &btext, "Alice lives in Rome")]);
        foreign["project"] = json!("beta");
        let (st, body) = write_fact(&server.rest, "key-beta", foreign);
        assert_eq!(st, 200, "{body}");
    }
    (server, dir)
}

// -------------------------------------------------------------------
// timeline: end-to-end REST + MCP raw-byte parity
// -------------------------------------------------------------------

#[test]
fn timeline_rest_mcp_raw_byte_parity_and_content() {
    let (server, _dir) = boot();
    let req = json!({"subject": "Alice", "as_of": "2025-03-01"});
    let (st, raw) = post_raw(&server.rest, "/v1/memory/timeline", "key-alpha", req.clone());
    assert_eq!(st, 200, "{raw}");
    let (mut child, mut stdin, mut lines) = mcp_session(&server.rest, "key-alpha");
    let resp = mcp_call(&mut stdin, &mut lines, 1, "memory_timeline", json!({"subject": "Alice", "as_of": "2025-03-01"}));
    let mcp_raw_text = mcp_raw(&resp);
    assert!(!mcp_raw_text.is_empty(), "mcp response: {resp}");
    assert_eq!(mcp_raw_text, raw, "raw-byte REST=MCP parity");
    let _ = child.kill();

    let body: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(body["status"], "ok");
    let entries = body["entries"].as_array().unwrap();
    // Paris superseded + Berlin active + violin preference.
    assert!(entries.len() >= 3, "{entries:?}");
    let paris = entries.iter().find(|e| e["object"] == "Paris").expect("paris history present");
    assert_eq!(paris["status"], "superseded");
    assert_eq!(paris["valid_until"], "2025-02-01");
    let berlin = entries.iter().find(|e| e["object"] == "Berlin").expect("berlin present");
    assert_eq!(berlin["status"], "active");
    assert!(entries.iter().any(|e| e["predicate"] == "enjoys"), "multi-cardinality preference present");
    // Chronological order.
    let epochs: Vec<&str> = entries.iter().map(|e| e["valid_from"].as_str().unwrap()).collect();
    let mut sorted = epochs.clone();
    sorted.sort();
    assert_eq!(epochs, sorted);
    // Alias resolution reaches the same entity.
    let (st, aliased) = post(&server.rest, "/v1/memory/timeline", "key-alpha", json!({"subject": "Al", "as_of": "2025-03-01"}));
    assert_eq!(st, 200);
    assert_eq!(aliased["total_entries"], body["total_entries"], "alias resolves the same entity");
    // Foreign Rome never surfaces.
    assert!(!entries.iter().any(|e| e["object"] == "Rome"), "foreign project invisible");
}

#[test]
fn timeline_citations_openable_via_both_adapters() {
    let (server, _dir) = boot();
    let (st, body) = post(&server.rest, "/v1/memory/timeline", "key-alpha", json!({"subject": "Alice", "as_of": "2025-03-01"}));
    assert_eq!(st, 200, "{body}");
    let mut tokens: Vec<String> = Vec::new();
    for e in body["entries"].as_array().unwrap() {
        for c in e["citations"].as_array().unwrap() {
            let t = c.as_str().unwrap().to_string();
            if !tokens.contains(&t) {
                tokens.push(t);
            }
        }
    }
    assert!(!tokens.is_empty(), "grounded rows carry citations");
    let (mut child, mut stdin, mut lines) = mcp_session(&server.rest, "key-alpha");
    let mut opened = 0usize;
    for token in &tokens {
        // REST open.
        let (st, detail) = get(&server.rest, &format!("/v1/citations/{token}"), "key-alpha");
        assert_eq!(st, 200, "REST citation open: {detail}");
        // MCP open.
        let resp = mcp_call(&mut stdin, &mut lines, 100, "open_citation", json!({"citation": token}));
        let payload = mcp_raw(&resp);
        assert!(payload.contains("passage"), "MCP citation open: {payload}");
        opened += 1;
    }
    let _ = child.kill();
    assert_eq!(opened, tokens.len(), "100% citation resolution through both adapters");
}

#[test]
fn timeline_malformed_input_400_and_mcp_surfacing() {
    let (server, _dir) = boot();
    // Empty subject.
    let (st, body) = post(&server.rest, "/v1/memory/timeline", "key-alpha", json!({"subject": "  "}));
    assert_eq!(st, 400, "{body}");
    // Bad date.
    let (st, _) = post(&server.rest, "/v1/memory/timeline", "key-alpha", json!({"subject": "Alice", "as_of": "2025-02-30"}));
    assert_eq!(st, 400);
    // from > to.
    let (st, _) = post(&server.rest, "/v1/memory/timeline", "key-alpha", json!({"subject": "Alice", "from": "2025-03-01", "to": "2025-01-01"}));
    assert_eq!(st, 400);
    // limit out of range.
    let (st, _) = post(&server.rest, "/v1/memory/timeline", "key-alpha", json!({"subject": "Alice", "limit": 0}));
    assert_eq!(st, 400);
    let (st, _) = post(&server.rest, "/v1/memory/timeline", "key-alpha", json!({"subject": "Alice", "limit": 201}));
    assert_eq!(st, 400);
    // Malformed input surfaces through MCP as a tool error carrying the 400.
    let (mut child, mut stdin, mut lines) = mcp_session(&server.rest, "key-alpha");
    let resp = mcp_call(&mut stdin, &mut lines, 1, "memory_timeline", json!({"subject": " "}));
    let raw = mcp_raw(&resp);
    assert!(resp["result"]["isError"] == true || raw.contains("400") || raw.contains("error"), "malformed surfaces through MCP: {resp}");
    let _ = child.kill();
}

#[test]
fn timeline_key_project_smuggling_stripped() {
    let (server, _dir) = boot();
    // A smuggled project field never widens visibility: beta rows stay invisible.
    let (st, body) = post(&server.rest, "/v1/memory/timeline", "key-alpha", json!({
        "subject": "Alice", "as_of": "2025-03-01", "project": "beta", "key": "key-beta"
    }));
    assert_eq!(st, 200, "{body}");
    let entries = body["entries"].as_array().unwrap();
    assert!(!entries.iter().any(|e| e["object"] == "Rome"), "smuggled project never widens visibility");
    assert!(entries.iter().any(|e| e["object"] == "Berlin"), "alpha rows still visible");
    // Same through MCP: tool arguments never carry key/project at all.
    let (mut child, mut stdin, mut lines) = mcp_session(&server.rest, "key-alpha");
    let resp = mcp_call(&mut stdin, &mut lines, 1, "memory_timeline", json!({"subject": "Alice", "as_of": "2025-03-01", "project": "beta"}));
    let raw = mcp_raw(&resp);
    let parsed: Value = serde_json::from_str(&raw).unwrap_or(json!({}));
    let entries = parsed["entries"].as_array().cloned().unwrap_or_default();
    assert!(!entries.iter().any(|e| e["object"] == "Rome"), "MCP smuggle stripped: {raw}");
    let _ = child.kill();
}

// -------------------------------------------------------------------
// diff: end-to-end REST + MCP parity, validation, openability invariant
// -------------------------------------------------------------------

#[test]
fn diff_rest_mcp_raw_byte_parity_and_supersession_transition() {
    let (server, _dir) = boot();
    let req = json!({"since": "2025-01-15", "until": "2025-03-01"});
    let (st, raw) = post_raw(&server.rest, "/v1/memory/diff", "key-alpha", req.clone());
    assert_eq!(st, 200, "{raw}");
    let (mut child, mut stdin, mut lines) = mcp_session(&server.rest, "key-alpha");
    let resp = mcp_call(&mut stdin, &mut lines, 1, "memory_diff", json!({"since": "2025-01-15", "until": "2025-03-01"}));
    assert_eq!(mcp_raw(&resp), raw, "raw-byte REST=MCP parity");
    let _ = child.kill();

    let body: Value = serde_json::from_str(&raw).unwrap();
    assert_eq!(body["status"], "ok");
    // The Paris→Berlin supersession is exactly one updated transition.
    let updated = body["updated"].as_array().unwrap();
    assert_eq!(updated.len(), 1, "{body}");
    let t = &updated[0];
    assert_eq!(t["before"][0]["object"], "Paris");
    assert_eq!(t["after"][0]["object"], "Berlin");
    // since == until is empty.
    let (st, empty) = post(&server.rest, "/v1/memory/diff", "key-alpha", json!({"since": "2025-03-01", "until": "2025-03-01"}));
    assert_eq!(st, 200);
    assert_eq!(empty["total_changes"], 0);
    assert_eq!(empty["truncated"], false);
    // Foreign rows never leak into diffs.
    assert!(!raw.contains("Rome"), "foreign project invisible in diffs");
}

#[test]
fn diff_validation_and_citation_openability() {
    let (server, _dir) = boot();
    // since > until.
    let (st, _) = post(&server.rest, "/v1/memory/diff", "key-alpha", json!({"since": "2025-03-01", "until": "2025-01-01"}));
    assert_eq!(st, 400);
    // Malformed dates.
    let (st, _) = post(&server.rest, "/v1/memory/diff", "key-alpha", json!({"since": "not-a-date"}));
    assert_eq!(st, 400);
    let (st, _) = post(&server.rest, "/v1/memory/diff", "key-alpha", json!({"since": "2025-02-31"}));
    assert_eq!(st, 400, "invalid calendar date rejected");
    // limit bounds.
    let (st, _) = post(&server.rest, "/v1/memory/diff", "key-alpha", json!({"since": "2025-01-01", "limit": 0}));
    assert_eq!(st, 400);
    // Every citation in a diff response opens via REST.
    let (st, body) = post(&server.rest, "/v1/memory/diff", "key-alpha", json!({"since": "2025-01-15", "until": "2025-03-01"}));
    assert_eq!(st, 200);
    let mut tokens: Vec<String> = Vec::new();
    let mut collect = |facts: &Value| {
        for f in facts.as_array().unwrap_or(&vec![]) {
            for c in f["citations"].as_array().unwrap_or(&vec![]) {
                let t = c.as_str().unwrap().to_string();
                if !tokens.contains(&t) {
                    tokens.push(t);
                }
            }
        }
    };
    for tr in body["updated"].as_array().unwrap() {
        collect(&tr["before"]);
        collect(&tr["after"]);
    }
    collect(&body["added"]);
    collect(&body["removed"]);
    assert!(!tokens.is_empty());
    for token in &tokens {
        let (st, detail) = get(&server.rest, &format!("/v1/citations/{token}"), "key-alpha");
        assert_eq!(st, 200, "every diff citation opens: {token}: {detail}");
    }
}

// -------------------------------------------------------------------
// recall: composition contract
// -------------------------------------------------------------------

#[test]
fn recall_composition_end_to_end() {
    let (server, _dir) = boot();
    let (st, body) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01", "include_execution_trace": true
    }));
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["status"], "ok");
    assert!(!body["passages"].as_array().unwrap().is_empty(), "passages present");
    assert!(body.get("completeness").is_some(), "completeness attached by default: {body}");
    assert!(body.get("execution").is_some(), "trace attached when requested");
    // Execution trace is gated on the flag: omitted or explicit false must
    // never leak the pipeline's internal trace even though adaptive mode
    // populates it unconditionally for /v1/search compatibility.
    let (st_omit, body_omit) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01"
    }));
    assert_eq!(st_omit, 200, "{body_omit}");
    assert!(body_omit.get("execution").is_none(), "no trace when omitted: {body_omit}");
    let (st_false, body_false) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01", "include_execution_trace": false
    }));
    assert_eq!(st_false, 200, "{body_false}");
    assert!(body_false.get("execution").is_none(), "no trace when false: {body_false}");
    // MCP parity.
    let (st2, raw) = post_raw(&server.rest, "/v1/memory/recall", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01"
    }));
    assert_eq!(st2, 200);
    let (mut child, mut stdin, mut lines) = mcp_session(&server.rest, "key-alpha");
    let resp = mcp_call(&mut stdin, &mut lines, 1, "memory_recall", json!({"query": "Where does Alice live?", "as_of": "2025-03-01"}));
    assert_eq!(mcp_raw(&resp), raw, "recall raw-byte REST=MCP parity");
    let _ = child.kill();
}

#[test]
fn recall_profile_evidence_gap_dedup() {
    let (server, _dir) = boot();
    // With the profile enabled, any citations already inside passages must
    // not drive duplicated profile content — the evidence-gap composition.
    let (st, body) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({
        "query": "Where did Alice move in February, and what does Alice enjoy?", "as_of": "2025-03-01", "include_profile": true, "top_k": 1
    }));
    assert_eq!(st, 200, "{body}");
    let passage_citations: std::collections::HashSet<String> = body["passages"].as_array()
        .map(|pp| pp.iter().filter_map(|p| p["citation"].as_str().map(str::to_string)).collect())
        .unwrap_or_default();
    let profile = body.get("profile").unwrap_or_else(|| panic!("query attaches an evidence-gap profile: {body}"));
    // Any fact the profile carries must be backed by evidence BEYOND the
    // shipped passages — inspect the real EntityProfile schema
    // (entity_profiles[].categories[].items[].citations), never a
    // non-existent facts array.
    let mut profile_citations: Vec<String> = Vec::new();
    let mut profile_items: Vec<(String, String)> = Vec::new();
    let entities = profile["entity_profiles"].as_array().expect("entity profile array");
    for ent in entities {
        for cat in ent["categories"].as_array().expect("profile categories") {
            for item in cat["items"].as_array().expect("category items") {
                profile_items.push((
                    item["predicate"].as_str().unwrap_or_default().to_string(),
                    item["object"].as_str().unwrap_or_default().to_string(),
                ));
                for c in item["citations"].as_array().unwrap_or(&vec![]) {
                    if let Some(t) = c.as_str() {
                        profile_citations.push(t.to_string());
                    }
                }
            }
        }
    }
    assert!(!profile_citations.is_empty(), "the profile genuinely attaches net-new evidence: {body}");
    for pc in &profile_citations {
        assert!(!passage_citations.contains(pc), "profile evidence is the gap, never a passage duplicate: {pc}");
    }
    assert!(body["passages"].as_array().unwrap().iter().any(|p| p["revision"] == "r-berlin"),
        "the active residence fact is passage-covered in this query: {}", body["passages"]);
    assert!(!profile_items.iter().any(|(predicate, object)| predicate == "lives_in" && object == "Berlin"),
        "the passage-covered residence fact is absent from the evidence-gap profile: {profile_items:?}");
    // include_profile false: the section is omitted entirely.
    let (st, body) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01", "include_profile": false
    }));
    assert_eq!(st, 200);
    assert!(body.get("profile").is_none(), "profile omitted when disabled");
}

#[test]
fn recall_aggregations_opt_in_and_validation() {
    let (server, _dir) = boot();
    // Default: no aggregations key.
    let (st, body) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01"
    }));
    assert_eq!(st, 200);
    assert!(body.get("aggregations").is_none(), "aggregations opt-in only");
    // Opt-in.
    let (st, body) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01", "include_aggregations": true
    }));
    assert_eq!(st, 200);
    assert!(body.get("aggregations").is_some(), "aggregations attach when requested: {body}");
    // Validation: empty query, bad top_k, max_tier without adaptive, budget.
    let (st, _) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({"query": "  "}));
    assert_eq!(st, 400);
    let (st, _) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({"query": "x", "top_k": 25}));
    assert_eq!(st, 400);
    let (st, _) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({"query": "x", "top_k": 0}));
    assert_eq!(st, 400);
    let (st, _) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({"query": "x", "adaptive": false, "max_tier": "L2"}));
    assert_eq!(st, 400);
    let (st, _) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({"query": "x", "profile_token_budget": 40000}));
    assert_eq!(st, 400);
    let (st, _) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({"query": "x", "as_of": "2025-02-29"}));
    assert_eq!(st, 400, "2025 is not a leap year");
}

#[test]
fn legacy_search_default_byte_identical() {
    let (server, _dir) = boot();
    // /v1/search remains the unchanged legacy pipeline: adaptive defaults
    // false, no completeness key, response shape untouched by the recall
    // composition existing at all.
    let (st, body) = post(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01", "top_k": 3
    }));
    assert_eq!(st, 200, "{body}");
    assert!(body.get("completeness").is_none(), "no certificate by default");
    assert!(body.get("execution").is_none(), "no trace by default");
    assert!(body.get("passages").is_some(), "legacy shape intact");
    // Deterministic repeat: byte-identical across identical requests.
    let (_, raw1) = post_raw(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01", "top_k": 3
    }));
    let (_, raw2) = post_raw(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01", "top_k": 3
    }));
    assert_eq!(raw1, raw2, "deterministic byte-identical legacy serving");
}

// -------------------------------------------------------------------
// mem-capture CLI smoke
// -------------------------------------------------------------------

fn run_capture(args: &[&str], rest: &str) -> (i32, String, String) {
    let out = Command::new(sibling_binary("mem-capture"))
        .args(args)
        .env("MEM_REST_URL", rest)
        .env("MEM_API_KEY", "key-alpha")
        .output()
        .expect("spawn mem-capture");
    (
        out.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&out.stdout).to_string(),
        String::from_utf8_lossy(&out.stderr).to_string(),
    )
}

#[test]
fn mem_capture_cli_smoke() {
    let (server, _dir) = boot();
    // recall: exit 0, valid JSON matching the REST response.
    let (code, stdout, stderr) = run_capture(&["recall", "--query", "Where does Alice live?", "--as-of", "2025-03-01"], &server.rest);
    assert_eq!(code, 0, "recall exit 0: {stderr}");
    let cli_json: Value = serde_json::from_str(stdout.trim()).expect("valid JSON on stdout");
    let (_, rest_body) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({"query": "Where does Alice live?", "as_of": "2025-03-01"}));
    assert_eq!(cli_json, rest_body, "CLI prints exactly the REST response");
    // timeline.
    let (code, stdout, stderr) = run_capture(&["timeline", "--subject", "Alice", "--as-of", "2025-03-01"], &server.rest);
    assert_eq!(code, 0, "timeline exit 0: {stderr}");
    let cli_json: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert!(cli_json["entries"].as_array().unwrap().len() >= 3);
    // diff.
    let (code, stdout, stderr) = run_capture(&["diff", "--since", "2025-01-15", "--until", "2025-03-01"], &server.rest);
    assert_eq!(code, 0, "diff exit 0: {stderr}");
    let cli_json: Value = serde_json::from_str(stdout.trim()).unwrap();
    assert_eq!(cli_json["updated"].as_array().unwrap().len(), 1);
    // Unknown flag: exit 2.
    let (code, _, _) = run_capture(&["recall", "--query", "x", "--bogus-flag", "y"], &server.rest);
    assert_eq!(code, 2, "unknown flag is exit 2");
    // Missing required arg: exit 2.
    let (code, _, _) = run_capture(&["timeline"], &server.rest);
    assert_eq!(code, 2, "missing --subject is exit 2");
    let (code, _, _) = run_capture(&["diff"], &server.rest);
    assert_eq!(code, 2, "missing --since is exit 2");
}

// -------------------------------------------------------------------
// R2/R7: recall shares the search pipeline's effective scope across
// all sections, with whitespace normalization
// -------------------------------------------------------------------

fn boot_grace() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("m4d-grace.db");
    let mut store = Store::open(&db).unwrap();
    imp(&mut store, "r-grace-prod", "grace-prod-notes", "alpha", "Grace logged 8 hours of rehearsal in the production ledger.");
    imp(&mut store, "r-grace-stage", "grace-stage-notes", "alpha", "Grace logged 45 hours of rehearsal in the staging ledger.");
    store.rebuild_index().unwrap();
    drop(store);
    let policy = policy_file(dir.path());
    let server = spawn(&db, &policy);
    for (rev, key_n, object, scope, needle) in [
        ("r-grace-prod", "k-grace-prod", "8 hours", "production", "Grace logged 8 hours"),
        ("r-grace-stage", "k-grace-stage", "45 hours", "staging", "Grace logged 45 hours"),
    ] {
        let (pid, text) = revision_passage(&server.rest, rev);
        let mut spec = lives_spec(key_n, object, "2025-01-01", vec![support_json(&pid, &text, needle)]);
        spec["subject"] = json!("Grace");
        spec["subject_aliases"] = json!([]);
        spec["predicate"] = json!("logged_hours");
        spec["scope"] = json!(scope);
        spec["fact_semantics"] = json!("state");
        let (st, body) = write_fact(&server.rest, "key-alpha", spec);
        assert_eq!(st, 200, "{body}");
    }
    (server, dir)
}

#[test]
fn recall_inferred_scope_shared_across_sections() {
    let (server, _dir) = boot_grace();
    // No explicit scope: the query itself names production, so the pipeline
    // derives a production-scoped read — and the profile/aggregation
    // sections must share exactly that scope, never fall back to broad.
    let (st, body) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({
        "query": "How many hours has Grace logged in production?",
        "as_of": "2025-03-01", "include_profile": true, "include_aggregations": true
    }));
    assert_eq!(st, 200, "{body}");
    let profile_str = serde_json::to_string(&body["profile"]).unwrap();
    let agg_str = serde_json::to_string(&body["aggregations"]).unwrap();
    assert!(!profile_str.contains("45 hours"), "staging fact invisible in scoped profile: {profile_str}");
    assert!(!agg_str.contains("45 hours"), "staging fact invisible in scoped aggregations: {agg_str}");
    // Control: the production fact does surface in the composition.
    assert!(profile_str.contains("8 hours") || agg_str.contains("8 hours") || serde_json::to_string(&body["passages"]).unwrap().contains("8 hours"),
        "production evidence present: profile={profile_str} agg={agg_str}");
}

#[test]
fn recall_scope_whitespace_normalization() {
    let (server, _dir) = boot_grace();
    let req = |scope: &str| json!({
        "query": "How many hours has Grace logged?", "as_of": "2025-03-01",
        "scope": scope, "include_profile": true, "include_aggregations": true
    });
    let (st1, body1) = post(&server.rest, "/v1/memory/recall", "key-alpha", req("production"));
    assert_eq!(st1, 200, "{body1}");
    let (st2, body2) = post(&server.rest, "/v1/memory/recall", "key-alpha", req(" production "));
    assert_eq!(st2, 200, "{body2}");
    assert_eq!(body1["passages"], body2["passages"], "passages identical under whitespace padding");
    assert_eq!(body1["profile"], body2["profile"], "profile identical under whitespace padding");
    assert_eq!(body1["aggregations"], body2["aggregations"], "aggregations identical under whitespace padding");
}

// -------------------------------------------------------------------
// R3: adaptive search echoes the requested historical as_of
// -------------------------------------------------------------------

#[test]
fn adaptive_historical_effective_time() {
    let (server, _dir) = boot();
    let (st, body) = post(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01", "adaptive": true, "top_k": 3
    }));
    assert_eq!(st, 200, "{body}");
    assert_eq!(body["effective_time"], "2025-03-01", "adaptive search echoes as_of, never wall-clock now: {body}");
    let (st2, body2) = post(&server.rest, "/v1/memory/recall", "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2025-03-01", "include_profile": true
    }));
    assert_eq!(st2, 200, "{body2}");
    assert_eq!(body2["effective_time"], "2025-03-01", "recall echoes as_of: {body2}");
    if body2.get("profile").is_some() && !body2["profile"].is_null() {
        assert_eq!(body2["profile"]["effective_time"], "2025-03-01", "profile section shares the same effective time");
    }
}
