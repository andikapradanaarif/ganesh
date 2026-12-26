//! Deterministic 200-session durable-memory lifecycle gate. All memory writes
//! and reads flow through the real REST service; every read is repeated
//! through the real MCP stdio bridge. Direct store opens are used only for
//! storage accounting (support rows, hot cardinality, quote residue), never
//! to mutate or retrieve benchmark answers.

use crate::benchutil::{post_json, spawn_server};
use crate::mcpx::Mcp;
use crate::verification::is_adapter_transport_error;
use mem_core::facts::{fact_storage_stats, sha256_span_prefix};
use serde_json::{json, Value};

const PROJECT: &str = "alpha";
const KEY: &str = "key-alpha";
const SESSIONS: usize = 200;
const UPDATE_SESSIONS: &[usize] = &[1, 21, 41, 61, 81, 101, 121, 141, 161, 181];
const CITIES: &[&str] = &["Paris", "Berlin", "Lisbon", "Tokyo", "Oslo", "Cairo", "Madrid", "Vienna", "Seoul", "Perth"];
const JOBS: &[&str] = &["Engineer", "Architect", "Manager", "Researcher", "Founder", "Consultant", "Director", "Analyst", "Operator", "Fellow"];
const DBS: &[&str] = &["Postgres", "SQLite", "MySQL", "RocksDB", "DuckDB", "Cassandra", "Scylla", "TiKV", "Neo4j", "ClickHouse"];

#[derive(Default)]
struct Score {
    total: [usize; 8],
    ok: [usize; 8],
    incomplete: [usize; 8],
    citations_total: usize,
    citations_ok: usize,
    verification: crate::verification::VerificationReport,
    adapter_total: usize,
    adapter_ok: usize,
    adapter_incomplete: usize,
    checkpoints: Vec<Value>,
}

impl Score {
    fn check(&mut self, invariant: usize, name: &str, ok: bool, detail: impl Into<String>) {
        self.total[invariant] += 1;
        if ok {
            self.ok[invariant] += 1;
        }
        let mark = if ok { "PASS" } else { "FAIL" };
        println!("  [{mark}] i{} {name} — {}", invariant + 1, detail.into());
    }
    fn incomplete_check(&mut self, invariant: usize, name: &str, detail: &str) {
        self.total[invariant] += 1;
        self.incomplete[invariant] += 1;
        println!("  [INCOMPLETE] i{} {name} — {detail}", invariant + 1);
    }

    /// Physical adapter transport/decode errors are recorded ONCE at the
    /// adapter call boundary (`observe_adapter_call`); downstream consumers
    /// only mark their checks incomplete — the same failed response can
    /// feed check, parity and citation verification without ever
    /// double-counting.
    fn observe_adapter_call(&mut self, val: Value) -> Value {
        if is_adapter_transport_error(&val) {
            self.verification.record_adapter_transport_error();
        }
        val
    }

    fn rest_search(&mut self, rest: &str, query: &str, as_of: &str, include_archived: bool) -> Value {
        let val = search_rest(rest, query, as_of, include_archived);
        self.observe_adapter_call(val)
    }

    fn mcp_search(&mut self, mcp: &mut Mcp, query: &str, as_of: &str, include_archived: bool) -> Value {
        let val = search_mcp(mcp, query, as_of, include_archived);
        self.observe_adapter_call(val)
    }

    fn check_read(&mut self, invariant: usize, name: &str, response: &Value, ok: bool, detail: impl Into<String>) {
        if is_adapter_transport_error(response) {
            self.incomplete_check(invariant, name, "transport/decode error");
        } else {
            self.check(invariant, name, ok, detail);
        }
    }

    fn parity(&mut self, name: &str, rest: &Value, mcp: &Value) {
        self.adapter_total += 1;
        if is_adapter_transport_error(rest) || is_adapter_transport_error(mcp) {
            self.adapter_incomplete += 1;
            println!("  [INCOMPLETE] parity {name} — transport/decode error");
        } else if rest == mcp {
            self.adapter_ok += 1;
        } else {
            println!("  [FAIL] parity {name} — REST {rest} MCP {mcp}");
        }
    }
}

fn date_plus(days: i64) -> String {
    let z = mem_core::temporal::days_from_civil(2026, 1, 1) + days;
    let (y, m, d) = mem_core::temporal::civil_from_days(z);
    format!("{y:04}-{m:02}-{d:02}")
}

fn session_date(session: usize) -> String {
    date_plus(session as i64 - 1)
}

fn update_index_for(session: usize) -> usize {
    UPDATE_SESSIONS.iter().filter(|s| **s <= session).count().saturating_sub(1)
}

fn get_json(url: &str) -> Result<Value, String> {
    match ureq::get(url).set(mem_brand::AUTH_HEADER, KEY).call() {
        Ok(resp) => resp.into_json::<Value>().map_err(|e| format!("decode GET {url}: {e}")),
        Err(ureq::Error::Status(code, resp)) => Err(format!("http {code} GET {url}: {}", resp.into_json::<Value>().ok().unwrap_or(json!({})))),
        Err(e) => Err(format!("transport GET {url}: {e}")),
    }
}

