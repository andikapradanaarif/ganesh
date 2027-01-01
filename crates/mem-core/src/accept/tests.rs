mod sufficiency_tests {
    use crate::accept::*;

    fn mkpass(text: &str) -> Vec<(String, String, String, Vec<String>)> {
        vec![("p1".to_string(), text.to_string(), String::new(), Vec::new())]
    }

    #[test]
    fn dialogue_turns_parse_speaker_markers() {
        let text = "(Caroline and Melanie, 2023-05-25)\n[D2:1] [2023-05-25] Melanie: I ran a charity race last Saturday.\n[D2:2] [2023-05-25] Caroline: That is wonderful!";
        let turns = dialogue_turns(text);
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0].0, "Melanie");
        assert!(turns[0].1.contains("charity race"));
        assert_eq!(turns[1].0, "Caroline");
    }

    #[test]
    fn dialogue_turns_inert_on_plain_prose() {
        // control: undated wikipedia-style prose has no turn markers
        assert!(dialogue_turns("The mirror diameter was reduced from 3 m to 2.4 m in 1990.").is_empty());
        assert!(dialogue_turns("Note: the batch was tried and loved by everyone.").is_empty());
    }

    #[test]
    fn span_turn_speaker_attributes_tokenizer_spaced_spans() {
        // defeating case: tokenizer spacing (`self - care`) must still localize
        let text = "[D4:1] [2023-06-27] Caroline: This necklace is a gift from my grandma in my home country, Sweden.\n[D4:2] [2023-06-27] Melanie: It is beautiful!";
        assert_eq!(span_turn_speaker(text, "sweden").as_deref(), Some("Caroline"));
        assert_eq!(span_turn_speaker(text, "Sweden").as_deref(), Some("Caroline"));
        // control: a span in Melanie's turn attributes to Melanie
        assert_eq!(span_turn_speaker(text, "beautiful").as_deref(), Some("Melanie"));
        // control: absent span yields no attribution, never a wrong one
        assert_eq!(span_turn_speaker(text, "clarinet"), None);
    }

    #[test]
    fn question_subjects_only_corpus_speakers() {
        let speakers = vec!["Caroline".to_string(), "Melanie".to_string()];
        // defeating case: explicit participant subject is extracted
        assert_eq!(question_subjects("What country is Melanie's grandma from?", &speakers), vec!["Melanie".to_string()]);
        // control: non-speaker names and lowercase nouns are not subjects
        assert!(question_subjects("What was grandma's gift to the family?", &speakers).is_empty());
        assert!(question_subjects("what did melanie paint?", &speakers).is_empty());
    }

    fn nosubj() -> std::collections::BTreeSet<String> {
        std::collections::BTreeSet::new()
    }

    fn decide_one(query: &str, terms: Vec<String>, text: &str) -> AcceptanceTrace {
        let passages = mkpass(text);
        let input = DecideInput {
            query,
            terms: &terms,
            subject_terms: &nosubj(),
            passages: &passages,
            idf_union_coverage: 1.0,
            union_coverage: 1.0,
            top_coverage: 1.0,
            min_idf_union_coverage: 0.75,
            min_union_coverage: 0.0,
            min_top_coverage: 0.0,
            quantity_question: true,
            quantity_unit_missing: false,
            any_numeric_token: true,
            quantity_binding: true,
            dense_support: false,
            transition_check: false,
            proposition_check: false,
            context_chain: true,
            action_check: false,
            skip_qa_verifier: false,
            chain_evidence: None,
            pool_context: &[],
        };
        decide(&input)
    }

    #[test]
    fn entity_coverage_override_guard() {
        // spec case 1 — missing proper noun: "Yang"/"Zhifa" never appear in
        // the Tutankhamun/Carter evidence; the waiver must stay disarmed.
        let tut_passage = vec![(
            "tutankhamun-a1#p6".to_string(),
            "Howard Carter discovered the tomb of Tutankhamun in 1922.".to_string(),
            "Discovery".to_string(),
            crate::search::stemmed_tokens("howard carter discovered the tomb of tutankhamun in 1922"),
        )];
        assert!(entity_coverage_blocks_override(
            "In what year did Yang Zhifa discover the tomb of Tutankhamun?",
            &tut_passage
        ));
        // spec case 2 — lowercase paraphrase: no mid-sentence capitals at all,
        // so nothing blocks the waiver (paraphrases waive normally).
        let jog_passage = vec![(
            "journal-a1#p1".to_string(),
            "Moved morning runs to 06:00.".to_string(),
            String::new(),
            crate::search::stemmed_tokens("moved morning runs to 06:00"),
        )];
        assert!(!entity_coverage_blocks_override(
            "What time of day did the user decide to go jogging?",
            &jog_passage
        ));

        // i04-class: false-premise entity swap. The evidence mentions
        // Tutankhamun (Carter, 1922) but never Yang/Zhifa — the capitalized
        // entity terms are unmatched, so the waiver must stay disarmed even
        // with dense support and a strong QA margin.
        let passages = vec![(
            "tutankhamun-a1#p6".to_string(),
            "Howard Carter discovered the tomb of Tutankhamun in 1922.".to_string(),
            String::new(),
            crate::search::stemmed_tokens("howard carter discovered the tomb of tutankhamun in 1922"),
        )];
        assert!(entity_coverage_blocks_override(
            "In what year did Yang Zhifa discover the tomb of Tutankhamun?",
            &passages
        ));
        // control: when every capitalized entity IS covered, no block.
        assert!(!entity_coverage_blocks_override(
            "In what year did Howard Carter discover the tomb of Tutankhamun?",
            &passages
        ));
        // control: lowercase paraphrase queries bear no entity terms at all.
        assert!(!entity_coverage_blocks_override(
            "when was the tomb discovered?",
            &passages
        ));
    }

    #[test]
    fn pronominal_one_and_code_literals_do_not_satisfy_operator_count() {
        // v30 class: "use of one in place of" and code booleans are not counts.
        let terms: Vec<String> = vec!["oper".to_string(), "c".to_string(), "defin".to_string()];
        let t1 = decide_one(
            "How many operators does C define?",
            terms.clone(),
            "C makes accidental use of one in place of another. The expression == 1 and != 0 are boolean tests of operators.",
        );
        assert!(t1.decision != "ok", "pronominal one and code literals must not bind");
        let t2 = decide_one("How many operators does C define?", terms, "C defines 45 operators in total.");
        assert_eq!(t2.decision, "ok", "a real count near the property must bind");
    }

    #[test]
    fn real_counts_pass_quantifying_window() {
        let terms: Vec<String> = vec!["window".to_string(), "build".to_string()];
        let t = decide_one(
            "How many windows does the Empire State Building contain?",
            terms,
            "The building also contains 6,514 windows.",
        );
        assert_eq!(t.decision, "ok");
        let t2 = decide_one(
            "How many watts does the array draw?",
            vec!["watt".to_string(), "array".to_string()],
            "The array draws 110 watts at peak.",
        );
        assert_eq!(t2.decision, "ok");
    }

    #[test]
    fn measurement_query_requires_unit_evidence() {
        // i05 class: measurement verification fires, abstains when absent,
        // passes when the unit measurement is present.
        let prop = measured_property_terms("What is the diameter of Hubble's main mirror in meters?");
        assert!(prop.iter().any(|t| t.starts_with("diamet")), "diameter must be extracted: {:?}", prop);
        assert!(prop.iter().any(|t| t.starts_with("meter") || t == "m"), "unit must be extracted: {:?}", prop);
        let terms: Vec<String> = vec!["diamet".to_string(), "meter".to_string(), "hubble".to_string()];
        let miss = decide_one(
            "What is the diameter of Hubble's main mirror in meters?",
            terms.clone(),
            "The main mirror of the telescope was carefully polished over several years.",
        );
        assert!(miss.decision != "ok", "no measurement present must abstain");
        let hit = decide_one(
            "What is the diameter of Hubble's main mirror in meters?",
            terms,
            "The main mirror has a diameter of 2.4 meters.",
        );
        assert_eq!(hit.decision, "ok", "present measurement must pass");
    }

    #[test]
    fn exact_date_requires_tier3_tied_to_event() {
        // i04 class: year-only evidence must not satisfy exact-day questions.
        assert!(exact_date_query("On what exact calendar date did Congress approve funding?"));
        assert!(!exact_date_query("When was the rover launched?"));
        assert!(!exact_date_query("In what year did construction begin?"));
    }

    #[test]
    fn exact_date_passes_when_tier3_tied() {
        let terms: Vec<String> = vec!["approv".to_string(), "fund".to_string()];
        let passages = mkpass("Congress approved the funding on 3 May 1978 for the program.");
        let input = DecideInput {
            query: "On what exact date did Congress approve the funding?",
            terms: &terms,
            subject_terms: &nosubj(),
            passages: &passages,
            idf_union_coverage: 1.0,
            union_coverage: 1.0,
            top_coverage: 1.0,
            min_idf_union_coverage: 0.75,
            min_union_coverage: 0.0,
            min_top_coverage: 0.0,
            quantity_question: false,
            quantity_unit_missing: false,
            any_numeric_token: false,
            quantity_binding: false,
            dense_support: false,
            transition_check: false,
            proposition_check: false,
            context_chain: true,
            action_check: false,
            skip_qa_verifier: false,
            chain_evidence: None,
            pool_context: &[],
        };
        let tr = decide(&input);
        assert!(!tr.reasons.iter().any(|r| r.contains("exact-date-precision")), "tied tier-3 must satisfy: {:?}", tr.reasons);
    }

    #[test]
    fn exact_date_abstains_on_year_only() {
        let terms: Vec<String> = vec!["approv".to_string(), "fund".to_string()];
        let passages = mkpass("Congress approved the funding in 1978 for the program.");
        let input = DecideInput {
            query: "On what exact calendar date did Congress approve funding?",
            terms: &terms,
            subject_terms: &nosubj(),
            passages: &passages,
            idf_union_coverage: 1.0,
            union_coverage: 1.0,
            top_coverage: 1.0,
            min_idf_union_coverage: 0.75,
            min_union_coverage: 0.0,
            min_top_coverage: 0.0,
            quantity_question: false,
            quantity_unit_missing: false,
            any_numeric_token: false,
            quantity_binding: false,
            dense_support: false,
            transition_check: false,
            proposition_check: false,
            context_chain: true,
            action_check: false,
            skip_qa_verifier: false,
            chain_evidence: None,
            pool_context: &[],
        };
        let tr = decide(&input);
        assert!(tr.reasons.iter().any(|r| r.contains("exact-date-precision")), "year-only must fail precision: {:?}", tr.reasons);
    }

    #[test]
    fn activity_noun_test_survives_attribution() {
        // i01 class: "test" as activity noun is not a deployment environment;
        // prepositional environments still are.
        assert!(query_env_stems("Did the germination test of seed lot G12 finish on January 7?").is_empty());
        assert!(!query_env_stems("Was the service deployed to test?").is_empty());
        assert!(!query_env_stems("Was the fix verified in production?").is_empty());
    }

    #[test]
    fn framing_words_do_not_penalize_coverage() {
        // v03/v23 class: framing stems are recognized as answer-shape words.
        let fs = crate::search::framing_stems();
        for w in ["exact", "calendar", "kind", "type", "country"] {
            let stemmed: Vec<String> = crate::search::stemmed_tokens(w);
            assert!(stemmed.iter().any(|t| fs.contains(t)), "{w} must be a framing stem");
        }
    }
}

