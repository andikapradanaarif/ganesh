//! HTTP integration tests for the security & contract final-fix round:
//! bearer-key non-exposure across every response surface and the audit
//! record, ownership-keyed mutation authority on all four mutating owner
//! endpoints, selective revocation end-to-end, and the mandatory
//! optimistic-concurrency precondition on corrections.
//!
//! One shared server per test binary run: ONNX model load dominates spawn
//! cost, and every section below is order-independent against its own
//! seeded revisions.

use mem_core::citation::sha256_hex;
use mem_core::store::Store;
use mem_core::types::ManifestEntry;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("workspace root")
}

fn fixture_embedder_identity() -> Option<(usize, String)> {
    let dir = workspace_root().join("fixtures/embedder-model");
    if !dir.join("model-int8.onnx").is_file() {
        return None;
    }
    let instance = mem_core::embed::load_from_dir(dir.to_str()?)?;
    use mem_core::models::Embedder;
    Some((instance.dim(), instance.identity()))
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("mem-sectest-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).expect("tmpdir");
    dir
}

fn entry(revision: &str, article: &str, project: &str, audience: &str, claim_key: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(), title: format!("{article} title"), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 10, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
        author: "seed-author".into(), source_type: "rfc".into(), project: project.into(),
        scope: String::new(), authority: 1, supersedes: None,
        supersede_mode: String::new(), claim_key: claim_key.into(), audience: audience.into(), supports: vec![],
    }
}