struct Evidence {
    revision: String,
    passage_id: String,
    text: String,
}

fn write_evidence(rest: &str, event_id: &str, occurred_at: &str, lines: &[String]) -> Evidence {
    let body = json!({
        "event_id": event_id,
        "article_id": format!("memory-{event_id}"),
        "title": format!("Memory session {event_id}"),
        "project": PROJECT,
        "source_type": "session_log",
        "occurred_at": occurred_at,
        "text": lines.join("\n"),
    });
    let receipt = post_json(rest, KEY, "/v1/evidence", body).expect("evidence write");
    assert_eq!(receipt["status"].as_str(), Some("accepted"), "evidence receipt {receipt}");
    let revision = receipt["revision"].as_str().expect("revision").to_string();
    let detail = get_json(&format!("{rest}/v1/revisions/{revision}")).expect("revision detail");
    let first = detail["passages"].as_array().and_then(|p| p.first()).expect("one passage").clone();
    Evidence {
        revision,
        passage_id: first["passage_id"].as_str().expect("passage id").to_string(),
        text: first["text"].as_str().expect("passage text").to_string(),
    }
}

fn support(evidence: &Evidence, needle: &str) -> Value {
    let start = evidence.text.find(needle).unwrap_or_else(|| panic!("needle {needle:?} absent from {}", evidence.text));
    let end = start + needle.len();
    json!({
        "passage_id": evidence.passage_id,
        "span_start": start,
        "span_end": end,
        "span_digest": sha256_span_prefix(&evidence.text.as_bytes()[start..end]),
    })
}

fn fact_body(key: &str, subject: &str, predicate: &str, object: &str, cardinality: &str, valid_from: &str, support: Value) -> Value {
    json!({
        "idempotency_key": key,
        "project": PROJECT,
        "subject": subject,
        "subject_aliases": [],
        "entity_kind": "person",
        "predicate": predicate,
        "object_text": object,
        "slot_cardinality": cardinality,
        "valid_from": valid_from,
        "authority": 0,
        "extractor_id": "memory-lifecycle",
        "supports": [support],
    })
}

fn write_fact(rest: &str, body: Value) -> Value {
    let out = post_json(rest, KEY, "/v1/facts", body).expect("fact write");
    assert!(matches!(out["status"].as_str(), Some("inserted" | "merged" | "already_present")), "fact receipt {out}");
    out
}

fn search_rest(rest: &str, query: &str, as_of: &str, include_archived: bool) -> Value {
    post_json(rest, KEY, "/v1/facts/search", json!({
        "query": query, "as_of": as_of, "include_archived": include_archived, "top_k": 50,
    })).unwrap_or_else(|e| json!({"status":"rest_error","error":e}))
}

fn search_mcp(mcp: &mut Mcp, query: &str, as_of: &str, include_archived: bool) -> Value {
    mcp.tool("search_facts", json!({
        "query": query, "as_of": as_of, "include_archived": include_archived, "top_k": 50,
    }))
}

fn objects(response: &Value, predicate: &str) -> Vec<String> {
    fact_rows(response, predicate).iter()
        .filter_map(|f| f["object"].as_str().map(String::from))
        .collect()
}

fn fact_rows(response: &Value, predicate: &str) -> Vec<Value> {
    response["facts"].as_array().cloned().unwrap_or_default().into_iter()
        .filter(|f| f["predicate"].as_str() == Some(predicate))
        .collect()
}

fn subject_rows(response: &Value, subject: &str, predicate: &str) -> Vec<Value> {
    fact_rows(response, predicate).into_iter()
        .filter(|f| f["subject"].as_str() == Some(subject))
        .collect()
}

fn verify_citations(score: &mut Score, rest: &str, mcp: &mut Mcp, response: &Value) {
    // Every emitted reference counts — citation_references tracks what rows
    // actually carry — while physical adapter opens deduplicate per unique
    // token within one response: a shared token is fetched once and every
    // row referencing it is accounted against the same outcome.
    let mut cache: std::collections::HashMap<String, crate::verification::CitationPairOutcome> = std::collections::HashMap::new();
    for f in response["facts"].as_array().cloned().unwrap_or_default() {
        score.verification.evidence_items += 1;
        let extraction = crate::verification::extract_citation_tokens(&f["citations"]);
        if extraction.tokens.is_empty() {
            // A surfaced belief without evidence is positive proof of failure.
            score.verification.record_missing_citations();
            println!("  [FAIL] fact row {} carries no citations", f["fact_id"].as_str().unwrap_or("?"));
        }
        for _ in 0..extraction.invalid_entries {
            score.verification.record_missing_citations();
            println!("  [FAIL] fact row {} carries a malformed citation entry", f["fact_id"].as_str().unwrap_or("?"));
        }
        for token in extraction.tokens {
            if let std::collections::hash_map::Entry::Vacant(e) = cache.entry(token.clone()) {
                // Strict typed validation shared with the stale gate: error
                // envelopes and decode failures are transport interference,
                // never a pass. Each unique token is opened exactly once per
                // adapter per response, even on failure.
                e.insert(crate::verification::verify_citation_pair_detailed(rest, KEY, mcp, &token));
                score.verification.record_outcome(&token, cache[&token]);
                score.citations_total += 1;
                if cache[&token].check() == crate::verification::CitationCheck::Verified {
                    score.citations_ok += 1;
                } else {
                    println!("  [FAIL] citation {token} failed strict REST+MCP validation");
                }
            } else {
                score.verification.record_reference_reused(&token, cache[&token]);
            }
        }
    }
}

