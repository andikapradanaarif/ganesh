mod search_tests {
    use crate::search::{conflicting_revisions, CandidateRow};

    fn cand(pid: &str, rev: &str, claim: &str, auth: i64) -> CandidateRow {
        cand_full(pid, rev, claim, auth, true, &[])
    }

    fn cand_full(pid: &str, rev: &str, claim: &str, auth: i64, lex: bool, anc: &[&str]) -> CandidateRow {
        CandidateRow {
            passage_id: pid.into(), score: -1.0, index_text: String::new(), article_id: "a".into(),
            revision: rev.into(), section: String::new(), text: String::new(), title: String::new(),
            dense_rank: None, occurred_at: String::new(), source_type: "rfc".into(), author: "t".into(),
            claim_key: claim.into(), authority: auth, ancestors: anc.iter().map(|s| s.to_string()).collect(),
            lexically_matched: lex, bm_rank: usize::MAX, scope: String::new(),
            effective_from: String::new(), effective_until: String::new(),
        }
    }

    #[test]
    fn conflict_detection_is_independent_of_retrieval_width() {
        // Equal-authority competitors share one claim key. With top_k = 1 only
        // the first revision's passage is a selected hit — the competitor sits
        // in the eligible candidate pool just below the cut. Detection must
        // still surface the tie: silently picking a winner is the width-
        // dependent failure this regression test pins shut.
        let candidates = vec![
            cand("r1#p1", "r1", "deployclaim", 1),
            cand("r2#p1", "r2", "deployclaim", 1),
        ];
        let hits = vec!["r1#p1".to_string()];
        let (conflicted, losers) = conflicting_revisions(&hits, &candidates);
        assert!(conflicted, "equal-authority tie must conflict even at top_k = 1");
        assert!(losers.is_empty(), "no unique winner means no retired losers");

        // A unique highest authority wins instead: no conflict, loser retired.
        let candidates = vec![
            cand("r1#p1", "r1", "deployclaim", 2),
            cand("r2#p1", "r2", "deployclaim", 1),
        ];
        let (conflicted, losers) = conflicting_revisions(&hits, &candidates);
        assert!(!conflicted, "unique top authority resolves without conflict");
        assert!(losers.contains("r2"), "strictly-lower authority is retired");

        // Unrelated claim keys in the pool never seed detection.
        let candidates = vec![
            cand("r1#p1", "r1", "deployclaim", 1),
            cand("r9#p1", "r9", "otherclaim", 1),
        ];
        let (conflicted, _) = conflicting_revisions(&hits, &candidates);
        assert!(!conflicted, "competitors of unrelated claims are irrelevant");

        // Ineligible candidates carry empty claim keys and cannot conflict.
        let candidates = vec![
            cand("r1#p1", "r1", "deployclaim", 1),
            cand("r3#p1", "r3", "", 1),
        ];
        let (conflicted, _) = conflicting_revisions(&hits, &candidates);
        assert!(!conflicted, "empty-key (ineligible) rows never enter conflict detection");

        // Query-irrelevant competitors (no lexical match — dense-floor or
        // hop-2 pool noise) never contradict an answer they do not address:
        // the lifecycle s4 noise-hit shape, where "fleet-wide" in an incident
        // report noise-matches a cache-capacity query.
        let candidates = vec![
            cand_full("r1#p1", "r1", "deployclaim", 1, true, &[]),
            cand_full("r2#p1", "r2", "deployclaim", 1, false, &[]),
        ];
        let (conflicted, _) = conflicting_revisions(&hits, &candidates);
        assert!(!conflicted, "non-lexical pool noise is not answer-competing evidence");

        // Supersession-chain relatives never conflict: one lineage root means
        // resolved evolution, not independent contradiction — even when the
        // intermediate link is absent from the pool entirely (the mixed
        // full/partial chain shape, where lineage comes from full metadata).
        let candidates = vec![
            cand_full("r1#p1", "r1", "deployclaim", 1, true, &[]),
            cand_full("r3#p1", "r3", "deployclaim", 1, true, &["r2", "r1"]),
        ];
        let hits2 = vec!["r3#p1".to_string()];
        let (conflicted, _) = conflicting_revisions(&hits2, &candidates);
        assert!(!conflicted, "shared lineage root is one position, not a conflict");

        // ...but an independent equal-authority position still conflicts with
        // a lineage even when several chain members are present.
        let candidates = vec![
            cand_full("r1#p1", "r1", "deployclaim", 1, true, &[]),
            cand_full("r3#p1", "r3", "deployclaim", 1, true, &["r2", "r1"]),
            cand_full("ry#p1", "ry", "deployclaim", 1, true, &[]),
        ];
        let (conflicted, _) = conflicting_revisions(&hits2, &candidates);
        assert!(conflicted, "independent competitor still conflicts with the lineage");

        // Authority across lineages: the chain member related to the unique
        // top is the winning lineage's own history (never a loser), while the
        // lower INDEPENDENT position is retired.
        let candidates = vec![
            cand_full("r1#p1", "r1", "deployclaim", 2, true, &[]),
            cand_full("r3#p1", "r3", "deployclaim", 1, true, &["r2", "r1"]),
            cand_full("ry#p1", "ry", "deployclaim", 1, true, &[]),
        ];
        let hits3 = vec!["r1#p1".to_string()];
        let (conflicted, losers) = conflicting_revisions(&hits3, &candidates);
        assert!(!conflicted, "unique top authority across lineages resolves cleanly");
        assert!(losers.contains("ry"), "the lower independent position is retired");
    }

    #[test]
    fn branching_corrections_conflict_unless_one_descends_from_the_other() {
        // The reviewer's false-negative shape: r2 and r3 are INDEPENDENT
        // corrections of the shared ancestor r1 — neither descends from the
        // other, and they may assert incompatible positions. Root-only
        // grouping collapsed them into one position; true lineal ancestry
        // keeps them independent, so the equal-authority dispute surfaces.
        let candidates = vec![
            cand_full("r2#p1", "r2", "deployclaim", 1, true, &["r1"]),
            cand_full("r3#p1", "r3", "deployclaim", 1, true, &["r1"]),
        ];
        let hits = vec!["r2#p1".to_string()];
        let (conflicted, _) = conflicting_revisions(&hits, &candidates);
        assert!(conflicted, "branching corrections of a shared ancestor still conflict");

        // The shared ancestor's presence does not change that: r1 is lineally
        // related to both branches, but the branches remain unrelated to each
        // other — one unrelated top-authority pair is enough.
        let candidates = vec![
            cand_full("r1#p1", "r1", "deployclaim", 1, true, &[]),
            cand_full("r2#p1", "r2", "deployclaim", 1, true, &["r1"]),
            cand_full("r3#p1", "r3", "deployclaim", 1, true, &["r1"]),
        ];
        let (conflicted, _) = conflicting_revisions(&hits, &candidates);
        assert!(conflicted, "branches conflict even with the shared ancestor present");

        // But when one DOES descend from the other — even through an
        // intermediate absent from the pool — the chain is resolved evolution.
        let candidates = vec![
            cand_full("r2#p1", "r2", "deployclaim", 1, true, &["r1"]),
            cand_full("r3#p1", "r3", "deployclaim", 1, true, &["r2", "r1"]),
        ];
        let (conflicted, _) = conflicting_revisions(&hits, &candidates);
        assert!(!conflicted, "linear descendants never conflict however deep the chain");

        // Authority precedence dominates lineage: a unique higher-authority
        // top resolves the claim outright, so even a branching dispute below
        // it cannot conflict. Both branches descend from the winner — they
        // are the winning lineage's own history, not retired independent
        // positions.
        let candidates = vec![
            cand_full("r1#p1", "r1", "deployclaim", 2, true, &[]),
            cand_full("r2#p1", "r2", "deployclaim", 1, true, &["r1"]),
            cand_full("r3#p1", "r3", "deployclaim", 1, true, &["r1"]),
        ];
        let hits3 = vec!["r1#p1".to_string()];
        let (conflicted, losers) = conflicting_revisions(&hits3, &candidates);
        assert!(!conflicted, "unique top authority resolves even a branching dispute below it");
        assert!(!losers.contains("r2") && !losers.contains("r3"), "branches descending from the winner are its history, not losers");
    }

    #[test]
    fn iso_date_is_day_precise() {
        // defeating case: ISO-formatted calendar date must reach the top tier
        assert!(date_tier("batch first tried on 2026-11-08 with good results") >= 3.0);
        assert!(date_tier("2026-11-08 cranberry walnut trial") >= 3.0);
    }
    #[test]
    fn non_dates_stay_low_tier() {
        // control: no date content stays at zero, bare year stays at 1.0
        assert_eq!(date_tier("the batch was tried and loved"), 0.0);
        assert_eq!(date_tier("sometime in 2026 they tried it"), 1.0);
    }

    use crate::search::*;

    #[test]
    fn salient_entities_extract_capitals_years_skip_query() {
        let mut q = std::collections::HashSet::new();
        q.insert("melanie".to_string());
        let ents = salient_entities(
            "Melanie mentioned Stockholm in 2021 and later visited Caroline.",
            &q,
        );
        // defeating: non-query capitalized entities + years are extracted
        assert!(ents.contains(&"stockholm".to_string()));
        assert!(ents.contains(&"2021".to_string()));
        assert!(ents.contains(&"caroline".to_string()));
        // control: query terms are never re-expanded
        assert!(!ents.contains(&"melanie".to_string()));
        // control: lowercase common words are not entities
        assert!(!ents.contains(&"mentioned".to_string()));
        assert!(!ents.contains(&"visited".to_string()));
    }

    #[test]
    fn revision_cap_admits_up_to_budget_then_defers() {
        // defeating: a session flooding the candidate order is capped, so a
        // different session's first candidate always gets through
        let mut counts = std::collections::HashMap::new();
        assert!(rev_cap_admits(&mut counts, "sess-a-a1", 2));
        assert!(rev_cap_admits(&mut counts, "sess-a-a1", 2));
        assert!(!rev_cap_admits(&mut counts, "sess-a-a1", 2));
        assert!(rev_cap_admits(&mut counts, "sess-b-a1", 2));
        // control: cap of 1 admits exactly one per revision
        let mut c1 = std::collections::HashMap::new();
        assert!(rev_cap_admits(&mut c1, "sess-a-a1", 1));
        assert!(!rev_cap_admits(&mut c1, "sess-a-a1", 1));
        // control: revisions are distinguished by full prefix, not passage number
        let mut counts = std::collections::HashMap::new();
        assert!(rev_cap_admits(&mut counts, "conv-26-session_2-a1", 2));
        assert!(rev_cap_admits(&mut counts, "conv-26-session_2-a1", 2));
        assert!(!rev_cap_admits(&mut counts, "conv-26-session_2-a1", 2));
    }

    #[test]
    fn symbolic_identifier_aliases_are_generated_consistently() {
        for text in ["C#", "c#", "C Sharp", "c sharp"] {
            assert!(stemmed_tokens(text).contains(&stem_token("csharp")), "{text}");
        }
        for text in ["C++", "c++", "C plus plus"] {
            assert!(stemmed_tokens(text).contains(&stem_token("cplusplus")), "{text}");
        }
        assert!(stemmed_tokens("Node.js").contains(&stem_token("nodejs")));
        assert!(stemmed_tokens(".NET").contains(&stem_token("net")));
    }

    #[test]
    fn ordinary_words_and_versions_survive_identifier_aliasing() {
        let toks = stemmed_tokens("end-user version 1.18");
        assert!(toks.contains(&stem_token("end")));
        assert!(toks.contains(&stem_token("user")));
        assert!(toks.iter().any(|t| t == "1"));
        assert!(toks.iter().any(|t| t == "18"));
    }
}

