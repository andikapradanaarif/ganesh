//! Sentence-level evidence verification: the SQuAD extractive verifier pass,
//! state/transition cue analysis, epistemic framing guards, and the semantic
//! coverage override that waives lexical coverage reasons only when dense
//! retrieval plus a confident extraction justify it. Extracted from
//! `accept::decide` under the A+ modularity standard — a pure move with zero
//! behavioral change.

use super::*;

pub(crate) fn verify_qa_extractive(input: &DecideInput, trace: &mut AcceptanceTrace) {
    if input.skip_qa_verifier {
        // Soft wide reads are passage-delivery reads: selected passages are
        // returned regardless of verifier abstention. Eliding the model here
        // leaves qa_margin unset, caps confidence at "uncertain", and makes
        // the semantic coverage override inert by construction.
        return;
    }
    let qa_timer = crate::profiling::timer(crate::profiling::Stage::QaVerify);
    // ---- SQuAD 2.0 extractive unanswerability verification -------------------
    // Activation: extractive wh-/factual questions only (yes/no state questions
    // are carried by the deterministic checks). Frozen threshold tau = 0.0 —
    // the natural SQuAD 2.0 boundary where the best extracted span must
    // strictly beat the [CLS] no-answer score on at least one selected passage.
    // Exposed calibration (acc-xfer-v4): answerable hits +4.6..+17.2, undated
    // sibling trap -4.47, missing-unit borderline positive — zero false
    // abstention margin at tau=0 for every answerable exposed case measured.
    {
        // The margin is computed for every query shape — including keyword /
        // noun-phrase lifecycle probes — because a confident positive margin is
        // the semantic answer signal the coverage override keys on. The
        // negative-margin BLOCK remains restricted to natural extractive
        // questions: the verifier's null-answer calibration assumes a real
        // question, so a weak margin on a keyword query is never evidence
        // against answerability. This asymmetry can only convert false
        // abstentions into answers, never suppress a passing answer.
        let extractive = qa_extractive_question(input.query);
        let mut max_margin = f32::NEG_INFINITY;
        let mut best_span = String::new();
        // Speaker-binding consistency for dialogue corpora: adversarial
        // questions frequently re-attribute one participant's facts to the
        // other (Melanie's clarinet asked as Caroline's instrument). The
        // extractive verifier cannot see the swap — the span is the right
        // type — so a verdict is excluded from aggregation when the question
        // names exactly one corpus participant as its subject and the span's
        // dialogue turn belongs to a different speaker. Inert on non-dialogue
        // corpora (no turn markers parse), when the subject is ambiguous or
        // absent, and when the span cannot be placed — doubt never excludes.
        let passage_texts: Vec<&str> = input
            .passages
            .iter()
            .take(3)
            .map(|(_, verbatim, _, _)| verbatim.as_str())
            .collect();
        let speakers = dialogue_speakers(&passage_texts);
        let subjects = question_subjects(input.query, &speakers);
        let binding_check = subjects.len() == 1 && !speakers.is_empty();
        let mut binding_excluded_positive = 0usize;
        let qa_cal = crate::qa_verify::active_calibration();
        let unanswerable_threshold: f32 = mem_brand::env_var("QA_UNANSWERABLE_THRESHOLD")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(qa_cal.unanswerable_threshold);
        // Opt-in early exit (issue #228): once a non-binding-violated passage
        // extracts a span with a margin confidently above the supported
        // threshold, the remaining sequential cross-encoder passes cannot
        // change the acceptance outcome — the aggregate keys on the MAX
        // margin, and a margin this strong already clears every downstream
        // use of it — so they are skipped, saving 1-2 verifier invocations
        // on confident answers. Default OFF: the skipped calls could still
        // raise the max margin (a traced, response-visible value), so the
        // frozen traces stay bit-identical unless the operator opts in. The
        // margin floor must sit strictly above BOTH the supported-confidence
        // margin (configurable) and the unanswerable threshold, or the exit could
        // suppress a margin raise that downstream confidence capping would
        // have observed — a misconfigured floor disables the exit entirely.
        // The floor must clear EVERY downstream consumer of the max margin
        // (PR #229 review): the semantic coverage override activates at
        // MEM_SEMANTIC_OVERRIDE_MARGIN (default 1.0), so a floor below it
        // could stop verification before a later passage's higher margin
        // activated the override — skipped passes would change acceptance.
        let semantic_override_margin: f32 = mem_brand::env_var("SEMANTIC_OVERRIDE_MARGIN")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.0);
        let early_exit_candidate: Option<f32> = match mem_brand::env_var("QA_EARLY_EXIT").ok().as_deref() {
            Some("0") => None,
            Some("1") => Some(
                mem_brand::env_var("QA_EARLY_EXIT_MARGIN")
                    .ok()
                    .and_then(|v| v.parse().ok())
                    .or(qa_cal.early_exit_margin)
                    .unwrap_or(2.0),
            ),
            _ => qa_cal.early_exit_margin,
        };
        let early_exit_margin: Option<f32> = if let Some(m) = early_exit_candidate {
            // The supported-confidence margin is itself configurable
            // (MEM_SUPPORTED_MARGIN, consumed in search/select.rs) — the
            // floor must clear the CONFIGURED value, not the default, or a
            // skipped verifier pass can suppress a margin raise that would
            // have lifted confidence from uncertain to supported.
            let supported_margin: f32 = mem_brand::env_var("SUPPORTED_MARGIN")
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(qa_cal.supported_margin as f32);
            let floor_min = supported_margin.max(unanswerable_threshold).max(semantic_override_margin);
            if m > floor_min {
                Some(m)
            } else {
                eprintln!("MEM_QA_EARLY_EXIT_MARGIN {m} is not strictly above the supported/unanswerable/semantic-override margins ({floor_min}) — early exit disabled");
                None
            }
        } else {
            None
        };
        // QA verification stays capped at the first three selected passages
        // even for wide conversational reads. The PR #234 measurement of
        // qa_limit = 10 gave 0/128 LongMemEval recall gain while increasing
        // LoCoMo Cat-5 confident leaks 53 -> 120 and adding +1.3 s mean
        // latency. Mode-2 can already deliver every top_k eligible passage
        // explicitly through include_abstained_passages, so rank-4+ verifier
        // max(margin) evidence only inflated false-positive confidence.
        let qa_limit = 3;
        for (pid, verbatim, section, _) in input.passages.iter().take(qa_limit) {
            // The verifier input contract is title + section + text: use the
            // real source title, not a pseudo-title split out of the passage
            // id (which collapsed e.g. "sample-session_3-a1#p2" to "sample").
            // NOTE (verified regression, PR #213 review): the verifier input
            // contract says title + section + text, and using real source
            // titles was briefly implemented — but the cross-encoder's
            // operating point is calibrated against THIS input distribution.
            // Real titles shifted verdict margins dramatically (one frozen
            // absent-detail probe flipped -0.05 -> +2.53, letting positive
            // verification override hard coverage failure). Until the verifier
            // is recalibrated against title-bearing inputs, the historical
            // pseudo-title is load-bearing calibration, not a bug.
            let article = pid.split('-').next().unwrap_or("");
            let text = format!("{article} — {section}\n{verbatim}");
            let qa_window_cap = if input.passages.len() > 3 { 1 } else { usize::MAX };
            if let Some(v) = crate::qa_verify::verify_pair_window_cap(input.query, &text, qa_window_cap) {
                crate::profiling::record_qa_verifier_call();
                // No mention exemption: vocative address ("Thanks, Melanie!",
                // "That's gorgeous, Caroline!") saturates conversational turns
                // with the other participant's name, so mention-based
                // exemptions cannot distinguish address from predication and
                // were measured to reopen every probe leak. Residual false
                // violations from cross-referencing cost only confidence
                // under the graduated response below — never the answer.
                let binding_violated = binding_check
                    && span_turn(verbatim, &v.span)
                        .map(|(spk, _)| spk != subjects[0])
                        .unwrap_or(false);
                // Chain consistency: at L4 the truth pipeline has already
                // resolved exactly which passages the query seed's entity
                // chain reaches. A multihop answer extracted from a passage
                // OUTSIDE that set is structurally unsupported — at corpus
                // scale the verifier otherwise latches onto entity-ish spans
                // in template-uniform wrong-chain passages (a sibling chain's
                // group name offered as the prize) with confidently positive
                // margins. Excluded exactly like binding violations: visible
                // in the verdict trace, never aggregated. Inert whenever no
                // L4 chain context exists — non-multihop and pre-L4
                // evaluations are bit-identical.
                let chain_violated = input
                    .chain_evidence
                    .is_some_and(|set| !set.is_empty() && !set.contains(pid));
                trace.qa_verdicts.push((
                    pid.to_string(),
                    v.margin,
                    v.null_score,
                    v.best_span_score,
                    if binding_violated {
                        format!("{} [binding-excluded]", v.span)
                    } else if chain_violated {
                        format!("{} [chain-excluded]", v.span)
                    } else {
                        v.span.clone()
                    },
                ));
                if binding_violated {
                    if v.margin >= unanswerable_threshold {
                        binding_excluded_positive += 1;
                    }
                    continue;
                }
                // Chain violations are NOT graduated: unlike dialogue binding
                // (where cross-references make residual false exclusions
                // common), a chain-inconsistent answer has zero structural
                // support — the collapsed margin must hard-abstain exactly
                // like a genuine negative verdict.
                if chain_violated {
                    continue;
                }
                if v.margin > max_margin {
                    max_margin = v.margin;
                    best_span = v.span.clone();
                }
                // Confident extraction reached: the remaining verifier passes
                // cannot change the outcome this run. Binding-violated
                // verdicts never trigger the exit — they are excluded from
                // aggregation above and prove nothing about answerability.
                if let Some(floor) = early_exit_margin {
                    if v.margin >= floor {
                        break;
                    }
                }
            }
        }
        // Graduated response: when exclusions eliminate every answer-bearing
        // extraction the collapsed margin naturally caps confidence at
        // uncertain — the topically-relevant passages are still returned —
        // rather than hard-abstaining. This matters because dialogue partners
        // constantly reference each other's facts, so a residual false
        // violation costs confidence, not the answer itself; adversarial
        // subject-swaps are still honestly caught (uncertain is not a
        // confident leak). The qa-unanswerable hard-abstain below must not
        // fire when the collapse was caused by binding rather than genuine
        // absence of evidence — record the cause instead.
        let binding_collapsed = binding_excluded_positive > 0
            && !(max_margin.is_finite() && max_margin >= unanswerable_threshold);
        if binding_collapsed {
            trace.qa_span = format!("[binding-collapsed:{}]", subjects.first().map(|s| s.as_str()).unwrap_or(""));
        } else {
            trace.qa_span = best_span.clone();
        }
        trace.qa_margin = Some(max_margin);
        // Inert when the verifier is absent (no verdict obtained on any
        // passage): negative-infinity is the no-data sentinel, not evidence.
        // The abstention threshold is env-tunable for calibration: SQuAD-style
        // span-vs-null margins near zero are weak-extraction territory where
        // adversarially plausible but unanswerable questions cluster; the
        // calibrated default is set from dev measurements, never held-out data.
        // Graduated response, replacing the former hard abstain: a negative
        // extractive margin no longer suppresses all passages. Measured
        // evidence (v6-broad with the gate fully disabled: insufficient stays
        // 6/6, hits improve 20/24 -> 21/24) shows the hard gate protected
        // nothing — insufficient fixtures abstain through coverage and
        // retrieval paths, adversarial subject-swaps through speaker-binding
        // — while destroying legitimate wh-form evidence retrieval (the
        // "Where has Melanie camped?" zero-passage bug: relevant passages
        // scored margin -1.78 because extractive answers rarely span the
        // locative evidence, and the verifier is measurably unreliable on
        // topical input, extracting positive-margin spans even for genuinely
        // missing-unit questions). Downstream, qa_margin already caps
        // confidence at uncertain when below supported_margin — the honest
        // graduated signal. The hard abstain remains available via
        // MEM_QA_HARD_ABSTAIN=1 for comparison measurement.
        let hard_abstain = mem_brand::env_var("QA_HARD_ABSTAIN").ok().as_deref() == Some("1");
        if hard_abstain && extractive && max_margin.is_finite() && max_margin < unanswerable_threshold && !binding_collapsed {
            trace.reasons.push(format!(
                "qa-unanswerable: max span-vs-null margin {max_margin:.2} below threshold {unanswerable_threshold:.2} (best span `{best_span}`)"
            ));
        }

    }
    drop(qa_timer);
}

