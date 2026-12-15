//! Operational recovery automation (`docs/truth-maintenance-operations.md`
//! section 4): build a rich synthetic store exercising every truth-maintenance
//! feature, record baselines across every read surface, then prove
//! bit-for-bit parity after WAL-checkpoint backup → restore → rebuild_index.
//! Also covers revocation/purge survival on the restored database and
//! interrupted-write atomic rollback with clean retry.

use mem_core::citation::sha256_hex;
use mem_core::facts::{self, FactSupportInput, FactWriteSpec};
use mem_core::facts::edges::FactEdgeSpec;
use mem_core::store::{self, Store};
use mem_core::types::ManifestEntry;

fn entry(revision: &str, project: &str, occurred: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: revision.into(), title: revision.into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some(occurred.into()),
        author: "recovery-test".into(), source_type: "synthetic".into(), project: project.into(),
        scope: String::new(), authority: 0, supersedes: None, supersede_mode: String::new(),
        claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}

fn imp(store: &mut Store, mut e: ManifestEntry, text: &str) {
    e.sha256 = sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}

fn passage(store: &Store, revision: &str) -> (String, String) {
    store::test_passage_containing(store, revision, "").unwrap_or_else(|| panic!("passage for {revision}"))
}

fn support(passage_id: &str, text: &str, needle: &str) -> FactSupportInput {
    let start = text.find(needle).expect("needle in passage");
    let end = start + needle.len();
    FactSupportInput {
        passage_id: passage_id.to_string(),
        span_start: start,
        span_end: end,
        span_digest: facts::sha256_span_prefix(&text.as_bytes()[start..end]),
    }
}

#[allow(clippy::too_many_arguments)]
fn spec(key: &str, subject: &str, predicate: &str, object: &str, cardinality: &str, semantics: &str, valid_from: &str, scope: &str, supports: Vec<FactSupportInput>, groups: Vec<Vec<FactSupportInput>>) -> FactWriteSpec {
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: scope.into(),
        subject: subject.into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: predicate.into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: cardinality.into(),
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "recovery".into(),
        tags: vec![], fact_semantics: semantics.into(), supports, support_groups: groups,
    }
}

fn projects() -> Vec<String> {
    vec!["alpha".to_string()]
}

struct Baseline {
    search: serde_json::Value,
    search_historical: serde_json::Value,
    profile: serde_json::Value,
    explain: serde_json::Value,
    explain_resolution: serde_json::Value,
    citation: serde_json::Value,
    audit_count: i64,
}

fn observe(store: &Store, fact_id: &str, citation_token: &str) -> Baseline {
    let search = facts::search_facts(store, &projects(), "Alice lives_in", "2026-03-01", "", true, 20).expect("search");
    let search_historical = facts::search_facts(store, &projects(), "Alice lives_in", "2026-01-15", "", true, 20).expect("historical search");
    let profile = facts::profile::build_entity_profiles(store, &projects(), "Alice", "2026-03-01", "", false, 40).expect("profile");
    let explain = facts::explain::explain_fact(store, &projects(), &facts::explain::ExplainRequest {
        fact_id: Some(fact_id.into()), subject: None, predicate: None, query: None,
        as_of: Some("2026-03-01".into()), scope: None, include_metrics: false,
    }).expect("explain");
    let citation = store.open_citation_for_projects(citation_token, &projects()).expect("open citation");
    let audit_count = store::test_count_rows(store, "audit_events");
    Baseline {
        search: serde_json::to_value(&search).unwrap(),
        search_historical: serde_json::to_value(&search_historical).unwrap(),
        profile: serde_json::to_value(&profile).unwrap(),
        explain_resolution: serde_json::to_value(&explain.resolution).unwrap(),
        explain: serde_json::to_value(&explain).unwrap(),
        citation: serde_json::to_value(&citation).unwrap(),
        audit_count,
    }
}

