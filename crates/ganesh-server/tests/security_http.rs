//! HTTP integration tests for the security & contract final-fix round:
//! bearer-key non-exposure across every response surface and the audit
//! record, ownership-keyed mutation authority on all four mutating owner
//! endpoints, selective revocation end-to-end, and the mandatory
//! optimistic-concurrency precondition on corrections.
//!
//! One shared server per test binary run: ONNX model load dominates spawn
//! cost, and every section below is order-independent against its own
//! seeded revisions.

use ganesh_core::citation::sha256_hex;
use ganesh_core::store::Store;
use ganesh_core::types::ManifestEntry;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};

fn workspace_root() -> std::path::PathBuf {
    std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..").canonicalize().expect("workspace root")
}

fn tmpdir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("ganesh-sectest-{tag}-{}-{nanos}", std::process::id()));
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
    let mut child = Command::new(env!("CARGO_BIN_EXE_ganesh-server"))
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
        req = req.set("X-Ganesh-Key", key);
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
        req = req.set("X-Ganesh-Key", key);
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
        req = req.set("X-Ganesh-Key", key);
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
    let mut stmt = store.conn.prepare("SELECT revision, author FROM revisions").expect("prepare");
    let rows: Vec<(String, String)> = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .expect("query")
        .filter_map(|r| r.ok())
        .collect();
    for (rev, author) in &rows {
        assert!(!author.contains("key-alpha") && !author.contains("key-beta"),
            "revisions.author of {rev} must be the non-secret actor label, got {author:?}");
    }
    let correction_author = rows.iter().find(|(r, _)| *r == correction_rev).map(|(_, a)| a.clone());
    assert_eq!(correction_author.as_deref(), Some("laptop-a"),
        "correction authorship is the installation label, not the key");

    let mut astmt = store.conn.prepare("SELECT event, detail FROM audit_events").expect("prepare");
    let arows: Vec<(String, String)> = astmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .expect("query")
        .filter_map(|r| r.ok())
        .collect();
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
        (format!("/v1/revisions/alpha-shared-r1/correct"), "correct"),
        (format!("/v1/revisions/alpha-shared-r1/withdraw"), "withdraw"),
        (format!("/v1/revisions/alpha-shared-r1/revoke"), "revoke"),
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
        store.conn.execute(
            "UPDATE revisions SET author = 'key-alpha' WHERE revision = 'alpha-shared-r1'",
            [],
        ).expect("seed vulnerable author");
        store.conn.execute(
            "INSERT INTO audit_events (ts, event, revision, detail) VALUES ('2026-01-01', 'correct', 'alpha-shared-r1', 'owner key-alpha corrected alpha-shared-r1: pre-fix write')",
            [],
        ).expect("seed vulnerable audit");
    }
    let policy = write_policy(&dir);
    let server = spawn_server(&db, &policy);

    // After startup migration, no row anywhere carries raw key material.
    let store = Store::open(&db).expect("open db");
    let author: String = store.conn.query_row(
        "SELECT author FROM revisions WHERE revision = 'alpha-shared-r1'", [], |r| r.get(0),
    ).expect("author row");
    assert_eq!(author, "laptop-a", "pre-fix author redacted to the installation label");
    let detail: String = store.conn.query_row(
        "SELECT detail FROM audit_events WHERE revision = 'alpha-shared-r1' AND event = 'correct'", [], |r| r.get(0),
    ).expect("audit row");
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
        store.conn.execute(
            "INSERT INTO audit_events (rowid, ts, event, revision, detail) VALUES (901, '2026-01-01', 'correct', 'alpha-shared-r1', 'exact key-alpha here')",
            [],
        ).expect("exact token row");
        store.conn.execute(
            "INSERT INTO audit_events (rowid, ts, event, revision, detail) VALUES (902, '2026-01-01', 'correct', 'alpha-shared-r1', 'decoy key-alphabet must survive')",
            [],
        ).expect("decoy suffix row");
        store.conn.execute(
            "INSERT INTO audit_events (rowid, ts, event, revision, detail) VALUES (903, '2026-01-01', 'correct', 'alpha-shared-r1', 'decoy xkey-alpha must survive')",
            [],
        ).expect("decoy prefix row");
        store.conn.execute(
            "INSERT INTO audit_events (rowid, ts, event, revision, detail) VALUES (904, '2026-01-01', 'correct', 'alpha-shared-r1', 'punctuated key-alpha, redacted')",
            [],
        ).expect("punctuation row");
    }
    let policy = write_policy(&dir);
    let _server = spawn_server(&db, &policy);

    let store = Store::open(&db).expect("open db");
    let detail = |rowid: i64| -> String {
        store.conn.query_row("SELECT detail FROM audit_events WHERE rowid = ?1", rusqlite::params![rowid], |r| r.get(0)).expect("row")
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
        let emb: i64 = store.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap_or(0);
        let passages: i64 = store.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0)).unwrap_or(-1);
        assert_eq!(emb, passages, "first boot establishes completeness");
        assert!(emb > 0, "non-vacuous precondition");
        store.conn.execute("DELETE FROM kv_meta WHERE key IN ('embed_dim', 'embed_model')", []).expect("strip watermark");
        store.conn.execute("DELETE FROM embeddings", []).expect("strip embeddings");
    }
    let before: i64 = {
        let store = Store::open(&db).expect("open");
        store.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap_or(-1)
    };
    assert_eq!(before, 0, "precondition: no embeddings before server start");

    let _server = spawn_server(&db, &policy);

    let after: i64 = {
        let store = Store::open(&db).expect("open");
        store.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap_or(-1)
    };
    assert!(after > 0, "startup must re-establish embedding validity, got {after}");
    let watermark: Option<String> = {
        let store = Store::open(&db).expect("open");
        store.conn.query_row("SELECT value FROM kv_meta WHERE key = 'embed_dim'", [], |r| r.get(0)).ok()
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
        let emb_before: i64 = store.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap();
        let passages: i64 = store.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0)).unwrap();
        assert_eq!(emb_before, passages, "first boot establishes completeness");
        store.conn.execute(
            "DELETE FROM embeddings WHERE rowid IN (SELECT rowid FROM embeddings LIMIT 2)", [],
        ).expect("drop partial rows");
        let remaining: i64 = store.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap();
        assert!(remaining < passages, "precondition: partial embeddings");
        // Watermarks are correct — this is the state watermark comparison cannot see.
        let dim: Option<String> = store.conn.query_row("SELECT value FROM kv_meta WHERE key = 'embed_dim'", [], |r| r.get(0)).ok();
        assert!(dim.is_some(), "precondition: watermark present");
    }
    let _server = spawn_server(&db, &policy);

    let store = Store::open(&db).expect("open db");
    let emb: i64 = store.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap();
    let passages: i64 = store.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0)).unwrap();
    assert_eq!(emb, passages, "startup must restore completeness: {emb}/{passages}");
}

