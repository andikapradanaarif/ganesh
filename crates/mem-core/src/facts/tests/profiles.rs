use super::*;

#[test]
fn entity_profile_is_cited_temporal_and_grouped() {
    let (_d, mut store) = test_store();
    let text = "I ran five miles this morning and ate oatmeal with berries.";
    imp(&mut store, entry("profile-r", "profile", "alpha", "2026-01-04"), text);
    let (pid, ptext) = passage(&store, "profile-r");
    let mut f = spec("profile-fact", "ran five miles and ate oatmeal with berries", "multi", "2026-01-04", vec![support(&pid, &ptext, text)]);
    f.subject = "User".into();
    f.subject_aliases = vec![];
    f.predicate = "did_activity".into();
    f.tags = vec!["exercise".into(), "food".into()];
    upsert_fact(&mut store, &f).unwrap();

    let out = crate::facts::profile::build_entity_profiles(
        &store, &projects(), "What did I eat after exercise?", "2026-01-15", "", false, 80,
    ).unwrap();
    assert_eq!(out.status, "ok");
    assert_eq!(out.entity_profiles.len(), 1);
    assert_eq!(out.entity_profiles[0].entity, "User");
    let item = out.entity_profiles[0].categories.iter().flat_map(|c| c.items.iter()).next().expect("profile item");
    assert_eq!(item.object, "ran five miles and ate oatmeal with berries");
    assert_eq!(item.tags, vec!["exercise", "food"]);
    assert_eq!(item.citations.len(), 1);
    let token_count: i64 = store.conn.query_row("SELECT COUNT(*) FROM citations WHERE token = ?1", [&item.citations[0]], |r| r.get(0)).unwrap();
    assert_eq!(token_count, 1);

    let before = crate::facts::profile::build_entity_profiles(
        &store, &projects(), "What did I eat after exercise?", "2026-01-01", "", false, 80,
    ).unwrap();
    assert_eq!(before.status, "insufficient_context");
    assert!(before.entity_profiles.is_empty());
}


#[test]
fn entity_profile_withdraws_when_support_is_revoked() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("profile-revoke-r", "profile", "alpha", "2026-01-04"), "Alice lives in Paris.");
    let (pid, ptext) = passage(&store, "profile-revoke-r");
    upsert_fact(&mut store, &spec("profile-revoke-fact", "Paris", "single", "2026-01-04", vec![support(&pid, &ptext, "Alice lives in Paris")])).unwrap();
    let out = crate::facts::profile::build_entity_profiles(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false, 80).unwrap();
    assert_eq!(out.status, "ok");
    revoke(&store, "profile-revoke-r", "alpha").unwrap();
    let out = crate::facts::profile::build_entity_profiles(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false, 80).unwrap();
    assert_eq!(out.status, "insufficient_context");
    assert!(out.entity_profiles.is_empty());
}





#[test]
fn entity_profile_preserves_distinct_predicates_for_same_object() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("pred-profile-r1", "pred-profile", "alpha", "2026-01-01"), "Melanie visited Paris.");
    imp(&mut store, entry("pred-profile-r2", "pred-profile", "alpha", "2026-01-01"), "Melanie lives in Paris.");
    let (pid1, text1) = passage(&store, "pred-profile-r1");
    let (pid2, text2) = passage(&store, "pred-profile-r2");
    let mut visited = spec("pred-profile-visited", "Paris", "multi", "2026-01-01", vec![support(&pid1, &text1, "Melanie visited Paris")]);
    visited.subject = "Melanie".into();
    visited.predicate = "visited".into();
    let mut lives = spec("pred-profile-lives", "Paris", "single", "2026-01-01", vec![support(&pid2, &text2, "Melanie lives in Paris")]);
    lives.subject = "Melanie".into();
    lives.predicate = "lives_in".into();
    assert_eq!(upsert_fact(&mut store, &visited).unwrap().status, "inserted");
    assert_eq!(upsert_fact(&mut store, &lives).unwrap().status, "inserted");
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts WHERE status = 'active'"), 2);
    assert_eq!(count(&store, "SELECT COUNT(*) FROM fact_supports"), 2);
    let response = crate::facts::profile::build_entity_profiles(&store, &projects(), "Melanie visited Paris", "2026-01-15", "", false, 20).unwrap();
    assert_eq!(response.status, "ok");
    let items = response.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).collect::<Vec<_>>();
    let predicates: Vec<&str> = items.iter().map(|i| i.predicate.as_str()).collect();
    assert!(predicates.contains(&"visited"), "{predicates:?}");
    assert!(predicates.contains(&"lives_in"), "{predicates:?}");
    let visited_item = items.iter().find(|i| i.predicate == "visited").unwrap();
    let lives_item = items.iter().find(|i| i.predicate == "lives_in").unwrap();
    assert_ne!(visited_item.citations, lives_item.citations, "citations must stay attached to their own predicate");
}