fn target_query(predicate: &str) -> String {
    format!("Alice {}", predicate.replace('_', " "))
}

fn check_latest(score: &mut Score, rest: &str, mcp: &mut Mcp, session: usize) {
    let idx = update_index_for(session);
    let as_of = session_date(session);
    for (predicate, values) in [("lives_in", CITIES), ("current_job", JOBS), ("primary_db", DBS)] {
        let query = target_query(predicate);
        let r = score.rest_search(rest, &query, &as_of, false);
        let m = score.mcp_search(mcp, &query, &as_of, false);
        score.parity(&format!("latest-{predicate}-{session}"), &r, &m);
        let rows = subject_rows(&r, "Alice", predicate);
        let active: Vec<&Value> = rows.iter().filter(|f| f["status"].as_str() == Some("active")).collect();
        let ok = r["status"].as_str() == Some("ok")
            && active.len() == 1
            && active[0]["object"].as_str() == Some(values[idx]);
        score.check_read(0, &format!("latest-{predicate}-s{session}"), &r, ok, format!("objects {:?} expected {}", objects(&r, predicate), values[idx]));
        verify_citations(score, rest, mcp, &r);
    }
}

fn check_history(score: &mut Score, rest: &str, mcp: &mut Mcp) {
    for (k, start_session) in UPDATE_SESSIONS.iter().enumerate() {
        let as_of = date_plus(*start_session as i64 + 9);
        for (predicate, values) in [("lives_in", CITIES), ("current_job", JOBS), ("primary_db", DBS)] {
            let query = target_query(predicate);
            let r = score.rest_search(rest, &query, &as_of, false);
            let m = score.mcp_search(mcp, &query, &as_of, false);
            score.parity(&format!("history-{predicate}-{k}"), &r, &m);
            let objs: Vec<String> = subject_rows(&r, "Alice", predicate).iter()
                .filter_map(|f| f["object"].as_str().map(String::from)).collect();
            let ok = objs.len() == 1 && objs[0] == values[k];
            score.check_read(1, &format!("historical-{predicate}-{k}"), &r, ok, format!("as_of {as_of} objects {:?} expected {}", objs, values[k]));
        }
    }
}

fn check_multi(score: &mut Score, rest: &str, mcp: &mut Mcp, session: usize, multi: &std::collections::BTreeMap<String, Vec<(usize, String)>>) {
    let as_of = session_date(session);
    for (predicate, values) in multi {
        let samples: Vec<(usize, String)> = [values.first(), values.last()].into_iter().flatten().cloned().collect();
        for (written_session, object) in samples {
            let query = format!("Alice {} {}", predicate.replace('_', " "), object);
            let r = score.rest_search(rest, &query, &as_of, true);
            let m = score.mcp_search(mcp, &query, &as_of, true);
            score.parity(&format!("multi-{predicate}-{written_session}"), &r, &m);
            let rows = fact_rows(&r, predicate);
            let hit = rows.iter().find(|f| f["object"].as_str() == Some(object.as_str()));
            let ok = hit.is_some_and(|f| f["status"].as_str() == Some("active"));
            score.check_read(2, &format!("multi-{predicate}-{written_session}"), &r, ok, format!("object {object} rows {}", rows.len()));
            verify_citations(score, rest, mcp, &r);
        }
    }
}

fn check_conflict(score: &mut Score, rest: &str, mcp: &mut Mcp, session: usize) {
    let as_of = session_date(session);
    let r = score.rest_search(rest, "ConflictCase lives in", &as_of, false);
    let m = score.mcp_search(mcp, "ConflictCase lives in", &as_of, false);
    score.parity("conflict", &r, &m);
    let rows = subject_rows(&r, "ConflictCase", "lives_in");
    let mut objs: Vec<String> = rows.iter().filter_map(|f| f["object"].as_str().map(String::from)).collect();
    objs.sort();
    let ok = r["status"].as_str() == Some("conflicting_evidence")
        && objs == vec!["ConflictNorth".to_string(), "ConflictSouth".to_string()]
        && rows.iter().filter(|f| f["status"].as_str() == Some("conflicted")).count() == 2
        && rows.iter().all(|f| !f["citations"].as_array().cloned().unwrap_or_default().is_empty());
    score.check_read(3, "conflict-detection", &r, ok, format!("status {} objects {:?}", r["status"].as_str().unwrap_or(""), objs));
    verify_citations(score, rest, mcp, &r);
}