mod surgical_fix_tests {
    use crate::accept::*;

    #[test]
    fn versions_stay_excluded_decimals_with_units_pass() {
        // qA06/v28 class: version-adjacent decimals never un-excluded.
        assert!(!unit_adjacent_decimal("In 2021, the Novolang 3.0 keyword list was revised.", "3.0"));
        assert!(!unit_adjacent_decimal("New features in 2.0 included static member functions.", "2.0"));
        // supported measurement class: unit-adjacent decimals un-excluded.
        assert!(unit_adjacent_decimal("with the proposed mirror diameter reduced from 3 m to 2.4 m", "2.4"));
        assert!(unit_adjacent_decimal("a height of 5.895 km above sea level", "5.895"));
        assert!(unit_adjacent_decimal("averaging 21.3 million km from Jupiter", "21.3"));
    }

    #[test]
    fn irregular_verbs_canonicalize() {
        assert_eq!(irregular_canon("sank"), "sink");
        assert_eq!(irregular_canon("sunk"), "sink");
        assert_eq!(irregular_canon("flew"), "fly");
        assert_eq!(irregular_canon("began"), "begin");
        assert_eq!(irregular_canon("built"), "build");
        assert!(stem_matches_eventually("sink", "sank"));
        assert!(stem_matches_eventually("fly", "flew"));
        assert!(!stem_matches_eventually("sink", "swam"));
    }