#[test]
fn entity_profile_historical_as_of_returns_superseded_valid_fact() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("hist-r", "hist", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "hist-r");
    upsert_fact(&mut store, &spec("hist-paris", "Paris", "single", "2026-01-01", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    upsert_fact(&mut store, &spec("hist-berlin", "Berlin", "single", "2026-02-01", vec![support(&pid, &text, "Alice lives in Berlin")])).unwrap();

    let jan = crate::facts::profile::build_entity_profiles(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(jan.status, "ok");
    let jan_objects = jan.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).map(|i| i.object.as_str()).collect::<Vec<_>>();
    assert_eq!(jan_objects, vec!["Paris"], "historical as_of must expose the still-valid superseded fact: {jan:?}");

    let feb = crate::facts::profile::build_entity_profiles(&store, &projects(), "Where does Alice live?", "2026-02-15", "", false, 10).unwrap();
    assert_eq!(feb.status, "ok");
    let feb_objects = feb.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).map(|i| i.object.as_str()).collect::<Vec<_>>();
    assert_eq!(feb_objects, vec!["Berlin"], "current as_of must expose only the successor: {feb:?}");
}


#[test]
fn entity_profile_uses_visibly_shared_cross_project_support_without_oracle_leak() {
    let (_d, mut store) = test_store();
    let mut shared = entry("shared-r", "shared", "alpha", "2026-01-01");
    shared.audience = "beta".into();
    imp(&mut store, shared, "Alice visited Paris.");
    imp(&mut store, entry("private-r", "private", "alpha", "2026-01-01"), "Bob visited Rome.");

    let (pid, text) = passage(&store, "shared-r");
    let mut alice = spec("shared-alice", "Paris", "multi", "2026-01-01", vec![support(&pid, &text, "Alice visited Paris")]);
    alice.subject = "Alice".into();
    alice.subject_aliases = vec![];
    alice.predicate = "visited".into();
    upsert_fact(&mut store, &alice).unwrap();

    let (ppid, ptext) = passage(&store, "private-r");
    let mut bob = spec("private-bob", "Rome", "multi", "2026-01-01", vec![support(&ppid, &ptext, "Bob visited Rome")]);
    bob.subject = "Bob".into();
    bob.subject_aliases = vec![];
    bob.predicate = "visited".into();
    upsert_fact(&mut store, &bob).unwrap();

    // A scan decoding unrelated private rows would fail on this invalid
    // TEXT value. This checks the indexed boundary without a timing cutoff.
    store.conn.execute("UPDATE facts SET object_text=x'ff' WHERE idempotency_key='private-bob'", []).unwrap();
    let beta_projects = vec!["beta".to_string()];
    let out = crate::facts::profile::build_entity_profiles(&store, &beta_projects, "Where did Alice go?", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(out.status, "ok", "explicitly shared alpha support should make the alpha fact visible to beta");
    assert_eq!(out.entity_profiles.len(), 1);
    assert_eq!(out.entity_profiles[0].entity, "Alice");
    let item = out.entity_profiles[0].categories.iter().flat_map(|c| c.items.iter()).next().unwrap();
    assert_eq!(item.object, "Paris");
    assert_eq!(item.citations.len(), 1);
    let citation_rows: i64 = store.conn.query_row("SELECT COUNT(*) FROM citations WHERE token = ?1", [&item.citations[0]], |r| r.get(0)).unwrap();
    assert_eq!(citation_rows, 1);

    let oracle = crate::facts::profile::build_entity_profiles(&store, &beta_projects, "Where did Bob go?", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(oracle.status, "insufficient_context", "unshared alpha facts/entities must not become an existence oracle");
    assert!(oracle.entity_profiles.is_empty());

    revoke(&store, "shared-r", "beta").unwrap();
    let withdrawn = crate::facts::profile::build_entity_profiles(&store, &beta_projects, "Where did Alice go?", "2026-01-15", "", false, 10).unwrap();
    assert_eq!(withdrawn.status, "insufficient_context");
    assert!(withdrawn.entity_profiles.is_empty(), "revoking the sharing grant must remove the foreign entity profile completely");
}


#[test]
fn entity_profile_dedup_preserves_entity_and_polarity_boundaries_and_cap() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("prof-dedup-a", "prof-dedup-a", "alpha", "2026-01-01"), "Melanie did pottery.");
    imp(&mut store, entry("prof-dedup-b", "prof-dedup-b", "alpha", "2026-01-01"), "Melanie created pottery.");
    imp(&mut store, entry("prof-dedup-c", "prof-dedup-c", "alpha", "2026-01-01"), "Melanie's son tried pottery.");
    imp(&mut store, entry("prof-dedup-d", "prof-dedup-d", "alpha", "2026-01-01"), "Melanie dislikes pottery.");

    let write_pottery = |store: &mut Store, key: &str, revision: &str, subject: &str, predicate: &str, valid_from: &str, quote: &str| {
        let (pid, text) = passage(store, revision);
        let mut sp = spec(key, "pottery", "multi", valid_from, vec![support(&pid, &text, quote)]);
        sp.subject = subject.into();
        sp.subject_aliases = vec![];
        sp.predicate = predicate.into();
        sp.tags = vec!["hobbies".into()];
        upsert_fact(store, &sp).unwrap()
    };
    write_pottery(&mut store, "prof-dedup-f1", "prof-dedup-a", "Melanie", "did_activity", "2026-01-01", "Melanie did pottery");
    write_pottery(&mut store, "prof-dedup-f2", "prof-dedup-b", "Melanie", "did_activity", "2026-01-02", "Melanie created pottery");
    write_pottery(&mut store, "prof-dedup-f3", "prof-dedup-c", "Melanie's son", "did_activity", "2026-01-03", "Melanie's son tried pottery");
    write_pottery(&mut store, "prof-dedup-f4", "prof-dedup-d", "Melanie", "dislikes", "2026-01-04", "Melanie dislikes pottery");

    let out = crate::facts::profile::build_entity_profiles(
        &store, &projects(), "What pottery activities has Melanie done?", "2026-01-15", "", false, 10,
    ).unwrap();
    assert_eq!(out.status, "ok");
    assert_eq!(out.entity_profiles.len(), 1);
    let items = out.entity_profiles[0].categories.iter().flat_map(|c| c.items.iter()).collect::<Vec<_>>();
    assert_eq!(items.len(), 3, "same-entity positives must merge, while linked subject and negative polarity survive: {items:?}");

    let positive = items.iter().filter(|item| item.subject == "Melanie" && item.predicate != "dislikes").collect::<Vec<_>>();
    assert_eq!(positive.len(), 1, "positive same-entity near-duplicates merged incorrectly: {items:?}");
    assert_eq!(positive[0].citations.len(), 2, "merged positive item must union both citations");
    assert!(items.iter().any(|item| item.subject == "Melanie's son" && item.citations.len() == 1),
        "linked sub-entity fact must remain separately attributed: {items:?}");
    assert!(items.iter().any(|item| item.subject == "Melanie" && item.predicate == "dislikes" && item.citations.len() == 1),
        "opposite-polarity fact must not be overwritten by positive pottery facts: {items:?}");

    let capped = crate::facts::profile::build_entity_profiles(
        &store, &projects(), "What pottery activities has Melanie done?", "2026-01-15", "", false, 2,
    ).unwrap();
    let capped_count = capped.entity_profiles.iter()
        .flat_map(|profile| profile.categories.iter())
        .flat_map(|category| category.items.iter())
        .count();
    assert_eq!(capped_count, 2, "max_facts_per_entity must be a hard per-entity output bound");
}