fn imp(store: &mut Store, mut e: ManifestEntry, text: &str) {
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

struct Server {
    child: Child,
    rest: String,
}
impl Drop for Server {
    fn drop(&mut self) {
        self.child.kill().ok();
    }
}

fn spawn_server(db: &std::path::Path, policy: &std::path::Path) -> Server {
    let mut child = Command::new(env!("CARGO_BIN_EXE_mem-server"))
        .arg("--db").arg(db)
        .arg("--bind").arg("127.0.0.1:0")
        .arg("--policy").arg(policy)
        .current_dir(workspace_root())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn server");
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    stdout.read_line(&mut line).expect("server readiness line");
    let addr = line.trim().strip_prefix("listening ").expect("listening").to_string();
    Server { child, rest: format!("http://{addr}") }
}

fn post_key(rest: &str, path: &str, key: &str, body: Value) -> (u16, Value) {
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

fn get_key(rest: &str, path: &str, key: &str) -> (u16, Value) {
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

fn del_key(rest: &str, path: &str, key: &str) -> (u16, Value) {
    let mut req = ureq::delete(&format!("{rest}{path}"));
    if !key.is_empty() {
        req = req.set(mem_brand::AUTH_HEADER, key);
    }
    match req.call() {
        Ok(r) => (r.status(), r.into_json::<Value>().unwrap_or(json!({}))),
        Err(ureq::Error::Status(code, r)) => (code, r.into_json::<Value>().unwrap_or(json!({}))),
        Err(e) => (599, json!({"error": format!("{e}")})),
    }
}

/// Seed shape shared by all sections:
/// - alpha-shared-r1: alpha-owned, audience-shared with beta (beta reads, never owns)
/// - alpha-private-r1: alpha-owned, invisible to beta
/// - pub-r1: public project — visible to all, owned by nobody in this policy
/// - beta-r1: beta-owned
fn seed(db: &std::path::Path) {
    let mut store = Store::open(db).expect("open seed db");
    imp(&mut store, entry("alpha-shared-r1", "alpha-shared", "alpha", "beta", "sharedclaim"),
        "zebra quasar lantern the shared alpha beta deployment rule");
    imp(&mut store, entry("alpha-private-r1", "alpha-private", "alpha", "", ""),
        "nebula harpoon fixture the private alpha-only operations rule");
    imp(&mut store, entry("pub-r1", "pub-art", "public", "", ""),
        "cobalt ember spindle the public shared corpus reference fact");
    imp(&mut store, entry("beta-r1", "beta-art", "beta", "", ""),
        "copper willow anvil the beta private installation note");
    store.rebuild_index().expect("seed rebuild");
}

fn write_policy(dir: &std::path::Path) -> std::path::PathBuf {
    let policy = json!({
        "keys": {
            "key-alpha": { "installation": "laptop-a", "projects": ["alpha"], "owner": true },
            "key-multi": { "installation": "laptop-a", "projects": ["alpha", "beta"], "owner": true },
            "key-beta-owner": { "installation": "server-b", "projects": ["beta"], "owner": true },
            "key-beta": { "installation": "server-b", "projects": ["beta"] }
        }
    });
    let path = dir.join("policy.json");
    std::fs::write(&path, serde_json::to_string_pretty(&policy).unwrap()).expect("write policy");
    path
}

fn boot(tag: &str) -> (Server, std::path::PathBuf) {
    let dir = tmpdir(tag);
    let db = dir.join("test.db");
    seed(&db);
    let policy = write_policy(&dir);
    (spawn_server(&db, &policy), db)
}

#[test]
fn bearer_keys_never_appear_in_responses_or_records() {
    let (server, db) = boot("nokey");
    let rest = server.rest.clone();

    // Drive an owner correction so authorship and audit rows exist that
    // would carry the key under the pre-fix behavior.
    let (st, corrected) = post_key(&rest, "/v1/revisions/alpha-shared-r1/correct", "key-alpha", json!({
        "new_text": "zebra quasar lantern the corrected shared deployment rule",
        "expected_revision_id": "alpha-shared-r1",
        "reason": "security probe correction",
    }));
    assert_eq!(st, 200, "correction accepted: {corrected}");
    let correction_rev = corrected["revision"].as_str().expect("correction revision").to_string();

    // Collect every HTTP surface the finding enumerates.
    let mut surfaces: Vec<(&str, String)> = Vec::new();
    let (_, search) = post_key(&rest, "/v1/search", "key-alpha", json!({"query": "zebra quasar lantern"}));
    surfaces.push(("search response", search.to_string()));
    let (_, list) = get_key(&rest, "/v1/revisions", "key-alpha");
    surfaces.push(("owner list response", list.to_string()));
    let (_, detail) = get_key(&rest, &format!("/v1/revisions/{correction_rev}"), "key-alpha");
    surfaces.push(("owner detail response", detail.to_string()));
    let (_, timeline) = get_key(&rest, &format!("/v1/revisions/{correction_rev}/timeline"), "key-alpha");
    surfaces.push(("owner timeline response", timeline.to_string()));
    // Citation surface: open whatever citation tokens the search carried.
    if let Some(passages) = search["passages"].as_array() {
        for p in passages.iter().take(2) {
            if let Some(tok) = p["citation"].as_str() {
                let (_, cit) = get_key(&rest, &format!("/v1/citations/{tok}"), "key-alpha");
                surfaces.push(("citation response", cit.to_string()));
            }
        }
    }

    for (name, body) in &surfaces {
        assert!(!body.contains("key-alpha"), "raw bearer key must never appear in {name}");
        assert!(!body.contains("key-beta"), "raw bearer key must never appear in {name}");
    }

    // Persistence surfaces: revisions.author and audit_events.detail.
    let store = Store::open(&db).expect("open db");
    let rows: Vec<(String, String)> = mem_core::store::revision_author_rows(&store);
    for (rev, author) in &rows {
        assert!(!author.contains("key-alpha") && !author.contains("key-beta"),
            "revisions.author of {rev} must be the non-secret actor label, got {author:?}");
    }
    let correction_author = rows.iter().find(|(r, _)| *r == correction_rev).map(|(_, a)| a.clone());
    assert_eq!(correction_author.as_deref(), Some("laptop-a"),
        "correction authorship is the installation label, not the key");

    let arows: Vec<(String, String)> = mem_core::store::audit_event_rows(&store);
    assert!(!arows.is_empty(), "correction produced audit events");
    for (event, detail) in &arows {
        assert!(!detail.contains("key-alpha") && !detail.contains("key-beta"),
            "audit_events.detail of {event} must never carry the bearer key, got {detail:?}");
    }
}

#[test]
fn ownership_gates_every_mutation_endpoint() {
    let (server, _db) = boot("owngate");
    let rest = server.rest.clone();

    // beta-owner can read alpha-shared-r1 (audience share) but must not mutate it.
    for (endpoint, label) in [
        ("/v1/revisions/alpha-shared-r1/correct".to_string(), "correct"),
        ("/v1/revisions/alpha-shared-r1/withdraw".to_string(), "withdraw"),
        ("/v1/revisions/alpha-shared-r1/revoke".to_string(), "revoke"),
    ] {
        let body = match label {
            "correct" => json!({"new_text": "hostile takeover", "expected_revision_id": "alpha-shared-r1", "force": true}),
            "revoke" => json!({"project": "alpha"}),
            _ => json!({}),
        };
        let (st, resp) = post_key(&rest, &endpoint, "key-beta-owner", body);
        assert_eq!(st, 404, "beta-owner {label} on alpha-owned shared revision must 404, got {st}: {resp}");
    }
    let (st, resp) = del_key(&rest, "/v1/sources/alpha-shared", "key-beta-owner");
    assert_eq!(st, 404, "beta-owner delete of alpha-owned shared source must 404, got {st}: {resp}");

    // Public content: owned by nobody under this policy — no implicit public ownership.
    let (st, resp) = del_key(&rest, "/v1/sources/pub-art", "key-beta-owner");
    assert_eq!(st, 404, "beta-owner delete of public source must 404, got {st}: {resp}");
    let (st, resp) = post_key(&rest, "/v1/revisions/pub-r1/withdraw", "key-beta-owner", json!({}));
    assert_eq!(st, 404, "beta-owner withdraw of public revision must 404, got {st}: {resp}");
    let (st, resp) = post_key(&rest, "/v1/revisions/pub-r1/correct", "key-alpha", json!({
        "new_text": "alpha tries to correct public content", "force": true,
    }));
    assert_eq!(st, 404, "alpha-owner correct of public revision must 404, got {st}: {resp}");

    // Own-project mutations still work — beta-owner corrects its own revision.
    let (st, resp) = post_key(&rest, "/v1/revisions/beta-r1/correct", "key-beta-owner", json!({
        "new_text": "copper willow anvil the corrected beta installation note",
        "expected_revision_id": "beta-r1",
    }));
    assert_eq!(st, 200, "beta-owner correct of its own revision must pass, got {st}: {resp}");

    // The alpha owner mutates shared alpha material freely.
    let (st, resp) = post_key(&rest, "/v1/revisions/alpha-shared-r1/withdraw", "key-alpha", json!({}));
    assert_eq!(st, 200, "alpha-owner withdraw of its own revision must pass, got {st}: {resp}");
}

#[test]
fn selective_revocation_blocks_only_the_target_project() {
    let (server, _db) = boot("selrev");
    let rest = server.rest.clone();

    // Pre-revocation: both alpha and beta can open a citation to the shared revision.
    let token_of = |key: &str| -> Option<String> {
        let (_, s) = post_key(&rest, "/v1/search", key, json!({"query": "zebra quasar lantern"}));
        s["passages"].as_array().and_then(|a| a.first()).and_then(|p| p["citation"].as_str().map(String::from))
    };
    let beta_tok = token_of("key-beta");
    let alpha_tok = token_of("key-alpha");
    // Both pre-revocation citations must exist — otherwise the post-revocation
    // beta assertions would be vacuously clean for the wrong reason.
    assert!(beta_tok.is_some(), "beta citation token must exist before revocation");
    assert!(alpha_tok.is_some(), "alpha citation token must exist before revocation");

    // alpha owner revokes beta's access selectively.
    let (st, resp) = post_key(&rest, "/v1/revisions/alpha-shared-r1/revoke", "key-alpha", json!({
        "project": "beta", "reason": "offboarding beta installation",
    }));
    assert_eq!(st, 200, "selective revocation accepted: {resp}");

    // beta: search no longer surfaces it, as-of is equally blocked, citations 404.
    let (_, post_search) = post_key(&rest, "/v1/search", "key-beta", json!({"query": "zebra quasar lantern"}));
    let beta_revs: Vec<&str> = post_search["passages"].as_array().map(|a| {
        a.iter().filter_map(|p| p["revision"].as_str()).collect()
    }).unwrap_or_default();
    assert!(!beta_revs.contains(&"alpha-shared-r1"), "beta search must not surface revoked material: {beta_revs:?}");
    let (_, asof) = post_key(&rest, "/v1/search", "key-beta", json!({"query": "zebra quasar lantern", "as_of": "2026-06-01"}));
    let asof_revs: Vec<&str> = asof["passages"].as_array().map(|a| {
        a.iter().filter_map(|p| p["revision"].as_str()).collect()
    }).unwrap_or_default();
    assert!(!asof_revs.contains(&"alpha-shared-r1"), "as-of reads equally blocked for beta: {asof_revs:?}");
    let (st, _) = get_key(&rest, &format!("/v1/citations/{}", beta_tok.as_deref().unwrap()), "key-beta");
    assert_eq!(st, 404, "beta citation open must 404 after revocation, got {st}");

    // alpha: retains full access — search and citations unaffected.
    let (_, alpha_search) = post_key(&rest, "/v1/search", "key-alpha", json!({"query": "zebra quasar lantern"}));
    let alpha_revs: Vec<&str> = alpha_search["passages"].as_array().map(|a| {
        a.iter().filter_map(|p| p["revision"].as_str()).collect()
    }).unwrap_or_default();
    assert!(alpha_revs.contains(&"alpha-shared-r1"), "alpha retains access after beta revocation: {alpha_revs:?}");
    let (st, _) = get_key(&rest, &format!("/v1/citations/{}", alpha_tok.as_deref().unwrap()), "key-alpha");
    assert_eq!(st, 200, "alpha citation open unaffected, got {st}");

    // The audit detail records the non-secret actor, never the key.
    let (_, timeline) = get_key(&rest, "/v1/revisions/alpha-shared-r1/timeline", "key-alpha");
    let tl = timeline.to_string();
    assert!(tl.contains("laptop-a"), "revocation audit carries the actor label: {tl}");
    assert!(!tl.contains("key-alpha"), "revocation audit never carries the bearer key");
}

#[test]
fn corrections_require_optimistic_concurrency_precondition() {
    let (server, _db) = boot("optcon");
    let rest = server.rest.clone();

    // Omission is a 400 with a clear contract error.
    let (st, resp) = post_key(&rest, "/v1/revisions/alpha-shared-r1/correct", "key-alpha", json!({
        "new_text": "blind correction attempt",
    }));
    assert_eq!(st, 400, "correction without expected_revision_id must 400, got {st}: {resp}");

    // Explicit force overrides — and the audit detail is marked [forced].
    let (st, resp) = post_key(&rest, "/v1/revisions/alpha-shared-r1/correct", "key-alpha", json!({
        "new_text": "zebra quasar lantern the forced correction",
        "force": true,
    }));
    assert_eq!(st, 200, "forced correction accepted: {resp}");
    let rev = resp["revision"].as_str().expect("forced revision").to_string();
    let (_, timeline) = get_key(&rest, &format!("/v1/revisions/{rev}/timeline"), "key-alpha");
    assert!(timeline.to_string().contains("[forced]"), "forced correction marked in audit: {timeline}");

    // force bypasses only the REQUIREMENT — a supplied expectation is still
    // honored: stale expected head with force must still conflict.
    let (st, resp) = post_key(&rest, "/v1/revisions/alpha-shared-r1/correct", "key-alpha", json!({
        "new_text": "forced but stale correction attempt",
        "expected_revision_id": "alpha-shared-r1",
        "force": true,
    }));
    assert_eq!(st, 409, "force must never override a supplied stale expectation, got {st}: {resp}");
}

#[test]
fn startup_migration_redacts_pre_fix_leaked_keys() {
    // Simulate a database written by the vulnerable pre-fix version: revision
    // authorship and audit detail bearing raw bearer keys.
    let dir = tmpdir("migrate");
    let db = dir.join("test.db");
    seed(&db);
    {
        let store = Store::open(&db).expect("open");
        mem_core::store::test_set_revision_author(&store, "alpha-shared-r1", "key-alpha");
        mem_core::store::test_inject_audit_row(&store, None, "2026-01-01", "correct", "alpha-shared-r1", "owner key-alpha corrected alpha-shared-r1: pre-fix write");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);

    // After startup migration, no row anywhere carries raw key material.
    let store = Store::open(&db).expect("open db");
    let author: String = mem_core::store::revision_author(&store, "alpha-shared-r1").expect("author row");
    assert_eq!(author, "laptop-a", "pre-fix author redacted to the installation label");
    let detail: String = mem_core::store::audit_detail_for(&store, "alpha-shared-r1", "correct").expect("audit row");
    assert!(!detail.contains("key-alpha"), "audit detail redacted: {detail}");
    assert!(detail.contains("laptop-a"), "redaction substitutes the installation label: {detail}");

    // And the served surfaces are clean as well.
    let (_, list) = get_key(&server.rest, "/v1/revisions", "key-alpha");
    assert!(!list.to_string().contains("key-alpha"), "served owner list carries no raw key");
}

#[test]
fn startup_migration_redaction_is_token_exact() {
    // Naive substring replacement would rewrite the key inside LONGER tokens
    // (key-alpha inside key-alphabet), altering unrelated audit text. Only
    // token-boundary-delimited exact occurrences may be redacted.
    let dir = tmpdir("tokexact");
    let db = dir.join("test.db");
    seed(&db);
    {
        let store = Store::open(&db).expect("open");
        mem_core::store::test_inject_audit_row(&store, Some(901), "2026-01-01", "correct", "alpha-shared-r1", "exact key-alpha here");
        mem_core::store::test_inject_audit_row(&store, Some(902), "2026-01-01", "correct", "alpha-shared-r1", "decoy key-alphabet must survive");
        mem_core::store::test_inject_audit_row(&store, Some(903), "2026-01-01", "correct", "alpha-shared-r1", "decoy xkey-alpha must survive");
        mem_core::store::test_inject_audit_row(&store, Some(904), "2026-01-01", "correct", "alpha-shared-r1", "punctuated key-alpha, redacted");
    }
    let policy = write_policy(&dir);
    let _server = spawn_server(&db, &policy);

    let store = Store::open(&db).expect("open db");
    let detail = |rowid: i64| -> String {
        mem_core::store::audit_detail_by_rowid(&store, rowid).expect("row")
    };
    assert_eq!(detail(901), "exact laptop-a here", "whole-token occurrence redacted");
    assert_eq!(detail(902), "decoy key-alphabet must survive", "key as a prefix of a longer token is not the key");
    assert_eq!(detail(903), "decoy xkey-alpha must survive", "key embedded in a longer token is not the key");
    assert_eq!(detail(904), "punctuated laptop-a, redacted", "punctuation is a token boundary");
}

#[test]
fn mixed_full_partial_chain_never_false_conflicts() {
    // The review's exact reproduction shape: broad r1, partial-staging r2,
    // full r3. On a broad read, r2 is ineligible (fully superseded by r3) and
    // absent from the retrieval pool — but r1 and r3 share one lineage, so no
    // conflict may surface at any retrieval width.
    let dir = tmpdir("mixchain");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open seed db");
        let mut r1 = entry("chain-r1", "chain-art", "alpha", "", "chainclaim");
        r1.authority = 1;
        imp(&mut store, r1.clone(), "quantum falcon ridge the broad deployment rule original");
        let mut r2 = entry("chain-r2", "chain-art", "alpha", "", "chainclaim");
        r2.supersedes = Some("chain-r1".into());
        r2.supersede_mode = "partial".into();
        r2.scope = "staging".into();
        r2.authority = 1;
        imp(&mut store, r2, "quantum falcon ridge the staging deployment rule intermediate");
        let mut r3 = entry("chain-r3", "chain-art", "alpha", "", "chainclaim");
        r3.supersedes = Some("chain-r2".into());
        r3.supersede_mode = "full".into();
        r3.scope = "staging".into();
        r3.authority = 1;
        imp(&mut store, r3, "quantum falcon ridge the staging deployment rule corrected");
        store.rebuild_index().expect("seed rebuild");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);

    for top_k in [1usize, 3] {
        let (_, s) = post_key(&server.rest, "/v1/search", "key-alpha", json!({
            "query": "quantum falcon ridge", "top_k": top_k,
        }));
        let status = s["status"].as_str().unwrap_or("");
        assert_ne!(status, "conflicting_evidence",
            "chain relatives are one position — top_k={top_k} must never false-conflict: {s}");
    }

    // Control: an independent equal-authority position on the same claim key
    // DOES conflict — the lineage collapse must not suppress genuine disputes.
    {
        let mut store = Store::open(&db).expect("open");
        let mut ry = entry("indep-r1", "indep-art", "alpha", "", "chainclaim");
        ry.authority = 1;
        imp(&mut store, ry, "quantum falcon ridge an independent contradictory position");
        store.rebuild_index().expect("rebuild");
    }
    // Restart the server so the new import is served (store is opened per boot).
    drop(server);
    let server = spawn_server(&db, &policy);
    let (_, s) = post_key(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "quantum falcon ridge", "top_k": 3,
    }));
    assert_eq!(s["status"].as_str(), Some("conflicting_evidence"),
        "independent positions must still conflict: {s}");
}

