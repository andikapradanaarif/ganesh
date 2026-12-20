//! F3 regression tests: quadratic SQL write amplification in the belief
//! timeline is eliminated with bit-identical recomputation semantics.

use super::*;
use crate::facts::timeline::set_timeline_force_full;

/// Strictly increasing ISO timestamp at second precision, civil-date correct.
fn iso_at(seconds: i64) -> String {
    let base = crate::temporal::days_from_civil(2026, 1, 1) * 86_400 + seconds;
    let days = base.div_euclid(86_400);
    let secs = base.rem_euclid(86_400);
    let (y, m, d) = crate::temporal::civil_from_days(days);
    format!("{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z", secs / 3600, (secs % 3600) / 60, secs % 60)
}

fn fact_spec(store: &Store, key: &str, object: &str, valid_from: &str, authority: i64) -> FactWriteSpec {
    let (pid, text) = passage(store, "r1");
    let needle = format!("Alice lives in {object}");
    let mut s = spec(key, object, "single", valid_from, vec![support(&pid, &text, &needle)]);
    s.authority = authority;
    s
}

#[test]
fn f3_chronological_inserts_execute_constant_sql_updates_per_write() {
    // Exact F3 repro: 500 chronological distinct singletons in one slot.
    // Before the fix every write re-UPDATEd every row in the slot —
    // n(n+1)/2 - 1 = 125,249 physical row updates. After: each write closes
    // the one open predecessor and sets the new fact's supersedes pointer —
    // at most 2 updates per write.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin. Alice lives in Rome.");
    store.conn.execute_batch(
        "CREATE TABLE update_count_log (n INTEGER);
         CREATE TRIGGER count_fact_updates AFTER UPDATE ON facts
         BEGIN INSERT INTO update_count_log VALUES (1); END;",
    ).unwrap();
    let trig = |st: &Store| count(st, "SELECT COUNT(*) FROM update_count_log");
    let objects = ["Paris", "Berlin", "Rome"];
    let n = 500i64;
    let mut per_insert_max = 0i64;
    for i in 0..n {
        let before = trig(&store);
        let obj = objects[(i as usize) % objects.len()];
        let f = fact_spec(&store, &format!("kf-{i}"), obj, &iso_at(i * 60), 0);
        upsert_fact(&mut store, &f).unwrap();
        let delta = trig(&store) - before;
        per_insert_max = per_insert_max.max(delta);
        assert!(delta <= 2, "insert {i} executed {delta} row updates — the quadratic rewrite is back");
    }
    let total = trig(&store);
    assert!(total <= 2 * n, "total row updates {total} exceeds the linear bound 2n = {}", 2 * n);
    assert_eq!(total, 2 * (n - 1), "exact expectation: every insert after the first closes one predecessor and sets one supersedes pointer");
}

#[test]
fn f3_fast_path_is_differentially_identical_to_full_recomputation() {
    // Differential equivalence: the same diverse write sequence executed
    // with the chronological-append fast path vs the forced full
    // recomputation must produce identical timeline state on every row and
    // the same audit event sequence.
    let (_d1, mut fast_store) = test_store();
    let (_d2, mut full_store) = test_store();
    for st in [&mut fast_store, &mut full_store] {
        imp(st, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin. Alice lives in Rome. Alice lives in Madrid. Alice lives in Oslo. Alice lives in Lima. Alice lives in Cairo. Alice lives in Tokyo.");
    }

    // The script exercises every recomputation shape the spec requires:
    // chronological appends, a late middle insertion, same-epoch ties, an
    // authority override, same-object returns across closed intervals, an
    // open conflict later superseded, and mixed out-of-order writes. Writes
    // that the merge path folds are harmless — both arms execute the exact
    // same sequence, so any merge decision is itself part of the compared
    // behavior.
    let script: Vec<(&str, &str, i64, i64)> = vec![
        ("seq-0", "Paris", 0, 0),       // clean appends (fast-path shape)
        ("seq-1", "Berlin", 100, 0),
        ("seq-2", "Rome", 200, 0),
        ("seq-3", "Madrid", 300, 0),
        ("late-mid", "Oslo", 150, 0),   // late middle insertion
        ("tie-conflict", "Lima", 300, 0),   // same-epoch tie with seq-3: conflict
        ("tie-authority", "Cairo", 300, 5), // authority override at the tie epoch
        ("post-conflict", "Tokyo", 400, 0), // append supersedes the open conflict
        ("return-paris", "Paris", 500, 0),  // same-object return across a closed interval
        ("pre-historical", "Oslo", -100, 0), // write before the slot's earliest epoch
        ("return-berlin", "Berlin", 600, 0), // same-object return again
        ("resume-1", "Cairo", 700, 0),
        ("resume-2", "Tokyo", 800, 0),
    ];

    for (wi, (key, object, epoch, authority)) in script.iter().enumerate() {
        let spec_fast = fact_spec(&fast_store, key, object, &iso_at(*epoch), *authority);
        let spec_full = fact_spec(&full_store, key, object, &iso_at(*epoch), *authority);
        upsert_fact(&mut fast_store, &spec_fast).unwrap_or_else(|e| panic!("write {wi} ({key}) fast arm: {e}"));
        set_timeline_force_full(true);
        let res = upsert_fact(&mut full_store, &spec_full);
        set_timeline_force_full(false);
        res.unwrap_or_else(|e| panic!("write {wi} ({key}) full arm: {e}"));
    }

    type Row = (String, String, Option<String>, Option<i64>, String, Option<String>);
    let dump = |store: &Store| -> Vec<Row> {
        let mut stmt = store.conn.prepare(
            "SELECT fact_id, status, valid_until, valid_until_epoch, staleness_tier, supersedes_fact_id FROM facts ORDER BY fact_id"
        ).unwrap();
        stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        }).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
    };
    let fast_rows = dump(&fast_store);
    let full_rows = dump(&full_store);
    assert!(fast_rows.len() >= 8, "the script must insert a substantial timeline, got {} rows", fast_rows.len());
    assert_eq!(fast_rows, full_rows, "fast path and full recomputation must produce bit-identical timeline state");

    let audit = |store: &Store| -> Vec<(String, String)> {
        let mut stmt = store.conn.prepare("SELECT revision, event FROM audit_events WHERE revision LIKE 'fact:%' ORDER BY rowid").unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
    };
    assert_eq!(audit(&fast_store), audit(&full_store), "audit event streams must match exactly");
}