#[test]
fn first_person_profile_matching_is_pronoun_based_not_recommendation_based() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("fp-r", "fp", "alpha", "2026-01-01"), "User bought a Sony A7R IV camera.");
    let (pid, text) = passage(&store, "fp-r");
    let mut f = spec("fp-sony", "Sony A7R IV camera", "multi", "2026-01-01", vec![support(&pid, &text, "Sony A7R IV camera")]);
    f.subject = "User".into();
    f.subject_aliases = vec![];
    f.predicate = "uses_tool".into();
    f.tags = vec!["tools".into()];
    upsert_fact(&mut store, &f).unwrap();
    let mine = crate::facts::profile::build_entity_profiles(&store, &projects(), "Can you suggest some accessories that would complement my current photography setup?", "2026-01-15", "", false, 20).unwrap();
    assert_eq!(mine.status, "ok");
    assert!(mine.entity_profiles.iter().any(|p| p.entity == "User"));
    assert!(mine.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).any(|i| i.object.contains("Sony A7R IV")));
    for query in ["What restaurant did John recommend?", "Suggest a book for Alice"] {
        let out = crate::facts::profile::build_entity_profiles(&store, &projects(), query, "2026-01-15", "", false, 20).unwrap();
        assert!(out.entity_profiles.is_empty(), "{query} must not inject User");
    }
}