#[test]
fn startup_rebuilds_when_embedding_watermark_absent() {
    if !mem_core::embed::available() {
        eprintln!("skipping startup_rebuilds_when_embedding_watermark_absent: embedder model unavailable in this environment");
        return;
    }

    // The review's reproduction: indexed passages, but no embed_dim/embed_model
    // watermark and no embedding rows — a store indexed while the embedder was
    // unavailable, or upgraded from a pre-watermark version. The FTS count
    // matches the passage count, so the older stale-index check cannot fire;
    // without strict validation the server would serve BM25-only retrieval
    // silently. Startup must treat the absent watermark as invalid and rebuild.
    // Boot once so the store reaches a known-complete valid state — the
    // corruption below must be measured against real watermarks and rows,
    // never against a vacuous absence.
    let dir = tmpdir("nowatermark");
    let db = dir.join("test.db");
    seed(&db);
    let policy = write_policy(&dir);
    {
        let server = spawn_server(&db, &policy);
        drop(server);
    }
    {
        let store = Store::open(&db).expect("open");
        let emb: i64 = mem_core::store::embedding_row_count(&store);
        let passages: i64 = store.passage_count().unwrap_or(-1);
        assert_eq!(emb, passages, "first boot establishes completeness");
        assert!(emb > 0, "non-vacuous precondition");
        mem_core::store::test_clear_embedding_watermarks(&store);
        mem_core::store::test_delete_all_embeddings(&store);
    }
    let before: i64 = {
        let store = Store::open(&db).expect("open");
        mem_core::store::embedding_row_count(&store)
    };
    assert_eq!(before, 0, "precondition: no embeddings before server start");

    let _server = spawn_server(&db, &policy);

    let after: i64 = {
        let store = Store::open(&db).expect("open");
        mem_core::store::embedding_row_count(&store)
    };
    assert!(after > 0, "startup must re-establish embedding validity, got {after}");
    let watermark: Option<String> = {
        let store = Store::open(&db).expect("open");
        mem_core::store::kv_meta_get(&store, "embed_dim")
    };
    assert!(watermark.is_some(), "watermark persisted after the validity rebuild");
}

#[test]
fn branching_corrections_conflict_end_to_end() {
    // The review's false-negative shape: r2 and r3 are INDEPENDENT full
    // corrections of the shared ancestor r1 — a branching history the owner
    // correction API never produces but imports/manifests can. Neither
    // descends from the other, so they are independent positions and the
    // equal-authority dispute MUST surface — at any retrieval width.
    let dir = tmpdir("branch");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open seed db");
        let mut r1 = entry("branch-r1", "branch-art", "alpha", "", "branchclaim");
        r1.authority = 1;
        imp(&mut store, r1, "ember quartz meridian the original deployment position");
        let mut r2 = entry("branch-r2", "branch-art", "alpha", "", "branchclaim");
        r2.supersedes = Some("branch-r1".into());
        r2.supersede_mode = "full".into();
        r2.authority = 1;
        imp(&mut store, r2, "ember quartz meridian the first incompatible correction");
        let mut r3 = entry("branch-r3", "branch-art", "alpha", "", "branchclaim");
        r3.supersedes = Some("branch-r1".into());
        r3.supersede_mode = "full".into();
        r3.authority = 1;
        imp(&mut store, r3, "ember quartz meridian the second incompatible correction");
        store.rebuild_index().expect("seed rebuild");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);

    for top_k in [1usize, 3] {
        let (_, s) = post_key(&server.rest, "/v1/search", "key-alpha", json!({
            "query": "ember quartz meridian", "top_k": top_k,
        }));
        assert_eq!(s["status"].as_str(), Some("conflicting_evidence"),
            "branching corrections are independent positions — top_k={top_k} must conflict: {s}");
    }
}

#[test]
fn startup_rebuilds_when_embeddings_partial_despite_valid_watermarks() {
    if !mem_core::embed::available() {
        eprintln!("skipping startup_rebuilds_when_embeddings_partial_despite_valid_watermarks: embedder model unavailable in this environment");
        return;
    }

    // The review's crash shape: correct watermarks, partial embeddings —
    // exactly what a kill between batch start and finish leaves behind.
    // Watermark comparison alone can never see it; completeness validation
    // must restore every passage's embedding row.
    let dir = tmpdir("partial");
    let db = dir.join("test.db");
    seed(&db);
    let policy = write_policy(&dir);
    // Boot once to establish the complete valid state, then simulate the
    // crash debris: correct watermarks, rows missing.
    {
        let server = spawn_server(&db, &policy);
        drop(server);
    }
    {
        let store = Store::open(&db).expect("open");
        let emb_before: i64 = mem_core::store::embedding_row_count(&store);
        let passages: i64 = store.passage_count().unwrap();
        assert_eq!(emb_before, passages, "first boot establishes completeness");
        mem_core::store::test_delete_some_embeddings(&store, 2);
        let remaining: i64 = mem_core::store::embedding_row_count(&store);
        assert!(remaining < passages, "precondition: partial embeddings");
        // Watermarks are correct — this is the state watermark comparison cannot see.
        let dim: Option<String> = mem_core::store::kv_meta_get(&store, "embed_dim");
        assert!(dim.is_some(), "precondition: watermark present");
    }
    let _server = spawn_server(&db, &policy);

    let store = Store::open(&db).expect("open db");
    let emb: i64 = mem_core::store::embedding_row_count(&store);
    let passages: i64 = store.passage_count().unwrap();
    assert_eq!(emb, passages, "startup must restore completeness: {emb}/{passages}");
}

#[test]
fn startup_rebuilds_when_embedding_blob_malformed() {
    if !mem_core::embed::available() {
        eprintln!("skipping startup_rebuilds_when_embedding_blob_malformed: embedder model unavailable in this environment");
        return;
    }

    // A truncated blob is wrong recall exactly as surely as a missing row:
    // count equality cannot see it, so the per-row length check must.
    let dir = tmpdir("malform");
    let db = dir.join("test.db");
    seed(&db);
    let policy = write_policy(&dir);
    {
        let server = spawn_server(&db, &policy);
        drop(server);
    }
    {
        let store = Store::open(&db).expect("open");
        let emb_before: i64 = mem_core::store::embedding_row_count(&store);
        let passages: i64 = store.passage_count().unwrap();
        assert_eq!(emb_before, passages, "first boot establishes completeness");
        mem_core::store::test_truncate_first_embedding(&store);
        // Precondition proof: the corruption really exists before restart —
        // without this the post-restart assertions cannot distinguish repair
        // from a fixture that never corrupted anything.
        let dim_pre: usize = mem_core::store::kv_meta_get(&store, "embed_dim").and_then(|v| v.parse().ok()).expect("watermark");
        assert_eq!(mem_core::store::malformed_embedding_count(&store, (dim_pre * 4) as i64), 1, "exactly one malformed row must exist pre-restart");
    }
    let _server = spawn_server(&db, &policy);

    let store = Store::open(&db).expect("open db");
    let dim: usize = mem_core::store::kv_meta_get(&store, "embed_dim").and_then(|v| v.parse().ok()).expect("watermark");
    let malformed: i64 = mem_core::store::malformed_embedding_count(&store, (dim * 4) as i64);
    assert_eq!(malformed, 0, "no malformed rows may survive startup");
    let emb: i64 = mem_core::store::embedding_row_count(&store);
    let passages: i64 = store.passage_count().unwrap();
    assert_eq!(emb, passages, "completeness restored alongside well-formedness");
}

#[test]
fn startup_reconciles_empty_store_after_revision_delete_and_accepts_new_writes() {
    let Some((active_dim, active_model)) = fixture_embedder_identity() else {
        eprintln!("skipping startup_reconciles_empty_store_after_revision_delete_and_accepts_new_writes: embedder model artifacts unavailable");
        return;
    };

    for with_fact in [false, true] {
        let tag = if with_fact { "g1emptyfact" } else { "g1empty" };
        let dir = tmpdir(tag);
        let db = dir.join("test.db");
        let policy = write_policy(&dir);
        let text = if with_fact {
            "Alice keeps a startup reconciliation fact in Paris."
        } else {
            "Alice keeps a startup reconciliation note."
        };
        {
            let mut store = Store::open(&db).expect("open seed db");
            imp(&mut store, entry("g1-r1", "g1-art", "alpha", "", ""), text);
        }
        {
            let server = spawn_server(&db, &policy);
            drop(server);
        }
        if with_fact {
            let mut store = Store::open(&db).expect("open fact db");
            let pid = mem_core::store::first_passage_id(&store, "g1-r1").expect("passage id");
            let start = text.find("Alice keeps").expect("support start");
            let end = start + "Alice keeps".len();
            let support = mem_core::facts::FactSupportInput {
                passage_id: pid,
                span_start: start,
                span_end: end,
                span_digest: mem_core::facts::sha256_span_prefix(&text.as_bytes()[start..end]),
            };
            mem_core::facts::upsert_fact(&mut store, &mem_core::facts::FactWriteSpec {
                idempotency_key: "g1-fact".into(),
                project: "alpha".into(),
                scope: String::new(),
                subject: "Alice".into(),
                subject_aliases: vec![],
                entity_kind: "person".into(),
                predicate: "keeps".into(),
                object_text: "startup reconciliation fact".into(),
                object_entity: None,
                object_entity_aliases: vec![],
                slot_cardinality: "single".into(),
                valid_from: Some("2026-01-01".into()),
                authority: 1,
                extractor_id: "g1-test".into(),
                tags: vec![],
                fact_semantics: "state".into(),
                supports: vec![support],
                support_groups: vec![],
            }).expect("seed fact write");
        }

        {
            let store = Store::open(&db).expect("open delete db");
            mem_core::store::delete_revision(&store, "g1-r1").expect("delete only revision");
            assert_eq!(store.passage_count().unwrap(), 0);
            assert_eq!(mem_core::store::embedding_row_count(&store), 0);
            assert_eq!(store.fact_count().unwrap(), if with_fact { 1 } else { 0 });
            if with_fact {
                mem_core::store::test_set_kv_meta(&store, "embed_model", "stale-startup-model");
            } else {
                assert!(mem_core::store::kv_meta_get(&store, "embed_dim").is_some());
                assert!(mem_core::store::kv_meta_get(&store, "embed_model").is_some());
            }
        }

        let server = spawn_server(&db, &policy);
        {
            let store = Store::open(&db).expect("open post-start db");
            if with_fact {
                assert_eq!(mem_core::store::kv_meta_get(&store, "embed_model").as_deref(), Some(active_model.as_str()));
                assert!(!mem_core::store::fact_embeddings_need_rebuild(&store, active_dim, &active_model));
            } else {
                assert_eq!(store.embedding_space_status(), mem_core::store::EmbeddingSpaceStatus::Empty);
                assert!(mem_core::store::kv_meta_get(&store, "embed_dim").is_none());
                assert!(mem_core::store::kv_meta_get(&store, "embed_model").is_none());
                assert!(mem_core::store::kv_meta_get(&store, "fact_embed_text").is_none());
                assert!(mem_core::store::kv_meta_get(&store, "embed_migration_status").is_none());
            }
        }

        let rev = format!("g1-new-{tag}");
        let new_text = format!("fresh write after startup reconciliation {tag}");
        {
            let mut store = Store::open(&db).expect("open write db");
            imp(&mut store, entry(&rev, "g1-new-art", "alpha", "", ""), &new_text);
        }
        let (st, corrected) = post_key(&server.rest, &format!("/v1/revisions/{rev}/correct"), "key-alpha", json!({
            "new_text": format!("corrected write after startup reconciliation {tag}"),
            "expected_revision_id": rev,
            "reason": "startup reconciliation write probe",
        }));
        assert_eq!(st, 200, "post-restart owner write must succeed (with_fact={with_fact}): {corrected}");
        drop(server);
    }
}