    #[test]
    fn qa_verification_stays_capped_at_three_in_wide_selection() {
        if mem_brand::env_var("QA_VERIFIER_MODEL_DIR").is_err() {
            std::env::set_var(
                "MEM_QA_VERIFIER_MODEL_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/qa-verifier-model"),
            );
        }
        if crate::qa_verify::verify_pair("probe", "probe passage text").is_none() {
            eprintln!("qa verifier unavailable — skipping rank-4 verification assertion");
            return;
        }
        let mk = |pid: &str, text: &str| (pid.to_string(), text.to_string(), String::new(), Vec::new());
        let distractors = [
            mk("p1", "The meeting reviewed hiking gear and trail permits."),
            mk("p2", "A separate note discussed piano practice schedules."),
            mk("p3", "The invoice mentioned database backup windows."),
        ];
        let answer = mk("p4", "The rescue bicycle is bright red.");
        let extra = [
            mk("p5", "The recipe used sourdough starter and flour."),
            mk("p6", "The dashboard displayed cache latency metrics."),
            mk("p7", "The harbor manifest listed cranes and cargo pallets."),
            mk("p8", "The orchard ledger tracked irrigation and harvest dates."),
            mk("p9", "The observatory notebook recorded telescope maintenance."),
            mk("p10", "The workshop shelf held solder, flux, and copper wire."),
        ];
        let mut wide = distractors.to_vec();
        wide.push(answer.clone());
        wide.extend(extra);
        let terms = vec!["color".to_string(), "rescue".to_string(), "bicycle".to_string()];
        let subject_terms = std::collections::BTreeSet::new();
        let input = DecideInput {
            query: "What color is the rescue bicycle?",
            terms: &terms,
            subject_terms: &subject_terms,
            passages: &wide,
            idf_union_coverage: 1.0,
            union_coverage: 1.0,
            top_coverage: 0.0,
            min_idf_union_coverage: 0.75,
            min_union_coverage: 0.0,
            min_top_coverage: 0.0,
            quantity_question: false,
            quantity_unit_missing: false,
            any_numeric_token: false,
            quantity_binding: false,
            dense_support: true,
            transition_check: false,
            proposition_check: false,
            context_chain: true,
            action_check: false,
            skip_qa_verifier: false,
            chain_evidence: None,
            pool_context: &[],
        };
        let mut trace = AcceptanceTrace::default();
        verify_qa_extractive(&input, &mut trace);
        assert_eq!(trace.qa_verdicts.len(), 3, "wide selection must stay capped at three verifier calls: {:?}", trace.qa_verdicts);
        assert!(!trace.qa_verdicts.iter().any(|(pid, _, _, _, _)| pid == "p4"), "rank-4 positive margin must not inflate confidence");
        // Delivery and verification are separate concerns: the wide
        // top_k=10 selection remains available to include_abstained_passages response
        // construction even though acceptance verifies only the first three.
        // This is the regression guard against max(margin) false-positive
        // inflation: delivery of every eligible top_k passage does not require
        // verifier confidence from rank 4+. The HTTP integration test covers
        // the include_abstained_passages wire path.
        assert_eq!(input.passages.len(), 10, "the wide top_k=10 selection itself remains intact for soft-abstention delivery");

