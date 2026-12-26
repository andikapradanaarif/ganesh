//! M4-D memory-native verb tests: timeline and diff are truth-native reads
//! over the single authoritative pipeline — oracle-free invisibility,
//! chronological fidelity, citation openability and deterministic bucketing.

use super::*;
use crate::facts::verbs::{memory_diff_snapshot, memory_timeline_snapshot, MemoryDiffRequest, MemoryTimelineRequest};

fn write(store: &mut Store, key: &str, object: &str, card: &str, valid_from: &str, sup: Vec<FactSupportInput>) -> String {
    upsert_fact(store, &spec(key, object, card, valid_from, sup)).unwrap().fact_id
}

fn write_full(store: &mut Store, s: &FactWriteSpec) -> String {
    upsert_fact(store, s).unwrap().fact_id
}

fn treq(subject: &str, predicate: Option<&str>, scope: &str, from: Option<&str>, to: Option<&str>, as_of: &str, limit: usize) -> MemoryTimelineRequest {
    MemoryTimelineRequest {
        subject: subject.to_string(),
        predicate: predicate.map(str::to_string),
        scope: scope.to_string(),
        from: from.map(str::to_string),
        to: to.map(str::to_string),
        as_of: as_of.to_string(),
        limit,
    }
}

fn dreq(since: &str, until: &str, subject: Option<&str>, predicate: Option<&str>, scope: &str, limit: usize) -> MemoryDiffRequest {
    MemoryDiffRequest {
        since: since.to_string(),
        until: until.to_string(),
        subject: subject.map(str::to_string),
        predicate: predicate.map(str::to_string),
        scope: scope.to_string(),
        limit,
    }
}

fn timeline(store: &Store, req: &MemoryTimelineRequest) -> crate::facts::verbs::MemoryTimelineResponse {
    memory_timeline_snapshot(store, &projects(), req)
        .unwrap()
        .resolve()
        .unwrap()
}

fn diff(store: &Store, req: &MemoryDiffRequest) -> crate::facts::verbs::MemoryDiffResponse {
    memory_diff_snapshot(store, &projects(), req)
        .unwrap()
        .resolve()
        .unwrap()
}

#[test]
fn timeline_chronological_history_across_supersession_conflict_and_episodes() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("t1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin. Alice painted the fence.");
    let (pid, text) = passage(&store, "t1");
    // State succession: Paris (Jan) superseded by Berlin (Feb).
    write(&mut store, "k-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    write(&mut store, "k-berlin", "Berlin", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Berlin")]);
    // Conflict: two equal-authority same-date hobby claims in one slot.
    let mut conflict_spec = spec("k-hobby-a", "painting", "single", "2026-01-10", vec![support(&pid, &text, "Alice painted the fence")]);
    conflict_spec.predicate = "hobby".into();
    upsert_fact(&mut store, &conflict_spec).unwrap();
    let mut conflict_spec2 = spec("k-hobby-b", "swimming", "single", "2026-01-10", vec![support(&pid, &text, "Alice painted the fence")]);
    conflict_spec2.predicate = "hobby".into();
    conflict_spec2.idempotency_key = "k-hobby-b".into();
    upsert_fact(&mut store, &conflict_spec2).unwrap();
    // Dated episode.
    let mut ep = spec("k-ep", "the fence", "multi", "2026-01-05", vec![support(&pid, &text, "Alice painted the fence")]);
    ep.predicate = "painted".into();
    ep.fact_semantics = "episode".into();
    upsert_fact(&mut store, &ep).unwrap();

    let out = timeline(&store, &treq("Alice", None, "", None, None, "2026-03-01", 50));
    assert!(out.total_entries >= 4, "all rows present: {:?}", out.entries.iter().map(|e| (&e.predicate, &e.object, &e.status)).collect::<Vec<_>>());
    // Chronological ordering by valid_from.
    let epochs: Vec<&str> = out.entries.iter().map(|e| e.valid_from.as_str()).collect();
    let mut sorted = epochs.clone();
    sorted.sort();
    assert_eq!(epochs, sorted, "strictly chronological: {epochs:?}");
    // The superseded Paris row appears as history with its closed interval.
    let paris = out.entries.iter().find(|e| e.object == "Paris").expect("paris history present");
    assert_eq!(paris.status, "superseded");
    assert_eq!(paris.valid_until.as_deref(), Some("2026-02-01"));
    // The active Berlin row appears.
    assert!(out.entries.iter().any(|e| e.object == "Berlin" && e.status == "active"));
    // The conflict surfaces on both rows.
    let conflicted: Vec<_> = out.entries.iter().filter(|e| e.predicate == "hobby" && e.status == "conflicted").collect();
    assert_eq!(conflicted.len(), 2, "both conflicting hobby rows surface: {:?}", out.entries.iter().map(|e| (&e.predicate, &e.status)).collect::<Vec<_>>());
    // The dated episode appears with its semantics.
    assert!(out.entries.iter().any(|e| e.predicate == "painted" && e.fact_semantics == "episode"));
    // Every entry carries non-empty citations.
    assert!(out.entries.iter().all(|e| !e.citations.is_empty()), "grounded rows only");
    // Alias resolution reaches the same entity.
    let aliased = timeline(&store, &treq("Al", None, "", None, None, "2026-03-01", 50));
    assert_eq!(aliased.total_entries, out.total_entries, "alias resolves the same entity");
}