#[test]
fn startup_rolls_back_abandoned_migration_to_non_active_model() {
    let Some((active_dim, active_model)) = fixture_embedder_identity() else {
        eprintln!("skipping startup_rolls_back_abandoned_migration_to_non_active_model: embedder model artifacts unavailable");
        return;
    };
    let dir = tmpdir("g1rollback");
    let db = dir.join("test.db");
    seed(&db);
    let policy = write_policy(&dir);
    {
        let server = spawn_server(&db, &policy);
        drop(server);
    }
    {
        let store = Store::open(&db).expect("open migration-fixture db");
        mem_core::store::test_set_kv_meta(&store, "embed_migration_target_model", "abandoned-non-active-model");
        mem_core::store::test_set_kv_meta(&store, "embed_migration_target_dim", &active_dim.to_string());
        mem_core::store::test_set_kv_meta(&store, "embed_migration_status", "in_progress");
        assert!(matches!(
            store.embedding_space_status(),
            mem_core::store::EmbeddingSpaceStatus::MigrationInProgress { .. }
        ));
    }

    let _server = spawn_server(&db, &policy);
    let store = Store::open(&db).expect("open post-rollback db");
    assert!(mem_core::store::kv_meta_get(&store, "embed_migration_target_model").is_none());
    assert!(mem_core::store::kv_meta_get(&store, "embed_migration_target_dim").is_none());
    assert!(mem_core::store::kv_meta_get(&store, "embed_migration_status").is_none());
    assert_eq!(
        store.embedding_space_status(),
        mem_core::store::EmbeddingSpaceStatus::Matched { model: active_model.clone(), dim: active_dim }
    );
    let (missing, malformed) = mem_core::store::embedding_integrity_counts(&store, active_dim);
    assert_eq!((missing, malformed), (0, 0));
}

#[test]
fn deleted_revision_id_rejects_mismatched_reimport_but_permits_exact() {
    // The review's reproduction: import r1, delete it, reimport the same id
    // with DIFFERENT bytes. Pre-fix this succeeded — identity substitution
    // that resurrection of deterministic citation tokens exploits. Post-fix:
    // mismatched reuse is rejected forever; exact late-arrival reimport of
    // the identical bytes is permitted.
    let dir = tmpdir("tombstone");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open");
        imp(&mut store, entry("same-r1", "same-art", "alpha", "", ""), "original bytes of the revision");
    }
    {
        let store = Store::open(&db).expect("open");
        mem_core::store::delete_revision(&store, "same-r1").expect("delete");
    }
    // Mismatched reimport must fail.
    {
        let mut store = Store::open(&db).expect("open");
        let mut e = entry("same-r1", "same-art", "alpha", "", "");
        let different = "completely different replacement bytes";
        e.sha256 = sha256_hex(different.as_bytes());
        e.bytes = different.len() as u64;
        let outcome = store.import_snapshot(&e, different.as_bytes());
        assert!(outcome.is_err(), "mismatched reuse of a deleted revision id must be rejected forever");
    }
    // Exact reimport — the late-arrival use case — must succeed.
    {
        let mut store = Store::open(&db).expect("open");
        imp(&mut store, entry("same-r1", "same-art", "alpha", "", ""), "original bytes of the revision");
        let exists = mem_core::store::revision_exists(&store, "same-r1");
        assert!(exists, "exact byte-for-byte reimport is the legitimate late-arrival path");
    }
}

#[test]
fn correction_inherits_support_links_and_head_metadata() {
    // F3: correcting a supported claim must not convert it to self-grounded —
    // the correction inherits the predecessor's support links, so revoking
    // the evidence still invalidates the corrected claim. F4: metadata comes
    // from the chain head, so correcting through an older revision preserves
    // scope narrowings established by later corrections.
    let dir = tmpdir("supports");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open");
        imp(&mut store, entry("evidence-r1", "ev-art", "alpha", "", ""), "violet thunder ember the underlying evidence fact");
        let mut claim = entry("claim-r1", "claim-art", "alpha", "", "supclaim");
        claim.supports = vec!["evidence-r1".into()];
        imp(&mut store, claim, "violet thunder ember the supported operational guidance");
        store.rebuild_index().expect("seed rebuild");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);

    // Correct the claim through the owner API (no explicit supports field).
    let (st, corrected) = post_key(&server.rest, "/v1/revisions/claim-r1/correct", "key-alpha", json!({
        "new_text": "violet thunder ember the corrected supported operational guidance",
        "expected_revision_id": "claim-r1",
        "reason": "refine supported guidance",
    }));
    assert_eq!(st, 200, "correction succeeds: {corrected}");
    let new_rev = corrected["revision"].as_str().expect("new revision id").to_string();

    // The correction must carry the predecessor's support links.
    let store = Store::open(&db).expect("open db");
    let links: Vec<String> = mem_core::store::supports_for(&store, &new_rev);
    assert_eq!(links, vec!["evidence-r1".to_string()], "correction inherits predecessor support links");
    drop(store);

    // Revoke the evidence everywhere (withdrawal): the corrected claim —
    // still support-linked — must become ineligible, exactly as its
    // predecessor would have. If supports had been severed, the claim would
    // survive as self-grounded: the fail-open shape the review flagged.
    let (wst, _) = post_key(&server.rest, "/v1/revisions/evidence-r1/withdraw", "key-alpha", json!({
        "reason": "evidence retracted",
    }));
    assert_eq!(wst, 200, "withdrawal succeeds");
    let (_, s) = post_key(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "violet thunder ember", "top_k": 3,
    }));
    let revs: Vec<String> = s["passages"].as_array().map(|a| a.iter().filter_map(|p| p["revision"].as_str().map(String::from)).collect()).unwrap_or_default();
    assert!(!revs.contains(&new_rev), "corrected claim must not survive its evidence: {s}");
}

#[test]
fn correction_through_older_revision_copies_head_metadata() {
    // F4's exact shape: r1 broad, r2 corrects and narrows scope to staging.
    // Correcting through r1 must produce metadata from r2 (the head) — the
    // narrowing must not be silently undone.
    let dir = tmpdir("headmeta");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open");
        imp(&mut store, entry("hm-r1", "hm-art", "alpha", "", "hmclaim"), "coral zephyr lattice the broad original rule");
        let mut r2 = entry("hm-r2", "hm-art", "alpha", "", "hmclaim");
        r2.supersedes = Some("hm-r1".into());
        r2.scope = "staging".into();
        imp(&mut store, r2, "coral zephyr lattice the narrowed staging rule");
        store.rebuild_index().expect("seed rebuild");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);

    // Post the correction against r1 — the OLDER revision. The handler
    // resolves the head (r2) and must copy metadata from it.
    let (st, corrected) = post_key(&server.rest, "/v1/revisions/hm-r1/correct", "key-alpha", json!({
        "new_text": "coral zephyr lattice the further refined rule",
        "expected_revision_id": "hm-r2",
        "reason": "refine through old link",
    }));
    assert_eq!(st, 200, "correction through older revision succeeds: {corrected}");
    let new_rev = corrected["revision"].as_str().expect("new revision id").to_string();

    let store = Store::open(&db).expect("open db");
    let scope: String = mem_core::store::revision_scope_raw(&store, &new_rev).expect("scope row");
    assert_eq!(scope, "staging", "the head's narrowed scope survives — correcting through r1 must not undo it");
    let sup: String = mem_core::store::revision_supersedes_raw(&store, &new_rev).expect("supersedes row");
    assert_eq!(sup, "hm-r2", "the correction chains onto the head");
}

#[test]
fn branched_correction_history_is_ambiguous_conflict() {
    // F5: two independent corrections of one root — an import-level branch.
    // Correcting the root is ambiguous: 409 with every terminal head, never
    // an arbitrary branch. Correcting a chosen branch head directly works.
    let dir = tmpdir("branched");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open");
        imp(&mut store, entry("br-r1", "br-art", "alpha", "", "brclaim"), "ivory magnet hollow the root position");
        let mut b1 = entry("br-b1", "br-art", "alpha", "", "brclaim");
        b1.supersedes = Some("br-r1".into());
        imp(&mut store, b1, "ivory magnet hollow the first branch position");
        let mut b2 = entry("br-b2", "br-art", "alpha", "", "brclaim");
        b2.supersedes = Some("br-r1".into());
        imp(&mut store, b2, "ivory magnet hollow the second branch position");
        store.rebuild_index().expect("seed rebuild");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);

    let (st, conflict) = post_key(&server.rest, "/v1/revisions/br-r1/correct", "key-alpha", json!({
        "new_text": "ivory magnet hollow reconciliation attempt",
        "expected_revision_id": "br-r1",
        "force": true,
        "reason": "probe branch ambiguity",
    }));
    assert_eq!(st, 409, "branched root correction is a conflict, not an arbitrary pick: {conflict}");
    assert_eq!(conflict["ambiguous"].as_bool(), Some(true), "ambiguity is explicit in the contract");
    let heads: Vec<String> = conflict["current_heads"].as_array().expect("heads list").iter()
        .filter_map(|h| h.as_str().map(String::from)).collect();
    assert_eq!(heads, vec!["br-b1".to_string(), "br-b2".to_string()], "every terminal head represented");

    // Correcting a chosen branch head directly is the unambiguous path.
    let (st2, _) = post_key(&server.rest, "/v1/revisions/br-b1/correct", "key-alpha", json!({
        "new_text": "ivory magnet hollow the first branch refined",
        "expected_revision_id": "br-b1",
        "reason": "chosen branch refinement",
    }));
    assert_eq!(st2, 200, "correcting the chosen branch head succeeds");
}