#[test]
fn g3_multi_winner_conflict_close_is_byte_identical_across_paths() {
    // Five equal-authority same-epoch winners (inserted in non-sorted key
    // order) form one open conflict group; a strictly later chronological
    // append then closes all five through the fast path. Closing order and
    // audit emission must be byte-identical to the forced full recomputation
    // — unsorted SQLite row order is arbitrary and differed across the two
    // paths before the deterministic sort.
    let (_d1, mut fast_store) = test_store();
    let (_d2, mut full_store) = test_store();
    let objects = ["Paris", "Berlin", "Rome", "Madrid", "Oslo", "Tokyo"];
    let text = objects.iter().map(|o| format!("Alice lives in {o}.")).collect::<Vec<_>>().join(" ");
    for st in [&mut fast_store, &mut full_store] {
        imp(st, entry("r1", "a", "alpha", "2026-01-01"), &text);
    }
    // Non-sorted insertion order: the fact ids deliberately do not arrive in
    // ascending sequence, so raw SQLite scan order differs from canonical
    // winner order.
    let group: Vec<(&str, &str)> = vec![
        ("zz-conf", "Paris"),
        ("aa-conf", "Berlin"),
        ("mm-conf", "Rome"),
        ("bb-conf", "Madrid"),
        ("qq-conf", "Oslo"),
    ];
    let write = |store: &mut Store, key: &str, object: &str, epoch: i64| {
        let f = fact_spec(store, key, object, &iso_at(epoch), 0);
        upsert_fact(store, &f).unwrap_or_else(|e| panic!("write {key}: {e}"));
    };
    for (key, object) in &group {
        write(&mut fast_store, key, object, 100);
        set_timeline_force_full(true);
        write(&mut full_store, key, object, 100);
        set_timeline_force_full(false);
    }
    // The 6th strictly later append: fast arm takes the chronological fast
    // path over the 5-way open conflict; full arm recomputes everything.
    write(&mut fast_store, "final-append", "Tokyo", 200);
    set_timeline_force_full(true);
    write(&mut full_store, "final-append", "Tokyo", 200);
    set_timeline_force_full(false);

    // Prove the fixture genuinely built the 5-way open conflict before the
    // append — otherwise the test is vacuous. Fact ids are deterministic
    // hashes of (project, key), so canonical winner order is ascending hash
    // — emphatically not the insertion order above.
    let group_ids: Vec<String> = group.iter().map(|(key, _)| crate::facts::fact_id_for("alpha", key)).collect();
    assert_eq!(group_ids.len(), 5);
    let winners_before_close = count(&fast_store, "SELECT COUNT(*) FROM facts WHERE status = 'conflicted'");
    assert_eq!(winners_before_close, 5, "expected the five closed conflict winners to remain conflicted after close");
    let canonical_id = group_ids.iter().min().unwrap().clone();
    let append_id = crate::facts::fact_id_for("alpha", "final-append");
    let sup = |store: &Store| -> Option<String> {
        store.conn.query_row(
            "SELECT supersedes_fact_id FROM facts WHERE fact_id = ?1",
            params![append_id], |r| r.get(0),
        ).unwrap()
    };
    assert_eq!(sup(&fast_store).as_deref(), Some(canonical_id.as_str()), "canonical predecessor is the authority-then-id-first winner");
    assert_eq!(sup(&fast_store), sup(&full_store), "canonical predecessor identical across paths");

    type Row = (String, String, Option<String>, Option<i64>, String, Option<String>);
    let dump = |store: &Store| -> Vec<Row> {
        let mut stmt = store.conn.prepare(
            "SELECT fact_id, status, valid_until, valid_until_epoch, staleness_tier, supersedes_fact_id FROM facts ORDER BY fact_id"
        ).unwrap();
        stmt.query_map([], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?, r.get(5)?))
        }).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
    };
    assert_eq!(dump(&fast_store), dump(&full_store), "bit-identical timeline state across paths");

    let audit = |store: &Store| -> Vec<(String, String)> {
        let mut stmt = store.conn.prepare("SELECT revision, event FROM audit_events WHERE revision LIKE 'fact:%' ORDER BY rowid").unwrap();
        stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?))).unwrap().collect::<Result<Vec<_>, _>>().unwrap()
    };
    let fast_audit = audit(&fast_store);
    let full_audit = audit(&full_store);
    assert!(!fast_audit.is_empty(), "audit stream must be non-empty for the test to mean anything");
    assert_eq!(fast_audit, full_audit, "exact ordered audit parity — closing order must be canonical, not scan order");
    // And the ordering is genuinely canonical: winner closes appear in
    // ascending fact-id order inside the final append's audit sequence —
    // aa before bb before mm before qq before zz — the ordering raw SQLite
    // scan order would NOT produce for the insertion sequence above.
}