#[test]
fn profile_object_scope_correction_does_not_resurrect_base() {
    // Alice's base location is Paris; a scoped prod correction says Berlin.
    // Querying "Paris" under scope=prod must load the complete logical slot —
    // including the Berlin row that never touches the Paris entity — so the
    // scoped override suppresses the base belief exactly as in search_facts.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("sc-op", "scope-parity", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin.");
    let (pid, text) = passage(&store, "sc-op");
    upsert_fact(&mut store, &spec_scoped_object("base-paris", "Paris", Some("Paris"), "single", "2026-01-01", "", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let correction = spec_scoped_object("prod-berlin", "Berlin", Some("Berlin"), "single", "2026-02-01", "prod", vec![support(&pid, &text, "Alice lives in Berlin")]);
    upsert_fact(&mut store, &correction).unwrap();

    let search = search_facts(&store, &projects(), "Paris", "2026-02-15", "prod", false, 10).unwrap();
    assert!(
        !search.facts.iter().any(|f| f.object == "Paris" && f.predicate == "lives_in"),
        "search must suppress the base Paris belief under the prod overlay: {:?}", search.facts
    );
    let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "Paris", "2026-02-15", "prod", false, 80).unwrap();
    let items: Vec<&crate::facts::profile::EntityProfileItem> = profiles
        .entity_profiles
        .iter()
        .flat_map(|p| p.categories.iter())
        .flat_map(|c| c.items.iter())
        .collect();
    assert!(
        !items.iter().any(|i| i.object == "Paris" && i.predicate == "lives_in"),
        "profile must not resurrect the suppressed base belief, got {:?}", items
    );
}


#[test]
fn profile_search_belief_state_parity() {
    // Across scoped overrides, supersession, archival and revocation, no item
    // exposed in an entity profile may be a fact the same read suppresses in
    // search. The comparison is one-directional because search additionally
    // applies query-recall display constraints that profiles do not.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("pp1", "parity", "alpha", "2026-01-01"), "Alice lives in Paris. Alice lives in Berlin. Alice likes tea. Alice likes coffee. Alice uses emacs.");
    let (pid, text) = passage(&store, "pp1");
    upsert_fact(&mut store, &spec_scoped_object("pb", "Paris", None, "single", "2026-01-01", "", vec![support(&pid, &text, "Alice lives in Paris")])).unwrap();
    let mut correction = spec_scoped_object("pc", "Berlin", None, "single", "2026-02-01", "prod", vec![support(&pid, &text, "Alice lives in Berlin")]);
    correction.predicate = "lives_in".into();
    upsert_fact(&mut store, &correction).unwrap();
    let mut tea = spec("tea", "tea", "multi", "2026-01-01", vec![support(&pid, &text, "Alice likes tea")]);
    tea.predicate = "likes".into();
    upsert_fact(&mut store, &tea).unwrap();
    let mut coffee = spec("coffee", "coffee", "multi", "2026-01-01", vec![support(&pid, &text, "Alice likes coffee")]);
    coffee.predicate = "likes".into();
    upsert_fact(&mut store, &coffee).unwrap();
    // Revocation withdraws the emacs fact's only support: it must vanish from
    // both read paths even though its durable row still exists.
    imp(&mut store, entry("pp2", "parity2", "alpha", "2026-01-02"), "Alice uses emacs daily.");
    let (p2, t2) = passage(&store, "pp2");
    let mut emacs = spec("emacs", "emacs", "multi", "2026-01-02", vec![support(&p2, &t2, "Alice uses emacs")]);
    emacs.predicate = "uses_tool".into();
    upsert_fact(&mut store, &emacs).unwrap();
    revoke(&store, "pp2", "alpha").unwrap();

    for scope in ["", "prod"] {
        let search = search_facts(&store, &projects(), "Alice", "2026-02-15", scope, false, 50).unwrap();
        let visible: std::collections::HashSet<(String, String)> = search
            .facts
            .iter()
            .map(|f| (f.predicate.clone(), f.object.clone()))
            .collect();
        let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "Alice", "2026-02-15", scope, false, 80).unwrap();
        for profile in &profiles.entity_profiles {
            for category in &profile.categories {
                for item in &category.items {
                    assert!(
                        visible.contains(&(item.predicate.clone(), item.object.clone())),
                        "profile exposes ({} {}) suppressed by search in scope {scope:?}: {:?}",
                        item.predicate, item.object, search.facts
                    );
                }
            }
        }
    }
    // Sanity: the revoked fact is in neither path, the prod overlay dominates.
    let prod = search_facts(&store, &projects(), "Alice", "2026-02-15", "prod", false, 50).unwrap();
    assert!(!prod.facts.iter().any(|f| f.object == "emacs"));
    assert!(!prod.facts.iter().any(|f| f.object == "Paris" && f.predicate == "lives_in"));
    assert!(prod.facts.iter().any(|f| f.object == "Berlin"));
}