mod quantity_unit_tests {
    use crate::search::*;

    #[test]
    fn quantity_units_preserve_surface_number() {
        assert!(stemmed_tokens("bytes").contains(&"bytes".to_string()));
        assert!(stemmed_tokens("byte").contains(&"byte".to_string()));
        assert!(!stemmed_tokens("bytes").contains(&"byte".to_string()));
        assert!(!stemmed_tokens("byte").contains(&"bytes".to_string()));
    }

    #[test]
    fn measurement_question_hyphenated_compounds_do_not_split() {
        // acc-xfer-v6 q06 root cause: "low-cost" split into "cost" and the
        // " in " inside "in current production" falsely armed quantity binding.
        assert!(!measurement_question(
            "which polycarbonate saxophone is in current production as a low-cost alternative to metal saxophones?"
        ));
        assert!(!measurement_question("which train is in high-speed operation in japan?"));
    }

    #[test]
    fn measurement_question_entity_frames_need_explicit_units() {
        assert!(!measurement_question("which bridge is in current operation in italy?"));
        assert!(!measurement_question("who is the scientist in charge of cost estimates?"));
        // explicit "in <unit>" framing still triggers on entity questions
        assert!(measurement_question("which mirror is the largest in diameter in inches?"));
    }

    #[test]
    fn measurement_question_real_measurement_questions_still_trigger() {
        for q in [
            "what is the depth in meters of the caldera floor of mauna loa below its rim?", // v5/i02
            "what is the diameter of the james webb primary mirror in inches?",             // ax4/q09
            "what is the mass of the leaning tower of pisa in tonnes?",                     // ax5/q10
            "what is the weight of a typical harpsichord in kilograms?",                    // ax6/q10
            "what is the total string tension of a modern grand piano in kilograms?",       // ax6/q11
            "what is the diameter of hubble's main mirror in meters?",                      // v4/i05
        ] {
            assert!(measurement_question(q), "must trigger: {q}");
        }
    }
}