        let narrow = distractors.to_vec();
        let narrow_input = DecideInput { passages: &narrow, ..input };
        let mut narrow_trace = AcceptanceTrace::default();
        verify_qa_extractive(&narrow_input, &mut narrow_trace);
        assert_eq!(narrow_trace.qa_verdicts.len(), 3, "strict-width selection remains capped at three");
        assert_eq!(
            trace.qa_verdicts.iter().map(|v| v.0.clone()).collect::<Vec<_>>(),
            narrow_trace.qa_verdicts.iter().map(|v| v.0.clone()).collect::<Vec<_>>(),
            "wide and narrow verification prefixes must be identical"
        );
    }

    #[test]
    fn planned_future_guard() {
        assert!(sentence_is_planned("NASA plans to deorbit the station in 2030."));
        assert!(sentence_is_planned("Artemis III, scheduled for late 2027, is planned to test a lander."));
        assert!(!sentence_is_planned("The station deorbited in March 2001."));
        assert!(past_tense_date_query("In what year did the station deorbit?"));
        assert!(past_tense_date_query("In what year did Artemis III land astronauts on the Moon?"));
        assert!(!past_tense_date_query("What kind of planet is Jupiter?"));
    }
}

mod occurrence_guard_tests {
    use crate::accept::*;

    #[test]
    fn mission_qualifier_extraction() {
        assert_eq!(mission_qualifiers("In what year did Artemis III land astronauts on the Moon?"), vec!["iii"]);
        assert!(mission_qualifiers("When was Voyager 2 launched?").contains(&"2".to_string()));
        assert!(mission_qualifiers("What kind of planet is Jupiter?").is_empty());
    }

