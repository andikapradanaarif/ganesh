use super::*;
use super::truth::*;
use super::index::fact_text_tx;
use super::cache::{cached_object_embeddings, ObjectEmbeddingCache, OBJECT_EMBEDDING_CACHE_CAP};
use std::collections::HashSet;
use std::sync::Mutex;
use crate::store::{citation_token_for_revision, delete_revision, revoke, Store};
use crate::types::ManifestEntry;
use rusqlite::params;


fn entry(revision: &str, article: &str, project: &str, occurred_at: &str) -> ManifestEntry {
    ManifestEntry {
        article_id: article.into(), title: article.into(), pageid: 0, revision: revision.into(),
        revision_url: String::new(), publisher: "t".into(), url: String::new(), license: "CC0".into(),
        license_url: String::new(), permission: "t".into(), retrieved: String::new(),
        bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
        effective_from: None, effective_until: None, occurred_at: Some(occurred_at.into()),
        author: "a".into(), source_type: "rfc".into(), project: project.into(),
        scope: String::new(), authority: 0, supersedes: None, supersede_mode: String::new(),
        claim_key: String::new(), audience: String::new(), supports: vec![],
    }
}


fn imp(store: &mut Store, mut e: ManifestEntry, text: &str) {
    e.sha256 = crate::citation::sha256_hex(text.as_bytes());
    e.bytes = text.len() as u64;
    store.import_snapshot(&e, text.as_bytes()).expect("import");
}


fn test_store() -> (tempfile::TempDir, Store) {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::open(&dir.path().join("facts.db")).unwrap();
    (dir, store)
}


fn projects() -> Vec<String> {
    vec!["alpha".to_string()]
}


fn passage(store: &Store, revision: &str) -> (String, String) {
    store.conn.query_row(
        "SELECT id, text FROM passages WHERE revision = ?1 ORDER BY seq LIMIT 1",
        params![revision],
        |r| Ok((r.get(0)?, r.get(1)?)),
    ).unwrap()
}


fn support(passage_id: &str, text: &str, needle: &str) -> FactSupportInput {
    let start = text.find(needle).expect("needle in passage");
    let end = start + needle.len();
    FactSupportInput {
        passage_id: passage_id.to_string(),
        span_start: start,
        span_end: end,
        span_digest: sha256_span_prefix(&text.as_bytes()[start..end]),
    }
}


fn spec(key: &str, object: &str, cardinality: &str, valid_from: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: "Alice".into(), subject_aliases: vec!["Al".into()], entity_kind: "person".into(),
        predicate: "lives_in".into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: cardinality.into(),
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "test".into(), tags: Vec::new(), fact_semantics: String::new(), supports,
        support_groups: vec![],
    }
}


fn count(store: &Store, sql: &str) -> i64 {
    store.conn.query_row(sql, [], |r| r.get(0)).unwrap()
}


fn spec_scoped_object(key: &str, object: &str, object_entity: Option<&str>, cardinality: &str, valid_from: &str, scope: &str, supports: Vec<FactSupportInput>) -> FactWriteSpec {
    let mut s = spec(key, object, cardinality, valid_from, supports);
    s.object_entity = object_entity.map(str::to_string);
    s.scope = scope.to_string();
    s
}


fn permutations(items: &[&str]) -> Vec<Vec<String>> {
    let mut out = Vec::new();
    let mut items = items.to_vec();
    permute(&mut items, 0, &mut out);
    out
}

fn permute(items: &mut Vec<&str>, start: usize, out: &mut Vec<Vec<String>>) {
    if start == items.len() {
        out.push(items.iter().map(|s| s.to_string()).collect());
        return;
    }
    for i in start..items.len() {
        items.swap(start, i);
        permute(items, start + 1, out);
        items.swap(start, i);
    }
}