#[test]
fn withdrawal_and_deletion_audit_carry_actor_and_reason() {
    let (server, db) = boot("auditwho");
    let (st, _) = post_key(&server.rest, "/v1/revisions/alpha-private-r1/withdraw", "key-alpha", json!({
        "reason": "superseded by operational change",
    }));
    assert_eq!(st, 200, "withdrawal succeeds");
    let store = Store::open(&db).expect("open db");
    let detail: String = mem_core::store::audit_detail_for(&store, "alpha-private-r1", "withdraw").expect("audit row");
    assert!(detail.contains("laptop-a"), "withdrawal audit carries the non-secret actor: {detail}");
    assert!(detail.contains("superseded by operational change"), "withdrawal audit carries the reason: {detail}");

    let (st2, _) = {
        let mut req = ureq::delete(&format!("{}/v1/sources/alpha-shared", server.rest));
        req = req.set(mem_brand::AUTH_HEADER, "key-alpha");
        match req.call() {
            Ok(r) => (r.status(), r.into_json::<serde_json::Value>().unwrap_or(json!({}))),
            Err(ureq::Error::Status(c, r)) => (c, r.into_json::<serde_json::Value>().unwrap_or(json!({}))),
            Err(e) => (599, json!({"error": format!("{e}")})),
        }
    };
    assert_eq!(st2, 200, "source deletion succeeds");
    let detail2: String = mem_core::store::audit_detail_for(&store, "alpha-shared", "delete-source").expect("delete audit row");
    assert!(detail2.contains("laptop-a"), "deletion audit carries the non-secret actor: {detail2}");
}

#[test]
fn invalid_calendar_dates_rejected_everywhere() {
    // F8: owner API rejects impossible dates; the import boundary rejects
    // them too — lexicographic windows make malformed dates silently corrupt.
    let dir = tmpdir("dates");
    let db = dir.join("test.db");
    seed(&db);
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);

    let (st, body) = post_key(&server.rest, "/v1/revisions/alpha-shared-r1/correct", "key-alpha", json!({
        "new_text": "zebra quasar lantern date probe correction",
        "expected_revision_id": "alpha-shared-r1",
        "effective_from": "2026-02-31",
        "reason": "date probe",
    }));
    assert_eq!(st, 400, "2026-02-31 never occurs — owner API rejects it: {body}");

    let mut store = Store::open(&db).expect("open db");
    let mut e = entry("bad-date-r1", "bd-art", "alpha", "", "");
    e.effective_from = Some("2026-02-31".into());
    let text = "bad date import probe";
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    assert!(store.import_snapshot(&e, text.as_bytes()).is_err(), "import boundary rejects impossible dates");
    let mut e2 = entry("feb29-r1", "bd-art", "alpha", "", "");
    e2.effective_from = Some("2024-02-29".into());
    e2.sha256 = sha256_hex(text.as_bytes());
    e2.bytes = text.len() as u64;
    assert!(store.import_snapshot(&e2, text.as_bytes()).is_ok(), "leap-day 2024-02-29 is a real date");
}

#[test]
fn authority_loser_retirement_never_ships_ok_with_empty_or_unaccepted_evidence() {
    // The review's exact envelope: low-authority passage selected, higher-
    // authority revision of the same claim in the pool, top_k = 1. Pre-fix:
    // the loser was retired post-acceptance, shipping status=ok passages=[].
    // Post-fix: the winner is substituted before acceptance — the answer is
    // either the winner's evidence or an honest insufficient_context, never
    // a vacuous ok.
    let dir = tmpdir("loserpipe");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open");
        let mut low = entry("low-r1", "low-art", "alpha", "", "pipeclaim");
        low.authority = 1;
        imp(&mut store, low, "saffron orbit beacon the staging guidance position");
        let mut high = entry("high-r1", "high-art", "alpha", "", "pipeclaim");
        high.authority = 3;
        imp(&mut store, high, "saffron orbit beacon the authoritative broad position");
        store.rebuild_index().expect("seed rebuild");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);

    let (_, s) = post_key(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "saffron orbit beacon", "top_k": 1,
    }));
    let status = s["status"].as_str().unwrap_or("");
    let passages = s["passages"].as_array().cloned().unwrap_or_default();
    assert!( !(status == "ok" && passages.is_empty()), "ok with empty passages is structurally impossible: {s}");
    if status == "ok" {
        let revs: Vec<&str> = passages.iter().filter_map(|p| p["revision"].as_str()).collect();
        assert!(revs.contains(&"high-r1"), "the higher-authority winner is substituted, not the retired loser: {s}");
        assert!(!revs.contains(&"low-r1"), "the retired loser never ships: {s}");
    }
}

#[test]
fn chain_heads_traverse_tombstones_so_purged_intermediates_cannot_hide_heads() {
    // The review's exact shape: r1 <- r2 <- r3 with intermediate r2 purged.
    // Live-only traversal treats r1 as terminal — the owner could correct it
    // as if current, branching against the lineage live r3 already continues.
    let dir = tmpdir("tombheads");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open");
        imp(&mut store, entry("th-r1", "th-art", "alpha", "", "thclaim"), "linen quarry ember the root rule");
        let mut r2 = entry("th-r2", "th-art", "alpha", "", "thclaim");
        r2.supersedes = Some("th-r1".into());
        imp(&mut store, r2, "linen quarry ember the intermediate rule");
        let mut r3 = entry("th-r3", "th-art", "alpha", "", "thclaim");
        r3.supersedes = Some("th-r2".into());
        imp(&mut store, r3, "linen quarry ember the current head rule");
    }
    {
        let store = Store::open(&db).expect("open");
        mem_core::store::delete_revision(&store, "th-r2").expect("purge intermediate");
        let heads = mem_core::store::chain_heads(&store, "th-r1").expect("chain heads");
        assert!(heads.contains("th-r3"), "the live head is still reachable through the tombstone: {heads:?}");
        assert!(!heads.contains("th-r2"), "a tombstoned terminal is never a correction target: {heads:?}");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);
    // Correcting r1 with the stale expectation that r1 is terminal must 409:
    // the chain advanced to r3 through the tombstone.
    let (st, body) = post_key(&server.rest, "/v1/revisions/th-r1/correct", "key-alpha", json!({
        "new_text": "linen quarry ember branch attempt",
        "expected_revision_id": "th-r1",
        "reason": "probe tombstone head resolution",
    }));
    assert_eq!(st, 409, "stale-terminal correction conflicts rather than branching: {body}");
    assert_eq!(body["current_head"].as_str(), Some("th-r3"), "the conflict names the live head");
}

#[test]
fn as_of_rejects_impossible_calendar_dates() {
    let (server, _db) = boot("asofdate");
    let (st, _) = post_key(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "zebra quasar lantern", "top_k": 1, "as_of": "2026-02-31",
    }));
    assert_eq!(st, 400, "2026-02-31 never occurs — historical reads reject it everywhere");
    let (st2, _) = post_key(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "zebra quasar lantern", "top_k": 1, "as_of": "2024-02-29",
    }));
    assert_ne!(st2, 400, "leap-day 2024-02-29 is a real date");
}

#[test]
fn fixed_point_authority_resolution_never_ships_any_loser() {
    // Multi-claim fixed-point invariant: two independent claims, each with a
    // low-authority and a high-authority revision, all lexically matching.
    // Whatever selection order produces, the answer must never contain a
    // retired loser of EITHER claim — including losers whose claim keys only
    // enter the selection after reselection (the single-pass gap).
    let dir = tmpdir("fixpoint");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open");
        let mut a_low = entry("a-low", "a-art", "alpha", "", "claima");
        a_low.authority = 1;
        imp(&mut store, a_low, "topaz cinder violin the first staging position");
        let mut a_high = entry("a-high", "a-art2", "alpha", "", "claima");
        a_high.authority = 3;
        imp(&mut store, a_high, "topaz cinder violin the first authoritative position");
        let mut b_low = entry("b-low", "b-art", "alpha", "", "claimb");
        b_low.authority = 1;
        imp(&mut store, b_low, "topaz cinder violin the second staging position");
        let mut b_high = entry("b-high", "b-art2", "alpha", "", "claimb");
        b_high.authority = 3;
        imp(&mut store, b_high, "topaz cinder violin the second authoritative position");
        store.rebuild_index().expect("seed rebuild");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);
    for top_k in [1usize, 2, 3] {
        let (_, s) = post_key(&server.rest, "/v1/search", "key-alpha", json!({
            "query": "topaz cinder violin", "top_k": top_k,
        }));
        let status = s["status"].as_str().unwrap_or("");
        let passages = s["passages"].as_array().cloned().unwrap_or_default();
        assert!(!(status == "ok" && passages.is_empty()), "ok+empty structurally impossible: {s}");
        let revs: Vec<&str> = passages.iter().filter_map(|p| p["revision"].as_str()).collect();
        assert!(!revs.iter().any(|r| *r == "a-low" || *r == "b-low"),
            "no loser of any claim ships at top_k={top_k} — fixed point, not one pass: {s}");
    }
}


// ---------- DELETE /v1/revisions/:id — selective per-revision purge ----------

/// Write one backed lesson through the owner-authenticated tier-2 API; returns
/// the lesson revision id.
fn write_lesson(rest: &str, key: &str, event_id: &str, project: &str, use_when: &str, supports: &[&str]) -> String {
    let (st, body) = post_key(rest, "/v1/lessons", key, json!({
        "event_id": event_id, "project": project, "category": "task", "scope": "ops",
        "use_when": use_when,
        "check_locally": "check the assumption first",
        "what_was_tried": "tried without the check",
        "outcome": "the check prevented the failure",
        "verification_status": "observed", "supports": supports,
    }));
    assert_eq!(st, 200, "lesson accepted: {body}");
    body["revision"].as_str().expect("lesson revision").to_string()
}