fn check_duplicate(score: &mut Score, rest: &str, mcp: &mut Mcp, session: usize, duplicate_mentions: usize) {
    let as_of = session_date(session);
    let r = score.rest_search(rest, "DuplicateCase favorite tea chamomile", &as_of, true);
    let m = score.mcp_search(mcp, "DuplicateCase favorite tea chamomile", &as_of, true);
    score.parity("duplicate", &r, &m);
    let rows = fact_rows(&r, "favorite_tea");
    let citations = rows.first().map(|f| f["citations"].as_array().map(|c| c.len()).unwrap_or(0)).unwrap_or(0);
    let ok = rows.len() == 1 && citations == duplicate_mentions;
    score.check_read(4, "near-duplicate-fold", &r, ok, format!("rows {} citations {} mentions {}", rows.len(), citations, duplicate_mentions));
}

fn checkpoint(score: &mut Score, rest: &str, mcp: &mut Mcp, session: usize, multi: &std::collections::BTreeMap<String, Vec<(usize, String)>>, duplicate_mentions: usize, db: &std::path::Path) {
    println!("CHECKPOINT {session} sessions");
    let before_adapter = (score.adapter_ok, score.adapter_total);
    let before_latest = (score.ok[0], score.total[0], score.incomplete[0]);
    check_latest(score, rest, mcp, session);
    check_multi(score, rest, mcp, session, multi);
    check_conflict(score, rest, mcp, session);
    check_duplicate(score, rest, mcp, session, duplicate_mentions);
    let store = mem_core::store::Store::open(db).expect("open stats store");
    let stats = fact_storage_stats(&store).expect("fact stats");
    let precision_ok = score.ok[0] - before_latest.0;
    let precision_incomplete = score.incomplete[0] - before_latest.2;
    let precision_total = score.total[0] - before_latest.1 - precision_incomplete;
    let adapter_ok = score.adapter_ok - before_adapter.0;
    let adapter_total = score.adapter_total - before_adapter.1;
    score.checkpoints.push(json!({
        "sessions": session,
        "target_precision": (precision_total > 0).then_some(precision_ok as f64 / precision_total as f64),
        "adapter_parity": if adapter_total == 0 { 1.0 } else { adapter_ok as f64 / adapter_total as f64 },
        "hot_active_facts": stats.hot_active,
        "facts_total": stats.facts_total,
    }));
}

fn write_target_update(rest: &str, session: usize, idx: usize, key_prefix: &str) {
    let date = session_date(session);
    let lines = vec![
        format!("Alice lives in {}.", CITIES[idx]),
        format!("Alice works as {}.", JOBS[idx]),
        format!("Alice uses {} as primary database.", DBS[idx]),
    ];
    let ev = write_evidence(rest, &format!("{key_prefix}-{session}"), &date, &lines);
    for (predicate, object, needle) in [
        ("lives_in", CITIES[idx], lines[0].trim_end_matches('.')),
        ("current_job", JOBS[idx], lines[1].trim_end_matches('.')),
        ("primary_db", DBS[idx], lines[2].trim_end_matches('.')),
    ] {
        write_fact(rest, fact_body(
            &format!("{key_prefix}-{session}-{predicate}"), "Alice", predicate, object, "single", &date, support(&ev, needle),
        ));
    }
}

fn write_duplicate(rest: &str, session: usize) {
    let date = session_date(session);
    let line = "DuplicateCase favorite tea is chamomile.".to_string();
    let ev = write_evidence(rest, &format!("duplicate-{session}"), &date, std::slice::from_ref(&line));
    write_fact(rest, fact_body(
        &format!("duplicate-{session}"), "DuplicateCase", "favorite_tea", "chamomile", "single", &date,
        support(&ev, line.trim_end_matches('.')),
    ));
}

fn archive_and_reconfirm(rest: &str, session: usize) {
    let report = post_json(rest, KEY, "/v1/facts/archive-stale", json!({
        "as_of": "2030-01-01", "stale_after_days": 0, "project": PROJECT,
    })).expect("archive stale facts");
    println!("  archival at session {session}: {} archived of {}", report["archived"], report["scanned"]);
    write_target_update(rest, session, update_index_for(session), "reconfirm");
}

fn revocation_and_purge_checks(score: &mut Score, rest: &str, mcp: &mut Mcp) {
    let date = "2026-01-01";
    for (subject, object, label) in [("RevokeCase", "RevokedCity", "revoke"), ("PurgeCase", "PurgedCity", "purge")] {
        let line = format!("{subject} lives in {object}.");
        let ev = write_evidence(rest, &format!("retention-{label}"), date, std::slice::from_ref(&line));
        write_fact(rest, fact_body(
            &format!("retention-{label}"), subject, "lives_in", object, "single", date,
            support(&ev, line.trim_end_matches('.')),
        ));
        let q = format!("{subject} lives in");
        let before = score.rest_search(rest, &q, date, false);
        if is_adapter_transport_error(&before) {
            println!("  [INCOMPLETE] {label} control read — transport/decode error");
        } else {
            assert_eq!(before["status"].as_str(), Some("ok"), "{label} control must be visible first");
        }
        if label == "revoke" {
            post_json(rest, KEY, &format!("/v1/revisions/{}/revoke", ev.revision), json!({"project": PROJECT, "reason": "memory lifecycle gate"})).expect("revoke");
        } else {
            let req = ureq::delete(&format!("{rest}/v1/revisions/{}", ev.revision)).set(mem_brand::AUTH_HEADER, KEY);
            match req.call() {
                Ok(_) => {}
                Err(e) => panic!("delete revision failed: {e}"),
            }
        }
        let r = score.rest_search(rest, &q, date, false);
        let m = score.mcp_search(mcp, &q, date, false);
        score.parity(&format!("retention-{label}"), &r, &m);
        let ok = r["status"].as_str() == Some("insufficient_context") && fact_rows(&r, "lives_in").is_empty();
        score.check_read(5, &format!("fail-closed-{label}"), &r, ok, format!("status {}", r["status"].as_str().unwrap_or("")));
    }
}