#[test]
fn large_profile_entity_sets_respect_sql_limits() {
    // 2,000 linked subentities exceed SQLite's 999 bound-parameter ceiling in
    // a single IN list; chunked loading must carry the profile build without
    // error. The possessive naming makes every one a linked subentity of
    // Alice, so one query mention matches the whole set.
    let (_d, mut store) = test_store();
    imp(&mut store, entry("big", "big-set", "alpha", "2026-01-01"), "Alice likes tea.");
    let (pid, text) = passage(&store, "big");
    let mut tea = spec("tea-big", "tea", "multi", "2026-01-01", vec![support(&pid, &text, "Alice likes tea")]);
    tea.predicate = "likes".into();
    upsert_fact(&mut store, &tea).unwrap();
    let now = crate::types::now_rfc3339();
    for i in 0..2000 {
        let norm = format!("alice's toy{i}");
        let id = crate::facts::entity_id_for("alpha", &norm);
        store.conn.execute(
            "INSERT OR IGNORE INTO entities (entity_id, project, canonical_name, entity_kind, first_seen_at, last_seen_at) VALUES (?1,'alpha',?2,'other',?3,?3)",
            params![id, format!("Alice's toy{i}"), now],
        ).unwrap();
    }
    let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "What does Alice like?", "2026-01-15", "", false, 80).unwrap();
    assert_eq!(profiles.status, "ok");
    assert_eq!(profiles.entity_profiles.len(), 1);
    assert_eq!(profiles.entity_profiles[0].entity, "Alice");
}