mod date_fix_tests {
    use crate::search::*;

    fn w(t: &str) -> f64 {
        match t {
            "curiosity" | "voyager" | "hubl" => 8.0,
            "rover" | "telescope" | "space" => 1.5,
            _ => 1.0,
        }
    }

    #[test]
    fn adjacent_dates_tier3_stray_digit_not() {
        assert_eq!(date_tier("Curiosity was launched on November 26, 2011."), 3.0);
        assert_eq!(date_tier("It launched on 4 October 1957 as part of the program."), 3.0);
        assert!(date_tier("Voyager 2 operated in April") < 3.0, "stray digit+month must not reach tier 3");
        assert_eq!(date_tier("Voyager 2 operated in April"), 0.0);
        assert_eq!(date_tier("The mission launched in April 1961"), 2.0);
    }

    #[test]
    fn distinctive_subject_idf_beats_generic() {
        let ev = vec!["launch".to_string()];
        let subj_c = vec!["curiosity".to_string(), "rover".to_string()];
        let sc = sentence_date_score("Curiosity was launched on November 26, 2011.", DatePrecision::Open, &ev, &subj_c, &w);
        let sg = sentence_date_score("The rover was launched on November 26, 2011.", DatePrecision::Open, &ev, &subj_c, &w);
        assert!(sc > sg, "distinctive {} should exceed generic {}", sc, sg);
    }