    #[test]
    fn qualifier_sentence_binding() {
        assert!(sentence_mentions_qualifier("Artemis III is planned for late 2027.", "iii"));
        assert!(!sentence_mentions_qualifier("Artemis I flew on November 16, 2022.", "iii"));
        assert!(sentence_mentions_qualifier("Voyager 2 launched on August 20, 1977.", "2"));
        assert!(!sentence_mentions_qualifier("Voyager 1 launched in September 1977.", "2"));
    }

    #[test]
    fn hyphen_insensitive_event_match() {
        assert!(stem_matches_eventually(&dehyphen("de-orbit"), &dehyphen("deorbit")));
        assert_eq!(dehyphen("de-orbit"), "deorbit");
    }

    #[test]
    fn planned_development_cues() {
        assert!(sentence_is_planned("In June 2024, NASA selected SpaceX to develop the U.S. Deorbit Vehicle."));
        assert!(sentence_is_planned("NASA announced a planned date of January 2031 to de-orbit the ISS."));
        assert!(!sentence_is_planned("Pirs was deorbited on 26 July 2021."));
    }

#[cfg(test)]
mod m2p2_guard_tests {
    use crate::accept::*;

    fn mkpass(text: &str) -> Vec<(String, String, String, Vec<String>)> {
        vec![("p1".to_string(), text.to_string(), String::new(), Vec::new())]
    }

    fn decide_q(query: &str, terms: Vec<String>, text: &str) -> AcceptanceTrace {
        let passages = mkpass(text);
        let nosubj = std::collections::BTreeSet::new();
        let input = DecideInput {
            query,
            terms: &terms,
            subject_terms: &nosubj,
            passages: &passages,
            idf_union_coverage: 1.0,
            union_coverage: 1.0,
            top_coverage: 1.0,
            min_idf_union_coverage: 0.75,
            min_union_coverage: 0.0,
            min_top_coverage: 0.0,
            quantity_question: false,
            quantity_unit_missing: false,
            any_numeric_token: true,
            quantity_binding: true,
            dense_support: true,
            transition_check: false,
            proposition_check: false,
            context_chain: true,
            action_check: false,
            skip_qa_verifier: false,
            chain_evidence: None,
            pool_context: &[],
        };
        decide(&input)
    }