#[test]
fn profile_preserves_distinct_object_entity_ids() {
    let (_d, mut store) = test_store();
    imp(&mut store, entry("dp", "dup-profile", "alpha", "2026-01-01"), "Alice visited Paris. Alice visited Paris again.");
    let (pid, text) = passage(&store, "dp");
    let mut france = spec_scoped_object("visit-france", "Paris", Some("Paris, France"), "multi", "2026-01-01", "", vec![support(&pid, &text, "Alice visited Paris")]);
    france.predicate = "likes".into();
    let mut texas = spec_scoped_object("visit-texas", "Paris", Some("Paris, Texas"), "multi", "2026-01-01", "", vec![support(&pid, &text, "Alice visited Paris")]);
    texas.predicate = "likes".into();
    upsert_fact(&mut store, &france).unwrap();
    upsert_fact(&mut store, &texas).unwrap();
    assert_eq!(count(&store, "SELECT COUNT(*) FROM facts"), 2);
    let profiles = crate::facts::profile::build_entity_profiles(&store, &projects(), "Alice", "2026-01-15", "", false, 80).unwrap();
    let items: Vec<&crate::facts::profile::EntityProfileItem> = profiles
        .entity_profiles
        .iter()
        .flat_map(|p| p.categories.iter())
        .flat_map(|c| c.items.iter())
        .filter(|i| i.object == "Paris")
        .collect();
    assert_eq!(items.len(), 2, "distinct object entities with identical text remain separate profile items");
}


// ---- M4-A: packed profile integration over real truth resolution ----

/// Two-fact fixture: one query-relevant residence fact plus one unrelated
/// trivia fact, each grounded in its own passage.
fn packed_fixture() -> (tempfile::TempDir, Store, String, String) {
    let (d, mut store) = test_store();
    imp(&mut store, entry("pk-live-r", "pk-live", "alpha", "2026-01-04"), "Alice lives in Paris.");
    imp(&mut store, entry("pk-trivia-r", "pk-trivia", "alpha", "2026-01-04"), "Alice went camping in the woods last weekend.");
    let (lpid, ltext) = passage(&store, "pk-live-r");
    let (tpid, ttext) = passage(&store, "pk-trivia-r");
    let mut live = spec("pk-live-fact", "Paris", "single", "2026-01-04", vec![support(&lpid, &ltext, "Alice lives in Paris")]);
    live.predicate = "lives_in".into();
    live.tags = vec!["residence".into()];
    upsert_fact(&mut store, &live).unwrap();
    let mut trivia = spec("pk-trivia-fact", "camping in the woods last weekend", "multi", "2026-01-04", vec![support(&tpid, &ttext, "Alice went camping in the woods last weekend")]);
    trivia.predicate = "went_camping".into();
    trivia.tags = vec!["hobbies".into()];
    upsert_fact(&mut store, &trivia).unwrap();
    let live_citation = crate::store::citation_token_for_revision(&store, "pk-live-r").unwrap();
    let trivia_citation = crate::store::citation_token_for_revision(&store, "pk-trivia-r").unwrap();
    (d, store, live_citation, trivia_citation)
}

