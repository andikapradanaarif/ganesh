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