pub(crate) fn check_transition(input: &DecideInput, trace: &mut AcceptanceTrace, qenv_stems: &std::collections::BTreeSet<String>) {
    // ---- state/transition evidence --------------------------------------------
    if input.transition_check {
        // Generic occurrence verbs (occur/happen) are not verification cues:
        // "on what date did the eruption occur" is an extractive date question,
        // not an operational-state question. Genuine state cues (verified,
        // complete, deployed, ...) still activate, including on wh-questions.
        // Activation lexicon: generic occurrence verbs (occur/happen) never
        // activate. On extractive wh-questions (on what date did X begin),
        // only strict operational-state cues activate — weak activity verbs
        // (begin/start/open/perform/take/reach/continu) are ordinary event
        // vocabulary there. Yes/no state questions keep the full lexicon.
        const STRICT_STATE_CUES: &[&str] = &[
            "verifi", "confirm", "unverifi", "unconfirm", "deploy", "complet",
            "finish", "pass", "fail", "cancel", "skip", "live",
        ];
        let wh_extractive = qa_extractive_question(input.query);
        let activation_terms: Vec<String> = input
            .terms
            .iter().filter(|&t| t != "occur" && t != "happen").filter(|&t| {
                if !wh_extractive {
                    return true;
                }
                // On wh-extractive questions a term activates only when it is
                // a strict state cue or not a cue at all; weak cues are
                // dropped so they cannot manufacture a verify requirement.
                !matches!(t.as_str(), "begin" | "began" | "start" | "open" | "perform" | "take" | "reach" | "continu" | "underway" | "run" | "succeed")
                    || STRICT_STATE_CUES.contains(&t.as_str())
            }).cloned()
            .collect();
        if let Some(required) = cue_class_of(&activation_terms) {
            let q_env = {
                let qt = crate::search::query_terms(input.query);
                env_of(&qt)
            };
            let mut supportive = false;
            for (pid, verbatim, section, _) in input.passages {
                let passage_idents: std::collections::BTreeSet<String> = crate::search::stemmed_tokens(verbatim)
                    .into_iter()
                    .filter(|t| t.chars().any(|c| c.is_ascii_digit()) && t.chars().any(|c| c.is_alphabetic()))
                    .collect();
                let inherited: Option<String> = if passage_idents.len() == 1 {
                    passage_idents.iter().next().cloned()
                } else {
                    None
                };
                // Experiment D: the heading is the entry's date/context —
                // retrieval already indexes it, acceptance now sees it too.
                let heading_tokens: Vec<String> = if input.context_chain {
                    stemmed_query_like(section)
                } else {
                    Vec::new()
                };
                // Bounded chain: when the passage has exactly one subject
                // identifier, continuation sentences inherit the entry's
                // antecedent context. A second identifier (two subjects,
                // subject switch) disables chaining entirely; a cue sentence
                // carrying its own identifier is never augmented.
                let chainable = input.context_chain && passage_idents.len() == 1;
                let passage_sentences = sentences(verbatim);
                let mut antecedent_tokens: Vec<String> = Vec::new();
                for sentence in &passage_sentences {
                    let own_stemmed = stemmed_query_like(sentence);
                    let mut sent_stemmed = own_stemmed.clone();
                    let own_ident = sent_stemmed.iter().any(|t| {
                        t.chars().any(|c| c.is_ascii_digit()) && t.chars().any(|c| c.is_alphabetic())
                    });
                    if chainable && !own_ident {
                        for t in &antecedent_tokens {
                            if !sent_stemmed.contains(t) {
                                sent_stemmed.push(t.clone());
                            }
                        }
                    }
                    for t in stemmed_query_like(sentence) {
                        if !antecedent_tokens.contains(&t) {
                            antecedent_tokens.push(t);
                        }
                    }
                    for t in &heading_tokens {
                        if !sent_stemmed.contains(t) {
                            sent_stemmed.push(t.clone());
                        }
                    }
                    if let Some(idt) = &inherited {
                        if !sent_stemmed.contains(idt) {
                            sent_stemmed.push(idt.clone());
                        }
                    }
                    let object_terms: Vec<String> = input
                        .terms
                        .iter()
                        .filter(|t| {
                            !input.subject_terms.contains(*t)
                                && !VERIFY_CUES.contains(&t.as_str())
                                && !PROPOSE_CUES.contains(&t.as_str())
                                && !ATTEMPT_CUES.contains(&t.as_str())
                                && !TRANSITION_CUES.contains(&t.as_str())
                                && !qenv_stems.contains(*t)
                                && sent_stemmed.contains(*t)
                        })
                        .cloned()
                        .collect();
                    // The sentence must mention every object term: evidence
                    // about a different revision or a different aspect of the
                    // subject is not evidence for this question.
                    let object_all: Vec<&String> = input
                        .terms
                        .iter()
                        .filter(|t| {
                            !input.subject_terms.contains(*t)
                                && !VERIFY_CUES.contains(&t.as_str())
                                && !PROPOSE_CUES.contains(&t.as_str())
                                && !ATTEMPT_CUES.contains(&t.as_str())
                                && !TRANSITION_CUES.contains(&t.as_str())
                                && !qenv_stems.contains(*t)
                        })
                        .collect();
                    let ident_ok = object_all.iter()
                        .filter(|t| t.chars().any(|c| c.is_ascii_digit()))
                        .all(|t| sent_stemmed.contains(*t));
                    let ordinary: Vec<&&String> = object_all.iter()
                        .filter(|t| !t.chars().any(|c| c.is_ascii_digit()))
                        .collect();
                    let hits = ordinary.iter().filter(|t| sent_stemmed.contains(**t)).count();
                    let ordinary_ok = ordinary.is_empty() || hits * 2 >= ordinary.len();
                    if object_terms.is_empty() || !ident_ok || !ordinary_ok {
                        continue;
                    }
                    let classes = cue_terms_in(&sent_stemmed);
                    if classes.is_empty() {
                        continue;
                    }
                    let mut span = StateSpan {
                        passage_id: pid.clone(),
                        sentence: sentence.clone(),
                        cue_class: classes.join("+"),
                        negated: negated(sentence),
                        environment: env_of(&sent_stemmed),
                        object_terms,
                        verdict: "unresolved".to_string(),
                    };
                    let env_ok = match (&q_env, &span.environment) {
                        (Some(qe), Some(se)) => qe == se,
                        (Some(_), None) => false,
                        (None, _) => true,
                    };
                    let class_ok = classes.iter().any(|c| class_satisfies(required, c));
                    let mut verdict = "unresolved".to_string();
                    // Experiment E: positive support is action-aware. The
                    // evidence sentence must contain a cue stem that establishes
                    // the asked action or a justified equivalent — class
                    // membership alone never suffices.
                    let action_ok = if input.action_check {
                        question_predicate(input.terms).map(|qp| {
                            // Clause-level event identity: when the sentence
                            // separates activities into clauses, the queried
                            // activity's object terms must share the clause
                            // carrying the outcome cue. A competing clause
                            // cannot donate its outcome. Single-clause and
                            // chained continuation sentences are unaffected.
                            let cls = clauses(sentence);
                            let qobj: Vec<&String> = input.terms.iter()
                                .filter(|t| !input.subject_terms.contains(*t)
                                    && !t.chars().any(|c| c.is_ascii_digit())
                                    && action_group(t).is_none()
                                    && !qenv_stems.contains(*t))
                                .collect();
                            let cue_in_own = own_stemmed.iter().any(|t| action_supports(&qp, t));
                            if cls.len() <= 1 {
                                cue_in_own
                            } else {
                                // Invariant: a claimed outcome must belong to the
                                // asked activity — explicitly in its clause, or
                                // through inheritance when the sentence never
                                // names the activity elsewhere. If the sentence's
                                // own text places the queried activity (subject OR
                                // object terms) in a clause that carries no outcome
                                // cue, the outcome belongs to a different activity
                                // and inherited context cannot override that
                                // attribution. Pure continuations — the activity
                                // absent from every clause — still inherit.
                                let stem_cls: Vec<Vec<String>> = cls.iter().map(|c| stemmed_query_like(c)).collect();
                                let act_terms: Vec<&String> = input.terms.iter()
                                    .filter(|t| !t.chars().any(|c| c.is_ascii_digit())
                                        && action_group(t).is_none()
                                        && !qenv_stems.contains(*t))
                                    .collect();
                                let act_only_elsewhere = act_terms.iter().any(|o| {
                                    stem_cls.iter().any(|sc| sc.contains(*o))
                                        && !stem_cls.iter().any(|sc2| sc2.iter().any(|t| action_supports(&qp, t)) && sc2.contains(*o))
                                });
                                let _ = &qobj;
                                cue_in_own && !act_only_elsewhere
                            }
                        }).unwrap_or(false)
                    } else {
                        true
                    };
                    if class_ok && env_ok && action_ok {
                        if !span.negated {
                            verdict = "supports".to_string();
                        } else if input.proposition_check {
                            // Contradiction requires the negated predicate to
                            // match the asked predicate group: non-confirmation
                            // does not contradict deployment, only confirmation.
                            // Contradiction is predicate-exact: a negation only
                            // contradicts the predicate it actually states.
                            // "The transfer did not complete" contradicts
                            // completion, never the integrity check passing.
                            // The un-prefixed forms pair with their positive
                            // stem (unverified/verified); nothing broader.
                            let q_pred = question_predicate(input.terms);
                            let pred_match = q_pred.as_ref().map(|qp| {
                                own_stemmed.iter().any(|t| {
                                    t == qp
                                        || (qp == "verifi" && t == "unverifi")
                                        || (qp == "confirm" && t == "unconfirm")
                                        || (qp == "pass" && t == "fail")
                                })
                            }).unwrap_or(false);
                            if pred_match {
                                verdict = "contradicts".to_string();
                            }
                        }
                    }
                    if verdict == "supports" {
                        supportive = true;
                    }
                    if input.proposition_check && verdict == "contradicts" {
                        supportive = true; // an explicit negative settles yes/no
                    }
                    span.verdict = verdict;
                    trace.state_spans.push(span);
                }
            }
            if !supportive {
                let mode = if input.proposition_check { "supports or explicitly contradicts" } else { "establishes" };
                trace.reasons.push(format!(
                    "transition-check: no sentence {mode} the required '{required}' state with compatible predicate and environment"
                ));
            }
        }
    }
}

