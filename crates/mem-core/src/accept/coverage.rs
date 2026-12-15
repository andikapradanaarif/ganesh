//! Measurement and date-precision acceptance checks: quantity binding,
//! requested-unit verification, and the tense-aware date guards. Extracted
//! from `accept::decide` under the A+ modularity standard — a pure move with
//! zero behavioral change: each check still pushes the same reason strings
//! into the shared trace at exactly the same point in the decision order.

use super::*;

pub(crate) fn check_quantity(input: &DecideInput, trace: &mut AcceptanceTrace) {
    // ---- quantity evidence ---------------------------------------------------
    if input.quantity_question {
        if input.quantity_unit_missing {
            trace.reasons.push("quantity unit term absent from selected passages".to_string());
        }
        if input.quantity_binding {
            // Experiment A: a quantity counts only when a digit literal or
            // number word shares a sentence with a measured-property term, and
            // the sentence is version-consistent with the question. When the
            // measured property cannot be extracted from the question surface,
            // fall back to the crude digit-presence rule rather than inventing
            // a stricter one.
            let measured_terms = measured_property_terms(input.query);
            let q_versions = version_tokens(input.query);
            let mut bound_found = false;
            for (pid, verbatim, _, _) in input.passages {
                for sentence in &sentences(verbatim) {
                    let cands = quantity_candidates(sentence);
                    if cands.is_empty() {
                        continue;
                    }
                    let sent_stemmed = stemmed_query_like(sentence);
                    let measured: Vec<String> = if measured_terms.is_empty() {
                        input
                            .terms
                            .iter()
                            .filter(|t| {
                                !input.subject_terms.contains(*t)
                                    && !t.chars().all(|c| c.is_ascii_digit())
                                    && sent_stemmed.contains(*t)
                            })
                            .cloned()
                            .collect()
                    } else {
                        measured_terms.iter().filter(|t| sent_stemmed.contains(*t)).cloned().collect()
                    };
                    // Version consistency: when the question names a version,
                    // a binding sentence must mention it; a sentence naming a
                    // different version measures that version instead.
                    let s_versions = version_tokens(sentence);
                    let version_ok = q_versions.is_empty()
                        || q_versions.iter().any(|v| s_versions.contains(v));
                    for (token, exclusion) in cands {
                        // Tightened quantifying evidence (predeclared): a
                        // pronominal "one" or a code-literal 0/1 is never a
                        // measurement, and the literal must sit within an
                        // 8-token window of the measured property or unit.
                        let version_override = exclusion.as_deref() == Some("version or identifier token")
                            && !measured_terms.is_empty()
                            && unit_adjacent_decimal(sentence, &token)
                            && !q_versions.contains(&token);
                        let tightened_exclusion = if exclusion.is_some() && !version_override {
                            exclusion.clone()
                        } else if token == "one" && pronominal_one(sentence) {
                            Some("pronominal one, not a quantity".to_string())
                        } else if code_literal_context(sentence, &token) {
                            Some("code-literal digit in operator expression".to_string())
                        } else if !measured_terms.is_empty()
                            && !quantifying_window(sentence, &token, &measured_terms, 8)
                        {
                            Some("numeric token outside quantifying window of measured property".to_string())
                        } else {
                            None
                        };
                        let mention_exclusion = match (&tightened_exclusion, version_ok) {
                            (Some(e), _) => Some(e.clone()),
                            (None, false) => Some("version mismatch with question".to_string()),
                            (None, true) => None,
                        };
                        trace.quantity_mentions.push(QuantityMention {
                            passage_id: pid.clone(),
                            sentence: sentence.clone(),
                            token: token.clone(),
                            bound_terms: measured.clone(),
                            exclusion: mention_exclusion.clone(),
                        });
                        if mention_exclusion.is_none() && !measured.is_empty() {
                            bound_found = true;
                        }
                    }
                }
            }
            if !bound_found {
                trace.reasons.push(
                    "quantity-binding: no digit literal or number word shares a sentence with the measured property in a version-consistent way"
                        .to_string(),
                );
            }
        } else if !input.any_numeric_token {
            // Reference behavior: crude presence of any digit token.
            trace.reasons.push("no numeric token in selected passages".to_string());
        }
    }
}