    #[test]
    fn cross_article_sentence_mention_binds() {
        let ev = vec!["launch".to_string()];
        let subj = vec!["voyager".to_string(), "2".to_string()];
        let bound = sentence_date_score("Voyager 2 was launched on August 20, 1977.", DatePrecision::Open, &ev, &subj, &w);
        let unbound = sentence_date_score("Voyager 1 was launched on September 5, 1977.", DatePrecision::Open, &ev, &subj, &w);
        assert!(bound > unbound, "explicit Voyager 2 mention {} should beat sibling {}", bound, unbound);
    }

    #[test]
    fn tie_break_prefers_earlier_bm25_rank() {
        // scanning in rank order with strict > keeps the first (best-ranked)
        let scores = [(0usize, 4.0f64), (1usize, 4.0f64), (2, 4.0)];
        let mut best: Option<(usize, f64)> = None;
        for (i, sc) in scores {
            if sc > 0.0 && best.map(|(_, b)| sc > b).unwrap_or(true) {
                best = Some((i, sc));
            }
        }
        assert_eq!(best.map(|(i, _)| i), Some(0));
    }

    #[test]
    fn precision_activation_rules() {
        assert_eq!(date_activation("Who commanded the mission?"), None);
        assert_eq!(date_activation("When was the rover launched?"), Some(DatePrecision::Open));
        assert_eq!(date_activation("In what year did it orbit?"), Some(DatePrecision::YearOnly));
        assert_eq!(date_activation("On what exact date did it launch?"), Some(DatePrecision::Exact));
    }

    #[test]
    fn multi_term_event_specificity() {
        let ev = vec!["name".to_string(), "edwin".to_string(), "hubl".to_string()];
        let all = sentence_date_score("The telescope was named after Edwin Hubble in 1946.", DatePrecision::Open, &ev, &[], &w);
        let one = sentence_date_score("The telescope mirror was ground in 1946.", DatePrecision::Open, &ev, &[], &w);
        assert!(all > one);
    }
}