pub(crate) fn check_epistemic_guards(input: &DecideInput, trace: &mut AcceptanceTrace) -> bool {
    // ---- M2 phase 2 epistemic framing guards ----------------------------------
    // Independent typed checks, each conservative (strong-overlap required plus
    // an affirmative-evidence exception), added BEFORE the semantic coverage
    // override so the override can never waive them:
    //  (a) rejection/proposal-only guard for yes/no adoption-state questions
    //  (b) scope-exemption consistency for scope-qualified questions
    //  (c) unmade/deferred decision guard for change-target questions
    let mut epistemic_block = false;
    {
        // Content stems of the query excluding framing/env words: overlap with
        // these ties a guard sentence to the queried subject.
        let env_stems_q = query_env_stems(input.query);
        // Subject terms exclude the adoption verbs and temporal framers
        // themselves: "use"/"now" are near-stopwords shared by every operational
        // sentence ("Using the SPL meter daily now."), so counting them as
        // overlap ties unrelated evidence to the query. What identifies the
        // subject is the query's distinctive nouns (cert-manager, operator,
        // renewal).
        const GENERIC_OVERLAP: &[&str] = &[
            "use", "us", "enabl", "activ", "deploy", "adopt", "live", "now",
            "current", "currentli", "today", "doe", "does",
        ];
        let content_terms: Vec<&String> = input
            .terms
            .iter()
            .filter(|t| !env_stems_q.contains(*t) && t.len() > 2)
            .filter(|t| !GENERIC_OVERLAP.contains(&t.as_str()))
            .collect();
        // Overlap requires at least two distinct content terms (or one when the
        // query has only one): a lone shared action verb ("move", "use") must
        // not tie evidence about an unrelated subject to this query — e.g.
        // "decided to move the mixing desk sessions" is not a realized decision
        // about the backup window merely because both use "move".
        let min_overlap = if content_terms.len() >= 2 { 2 } else { 1 };
        let overlaps_query = |sent_stemmed: &[String]| -> bool {
            content_terms.iter().filter(|t| sent_stemmed.contains(*t)).count() >= min_overlap
        };

        // (a) yes/no adoption/state question + explicit rejection/non-adoption
        // framing on the queried subject. The answer to "is X now used?" when
        // the record says "switching to X was rejected" is not an affirmative ok.
        let ql = input.query.to_lowercase();
        let yesno = ["is ", "are ", "does ", "do ", "did ", "was ", "were ", "has ", "have ", "had "]
            .iter()
            .any(|p| ql.starts_with(p));
        const ADOPTION_STEMS: &[&str] = &["use", "us", "enabl", "activ", "deploy", "adopt", "live"];
        let adoption_q = yesno && input.terms.iter().any(|t| ADOPTION_STEMS.contains(&t.as_str()));
        const REJECTION_MARKERS: &[&str] = &[
            "rejected", "declined", "not adopted", "never implemented", "never adopted",
            "proposal only", "not implemented", "never deployed", "wasn't adopted",
            "vetoed", "never rolled out", "not rolled out", "stayed manual",
        ];
        if adoption_q {
            let mut rejection_hit = false;
            let mut affirmative_hit = false;
            for (_, verbatim, _, _) in input.passages.iter().chain(input.pool_context.iter()) {
                for sentence in &sentences(verbatim) {
                    let sl = sentence.to_lowercase();
                    let ss = stemmed_query_like(sentence);
                    if !overlaps_query(&ss) {
                        continue;
                    }
                    if REJECTION_MARKERS.iter().any(|m| sl.contains(m)) {
                        rejection_hit = true;
                    } else if !negated(sentence)
                        && ss.iter().any(|t| ADOPTION_STEMS.contains(&t.as_str()))
                    {
                        affirmative_hit = true;
                        if mem_brand::env_var("GUARD_DEBUG").is_ok() {
                            eprintln!("GUARDDBG affirmative sentence: {}", &sentence[..sentence.len().min(140)]);
                        }
                    }
                }
            }
            if mem_brand::env_var("GUARD_DEBUG").is_ok() {
                eprintln!("GUARDDBG rejection scan: hit={rejection_hit} affirmative={affirmative_hit} yesno={yesno} adoption_q={adoption_q}");
            }
            if rejection_hit && !affirmative_hit {
                epistemic_block = true;
                trace.reasons.push(
                    "rejection-guard: evidence explicitly rejects/non-adopts the queried state; no affirmative adoption evidence".to_string(),
                );
            }
        }

        // (b) scope-exemption consistency: the query names an environment; every
        // sentence mentioning that environment frames it as exempt/not-covered,
        // so the rule's fact cannot bind to the queried scope.
        // Detection is broader than query_env_stems: unambiguous environment
        // nouns count in any position ("the staging weekend freeze"), while
        // ambiguous ones (test/dev) keep the preposition-gated reading.
        let mut guard_env_stems = env_stems_q.clone();
        {
            const UNAMBIGUOUS: &[&str] = &["production", "staging", "canary", "qa"];
            let toks: Vec<String> = ql.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(|w| w.to_string()).collect();
            for t in &toks {
                if UNAMBIGUOUS.contains(&t.as_str()) {
                    // Stem through the real stemmer so the guard matches the
                    // same token form the index carries (staging -> "stage").
                    for st in crate::search::stemmed_tokens(t) {
                        guard_env_stems.insert(st);
                    }
                }
            }
        }
        if !guard_env_stems.is_empty() {
            const EXEMPTION_MARKERS: &[&str] = &[
                "exempt", "does not apply", "do not apply", "not apply", "except",
                "excluding", "excluded", "not subject", "waiver", "waived",
                "not covered", "outside the freeze", "not affected",
            ];
            let mut env_sentences = 0usize;
            let mut exempt_sentences = 0usize;
            for (_, verbatim, _, _) in input.passages.iter().chain(input.pool_context.iter()) {
                for sentence in &sentences(verbatim) {
                    let ss = stemmed_query_like(sentence);
                    if !guard_env_stems.iter().any(|e| ss.contains(e)) {
                        continue;
                    }
                    // The exemption sentence must relate to the query subject,
                    // but a single shared content term suffices here: these
                    // sentences are dense rule statements ("production frozen
                    // on weekends, staging is exempt") whose only query overlap
                    // may be one rule word ("weekend"). The binding scan below
                    // keeps the stricter multi-term bar because affirmative
                    // evidence must actually tie the subject to the scope.
                    if !content_terms.iter().any(|t| ss.contains(*t)) {
                        continue;
                    }
                    env_sentences += 1;
                    let sl = sentence.to_lowercase();
                    if EXEMPTION_MARKERS.iter().any(|m| sl.contains(m)) {
                        exempt_sentences += 1;
                    }
                }
            }
            // Affirmative binding: a sentence mentioning the queried scope that
            // overlaps the query subject WITHOUT exemption/negation framing —
            // e.g. "staging rollouts target the canary ring" for a staging
            // question. Existence of binding evidence overrides the exemption
            // signal; otherwise an explicit exemption defeats the answer.
            let mut binding_hit = false;
            for (_, verbatim, _, _) in input.passages.iter().chain(input.pool_context.iter()) {
                for sentence in &sentences(verbatim) {
                    let ss = stemmed_query_like(sentence);
                    if !guard_env_stems.iter().any(|e| ss.contains(e)) {
                        continue;
                    }
                    if !overlaps_query(&ss) {
                        continue;
                    }
                    let sl = sentence.to_lowercase();
                    let exempt = EXEMPTION_MARKERS.iter().any(|m| sl.contains(m));
                    if !exempt && !negated(sentence) {
                        binding_hit = true;
                    }
                }
            }
            if env_sentences > 0 && exempt_sentences > 0 && !binding_hit {
                epistemic_block = true;
                trace.reasons.push(format!(
                    "scope-exemption: evidence explicitly exempts the queried scope ({exempt_sentences}/{env_sentences} scope sentences); no affirmative binding"
                ));
            }
        }

        // (c) unmade/deferred decision guard: the query asks for a realized
        // change target ("what time was X moved to?", "which tracker was
        // chosen?") while the evidence marks the decision undecided/deferred
        // and no sentence records a realized decision for it.
        const CHANGE_PATTERNS: &[&str] = &[
            "moved to", "changed to", "switched to", "rescheduled", "chosen", "chose",
            "decided on", "picked", "selected", "new time", "migrated to",
        ];
        const INDECISION_MARKERS: &[&str] = &[
            "undecided", "deferred", "tabled", "no decision", "not yet decided",
            "still open", "to be decided", "postponed", "no consensus", "unresolved",
            "put off", "no final decision",
        ];
        const DECISION_REALIZED: &[&str] = &[
            "was moved to", "were moved to", "moved to", "decided to", "decided on",
            "chose", "chosen", "was selected", "confirmed the move", "rescheduled to",
        ];
        let asks_change = CHANGE_PATTERNS.iter().any(|p| ql.contains(p));
        if asks_change {
            let mut indecision_hit = false;
            let mut realized_hit = false;
            for (_, verbatim, _, _) in input.passages.iter().chain(input.pool_context.iter()) {
                for sentence in &sentences(verbatim) {
                    let ss = stemmed_query_like(sentence);
                    if !overlaps_query(&ss) {
                        continue;
                    }
                    let sl = sentence.to_lowercase();
                    if INDECISION_MARKERS.iter().any(|m| sl.contains(m)) {
                        indecision_hit = true;
                    }
                    if DECISION_REALIZED.iter().any(|m| sl.contains(m))
                        && !INDECISION_MARKERS.iter().any(|m| sl.contains(m))
                        && !negated(sentence)
                    {
                        realized_hit = true;
                    }
                }
            }
            if indecision_hit && !realized_hit {
                epistemic_block = true;
                trace.reasons.push(
                    "unmade-decision: evidence marks the queried change undecided/deferred with no realized decision".to_string(),
                );
            }
        }
    }
    epistemic_block

}