#[test]
fn startup_rebuilds_when_embedding_blob_malformed() {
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
        let emb_before: i64 = store.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap();
        let passages: i64 = store.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0)).unwrap();
        assert_eq!(emb_before, passages, "first boot establishes completeness");
        store.conn.execute(
            "UPDATE embeddings SET vector = substr(vector, 1, length(vector) - 4) WHERE rowid IN (SELECT rowid FROM embeddings LIMIT 1)",
            [],
        ).expect("truncate one blob");
    }
    let _server = spawn_server(&db, &policy);

    let store = Store::open(&db).expect("open db");
    let dim: usize = store.conn.query_row("SELECT value FROM kv_meta WHERE key = 'embed_dim'", [], |r| r.get::<_, String>(0))
        .ok().and_then(|v| v.parse().ok()).expect("watermark");
    let malformed: i64 = store.conn.query_row(
        "SELECT COUNT(*) FROM embeddings WHERE length(vector) != ?1", rusqlite::params![(dim * 4) as i64], |r| r.get(0),
    ).unwrap();
    assert_eq!(malformed, 0, "no malformed rows may survive startup");
    let emb: i64 = store.conn.query_row("SELECT COUNT(*) FROM embeddings", [], |r| r.get(0)).unwrap();
    let passages: i64 = store.conn.query_row("SELECT COUNT(*) FROM passages", [], |r| r.get(0)).unwrap();
    assert_eq!(emb, passages, "completeness restored alongside well-formedness");
}