pub(crate) fn check_requested_unit(input: &DecideInput, trace: &mut AcceptanceTrace) {
    // ---- requested-unit verification -----------------------------------------
    // An explicit "in <unit>" measurement question requires a bound digit
    // literal carrying the canonically matching unit within the quantifying
    // window of the measured property. Year-like literals stay excluded; a
    // unit mismatch (inches when the dimension exists in cm, tonnes when no
    // tonne measurement binds the mass) abstains.
    if input.quantity_question {
        if let Some(want) = requested_unit(input.query) {
            // Circular-binding guard: unit terms extracted into the measured
            // property set (e.g. "tonn" from "in tonnes") must not witness the
            // quantifying window — otherwise any digit adjacent to its own
            // unit token self-satisfies without binding the measured property.
            const UNIT_SURFACE: &[&str] = &[
                "m", "meter", "meters", "metre", "metres", "in", "inch", "inches",
                "ft", "foot", "feet", "km", "kilometer", "kilometers", "kilometre",
                "kilometres", "mi", "mile", "miles", "nm", "nanometer", "nanometers",
                "cm", "mm", "yd", "yard", "yards", "kg", "kilogram", "kilograms",
                "g", "gram", "grams", "mg", "t", "ton", "tons", "tonne", "tonnes",
                "lb", "lbs", "pound", "pounds", "oz", "ounce", "ounces", "l", "liter",
                "liters", "litre", "litres", "ml", "s", "sec", "second", "seconds",
                "min", "minute", "minutes", "hr", "hour", "hours", "w", "watt", "watts",
                "kw", "mw", "hz", "khz", "mhz", "ghz", "kmh", "kph", "mph", "deg",
                "degree", "degrees", "byte", "bytes", "bit", "bits",
            ];
            let unit_stems: std::collections::BTreeSet<String> = UNIT_SURFACE
                .iter()
                .flat_map(|u| crate::search::stemmed_tokens(u))
                .collect();
            let measured_terms: Vec<String> = measured_property_terms(input.query)
                .into_iter()
                .filter(|t| !unit_stems.contains(t))
                .collect();
            let mut matched = false;
            'unit: for (_pid, verbatim, _, _) in input.passages {
                for sentence in &sentences(verbatim) {
                    for (token, exclusion) in quantity_candidates(sentence) {
                        // Decimal measurements ("172.5") are shape-identical to
                        // dotted versions; when the token carries the requested
                        // measurement unit it is a measurement, not a version.
                        let decimal_unit = exclusion.as_deref() == Some("version or identifier token")
                            && token.contains('.')
                            && adjacent_unit(sentence, &token) == Some(want);
                        if exclusion.is_some() && !decimal_unit {
                            continue;
                        }
                        if !token.chars().any(|c| c.is_ascii_digit()) {
                            continue;
                        }
                        if adjacent_unit(sentence, &token) != Some(want) {
                            continue;
                        }
                        let window_ok = measured_terms.is_empty()
                            || quantifying_window(sentence, &token, &measured_terms, 8);
                        if window_ok {
                            matched = true;
                            break 'unit;
                        }
                    }
                }
            }
            if !matched {
                trace.reasons.push(format!(
                    "requested-unit-verification: no measurement in the requested unit '{want}' bound to the measured property in the selected passages"
                ));
            }
        }
    }
}