pub(crate) fn apply_semantic_coverage_override(input: &DecideInput, trace: &mut AcceptanceTrace, epistemic_block: bool) {
    // ---- M2 semantic-aware coverage calibration -------------------------------
    // The coverage gates are lexical by construction: a paraphrased query
    // ("jogging" for a "running" note, "abandon" for "gave up") shares few or
    // no stems with its evidence and false-abstains even when dense retrieval
    // surfaced the right passage and the QA verifier extracts a confident
    // span. When (a) a dense-recalled candidate is among the selected
    // passages and (b) the QA span-vs-null margin is strongly positive, the
    // coverage reasons — and ONLY the coverage reasons — are waived. Every
    // typed deterministic check (quantity binding, unit verification,
    // transition/proposition cues) and the QA-unanswerability guard itself
    // are untouched, so abstention integrity is preserved exactly.
    let override_margin: f32 = mem_brand::env_var("SEMANTIC_OVERRIDE_MARGIN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(1.0);
    // Measurement/quantity questions are excluded: a missing measurement is
    // exact-evidence territory, and dense retrieval must never conjure one.
    if input.dense_support && !input.quantity_question && !epistemic_block {
        let entity_blocked = entity_coverage_blocks_override(input.query, input.passages);
        if let Some(m) = trace.qa_margin {
            if m.is_finite() && m >= override_margin && !entity_blocked {
                trace.reasons.retain(|r| {
                    !r.starts_with("idf-union-coverage")
                        && !r.starts_with("union-coverage")
                        && !r.starts_with("top-coverage")
                });
            }
        }
    }
}