/// Build the three-write conflict scenario: independent revisions so each
/// write grounds in its own evidence regardless of ingestion order.
fn conflict_scene(store: &mut Store) -> std::collections::HashMap<String, FactWriteSpec> {
    imp(&mut *store, entry("cp1", "cities", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut *store, entry("cb1", "cities", "alpha", "2026-01-01"), "Alice lives in Berlin.");
    imp(&mut *store, entry("cp2", "cities", "alpha", "2026-01-02"), "Alice lives in Paris.");
    let (pp1, tp1) = passage(&*store, "cp1");
    let (pb1, tb1) = passage(&*store, "cb1");
    let (pp2, tp2) = passage(&*store, "cp2");
    let mut out = std::collections::HashMap::new();
    out.insert("jan1paris".to_string(), spec("k-jan1paris", "Paris", "single", "2026-01-01", vec![support(&pp1, &tp1, "Alice lives in Paris")]));
    out.insert("jan1berlin".to_string(), spec("k-jan1berlin", "Berlin", "single", "2026-01-01", vec![support(&pb1, &tb1, "Alice lives in Berlin")]));
    out.insert("jan2paris".to_string(), spec("k-jan2paris", "Paris", "single", "2026-01-02", vec![support(&pp2, &tp2, "Alice lives in Paris")]));
    out
}


fn search_projection(store: &Store, as_of: &str) -> (String, Vec<String>) {
    let hits = search_facts(store, &projects(), "Alice lives_in", as_of, "", false, 10).unwrap();
    let mut objects: Vec<String> = hits.facts.iter().map(|f| format!("{}:{}:{}", f.object, f.status, f.valid_from)).collect();
    objects.sort();
    (hits.status.clone(), objects)
}


fn profile_projection(store: &Store, as_of: &str) -> Vec<String> {
    let out = crate::facts::profile::build_entity_profiles(store, &projects(), "Where does Alice live?", as_of, "", false, 80).unwrap();
    let mut items: Vec<String> = out.entity_profiles.iter()
        .flat_map(|e| e.categories.iter())
        .flat_map(|c| c.items.iter())
        .filter(|i| i.predicate == "lives_in")
        .map(|i| format!("{}:{}", i.object, i.valid_from))
        .collect();
    items.sort();
    items
}


fn spec_full(
    key: &str, subject: &str, predicate: &str, object: &str,
    cardinality: &str, valid_from: &str, supports: Vec<FactSupportInput>,
) -> FactWriteSpec {
    FactWriteSpec {
        idempotency_key: key.into(), project: "alpha".into(), scope: String::new(),
        subject: subject.into(), subject_aliases: vec![], entity_kind: "person".into(),
        predicate: predicate.into(), object_text: object.into(), object_entity: None,
        object_entity_aliases: vec![], slot_cardinality: cardinality.into(),
        valid_from: Some(valid_from.into()), authority: 0, extractor_id: "test".into(),
        tags: Vec::new(), fact_semantics: String::new(), supports,
        support_groups: vec![],
    }
}


#[allow(clippy::too_many_arguments)]
fn write_grounded(store: &mut Store, rev: &str, key: &str, subject: &str, predicate: &str,
                  object: &str, cardinality: &str, valid_from: &str, occurred: &str) -> String {
    write_grounded_scoped(store, rev, key, subject, predicate, object, cardinality, valid_from, occurred, "")
}

#[allow(clippy::too_many_arguments)]
fn write_grounded_scoped(store: &mut Store, rev: &str, key: &str, subject: &str, predicate: &str,
                         object: &str, cardinality: &str, valid_from: &str, occurred: &str, scope: &str) -> String {
    let text = format!("{subject} {object}.");
    imp(store, entry(rev, "a", "alpha", occurred), &text);
    let (pid, ptext) = passage(store, rev);
    let s = support(&pid, &ptext, &format!("{subject} {object}"));
    let mut f = spec_full(key, subject, predicate, object, cardinality, valid_from, vec![s]);
    f.scope = scope.to_string();
    upsert_fact(store, &f).unwrap().fact_id
}


fn edge(store: &mut Store, from: &str, to: &str, edge_type: &str) -> edges::FactEdgeReceipt {
    edges::upsert_fact_edge(store, &edges::FactEdgeSpec {
        project: "alpha".into(), from_fact_id: from.into(), to_fact_id: to.into(),
        edge_type: edge_type.into(), revision: String::new(),
    }).unwrap()
}


fn fact_statuses(store: &Store, query: &str, as_of: &str, include_archived: bool) -> Vec<(String, String)> {
    let mut rows: Vec<(String, String)> = search_facts(store, &projects(), query, as_of, "", include_archived, 50)
        .unwrap().facts.iter().map(|h| (h.object.clone(), h.status.clone())).collect();
    rows.sort();
    rows
}


fn ranking(store: &mut Store, target: &str, signal: &str) -> feedback::FeedbackReceipt {
    feedback::submit_ranking_feedback(store, "alpha", "fact", target, signal, "", "tester").unwrap()
}


fn explain_status(store: &Store, fact_id: &str, as_of: &str) -> String {
    explain::explain_fact(store, &projects(), &explain::ExplainRequest {
        fact_id: Some(fact_id.into()), subject: None, predicate: None,
        query: None, as_of: Some(as_of.into()), scope: None,
            include_metrics: false,
    }).unwrap().belief_status.unwrap_or_else(|| "<none>".into())
}


/// Write a fact backed by an already-imported shared passage (scale tests
/// cannot afford one revision per fact).
fn batch_fact(store: &mut Store, pid: &str, ptext: &str, key: &str, subject: &str, object: &str) -> String {
    let s = support(pid, ptext, "Batch");
    let f = spec_full(key, subject, "chainrel", object, "multi", "2026-01-01", vec![s]);
    upsert_fact(store, &f).unwrap().fact_id
}


/// Helper: search-visible status of one object in a query, or absence.
fn status_of(store: &Store, query: &str, object: &str, as_of: &str) -> Option<String> {
    search_facts(store, &projects(), query, as_of, "", true, 50)
        .unwrap().facts.iter().find(|h| h.object == object).map(|h| h.status.clone())
}


mod assertions;
mod explain_resolution;
mod feedback_explain;
mod graph;
mod migration;
mod profiles;
mod scale;
mod write_merge;


// ---- Frozen v1 salt golden pins -------------------------------------------
// These goldens pin every frozen v1 SHA-256 derivation salt against accidental
// mutation. They were computed INDEPENDENTLY of this crate (plain SHA-256 over
// the documented input formats) — if any salt string drifts, the mismatch is
// detected here before it can silently invalidate pre-rename databases,
// frozen evaluation keys, or citations.
#[test]
fn frozen_v1_salt_golden_pins() {
    assert_eq!(crate::citation::token_for("rev-1#p1"), "02c29be150330e804a8372bf");
    assert_eq!(super::fact_id_for("proj", "idem-1"), "fact-57974191f484d209d9bd519b");
    assert_eq!(super::entity_id_for("proj", "alice"), "ent-0594d0b5c8f14d287ec00578");
    assert_eq!(super::write::assertion_id_for("proj", "idem-1"), "asrt-d42bfdd1226b910710582aad");
    assert_eq!(super::write::legacy_assertion_id_for("fact-abc"), "asrt-a8915dda8f1b088e4eb51576");
    assert_eq!(super::edges::edge_id_for("proj", "fact-a", "fact-b", "depends"), "edge-5ca03aa9259bdc923ba5a6fd");
    assert_eq!(super::feedback::feedback_idempotency_key("km", "sm"), "feedback-5a32432f840d2b53ca6361b9");
}