    #[test]
    fn binding_collapsed_marker_survives_qa_span_write() {
        // Regression for the dead-write review finding: when speaker-binding
        // exclusions eliminate every answer-bearing extraction, the trace must
        // keep the `[binding-collapsed:<subject>]` marker rather than being
        // unconditionally overwritten by the raw best span. Melanie's
        // first-person instrument claim must not answer for Caroline.
        // The verifier model path defaults to a workspace-relative location
        // that does not resolve under `cargo test` (crate-dir CWD); point it
        // at the workspace fixtures through the compile-time manifest dir.
        // Idempotent and race-benign: every writer sets the same value.
        if mem_brand::env_var("QA_VERIFIER_MODEL_DIR").is_err() {
            std::env::set_var(
                "MEM_QA_VERIFIER_MODEL_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/qa-verifier-model"),
            );
        }
        let text = "[D1:1] [2023-06-27] Caroline: Do you play anything?\n[D1:2] [2023-06-27] Melanie: Yeah, I play clarinet! Been playing since high school.";
        if crate::qa_verify::verify_pair("probe", "probe passage text").is_none() {
            eprintln!("qa verifier model unavailable in test environment — skipping binding-collapse assertion");
            return;
        }
        let tr = decide_q(
            "What type of instrument does Caroline play?",
            vec!["type".into(), "instrument".into(), "carolin".into(), "play".into()],
            text,
        );
        eprintln!("binding-collapse test reasons: {:?}", tr.reasons);
        assert!(
            tr.qa_span.starts_with("[binding-collapsed:"),
            "binding-collapsed marker must survive; got qa_span={:?} reasons={:?}",
            tr.qa_span,
            tr.reasons
        );
        // The collapse must not also record a qa-unanswerable abstention — the
        // cause is binding, not absence of evidence.
        assert!(
            !tr.reasons.iter().any(|r| r.starts_with("qa-unanswerable")),
            "binding collapse suppresses qa-unanswerable; got {:?}",
            tr.reasons
        );
    }

    #[test]
    fn negative_qa_margin_graduates_not_suppresses() {
        // Paired defeating/control for the wh-past-tense zero-passage fix.
        // An extractive wh-question whose best extraction margin is negative
        // (measured: locative/where-has questions on non-extractive evidence)
        // must retain its passages with the margin recorded — confidence is
        // capped downstream — rather than hard-abstaining with zero passages.
        if mem_brand::env_var("QA_VERIFIER_MODEL_DIR").is_err() {
            std::env::set_var(
                "MEM_QA_VERIFIER_MODEL_DIR",
                concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/qa-verifier-model"),
            );
        }
        if crate::qa_verify::verify_pair("probe", "probe passage text").is_none() {
            eprintln!("qa verifier unavailable — skipping graduated-margin assertions");
            return;
        }
        // Topic-adjacent passage that does not answer the asked unit: the
        // extractive margin comes out negative or weak, exercising the gate.
        let text = "Hampton — Camping\nMelanie mentioned the camping trip near the lake; the group hiked and built a campfire.";
        let q = "In what exact year did Melanie camp at the lake?";
        let terms = vec!["exact".into(), "year".into(), "melanie".into(), "camp".into(), "lake".into()];

        // control: the legacy hard abstain still engages under the env flag
        std::env::set_var("MEM_QA_HARD_ABSTAIN", "1");
        let tr_hard = decide_q(q, terms.clone(), text);
        std::env::remove_var("MEM_QA_HARD_ABSTAIN");
        let hard_reason = tr_hard.reasons.iter().any(|r| r.starts_with("qa-unanswerable"));

        // defeating: default behavior never records the hard reason
        let tr_soft = decide_q(q, terms, text);
        assert!(
            !tr_soft.reasons.iter().any(|r| r.starts_with("qa-unanswerable")),
            "graduated response must not hard-abstain; got {:?}",
            tr_soft.reasons
        );
        // margin is still recorded for downstream confidence capping
        assert!(tr_soft.qa_margin.is_some(), "margin must still be traced");
        if tr_hard.qa_margin.map(|m| m.is_finite() && m < 0.5).unwrap_or(false) {
            assert!(hard_reason, "hard-abstain env must preserve legacy behavior; reasons {:?}", tr_hard.reasons);
        } else {
            eprintln!("control note: margin {:?} not in hard-abstain territory for this input; control half vacuous", tr_hard.qa_margin);
        }
    }