#[test]
fn timeline_window_filtering_and_future_cutoff() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("w1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "w1");
    write(&mut store, "k-p", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    write(&mut store, "k-b", "Berlin", "single", "2026-03-01", vec![support(&pid, &text, "Alice lives in Berlin")]);

    // Window fully inside the Paris era: only Paris overlaps.
    let jan = timeline(&store, &treq("Alice", None, "", Some("2026-01-01"), Some("2026-01-31"), "2026-04-01", 50));
    assert_eq!(jan.entries.len(), 1);
    assert_eq!(jan.entries[0].object, "Paris");
    // Window spanning the transition: both overlap.
    let span = timeline(&store, &treq("Alice", None, "", Some("2026-01-15"), Some("2026-03-15"), "2026-04-01", 50));
    assert_eq!(span.entries.len(), 2);
    // Window after Paris closed: only Berlin.
    let late = timeline(&store, &treq("Alice", None, "", Some("2026-03-01"), None, "2026-04-01", 50));
    assert_eq!(late.entries.len(), 1);
    assert_eq!(late.entries[0].object, "Berlin");
    // as_of future cutoff: at 2026-02-01 the Berlin row (valid_from
    // 2026-03-01) is future evidence and never appears.
    let early = timeline(&store, &treq("Alice", None, "", None, None, "2026-02-01", 50));
    assert!(!early.entries.iter().any(|e| e.object == "Berlin"), "future rows invisible: {:?}", early.entries.iter().map(|e| &e.object).collect::<Vec<_>>());
    assert!(early.entries.iter().any(|e| e.object == "Paris"), "paris visible at early as_of");
}

#[test]
fn timeline_oracle_free_invisibility_of_foreign_revoked_retracted_and_wrong_scope() {
    // Baseline: only the clean Paris fact exists.
    let (_d1, mut base) = test_store();
    imp(&mut base, entry("bv1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (bpid, btext) = passage(&base, "bv1");
    write(&mut base, "k-p", "Paris", "single", "2026-01-01", vec![support(&bpid, &btext, "Alice lives in Paris")]);
    let baseline = timeline(&base, &treq("Alice", None, "", None, None, "2026-03-01", 50));

    // Poisoned: identical PLUS foreign-project, revoked, retracted and
    // wrong-scope rows on the same entity shape. The timeline must be
    // byte-identical to the baseline — invisibility is oracle-free.
    let (_d2, mut poisoned) = test_store();
    imp(&mut poisoned, entry("bv1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (ppid, ptext) = passage(&poisoned, "bv1");
    write(&mut poisoned, "k-p", "Paris", "single", "2026-01-01", vec![support(&ppid, &ptext, "Alice lives in Paris")]);
    // Foreign-project row on a same-named foreign Alice.
    imp(&mut poisoned, entry("fx1", "a", "foreign", "2026-01-01"), "Alice lives in Rome.");
    let (fpid, ftext) = passage(&poisoned, "fx1");
    let mut foreign_spec = spec("k-f", "Rome", "single", "2026-01-01", vec![support(&fpid, &ftext, "Alice lives in Rome")]);
    foreign_spec.project = "foreign".into();
    upsert_fact(&mut poisoned, &foreign_spec).unwrap();
    // Revoked row.
    imp(&mut poisoned, entry("rv1", "a", "alpha", "2026-01-01"), "Alice lives in Madrid.");
    let (rpid, rtext) = passage(&poisoned, "rv1");
    write(&mut poisoned, "k-r", "Madrid", "single", "2026-01-02", vec![support(&rpid, &rtext, "Alice lives in Madrid")]);
    revoke(&poisoned, "rv1", "alpha").unwrap();
    // Retracted row.
    imp(&mut poisoned, entry("tr1", "a", "alpha", "2026-01-01"), "Alice lives in Lyon.");
    let (tpid, ttext) = passage(&poisoned, "tr1");
    let retracted_id = write(&mut poisoned, "k-t", "Lyon", "single", "2026-01-03", vec![support(&tpid, &ttext, "Alice lives in Lyon")]);
    crate::facts::feedback::submit_belief_feedback(
        &mut poisoned, "alpha", &retracted_id, "retract", None, None, vec![], vec![], "mistake", "tester",
    ).unwrap();
    let probe = timeline(&poisoned, &treq("Alice", None, "", None, None, "2026-03-01", 50));
    assert_eq!(probe, baseline, "foreign/revoked/retracted rows are oracle-free invisible\nprobe: {probe:?}\nbaseline: {baseline:?}");
}

#[test]
fn timeline_scope_lane_isolation() {
    // Lane isolation: unscoped rows are global defaults visible in every
    // scoped read; scoped rows surface only inside their own lane (broad
    // unscoped reads see every lane distinctly, exactly as facts/search).
    let (_d, mut store) = test_store();
    imp(&mut store, entry("sl1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Nice.");
    let (pid, text) = passage(&store, "sl1");
    write(&mut store, "k-p", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    let mut scoped = spec("k-w", "Nice", "single", "2026-01-04", vec![support(&pid, &text, "Alice lives in Nice")]);
    scoped.scope = "staging".into();
    upsert_fact(&mut store, &scoped).unwrap();

    // Broad read: both lanes visible, distinctly keyed.
    let broad = timeline(&store, &treq("Alice", None, "", None, None, "2026-03-01", 50));
    assert!(broad.entries.iter().any(|e| e.object == "Paris" && e.scope.is_empty()));
    assert!(broad.entries.iter().any(|e| e.object == "Nice" && e.scope == "staging"), "broad reads surface scoped lanes: {:?}", broad.entries.iter().map(|e| (&e.object, &e.scope)).collect::<Vec<_>>());
    // Scoped production read: the staging lane is wrong-scope, never visible.
    let prod = timeline(&store, &treq("Alice", None, "production", None, None, "2026-03-01", 50));
    assert!(!prod.entries.iter().any(|e| e.object == "Nice"), "foreign-lane rows invisible in scoped reads");
    assert!(prod.entries.iter().any(|e| e.object == "Paris"), "global unscoped rows remain visible in scoped reads");
    // Scoped staging read: the staging lane visible alongside global rows.
    let staging = timeline(&store, &treq("Alice", None, "staging", None, None, "2026-03-01", 50));
    assert!(staging.entries.iter().any(|e| e.object == "Nice"));
}

#[test]
fn timeline_predicate_filter_limit_and_truncation_determinism() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("l1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice painted the fence.");
    let (pid, text) = passage(&store, "l1");
    write(&mut store, "k-p", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    let mut ep = spec("k-e1", "the fence", "multi", "2026-01-02", vec![support(&pid, &text, "Alice painted the fence")]);
    ep.predicate = "painted".into();
    ep.fact_semantics = "episode".into();
    upsert_fact(&mut store, &ep).unwrap();
    let mut ep2 = ep.clone();
    ep2.idempotency_key = "k-e2".into();
    ep2.valid_from = Some("2026-01-03".into());
    upsert_fact(&mut store, &ep2).unwrap();

    // Predicate filtering.
    let filtered = timeline(&store, &treq("Alice", Some("painted"), "", None, None, "2026-03-01", 50));
    assert_eq!(filtered.entries.len(), 2);
    assert!(filtered.entries.iter().all(|e| e.predicate == "painted"));
    // Limit truncation: deterministic prefix, exact total.
    let capped = timeline(&store, &treq("Alice", None, "", None, None, "2026-03-01", 2));
    assert_eq!(capped.total_entries, 3);
    assert!(capped.truncated);
    assert_eq!(capped.entries.len(), 2);
    let full = timeline(&store, &treq("Alice", None, "", None, None, "2026-03-01", 50));
    assert_eq!(capped.entries, full.entries[..2], "truncation is the deterministic chronological prefix");
    assert!(!full.truncated);
    // Validation: limit bounds and malformed inputs are store errors.
    assert!(memory_timeline_snapshot(&store, &projects(), &treq("Alice", None, "", None, None, "2026-03-01", 0)).is_err());
    assert!(memory_timeline_snapshot(&store, &projects(), &treq("Alice", None, "", None, None, "2026-03-01", 201)).is_err());
    assert!(memory_timeline_snapshot(&store, &projects(), &treq("  ", None, "", None, None, "2026-03-01", 50)).is_err());
    assert!(memory_timeline_snapshot(&store, &projects(), &treq("Alice", None, "", Some("2026-02-30"), None, "2026-03-01", 50)).is_err());
    assert!(memory_timeline_snapshot(&store, &projects(), &treq("Alice", None, "", Some("2026-03-01"), Some("2026-01-01"), "2026-03-01", 50)).is_err(), "from > to rejected");
}


#[test]
fn timeline_measurement_projection_parity_for_legacy_merged_rows() {
    // Legacy merged singleton (write-time "1 mW", surviving "1 MW" after
    // revocation): the timeline object is the healed surviving text — the
    // exact projection facts/search emits.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("m1", "a", "alpha", "2025-01-01"), "The device drew 1 mW during testing.");
    let (pid1, text1) = passage(&store, "m1");
    let mut s1 = spec("p1", "1 mW", "single", "2025-01-01", vec![support(&pid1, &text1, "1 mW")]);
    s1.predicate = "drew_power".into();
    let r1 = upsert_fact(&mut store, &s1).unwrap();
    imp(&mut store, entry("m2", "a", "alpha", "2025-01-01"), "The device drew 1 MW during testing.");
    let (pid2, text2) = passage(&store, "m2");
    let mut s2 = spec("p2", "1 MW", "single", "2025-01-01", vec![support(&pid2, &text2, "1 MW")]);
    s2.predicate = "drew_power".into();
    let r2 = upsert_fact(&mut store, &s2).unwrap();
    let a2 = crate::facts::write::assertion_id_for("alpha", "p2");
    store.conn.execute(
        "UPDATE fact_assertions SET fact_id = ?1 WHERE assertion_id = ?2",
        rusqlite::params![r1.fact_id, a2],
    ).unwrap();
    for table in ["fact_supports", "fact_idempotency_keys"] {
        store.conn.execute(
            &format!("UPDATE {table} SET fact_id = ?1 WHERE fact_id = ?2"),
            rusqlite::params![r1.fact_id, r2.fact_id],
        ).unwrap();
    }
    store.conn.execute("DELETE FROM facts_fts WHERE fact_id = ?1", rusqlite::params![r2.fact_id]).unwrap();
    store.conn.execute("DELETE FROM facts WHERE fact_id = ?1", rusqlite::params![r2.fact_id]).unwrap();
    revoke(&store, "m1", "alpha").unwrap();

    let out = timeline(&store, &treq("Alice", Some("drew_power"), "", None, None, "2026-01-15", 50));
    assert_eq!(out.entries.len(), 1, "one consolidated row: {:?}", out.entries.iter().map(|e| &e.object).collect::<Vec<_>>());
    assert_eq!(out.entries[0].object, "1 MW", "healed surviving measurement projects: {:?}", out.entries[0].object);
}

#[test]
fn diff_since_equals_until_is_empty() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("d0", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid, text) = passage(&store, "d0");
    write(&mut store, "k-p", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    let out = diff(&store, &dreq("2026-03-01", "2026-03-01", None, None, "", 50));
    assert_eq!(out.total_changes, 0);
    assert!(out.updated.is_empty() && out.added.is_empty() && out.removed.is_empty());
    assert!(!out.truncated);
}

#[test]
fn diff_value_update_is_one_transition_not_add_remove() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("d1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "d1");
    write(&mut store, "k-p", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    write(&mut store, "k-b", "Berlin", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Berlin")]);

    // Before the Berlin write: nothing changed.
    let quiet = diff(&store, &dreq("2026-01-15", "2026-01-20", None, None, "", 50));
    assert_eq!(quiet.total_changes, 0, "no change inside one stable era: {quiet:?}");
    // Across the supersession: exactly one updated transition, empty buckets.
    let out = diff(&store, &dreq("2026-01-15", "2026-03-01", None, None, "", 50));
    assert_eq!(out.total_changes, 1, "{out:?}");
    assert_eq!(out.updated.len(), 1);
    assert!(out.added.is_empty() && out.removed.is_empty(), "the transition captures both sides: {out:?}");
    let t = &out.updated[0];
    assert_eq!(t.before.len(), 1);
    assert_eq!(t.after.len(), 1);
    assert_eq!(t.before[0].object, "Paris");
    assert_eq!(t.after[0].object, "Berlin");
    assert_eq!(t.after[0].status, "active");
    assert!(!t.before[0].citations.is_empty(), "before citations openable at until (revisions live)");
    // Multi-cardinality episode addition is an add, not a transition.
    imp(&mut store, entry("d1e", "a", "alpha", "2026-02-15"), "Alice painted the fence.");
    let (epid, etext) = passage(&store, "d1e");
    let mut ep = spec("k-ep", "the fence", "multi", "2026-02-15", vec![support(&epid, &etext, "Alice painted the fence")]);
    ep.predicate = "painted".into();
    ep.fact_semantics = "episode".into();
    upsert_fact(&mut store, &ep).unwrap();
    let out2 = diff(&store, &dreq("2026-01-15", "2026-03-01", None, None, "", 50));
    assert_eq!(out2.added.len(), 1);
    assert_eq!(out2.added[0].predicate, "painted");
    assert_eq!(out2.added[0].removal_reason, None);
}

#[test]
fn diff_conflict_opened_and_resolved_are_transitions() {
    // Valid-time conflict dynamics: epochs partition the singleton timeline,
    // so a conflict OPENS exactly when its epoch arrives and RESOLVES when a
    // later epoch closes the conflicted interval.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("c1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin. Alice lives in Madrid. Alice lives in Lyon.");
    let (pid, text) = passage(&store, "c1");
    // Solo reign at epoch 01-01.
    write(&mut store, "k-p", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    // Equal-authority conflicting pair opening at epoch 02-01.
    write(&mut store, "k-b", "Berlin", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Berlin")]);
    write(&mut store, "k-m", "Madrid", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Madrid")]);

    // Conflict opening across the 02-01 epoch boundary is one transition.
    let opened = diff(&store, &dreq("2026-01-20", "2026-02-15", None, None, "", 50));
    assert_eq!(opened.updated.len(), 1, "conflict opening is one transition: {opened:?}");
    let t = &opened.updated[0];
    assert_eq!(t.before.len(), 1, "one row before: {t:?}");
    assert_eq!(t.before[0].object, "Paris");
    assert_eq!(t.after.len(), 2, "two conflicted rows after: {t:?}");
    assert!(t.after.iter().all(|f| f.status == "conflicted"), "{t:?}");
    assert!(t.after.iter().any(|f| f.object == "Berlin") && t.after.iter().any(|f| f.object == "Madrid"));

    // Resolution: a later epoch (Lyon at 03-01) closes the conflicted
    // interval — the conflict resolves into the new reign.
    write(&mut store, "k-l", "Lyon", "single", "2026-03-01", vec![support(&pid, &text, "Alice lives in Lyon")]);
    let resolved = diff(&store, &dreq("2026-02-15", "2026-03-15", None, None, "", 50));
    assert_eq!(resolved.updated.len(), 1, "conflict resolution is one transition: {resolved:?}");
    let t2 = &resolved.updated[0];
    assert_eq!(t2.before.len(), 2, "both conflicted rows before: {t2:?}");
    assert!(t2.before.iter().all(|f| f.status == "conflicted"));
    assert_eq!(t2.after.len(), 1);
    assert_eq!(t2.after[0].object, "Lyon");
    assert_eq!(t2.after[0].status, "active");
}

#[test]
fn diff_evidence_withdrawal_marks_before_side_and_never_emits_dead_citations() {
    // A revision whose effective window closes inside the diff window is the
    // valid-time evidence-withdrawal mechanism: the Paris row is grounded at
    // `since` but its backing revision is ineligible at `until`, so the
    // before-side citations filter to empty and evidence_withdrawn fires —
    // while no dead (unopenable/ineligible) token is ever emitted.
    let (_d, mut store) = test_store();
    let mut windowed = entry("w1", "a", "alpha", "2026-01-01");
    windowed.effective_from = Some("2026-01-01".into());
    windowed.effective_until = Some("2026-02-15".into());
    imp(&mut store, windowed, "Alice lives in Paris.");
    let (wpid, wtext) = passage(&store, "w1");
    write(&mut store, "k-p", "Paris", "single", "2026-01-01", vec![support(&wpid, &wtext, "Alice lives in Paris")]);
    // Successor backed by evergreen evidence — a clean supersession.
    imp(&mut store, entry("e1", "a", "alpha", "2026-02-01"), "Alice lives in Berlin.");
    let (epid, etext) = passage(&store, "e1");
    write(&mut store, "k-b", "Berlin", "single", "2026-02-01", vec![support(&epid, &etext, "Alice lives in Berlin")]);

    let out = diff(&store, &dreq("2026-01-15", "2026-03-01", None, None, "", 50));
    assert_eq!(out.updated.len(), 1, "the supersession transition: {out:?}");
    let t = &out.updated[0];
    assert_eq!(t.before.len(), 1);
    assert_eq!(t.before[0].object, "Paris");
    assert!(t.before[0].citations.is_empty(), "out-of-window backing never emits: {:?}", t.before[0].citations);
    assert!(t.before[0].evidence_withdrawn, "evidence withdrawn when nothing openable-at-until remains");
    // The after side carries live openable citations.
    assert_eq!(t.after.len(), 1);
    assert!(!t.after[0].citations.is_empty());
    assert!(!t.after[0].evidence_withdrawn);
    // Whole-response invariant: every emitted token is eligible at until.
    let emitted: Vec<&String> = out.updated.iter()
        .flat_map(|tr| tr.before.iter().chain(tr.after.iter()))
        .chain(out.added.iter()).chain(out.removed.iter())
        .flat_map(|f| f.citations.iter()).collect();
    let until_eligible_tokens: std::collections::HashSet<String> = {
        // Recompute the openable set the way citation resolution does: the
        // evergreen revision is eligible, the windowed one is not.
        let mut s = std::collections::HashSet::new();
        s.insert(crate::citation::token_for(&epid));
        s
    };
    assert!(emitted.iter().all(|c| until_eligible_tokens.contains(*c)), "every emitted token eligible at until: {emitted:?}");
}

#[test]
fn diff_revoked_evidence_erases_timelessly_and_never_leaks() {
    // Revocation is a timeless erasure in this pipeline (GDPR-style: the
    // revision is invisible at EVERY as_of), so a singly-backed revoked fact
    // can never appear in either resolution — but a fact backed additionally
    // by live evidence still emits only its live citations: the dead token
    // never leaks into any diff bucket.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("r2", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid1, text1) = passage(&store, "r1");
    let (pid2, text2) = passage(&store, "r2");
    // Two independent complete support groups backing one fact.
    write(&mut store, "k-p", "Paris", "single", "2026-01-01", vec![
        support(&pid1, &text1, "Alice lives in Paris"),
        support(&pid2, &text2, "Alice lives in Paris"),
    ]);
    revoke(&store, "r1", "alpha").unwrap();
    let out = diff(&store, &dreq("2026-01-15", "2026-03-01", None, None, "", 50));
    assert_eq!(out.total_changes, 0, "no valid-time change inside the era: {out:?}");
    // The fact is still effective (grounded via r2) — and the diff of a
    // non-empty window where nothing changed is empty, so inspect the
    // timeline surface for the citation invariant instead: r1's token must
    // never appear.
    let line = timeline(&store, &treq("Alice", None, "", None, None, "2026-03-01", 50));
    let paris = line.entries.iter().find(|e| e.object == "Paris").expect("grounded via live evidence");
    let dead = crate::citation::token_for(&pid1);
    assert!(!paris.citations.contains(&dead), "revoked backing never emits a dead token: {:?}", paris.citations);
    assert!(paris.citations.contains(&crate::citation::token_for(&pid2)), "live backing still cited");
}

#[test]
fn diff_superseded_and_expired_removal_reasons() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("s1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "s1");
    write(&mut store, "k-p", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    write(&mut store, "k-b", "Berlin", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Berlin")]);
    // Multi-cardinality membership expiring naturally: valid_until closes it.
    imp(&mut store, entry("s2", "a", "alpha", "2026-01-01"), "Alice is a member of the chess club.");
    let (mpid, mtext) = passage(&store, "s2");
    let mut mem = spec("k-m", "the chess club", "multi", "2026-01-01", vec![support(&mpid, &mtext, "Alice is a member of the chess club")]);
    mem.predicate = "member_of".into();
    mem.fact_semantics = "membership".into();
    upsert_fact(&mut store, &mem).unwrap();
    // Close the membership's interval in-place so it expires naturally.
    let fid = store.conn.query_row(
        "SELECT fact_id FROM fact_idempotency_keys WHERE idempotency_key = 'k-m'", [], |r| r.get::<_, String>(0)).unwrap();
    store.conn.execute(
        "UPDATE facts SET valid_until = '2026-02-10', valid_until_epoch = ?2 WHERE fact_id = ?1",
        rusqlite::params![fid, crate::facts::unix_seconds_from_iso("2026-02-10").unwrap()],
    ).unwrap();

    let out = diff(&store, &dreq("2026-01-15", "2026-03-01", None, None, "", 50));
    // The membership row was present at since, naturally expired at until.
    let expired = out.removed.iter().find(|f| f.predicate == "member_of").expect("membership removal detected");
    assert_eq!(expired.removal_reason.as_deref(), Some("expired"), "{expired:?}");
    assert!(!expired.evidence_withdrawn, "evidence still openable: revocation never happened");
    assert!(!expired.citations.is_empty(), "openable citations retained");
    // The Paris supersession is a transition, never a removal.
    assert!(!out.removed.iter().any(|f| f.object == "Paris"), "superseded rows in transitions never double-report as removals");
}

#[test]
fn diff_case_exact_scope_lanes_stay_distinct() {
    // PROD and prod are distinct scope lanes: a change inside one lane is a
    // transition of THAT lane only, and unscoped reads never merge them.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("sc1", "a", "alpha", "2026-01-01"), "The deploy target is prod-us. The deploy target is prod-eu.");
    let (pid, text) = passage(&store, "sc1");
    let mut upper = spec("k-upper", "prod-us", "single", "2026-01-01", vec![support(&pid, &text, "The deploy target is prod-us")]);
    upper.predicate = "deploy_target".into();
    upper.subject = "deployer".into();
    upper.scope = "PROD".into();
    write_full(&mut store, &upper);
    let mut lower = spec("k-lower", "prod-us", "single", "2026-01-01", vec![support(&pid, &text, "The deploy target is prod-us")]);
    lower.predicate = "deploy_target".into();
    lower.subject = "deployer".into();
    lower.scope = "prod".into();
    write_full(&mut store, &lower);

    // Update only the PROD lane.
    imp(&mut store, entry("sc2", "a", "alpha", "2026-02-01"), "The deploy target is prod-eu.");
    let (pid2, text2) = passage(&store, "sc2");
    let mut upper2 = spec("k-upper2", "prod-eu", "single", "2026-02-01", vec![support(&pid2, &text2, "The deploy target is prod-eu")]);
    upper2.predicate = "deploy_target".into();
    upper2.subject = "deployer".into();
    upper2.scope = "PROD".into();
    write_full(&mut store, &upper2);

    let out = diff(&store, &dreq("2026-01-15", "2026-03-01", None, None, "", 50));
    assert_eq!(out.updated.len(), 1, "exactly one lane transitioned: {out:?}");
    assert_eq!(out.updated[0].scope, "PROD", "the PROD lane, never the prod lane");
    assert_eq!(out.updated[0].before[0].object, "prod-us");
    assert_eq!(out.updated[0].after[0].object, "prod-eu");
    // The prod lane is untouched: no second transition, no removal.
    assert!(out.removed.is_empty() && out.added.is_empty(), "{out:?}");
    // Scoped reads collapse visible rows into one overlay lane — and scope
    // visibility matching is case-INSENSITIVE (exactly the pipeline's
    // supersedes_in_scope rule), so both prod/PROD rows overlay into a
    // "prod" read: the transition fires there too, inside the single
    // overlay lane "".
    let lane = diff(&store, &dreq("2026-01-15", "2026-03-01", None, None, "prod", 50));
    assert_eq!(lane.updated.len(), 1, "overlay lane carries the transition: {lane:?}");
    assert_eq!(lane.updated[0].scope, "", "scoped reads compare inside the single overlay lane");
    // A genuinely foreign scope sees neither row: zero visibility, zero
    // changes — wrong-scope lanes never leak into scoped reads.
    let foreign = diff(&store, &dreq("2026-01-15", "2026-03-01", None, None, "production", 50));
    assert_eq!(foreign.total_changes, 0, "wrong-scope rows invisible in scoped reads: {foreign:?}");
}

#[test]
fn diff_oracle_free_foreign_invisibility() {
    // Baseline: alpha-only store.
    let (_d1, mut base) = test_store();
    imp(&mut base, entry("fb1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (bpid, btext) = passage(&base, "fb1");
    write(&mut base, "k-p", "Paris", "single", "2026-01-01", vec![support(&bpid, &btext, "Alice lives in Paris")]);
    let baseline = diff(&base, &dreq("2026-01-15", "2026-03-01", None, None, "", 50));

    // Poisoned: identical PLUS an unshared foreign-project write. The
    // foreign project is invisible to the alpha credential — the diff must
    // be byte-identical.
    let (_d2, mut poisoned) = test_store();
    imp(&mut poisoned, entry("fb1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (ppid, ptext) = passage(&poisoned, "fb1");
    write(&mut poisoned, "k-p", "Paris", "single", "2026-01-01", vec![support(&ppid, &ptext, "Alice lives in Paris")]);
    imp(&mut poisoned, entry("fx1", "a", "foreign", "2026-02-01"), "Bob lives in Rome.");
    let (fpid, ftext) = passage(&poisoned, "fx1");
    let mut foreign_spec = spec("k-f", "Rome", "single", "2026-02-01", vec![support(&fpid, &ftext, "Bob lives in Rome")]);
    foreign_spec.project = "foreign".into();
    foreign_spec.subject = "Bob".into();
    upsert_fact(&mut poisoned, &foreign_spec).unwrap();

    let probe = diff(&poisoned, &dreq("2026-01-15", "2026-03-01", None, None, "", 50));
    assert_eq!(probe, baseline, "unshared foreign writes never leak into diffs\nprobe: {probe:?}\nbaseline: {baseline:?}");
}

#[test]
fn diff_validation_rejects_malformed_input() {
    let (_d, store) = test_store();
    assert!(memory_diff_snapshot(&store, &projects(), &dreq("not-a-date", "2026-03-01", None, None, "", 50)).is_err());
    assert!(memory_diff_snapshot(&store, &projects(), &dreq("2026-02-31", "2026-03-01", None, None, "", 50)).is_err(), "invalid calendar date");
    assert!(memory_diff_snapshot(&store, &projects(), &dreq("2026-03-01", "2026-01-01", None, None, "", 50)).is_err(), "since > until");
    assert!(memory_diff_snapshot(&store, &projects(), &dreq("2026-01-01", "2026-03-01", None, None, "", 0)).is_err());
    assert!(memory_diff_snapshot(&store, &projects(), &dreq("2026-01-01", "2026-03-01", None, None, "", 201)).is_err());
}

#[test]
fn diff_subject_and_predicate_filtering() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("sf1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Bob lives in Rome.");
    let (pid, text) = passage(&store, "sf1");
    write(&mut store, "k-p", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    let mut bob = spec("k-bob", "Rome", "single", "2026-01-01", vec![support(&pid, &text, "Bob lives in Rome")]);
    bob.subject = "Bob".into();
    upsert_fact(&mut store, &bob).unwrap();

    // Subject filtering isolates exactly one entity's rows: both Alice and
    // Bob are quiet in this window, but the filtered load-out provably
    // resolves entities — adding a change under one subject never surfaces
    // under the other.
    imp(&mut store, entry("sf2", "a", "alpha", "2026-02-01"), "Alice lives in Berlin.");
    let (pid2, text2) = passage(&store, "sf2");
    let mut berlin = spec("k-berlin", "Berlin", "single", "2026-02-01", vec![support(&pid2, &text2, "Alice lives in Berlin")]);
    berlin.valid_from = Some("2026-02-01".into());
    upsert_fact(&mut store, &berlin).unwrap();
    let alice = diff(&store, &dreq("2026-01-15", "2026-03-01", Some("Alice"), None, "", 50));
    assert_eq!(alice.updated.len(), 1, "alice supersession captured: {alice:?}");
    let alice_subject = alice.updated[0].subject_entity_id.clone();
    let bobdiff = diff(&store, &dreq("2026-01-15", "2026-03-01", Some("Bob"), None, "", 50));
    assert_eq!(bobdiff.total_changes, 0, "alice's change never surfaces under bob: {bobdiff:?}");
    assert_ne!(alice_subject, bobdiff.updated.first().map(|t| t.subject_entity_id.clone()).unwrap_or_default());
    // Predicate filtering.
    let pred = diff(&store, &dreq("2026-01-15", "2026-03-01", None, Some("lives_in"), "", 50));
    assert!(pred.updated.iter().all(|t| t.predicate == "lives_in"));
    // Unknown subject: empty diff, never an error.
    let nobody = diff(&store, &dreq("2026-01-15", "2026-03-01", Some("Nobody"), None, "", 50));
    assert_eq!(nobody.total_changes, 0);
}

#[test]
fn timeline_edge_closure_never_leaks_other_entities_facts() {
    // Alice's fact depends on Bob's and contradicts Carol's: the edge
    // closure loads Bob's and Carol's rows as TRUTH INPUTS, but the
    // timeline is the requested subject's history — never the closure's.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ec1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (apid, atext) = passage(&store, "ec1");
    let alice = write(&mut store, "k-alice", "Paris", "single", "2026-01-01", vec![support(&apid, &atext, "Alice lives in Paris")]);
    imp(&mut store, entry("ec2", "a", "alpha", "2026-01-01"), "Bob lives in Rome.");
    let (bpid, btext) = passage(&store, "ec2");
    let bob = write_full(&mut store, &spec_full("k-bob", "Bob", "lives_in", "Rome", "single", "2026-01-01", vec![support(&bpid, &btext, "Bob lives in Rome")]));
    imp(&mut store, entry("ec3", "a", "alpha", "2026-01-01"), "Carol lives in Lyon.");
    let (cpid, ctext) = passage(&store, "ec3");
    let carol = write_full(&mut store, &spec_full("k-carol", "Carol", "lives_in", "Lyon", "single", "2026-01-01", vec![support(&cpid, &ctext, "Carol lives in Lyon")]));
    edge(&mut store, &alice, &bob, "depends_on");
    edge(&mut store, &alice, &carol, "contradicts");

    let out = timeline(&store, &treq("Alice", None, "", None, None, "2026-03-01", 50));
    assert!(out.total_entries >= 1, "alice rows present");
    assert!(out.entries.iter().all(|e| e.subject == "Alice"),
        "only alice rows: {:?}", out.entries.iter().map(|e| (&e.subject, &e.object)).collect::<Vec<_>>());
    assert!(!out.entries.iter().any(|e| e.object == "Rome" || e.object == "Lyon"),
        "zero bob/carol rows: {:?}", out.entries.iter().map(|e| (&e.subject, &e.object, &e.status)).collect::<Vec<_>>());
}

#[test]
fn timeline_corrected_fact_never_resurfaces() {
    // A fact under an effective incoming corrects edge is an owner-corrected
    // belief — not a historical reign. It must never resurface in the
    // timeline, least of all as "active" with a resurrected open interval.
    let (_d, mut store) = test_store();
    let target = write_grounded(&mut store, "cf1", "kcf1", "Bob", "lives_in", "Rome", "single", "2026-01-01", "2026-01-01");
    let corrector = write_grounded(&mut store, "cf2", "kcf2", "Bob", "works_at", "Globex", "single", "2026-01-01", "2026-01-01");
    edge(&mut store, &corrector, &target, "corrects");

    let out = timeline(&store, &treq("Bob", None, "", None, None, "2026-02-01", 50));
    assert!(!out.entries.iter().any(|e| e.object == "Rome"),
        "corrected fact never resurfaces: {:?}", out.entries.iter().map(|e| (&e.object, &e.status)).collect::<Vec<_>>());
    assert!(!out.entries.iter().any(|e| e.object == "Rome" && e.status == "active"),
        "never as active: {:?}", out.entries.iter().map(|e| (&e.object, &e.status)).collect::<Vec<_>>());
    // Control: the corrector row itself is ordinary timeline content.
    assert!(out.entries.iter().any(|e| e.object == "Globex"), "corrector visible: {:?}", out.entries.iter().map(|e| (&e.object, &e.status)).collect::<Vec<_>>());
}

#[test]
fn timeline_revoked_middle_successor_is_oracle_free_invisible() {
    // Paris (Jan) -> Berlin (Feb, evidence revoked) -> Rome (Mar), read at
    // Apr: the recomputed reigns must be byte-identical to a control store
    // where Berlin never existed. In particular Paris's reign closes at
    // Rome's opening (2026-03-01) — never at the revoked intermediate
    // successor's write-time date (2026-02-01).
    let build = |revoke_berlin: bool| {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("rm1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
        let (pid1, text1) = passage(&store, "rm1");
        write(&mut store, "k-paris", "Paris", "single", "2026-01-01", vec![support(&pid1, &text1, "Alice lives in Paris")]);
        if revoke_berlin {
            imp(&mut store, entry("rm2", "a", "alpha", "2026-02-01"), "Alice lives in Berlin.");
            let (pid2, text2) = passage(&store, "rm2");
            write(&mut store, "k-berlin", "Berlin", "single", "2026-02-01", vec![support(&pid2, &text2, "Alice lives in Berlin")]);
        }
        imp(&mut store, entry("rm3", "a", "alpha", "2026-03-01"), "Alice lives in Rome.");
        let (pid3, text3) = passage(&store, "rm3");
        write(&mut store, "k-rome", "Rome", "single", "2026-03-01", vec![support(&pid3, &text3, "Alice lives in Rome")]);
        if revoke_berlin {
            revoke(&store, "rm2", "alpha").unwrap();
        }
        (store, _d)
    };
    let (control, _dc) = build(false);
    let (poisoned, _dp) = build(true);
    let control_out = timeline(&control, &treq("Alice", None, "", None, None, "2026-04-01", 50));
    let poisoned_out = timeline(&poisoned, &treq("Alice", None, "", None, None, "2026-04-01", 50));
    assert_eq!(poisoned_out, control_out,
        "revoked intermediate successor is oracle-free invisible\npoisoned: {poisoned_out:?}\ncontrol: {control_out:?}");
    let paris = poisoned_out.entries.iter().find(|e| e.object == "Paris").expect("paris reign present");
    assert_eq!(paris.valid_until.as_deref(), Some("2026-03-01"),
        "paris closes at rome's opening, never the revoked successor's date: {paris:?}");
    assert!(!poisoned_out.entries.iter().any(|e| e.object == "Berlin"), "berlin invisible");
}

#[test]
fn diff_multi_cardinality_in_place_transition_surfaces_in_updated() {
    // A multi-cardinality fact whose singleton premise is superseded across
    // the window degrades active -> stale_dependency in place: same durable
    // row, changed truth. The diff must surface it in `updated` with the
    // before/after pair even though no slot succession occurred.
    let (_d, mut store) = test_store();
    let premise_v1 = write_grounded(&mut store, "mt1", "kmt1", "Company", "allows", "remote work", "single", "2026-01-01", "2026-01-01");
    let dependent = write_grounded(&mut store, "mt2", "kmt2", "Company", "recommends", "hiring remote workers", "multi", "2026-01-05", "2026-01-05");
    edge(&mut store, &dependent, &premise_v1, "depends_on");
    let _premise_v2 = write_grounded(&mut store, "mt3", "kmt3", "Company", "allows", "office only", "single", "2026-02-01", "2026-02-01");

    let out = diff(&store, &dreq("2026-01-15", "2026-03-01", None, None, "", 50));
    let transition = out.updated.iter().find(|t| t.predicate == "recommends")
        .unwrap_or_else(|| panic!("multi in-place transition surfaced in updated: {:?}", out.updated.iter().map(|t| (&t.predicate, &t.before[0].status, &t.after[0].status)).collect::<Vec<_>>()));
    assert_eq!(transition.before.len(), 1);
    assert_eq!(transition.after.len(), 1);
    assert_eq!(transition.before[0].status, "active", "before: {:?}", transition.before[0]);
    assert_eq!(transition.after[0].status, "stale_dependency", "after: {:?}", transition.after[0]);
    assert!(out.total_changes >= 1, "counted: {}", out.total_changes);
}

#[test]
fn timeline_scoped_override_effective_status() {
    // Scoped-overlay dominance is a beliefs-channel filter that never
    // mutates row status: without re-classification both the global base
    // and the scoped overlay would emit as simultaneously "active".
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ov1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "ov1");
    write(&mut store, "k-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    let mut berlin = spec("k-berlin", "Berlin", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Berlin")]);
    berlin.scope = "production".into();
    upsert_fact(&mut store, &berlin).unwrap();

    let out = timeline(&store, &treq("Alice", None, "production", None, None, "2026-03-01", 50));
    let paris = out.entries.iter().find(|e| e.object == "Paris").expect("paris reigned before the override");
    assert_eq!(paris.status, "superseded", "overridden base reads superseded in scope: {paris:?}");
    assert_eq!(paris.valid_until.as_deref(), Some("2026-02-01"), "closed at the overlay's opening: {paris:?}");
    let berlin = out.entries.iter().find(|e| e.object == "Berlin").expect("overlay present");
    assert_eq!(berlin.status, "active", "the winning overlay is active: {berlin:?}");

    // Same-date override: the base never held truth in this scope at all.
    let (_d2, mut store2) = test_store();
    imp(&mut store2, entry("ov2", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid2, text2) = passage(&store2, "ov2");
    write(&mut store2, "k-paris", "Paris", "single", "2026-01-01", vec![support(&pid2, &text2, "Alice lives in Paris")]);
    let mut berlin2 = spec("k-berlin", "Berlin", "single", "2026-01-01", vec![support(&pid2, &text2, "Alice lives in Berlin")]);
    berlin2.scope = "production".into();
    upsert_fact(&mut store2, &berlin2).unwrap();
    let out2 = timeline(&store2, &treq("Alice", None, "production", None, None, "2026-03-01", 50));
    assert!(!out2.entries.iter().any(|e| e.object == "Paris"),
        "dominated-at-start rows never emit in scope: {:?}", out2.entries.iter().map(|e| (&e.object, &e.status)).collect::<Vec<_>>());
    assert!(out2.entries.iter().any(|e| e.object == "Berlin" && e.status == "active"),
        "the overlay emits active: {:?}", out2.entries.iter().map(|e| (&e.object, &e.status)).collect::<Vec<_>>());
}

#[test]
fn diff_window_expiry_not_revocation() {
    // A membership whose backing revision was SCHEDULED to end
    // (effective_until) expires naturally on the calendar — that is not a
    // revocation or deletion, and the removal classification must say so.
    let (_d, mut store) = test_store();
    let mut e = entry("wexp1", "a", "alpha", "2026-01-01");
    e.effective_until = Some("2026-02-01".into());
    imp(&mut store, e, "Alice is a member of the chess club.");
    let (pid, text) = passage(&store, "wexp1");
    let mut mem = spec("k-mem", "the chess club", "multi", "2026-01-01", vec![support(&pid, &text, "Alice is a member of the chess club")]);
    mem.predicate = "member_of".into();
    mem.fact_semantics = "membership".into();
    upsert_fact(&mut store, &mem).unwrap();

    let out = diff(&store, &dreq("2026-01-15", "2026-03-01", None, None, "", 50));
    let removal = out.removed.iter().find(|f| f.predicate == "member_of").expect("membership removal detected");
    assert_eq!(removal.removal_reason.as_deref(), Some("expired"),
        "scheduled window expiry is never revocation: {removal:?}");
}

#[test]
fn timeline_inclusive_end_date_timestamp() {
    // Calendar `to` bounds the whole day it names: an episode stamped
    // mid-afternoon ON the end date overlaps the window, while a `to` of
    // the previous day excludes it.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ts1", "a", "alpha", "2025-01-05"), "Alice painted the fence.");
    let (pid, text) = passage(&store, "ts1");
    let mut ep = spec("k-ep", "the fence", "multi", "2025-02-01T13:10:00Z", vec![support(&pid, &text, "Alice painted the fence")]);
    ep.predicate = "painted".into();
    ep.fact_semantics = "episode".into();
    upsert_fact(&mut store, &ep).unwrap();

    let inclusive = timeline(&store, &treq("Alice", None, "", None, Some("2025-02-01"), "2025-03-01", 50));
    assert!(inclusive.entries.iter().any(|e| e.predicate == "painted"),
        "same-day timestamp included: {:?}", inclusive.entries.iter().map(|e| (&e.predicate, &e.valid_from)).collect::<Vec<_>>());
    let excluded = timeline(&store, &treq("Alice", None, "", None, Some("2025-01-31"), "2025-03-01", 50));
    assert!(!excluded.entries.iter().any(|e| e.predicate == "painted"),
        "previous-day boundary excludes: {:?}", excluded.entries.iter().map(|e| (&e.predicate, &e.valid_from)).collect::<Vec<_>>());
}

#[test]
fn timeline_predicate_bounded_materialization() {
    // The predicate filter bounds the SQL seed itself: a filtered timeline
    // never materializes the entity's unrelated predicate slots at all.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("pb1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice notes things.");
    let (pid, text) = passage(&store, "pb1");
    write(&mut store, "k-lives", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    for i in 0..50 {
        let mut other = spec(&format!("k-other-{i}"), &format!("thing{i}"), "multi", "2026-01-01", vec![support(&pid, &text, "Alice notes things")]);
        other.predicate = format!("pred_{i}");
        upsert_fact(&mut store, &other).unwrap();
    }

    let snapshot = memory_timeline_snapshot(&store, &projects(), &treq("Alice", Some("lives_in"), "", None, None, "2026-03-01", 50)).unwrap();
    assert!(!snapshot.facts.is_empty(), "the lives_in slot loaded");
    assert!(snapshot.facts.iter().all(|f| f.predicate == "lives_in"),
        "only the bounded predicate materialized: {:?}", snapshot.facts.iter().map(|f| &f.predicate).collect::<Vec<_>>());
    // Control: the unfiltered read still covers every predicate.
    let full = memory_timeline_snapshot(&store, &projects(), &treq("Alice", None, "", None, None, "2026-03-01", 50)).unwrap();
    assert!(full.facts.len() > snapshot.facts.len(), "unfiltered reads load the full history");
    assert!(full.facts.iter().any(|f| f.predicate == "pred_7"));
}

#[test]
fn timeline_preserves_reentered_historical_intervals() {
    // A retroactively inserted intervening value splits one durable row's
    // reconfirmed lineage into two disjoint reigns. The timeline must emit
    // BOTH Paris reigns — the completed January reign belongs to the same
    // fact row as the currently active March reign.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rein-p1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid1, text1) = passage(&store, "rein-p1");
    let paris_id = write(&mut store, "k-paris", "Paris", "single", "2026-01-01", vec![support(&pid1, &text1, "Alice lives in Paris")]);
    imp(&mut store, entry("rein-p2", "a", "alpha", "2026-03-01"), "Alice lives in Paris.");
    let (pid2, text2) = passage(&store, "rein-p2");
    let reconfirmed = upsert_fact(&mut store, &spec("k-paris-reconfirm", "Paris", "single", "2026-03-01", vec![support(&pid2, &text2, "Alice lives in Paris")])).unwrap();
    assert_eq!(reconfirmed.fact_id, paris_id, "the March reconfirmation folds into the same durable row");
    imp(&mut store, entry("rein-b1", "a", "alpha", "2026-02-01"), "Alice lives in Berlin.");
    let (pid3, text3) = passage(&store, "rein-b1");
    write(&mut store, "k-berlin", "Berlin", "single", "2026-02-01", vec![support(&pid3, &text3, "Alice lives in Berlin")]);

    let out = timeline(&store, &treq("Alice", None, "", None, None, "2026-04-01", 50));
    let rows: Vec<(&str, &str, Option<&str>, &str)> = out.entries.iter()
        .filter(|e| e.predicate == "lives_in")
        .map(|e| (e.object.as_str(), e.valid_from.as_str(), e.valid_until.as_deref(), e.status.as_str()))
        .collect();
    assert_eq!(rows, vec![
        ("Paris", "2026-01-01", Some("2026-02-01"), "superseded"),
        ("Berlin", "2026-02-01", Some("2026-03-01"), "superseded"),
        ("Paris", "2026-03-01", None, "active"),
    ], "every disjoint reign emits exactly once: {out:?}");

    let january = timeline(&store, &treq("Alice", None, "", Some("2026-01-01"), Some("2026-01-31"), "2026-04-01", 50));
    let jan_rows: Vec<(&str, &str, Option<&str>, &str)> = january.entries.iter()
        .filter(|e| e.predicate == "lives_in")
        .map(|e| (e.object.as_str(), e.valid_from.as_str(), e.valid_until.as_deref(), e.status.as_str()))
        .collect();
    assert_eq!(jan_rows, vec![("Paris", "2026-01-01", Some("2026-02-01"), "superseded")],
        "windowed reads see the re-entered row's earlier reign: {january:?}");
}

#[test]
fn timeline_scoped_overlay_no_historical_overlap() {
    // Scoped overlays dominate the global base pointwise through the whole
    // historical timeline, not only at as_of: the base reign closes exactly
    // where the first overlay opens, successive scoped reigns close at their
    // own successors, and windowed reads never see overlapping segments.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("scov1", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin. Alice lives in Rome.");
    let (pid, text) = passage(&store, "scov1");
    write(&mut store, "k-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    let mut berlin = spec("k-berlin", "Berlin", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Berlin")]);
    berlin.scope = "production".into();
    upsert_fact(&mut store, &berlin).unwrap();
    let mut rome = spec("k-rome", "Rome", "single", "2026-03-01", vec![support(&pid, &text, "Alice lives in Rome")]);
    rome.scope = "production".into();
    upsert_fact(&mut store, &rome).unwrap();

    let out = timeline(&store, &treq("Alice", None, "production", None, None, "2026-04-01", 50));
    let rows: Vec<(&str, &str, Option<&str>, &str)> = out.entries.iter()
        .filter(|e| e.predicate == "lives_in")
        .map(|e| (e.object.as_str(), e.valid_from.as_str(), e.valid_until.as_deref(), e.status.as_str()))
        .collect();
    assert_eq!(rows, vec![
        ("Paris", "2026-01-01", Some("2026-02-01"), "superseded"),
        ("Berlin", "2026-02-01", Some("2026-03-01"), "superseded"),
        ("Rome", "2026-03-01", None, "active"),
    ], "overlap-free scoped overlay timeline: {out:?}");

    let february = timeline(&store, &treq("Alice", None, "production", Some("2026-02-01"), Some("2026-02-28"), "2026-04-01", 50));
    let feb_rows: Vec<(&str, &str, Option<&str>, &str)> = february.entries.iter()
        .filter(|e| e.predicate == "lives_in")
        .map(|e| (e.object.as_str(), e.valid_from.as_str(), e.valid_until.as_deref(), e.status.as_str()))
        .collect();
    assert_eq!(feb_rows, vec![("Berlin", "2026-02-01", Some("2026-03-01"), "superseded")],
        "the February window contains Berlin alone: {february:?}");
}

#[test]
fn timeline_and_diff_never_emit_timelessly_unopenable_citations() {
    // A claim revision whose support is later superseded remains legitimate
    // historical evidence for temporal reads before the correction, yet its
    // citation is timelessly unopenable: citation opens evaluate support in
    // the immutable now. Timeline and diff must therefore filter backing by
    // the canonical openability rule instead of temporal eligibility alone.
    let (_d, mut store) = test_store();
    let mut sup = entry("oc-sup", "a", "alpha", "2026-01-01");
    sup.effective_from = Some("2026-01-01".into());
    imp(&mut store, sup, "Independent support evidence.");
    let mut claim = entry("oc-claim", "c", "alpha", "2026-01-02");
    claim.effective_from = Some("2026-01-01".into());
    claim.supports = vec!["oc-sup".to_string()];
    imp(&mut store, claim, "Alice lives in Paris.");
    let mut sup2 = entry("oc-sup2", "a", "alpha", "2026-02-01");
    sup2.effective_from = Some("2026-02-01".into());
    sup2.supersedes = Some("oc-sup".into());
    sup2.supersede_mode = "full".into();
    imp(&mut store, sup2, "Corrected independent support evidence.");
    let (claim_pid, claim_text) = passage(&store, "oc-claim");
    write(&mut store, "k-paris", "Paris", "single", "2026-01-05", vec![support(&claim_pid, &claim_text, "Alice lives in Paris")]);
    imp(&mut store, entry("oc-live", "l", "alpha", "2026-01-15"), "Alice lives in Berlin.");
    let (live_pid, live_text) = passage(&store, "oc-live");
    write(&mut store, "k-berlin", "Berlin", "single", "2026-01-15", vec![support(&live_pid, &live_text, "Alice lives in Berlin")]);

    let dead_token = crate::citation::token_for(&claim_pid);
    assert!(store.open_citation_for_projects(&dead_token, &projects()).unwrap().is_none(),
        "the support-invalidated claim citation is canonically unopenable");

    let line = timeline(&store, &treq("Alice", None, "", None, None, "2026-01-15", 50));
    assert!(!line.entries.iter().flat_map(|e| e.citations.iter()).any(|token| token == &dead_token),
        "timeline never emits the dead token: {line:?}");
    let emitted: Vec<&String> = line.entries.iter().flat_map(|e| e.citations.iter()).collect();
    assert!(!emitted.is_empty(), "the live successor keeps this citation check non-vacuous");
    for token in emitted {
        assert!(store.open_citation_for_projects(token, &projects()).unwrap().is_some(),
            "every timeline token opens canonically: {token}");
    }
    assert!(!line.entries.iter().any(|e| e.object == "Paris"),
        "a row with zero openable backing is skipped rather than emitted ungrounded: {line:?}");

    let out = diff(&store, &dreq("2026-01-10", "2026-01-20", None, None, "", 50));
    assert!(!out.updated.iter()
        .flat_map(|tr| tr.before.iter().chain(tr.after.iter()))
        .chain(out.added.iter()).chain(out.removed.iter())
        .flat_map(|fact| fact.citations.iter())
        .any(|token| token == &dead_token), "diff never emits the dead token: {out:?}");
    let transition = out.updated.iter().find(|tr| tr.predicate == "lives_in").expect("Paris to Berlin transition");
    assert_eq!(transition.before.len(), 1);
    assert!(transition.before[0].citations.is_empty(), "dead backing is filtered: {:?}", transition.before[0]);
    assert!(transition.before[0].evidence_withdrawn, "empty openable backing marks evidence_withdrawn");
    assert!(!transition.after[0].citations.is_empty(), "live successor citations still emit");
}

#[test]
fn diff_transitive_revision_supersession_not_revocation() {
    // r1 <- r2 <- r3: at the until horizon r2 is itself superseded, so a
    // one-hop scan of ELIGIBLE successors cannot see any replacement for r1.
    // Removal classification must use the canonical transitive superseded
    // set instead of mistaking that chain shape for revocation/deletion.
    let (_d, mut store) = test_store();
    let mut r1 = entry("tr-r1", "a", "alpha", "2026-01-01");
    r1.effective_from = Some("2026-01-01".into());
    imp(&mut store, r1, "Alice is a member of the chess club.");
    let mut r2 = entry("tr-r2", "a", "alpha", "2026-02-01");
    r2.effective_from = Some("2026-02-01".into());
    r2.supersedes = Some("tr-r1".into());
    r2.supersede_mode = "full".into();
    imp(&mut store, r2, "Intermediate correction.");
    let mut r3 = entry("tr-r3", "a", "alpha", "2026-02-15");
    r3.effective_from = Some("2026-02-15".into());
    r3.supersedes = Some("tr-r2".into());
    r3.supersede_mode = "full".into();
    imp(&mut store, r3, "Final correction.");
    let (pid, text) = passage(&store, "tr-r1");
    let mut membership = spec("k-member", "the chess club", "multi", "2026-01-05", vec![support(&pid, &text, "Alice is a member of the chess club")]);
    membership.predicate = "member_of".into();
    membership.fact_semantics = "membership".into();
    upsert_fact(&mut store, &membership).unwrap();

    let out = diff(&store, &dreq("2026-01-15", "2026-03-01", None, None, "", 50));
    let removal = out.removed.iter().find(|fact| fact.predicate == "member_of")
        .unwrap_or_else(|| panic!("membership removal present: {out:?}"));
    assert_eq!(removal.removal_reason.as_deref(), Some("superseded"),
        "transitive supersession is never misclassified as revocation: {removal:?}");
}

#[test]
fn reconfirmation_never_creates_false_supersession_or_diff() {
    // A later reconfirmation of the same uninterrupted value extends the
    // active reign; it is not a successor. A read between the original
    // assertion and the reconfirmation therefore sees an open ACTIVE Paris
    // interval grounded only in evidence already valid at that read.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("rc-r1", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid1, text1) = passage(&store, "rc-r1");
    write(&mut store, "k-paris", "Paris", "single", "2026-01-01", vec![support(&pid1, &text1, "Alice lives in Paris")]);
    imp(&mut store, entry("rc-r2", "b", "alpha", "2026-03-01"), "Alice lives in Paris.");
    let (pid2, text2) = passage(&store, "rc-r2");
    write(&mut store, "k-paris-again", "Paris", "single", "2026-03-01", vec![support(&pid2, &text2, "Alice lives in Paris")]);

    let line = timeline(&store, &treq("Alice", None, "", None, None, "2026-02-01", 50));
    let paris = line.entries.iter().find(|e| e.object == "Paris").unwrap_or_else(|| panic!("Paris present: {line:?}"));
    assert_eq!(paris.status, "active", "unbroken reconfirmation never supersedes the containing reign: {paris:?}");
    assert_eq!(paris.valid_until, None, "the containing reign remains open: {paris:?}");
    let jan_token = crate::citation::token_for(&pid1);
    let mar_token = crate::citation::token_for(&pid2);
    assert!(paris.citations.contains(&jan_token), "January evidence grounds the February read: {:?}", paris.citations);
    assert!(!paris.citations.contains(&mar_token), "future reconfirmation evidence never leaks backward: {:?}", paris.citations);

    let out = diff(&store, &dreq("2026-02-01", "2026-04-01", None, None, "", 50));
    assert_eq!(out.total_changes, 0, "a mere reconfirmation is not a diff change: {out:?}");
}

#[test]
fn timeline_reentered_intervals_cite_their_own_revisions() {
    // The same durable Paris row reigns twice around a retroactive Berlin
    // interruption. Citation attribution is interval-parametric: January
    // Paris cites only January evidence, Berlin only its own evidence, and
    // the active March reign only the March reconfirmation.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("ti-r-jan", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid_jan, text_jan) = passage(&store, "ti-r-jan");
    write(&mut store, "k-paris", "Paris", "single", "2026-01-01", vec![support(&pid_jan, &text_jan, "Alice lives in Paris")]);
    imp(&mut store, entry("ti-r-mar", "b", "alpha", "2026-03-01"), "Alice lives in Paris.");
    let (pid_mar, text_mar) = passage(&store, "ti-r-mar");
    write(&mut store, "k-paris-again", "Paris", "single", "2026-03-01", vec![support(&pid_mar, &text_mar, "Alice lives in Paris")]);
    imp(&mut store, entry("ti-r-feb", "c", "alpha", "2026-02-01"), "Alice lives in Berlin.");
    let (pid_feb, text_feb) = passage(&store, "ti-r-feb");
    write(&mut store, "k-berlin", "Berlin", "single", "2026-02-01", vec![support(&pid_feb, &text_feb, "Alice lives in Berlin")]);

    let out = timeline(&store, &treq("Alice", None, "", None, None, "2026-04-01", 50));
    let revisions_for = |object: &str, valid_from: &str| -> Vec<String> {
        let entry = out.entries.iter()
            .find(|e| e.object == object && e.valid_from == valid_from)
            .unwrap_or_else(|| panic!("{object} at {valid_from} present: {out:?}"));
        assert!(!entry.citations.is_empty(), "the interval is grounded: {entry:?}");
        let mut revisions: Vec<String> = entry.citations.iter()
            .map(|token| store.open_citation_for_projects(token, &projects()).unwrap()
                .unwrap_or_else(|| panic!("emitted citation opens: {token}"))
                .revision)
            .collect();
        revisions.sort();
        revisions
    };
    assert_eq!(revisions_for("Paris", "2026-01-01"), vec!["ti-r-jan".to_string()]);
    assert_eq!(revisions_for("Berlin", "2026-02-01"), vec!["ti-r-feb".to_string()]);
    assert_eq!(revisions_for("Paris", "2026-03-01"), vec!["ti-r-mar".to_string()]);
}

#[test]
fn timeline_and_diff_withhold_broken_conjunctive_support_group() {
    // One assertion is backed by the conjunction (claim evidence AND
    // independent corroboration). The claim revision becomes canonically
    // unopenable when its own support is superseded, while the independent
    // corroborator stays openable. The broken conjunction must withhold the
    // whole fact — never degrade silently to the surviving half.
    let (_d, mut store) = test_store();
    let mut sup = entry("cg-sup", "s", "alpha", "2026-01-01");
    sup.effective_from = Some("2026-01-01".into());
    imp(&mut store, sup, "Independent support evidence.");
    let mut claim = entry("cg-claim", "c", "alpha", "2026-01-02");
    claim.effective_from = Some("2026-01-01".into());
    claim.supports = vec!["cg-sup".to_string()];
    imp(&mut store, claim, "Alice lives in Paris.");
    imp(&mut store, entry("cg-live", "l", "alpha", "2026-01-03"), "Independent corroboration.");
    let mut sup2 = entry("cg-sup2", "s", "alpha", "2026-02-01");
    sup2.effective_from = Some("2026-02-01".into());
    sup2.supersedes = Some("cg-sup".into());
    sup2.supersede_mode = "full".into();
    imp(&mut store, sup2, "Corrected support evidence.");

    let (claim_pid, claim_text) = passage(&store, "cg-claim");
    let (live_pid, live_text) = passage(&store, "cg-live");
    let mut joint = spec("k-paris", "Paris", "single", "2026-01-05", vec![]);
    joint.support_groups = vec![vec![
        support(&claim_pid, &claim_text, "Alice lives in Paris"),
        support(&live_pid, &live_text, "Independent corroboration"),
    ]];
    upsert_fact(&mut store, &joint).unwrap();
    assert!(store.open_citation_for_projects(&crate::citation::token_for(&claim_pid), &projects()).unwrap().is_none(),
        "the claim half is canonically unopenable");
    assert!(store.open_citation_for_projects(&crate::citation::token_for(&live_pid), &projects()).unwrap().is_some(),
        "the corroborating half remains openable — non-vacuous broken-group check");

    let line = timeline(&store, &treq("Alice", None, "", None, None, "2026-01-20", 50));
    assert!(!line.entries.iter().any(|e| e.object == "Paris"),
        "a broken conjunction withholds the fact entirely: {line:?}");

    let out = diff(&store, &dreq("2026-01-01", "2026-01-20", Some("Alice"), None, "", 50));
    let added = out.added.iter().find(|fact| fact.object == "Paris")
        .unwrap_or_else(|| panic!("the historical addition is still reported: {out:?}"));
    assert!(added.citations.is_empty(), "never emit the surviving half of a broken conjunction: {added:?}");
    assert!(added.evidence_withdrawn, "broken conjunctive backing is withdrawn evidence: {added:?}");
}

#[test]
fn scoped_timeline_preserves_stale_dependency() {
    // Scoped-overlay segmentation resolves WHICH row wins each interval; it
    // must never launder the winning row's dependency degradation back into
    // a healthy lifecycle status.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("dep-ev", "a", "alpha", "2026-01-01"), "Alice has a base plan. Alice has a scoped plan. Alice permits the plan. Alice forbids the plan.");
    let (pid, text) = passage(&store, "dep-ev");
    let mut base = spec("k-base", "base plan", "single", "2026-01-01", vec![support(&pid, &text, "Alice has a base plan")]);
    base.predicate = "plan".into();
    upsert_fact(&mut store, &base).unwrap();
    let mut scoped = spec("k-scoped", "scoped plan", "single", "2026-01-05", vec![support(&pid, &text, "Alice has a scoped plan")]);
    scoped.predicate = "plan".into();
    scoped.scope = "production".into();
    let dependent = upsert_fact(&mut store, &scoped).unwrap().fact_id;
    let mut premise = spec("k-premise", "permits the plan", "single", "2026-01-01", vec![support(&pid, &text, "Alice permits the plan")]);
    premise.predicate = "plan_premise".into();
    let premise_id = upsert_fact(&mut store, &premise).unwrap().fact_id;
    edge(&mut store, &dependent, &premise_id, "depends_on");
    let mut replacement = spec("k-premise2", "forbids the plan", "single", "2026-02-01", vec![support(&pid, &text, "Alice forbids the plan")]);
    replacement.predicate = "plan_premise".into();
    upsert_fact(&mut store, &replacement).unwrap();

    let unscoped = timeline(&store, &treq("Alice", Some("plan"), "", None, None, "2026-03-01", 50));
    assert!(unscoped.entries.iter().any(|e| e.object == "scoped plan" && e.status == "stale_dependency"),
        "unscoped truth control degrades the dependent: {unscoped:?}");
    let out = timeline(&store, &treq("Alice", Some("plan"), "production", None, None, "2026-03-01", 50));
    let winner = out.entries.iter().find(|e| e.object == "scoped plan")
        .unwrap_or_else(|| panic!("scoped dependent emitted: {out:?}"));
    assert_eq!(winner.status, "stale_dependency", "scoped merge preserves dependency degradation: {out:?}");

    let d = diff(&store, &dreq("2026-01-10", "2026-03-01", Some("Alice"), Some("plan"), "production", 50));
    let transition = d.updated.iter().find(|tr| tr.after.iter().any(|fact| fact.object == "scoped plan"))
        .unwrap_or_else(|| panic!("dependency degradation is a scoped diff transition: {d:?}"));
    assert_eq!(transition.after[0].status, "stale_dependency", "scoped diff agrees with the timeline status: {transition:?}");
}

#[test]
fn scoped_timeline_resolves_case_variant_scopes() {
    // PROD and prod are one scoped lane for scoped reads even without any
    // global row. They must go through the same pointwise overlay resolver:
    // the earlier case variant closes exactly where the later one opens.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("case-ev", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Rome.");
    let (pid, text) = passage(&store, "case-ev");
    let mut paris = spec("k-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    paris.scope = "PROD".into();
    upsert_fact(&mut store, &paris).unwrap();
    let mut rome = spec("k-rome", "Rome", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Rome")]);
    rome.scope = "prod".into();
    upsert_fact(&mut store, &rome).unwrap();

    let out = timeline(&store, &treq("Alice", None, "prod", None, None, "2026-03-01", 50));
    let rows: Vec<(&str, &str, Option<&str>, &str)> = out.entries.iter()
        .filter(|e| e.predicate == "lives_in")
        .map(|e| (e.object.as_str(), e.valid_from.as_str(), e.valid_until.as_deref(), e.status.as_str()))
        .collect();
    assert_eq!(rows, vec![
        ("Paris", "2026-01-01", Some("2026-02-01"), "superseded"),
        ("Rome", "2026-02-01", None, "active"),
    ], "case variants resolve in one scoped lane: {out:?}");

    let d = diff(&store, &dreq("2026-01-15", "2026-03-01", Some("Alice"), None, "prod", 50));
    assert_eq!(d.updated.len(), 1, "case-variant succession is one diff transition: {d:?}");
    assert_eq!(d.updated[0].before[0].object, "Paris");
    assert_eq!(d.updated[0].after[0].object, "Rome");
}

#[test]
fn timeline_openability_avoids_full_store_revision_scan() {
    // Snapshot citation openability is candidate-targeted: hundreds of
    // unrelated revisions must not make timeline/diff pay a whole-store
    // metadata scan. The two read horizons are warmed once through the shared
    // eligibility cache, after which neither verb may invoke
    // `all_revision_meta` at all.
    let (_d, mut store) = test_store();
    for i in 0..500 {
        let text = format!("Unrelated note {i}.");
        imp(&mut store, entry(&format!("bulk-r{i}"), &format!("bulk-{i}"), "alpha", "2026-01-01"), &text);
    }
    imp(&mut store, entry("perf-support", "support", "alpha", "2026-01-01"), "Independent support evidence.");
    let mut alice_revision = entry("perf-alice", "alice", "alpha", "2026-01-01");
    alice_revision.supports = vec!["perf-support".to_string()];
    imp(&mut store, alice_revision, "Alice lives in Paris.");
    let (pid, text) = passage(&store, "perf-alice");
    write(&mut store, "k-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);

    // Warm both exact eligibility horizons through the public cached path.
    crate::store::eligible_revisions(&store, &projects(), "2026-03-01", "").unwrap();
    crate::store::eligible_revisions(&store, &projects(), "2026-01-01", "").unwrap();
    store.all_revision_meta_calls.set(0);

    let timeline_snapshot = memory_timeline_snapshot(&store, &projects(), &treq("Alice", None, "", None, None, "2026-03-01", 50)).unwrap();
    let diff_snapshot = memory_diff_snapshot(&store, &projects(), &dreq("2026-01-01", "2026-03-01", Some("Alice"), None, "", 50)).unwrap();
    assert_eq!(store.all_revision_meta_calls.get(), 0,
        "timeline/diff snapshots must use targeted openability plus the shared eligibility cache");
    let line = timeline_snapshot.resolve().unwrap();
    assert!(line.entries.iter().any(|e| e.object == "Paris"), "targeted support grounding keeps the fact openable: {line:?}");
    let diff_out = diff_snapshot.resolve().unwrap();
    assert_eq!(diff_out.status, "ok");
}

#[test]
fn diff_before_side_never_cites_revision_ineligible_at_since() {
    // r1 expires on 2026-03-01; r2 is suppressed only during Feb via a
    // windowed supersessor [2026-02-01, 2026-03-01), so r2 is ineligible at
    // `since = 2026-02-15` and eligible again at `until = 2026-04-01`.
    // The before-side Paris fact must require since ∩ until ∩ openable, so
    // it can never resurrect r2 after r1 expires.
    let (_d, mut store) = test_store();
    let mut r1 = entry("df-r1", "a", "alpha", "2026-01-01");
    r1.effective_from = Some("2026-01-01".into());
    r1.effective_until = Some("2026-03-01".into());
    imp(&mut store, r1, "Alice lives in Paris.");
    let mut r2 = entry("df-r2", "b", "alpha", "2026-01-02");
    r2.effective_from = Some("2026-01-01".into());
    imp(&mut store, r2, "Alice lives in Paris.");
    let mut r2_feb = entry("df-r2-feb", "b", "alpha", "2026-02-01");
    r2_feb.effective_from = Some("2026-02-01".into());
    r2_feb.effective_until = Some("2026-03-01".into());
    r2_feb.supersedes = Some("df-r2".into());
    r2_feb.supersede_mode = "full".into();
    imp(&mut store, r2_feb, "Temporary February correction.");
    let mut r_rome = entry("df-rome", "c", "alpha", "2026-03-01");
    r_rome.effective_from = Some("2026-03-01".into());
    imp(&mut store, r_rome, "Alice lives in Rome.");

    let (pid1, text1) = passage(&store, "df-r1");
    let (pid2, text2) = passage(&store, "df-r2");
    let (pid_rome, text_rome) = passage(&store, "df-rome");
    let mut paris = spec("k-paris", "Paris", "single", "2026-01-01", vec![]);
    paris.support_groups = vec![
        vec![support(&pid1, &text1, "Alice lives in Paris")],
        vec![support(&pid2, &text2, "Alice lives in Paris")],
    ];
    upsert_fact(&mut store, &paris).unwrap();
    write(&mut store, "k-rome", "Rome", "single", "2026-03-01", vec![support(&pid_rome, &text_rome, "Alice lives in Rome")]);

    let out = diff(&store, &dreq("2026-02-15", "2026-04-01", Some("Alice"), Some("lives_in"), "", 50));
    assert_eq!(out.updated.len(), 1, "Paris -> Rome transition expected: {out:?}");
    let before = &out.updated[0].before;
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].object, "Paris");
    assert!(before[0].citations.is_empty(), "must never cite r2 (ineligible at since): {before:?}");
    assert!(before[0].evidence_withdrawn, "empty before-side backing marks evidence_withdrawn: {before:?}");
    assert!(!out.updated[0].after[0].citations.is_empty(), "Rome successor retains openable citations");
}

#[test]
fn scoped_timeline_clipped_interval_never_cites_post_override_reaffirmation() {
    // Global Paris (Jan, r_jan) is overridden by production Rome (Feb, r_feb)
    // and later reaffirmed globally in March (r_mar). The clipped Jan-Feb
    // Paris interval must cite ONLY r_jan — never the post-override r_mar.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("sc-r-jan", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    imp(&mut store, entry("sc-r-feb", "b", "alpha", "2026-02-01"), "Alice lives in Rome.");
    imp(&mut store, entry("sc-r-mar", "c", "alpha", "2026-03-01"), "Alice lives in Paris.");
    let (pid_jan, text_jan) = passage(&store, "sc-r-jan");
    let (pid_feb, text_feb) = passage(&store, "sc-r-feb");
    let (pid_mar, text_mar) = passage(&store, "sc-r-mar");

    write(&mut store, "k-paris-jan", "Paris", "single", "2026-01-01", vec![support(&pid_jan, &text_jan, "Alice lives in Paris")]);
    let mut rome = spec("k-rome-feb", "Rome", "single", "2026-02-01", vec![support(&pid_feb, &text_feb, "Alice lives in Rome")]);
    rome.scope = "production".into();
    upsert_fact(&mut store, &rome).unwrap();
    write(&mut store, "k-paris-mar", "Paris", "single", "2026-03-01", vec![support(&pid_mar, &text_mar, "Alice lives in Paris")]);

    let out = timeline(&store, &treq("Alice", Some("lives_in"), "production", None, None, "2026-04-01", 50));
    let revisions_for = |object: &str, valid_from: &str| -> Vec<String> {
        let entry = out.entries.iter()
            .find(|e| e.object == object && e.valid_from == valid_from)
            .unwrap_or_else(|| panic!("{object} at {valid_from} present: {out:?}"));
        assert!(!entry.citations.is_empty(), "interval is grounded: {entry:?}");
        let mut revs: Vec<String> = entry.citations.iter()
            .map(|token| store.open_citation_for_projects(token, &projects()).unwrap()
                .unwrap_or_else(|| panic!("emitted citation opens: {token}"))
                .revision)
            .collect();
        revs.sort();
        revs
    };
    assert_eq!(revisions_for("Paris", "2026-01-01"), vec!["sc-r-jan".to_string()]);
    assert_eq!(revisions_for("Rome", "2026-02-01"), vec!["sc-r-feb".to_string()]);
}

#[test]
fn scoped_timeline_unopenable_override_never_resurrects_base() {
    // Global Paris (Jan) is overridden by production Rome (Feb). Rome's
    // backing claim revision is valid at as_of=2026-02-15, but its supports
    // revision is superseded later so Rome's citation is presently unopenable.
    // Rome must still close Paris as superseded — never resurrect Paris as active.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("uo-paris", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let mut sup = entry("uo-sup", "s", "alpha", "2026-01-01");
    sup.effective_from = Some("2026-01-01".into());
    imp(&mut store, sup, "Supporting evidence for Rome.");
    let mut rome_rev = entry("uo-rome", "r", "alpha", "2026-02-01");
    rome_rev.effective_from = Some("2026-02-01".into());
    rome_rev.supports = vec!["uo-sup".to_string()];
    imp(&mut store, rome_rev, "Alice lives in Rome.");
    let mut sup2 = entry("uo-sup2", "s", "alpha", "2026-03-01");
    sup2.effective_from = Some("2026-03-01".into());
    sup2.supersedes = Some("uo-sup".into());
    sup2.supersede_mode = "full".into();
    imp(&mut store, sup2, "Later replacement of support.");

    let (pid_paris, text_paris) = passage(&store, "uo-paris");
    let (pid_rome, text_rome) = passage(&store, "uo-rome");
    assert!(store.open_citation_for_projects(&crate::citation::token_for(&pid_rome), &projects()).unwrap().is_none(),
        "Rome citation is unopenable");

    write(&mut store, "k-paris", "Paris", "single", "2026-01-01", vec![support(&pid_paris, &text_paris, "Alice lives in Paris")]);
    let mut rome = spec("k-rome", "Rome", "single", "2026-02-01", vec![support(&pid_rome, &text_rome, "Alice lives in Rome")]);
    rome.scope = "production".into();
    upsert_fact(&mut store, &rome).unwrap();

    let out = timeline(&store, &treq("Alice", Some("lives_in"), "production", None, None, "2026-02-15", 50));
    let paris = out.entries.iter().find(|e| e.object == "Paris")
        .unwrap_or_else(|| panic!("Paris historical interval emitted: {out:?}"));
    assert_eq!(paris.status, "superseded", "unopenable override must still close base: {paris:?}");
    assert_eq!(paris.valid_until.as_deref(), Some("2026-02-01"), "Paris closes where Rome opens: {paris:?}");
    assert!(!out.entries.iter().any(|e| e.object == "Rome"), "unopenable Rome is withheld: {out:?}");
}

#[test]
fn diff_scoped_equal_authority_case_variant_conflict() {
    // PROD Paris and prod Rome at identical valid_from and equal authority
    // collapse into one scoped lane on scoped reads; both diff and timeline
    // must report BOTH as conflicted.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("cvc-ev", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Rome.");
    let (pid, text) = passage(&store, "cvc-ev");
    let mut paris = spec("k-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    paris.scope = "PROD".into();
    upsert_fact(&mut store, &paris).unwrap();
    let mut rome = spec("k-rome", "Rome", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Rome")]);
    rome.scope = "prod".into();
    upsert_fact(&mut store, &rome).unwrap();

    let line = timeline(&store, &treq("Alice", Some("lives_in"), "prod", None, None, "2026-02-01", 50));
    let mut line_statuses: Vec<(&str, &str)> = line.entries.iter()
        .map(|e| (e.object.as_str(), e.status.as_str()))
        .collect();
    line_statuses.sort();
    assert_eq!(line_statuses, vec![("Paris", "conflicted"), ("Rome", "conflicted")], "timeline reports both conflicted: {line:?}");

    let out = diff(&store, &dreq("2025-12-01", "2026-02-01", Some("Alice"), Some("lives_in"), "prod", 50));
    let mut added_statuses: Vec<(&str, &str)> = out.added.iter()
        .map(|f| (f.object.as_str(), f.status.as_str()))
        .collect();
    added_statuses.sort();
    assert_eq!(added_statuses, vec![("Paris", "conflicted"), ("Rome", "conflicted")], "diff matches timeline conflict: {out:?}");
}

#[test]
fn scoped_timeline_preserves_scheduled_future_successor_boundary() {
    // Global Paris (Jan), production Rome (Feb), production Lisbon (Apr).
    // Read at as_of=2026-03-01 in scope=production: Rome must preserve its
    // scheduled future replacement boundary (valid_until=2026-04-01,
    // status=superseded), matching unscoped timeline and scoped diff.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("sf-ev", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Rome. Alice lives in Lisbon.");
    let (pid, text) = passage(&store, "sf-ev");
    write(&mut store, "k-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    let mut rome = spec("k-rome", "Rome", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Rome")]);
    rome.scope = "production".into();
    upsert_fact(&mut store, &rome).unwrap();
    let mut lisbon = spec("k-lisbon", "Lisbon", "single", "2026-04-01", vec![support(&pid, &text, "Alice lives in Lisbon")]);
    lisbon.scope = "production".into();
    upsert_fact(&mut store, &lisbon).unwrap();

    let unscoped = timeline(&store, &treq("Alice", Some("lives_in"), "", None, None, "2026-03-01", 50));
    let u_rome = unscoped.entries.iter().find(|e| e.object == "Rome").expect("unscoped Rome");
    assert_eq!(u_rome.valid_until.as_deref(), Some("2026-04-01"));
    assert_eq!(u_rome.status, "superseded");

    let scoped = timeline(&store, &treq("Alice", Some("lives_in"), "production", None, None, "2026-03-01", 50));
    let s_rome = scoped.entries.iter().find(|e| e.object == "Rome").expect("scoped Rome");
    assert_eq!(s_rome.valid_until.as_deref(), Some("2026-04-01"), "preserves scheduled future successor: {s_rome:?}");
    assert_eq!(s_rome.status, "superseded", "preserves superseded status: {s_rome:?}");

    let d = diff(&store, &dreq("2026-01-15", "2026-03-01", Some("Alice"), Some("lives_in"), "production", 50));
    assert_eq!(d.updated.len(), 1, "Paris -> Rome transition: {d:?}");
    assert_eq!(d.updated[0].after[0].object, "Rome");
    assert_eq!(d.updated[0].after[0].valid_until.as_deref(), Some("2026-04-01"));
    assert_eq!(d.updated[0].after[0].status, "superseded");
}

#[test]
fn diff_conjunctive_group_partial_expiry_classifies_expired() {
    // One conjunctive support group {r_a (expires 2026-03-01), r_b (no expiry)}.
    // Only r_a disappears between since=2026-02-01 and until=2026-04-01, and
    // it expired naturally — removal_reason must be "expired", never
    // "revoked_or_deleted".
    let (_d, mut store) = test_store();
    let mut ra = entry("pe-ra", "a", "alpha", "2026-01-01");
    ra.effective_from = Some("2026-01-01".into());
    ra.effective_until = Some("2026-03-01".into());
    imp(&mut store, ra, "Alice is a member of the choir.");
    let mut rb = entry("pe-rb", "b", "alpha", "2026-01-02");
    rb.effective_from = Some("2026-01-01".into());
    imp(&mut store, rb, "Choir roster corroboration.");
    let (pid_a, text_a) = passage(&store, "pe-ra");
    let (pid_b, text_b) = passage(&store, "pe-rb");

    let mut membership = spec("k-member", "the choir", "multi", "2026-01-05", vec![]);
    membership.predicate = "member_of".into();
    membership.fact_semantics = "membership".into();
    membership.support_groups = vec![vec![
        support(&pid_a, &text_a, "Alice is a member of the choir"),
        support(&pid_b, &text_b, "Choir roster corroboration"),
    ]];
    upsert_fact(&mut store, &membership).unwrap();

    let out = diff(&store, &dreq("2026-02-01", "2026-04-01", Some("Alice"), Some("member_of"), "", 50));
    assert_eq!(out.removed.len(), 1, "expired membership removed: {out:?}");
    let removed = &out.removed[0];
    assert_eq!(removed.removal_reason.as_deref(), Some("expired"),
        "partial conjunctive expiry classifies as expired: {removed:?}");
    assert!(removed.evidence_withdrawn, "broken conjunction withdraws evidence: {removed:?}");
}

#[test]
fn diff_scoped_case_variant_conflict_with_scheduled_future_successor() {
    // Minimized regression for F8 soak seed 62: PROD Berlin (2026-04-01, open)
    // ties with prod Rome (2026-04-01, closed at 2026-06-01 by scheduled future
    // prod Paris). At as_of=2026-04-01 in scope="prod", BOTH timeline and diff
    // must report both Berlin and Rome as "conflicted" (not Rome as
    // "superseded" in diff).
    let (_d, mut store) = test_store();
    imp(&mut store, entry("s62-ev", "a", "alpha", "2026-01-01"), "Alice lives in Berlin. Alice lives in Rome. Alice lives in Paris.");
    let (pid, text) = passage(&store, "s62-ev");
    let mut berlin = spec("s62-berlin", "Berlin", "single", "2026-04-01", vec![support(&pid, &text, "Alice lives in Berlin")]);
    berlin.scope = "PROD".into();
    berlin.authority = 1;
    upsert_fact(&mut store, &berlin).unwrap();
    let mut rome = spec("s62-rome", "Rome", "single", "2026-04-01", vec![support(&pid, &text, "Alice lives in Rome")]);
    rome.scope = "prod".into();
    rome.authority = 1;
    upsert_fact(&mut store, &rome).unwrap();
    let mut paris = spec("s62-paris", "Paris", "single", "2026-06-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    paris.scope = "prod".into();
    paris.authority = 2;
    upsert_fact(&mut store, &paris).unwrap();

    let line = timeline(&store, &treq("Alice", Some("lives_in"), "prod", None, None, "2026-04-01", 50));
    let mut line_statuses: Vec<(&str, &str, Option<&str>)> = line.entries.iter()
        .map(|e| (e.object.as_str(), e.status.as_str(), e.valid_until.as_deref()))
        .collect();
    line_statuses.sort();
    assert_eq!(line_statuses, vec![
        ("Berlin", "conflicted", None),
        ("Rome", "conflicted", Some("2026-06-01")),
    ], "timeline reports both conflicted while preserving Rome's future boundary: {line:?}");

    let out = diff(&store, &dreq("2026-02-01", "2026-04-01", Some("Alice"), Some("lives_in"), "prod", 50));
    let mut added_statuses: Vec<(&str, &str, Option<&str>)> = out.added.iter()
        .map(|f| (f.object.as_str(), f.status.as_str(), f.valid_until.as_deref()))
        .collect();
    added_statuses.sort();
    assert_eq!(added_statuses, vec![
        ("Berlin", "conflicted", None),
        ("Rome", "conflicted", Some("2026-06-01")),
    ], "diff matches timeline on cross-scope conflict with future successor: {out:?}");
}

#[test]
fn scoped_timeline_expires_candidate_at_exact_as_of_boundary() {
    // Minimized regression for F8 soak seed 3885: prod Lisbon (01-01..06-01)
    // corrects PROD Paris (04-01), while PROD Rome (02-01..04-01) closes at
    // exactly as_of=2026-04-01. In scope="prod" at as_of=2026-04-01, Rome must
    // close as superseded (never stretch past as_of as active) and Lisbon must
    // resume, matching diff(2026-02-01, 2026-04-01, scope="prod").
    let (_d, mut store) = test_store();
    imp(&mut store, entry("s3885-ev", "a", "alpha", "2026-01-01"), "Alice lives in Lisbon. Alice lives in Rome. Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "s3885-ev");
    let mut lisbon = spec("s3885-lisbon", "Lisbon", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Lisbon")]);
    lisbon.scope = "prod".into();
    lisbon.authority = 0;
    let lisbon_id = upsert_fact(&mut store, &lisbon).unwrap().fact_id;
    let mut rome = spec("s3885-rome", "Rome", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Rome")]);
    rome.scope = "PROD".into();
    rome.authority = 1;
    upsert_fact(&mut store, &rome).unwrap();
    let mut paris = spec("s3885-paris", "Paris", "single", "2026-04-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    paris.scope = "PROD".into();
    paris.authority = 2;
    let paris_id = upsert_fact(&mut store, &paris).unwrap().fact_id;
    let mut berlin = spec("s3885-berlin", "Berlin", "single", "2026-06-01", vec![support(&pid, &text, "Alice lives in Berlin")]);
    berlin.scope = "prod".into();
    berlin.authority = 2;
    upsert_fact(&mut store, &berlin).unwrap();
    edge(&mut store, &lisbon_id, &paris_id, "corrects");

    let line = timeline(&store, &treq("Alice", Some("lives_in"), "prod", None, None, "2026-04-01", 50));
    let rome_entry = line.entries.iter().find(|e| e.object == "Rome").expect("historical Rome present");
    assert_eq!(rome_entry.status, "superseded", "Rome expires at exact as_of boundary: {rome_entry:?}");
    assert_eq!(rome_entry.valid_until.as_deref(), Some("2026-04-01"));
    let resumed_lisbon = line.entries.iter()
        .find(|e| e.object == "Lisbon" && e.valid_from == "2026-04-01")
        .unwrap_or_else(|| panic!("resumed Lisbon present at 2026-04-01: {line:?}"));
    assert_eq!(resumed_lisbon.status, "superseded");
    assert_eq!(resumed_lisbon.valid_until.as_deref(), Some("2026-06-01"));
    assert!(!resumed_lisbon.citations.is_empty());

    let d = diff(&store, &dreq("2026-02-01", "2026-04-01", Some("Alice"), Some("lives_in"), "prod", 50));
    assert_eq!(d.updated.len(), 1, "Rome -> Lisbon transition: {d:?}");
    assert_eq!(d.updated[0].after[0].object, "Lisbon");
    assert_eq!(d.updated[0].after[0].status, resumed_lisbon.status);
}

#[test]
fn authority_merge_is_ingestion_order_independent() {
    // Two same-date global Paris assertions carry authorities 1 and 3. Even
    // when write-time row merging preserves the FIRST ingested durable
    // authority, the effective read-time authority is assertion-derived and
    // must therefore be 3 in both ingestion orders, outranking scoped Rome
    // authority 2.
    let build = |low_first: bool| {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("am-ev", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Rome.");
        let (pid, text) = passage(&store, "am-ev");
        let mut write_city = |key: &str, object: &str, scope: &str, authority: i64| {
            let mut s = spec(key, object, "single", "2026-01-01", vec![support(&pid, &text, &format!("Alice lives in {object}"))]);
            s.scope = scope.to_string();
            s.authority = authority;
            upsert_fact(&mut store, &s).unwrap().fact_id
        };
        if low_first {
            write_city("k-paris-low", "Paris", "", 1);
            write_city("k-paris-high", "Paris", "", 3);
        } else {
            write_city("k-paris-high", "Paris", "", 3);
            write_city("k-paris-low", "Paris", "", 1);
        }
        write_city("k-rome", "Rome", "prod", 2);
        (store, _d)
    };

    for low_first in [true, false] {
        let (store, _d) = build(low_first);
        let line = timeline(&store, &treq("Alice", Some("lives_in"), "prod", None, None, "2026-01-15", 50));
        let objects: Vec<(&str, &str)> = line.entries.iter().map(|e| (e.object.as_str(), e.status.as_str())).collect();
        assert_eq!(objects, vec![("Paris", "active")], "timeline chooses Paris in both orders (low_first={low_first}): {line:?}");

        let d = diff(&store, &dreq("2025-12-01", "2026-01-15", Some("Alice"), Some("lives_in"), "prod", 50));
        let added: Vec<&str> = d.added.iter().map(|f| f.object.as_str()).collect();
        assert_eq!(added, vec!["Paris"], "diff chooses Paris in both orders (low_first={low_first}): {d:?}");

        let search = crate::facts::query::search_facts(&store, &projects(), "Alice lives_in", "2026-01-15", "prod", false, 10).unwrap();
        let search_objects: Vec<&str> = search.facts.iter().map(|hit| hit.object.as_str()).collect();
        assert_eq!(search_objects, vec!["Paris"], "facts/search chooses Paris in both orders (low_first={low_first}): {search:?}");
        let explained = crate::facts::explain::explain_fact(&store, &projects(), &crate::facts::explain::ExplainRequest {
            fact_id: None,
            subject: Some("Alice".into()),
            predicate: Some("lives_in".into()),
            query: None,
            as_of: Some("2026-01-15".into()),
            scope: Some("prod".into()),
            include_metrics: false,
        }).unwrap();
        assert_eq!(explained.status, "ok");
        assert_eq!(explained.fact_id.as_deref(), Some(search.facts[0].fact_id.as_str()), "explain chooses the same Paris winner: {explained:?}");
        assert_eq!(explained.belief_status.as_deref(), Some("active"));
    }

    // Future reconfirmation authority never leaks backward: March Paris
    // authority 5 must not raise the January Paris reign above February's
    // scoped Rome authority 2.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("af-ev", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Rome.");
    let (pid, text) = passage(&store, "af-ev");
    let mut paris = spec("k-af-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    paris.authority = 1;
    upsert_fact(&mut store, &paris).unwrap();
    let mut rome = spec("k-af-rome", "Rome", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Rome")]);
    rome.scope = "prod".into();
    rome.authority = 2;
    upsert_fact(&mut store, &rome).unwrap();
    imp(&mut store, entry("af-future", "b", "alpha", "2026-03-01"), "Alice lives in Paris.");
    let (pid_future, text_future) = passage(&store, "af-future");
    let mut future = spec("k-af-paris-future", "Paris", "single", "2026-03-01", vec![support(&pid_future, &text_future, "Alice lives in Paris")]);
    future.authority = 5;
    upsert_fact(&mut store, &future).unwrap();

    let feb = timeline(&store, &treq("Alice", Some("lives_in"), "prod", None, None, "2026-02-01", 50));
    let objects: Vec<(&str, &str)> = feb.entries.iter().map(|e| (e.object.as_str(), e.status.as_str())).collect();
    assert_eq!(objects, vec![("Rome", "active")], "future authority never leaks backward: {feb:?}");
}

#[test]
fn scoped_timeline_later_authority_never_rewrites_earlier_winner() {
    // A March authority increase inside the continuous global Paris reign
    // must not rewrite January/February dominance. Before March the scoped
    // Rome assertion (authority 2) beats January Paris (authority 1); only
    // the March Paris step (authority 5) displaces Rome.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("f14-r-paris-jan", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid_paris_jan, text_paris_jan) = passage(&store, "f14-r-paris-jan");
    let mut paris_jan = spec("k-f14-paris-jan", "Paris", "single", "2026-01-01", vec![support(&pid_paris_jan, &text_paris_jan, "Alice lives in Paris")]);
    paris_jan.authority = 1;
    upsert_fact(&mut store, &paris_jan).unwrap();

    imp(&mut store, entry("f14-r-rome", "b", "alpha", "2026-01-01"), "Alice lives in Rome.");
    let (pid_rome, text_rome) = passage(&store, "f14-r-rome");
    let mut rome = spec("k-f14-rome", "Rome", "single", "2026-01-01", vec![support(&pid_rome, &text_rome, "Alice lives in Rome")]);
    rome.scope = "prod".into();
    rome.authority = 2;
    upsert_fact(&mut store, &rome).unwrap();

    imp(&mut store, entry("f14-r-paris-mar", "c", "alpha", "2026-03-01"), "Alice lives in Paris.");
    let (pid_paris_mar, text_paris_mar) = passage(&store, "f14-r-paris-mar");
    let mut paris_mar = spec("k-f14-paris-mar", "Paris", "single", "2026-03-01", vec![support(&pid_paris_mar, &text_paris_mar, "Alice lives in Paris")]);
    paris_mar.authority = 5;
    upsert_fact(&mut store, &paris_mar).unwrap();

    let feb_now = timeline(&store, &treq("Alice", Some("lives_in"), "prod", None, None, "2026-02-15", 50));
    let feb_rows: Vec<(&str, &str, Option<&str>, &str)> = feb_now.entries.iter()
        .map(|e| (e.object.as_str(), e.valid_from.as_str(), e.valid_until.as_deref(), e.status.as_str()))
        .collect();
    assert_eq!(feb_rows, vec![("Rome", "2026-01-01", None, "active")],
        "at February as_of the later authority step is invisible: {feb_now:?}");

    let april = timeline(&store, &treq("Alice", Some("lives_in"), "prod", None, None, "2026-04-01", 50));
    let rows: Vec<(&str, &str, Option<&str>, &str)> = april.entries.iter()
        .map(|e| (e.object.as_str(), e.valid_from.as_str(), e.valid_until.as_deref(), e.status.as_str()))
        .collect();
    assert_eq!(rows, vec![
        ("Rome", "2026-01-01", Some("2026-03-01"), "superseded"),
        ("Paris", "2026-03-01", None, "active"),
    ], "authority changes only at its own step boundary: {april:?}");

    let revisions_for = |out: &crate::facts::verbs::MemoryTimelineResponse, object: &str| -> Vec<String> {
        let row = out.entries.iter().find(|e| e.object == object)
            .unwrap_or_else(|| panic!("{object} row present: {out:?}"));
        let mut revisions: Vec<String> = row.citations.iter()
            .map(|token| store.open_citation_for_projects(token, &projects()).unwrap()
                .unwrap_or_else(|| panic!("emitted citation opens: {token}"))
                .revision)
            .collect();
        revisions.sort();
        revisions
    };
    assert_eq!(revisions_for(&april, "Rome"), vec!["f14-r-rome".to_string()]);
    assert_eq!(revisions_for(&april, "Paris"), vec!["f14-r-paris-mar".to_string()]);

    let february_window = timeline(&store, &treq(
        "Alice", Some("lives_in"), "prod", Some("2026-02-01"), Some("2026-02-28"), "2026-04-01", 50,
    ));
    let window_rows: Vec<(&str, &str)> = february_window.entries.iter()
        .map(|e| (e.object.as_str(), e.status.as_str()))
        .collect();
    assert_eq!(window_rows, vec![("Rome", "superseded")],
        "the February-only window never exposes the later Paris winner: {february_window:?}");
    assert!(!february_window.entries.iter().flat_map(|e| e.citations.iter()).any(|token| {
        store.open_citation_for_projects(token, &projects()).unwrap().is_some_and(|opened| opened.revision == "f14-r-paris-mar")
    }), "the March citation never leaks into February: {february_window:?}");

    let d = diff(&store, &dreq("2026-02-15", "2026-04-01", Some("Alice"), Some("lives_in"), "prod", 50));
    assert_eq!(d.updated.len(), 1, "one Rome -> Paris transition: {d:?}");
    assert_eq!(d.updated[0].before.len(), 1);
    assert_eq!(d.updated[0].after.len(), 1);
    assert_eq!(d.updated[0].before[0].object, "Rome");
    assert_eq!(d.updated[0].after[0].object, "Paris");
}

#[test]
fn scoped_timeline_same_winner_authority_steps_coalesce() {
    // The internal authority-step split is dominance plumbing, not user-visible
    // fragmentation: when the same fact/scope wins before and after the step,
    // scoped timeline emits one continuous reign carrying both pieces of evidence.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("f14c-r-paris-jan", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid_paris_jan, text_paris_jan) = passage(&store, "f14c-r-paris-jan");
    let mut paris_jan = spec("k-f14c-paris-jan", "Paris", "single", "2026-01-01", vec![support(&pid_paris_jan, &text_paris_jan, "Alice lives in Paris")]);
    paris_jan.authority = 1;
    upsert_fact(&mut store, &paris_jan).unwrap();

    imp(&mut store, entry("f14c-r-rome", "b", "alpha", "2026-01-01"), "Alice lives in Rome.");
    let (pid_rome, text_rome) = passage(&store, "f14c-r-rome");
    let mut rome = spec("k-f14c-rome", "Rome", "single", "2026-01-01", vec![support(&pid_rome, &text_rome, "Alice lives in Rome")]);
    rome.scope = "prod".into();
    rome.authority = 0;
    upsert_fact(&mut store, &rome).unwrap();

    imp(&mut store, entry("f14c-r-paris-mar", "c", "alpha", "2026-03-01"), "Alice lives in Paris.");
    let (pid_paris_mar, text_paris_mar) = passage(&store, "f14c-r-paris-mar");
    let mut paris_mar = spec("k-f14c-paris-mar", "Paris", "single", "2026-03-01", vec![support(&pid_paris_mar, &text_paris_mar, "Alice lives in Paris")]);
    paris_mar.authority = 5;
    upsert_fact(&mut store, &paris_mar).unwrap();

    let out = timeline(&store, &treq("Alice", Some("lives_in"), "prod", None, None, "2026-04-01", 50));
    let rows: Vec<(&str, &str, Option<&str>, &str)> = out.entries.iter()
        .map(|e| (e.object.as_str(), e.valid_from.as_str(), e.valid_until.as_deref(), e.status.as_str()))
        .collect();
    assert_eq!(rows, vec![("Paris", "2026-01-01", None, "active")],
        "same-winner authority steps coalesce into one continuous reign: {out:?}");
    let paris = &out.entries[0];
    let mut revisions: Vec<String> = paris.citations.iter()
        .map(|token| store.open_citation_for_projects(token, &projects()).unwrap()
            .unwrap_or_else(|| panic!("emitted citation opens: {token}"))
            .revision)
        .collect();
    revisions.sort();
    assert_eq!(revisions, vec!["f14c-r-paris-jan".to_string(), "f14c-r-paris-mar".to_string()],
        "the continuous winner carries both January and March evidence: {paris:?}");
}

#[test]
fn scoped_conflict_degrades_dependents_inside_edge_fixpoint() {
    // Case-variant scoped winners Paris/prod and Rome/PROD tie exactly. The
    // conflict is scoped-overlay truth, so it must be visible INSIDE edge
    // evaluation: direct and transitive dependents degrade, and removal of
    // the conflicting rival restores them.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("scf-ev", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Rome. Alice plans train. Alice books ticket.");
    let (pid, text) = passage(&store, "scf-ev");
    let mut paris = spec("k-scf-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
    paris.scope = "prod".into();
    paris.authority = 1;
    let paris_id = upsert_fact(&mut store, &paris).unwrap().fact_id;
    let mut rome = spec("k-scf-rome", "Rome", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Rome")]);
    rome.scope = "PROD".into();
    rome.authority = 1;
    let rome_id = upsert_fact(&mut store, &rome).unwrap().fact_id;
    let mut train = spec("k-scf-train", "train", "single", "2026-01-01", vec![support(&pid, &text, "Alice plans train")]);
    train.predicate = "plans".into();
    train.scope = "prod".into();
    train.authority = 1;
    let train_id = upsert_fact(&mut store, &train).unwrap().fact_id;
    let mut ticket = spec("k-scf-ticket", "ticket", "single", "2026-01-01", vec![support(&pid, &text, "Alice books ticket")]);
    ticket.predicate = "books".into();
    ticket.scope = "prod".into();
    ticket.authority = 1;
    let ticket_id = upsert_fact(&mut store, &ticket).unwrap().fact_id;
    edge(&mut store, &train_id, &paris_id, "depends_on");
    edge(&mut store, &ticket_id, &train_id, "depends_on");

    let assert_degraded = |store: &Store| {
        let line = timeline(store, &treq("Alice", None, "prod", None, None, "2026-02-01", 50));
        for (object, expected) in [("Paris", "conflicted"), ("Rome", "conflicted"), ("train", "needs_recheck"), ("ticket", "needs_recheck")] {
            assert!(line.entries.iter().any(|e| e.object == object && e.status == expected),
                "timeline has {object}={expected}: {line:?}");
        }
        let search = crate::facts::query::search_facts(store, &projects(), "Alice Paris Rome train ticket", "2026-02-01", "prod", true, 50).unwrap();
        for (object, expected) in [("Paris", "conflicted"), ("Rome", "conflicted"), ("train", "needs_recheck"), ("ticket", "needs_recheck")] {
            assert!(search.facts.iter().any(|hit| hit.object == object && hit.status == expected),
                "facts/search has {object}={expected}: {search:?}");
        }
        let d = diff(store, &dreq("2025-12-01", "2026-02-01", Some("Alice"), None, "prod", 50));
        for object in ["train", "ticket"] {
            assert!(d.added.iter().any(|fact| fact.object == object && fact.status == "needs_recheck"),
                "diff has {object}=needs_recheck: {d:?}");
        }
        let explained = crate::facts::explain::explain_fact(store, &projects(), &crate::facts::explain::ExplainRequest {
            fact_id: Some(train_id.clone()), subject: None, predicate: None, query: None,
            as_of: Some("2026-02-01".into()), scope: Some("prod".into()), include_metrics: false,
        }).unwrap();
        assert_eq!(explained.belief_status.as_deref(), Some("needs_recheck"), "explain agrees: {explained:?}");
    };
    assert_degraded(&store);

    crate::facts::feedback::submit_belief_feedback(
        &mut store, "alpha", &rome_id, "retract", None, None, vec![], vec![], "resolve conflict", "tester",
    ).unwrap();
    let recovered = timeline(&store, &treq("Alice", None, "prod", None, None, "2026-02-01", 50));
    for object in ["train", "ticket"] {
        assert!(recovered.entries.iter().any(|e| e.object == object && e.status == "active"),
            "{object} recovers when Rome is withdrawn: {recovered:?}");
    }
    let explained = crate::facts::explain::explain_fact(&store, &projects(), &crate::facts::explain::ExplainRequest {
        fact_id: Some(ticket_id.clone()), subject: None, predicate: None, query: None,
        as_of: Some("2026-02-01".into()), scope: Some("prod".into()), include_metrics: false,
    }).unwrap();
    assert_eq!(explained.belief_status.as_deref(), Some("active"), "transitive dependent recovers: {explained:?}");
    let recovered_search = crate::facts::query::search_facts(&store, &projects(), "Alice train ticket", "2026-02-01", "prod", true, 50).unwrap();
    for object in ["train", "ticket"] {
        assert!(recovered_search.facts.iter().any(|hit| hit.object == object && hit.status == "active"),
            "facts/search {object} recovers when Rome is withdrawn: {recovered_search:?}");
    }
    let recovered_diff = diff(&store, &dreq("2025-12-01", "2026-02-01", Some("Alice"), None, "prod", 50));
    for object in ["train", "ticket"] {
        assert!(recovered_diff.added.iter().any(|fact| fact.object == object && fact.status == "active"),
            "diff {object} recovers when Rome is withdrawn: {recovered_diff:?}");
    }
}

#[test]
fn scoped_conflicted_corrector_cannot_unilaterally_suppress_target() {
    // Paris is an equal-dominance scoped-conflicted winner. Because its own
    // truth is unsettled inside edge evaluation, its `corrects` edge cannot
    // suppress train. The case-variant PROD/prod shape matches the exact
    // same-scope prod/prod control.
    let build = |rome_scope: &str| {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("scc-ev", "a", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Rome. Alice plans train.");
        let (pid, text) = passage(&store, "scc-ev");
        let mut paris = spec("k-scc-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")]);
        paris.scope = "prod".into();
        paris.authority = 1;
        let paris_id = upsert_fact(&mut store, &paris).unwrap().fact_id;
        let mut rome = spec("k-scc-rome", "Rome", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Rome")]);
        rome.scope = rome_scope.to_string();
        rome.authority = 1;
        upsert_fact(&mut store, &rome).unwrap();
        let mut train = spec("k-scc-train", "train", "single", "2026-01-01", vec![support(&pid, &text, "Alice plans train")]);
        train.predicate = "plans".into();
        train.scope = "prod".into();
        train.authority = 1;
        let train_id = upsert_fact(&mut store, &train).unwrap().fact_id;
        edge(&mut store, &paris_id, &train_id, "corrects");
        let line = timeline(&store, &treq("Alice", Some("plans"), "prod", None, None, "2026-02-01", 50));
        (line, train_id, _d)
    };
    let (case_variant, train_variant, _d1) = build("PROD");
    let (same_case, train_same, _d2) = build("prod");
    for (line, train_id, label) in [(&case_variant, &train_variant, "case-variant"), (&same_case, &train_same, "same-case")] {
        let train = line.entries.iter().find(|e| e.fact_id == *train_id)
            .unwrap_or_else(|| panic!("{label} train remains visible: {line:?}"));
        assert_eq!(train.status, "active", "{label} conflicted corrector cannot suppress train: {line:?}");
    }
    assert_eq!(case_variant, same_case, "case-variant scoped conflict matches same-case control");
}

#[test]
fn revoked_intermediate_between_reconfirmations_matches_control() {
    // Control: uninterrupted Paris Jan + Paris Mar. Experimental: Rome Feb
    // forced the March reconfirmation into a distinct durable row, but Rome's
    // evidence is then revoked. Edge-free adjacent same-object rows coalesce
    // into the exact control truth — one continuous active Paris interval
    // grounded in BOTH reconfirmations, with zero Rome trace.
    let build = |with_rome: bool| {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("rcj", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
        let (pid_jan, text_jan) = passage(&store, "rcj");
        write(&mut store, "k-paris-jan", "Paris", "single", "2026-01-01", vec![support(&pid_jan, &text_jan, "Alice lives in Paris")]);
        if with_rome {
            imp(&mut store, entry("rrome", "r", "alpha", "2026-02-01"), "Alice lives in Rome.");
            let (pid_rome, text_rome) = passage(&store, "rrome");
            write(&mut store, "k-rome-feb", "Rome", "single", "2026-02-01", vec![support(&pid_rome, &text_rome, "Alice lives in Rome")]);
        }
        imp(&mut store, entry("rcm", "m", "alpha", "2026-03-01"), "Alice lives in Paris.");
        let (pid_mar, text_mar) = passage(&store, "rcm");
        write(&mut store, "k-paris-mar", "Paris", "single", "2026-03-01", vec![support(&pid_mar, &text_mar, "Alice lives in Paris")]);
        if with_rome {
            revoke(&store, "rrome", "alpha").unwrap();
        }
        (store, _d)
    };
    let (control, _dc) = build(false);
    let (experimental, _de) = build(true);

    for (from, to, as_of) in [
        (Some("2026-01-01"), Some("2026-04-01"), "2026-04-01"),
        (None, None, "2026-02-01"),
        (None, None, "2026-04-01"),
    ] {
        let c = timeline(&control, &treq("Alice", Some("lives_in"), "", from, to, as_of, 50));
        let e = timeline(&experimental, &treq("Alice", Some("lives_in"), "", from, to, as_of, 50));
        assert_eq!(e, c, "experimental matches control at as_of={as_of}\nexperimental={e:?}\ncontrol={c:?}");
    }
    let d_control = diff(&control, &dreq("2026-01-15", "2026-04-01", Some("Alice"), Some("lives_in"), "", 50));
    let d_experimental = diff(&experimental, &dreq("2026-01-15", "2026-04-01", Some("Alice"), Some("lives_in"), "", 50));
    assert_eq!(d_control.total_changes, 0, "control diff empty: {d_control:?}");
    assert_eq!(d_experimental, d_control, "experimental diff matches empty control");

    let line = timeline(&experimental, &treq("Alice", Some("lives_in"), "", None, None, "2026-04-01", 50));
    assert_eq!(line.entries.len(), 1, "one continuous Paris interval: {line:?}");
    let paris = &line.entries[0];
    assert_eq!(paris.object, "Paris");
    assert_eq!(paris.status, "active");
    assert_eq!(paris.valid_from, "2026-01-01");
    assert_eq!(paris.valid_until, None);
    let mut revisions: Vec<String> = paris.citations.iter()
        .map(|token| experimental.open_citation_for_projects(token, &projects()).unwrap().expect("emitted citation opens").revision)
        .collect();
    revisions.sort();
    assert_eq!(revisions, vec!["rcj".to_string(), "rcm".to_string()], "coalesced reign cites both reconfirmations: {paris:?}");
    assert!(!line.entries.iter().any(|entry| entry.object == "Rome"), "zero Rome trace: {line:?}");

    // Edge-bearing rows are identity-significant and must NOT coalesce: when
    // the March Paris row participates in depends_on, it remains a distinct
    // March reign even after the same revoked intermediate disappears.
    let (_d, mut edged) = test_store();
    imp(&mut edged, entry("ercj", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
    let (pid_jan, text_jan) = passage(&edged, "ercj");
    write(&mut edged, "k-paris-jan", "Paris", "single", "2026-01-01", vec![support(&pid_jan, &text_jan, "Alice lives in Paris")]);
    imp(&mut edged, entry("errome", "r", "alpha", "2026-02-01"), "Alice lives in Rome.");
    let (pid_rome, text_rome) = passage(&edged, "errome");
    write(&mut edged, "k-rome-feb", "Rome", "single", "2026-02-01", vec![support(&pid_rome, &text_rome, "Alice lives in Rome")]);
    imp(&mut edged, entry("ercm", "m", "alpha", "2026-03-01"), "Alice lives in Paris.");
    let (pid_mar, text_mar) = passage(&edged, "ercm");
    let paris_mar = write(&mut edged, "k-paris-mar", "Paris", "single", "2026-03-01", vec![support(&pid_mar, &text_mar, "Alice lives in Paris")]);
    let premise = write(&mut edged, "k-premise", "travel permission", "single", "2026-01-01", vec![support(&pid_jan, &text_jan, "Alice lives in Paris")]);
    edge(&mut edged, &paris_mar, &premise, "depends_on");
    revoke(&edged, "errome", "alpha").unwrap();
    let edged_line = timeline(&edged, &treq("Alice", Some("lives_in"), "", None, None, "2026-04-01", 50));
    let paris_rows: Vec<_> = edged_line.entries.iter().filter(|entry| entry.object == "Paris").collect();
    assert_eq!(paris_rows.len(), 2, "edge-bearing March row is not falsely coalesced: {edged_line:?}");
    assert!(paris_rows.iter().any(|entry| entry.valid_from == "2026-03-01"), "distinct March reign survives: {edged_line:?}");
}

#[test]
fn diff_unchanged_singleton_across_reentry_is_order_independent() {
    // Endpoint truth is unchanged across the re-entry: Paris is active both
    // in mid-January and in April. Regardless of whether the later Paris row
    // was written before or after the intervening Rome row, diff must report
    // no added/removed shell rows and no phantom transition.
    let build = |mar_before_feb: bool| {
        let (_d, mut store) = test_store();
        imp(&mut store, entry("oi-jan", "a", "alpha", "2026-01-01"), "Alice lives in Paris.");
        let (pid_jan, text_jan) = passage(&store, "oi-jan");
        write(&mut store, "k-paris-jan", "Paris", "single", "2026-01-01", vec![support(&pid_jan, &text_jan, "Alice lives in Paris")]);
        imp(&mut store, entry("oi-mar", "m", "alpha", "2026-03-01"), "Alice lives in Paris.");
        let (pid_mar, text_mar) = passage(&store, "oi-mar");
        imp(&mut store, entry("oi-feb", "f", "alpha", "2026-02-01"), "Alice lives in Rome.");
        let (pid_feb, text_feb) = passage(&store, "oi-feb");
        if mar_before_feb {
            write(&mut store, "k-paris-mar", "Paris", "single", "2026-03-01", vec![support(&pid_mar, &text_mar, "Alice lives in Paris")]);
            write(&mut store, "k-rome-feb", "Rome", "single", "2026-02-01", vec![support(&pid_feb, &text_feb, "Alice lives in Rome")]);
        } else {
            write(&mut store, "k-rome-feb", "Rome", "single", "2026-02-01", vec![support(&pid_feb, &text_feb, "Alice lives in Rome")]);
            write(&mut store, "k-paris-mar", "Paris", "single", "2026-03-01", vec![support(&pid_mar, &text_mar, "Alice lives in Paris")]);
        }
        imp(&mut store, entry("oi-may", "y", "alpha", "2026-05-01"), "Alice lives in Lisbon.");
        let (pid_may, text_may) = passage(&store, "oi-may");
        write(&mut store, "k-lisbon-may", "Lisbon", "single", "2026-05-01", vec![support(&pid_may, &text_may, "Alice lives in Lisbon")]);
        let out = diff(&store, &dreq("2026-01-15", "2026-04-01", Some("Alice"), Some("lives_in"), "", 50));
        (out, _d)
    };
    for mar_before_feb in [true, false] {
        let (out, _d) = build(mar_before_feb);
        assert_eq!((out.updated.len(), out.added.len(), out.removed.len(), out.total_changes), (0, 0, 0, 0),
            "unchanged endpoint singleton is empty in both write orders (mar_before_feb={mar_before_feb}): {out:?}");
    }
}