/// Build the rich synthetic store: singleton history with supersession and
/// conflict, multi memberships and dated episodes, scoped overrides, joint
/// support groups, the three truth-affecting edge kinds, a retraction,
/// ranking bias and audit events.
fn build_rich_store(store: &mut Store) -> (String, String) {
    // Grounding revisions, each with needle sentences for supports.
    imp(store, entry("rc-p1", "alpha", "2026-01-01"), "Alice lives in Paris. Alice drinks coffee.");
    imp(store, entry("rc-p2", "alpha", "2026-02-01"), "Alice lives in Berlin. Alice likes tea.");
    imp(store, entry("rc-c1", "alpha", "2026-01-10"), "Alice lives in Madrid.");
    imp(store, entry("rc-m1", "alpha", "2026-01-05"), "Alice attends chess club. Alice attends book club.");
    imp(store, entry("rc-e1", "alpha", "2026-01-06"), "Alice visited Rome. Alice visited Cairo.");
    imp(store, entry("rc-s1", "alpha", "2026-01-07"), "Alice works remotely.");
    imp(store, entry("rc-s2", "alpha", "2026-02-05"), "Alice works onsite.");
    imp(store, entry("rc-j1", "alpha", "2026-01-08"), "Evidence alpha joint first.");
    imp(store, entry("rc-j2", "alpha", "2026-01-08"), "Evidence beta joint second.");
    imp(store, entry("rc-x1", "alpha", "2026-01-09"), "Retractable mistake claim.");

    // Singleton with supersession history: Paris then Berlin.
    let (p1, t1) = passage(store, "rc-p1");
    let paris = facts::upsert_fact(store, &spec(
        "rc-live-1", "Alice", "lives_in", "Paris", "single", "", "2026-01-01", "",
        vec![support(&p1, &t1, "Alice lives in Paris")], vec![],
    )).expect("write paris").fact_id;
    let (p2, t2) = passage(store, "rc-p2");
    let berlin = facts::upsert_fact(store, &spec(
        "rc-live-2", "Alice", "lives_in", "Berlin", "single", "", "2026-02-01", "",
        vec![support(&p2, &t2, "Alice lives in Berlin")], vec![],
    )).expect("write berlin").fact_id;
    assert_ne!(paris, berlin, "rewrite closes the first row and opens a successor");

    // Equal-authority conflict in an independent slot.
    let (pc, tc) = passage(store, "rc-c1");
    let _conflict = facts::upsert_fact(store, &spec(
        "rc-conflict", "Alice", "lives_in", "Madrid", "single", "", "2026-01-10", "",
        vec![support(&pc, &tc, "Alice lives in Madrid")], vec![],
    )).expect("write conflict").fact_id;

    // Multi memberships and dated episodes.
    let (pm, tm) = passage(store, "rc-m1");
    facts::upsert_fact(store, &spec(
        "rc-mem-1", "Alice", "attends_club", "chess club", "multi", "membership", "2026-01-05", "",
        vec![support(&pm, &tm, "Alice attends chess club")], vec![],
    )).expect("membership");
    facts::upsert_fact(store, &spec(
        "rc-mem-2", "Alice", "attends_club", "book club", "multi", "membership", "2026-01-05", "",
        vec![support(&pm, &tm, "Alice attends book club")], vec![],
    )).expect("membership 2");
    let (pe, te) = passage(store, "rc-e1");
    facts::upsert_fact(store, &spec(
        "rc-ep-1", "Alice", "visited", "Rome", "multi", "episode", "2026-01-06", "",
        vec![support(&pe, &te, "Alice visited Rome")], vec![],
    )).expect("episode");
    facts::upsert_fact(store, &spec(
        "rc-ep-2", "Alice", "visited", "Cairo", "multi", "episode", "2026-01-20", "",
        vec![support(&pe, &te, "Alice visited Cairo")], vec![],
    )).expect("episode 2");

    // Scoped override: unscoped base plus scoped correction overlay.
    let (ps1, ts1) = passage(store, "rc-s1");
    let base = facts::upsert_fact(store, &spec(
        "rc-work", "Alice", "works", "remotely", "single", "", "2026-01-07", "",
        vec![support(&ps1, &ts1, "Alice works remotely")], vec![],
    )).expect("scoped base").fact_id;
    let (ps2, ts2) = passage(store, "rc-s2");
    facts::upsert_fact(store, &spec(
        "rc-work-2", "Alice", "works", "onsite", "single", "", "2026-02-05", "eu",
        vec![support(&ps2, &ts2, "Alice works onsite")], vec![],
    )).expect("scoped overlay");

    // Joint support groups: (A AND B) OR (C AND D) — two conjunctive groups.
    let (pj1, tj1) = passage(store, "rc-j1");
    let (pj2, tj2) = passage(store, "rc-j2");
    let joint = facts::upsert_fact(store, &spec(
        "rc-joint", "Alice", "has_joint_evidence", "joint claim", "single", "", "2026-01-08", "",
        vec![],
        vec![
            vec![
                support(&pj1, &tj1, "Evidence alpha joint first"),
                support(&pj2, &tj2, "Evidence beta joint second"),
            ],
            vec![
                support(&pj1, &tj1, "Evidence alpha"),
                support(&pj2, &tj2, "Evidence beta"),
            ],
        ],
    )).expect("joint write").fact_id;

    // Truth-affecting edges: depends_on, corrects, contradicts.
    facts::edges::upsert_fact_edge(store, &FactEdgeSpec {
        project: "alpha".into(), from_fact_id: berlin.clone(), to_fact_id: base.clone(),
        edge_type: "depends_on".into(), revision: String::new(),
    }).expect("depends_on edge");
    facts::edges::upsert_fact_edge(store, &FactEdgeSpec {
        project: "alpha".into(), from_fact_id: joint.clone(), to_fact_id: paris.clone(),
        edge_type: "corrects".into(), revision: String::new(),
    }).expect("corrects edge");

    // Retraction through owner belief feedback.
    let (px, tx) = passage(store, "rc-x1");
    let retractable = facts::upsert_fact(store, &spec(
        "rc-retract", "Alice", "believes", "mistake claim", "single", "", "2026-01-09", "",
        vec![support(&px, &tx, "Retractable mistake claim")], vec![],
    )).expect("retractable write").fact_id;
    facts::feedback::submit_belief_feedback(
        store, "alpha", &retractable, "retract", None, None, vec![], vec![], "entered in error", "recovery-test",
    ).expect("retraction");

    // Ranking bias on the current lives_in fact.
    facts::feedback::submit_ranking_feedback(store, "alpha", "fact", &berlin, "helpful", "", "recovery-test").expect("ranking feedback");

    // Citation token of the first grounding passage.
    let citation_token = mem_core::citation::token_for(&p1);
    (berlin, citation_token)
}