#[test]
fn packed_profile_omits_packing_field_and_matches_legacy_when_inactive() {
    let (_d, store, _, _) = packed_fixture();
    let snapshot = crate::facts::profile::profile_snapshot(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false).unwrap();
    let legacy = snapshot.rank(80);
    assert!(legacy.packing.is_none(), "legacy path never emits the packing field");
    // The serialized wire form carries no `packing` key at all — the exact
    // backward-compatibility contract for existing callers.
    let wire = serde_json::to_string(&legacy).unwrap();
    assert!(!wire.contains("packing"), "packing key absent on the wire: {wire}");

    // rank_packed with default (inactive) options is bit-identical.
    let snapshot2 = crate::facts::profile::profile_snapshot(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false).unwrap();
    let packed_inactive = snapshot2.rank_packed(80, &crate::facts::pack::ProfilePackOptions::default());
    assert!(packed_inactive.packing.is_none());
    assert_eq!(serde_json::to_string(&legacy).unwrap(), serde_json::to_string(&packed_inactive).unwrap(), "inactive packing must be bit-identical to legacy");
}

#[test]
fn packed_profile_end_to_end_relevance_gap_and_citations() {
    let (_d, store, live_citation, trivia_citation) = packed_fixture();
    // The live fact is already retrieved (excluded) and its citation already
    // seen; trivia carries no query relevance. The whole profile must gate
    // out — zero filler — while counters explain exactly why.
    let live_fact_id = crate::facts::fact_id_for("alpha", "pk-live-fact");
    let snapshot = crate::facts::profile::profile_snapshot(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false).unwrap();
    let out = snapshot.rank_packed(80, &crate::facts::pack::ProfilePackOptions {
        token_budget: Some(600),
        intent_gate: false,
        evidence_gap_only: true,
        exclude_fact_ids: vec![live_fact_id.clone()],
        exclude_citations: vec![live_citation.clone()],
        min_relevance: None,
    });
    let packing = out.packing.as_ref().expect("packing summary when active");
    assert_eq!(packing.candidates_total, 2, "both authorized facts are candidates: {packing:?}");
    assert_eq!(packing.dropped_by_fact_dedup, 1);
    assert!(out.entity_profiles.is_empty(), "no trivia filler: {:?}", out.entity_profiles);
    assert_eq!(out.status, "insufficient_context");

    // Net-new control: unexclude the live fact — it carries a citation the
    // caller has not seen, so the profile attaches with verified evidence.
    let snapshot2 = crate::facts::profile::profile_snapshot(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false).unwrap();
    let attached = snapshot2.rank_packed(80, &crate::facts::pack::ProfilePackOptions {
        token_budget: Some(600),
        intent_gate: false,
        evidence_gap_only: true,
        exclude_fact_ids: vec![],
        exclude_citations: vec![],
        min_relevance: None,
    });
    let ap = attached.packing.as_ref().unwrap();
    assert_eq!(attached.status, "ok", "{ap:?}");
    assert_eq!(ap.gate_decision, "attached");
    assert!(ap.net_new_items_kept >= 1);
    assert!(ap.estimated_tokens <= 600, "budget respected: {}", ap.estimated_tokens);
    let items: Vec<_> = attached.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).collect();
    assert!(!items.is_empty());
    for item in &items {
        assert!(!item.citations.is_empty(), "every surviving item carries complete citations");
    }
    // The relevant item is present; the camping trivia is not (relevance floor).
    let objects: Vec<&str> = items.iter().map(|i| i.object.as_str()).collect();
    assert!(objects.iter().any(|o| o.contains("Paris")), "{objects:?}");
    assert!(!objects.iter().any(|o| o.contains("camping")), "trivia defeated end-to-end: {objects:?}");
    let _ = trivia_citation;
}