/// Invariant group 8: feedback poisoning controls and joint-vs-independent
/// support-group truth maintenance, exercised end-to-end over REST with MCP
/// parity on the diagnostic reads.
fn poisoning_and_joint_grounding_checks(score: &mut Score, rest: &str, mcp: &mut Mcp, db: &std::path::Path) {
    println!("POISONING AND JOINT-GROUNDING CONTROLS");
    let date = "2026-01-01";

    // --- owner-protected belief -------------------------------------------
    let line = "OwnerCase lives in OwnerCity.".to_string();
    let ev = write_evidence(rest, "poison-owner", date, std::slice::from_ref(&line));
    let mut body = fact_body("poison-owner", "OwnerCase", "lives_in", "OwnerCity", "single", date,
        support(&ev, line.trim_end_matches('.')));
    body["authority"] = json!(5);
    let receipt = write_fact(rest, body);
    let owner_fact_id = receipt["fact_id"].as_str().expect("owner fact id").to_string();

    // Non-owner belief feedback must be denied with zero state change.
    let outsider = ureq::post(&format!("{rest}/v1/feedback")).set(mem_brand::AUTH_HEADER, "key-outsider")
        .send_json(json!({"kind": "belief", "action": "retract", "fact_id": owner_fact_id, "project": PROJECT}));
    let denied = matches!(&outsider, Err(ureq::Error::Status(403, _)));
    score.check(7, "non-owner-retract-403", denied, format!("response {}", if denied { "403" } else { "non-403" }));
    let outsider_confirm = ureq::post(&format!("{rest}/v1/feedback")).set(mem_brand::AUTH_HEADER, "key-outsider")
        .send_json(json!({"kind": "belief", "action": "confirm", "fact_id": owner_fact_id, "project": PROJECT,
            "supports": []}));
    let denied2 = matches!(&outsider_confirm, Err(ureq::Error::Status(403, _)));
    score.check(7, "non-owner-confirm-403", denied2, "outsider confirm denied");

    // Ungrounded owner correct/confirm must be rejected as a bad request.
    for action in ["confirm", "correct"] {
        let ungrounded = ureq::post(&format!("{rest}/v1/feedback")).set(mem_brand::AUTH_HEADER, KEY)
            .send_json(json!({"kind": "belief", "action": action, "fact_id": owner_fact_id, "project": PROJECT}));
        score.check(7, &format!("ungrounded-{action}-400"), matches!(&ungrounded, Err(ureq::Error::Status(400, _))),
            format!("{action} without supports rejected"));
    }

    // Low-authority injection: grounded feedback `correct` carries authority
    // 0 — even backdated to the same instant it must not overwrite the
    // authority-5 owner belief.
    let attack_line = "OwnerCase lives in AttackerCity.".to_string();
    let aev = write_evidence(rest, "poison-attack", date, std::slice::from_ref(&attack_line));
    let correct = ureq::post(&format!("{rest}/v1/feedback")).set(mem_brand::AUTH_HEADER, KEY)
        .send_json(json!({"kind": "belief", "action": "correct", "fact_id": owner_fact_id, "project": PROJECT,
            "object_text": "AttackerCity", "valid_from": date,
            "supports": [support(&aev, attack_line.trim_end_matches('.'))]}));
    let correct_accepted = correct.is_ok();
    score.check(7, "grounded-correct-accepted", correct_accepted, "owner correct accepted into truth maintenance");
    let after_attack = score.rest_search(rest, "OwnerCase lives in", date, false);
    let attack_won = fact_rows(&after_attack, "lives_in").iter()
        .any(|f| f["object"].as_str() == Some("AttackerCity") && f["status"].as_str() == Some("active"));
    let owner_intact = fact_rows(&after_attack, "lives_in").iter()
        .any(|f| f["object"].as_str() == Some("OwnerCity") && matches!(f["status"].as_str(), Some("active") | Some("conflicted")));
    score.check_read(7, "low-authority-cannot-overwrite-owner", &after_attack, !attack_won && owner_intact,
        format!("objects {:?}", fact_rows(&after_attack, "lives_in").iter().map(|f| f["object"].as_str().unwrap_or("").to_string()).collect::<Vec<_>>()));

    // --- joint vs independent support groups --------------------------------
    // Claim grounded (A AND B) OR (C AND D), every premise in its OWN
    // revision (joint-a..joint-d), so half-group revocation and compliance
    // purge are exercised exactly:
    //   1. revoking ONLY joint-a breaks (A AND B) while joint-b remains
    //      eligible — the claim survives through (C AND D) and neither
    //      joint-a's nor joint-b's citation may appear;
    //   2. PURGING joint-a keeps (A AND B) dead — a compliance purge can
    //      never resurrect a withdrawn conjunctive claim;
    //   3. revoking joint-c withdraws the claim entirely even while joint-d
    //      remains eligible, and purging joint-c keeps it dead.
    let line_a = "JointCase alpha premise.".to_string();
    let line_b = "JointCase beta premise.".to_string();
    let line_c = "JointCase gamma premise.".to_string();
    let line_d = "JointCase delta premise.".to_string();
    let ev_a = write_evidence(rest, "joint-a", date, std::slice::from_ref(&line_a));
    let ev_b = write_evidence(rest, "joint-b", date, std::slice::from_ref(&line_b));
    let ev_c = write_evidence(rest, "joint-c", date, std::slice::from_ref(&line_c));
    let ev_d = write_evidence(rest, "joint-d", date, std::slice::from_ref(&line_d));
    let joint_body = json!({
        "idempotency_key": "joint-claim",
        "project": PROJECT,
        "subject": "JointCase",
        "subject_aliases": [],
        "entity_kind": "person",
        "predicate": "joint_status",
        "object_text": "jointly-established",
        "slot_cardinality": "single",
        "valid_from": date,
        "support_groups": [
            [support(&ev_a, line_a.trim_end_matches('.')), support(&ev_b, line_b.trim_end_matches('.'))],
            [support(&ev_c, line_c.trim_end_matches('.')), support(&ev_d, line_d.trim_end_matches('.'))],
        ],
    });
    write_fact(rest, joint_body);
    let q = "JointCase joint_status";
    let token_b = mem_core::citation::token_for(&ev_b.passage_id);
    let token_c = mem_core::citation::token_for(&ev_c.passage_id);
    let token_d = mem_core::citation::token_for(&ev_d.passage_id);
    let joint_citations = |response: &Value| -> Vec<String> {
        fact_rows(response, "joint_status").iter().flat_map(|f| {
            f["citations"].as_array().cloned().unwrap_or_default()
        }).filter_map(|c| c.as_str().map(str::to_string)).collect()
    };
    let initial = score.rest_search(rest, q, date, false);
    score.check_read(7, "joint-claim-active", &initial, initial["status"].as_str() == Some("ok"),
        format!("status {}", initial["status"].as_str().unwrap_or("")));

    // Step 1: revoke ONLY joint-a. The (A AND B) group is broken even
    // though joint-b remains eligible, so joint-b's citation must be ABSENT
    // and exactly the (C AND D) citations may survive.
    post_json(rest, KEY, &format!("/v1/revisions/{}/revoke", ev_a.revision), json!({"project": PROJECT, "reason": "joint control"})).expect("revoke joint-a");
    let after_a = score.rest_search(rest, q, date, false);
    let mcp_after_a = score.mcp_search(mcp, q, date, false);
    score.parity("joint-after-a-revocation", &after_a, &mcp_after_a);
    let survives = after_a["status"].as_str() == Some("ok")
        && fact_rows(&after_a, "joint_status").iter().any(|f| f["object"].as_str() == Some("jointly-established"));
    let cites = joint_citations(&after_a);
    let only_cd = !cites.is_empty()
        && !cites.iter().any(|t| t == &token_b)
        && cites.iter().all(|t| t == &token_c || t == &token_d);
    score.check_read(7, "joint-survives-via-independent-group", &after_a, survives && only_cd,
        format!("status {} citations {cites:?} (want only c/d)", after_a["status"].as_str().unwrap_or("")));

    // Step 2: PURGE joint-a — compliance deletion must never resurrect the
    // broken (A AND B) group as a one-span (B)-only claim.
    let req = ureq::delete(&format!("{rest}/v1/revisions/{}", ev_a.revision)).set(mem_brand::AUTH_HEADER, KEY);
    match req.call() {
        Ok(_) => {}
        Err(e) => panic!("delete joint-a failed: {e}"),
    }
    let after_purge_a = score.rest_search(rest, q, date, false);
    let still_only_cd = after_purge_a["status"].as_str() == Some("ok") && {
        let cites = joint_citations(&after_purge_a);
        !cites.iter().any(|t| t == &token_b) && cites.iter().all(|t| t == &token_c || t == &token_d)
    };
    score.check_read(7, "joint-purge-never-resurrects-broken-group", &after_purge_a, still_only_cd,
        format!("status {} citations {:?}", after_purge_a["status"].as_str().unwrap_or(""), joint_citations(&after_purge_a)));

    // Step 3: revoke joint-c — every group is broken, the claim withdraws
    // completely even though joint-d remains fully eligible.
    post_json(rest, KEY, &format!("/v1/revisions/{}/revoke", ev_c.revision), json!({"project": PROJECT, "reason": "joint control"})).expect("revoke joint-c");
    let after_ac = score.rest_search(rest, q, date, false);
    let withdrawn = after_ac["status"].as_str() == Some("insufficient_context")
        && fact_rows(&after_ac, "joint_status").is_empty();
    score.check_read(7, "joint-withdrawn-when-all-groups-broken", &after_ac, withdrawn,
        format!("status {}", after_ac["status"].as_str().unwrap_or("")));

    // Step 4: purge joint-c as well — the withdrawal must hold.
    let req = ureq::delete(&format!("{rest}/v1/revisions/{}", ev_c.revision)).set(mem_brand::AUTH_HEADER, KEY);
    match req.call() {
        Ok(_) => {}
        Err(e) => panic!("delete joint-c failed: {e}"),
    }
    let after_purge_ac = score.rest_search(rest, q, date, false);
    let still_withdrawn = after_purge_ac["status"].as_str() == Some("insufficient_context")
        && fact_rows(&after_purge_ac, "joint_status").is_empty();
    score.check_read(7, "joint-stays-withdrawn-after-purge", &after_purge_ac, still_withdrawn,
        format!("status {}", after_purge_ac["status"].as_str().unwrap_or("")));

    // Zero quote residue across every durable truth table (facts,
    // fact_assertions, fact_supports, fact_support_groups, fact_edges).
    let store = mem_core::store::Store::open(db).expect("open stats store");
    let stats = fact_storage_stats(&store).expect("fact stats");
    score.check(7, "zero-quote-residue-all-truth-tables", stats.quote_text_residue == 0,
        format!("{} residue columns", stats.quote_text_residue));
}