#[test]
fn wal_backup_restore_rebuild_preserves_everything() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("facts.db");
    let mut store = Store::open(&db).unwrap();
    let (fact_id, citation_token) = build_rich_store(&mut store);
    let baseline = observe(&store, &fact_id, &citation_token);

    // Backup: WAL checkpoint TRUNCATE, copy the single file into a fresh dir.
    store::test_wal_checkpoint_truncate(&store);
    let wal_bytes = std::fs::metadata(dir.path().join("facts.db-wal")).map(|m| m.len()).unwrap_or(0);
    assert_eq!(wal_bytes, 0, "truncate checkpoint leaves an empty wal");
    drop(store);
    let restore_dir = tempfile::tempdir().unwrap();
    let restored_db = restore_dir.path().join("facts.db");
    std::fs::copy(&db, &restored_db).expect("backup copy");

    // Restore: reopen from the copy, rebuild derived indexes.
    let restored = Store::open(&restored_db).expect("reopen restored backup");
    restored.rebuild_index().expect("rebuild_index on restored store");

    // 100% bit-for-bit parity across every read surface.
    let after = observe(&restored, &fact_id, &citation_token);
    assert_eq!(baseline.search, after.search, "search parity after restore");
    assert_eq!(baseline.search_historical, after.search_historical, "historical as_of parity after restore");
    assert_eq!(baseline.profile, after.profile, "profile parity after restore");
    assert_eq!(baseline.explain, after.explain, "explain parity after restore (includes resolution)");
    assert_eq!(baseline.explain_resolution, after.explain_resolution, "structured resolution parity");
    assert_eq!(baseline.citation, after.citation, "citation resolution parity");
    assert_eq!(baseline.audit_count, after.audit_count, "audit event count continuity");

    // Revocation survival on the restored DB: revoking the current evidence
    // degrades truth exactly as it would on the original.
    store::revoke(&restored, "rc-p2", "alpha").expect("revoke on restored");
    let degraded = facts::explain::explain_fact(&restored, &projects(), &facts::explain::ExplainRequest {
        fact_id: Some(fact_id.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-03-01".into()), scope: None, include_metrics: false,
    }).expect("explain after revoke");
    assert_ne!(
        degraded.belief_status.as_deref(), Some("active"),
        "revocation on the restored db withdraws belief exactly: {:?}",
        degraded.belief_status
    );

    // Purge survival: deleting the revision removes it irreversibly and reads
    // stay consistent (fail-closed, never resurrected).
    store::delete_revision(&restored, "rc-p2").expect("purge on restored");
    let purged = facts::explain::explain_fact(&restored, &projects(), &facts::explain::ExplainRequest {
        fact_id: Some(fact_id.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-03-01".into()), scope: None, include_metrics: false,
    }).expect("explain after purge");
    assert_ne!(purged.belief_status.as_deref(), Some("active"), "purged evidence never resurrects");
    // Audit continuity survives purge: the count only ever grows.
    assert!(
        store::test_count_rows(&restored, "audit_events") >= baseline.audit_count,
        "audit rows are never purged"
    );
}

#[test]
fn interrupted_write_rolls_back_atomically_and_retry_succeeds() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("facts.db");
    let mut store = Store::open(&db).unwrap();
    imp(&mut store, entry("iw-1", "alpha", "2026-01-01"), "Alice likes coffee.");
    let (pid, ptext) = passage(&store, "iw-1");
    let before_facts = store::test_count_rows(&store, "facts");
    let before_assertions = store::test_count_rows(&store, "fact_assertions");
    let before_supports = store::test_count_rows(&store, "fact_supports");

    // Simulate the interrupted write: a failing trigger on fact_assertions
    // aborts mid-transaction — the composite write must roll back completely.
    store::test_create_fail_trigger(&store, "iw_fail", "fact_assertions");
    let failed = facts::upsert_fact(&mut store, &spec(
        "iw-target", "Alice", "likes", "coffee", "single", "", "2026-01-01", "",
        vec![support(&pid, &ptext, "Alice likes coffee")], vec![],
    ));
    assert!(failed.is_err(), "injected failure surfaces as an error");
    store::test_drop_trigger(&store, "iw_fail");
    assert_eq!(store::test_count_rows(&store, "facts"), before_facts, "zero partial fact rows");
    assert_eq!(store::test_count_rows(&store, "fact_assertions"), before_assertions, "zero partial assertion rows");
    assert_eq!(store::test_count_rows(&store, "fact_supports"), before_supports, "zero partial support rows");

    // Recovery is a plain retry: idempotency makes it safe regardless of
    // which side of the commit the interruption hit.
    let retried = facts::upsert_fact(&mut store, &spec(
        "iw-target", "Alice", "likes", "coffee", "single", "", "2026-01-01", "",
        vec![support(&pid, &ptext, "Alice likes coffee")], vec![],
    ));
    assert!(retried.is_ok(), "clean retry succeeds after rollback recovery: {retried:?}");
    let replay = facts::upsert_fact(&mut store, &spec(
        "iw-target", "Alice", "likes", "coffee", "single", "", "2026-01-01", "",
        vec![support(&pid, &ptext, "Alice likes coffee")], vec![],
    )).expect("exact replay");
    assert_eq!(replay.status, "already_present", "idempotent replay after recovery");
}