pub(crate) fn check_exact_date(input: &DecideInput, trace: &mut AcceptanceTrace) {
    // ---- exact-date precision verification -----------------------------------
    // When the question demands calendar-day precision, at least one selected
    // passage must tie a real adjacent month-day date to the queried event in
    // the same sentence — or, for dated logs, in the section heading while the
    // event appears in the passage. Open "when" and year-only questions are
    // not constrained by this rule.
    if exact_date_query(input.query) {
        let framing = crate::search::framing_stems();
        let base_filter = |t: &&String| {
            !input.subject_terms.contains(*t)
                && !framing.contains(*t)
                && !VERIFY_CUES.contains(&t.as_str())
                && !PROPOSE_CUES.contains(&t.as_str())
                && !ATTEMPT_CUES.contains(&t.as_str())
                && !TRANSITION_CUES.contains(&t.as_str())
        };
        // Clause scoping: in a compound question, the exact-date requirement
        // binds only the event vocabulary of the clause(s) carrying the
        // exact-date trigger — sibling-clause terms ("which architect designed
        // it") must not inflate the overlap requirement.
        let clauses = question_clauses(input.query);
        let triggered: Vec<&String> = clauses
            .iter()
            .filter(|c| exact_date_query(c))
            .collect();
        let scoped: std::collections::BTreeSet<String> = if triggered.is_empty() {
            std::collections::BTreeSet::new()
        } else {
            let mut acc = std::collections::BTreeSet::new();
            for c in triggered {
                for t in stemmed_query_like(c) {
                    acc.insert(t);
                }
            }
            acc
        };
        let all_event: Vec<&String> = input.terms.iter().filter(base_filter).collect();
        let event_terms: Vec<&String> = if scoped.is_empty() {
            all_event.clone()
        } else {
            let in_scope: Vec<&String> = all_event
                .iter()
                .filter(|t| scoped.contains(t.as_str()) || scoped.iter().any(|st| stem_matches_eventually(t, st)))
                .cloned()
                .collect();
            if in_scope.is_empty() { all_event.clone() } else { in_scope }
        };
        let substantive_hit = |ss: &[String]| {
            let hits = event_terms
                .iter()
                .filter(|t| {
                    ss.iter().any(|st| {
                        stem_matches_eventually(t, st) || stem_matches_eventually(&dehyphen(t), &dehyphen(st))
                    })
                })
                .count();
            if event_terms.len() >= 2 {
                hits * 2 >= event_terms.len()
            } else {
                hits >= 1
            }
        };
        let mut tied = false;
        'outer: for (_pid, verbatim, section, _) in input.passages {
            for sentence in &sentences(verbatim) {
                let ss = stemmed_query_like(sentence);
                if crate::search::date_tier(sentence) >= 2.5 && substantive_hit(&ss) && !sentence_is_planned(sentence) {
                    tied = true;
                    break 'outer;
                }
            }
            if crate::search::date_tier(section) >= 2.5 {
                for sentence in &sentences(verbatim) {
                    let ss = stemmed_query_like(sentence);
                    if substantive_hit(&ss) && !sentence_is_planned(sentence) {
                        tied = true;
                        break 'outer;
                    }
                }
            }
        }
        if !tied {
            trace.reasons.push(
                "exact-date-precision: no adjacent month-day calendar date tied to the queried event in the selected passages"
                    .to_string(),
            );
        }
    }
}

pub(crate) fn check_future_tense_date(input: &DecideInput, trace: &mut AcceptanceTrace) {
    // ---- future-tense date guard ---------------------------------------------
    // "In what year will X ..." is not settled by bare historical past-event
    // dates: the matching sentence must carry explicit future/planned/
    // predicted cues alongside its date or year mention.
    if future_tense_date_query(input.query) {
        const FUTURE_CUES: &[&str] = &[
            "will", "scheduled", "schedule", "planned", "plan", "predicted", "predict",
            "expected", "expect", "projected", "project", "forecast", "proposed", "propose",
            "intend", "intended", "due", "set to", "slated", "anticipat",
        ];
        let framing = crate::search::framing_stems();
        let event_terms: Vec<&String> = input
            .terms
            .iter()
            .filter(|t| {
                !input.subject_terms.contains(*t)
                    && !framing.contains(*t)
                    && !VERIFY_CUES.contains(&t.as_str())
                    && !PROPOSE_CUES.contains(&t.as_str())
                    && !ATTEMPT_CUES.contains(&t.as_str())
                    && !TRANSITION_CUES.contains(&t.as_str())
            })
            .collect();
        let mut future_dated = false;
        'fut: for (_pid, verbatim, _, _) in input.passages {
            for sentence in &sentences(verbatim) {
                let low = sentence.to_ascii_lowercase();
                let has_future_cue = FUTURE_CUES.iter().any(|c| low.contains(c));
                if !has_future_cue {
                    continue;
                }
                let ss = stemmed_query_like(sentence);
                let hits = event_terms
                    .iter()
                    .filter(|t| {
                        ss.iter().any(|st| {
                            stem_matches_eventually(t, st) || stem_matches_eventually(&dehyphen(t), &dehyphen(st))
                        })
                    })
                    .count();
                let event_hit = if event_terms.len() >= 2 { hits * 2 >= event_terms.len() } else { hits >= 1 };
                if !event_hit {
                    continue;
                }
                let has_date_or_year = crate::search::date_tier(sentence) >= 1.0
                    || sentence.split_whitespace().any(|w| {
                        let b = w.trim_matches(|c: char| !c.is_ascii_digit());
                        b.len() == 4 && b.chars().all(|c| c.is_ascii_digit())
                    });
                if has_date_or_year {
                    future_dated = true;
                    break 'fut;
                }
            }
        }
        if !future_dated {
            trace.reasons.push(
                "future-event-date: no explicit future/planned date tied to the queried event in the selected passages"
                    .to_string(),
            );
        }
    }
}

