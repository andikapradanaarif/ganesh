//! HTTP contract tests for M4-A packed entity profiles: additive request
//! validation, backward-compatible unpacked responses, pre-SQL gating and
//! oracle-free subtractive exclusions.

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

fn entry(revision: &str, project: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: "pack-article".into(), title: "Pack article".into(), pageid: 0,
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

fn support_json(passage_id: &str, text: &str, needle: &str) -> Value {
    let start = text.find(needle).unwrap();
    let end = start + needle.len();
    json!({"passage_id": passage_id, "span_start": start, "span_end": end,
        "span_digest": sha256_span_prefix(&text.as_bytes()[start..end])})
}

/// Import the evidence passages pre-boot; facts are written through the real
/// authenticated HTTP write path post-boot.
fn seed(db: &std::path::Path) {
    let alpha_text = "Alice lives in Paris.\nAlice went camping in the woods.\nAlice resides at an apartment in the 7th arrondissement.";
    let beta_text = "Alice keeps her beta ledger in Zurich.";
    let mut store = Store::open(db).unwrap();
    let alpha_split = "Alice lives in Paris.\n\nAlice went camping in the woods.\n\nAlice resides at an apartment in the 7th arrondissement.";
    for (rev, project, text) in [("pack-alpha-r1", "alpha", alpha_text), ("pack-alpha-r2", "alpha", alpha_split), ("pack-beta-r1", "beta", beta_text)] {
        let mut e = entry(rev, project);
        e.sha256 = sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).unwrap();
    }
    store.rebuild_index().unwrap();
    drop(store);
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

/// Write one grounded fact through the real write API, resolving its support
/// passage through the revision endpoint.
fn write_fact(rest: &str, key: &str, revision: &str, spec: Value) {
    let (status, detail) = get(rest, &format!("/v1/revisions/{revision}"), key);
    assert_eq!(status, 200, "{detail}");
    let passages = detail["passages"].as_array().unwrap();
    let needle = spec["needle"].as_str().unwrap().to_string();
    let (pid, ptext) = passages.iter()
        .map(|p| (p["passage_id"].as_str().unwrap().to_string(), p["text"].as_str().unwrap().to_string()))
        .find(|(_, t)| t.contains(&needle))
        .unwrap_or_else(|| panic!("needle {needle:?} not in any passage of {revision}"));
    let mut body = spec.clone();
    body.as_object_mut().unwrap().remove("needle");
    body["supports"] = json!([support_json(&pid, &ptext, &needle)]);
    let (status, receipt) = post(rest, "/v1/facts", key, body);
    assert_eq!(status, 200, "fact write failed: {receipt}");
    assert!(matches!(receipt["status"].as_str().unwrap_or(""), "inserted" | "already_present"), "{receipt}");
}

/// The three-fact fixture: alpha carries a query-relevant residence fact and
/// an unrelated trivia fact; beta carries a PRIVATE fact key-alpha can never
/// legitimately see.
fn seed_facts(rest: &str) {
    write_fact(rest, "key-alpha", "pack-alpha-r1", json!({
        "idempotency_key": "pack-live", "project": "alpha", "subject": "Alice", "predicate": "lives_in",
        "object_text": "Paris", "slot_cardinality": "single", "valid_from": "2026-01-01",
        "needle": "Alice lives in Paris",
    }));
    write_fact(rest, "key-alpha", "pack-alpha-r1", json!({
        "idempotency_key": "pack-trivia", "project": "alpha", "subject": "Alice", "predicate": "went_camping",
        "object_text": "camping in the woods", "slot_cardinality": "multi", "valid_from": "2026-01-01",
        "needle": "Alice went camping in the woods",
    }));
    write_fact(rest, "key-beta", "pack-beta-r1", json!({
        "idempotency_key": "pack-beta-live", "project": "beta", "subject": "Alice", "predicate": "keeps_ledger_in",
        "object_text": "Zurich beta ledger", "slot_cardinality": "single", "valid_from": "2026-01-01",
        "needle": "Alice keeps her beta ledger in Zurich",
    }));
}

fn boot() -> (Server, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("facts.db");
    seed(&db);
    let policy = dir.path().join("policy.json");
    std::fs::write(&policy, json!({"keys":{
        "key-alpha":{"installation":"alpha-owner","projects":["alpha"],"owner":true},
        "key-beta":{"installation":"beta-owner","projects":["beta"],"owner":true}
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

fn profile(rest: &str, key: &str, body: Value) -> (u16, Value) {
    post(rest, "/v1/facts/profile", key, body)
}

#[test]
fn unpacked_profile_is_backward_compatible_no_packing_key() {
    let (server, _dir) = boot();
    seed_facts(&server.rest);
    let (status, body) = profile(&server.rest, "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2026-01-15",
    }));
    assert_eq!(status, 200, "{body}");
    assert!(body.get("packing").is_none(), "legacy callers see zero wire change: {body}");
    assert_eq!(body["status"], "ok");
    // The legacy response is unfiltered: trivia and residence both appear.
    let objects: Vec<&str> = body["entity_profiles"].as_array().unwrap().iter()
        .flat_map(|p| p["categories"].as_array().unwrap().iter())
        .flat_map(|c| c["items"].as_array().unwrap().iter())
        .map(|i| i["object"].as_str().unwrap()).collect();
    assert!(objects.iter().any(|o| o.contains("Paris")), "{objects:?}");
    assert!(objects.iter().any(|o| o.contains("camping")), "legacy keeps unfiltered items: {objects:?}");
}

#[test]
fn packing_validation_rejects_out_of_range_inputs() {
    let (server, _dir) = boot();
    seed_facts(&server.rest);
    for (body, why) in [
        (json!({"query": "q", "token_budget": 32769}), "budget above the cap"),
        (json!({"query": "q", "min_relevance": -0.5}), "negative relevance floor"),
        (json!({"query": "q", "exclude_fact_ids": vec!["x"; 513]}), "oversized fact exclusion list"),
        (json!({"query": "q", "exclude_citations": vec!["x"; 513]}), "oversized citation exclusion list"),
    ] {
        let (status, body) = profile(&server.rest, "key-alpha", body);
        assert_eq!(status, 400, "{why}: {body}");
    }
    // Boundary values are accepted.
    let (status, body) = profile(&server.rest, "key-alpha", json!({
        "query": "Where does Alice live?", "token_budget": 32768, "min_relevance": 0.0,
        "exclude_fact_ids": vec!["x"; 512], "exclude_citations": vec!["x"; 512],
    }));
    assert_eq!(status, 200, "boundary values valid: {body}");
}

#[test]
fn intent_gate_and_zero_budget_shortcircuit_without_entities() {
    let (server, _dir) = boot();
    seed_facts(&server.rest);
    // Single-hop queries are structurally profile-free: the intent gate
    // fires before any store work.
    let (status, body) = profile(&server.rest, "key-alpha", json!({
        "query": "Where does Alice live?", "intent_gate": true,
    }));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["status"], "insufficient_context");
    assert_eq!(body["entity_profiles"].as_array().unwrap().len(), 0);
    assert_eq!(body["packing"]["gate_decision"], "gated_out_intent");
    assert_eq!(body["packing"]["candidates_total"], 0, "pre-SQL: no candidate assembly");
    // Zero budget is a deterministic empty pack.
    let (status, body) = profile(&server.rest, "key-alpha", json!({
        "query": "Which cities has Alice lived in?", "token_budget": 0,
    }));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["packing"]["gate_decision"], "gated_out_budget");
    // The same single-hop query WITHOUT the gate attaches normally.
    let (status, body) = profile(&server.rest, "key-alpha", json!({
        "query": "Where does Alice live?",
    }));
    assert_eq!(status, 200);
    assert_eq!(body["status"], "ok", "{body}");
}

#[test]
fn packed_profile_filters_trivia_and_reports_counters() {
    let (server, _dir) = boot();
    seed_facts(&server.rest);
    // List/count intent passes the intent gate; relevance floor drops the
    // camping trivia; budget bounds the envelope; counters explain it all.
    let (status, body) = profile(&server.rest, "key-alpha", json!({
        "query": "Which cities has Alice lived in?", "as_of": "2026-01-15",
        "token_budget": 600, "intent_gate": true, "evidence_gap_only": true,
    }));
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["packing"]["gate_decision"], "attached", "{body}");
    let objects: Vec<&str> = body["entity_profiles"].as_array().unwrap().iter()
        .flat_map(|p| p["categories"].as_array().unwrap().iter())
        .flat_map(|c| c["items"].as_array().unwrap().iter())
        .map(|i| i["object"].as_str().unwrap()).collect();
    assert!(objects.iter().any(|o| o.contains("Paris")), "{objects:?}");
    assert!(!objects.iter().any(|o| o.contains("camping")), "trivia dropped: {objects:?}");
    assert!(body["packing"]["estimated_tokens"].as_u64().unwrap() <= 600);
    // The beta fact never appears for key-alpha.
    assert!(!objects.iter().any(|o| o.contains("Zurich")), "cross-project isolation: {objects:?}");
}

#[test]
fn dense_paraphrase_rescue_and_trivia_drop_under_real_embedder() {
    // Spawned servers run workspace-rooted, so the REAL bge-small embedder
    // drives these assertions wherever the gitignored weights exist (local
    // verification, REQUIRE-mode runs); artifact-absent environments (CI)
    // exercise the honest lexical-only degradation of the same floor:
    // - positive control: zero-lexical-overlap paraphrase "resides at
    //   apartment in the 7th arrondissement" vs query "live" — dense 4.58 —
    //   is rescued by the dense floor when the embedder is active;
    // - negative control: same-entity trivia — dense 3.2-4.0 — must drop
    //   in both modes.
    let (server, _dir) = boot();
    seed_facts(&server.rest);
    write_fact(&server.rest, "key-alpha", "pack-alpha-r1", json!({
        "idempotency_key": "pack-apt", "project": "alpha", "subject": "Alice", "predicate": "resides_at",
        "object_text": "apartment in the 7th arrondissement", "slot_cardinality": "single", "valid_from": "2026-01-01",
        "needle": "Alice resides at an apartment in the 7th arrondissement",
    }));
    let (status, body) = profile(&server.rest, "key-alpha", json!({
        "query": "Where does Alice live?", "as_of": "2026-01-15",
        "token_budget": 600, "evidence_gap_only": true,
    }));
    assert_eq!(status, 200, "{body}");
    let objects: Vec<&str> = body["entity_profiles"].as_array().unwrap().iter()
        .flat_map(|p| p["categories"].as_array().unwrap().iter())
        .flat_map(|c| c["items"].as_array().unwrap().iter())
        .map(|i| i["object"].as_str().unwrap()).collect();
    // The dense rescue is only exercisable when the ONNX weights exist:
    // they are gitignored, so CI runs lexical-only and the zero-lexical
    // paraphrase honestly drops — the trivia floor holds in both modes.
    // Deriving the expectation from artifact presence mirrors the server's
    // own resolution exactly (security_http.rs uses the same convention).
    let model_dir = mem_brand::env_var("EMBEDDER_MODEL_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| workspace_root().join("fixtures/embedder-model"));
    let artifacts_present = model_dir.join("model-int8.onnx").exists();
    if artifacts_present {
        assert!(objects.iter().any(|o| o.contains("arrondissement")), "zero-lexical paraphrase rescued by dense floor: {objects:?}");
    } else {
        assert!(!objects.iter().any(|o| o.contains("arrondissement")), "lexical-only degradation: zero-overlap paraphrase cannot be rescued without dense: {objects:?}");
    }
    assert!(!objects.iter().any(|o| o.contains("camping")), "same-entity trivia dropped: {objects:?}");
}

#[test]
fn exclusion_filters_are_oracle_free_for_foreign_ids() {
    let (server, _dir) = boot();
    seed_facts(&server.rest);
    // key-alpha excludes the REAL private beta fact id vs random strings:
    // both must produce byte-identical responses — the beta fact is outside
    // the authorized candidate set, so both exclusions match nothing.
    let foreign = profile(&server.rest, "key-alpha", json!({
        "query": "Which cities has Alice lived in?", "as_of": "2026-01-15",
        "token_budget": 600, "evidence_gap_only": true,
        "exclude_fact_ids": ["pack-beta-live"], "exclude_citations": ["deadbeefdeadbeefdeadbeef"],
    })).1;
    let random = profile(&server.rest, "key-alpha", json!({
        "query": "Which cities has Alice lived in?", "as_of": "2026-01-15",
        "token_budget": 600, "evidence_gap_only": true,
        "exclude_fact_ids": ["random-nonexistent-fact"], "exclude_citations": ["0123456789abcdef01234567"],
    })).1;
    assert_eq!(
        serde_json::to_string(&foreign).unwrap(),
        serde_json::to_string(&random).unwrap(),
        "foreign and random exclusions must be indistinguishable — zero existence oracle"
    );
    // Self-exclusion control: excluding the caller's OWN visible fact DOES
    // subtract it, proving the filter is real and not just inert. The client
    // learns the durable fact_id from an earlier response — exactly the
    // production flow.
    let prior = profile(&server.rest, "key-alpha", json!({
        "query": "Which cities has Alice lived in?", "as_of": "2026-01-15",
    })).1;
    let own_fact_id = prior["entity_profiles"].as_array().unwrap().iter()
        .flat_map(|p| p["categories"].as_array().unwrap().iter())
        .flat_map(|c| c["items"].as_array().unwrap().iter())
        .find(|i| i["object"].as_str().unwrap_or("").contains("Paris"))
        .map(|i| i["fact_id"].as_str().unwrap().to_string())
        .expect("visible Paris fact in prior response");
    let own = profile(&server.rest, "key-alpha", json!({
        "query": "Which cities has Alice lived in?", "as_of": "2026-01-15",
        "token_budget": 600, "evidence_gap_only": true,
        "exclude_fact_ids": [own_fact_id],
    })).1;
    assert_ne!(
        serde_json::to_string(&own).unwrap(),
        serde_json::to_string(&random).unwrap(),
        "excluding a visible own fact must change the outcome"
    );
    assert_eq!(own["packing"]["dropped_by_fact_dedup"], 1);
}

/// I1 end-to-end reproduction through the real HTTP path: a short covered
/// sibling plus a long net-new item on a list query with evidence-gap gating.
/// Costs are measured through the endpoint itself so the ladder is exact for
/// this fixture's serialization, then the semantic ladder is asserted:
/// below the net-new fit (but above the covered fit) the profile MUST gate
/// out budget — never attaching covered-only content.
#[test]
fn evidence_gap_never_attaches_covered_only_profiles_http() {
    let (server, _dir) = boot();
    let long_berlin = "Berlin and an extensive recounting of everything that happened during the long winter visit including museums galleries walks along the river cafes theaters bookshops markets train rides across the sprawling districts and endless conversations about architecture history music and the shifting weather over several unforgettable months";
    write_fact(&server.rest, "key-alpha", "pack-alpha-r2", json!({
        "idempotency_key": "i1-paris", "project": "alpha", "subject": "Alice", "predicate": "visited",
        "object_text": "Paris", "slot_cardinality": "multi", "valid_from": "2026-01-01",
        "needle": "Alice lives in Paris",
    }));
    write_fact(&server.rest, "key-alpha", "pack-alpha-r2", json!({
        "idempotency_key": "i1-berlin", "project": "alpha", "subject": "Alice", "predicate": "visited",
        "object_text": long_berlin, "slot_cardinality": "multi", "valid_from": "2026-01-02",
        "needle": "Alice resides at an apartment in the 7th arrondissement",
    }));
    let query = "Which cities has Alice visited?";
    let profile_at = |budget: usize, exclude_facts: &[&str], exclude_cites: &[&str]| -> Value {
        let (status, body) = profile(&server.rest, "key-alpha", json!({
            "query": query, "as_of": "2026-01-15", "token_budget": budget,
            "evidence_gap_only": true, "min_relevance": 0.0,
            "exclude_fact_ids": exclude_facts, "exclude_citations": exclude_cites,
        }));
        assert_eq!(status, 200, "{body}");
        body
    };
    // Measure exact in-envelope costs through the endpoint itself.
    let both = profile_at(32_768, &[], &[]);
    let paris_citation = both["entity_profiles"].as_array().unwrap().iter()
        .flat_map(|p| p["categories"].as_array().unwrap().iter())
        .flat_map(|c| c["items"].as_array().unwrap().iter())
        .find(|i| i["object"].as_str() == Some("Paris"))
        .and_then(|i| i["citations"].as_array().unwrap().first().and_then(Value::as_str))
        .expect("paris item citation")
        .to_string();
    let fact_ids: Vec<String> = both["entity_profiles"].as_array().unwrap().iter()
        .flat_map(|p| p["categories"].as_array().unwrap().iter())
        .flat_map(|c| c["items"].as_array().unwrap().iter())
        .filter_map(|i| i["fact_id"].as_str().map(str::to_string))
        .collect();
    assert_eq!(fact_ids.len(), 2, "{fact_ids:?}");
    let berlin_only = profile_at(32_768, &[&fact_ids[0]], &[]);
    let b = berlin_only["packing"]["estimated_tokens"].as_u64().unwrap() as usize;
    let paris_only = profile_at(32_768, &[&fact_ids[1]], &[]);
    let p_cost = paris_only["packing"]["estimated_tokens"].as_u64().unwrap() as usize;
    assert!(p_cost < b, "fixture calibration: covered paris {p_cost} must cost less than net-new berlin {b}");

    // Danger zone: [p_cost, b) — covered Paris WOULD fit, net-new Berlin does
    // not. Control first: with the berlin fact excluded outright, Paris
    // attaches at the tight budget, proving the zone is real.
    let tight = b - 1;
    assert!(tight >= p_cost, "tight budget must admit the covered item");
    let control = profile_at(tight, &[&fact_ids[1]], &[]);
    assert_eq!(control["packing"]["gate_decision"], "attached", "control: covered item fits the tight budget: {control}");

    // The I1 assertions: with evidence-gap gating and the paris citation
    // covered, the same tight budget must gate out — never attach.
    let gated = profile_at(tight, &[], &[&paris_citation]);
    let gp = &gated["packing"];
    assert_eq!(gated["status"], "insufficient_context", "{gated}");
    assert_eq!(gp["gate_decision"], "gated_out_budget", "{gp}");
    assert_eq!(gp["items_kept"], 0, "{gp}");
    assert_eq!(gp["net_new_items_kept"], 0, "{gp}");
    assert!(gated["entity_profiles"].as_array().unwrap().is_empty(), "{gated}");
    assert_eq!(gp["estimated_tokens"], 0, "{gp}");
    let conserved = gp["candidates_total"].as_u64().unwrap()
        == gp["items_kept"].as_u64().unwrap()
            + gp["dropped_by_fact_dedup"].as_u64().unwrap()
            + gp["dropped_by_duplicate_fact"].as_u64().unwrap()
            + gp["dropped_by_relevance"].as_u64().unwrap()
            + gp["dropped_by_passage_overlap"].as_u64().unwrap()
            + gp["dropped_by_entity_cap"].as_u64().unwrap()
            + gp["dropped_by_budget"].as_u64().unwrap();
    assert!(conserved, "counter conservation on the wire: {gp}");

    // Mid budget: net-new Berlin fits — attached with net-new evidence.
    let mid = profile_at(b, &[], &[&paris_citation]);
    assert_eq!(mid["packing"]["gate_decision"], "attached", "{mid}");
    assert_eq!(mid["packing"]["net_new_items_kept"], 1, "{mid}");
    // Wide budget: the covered sibling joins the complete list.
    let wide = profile_at(32_768, &[], &[&paris_citation]);
    assert_eq!(wide["packing"]["items_kept"], 2, "{wide}");
    assert_eq!(wide["packing"]["net_new_items_kept"], 1, "{wide}");
}

/// I3 live parity: malformed packing fields reach REST validation through
/// the MCP bridge instead of being silently dropped — the MCP tool error
/// carries the same rejection status the direct REST call returns.
#[test]
fn mcp_forwards_malformed_packing_fields_to_rest_validation() {
    let (server, _dir) = boot();
    seed_facts(&server.rest);
    let malformed = [
        json!({"query": "Which cities has Alice lived in?", "token_budget": -1}),
        json!({"query": "Which cities has Alice lived in?", "token_budget": 0.0}),
        json!({"query": "Which cities has Alice lived in?", "token_budget": "0"}),
        json!({"query": "Which cities has Alice lived in?", "exclude_fact_ids": "f1"}),
        json!({"query": "Which cities has Alice lived in?", "min_relevance": "bad"}),
    ];
    let (mut mcp, mut stdin, mut lines) = mcp_session(&server.rest, "key-alpha");
    for (i, args) in malformed.iter().enumerate() {
        // Direct REST: the same body must be rejected by validation.
        let (rest_status, _rest_body) = post(&server.rest, "/v1/facts/profile", "key-alpha", {
            let mut b = args.clone();
            b["as_of"] = json!("2026-01-15");
            b
        });
        assert!(rest_status >= 400, "REST must reject malformed input {}: status {rest_status}", args);
        // MCP: the bridge forwards the fields verbatim and surfaces the same
        // rejection as a tool error — never silently degrading into an
        // unbudgeted profile.
        let resp = mcp_call(&mut stdin, &mut lines, (i + 1) as u64, "get_entity_profile", args.clone());
        let content = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
        assert_eq!(resp["result"]["isError"], json!(true), "MCP must surface tool error for {args}: {resp}");
        assert!(
            content.contains(&rest_status.to_string()),
            "MCP error {content:?} must carry the REST rejection status {rest_status}"
        );
    }
    // key/project smuggling stays impossible even when well-formed input is
    // otherwise valid.
    let resp = mcp_call(&mut stdin, &mut lines, 99, "get_entity_profile", json!({
        "query": "Which cities has Alice lived in?", "as_of": "2026-01-15",
        "token_budget": 600, "key": "key-beta", "project": "beta",
    }));
    let text = resp["result"]["content"][0]["text"].as_str().unwrap_or("");
    assert!(!text.contains("Zurich"), "stripped project/key can never reach foreign rows: {text}");
    let _ = mcp.kill();
}