#[test]
fn selective_revision_purge_leaves_sibling_lessons_intact() {
    // The retention-granularity gap this endpoint closes: two lessons in the
    // same ls-<project> stream — purging ONE must leave the sibling fully
    // retrievable while the purged one vanishes from every surface (brief,
    // citation open, tier2_meta, usage detail), across a server restart.
    let dir = tmpdir("selpurge");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open");
        imp(&mut store, entry("ev-a1", "ev-art", "alpha", "", ""), "zinc argon pendulum the backing evidence fact alpha");
        store.rebuild_index().expect("rebuild");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);
    let l1 = write_lesson(&server.rest, "key-alpha", "evt-sp-1", "alpha", "Use when ordering deploys alpha one", &["ev-a1"]);
    let l2 = write_lesson(&server.rest, "key-alpha", "evt-sp-2", "alpha", "Use when ordering deploys alpha two", &["ev-a1"]);

    // Control: both lessons in the brief.
    let (_, pre) = post_key(&server.rest, "/v1/brief", "key-alpha", json!({"project": "alpha"}));
    let pre_txt = serde_json::to_string(&pre).unwrap();
    assert!(pre_txt.contains("alpha one") && pre_txt.contains("alpha two"), "both lessons present pre-purge: {pre_txt}");

    // Citation control: deleted lesson's citation opens pre-purge.
    let store = Store::open(&db).expect("open db");
    let tok = mem_core::store::citation_token_for_revision(&store, &l1).expect("citation token for l1");
    drop(store);
    let (cst, _) = get_key(&server.rest, &format!("/v1/citations/{tok}"), "key-alpha");
    assert_eq!(cst, 200, "citation opens pre-purge");

    // The purge: exactly one revision.
    let (st, resp) = del_key(&server.rest, &format!("/v1/revisions/{l1}?reason=retention+test"), "key-alpha");
    assert_eq!(st, 200, "owner purge succeeds: {resp}");
    assert_eq!(resp["status"].as_str(), Some("deleted"));
    assert!(resp["passages_purged"].as_u64().unwrap_or(0) > 0, "passages purged count positive: {resp}");

    // Every surface of the purged lesson is gone.
    let store = Store::open(&db).expect("open db");
    assert!(!mem_core::store::revision_exists(&store, &l1), "revision row purged");
    assert!(mem_core::store::tier2_meta_row(&store, &l1).is_none(), "tier2_meta purged with the lesson");
    drop(store);
    let (cst2, _) = get_key(&server.rest, &format!("/v1/citations/{tok}"), "key-alpha");
    assert_eq!(cst2, 404, "citation open 404 after purge, got {cst2}");

    // Usage ledger rows keep their shape but user detail is redacted.
    {
        let store = Store::open(&db).expect("open db");
        let rows = mem_core::store::usage_event_rows(&store);
        for row in rows.iter().filter(|r| r.2 == l1) {
            assert!(row.5.is_empty() || row.5 == "[purged]", "usage detail redacted, got: {}", row.5);
        }
    }

    // RESTART persistence: boot a second server on the same db file.
    drop(server);
    let server2 = spawn_server(&db, &policy);
    let (_, post) = post_key(&server2.rest, "/v1/brief", "key-alpha", json!({"project": "alpha"}));
    let post_txt = serde_json::to_string(&post).unwrap();
    assert!(!post_txt.contains("alpha one"), "purged lesson stays purged across restart: {post_txt}");
    assert!(post_txt.contains("alpha two"), "sibling lesson survives selective purge intact: {post_txt}");
    let store = Store::open(&db).expect("open db post-restart");
    assert!(mem_core::store::revision_exists(&store, &l2), "sibling revision row intact after restart");
}

#[test]
fn withdrawn_revision_remains_purgeable_no_compliance_deadlock() {
    // Withdrawal hides a revision from every listing — authority keyed on
    // visibility would deadlock retention compliance. The owner withdraws,
    // then purges the now-invisible revision successfully.
    let (server, _db) = &boot("wdpurge");
    let (wst, _) = post_key(&server.rest, "/v1/revisions/alpha-private-r1/withdraw", "key-alpha", json!({"reason": "retract first"}));
    assert_eq!(wst, 200, "withdraw succeeds");
    // Confirm invisibility: the detail view no longer resolves.
    let (gst, _) = get_key(&server.rest, "/v1/revisions/alpha-private-r1", "key-alpha");
    assert_ne!(gst, 200, "withdrawn revision invisible in the owner UI surface");
    // The purge must still succeed — retention compliance cannot be deadlocked.
    let (st, resp) = del_key(&server.rest, "/v1/revisions/alpha-private-r1", "key-alpha");
    assert_eq!(st, 200, "withdrawn revision purgeable by owner: {resp}");
}

#[test]
fn intermediate_revision_purge_preserves_tombstone_chain() {
    // r1 <- r2 <- r3 all full revisions: purging intermediate r2 must not
    // resurrect r1 (the tombstone preserves supersession linkage), and
    // re-importing r2 with different bytes stays rejected forever.
    let dir = tmpdir("chainpurge");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open");
        imp(&mut store, entry("chain-r1", "chain-art", "alpha", "", ""), "chainwords antique violet the original retired line");
        let mut e2 = entry("chain-r2", "chain-art", "alpha", "", "");
        e2.supersedes = Some("chain-r1".into());
        imp(&mut store, e2, "chainwords antique violet the intermediate replacement line");
        let mut e3 = entry("chain-r3", "chain-art", "alpha", "", "");
        e3.supersedes = Some("chain-r2".into());
        imp(&mut store, e3, "chainwords antique violet the current live replacement line");
        store.rebuild_index().expect("rebuild");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);
    let (st, resp) = del_key(&server.rest, "/v1/revisions/chain-r2?reason=intermediate+purge", "key-alpha");
    assert_eq!(st, 200, "intermediate purge succeeds: {resp}");

    // r1 must not resurrect: current reads carry only the live head r3.
    let (_, search) = post_key(&server.rest, "/v1/search", "key-alpha", json!({
        "query": "chainwords antique violet line", "top_k": 3
    }));
    let stxt = serde_json::to_string(&search).unwrap();
    assert!(stxt.contains("current live replacement"), "live head still reads: {stxt}");
    assert!(!stxt.contains("original retired line"), "r1 must not resurrect after intermediate purge: {stxt}");

    // Tombstone enforcement: mismatched reimport rejected, exact bytes allowed.
    {
        let mut store = Store::open(&db).expect("open");
        let mut e = entry("chain-r2", "chain-art", "alpha", "", "");
        let diff = "completely different bytes for the intermediate id";
        e.sha256 = sha256_hex(diff.as_bytes());
        e.bytes = diff.len() as u64;
        assert!(store.import_snapshot(&e, diff.as_bytes()).is_err(), "mismatched reimport rejected via tombstone digest");
    }
}

#[test]
fn purging_backing_evidence_fails_dependent_lessons_closed() {
    // Cross-project dependency: a beta lesson grounded on alpha evidence.
    // Purging the evidence must fail the lesson CLOSED everywhere — the
    // dangling support reference means the grounding requirement can never
    // again be satisfied.
    let dir = tmpdir("failclosed");
    let db = dir.join("test.db");
    {
        let mut store = Store::open(&db).expect("open");
        imp(&mut store, entry("ev-cross", "ev-art", "alpha", "beta", ""), "garnet moth satellite the cross project backing evidence");
        store.rebuild_index().expect("rebuild");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);
    write_lesson(&server.rest, "key-beta-owner", "evt-fc-1", "beta", "Use when beta depends on alpha evidence", &["ev-cross"]);

    let (_, pre) = post_key(&server.rest, "/v1/brief", "key-beta-owner", json!({"project": "beta"}));
    assert!(serde_json::to_string(&pre).unwrap().contains("beta depends on alpha evidence"), "lesson present pre-purge: {pre}");

    let (st, resp) = del_key(&server.rest, "/v1/revisions/ev-cross?reason=evidence+retracted+entirely", "key-alpha");
    assert_eq!(st, 200, "evidence purge succeeds: {resp}");

    let (_, post) = post_key(&server.rest, "/v1/brief", "key-beta-owner", json!({"project": "beta"}));
    assert!(!serde_json::to_string(&post).unwrap().contains("beta depends on alpha evidence"),
        "dependent lesson fails closed after backing evidence purge: {post}");
    // Control: the lesson content itself still exists — it is fail-closed
    // ineligibility, not cascade deletion. Retention deletion never cascades
    // into other projects' material.
    let store = Store::open(&db).expect("open db");
    let lessons = mem_core::store::list_revisions(&store, &["beta".to_string()], "", "", "", "").expect("owner revision list");
    assert!(lessons.iter().any(|r| r.article_id.starts_with("ls-")), "dependent lesson row survives as ineligible, not cascade-deleted");
}

#[test]
fn revision_purge_authority_is_oracle_free() {
    // Cross-project owner and share recipient: oracle-free 404 — existence and
    // ownership are indistinguishable. Non-owner credential and anonymous: 403.
    let (server, _db) = &boot("purgeauth");
    // beta owner attacking alpha-owned private revision: 404, not 403.
    let (st, _) = del_key(&server.rest, "/v1/revisions/alpha-private-r1", "key-beta-owner");
    assert_eq!(st, 404, "cross-project owner gets oracle-free 404, got {st}");
    // beta non-owner key holding only read grants on the shared revision: 403 first
    // (not an owner credential at all).
    let (st2, _) = del_key(&server.rest, "/v1/revisions/alpha-shared-r1", "key-beta");
    assert_eq!(st2, 403, "non-owner credential rejected 403, got {st2}");
    // anonymous: 403.
    let (st3, _) = del_key(&server.rest, "/v1/revisions/alpha-shared-r1", "");
    assert_eq!(st3, 403, "anonymous rejected 403, got {st3}");
    // public revision, owned by nobody in this policy: 404 even for owners.
    let (st4, _) = del_key(&server.rest, "/v1/revisions/pub-r1", "key-alpha");
    assert_eq!(st4, 404, "public revision not deletable without explicit public ownership, got {st4}");
    // Owner success control.
    let (st5, _) = del_key(&server.rest, "/v1/revisions/alpha-private-r1", "key-alpha");
    assert_eq!(st5, 200, "owner purge control succeeds, got {st5}");
}

#[test]
fn revision_purge_audit_records_actor_reason_never_keys() {
    // The audit record carries the policy identity and owner-supplied reason —
    // never the raw bearer key, in the database or any response.
    let (server, db) = &boot("purgeaudit");
    let (st, resp) = del_key(&server.rest, "/v1/revisions/alpha-private-r1?reason=compliance+request+42", "key-alpha");
    assert_eq!(st, 200, "purge succeeds: {resp}");
    let store = Store::open(db).expect("open db");
    let rows = mem_core::store::audit_event_rows(&store);
    let delete_rows: Vec<_> = rows.iter().filter(|(ev, _)| ev == "delete").collect();
    assert_eq!(delete_rows.len(), 1, "exactly one delete audit event: {rows:?}");
    let detail = &delete_rows[0].1;
    assert!(detail.contains("compliance request 42"), "owner reason recorded: {detail}");
    assert!(detail.contains("laptop-a"), "policy identity recorded: {detail}");
    assert!(detail.contains("passages removed"), "purge magnitude recorded: {detail}");
    assert!(!detail.contains("key-alpha"), "raw bearer key must never persist: {detail}");
    assert!(!serde_json::to_string(&resp).unwrap().contains("key-alpha"), "response carries no key material");
}

// ---- generation-keyed query cache adversarial tests (issue #228) -----------

fn cache_stats(rest: &str) -> (u64, u64) {
    let (_, health) = get_key(rest, "/v1/health", "");
    (
        health.pointer("/search_cache/hits").and_then(Value::as_u64).unwrap_or(0),
        health.pointer("/search_cache/misses").and_then(Value::as_u64).unwrap_or(0),
    )
}