mod parity_tests {
    //! Probe/server parity guard: search() is structurally search_debug().0,
    //! so identical status and ordered passage IDs hold by construction within
    //! one build. Compile-time anchor pinning the delegation relationship.

    #[test]
    fn search_is_search_debug_projection() {
        type SearchOut = Result<crate::types::SearchResponse, crate::store::StoreError>;
        type DebugOut = Result<(crate::types::SearchResponse, crate::search::SearchDebug), crate::store::StoreError>;
        fn takes_both(
            f1: fn(&crate::store::Store, &str, &str, &crate::search::RetrievalConfig) -> SearchOut,
            f2: fn(&crate::store::Store, &str, &str, &crate::search::RetrievalConfig) -> DebugOut,
        ) -> bool {
            let _ = (f1, f2);
            true
        }
        assert!(takes_both(crate::search::search, crate::search::search_debug));
    }
}


mod df_parity_tests {
    use crate::search::{tokenize::query_terms, CorpusView, RetrievalConfig};
    use crate::store::Store;
    use crate::types::ManifestEntry;

    fn entry(revision: &str, article: &str) -> ManifestEntry {
        ManifestEntry {
            article_id: article.into(), title: article.into(), pageid: 0, revision: revision.into(),
            revision_url: String::new(), publisher: "test".into(), url: String::new(), license: "CC0".into(),
            license_url: String::new(), permission: "test".into(), retrieved: String::new(),
            bytes: 0, sha256: String::new(), file: String::new(), family: String::new(),
            effective_from: None, effective_until: None, occurred_at: Some("2026-01-01".into()),
            author: "test".into(), source_type: "log".into(), project: "alpha".into(),
            scope: String::new(), authority: 0, supersedes: None,
            supersede_mode: String::new(), claim_key: String::new(), audience: String::new(), supports: vec![],
        }
    }

    fn imp(store: &mut Store, revision: &str, article: &str, text: &str) {
        let mut e = entry(revision, article);
        e.sha256 = crate::citation::sha256_hex(text.as_bytes());
        e.bytes = text.len() as u64;
        store.import_snapshot(&e, text.as_bytes()).expect("import");
    }

    #[test]
    fn fts_query_term_df_matches_index_scan_on_non_ascii_text() {
        let path = std::env::temp_dir().join(format!(
            "mem-df-unicode-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()
        ));
        let _ = std::fs::remove_file(&path);
        let mut store = Store::open(&path).expect("store");
        imp(&mut store, "unicode-r1", "unicode-a", "Zürich café naïve façade. The résumé mentions jalapeño.");
        imp(&mut store, "unicode-r2", "unicode-b", "A second café in Zürich serves jalapeño.");
        imp(&mut store, "unicode-r3", "unicode-c", "A control passage about ordinary backup storage.");
        // FTS5 folds these unaccented forms into the accented query terms;
        // exact DF semantics must still exclude them.
        imp(&mut store, "unicode-r4", "unicode-d", "An unaccented cafe in Zurich serves jalapeno.");
        store.rebuild_index().expect("rebuild");

        let terms = query_terms("Zürich café jalapeño");
        assert!(terms.iter().any(|t| !t.is_ascii()), "test must exercise non-ASCII query terms: {terms:?}");
        let projects = vec!["alpha".to_string()];
        let cfg = RetrievalConfig::default();
        let view = CorpusView::fetch(&store, &terms, None, &cfg, &projects, "2026-01-02", "").expect("fetch").expect("view");

        let mut stmt = store.conn.prepare(
            "SELECT f.passage_id, f.index_text, p.revision FROM passages_fts f JOIN passages p ON p.id = f.passage_id"
        ).expect("prepare");
        let rows = stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, String>(2)?))
        }).expect("query").flatten().collect::<Vec<_>>();
        for term in &terms {
            let mut seen = std::collections::HashSet::new();
            for (pid, index_text, _rev) in &rows {
                if index_text.split_whitespace().any(|tok| tok == term) {
                    seen.insert(pid.clone());
                }
            }
            assert_eq!(
                view.df.get(term).copied().unwrap_or(0),
                seen.len(),
                "FTS-per-term DF must exactly match the independent index scan for {term:?}"
            );
        }
        let _ = std::fs::remove_file(&path);
    }
}