#[test]
fn packed_profile_zero_budget_early_exit_needs_no_store_work() {
    let (_d, store, _, _) = packed_fixture();
    let snapshot = crate::facts::profile::profile_snapshot(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false).unwrap();
    let out = snapshot.rank_packed(80, &crate::facts::pack::ProfilePackOptions {
        token_budget: Some(0),
        ..Default::default()
    });
    let p = out.packing.as_ref().unwrap();
    assert_eq!(p.gate_decision, "gated_out_budget");
    assert_eq!(p.candidates_total, 0, "the zero-budget short-circuit runs before candidate assembly");
    assert!(out.entity_profiles.is_empty());
}

#[test]
fn packed_profile_dense_rescues_zero_lexical_paraphrase_when_embedder_present() {
    // Positive paraphrase control: the fact shares ZERO content terms with
    // the query ("live" vs "resides at apartment in the 7th arrondissement"
    // — different stems, no object overlap). Under the real bge-small
    // embedder the dense component (measured 4.58, above the strict 4.2
    // single-hop floor) must rescue it; in embedder-less deployments the
    // same item correctly fails the lexical-only floor. Both branches are
    // pinned so REQUIRE-mode and default-mode runs each verify their mode.
    let (d, mut store) = test_store();
    let _ = d;
    imp(&mut store, entry("pk-apt-r", "pk-apt", "alpha", "2026-01-04"), "Alice resides at an apartment in the 7th arrondissement.");
    let (pid, ptext) = passage(&store, "pk-apt-r");
    let mut apt = spec("pk-apt-fact", "apartment in the 7th arrondissement", "single", "2026-01-04", vec![support(&pid, &ptext, "Alice resides at an apartment in the 7th arrondissement")]);
    apt.predicate = "resides_at".into();
    apt.tags = vec![];
    upsert_fact(&mut store, &apt).unwrap();

    let query = "Where does Alice live?";
    let embedder_present = crate::embed::embed_query(query).is_some();
    let snapshot = crate::facts::profile::profile_snapshot(&store, &projects(), query, "2026-01-15", "", false).unwrap();
    let out = snapshot.rank_packed(80, &crate::facts::pack::ProfilePackOptions {
        token_budget: Some(600),
        evidence_gap_only: true,
        ..Default::default()
    });
    let packing = out.packing.as_ref().unwrap();
    if embedder_present {
        assert_eq!(packing.gate_decision, "attached", "dense paraphrase rescue under real bge-small: {packing:?}");
        assert_eq!(packing.dropped_by_relevance, 0, "{packing:?}");
        let objects: Vec<&str> = out.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).map(|i| i.object.as_str()).collect();
        assert!(objects.iter().any(|o| o.contains("arrondissement")), "{objects:?}");
    } else {
        assert_eq!(packing.dropped_by_relevance, 1, "lexical-only mode: zero-overlap paraphrase cannot pass: {packing:?}");
    }
}

#[test]
fn packed_profile_drops_same_entity_trivia_even_with_embedder() {
    // Negative trivia control under real bge-small: same-entity unrelated
    // facts score dense 3.2-4.0 (measured) — below the recalibrated strict
    // floor 4.2 — so the trivia must drop in BOTH embedder modes, not just
    // lexical-only mode. This is the cat4 regression class end to end.
    let (_d, store, _, _) = packed_fixture();
    let snapshot = crate::facts::profile::profile_snapshot(&store, &projects(), "Where does Alice live?", "2026-01-15", "", false).unwrap();
    let out = snapshot.rank_packed(80, &crate::facts::pack::ProfilePackOptions {
        token_budget: Some(600),
        ..Default::default()
    });
    let packing = out.packing.as_ref().unwrap();
    let objects: Vec<&str> = out.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).map(|i| i.object.as_str()).collect();
    assert!(objects.iter().any(|o| o.contains("Paris")), "relevant item survives: {objects:?}");
    assert!(!objects.iter().any(|o| o.contains("camping")), "same-entity trivia dropped in every embedder mode: {objects:?}");
    assert!(packing.dropped_by_relevance >= 1, "trivia counted: {packing:?}");
}