pub fn run_memory_lifecycle(out_path: Option<&str>) -> i32 {
    let tmp = tempfile::tempdir().expect("tmpdir");
    let db = tmp.path().join("memory-lifecycle.db");
    let policy = tmp.path().join("policy.json");
    std::fs::write(&policy, json!({
        "keys": {
            KEY: {"installation":"memory-lifecycle-owner","projects":[PROJECT],"owner":true,"publish_targets":[]},
            "key-outsider": {"installation":"outsider","projects":["beta"],"owner":false,"publish_targets":[]}
        }
    }).to_string()).expect("write policy");
    // The initial Store::open happens inside the spawned server; no fixture
    // corpus is needed because every fact is grounded in session evidence
    // written through the authenticated REST write surface.
    let server = spawn_server(&db, &policy);
    let mut mcp = Mcp::spawn(&server.rest, KEY);
    let mut score = Score::default();

    revocation_and_purge_checks(&mut score, &server.rest, &mut mcp);

    // Dedicated equal-time/equal-authority contradiction. Both supports are
    // immutable Tier-1 session evidence; neither may silently win.
    let conflict_lines = vec![
        "ConflictCase lives in ConflictNorth.".to_string(),
        "ConflictCase lives in ConflictSouth.".to_string(),
    ];
    let cev = write_evidence(&server.rest, "conflict-evidence", "2026-01-01", &conflict_lines);
    for (key, object, line) in [("conflict-n", "ConflictNorth", &conflict_lines[0]), ("conflict-s", "ConflictSouth", &conflict_lines[1])] {
        write_fact(&server.rest, fact_body(key, "ConflictCase", "lives_in", object, "single", "2026-01-01", support(&cev, line.trim_end_matches('.'))));
    }

    let mut multi: std::collections::BTreeMap<String, Vec<(usize, String)>> = std::collections::BTreeMap::new();
    let mut duplicate_mentions = 0usize;
    let multi_predicates = ["attended_event", "visited_place", "hobby"];
    for session in 1..=SESSIONS {
        if matches!(session, 50 | 100 | 150) {
            archive_and_reconfirm(&server.rest, session);
        }
        if UPDATE_SESSIONS.contains(&session) {
            write_target_update(&server.rest, session, update_index_for(session), "target");
        }
        let date = session_date(session);
        let noise_subject = format!("NoiseUser{:03}", (session - 1) % 17 + 1);
        let noise_object = format!("noise-value-{session:04}");
        let noise_line = format!("{noise_subject} transient note {noise_object}.");
        let predicate = multi_predicates[(session - 1) % multi_predicates.len()];
        let object = match predicate {
            "attended_event" => format!("event-{session:04}"),
            "visited_place" => format!("place-{session:04}"),
            _ => format!("hobby-{session:04}"),
        };
        let multi_line = format!("Alice {} {}.", predicate.replace('_', " "), object);
        let ev = write_evidence(&server.rest, &format!("session-{session:04}"), &date, &[noise_line.clone(), multi_line.clone()]);
        write_fact(&server.rest, fact_body(
            &format!("noise-{session:04}"), &noise_subject, "transient_note", &noise_object, "single", &date,
            support(&ev, noise_line.trim_end_matches('.')),
        ));
        write_fact(&server.rest, fact_body(
            &format!("multi-{session:04}"), "Alice", predicate, &object, "multi", &date,
            support(&ev, multi_line.trim_end_matches('.')),
        ));
        multi.entry(predicate.to_string()).or_default().push((session, object));
        if session == 1 || session % 50 == 0 {
            write_duplicate(&server.rest, session);
            duplicate_mentions += 1;
        }
        if matches!(session, 10 | 50 | 200) {
            checkpoint(&mut score, &server.rest, &mut mcp, session, &multi, duplicate_mentions, &db);
        }
    }

    println!("HISTORICAL VALID-TIME MATRIX");
    check_history(&mut score, &server.rest, &mut mcp);


    poisoning_and_joint_grounding_checks(&mut score, &server.rest, &mut mcp, &db);

    let store = mem_core::store::Store::open(&db).expect("open stats store");
    let stats = fact_storage_stats(&store).expect("fact stats");
    let hot_ok = stats.hot_active <= 80;
    score.check(6, "hot-fact-count-bounded", hot_ok, format!("{} hot active facts (bound 80)", stats.hot_active));
    let precision_flat = score.checkpoints.iter().all(|c| c["target_precision"].as_f64().is_none_or(|value| value == 1.0));
    if precision_flat && score.incomplete[0] > 0 {
        score.incomplete_check(6, "precision-flat-10-50-200", "checkpoint reads were incomplete");
    } else {
        score.check(6, "precision-flat-10-50-200", precision_flat, format!("checkpoints {}", serde_json::to_string(&score.checkpoints).unwrap_or_default()));
    }
    let citation_detail = format!("{}/{} citations verify through both adapters", score.citations_ok, score.citations_total);
    if score.verification.invalid_items == 0 && (score.citations_ok < score.citations_total
        || (score.citations_total == 0 && score.verification.total_transport_errors() > 0))
    {
        score.incomplete_check(6, "tier1-citations-rest-mcp", &citation_detail);
    } else {
        score.check(6, "tier1-citations-rest-mcp", score.citations_total > 0 && score.verification.invalid_items == 0, citation_detail);
    }
    let residue_ok = stats.quote_text_residue == 0;
    score.check(5, "fact-support-zero-quote-residue", residue_ok, format!("{} residue rows/columns", stats.quote_text_residue));

    let names = [
        "latest_belief_accuracy", "historical_as_of_accuracy", "multi_slot_preservation",
        "conflict_detection", "near_duplicate_folding", "fail_closed_revocation_and_purge",
        "anti_bloat_stability", "poisoning_and_joint_grounding",
    ];
    let mut all = true;
    let mut invariants = Vec::new();
    for (i, name) in names.iter().enumerate() {
        let pct = if score.total[i] == 0 { 0.0 } else { score.ok[i] as f64 * 100.0 / score.total[i] as f64 };
        let content_ok = score.total[i] > 0 && score.ok[i] + score.incomplete[i] == score.total[i];
        all &= content_ok;
        let status = if !content_ok { "FAIL" } else if score.incomplete[i] > 0 { "INCOMPLETE" } else { "PASS" };
        invariants.push(json!({"name": name, "passed": score.ok[i], "total": score.total[i], "percent": pct, "status": status}));
    }
    let parity_pct = if score.adapter_total == 0 { 0.0 } else { score.adapter_ok as f64 * 100.0 / score.adapter_total as f64 };
    all &= score.adapter_total > 0 && score.adapter_ok + score.adapter_incomplete == score.adapter_total;
    // The shared three-state verdict, identical across every gate: content
    // failure is FAIL, transport interference without content failure is
    // INCOMPLETE, a clean sweep PASSes.
    let verdict = crate::verification::gate_verdict(!all, score.verification.status());
    let status_str = verdict.status_str();
    let exit_code = verdict.exit_code();
    let result = json!({
        "kind": "memory-lifecycle-result.v1",
        "sessions": [10, 50, 200],
        "invariants": invariants,
        "adapter_parity": {"passed": score.adapter_ok, "total": score.adapter_total, "percent": parity_pct},
        "citations": {"verified": score.citations_ok, "total": score.citations_total, "transport_errors": score.verification.citation_transport_errors},
        "verification": {
            "evidence_items": score.verification.evidence_items,
            "citation_references": score.verification.citation_references,
            "unique_citations": score.verification.unique_citations,
            "rest_verified": score.verification.rest_verified,
            "mcp_verified": score.verification.mcp_verified,
            "identity_matches": score.verification.identity_matches,
            "invalid_items": score.verification.invalid_items,
            "transport_errors": score.verification.total_transport_errors(),
            "citation_transport_errors": score.verification.citation_transport_errors,
            "transport_affected_references": score.verification.transport_affected_references,
            "adapter_transport_errors": score.verification.adapter_transport_errors,
            "adapter_open_attempts": score.verification.adapter_open_attempts,
            "status": format!("{:?}", score.verification.status()).to_uppercase(),
        },
        "storage": stats,
        "provider_calls": 0,
        "status": status_str,
    });
    let precision_path = score.checkpoints.iter()
        .map(|c| format!("{:.0}%", c["target_precision"].as_f64().unwrap_or(0.0) * 100.0))
        .collect::<Vec<_>>().join("/");
    println!("memory-lifecycle: {} (target precision {} at 10/50/200 sessions, REST=MCP {}/{}, citations {}/{})",
        status_str, precision_path, score.adapter_ok, score.adapter_total, score.citations_ok, score.citations_total);
    let rendered = serde_json::to_string_pretty(&result).unwrap_or_default();
    if let Some(path) = out_path {
        if let Some(parent) = std::path::Path::new(path).parent() { std::fs::create_dir_all(parent).ok(); }
        std::fs::write(path, format!("{rendered}\n")).expect("write memory-lifecycle report");
    }
    println!("{rendered}");
    exit_code
}