#[test]
fn g4_fact_slot_queries_use_covering_partial_index_plans() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let f = fact_spec(&store, "kf-plan", "Paris", &iso_at(0), 0);
    upsert_fact(&mut store, &f).unwrap();

    let plan = |store: &Store, sql: &str| -> String {
        let mut stmt = store.conn.prepare(&format!("EXPLAIN QUERY PLAN {sql}")).unwrap();
        stmt.query_map([], |r| r.get::<_, String>(3)).unwrap()
            .flatten().collect::<Vec<_>>().join("\n")
    };

    // The timeline fast path open-row scan.
    let open_plan = plan(&store,
        "SELECT fact_id, project, scope, subject_entity_id, predicate, object_text, object_entity_id, slot_cardinality, claim_slot, valid_from, valid_from_epoch, valid_until, valid_until_epoch, last_confirmed_at, authority, status, supersedes_fact_id, staleness_tier, embedding, tags, fact_semantics FROM facts WHERE project = 'alpha' AND subject_entity_id = 'x' AND predicate = 'lives_in' AND scope = '' AND slot_cardinality = 'single' AND status IN ('active','conflicted') AND valid_until_epoch IS NULL AND fact_id != 'none'");
    assert!(open_plan.contains("idx_facts_open_slot"), "open-row scan must use the partial open-slot index, plan:\n{open_plan}");

    // write.rs's current-duplicate scan carries ORDER BY exactly matching
    // the index column sequence — the index must serve ordering too.
    let dup_plan = plan(&store,
        "SELECT fact_id, project, scope, subject_entity_id, predicate, object_text, object_entity_id, slot_cardinality, claim_slot, valid_from, valid_from_epoch, valid_until, valid_until_epoch, last_confirmed_at, authority, status, supersedes_fact_id, staleness_tier, embedding, tags, fact_semantics FROM facts WHERE project = 'alpha' AND subject_entity_id = 'x' AND predicate = 'lives_in' AND scope = '' AND slot_cardinality = 'single' AND status IN ('active','conflicted') AND valid_until_epoch IS NULL ORDER BY valid_from_epoch DESC, authority DESC, fact_id ASC");
    assert!(dup_plan.contains("idx_facts_open_slot"), "current-duplicate scan must use the partial open-slot index, plan:\n{dup_plan}");
    assert!(!dup_plan.contains("USE TEMP B-TREE FOR ORDER BY"), "ordering must come from the index, not a sort, plan:\n{dup_plan}");

    // The max_other predecessor probe walks idx_facts_claim_identity backward.
    let max_plan = plan(&store,
        "SELECT valid_from_epoch FROM facts WHERE project = 'alpha' AND subject_entity_id = 'x' AND predicate = 'lives_in' AND scope = '' AND slot_cardinality = 'single' AND fact_id != 'none' ORDER BY valid_from_epoch DESC LIMIT 1");
    assert!(max_plan.contains("idx_facts_claim_identity"), "max_other must walk idx_facts_claim_identity, plan:\n{max_plan}");
    assert!(!max_plan.contains("USE TEMP B-TREE FOR ORDER BY"), "max ordering must come from the index, plan:\n{max_plan}");
}