#[test]
fn soft_abstention_is_opt_in_scoped_and_cache_isolated() {
    let (server, _db) = boot("soft-abstain");
    let rest = server.rest.clone();
    // Three indexed terms bind retrieval to the private alpha passage; the
    // two absent detail terms make acceptance abstain even though eligible
    // evidence was selected. Strict mode must hide it; soft mode may expose it
    // only as explicitly uncertain insufficient_context.
    let query = "nebula harpoon fixture zzzmissing qqmissing";
    let strict_body = json!({"query": query, "as_of": "2026-01-02"});
    let soft_body = json!({"query": query, "as_of": "2026-01-02", "include_abstained_passages": true});

    let (ss, strict) = post_key(&rest, "/v1/search", "key-alpha", strict_body.clone());
    assert_eq!(ss, 200);
    assert_eq!(strict["status"], json!("insufficient_context"));
    assert_eq!(strict["confidence"], json!("insufficient_context"));
    assert_eq!(strict["passages"].as_array().map(|p| p.len()), Some(0), "strict default must stay hard-abstained: {strict}");
    assert!(strict.get("abstention_reasons").is_none(), "empty reasons are omitted from the strict wire shape");

    let (ts, soft) = post_key(&rest, "/v1/search", "key-alpha", soft_body.clone());
    assert_eq!(ts, 200);
    assert_eq!(soft["status"], json!("insufficient_context"));
    assert_eq!(soft["confidence"], json!("insufficient_context"));
    let passages = soft["passages"].as_array().expect("soft passages array");
    assert!(!passages.is_empty(), "soft mode must attach selected eligible evidence: {soft}");
    assert!(passages.iter().any(|p| p["revision"] == "alpha-private-r1"));
    assert!(soft["abstention_reasons"].as_array().is_some_and(|r| !r.is_empty()), "soft response should explain acceptance failure: {soft}");
    for p in passages {
        let token = p["citation"].as_str().expect("citation token");
        let (cs, citation) = get_key(&rest, &format!("/v1/citations/{token}"), "key-alpha");
        assert_eq!(cs, 200, "soft-abstained citation must remain openable: {citation}");
    }

    // Cache isolation: interleaving strict and soft repeats must hit only the
    // matching variant while preserving each variant's distinct payload.
    let (h0, _) = cache_stats(&rest);
    let (_, strict2) = post_key(&rest, "/v1/search", "key-alpha", strict_body);
    let (_, soft2) = post_key(&rest, "/v1/search", "key-alpha", soft_body);
    let (h1, _) = cache_stats(&rest);
    assert!(h1 >= h0 + 2, "both variants must repeat as cache hits ({h0}->{h1})");
    assert_eq!(serde_json::to_string(&strict).unwrap(), serde_json::to_string(&strict2).unwrap());
    assert_eq!(serde_json::to_string(&soft).unwrap(), serde_json::to_string(&soft2).unwrap());
    assert_ne!(serde_json::to_string(&strict2).unwrap(), serde_json::to_string(&soft2).unwrap());

    // The same soft request as beta must not receive alpha-private evidence,
    // even after alpha's soft response has populated the cache.
    let (bs, beta) = post_key(&rest, "/v1/search", "key-beta", json!({"query": query, "as_of": "2026-01-02", "include_abstained_passages": true}));
    assert_eq!(bs, 200);
    assert!(!serde_json::to_string(&beta).unwrap().contains("alpha-private-r1"), "soft abstention must never widen visibility: {beta}");
}

#[test]
fn soft_abstention_delivers_wide_top_k_while_qa_stays_capped() {
    let dir = tmpdir("soft-wide-topk");
    let db = dir.join("test.db");
    seed(&db);
    {
        let mut store = Store::open(&db).expect("open wide db");
        let extras = [
            "lighthouse anchor marble cactus violin compass",
            "orchard glacier velvet trumpet saddle ember",
            "paperclip mosaic thunder walnut ribbon comet",
            "sapphire kettle foxglove lantern asphalt sonnet",
            "bricklayer octave juniper hammock satellite pepper",
            "watercolor anvil cinnamon lantern falcon mosaic",
            "typewriter basil mercury campbell orchard thunder",
            "spongebarrow mandolin quartz juniper cobalt harvest",
            "cartographer bonsai trumpet velvet glacier magnet",
            "tambourine algebra willow orchard nickel prism",
            "helicopter nutmeg sapphire crater violin pollen",
            "microscope cedar tumbleweed rocket lattice walnut",
        ];
        for (i, words) in extras.iter().enumerate() {
            imp(
                &mut store,
                entry(
                    &format!("alpha-wide-r{i}"),
                    &format!("alpha-wide-{i}"),
                    "alpha",
                    "",
                    &format!("wideclaim{i}"),
                ),
                &format!("nebula harpoon fixture alpha operations {words}"),
            );
        }
        store.rebuild_index().expect("wide rebuild");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);
    let rest = server.rest.clone();
    let query = "nebula harpoon fixture zzzmissing qqmissing";

    let (_, strict) = post_key(&rest, "/v1/search", "key-alpha", json!({"query": query, "as_of": "2026-01-02", "top_k": 10}));
    assert_eq!(strict["status"], json!("insufficient_context"));
    assert_eq!(strict["passages"].as_array().map(|p| p.len()), Some(0), "strict wide retrieval remains hard-abstained: {strict}");

    let (_, soft) = post_key(&rest, "/v1/search", "key-alpha", json!({"query": query, "as_of": "2026-01-02", "top_k": 10, "include_abstained_passages": true}));
    assert_eq!(soft["status"], json!("insufficient_context"));
    assert_eq!(soft["confidence"], json!("insufficient_context"));
    let passages = soft["passages"].as_array().expect("soft passages");
    assert_eq!(passages.len(), 10, "soft mode must still deliver every requested eligible passage even though QA verification is capped at three: {soft}");
    assert!(passages.iter().any(|p| p["revision"].as_str().is_some_and(|r| r.starts_with("alpha-wide-r"))), "wide alpha revisions should be represented: {soft}");

    let (_, value) = get_key(&rest, "/v1/value?project=alpha", "key-alpha");
    assert!(
        value["examples"].as_array().is_some_and(|examples| examples.iter().any(|e| e["via"] == json!("search-soft-abstained"))),
        "soft-abstained delivery must be distinguishable in value telemetry: {value}"
    );
}

#[test]
fn query_cache_miss_is_counted_exactly_once_per_uncached_query() {
    // F11 regression: the handler probes the cache twice per query
    // (optimistic pre-lock, then the double-checked post-lock recheck).
    // When both lookups counted misses, one uncached query registered
    // misses=2 — inflating the miss rate exactly 2x and making the cache
    // telemetry useless for capacity and latency analysis.
    let (server, _db) = boot("qcache-missonce");
    let rest = server.rest.clone();
    let body = json!({"query": "zebra quasar lantern", "as_of": "2026-01-02"});
    let (h0, m0) = cache_stats(&rest);
    let (s1, _r1) = post_key(&rest, "/v1/search", "key-alpha", body.clone());
    assert_eq!(s1, 200);
    let (h1, m1) = cache_stats(&rest);
    assert_eq!((h1 - h0, m1 - m0), (0, 1), "one uncached search must register EXACTLY one miss, zero hits (hits {h0}->{h1}, misses {m0}->{m1})");
    let (s2, _r2) = post_key(&rest, "/v1/search", "key-alpha", body);
    assert_eq!(s2, 200);
    let (h2, m2) = cache_stats(&rest);
    assert_eq!((h2 - h0, m2 - m0), (1, 1), "the identical repeat registers one hit and no further miss (hits {h0}->{h2}, misses {m0}->{m2})");
}

#[test]
fn query_cache_hit_is_byte_identical_and_counted() {
    let (server, _db) = boot("qcache-hit");
    let rest = server.rest.clone();
    let body = json!({"query": "zebra quasar lantern", "as_of": "2026-01-02"});
    let (s1, r1) = post_key(&rest, "/v1/search", "key-alpha", body.clone());
    let (h0, _m0) = cache_stats(&rest);
    let (s2, r2) = post_key(&rest, "/v1/search", "key-alpha", body);
    let (h1, _m1) = cache_stats(&rest);
    assert_eq!(s1, 200);
    assert_eq!(s2, 200);
    assert_eq!(
        serde_json::to_string(&r1).unwrap(),
        serde_json::to_string(&r2).unwrap(),
        "a cache hit must be byte-identical to the miss it replays"
    );
    assert!(h1 > h0, "the repeat read must register as a cache hit (hits {h0} -> {h1})");
}

#[test]
fn query_cache_never_crosses_project_boundaries() {
    let (server, _db) = boot("qcache-xproj");
    let rest = server.rest.clone();
    // alpha-private content is visible to key-alpha only. Populate the cache
    // with alpha's read, then issue the byte-identical query as beta.
    let body = json!({"query": "nebula harpoon fixture", "as_of": "2026-01-02"});
    let (sa, ra) = post_key(&rest, "/v1/search", "key-alpha", body.clone());
    assert_eq!(sa, 200);
    let alpha_revs: Vec<String> = ra["passages"].as_array().map(|ps| {
        ps.iter().filter_map(|p| p["revision"].as_str().map(String::from)).collect()
    }).unwrap_or_default();
    assert!(alpha_revs.iter().any(|r| r == "alpha-private-r1"),
        "control: alpha must see its private revision, got {alpha_revs:?}");
    let (h0, _) = cache_stats(&rest);
    let (sb, rb) = post_key(&rest, "/v1/search", "key-beta", body);
    let (h1, _) = cache_stats(&rest);
    assert_eq!(sb, 200);
    // beta's read must NOT be a cache hit of alpha's entry — the resolved
    // project sets differ, so the keys differ.
    assert_eq!(h1, h0, "cross-project reads must never hit another caller's entry (hits {h0} -> {h1})");
    let beta_body = serde_json::to_string(&rb).unwrap();
    assert!(!beta_body.contains("alpha-private-r1"),
        "beta must never receive alpha's private revision — cached or otherwise");
    // And the responses must genuinely differ: serving alpha's entry to beta
    // would be exactly the confused-deputy leak this test exists to kill.
    assert_ne!(
        serde_json::to_string(&ra).unwrap(),
        beta_body,
        "beta's response must not be alpha's cached entry"
    );
}