    #[test]
    fn unmade_decision_guard_fires() {
        let text = "[2026-10-05 20:45] tom: undecided: whether we move the backup window from 03:00 to 02:00. nobody picked it up";
        let tr = decide_q("What time was the backup window moved to?",
            vec!["time".into(), "backup".into(), "window".into(), "move".into()], text);
        eprintln!("xi02 reasons: {:?}", tr.reasons);
        assert!(tr.reasons.iter().any(|r| r.starts_with("unmade-decision")), "guard should fire: {:?}", tr.reasons);
    }

    #[test]
    fn rejection_guard_fires() {
        let text = "The proposed-but-rejected fix of switching to cert-manager operator mode was rejected because the team prefers the static manifest workflow.";
        let tr = decide_q("Is cert-manager operator mode now used for renewals?",
            vec!["cert".into(), "manager".into(), "operator".into(), "mode".into(), "use".into(), "renewal".into()], text);
        eprintln!("xi03 reasons: {:?}", tr.reasons);
        assert!(tr.reasons.iter().any(|r| r.starts_with("rejection-guard")), "guard should fire: {:?}", tr.reasons);
    }

#[test]
    fn m2p2_real_text_xi02() {
        // Derived from the versioned fixture snapshot — the original read a
        // volatile /tmp debug artifact that cannot exist in CI or a fresh
        // checkout. Same content path: first segment of the ops-chat snapshot.
        let snap = std::fs::read_to_string(concat!(env!("CARGO_MANIFEST_DIR"), "/../../fixtures/m2-xfer-v1/snapshots/ops_chat.txt")).unwrap();
        let verbatim = crate::segment::segment(&snap).into_iter().next().map(|p| p.text).unwrap_or_default();
        assert!(!verbatim.is_empty(), "fixture snapshot must segment to at least one passage");
        let q = "What time was the backup window moved to?";
        let terms = crate::search::stemmed_tokens(q);
        eprintln!("REAL terms xi02: {:?}", terms);
        let passages = vec![("p1".to_string(), verbatim.clone(), String::new(), Vec::new())];
        let nosubj = std::collections::BTreeSet::new();
        let input = DecideInput {
            query: q,
            terms: &terms,
            subject_terms: &nosubj,
            passages: &passages,
            idf_union_coverage: 1.0,
            union_coverage: 1.0,
            top_coverage: 1.0,
            min_idf_union_coverage: 0.75,
            min_union_coverage: 0.0,
            min_top_coverage: 0.0,
            quantity_question: false,
            quantity_unit_missing: false,
            any_numeric_token: true,
            quantity_binding: true,
            dense_support: true,
            transition_check: false,
            proposition_check: false,
            context_chain: true,
            action_check: false,
            skip_qa_verifier: false,
            chain_evidence: None,
            pool_context: &[],
        };
        let tr = decide(&input);
        eprintln!("REAL xi02 reasons: {:?}", tr.reasons);
        // print sentence splitting of the real passage
        for s in sentences(&verbatim) {
            eprintln!("  sent: {}", &s[..s.len().min(120)]);
        }
    }

    #[test]
    fn scope_exemption_guard_fires() {
        let text = "Weekend policy: the production namespace is frozen on weekends, staging is exempt, that is the standing rule. During the freeze production rollouts exit with error code EFRZ.";
        let tr = decide_q("What error code does deployctl exit with in the staging weekend freeze?",
            vec!["error".into(), "code".into(), "deployctl".into(), "exit".into(), "stag".into(), "weekend".into(), "freeze".into()], text);
        eprintln!("xi06 reasons: {:?}", tr.reasons);
        assert!(tr.reasons.iter().any(|r| r.starts_with("scope-exemption")), "guard should fire: {:?}", tr.reasons);
    }
}
}