pub(crate) fn check_past_tense_occurrence(input: &DecideInput, trace: &mut AcceptanceTrace) {
    // ---- past-tense occurrence guard -----------------------------------------
    // A past-tense "did" date/year question is not settled by planned or
    // future-modal date mentions. Scan for any realized (non-planned) dated
    // sentence tied to the event; if every dated event mention is planned or
    // future-modal, abstain with a typed reason.
    if past_tense_date_query(input.query) {
        let framing = crate::search::framing_stems();
        let qualifiers = mission_qualifiers(input.query);
        let event_terms: Vec<&String> = input
            .terms
            .iter()
            .filter(|t| {
                !input.subject_terms.contains(*t)
                    && !framing.contains(*t)
                    && !VERIFY_CUES.contains(&t.as_str())
                    && !PROPOSE_CUES.contains(&t.as_str())
                    && !ATTEMPT_CUES.contains(&t.as_str())
                    && !TRANSITION_CUES.contains(&t.as_str())
            })
            .collect();
        let mut realized = false;
        let mut planned_only = false;
        for (_pid, verbatim, section, _) in input.passages {
            for sentence in &sentences(verbatim) {
                let ss = stemmed_query_like(sentence);
                // Substantive event overlap: at least one action/event stem,
                // and when the query carries 2+ event terms a single
                // background noun never suffices — require the verb-class or
                // majority overlap. Hyphen-insensitive matching.
                let hits = event_terms
                    .iter()
                    .filter(|t| {
                        ss.iter().any(|st| {
                            stem_matches_eventually(t, st) || stem_matches_eventually(&dehyphen(t), &dehyphen(st))
                        })
                    })
                    .count();
                let event_hit = if event_terms.len() >= 2 {
                    hits * 2 >= event_terms.len()
                } else {
                    hits >= 1
                };
                if !event_hit {
                    continue;
                }
                let has_year = sentence.split_whitespace().any(|w| {
                    let b = w.trim_matches(|c: char| !c.is_ascii_digit());
                    b.len() == 4 && b.chars().all(|c| c.is_ascii_digit())
                });
                let dated = has_year || crate::search::date_tier(sentence) >= 1.0;
                if !dated {
                    continue;
                }
                // Subject binding: when the query names a mission/ordinal
                // qualifier, only a sentence (or its own single-mission
                // section heading) mentioning that exact qualifier can count.
                // Sibling missions never transfer realization.
                if !qualifiers.is_empty() {
                    let qhit = qualifiers.iter().any(|qv| {
                        sentence_mentions_qualifier(sentence, qv)
                            || sentence_mentions_qualifier(section, qv)
                    });
                    if !qhit {
                        continue;
                    }
                } else {
                    // Sub-component distractor guard: a sentence whose section
                    // names a specific component and which never mentions the
                    // queried subject itself cannot realize the main subject's
                    // event.
                    let subj_hit = input.subject_terms.iter().any(|st| ss.contains(st));
                    let sec = stemmed_query_like(section);
                    let section_specific = !section.is_empty()
                        && input.subject_terms.iter().all(|st| !sec.contains(st));
                    if !subj_hit && section_specific {
                        continue;
                    }
                }
                if sentence_is_planned(sentence) {
                    planned_only = true;
                } else {
                    realized = true;
                }
            }
        }
        if planned_only && !realized {
            trace.reasons.push(
                "date-occurrence: only planned/future-modal date mentions found for past-tense event query"
                    .to_string(),
            );
        }
    }
}