#[test]
fn query_cache_invalidates_immediately_on_mutation() {
    let (server, _db) = boot("qcache-inval");
    let rest = server.rest.clone();
    let body = json!({"query": "zebra quasar lantern", "as_of": "2026-01-02"});
    let (_, r1) = post_key(&rest, "/v1/search", "key-alpha", body.clone());
    // Confirm the entry is cached: a repeat is a hit.
    let (h0, _) = cache_stats(&rest);
    let (_, _) = post_key(&rest, "/v1/search", "key-alpha", body.clone());
    let (h1, _) = cache_stats(&rest);
    assert!(h1 > h0, "control: repeat read hits the cache");

    // Mutate: correct the revision. The very next identical read must reflect
    // the mutation — no TTL, no propagation delay.
    let (sc, corrected) = post_key(&rest, "/v1/revisions/alpha-shared-r1/correct", "key-alpha", json!({
        "new_text": "zebra quasar lantern the cache-invalidation corrected deployment rule",
        "expected_revision_id": "alpha-shared-r1",
        "reason": "cache invalidation probe",
        // Explicit effective window: corrections default effective_from to
        // the wall-clock today, which is AFTER this test's fixed 2026-01-02
        // read horizon — without this the correction is legitimately
        // not-yet-visible at as_of and the test proves nothing.
        "effective_from": "2026-01-01",
    }));
    assert_eq!(sc, 200, "correction accepted: {corrected}");
    let (h2, _) = cache_stats(&rest);
    let (_, r2) = post_key(&rest, "/v1/search", "key-alpha", body.clone());
    let (h3, _) = cache_stats(&rest);
    assert_eq!(h3, h2, "the post-correction read must MISS the pre-correction entry");
    assert_ne!(
        serde_json::to_string(&r1).unwrap(),
        serde_json::to_string(&r2).unwrap(),
        "post-correction results must differ from the pre-correction cached entry"
    );

    // Same for revocation: cache populated again by r2's miss — hmm, r2 was
    // inserted. A repeat hits; then revoke; the next read must miss.
    let (_, _) = post_key(&rest, "/v1/search", "key-alpha", body.clone());
    let (h4, _) = cache_stats(&rest);
    let (sr, _) = post_key(&rest, "/v1/revisions/alpha-shared-r1/revoke", "key-alpha", json!({"project": "alpha"}));
    assert!(sr == 200 || sr == 204, "revoke accepted: {sr}");
    let (_, _) = post_key(&rest, "/v1/search", "key-alpha", body.clone());
    let (h5, _) = cache_stats(&rest);
    assert_eq!(h5, h4, "the post-revocation read must MISS — revocation invalidates instantly");

    // And deletion: purge the corrected revision and confirm a miss.
    let correction_rev = corrected["revision"].as_str().expect("correction revision").to_string();
    let (_, _) = post_key(&rest, "/v1/search", "key-alpha", body.clone());
    let (h6, _) = cache_stats(&rest);
    let (sd, _) = del_key(&rest, &format!("/v1/revisions/{correction_rev}"), "key-alpha");
    assert_eq!(sd, 200, "delete accepted");
    let (_, _) = post_key(&rest, "/v1/search", "key-alpha", body);
    let (h7, _) = cache_stats(&rest);
    assert_eq!(h7, h6, "the post-deletion read must MISS — deletion invalidates instantly");
}

#[test]
fn query_cache_key_is_injective_over_project_sets() {
    // Project identity is now sequence-shaped end-to-end. Comma-bearing names
    // are invalid at the import boundary, so the historical ["a,b"] versus
    // ["a","b"] cache-key collision shape cannot be constructed at all.
    let dir = tmpdir("qcache-comma-reject");
    let db = dir.join("test.db");
    let mut store = Store::open(&db).expect("open seed db");
    let text = "mercury vortex cipher the comma project confidential operations secret";
    let mut e = entry("comma-secret-r1", "comma-art", "a,b", "", "");
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    assert!(store.import_snapshot(&e, text.as_bytes()).is_err(), "comma-bearing project names must be rejected");
}

#[test]
fn search_and_citation_use_the_same_exact_resolved_project_list() {
    let (server, _db) = boot("exact-projects");
    let rest = server.rest.clone();
    let (st, search) = post_key(&rest, "/v1/search", "key-multi", json!({"query": "copper willow anvil"}));
    assert_eq!(st, 200, "multi-project search succeeds: {search}");
    let passage = search["passages"].as_array().and_then(|ps| {
        ps.iter().find(|p| p["revision"].as_str() == Some("beta-r1")).cloned()
    }).expect("the beta half of the exact resolved list must retrieve beta-r1");
    let token = passage["citation"].as_str().expect("citation token");
    let (cst, citation) = get_key(&rest, &format!("/v1/citations/{token}"), "key-multi");
    assert_eq!(cst, 200, "citation authorization must use the same project sequence as search: {citation}");

    let (ast, alpha_search) = post_key(&rest, "/v1/search", "key-alpha", json!({"query": "copper willow anvil"}));
    assert_eq!(ast, 200);
    assert!(!alpha_search.to_string().contains("beta-r1"), "control: alpha-only must not see beta-private evidence");
}

#[test]
fn comma_project_names_are_rejected_over_tier2_http() {
    let (server, _db) = boot("comma-tier2");
    let (st, body) = post_key(&server.rest, "/v1/lessons", "key-alpha", json!({
        "event_id": "comma-project", "project": "bad,project", "category": "task", "scope": "ops",
        "use_when": "Use when validating project identity",
        "check_locally": "check the project name",
        "what_was_tried": "submitted a comma-bearing project",
        "outcome": "rejected",
        "verification_status": "observed", "supports": []
    }));
    assert_eq!(st, 400, "comma project must be a validation error, got {st}: {body}");
    assert!(body["error"].as_str().unwrap_or("").contains("commas"), "error should state the comma rule: {body}");
}

#[test]
fn storage_failure_in_eligibility_and_citations_returns_500_not_fake_results() {
    let (server, db) = boot("failclosed-http");
    let rest = server.rest.clone();
    // Break the support table beneath the live server. This is an operator/
    // storage corruption drill: the service must surface HTTP 500, never
    // synthesize public access, grounded support, or an honest abstention.
    let (_, pre) = post_key(&rest, "/v1/search", "key-alpha", json!({"query": "zebra quasar lantern"}));
    let token = pre["passages"].as_array().and_then(|ps| ps.first()).and_then(|p| p["citation"].as_str()).expect("pre-corruption citation token").to_string();
    let corruption = mem_core::store::Store::open(&db).expect("core corruption connection");
    mem_core::store::test_drop_supports_table(&corruption);
    drop(corruption);

    let (cs, citation) = get_key(&rest, &format!("/v1/citations/{token}"), "key-alpha");
    assert_eq!(cs, 500, "citation open must fail closed with HTTP 500, got {cs}: {citation}");
    assert!(!citation.to_string().contains("alpha-shared-r1"), "error response must not carry restricted content");

    let (ss, search) = post_key(&rest, "/v1/search", "key-alpha", json!({"query": "zebra quasar lantern"}));
    assert_eq!(ss, 500, "search must fail closed with HTTP 500, got {ss}: {search}");
    assert!(!search.to_string().contains("alpha-shared-r1"), "error response must not carry restricted content");

    let (_, control) = post_key(&rest, "/v1/search", "key-alpha", json!({"query": "cobalt ember spindle"}));
    assert!(!control.to_string().contains("pub-r1"), "no content may leak through a broken-supports response");
}

#[test]
fn write_receipts_report_truthful_index_status_never_rebuilt() {
    // PR #229 review: hot-path rebuilds are gone, so "rebuilt" is never a
    // truthful receipt label. Status must reflect actual committed state.
    let (server, _db) = boot("truthful-status");
    let rest = server.rest.clone();
    let (sc, receipt) = post_key(&rest, "/v1/checkpoints", "key-alpha", json!({
        "event_id": "cp-truth-1", "project": "alpha",
        "objective": "truthful status probe objective",
        "completed_work": "truthful status probe completed work body",
        "verification_status": "unverified",
    }));
    assert_eq!(sc, 200, "checkpoint accepted: {receipt}");
    let status = receipt["index_status"].as_str().expect("index_status present");
    assert_ne!(status, "rebuilt", "nothing was rebuilt — the label is never truthful post-#228");
    assert!(
        status == "incremental" || status == "lexical-only-no-embedder" || status == "degraded-embedding-incomplete",
        "status must be one of the truthful states, got {status}"
    );
    // The harness spawns the server with cwd = workspace root, so the server
    // sees the embedder exactly when the artifact files exist in the repo —
    // the test-process OnceLock is NOT a valid proxy (different cwd). Derive
    // the expectation from artifact presence, which decides server-side
    // resolution identically.
    let model_dir = mem_brand::env_var("EMBEDDER_MODEL_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| workspace_root().join("fixtures/embedder-model"));
    let artifacts_present = model_dir.join("model-int8.onnx").exists();
    let expected = if artifacts_present { "incremental" } else { "lexical-only-no-embedder" };
    assert_eq!(
        status, expected,
        "status must agree with the server's actual embedder configuration (artifacts present: {artifacts_present})"
    );
}



/// Auth compatibility: the same protected endpoint (`POST /v1/events/use` —
/// outcome reporting requires a recognized credential, so it exercises the
/// full resolution chain) succeeds identically with the canonical
/// `X-Api-Key` header and `Authorization: Bearer`, rejects missing/invalid
/// keys identically regardless of which header form is used — and no longer
/// honors the pre-rename `X-Ganesh-Key` header.
#[test]
fn auth_header_compatibility() {
    let (server, _db) = boot("authcompat");
    let body = json!({"revision": "alpha-shared-r1", "project": "alpha", "outcome": "used"});
    let url = format!("{}/v1/events/use", server.rest);

    let send = |header: Option<(&str, &str)>| -> u16 {
        let mut req = ureq::post(&url);
        if let Some((name, value)) = header {
            req = req.set(name, value);
        }
        match req.send_json(body.clone()) {
            Ok(r) => r.status(),
            Err(ureq::Error::Status(code, _)) => code,
            Err(_) => 599,
        }
    };

    // Both credential forms authenticate key-alpha identically.
    assert_eq!(send(Some(("X-Api-Key", "key-alpha"))), 200, "canonical header");
    assert_eq!(send(Some(("authorization", "Bearer key-alpha"))), 200, "bearer header");

    // An invalid key is rejected identically through every form.
    for (name, value) in [("X-Api-Key", "key-nope"), ("authorization", "Bearer key-nope")] {
        assert_eq!(send(Some((name, value))), 401, "invalid key via {name}");
    }

    // No credential at all is rejected identically.
    assert_eq!(send(None), 401, "missing key rejected");

    // The pre-rename legacy header is not a credential: a valid key presented
    // only through `X-Ganesh-Key` authenticates nothing.
    assert_eq!(send(Some(("X-Ganesh-Key", "key-alpha"))), 401, "legacy header no longer honored");
}
