use crate::accept::{self, AcceptanceTrace};
use crate::citation;
use crate::store::permitted;
use crate::types::{PassageHit, SearchResponse};
use super::*;


pub(crate) fn title_subject_terms(title: &str) -> std::collections::BTreeSet<String> {
    stemmed_tokens(title)
        .into_iter()
        .filter(|t| t != &stem_token("programming") && t != &stem_token("language"))
        .collect()
}



// ---- Graded date-selection signal, bug-fixed revision (M1 follow-up) ----
// Fixes versus #186: (1) tie-breaking strictly prefers the better-bm25-ranked
// candidate instead of the worst; (2) date tiers require adjacent month+day
// pairs, so a stray digit near a month name no longer fakes a full date;
// (3) subject binding is IDF-weighted so distinctive entity tokens outweigh
// generic shared title words.

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DatePrecision {
    Exact,
    YearOnly,
    Open,
}


pub fn date_activation(query: &str) -> Option<DatePrecision> {
    let q = query.to_lowercase();
    let activated = q.contains("when")
        || q.contains("what year")
        || q.contains("which year")
        || q.contains("what date")
        || q.contains("which date")
        || q.contains("what day")
        || q.contains("which day")
        || q.contains("on what");
    if !activated {
        return None;
    }
    if q.contains("exact") || q.contains("what date") || q.contains("which date") || q.contains("what day") || q.contains("which day") {
        Some(DatePrecision::Exact)
    } else if q.contains("what year") || q.contains("which year") {
        Some(DatePrecision::YearOnly)
    } else {
        Some(DatePrecision::Open)
    }
}


const MONTHS: [&str; 12] = [
    "january", "february", "march", "april", "may", "june", "july", "august", "september",
    "october", "november", "december",
];


pub(crate) fn is_day(tok: &str) -> bool {
    (tok.len() == 1 || tok.len() == 2)
        && tok.parse::<u32>().map(|d| (1..=31).contains(&d)).unwrap_or(false)
}


/// Month and day must be adjacent tokens (`Month DD` or `DD Month`, allowing a
/// trailing comma/ordinal suffix on the day). Returns true when the sentence
/// has a real calendar date shape rather than a stray digit near a month.
pub(crate) fn has_adjacent_month_day(low: &str) -> bool {
    let toks: Vec<&str> = low
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    for (i, t) in toks.iter().enumerate() {
        let tcore = t.trim_end_matches(|c| c == 's' || c == 't' || c == 'r' || c == 'd' || c == 'h' || c == 'n');
        let _ = tcore;
        if MONTHS.contains(t) {
            if i + 1 < toks.len() {
                let nxt = toks[i + 1].trim_end_matches(|c: char| c.is_ascii_alphabetic());
                if is_day(nxt) {
                    return true;
                }
                // ordinal forms like 26th
                let raw = toks[i + 1];
                let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !digits.is_empty() && is_day(&digits) && raw.len() <= digits.len() + 2 {
                    return true;
                }
            }
            if i > 0 {
                let prv = toks[i - 1].trim_end_matches(|c: char| c.is_ascii_alphabetic());
                if is_day(prv) {
                    return true;
                }
                let raw = toks[i - 1];
                let digits: String = raw.chars().take_while(|c| c.is_ascii_digit()).collect();
                if !digits.is_empty() && is_day(&digits) && raw.len() <= digits.len() + 2 {
                    return true;
                }
            }
        }
    }
    false
}


/// Date tier: 3 = full date (adjacent month+day with a 4-digit year present),
/// 2.5 = adjacent month+day without year, 2 = month+year, 1 = bare year, 0 none.
pub fn date_tier(sentence: &str) -> f64 {
    let low = sentence.to_lowercase();
    let has_year = low
        .split(|c: char| !c.is_ascii_digit())
        .any(|w| w.len() == 4 && w >= "1000" && w <= "2099");
    let has_month = MONTHS.iter().any(|m| low.contains(m));
    // ISO calendar dates (2026-11-08) are day-precise with an explicit year —
    // the same precision class as an adjacent textual month-day-year, so
    // dated chat/journal logs are not penalized for using ISO formatting.
    let bytes = low.as_bytes();
    let mut has_iso_date = false;
    let mut i = 0usize;
    while i + 10 <= bytes.len() {
        let seg = &bytes[i..i + 10];
        if seg[4] == b'-' && seg[7] == b'-'
            && seg[0..4].iter().all(|b| b.is_ascii_digit())
            && seg[5..7].iter().all(|b| b.is_ascii_digit())
            && seg[8..10].iter().all(|b| b.is_ascii_digit())
        {
            has_iso_date = true;
            break;
        }
        i += 1;
    }
    if has_iso_date {
        return 3.0;
    }
    if has_adjacent_month_day(&low) {
        if has_year {
            3.0
        } else {
            2.5
        }
    } else if has_month && has_year {
        2.0
    } else if has_year {
        1.0
    } else {
        0.0
    }
}


pub fn sentence_date_score(
    sentence: &str,
    precision: DatePrecision,
    event_terms: &[String],
    subject_tokens: &[String],
    weight_of: &dyn Fn(&str) -> f64,
) -> f64 {
    let tier = date_tier(sentence);
    let tier_score = match precision {
        DatePrecision::Exact => if tier >= 3.0 { 3.0 } else { 0.0 },
        DatePrecision::YearOnly => match tier {
            t if t >= 3.0 => 3.0,
            t if t >= 1.0 => 2.0,
            _ => 0.0,
        },
        DatePrecision::Open => tier,
    };
    if tier_score == 0.0 {
        return 0.0;
    }
    let toks = stemmed_tokens(sentence);
    let event_weight: f64 = event_terms
        .iter()
        .filter(|t| toks.iter().any(|x| x == *t))
        .map(|t| weight_of(t))
        .sum();
    if event_weight <= 0.0 {
        return 0.0;
    }
    // IDF-weighted subject binding: a distinctive entity token (high idf)
    // outweighs generic shared title words many times over.
    let low = sentence.to_lowercase();
    let subj_weight: f64 = subject_tokens
        .iter()
        .filter(|t| low.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| w == t.as_str()))
        .map(|t| weight_of(t))
        .sum();
    tier_score * event_weight * (1.0 + subj_weight)
}


pub fn passage_date_score(
    body: &str,
    precision: DatePrecision,
    event_terms: &[String],
    subject_tokens: &[String],
    weight_of: &dyn Fn(&str) -> f64,
) -> f64 {
    body.split(|c| c == '.' || c == '\n')
        .map(|sent| sentence_date_score(sent, precision, event_terms, subject_tokens, weight_of))
        .fold(0.0, f64::max)
}



/// Whitespace-token Jaccard overlap between two token lists (predeclared
/// diversity threshold 0.7 for the cross-encoder selection rule).
pub(crate) fn token_jaccard(a: &[String], b: &[String]) -> f64 {
    let sa: std::collections::BTreeSet<&String> = a.iter().collect();
    let sb: std::collections::BTreeSet<&String> = b.iter().collect();
    let inter = sa.intersection(&sb).count() as f64;
    let union = sa.union(&sb).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}


pub(crate) fn evaluate(view: &CorpusView, query: &str, caller: &str, cfg: &RetrievalConfig) -> (SearchResponse, SearchDebug) {
    let mut debug = SearchDebug {
        union_coverage: 0.0,
        top_coverage: 0.0,
        idf_union_coverage: 0.0,
        idf_top_coverage: 0.0,
        idf2_union_coverage: 0.0,
        terms: vec![],
        unmatched_terms: vec![],
        candidates: vec![],
        selected: vec![],
        trace: AcceptanceTrace::default(),
        rerank_scores: vec![],
    };
    let empty = |status: &str| SearchResponse {
        status: status.to_string(),
        query: query.to_string(),
        passages: vec![],
        confidence: "insufficient_context".to_string(),
        top_margin: None,
        effective_time: crate::types::now_iso(),
        qa_margin: None,
        idf_union_coverage: None,
            qa_passages: None,
    };

    let terms = query_terms(query);
    debug.terms = terms.clone();
    if terms.is_empty() {
        return (empty("insufficient_context"), debug);
    }
    if !permitted(caller, "public") {
        return (empty("insufficient_context"), debug);
    }

    let rows: Vec<Candidate> = view
        .candidates
        .iter()
        .map(|c| Candidate { passage_id: c.passage_id.clone(), score: c.score })
        .collect();
    debug.candidates = rows.iter().map(|c| (c.passage_id.clone(), c.score)).collect();

    // Coverage analysis over distinct stemmed terms. The public response is
    // still top-k, but selection starts from a deeper candidate pool so a
    // passage covering a different facet of a compound question can be chosen
    // instead of a near-duplicate of the first hit.
    let mut candidate_texts: Vec<(String, Vec<String>, String)> = Vec::new();
    for cand in &view.candidates {
        candidate_texts.push((
            cand.passage_id.clone(),
            cand.index_text.split_whitespace().map(String::from).collect(),
            cand.article_id.clone(),
        ));
    }

    // Source titles define the subject vocabulary known to the service. If the
    // query mentions exactly one subject, selection is restricted to passages
    // from that subject when any are present. Queries naming zero or multiple
    // subjects remain unrestricted, preserving legitimate comparisons.
    let mut mentioned_subjects = std::collections::BTreeSet::new();
    for (article_id, title) in &view.sources {
        let subject_terms = title_subject_terms(title);
        if terms.iter().any(|t| subject_terms.contains(t)) {
            mentioned_subjects.insert(article_id.clone());
        }
    }
    let restricted_article = if mentioned_subjects.len() == 1 {
        mentioned_subjects.iter().next().cloned()
    } else {
        None
    };
    let eligible: Vec<usize> = match &restricted_article {
        Some(article) if candidate_texts.iter().any(|(_, _, a)| a == article) => {
            (0..candidate_texts.len()).filter(|idx| candidate_texts[*idx].2 == *article).collect()
        }
        _ => (0..candidate_texts.len()).collect(),
    };

    let term_present = |term: &str, tokens: &[String]| tokens.iter().any(|h| h == term);

    // Document-frequency weights for query terms, computed once per query.
    let mut term_weights: std::collections::HashMap<String, f64> = std::collections::HashMap::new();
    {
        for t in &terms {
            let d = view.df.get(t).copied().unwrap_or(0) as f64;
            term_weights.insert(t.clone(), ((view.npass as f64 + 1.0) / (d + 0.5)).ln() + 1.0);
        }
    }
    let weight_of = |t: &str| term_weights.get(t).copied().unwrap_or(1.0);

    // Graded date-aware selection. Ineligible queries execute the exact #178
    // path untouched. When activated, the best positive-scoring candidate is
    // promoted — strictly higher score wins, ties keep the better bm25 rank —
    // taking slot 1 when the bm25 first pick carries no signal itself, slot 2
    // otherwise. All selected passages update covered before the marginal
    // walk, protecting compound questions. No positive score: pure fallback.
    let mut promoted: Option<usize> = None;
    let precision = date_activation(query);
    let mut date_scores: Vec<f64> = vec![0.0; candidate_texts.len()];
    if let Some(prec) = precision {
        let mut subject_vocab: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        let mut all_title_tokens: std::collections::BTreeSet<String> = std::collections::BTreeSet::new();
        for (article_id, title) in &view.sources {
            for tok in title.to_lowercase().split(|c: char| !c.is_ascii_alphanumeric()) {
                if !tok.is_empty() {
                    all_title_tokens.insert(tok.to_string());
                }
            }
            if mentioned_subjects.contains(article_id) {
                for t in title_subject_terms(title) {
                    subject_vocab.insert(t);
                }
            }
        }
        let event_terms: Vec<String> = terms
            .iter()
            .filter(|t| !subject_vocab.contains(*t))
            .cloned()
            .collect();
        // Subject tokens for binding: distinctive idf comes from weight_of at
        // scoring time; here we collect query tokens that appear in titles.
        let subject_tokens: Vec<String> = query
            .to_lowercase()
            .split(|c: char| !c.is_ascii_alphanumeric())
            .filter(|w| !w.is_empty() && all_title_tokens.contains(*w))
            .map(|w| w.to_string())
            .collect();
        for (idx, _) in rows.iter().enumerate() {
            date_scores[idx] = passage_date_score(&view.candidates[idx].text, prec, &event_terms, &subject_tokens, &|t| weight_of(t));
        }
        // Strictly-higher wins; iteration order is eligible (bm25 rank order),
        // so equal scores keep the better-ranked candidate.
        let mut best: Option<(usize, f64)> = None;
        for &i in &eligible {
            let sc = date_scores[i];
            if sc > 0.0 && best.map(|(_, b)| sc > b).unwrap_or(true) {
                best = Some((i, sc));
            }
        }
        promoted = best.map(|(i, _)| i);
    }

    // Cross-encoder reranking v2 (predeclared, frozen before sem-xfer-v2
    // outcomes). Changes over 0386a9e4 are exactly the two reviewed fixes:
    //  1. The pair passed to the cross-encoder is "{title} — {section}\n{text}"
    //     (empty parts omitted), so the model sees the same heading/document
    //     context available to passages_fts and acceptance. Batch dates that
    //     live only in section headings become visible to the scorer.
    //  2. Selection policy (frozen after true rebuilt-0386a9e4 exposed-suite
    //     diagnostics, before any sem-xfer-v2 run): slots in cross-encoder
    //     order with token-Jaccard >= 0.7 diversity skip; the final slot picks
    //     the highest cross-encoder-scored remaining candidate that adds at
    //     least one uncovered query term when such a candidate exists,
    //     otherwise the next cross-encoder candidate (hybrid coverage slot).
    // Pool, eligibility, acceptance, and the three-passage limit are
    // unchanged. Ties keep better bm25 rank via stable sort over eligible order.
    let mut rerank_order: Option<Vec<usize>> = None;
    let mut rerank_inputs: Vec<String> = Vec::new();
    if crate::rerank::available() {
        let mut scored: Vec<(usize, f32)> = Vec::new();
        let mut contexts: Vec<(usize, String)> = Vec::new();
        for &i in &eligible {
            let section = view.candidates[i].section.clone();
            let text = view.candidates[i].text.clone();
            let title = view.candidates[i].title.clone();
            let ctx = rendered_context_text(
                &view.candidates[i].occurred_at,
                &view.candidates[i].source_type,
                &view.candidates[i].author,
                &title,
                &section,
                &text,
            );
            if rerank_inputs.len() <= i {
                rerank_inputs.resize(i + 1, String::new());
            }
            rerank_inputs[i] = ctx.clone();
            contexts.push((i, ctx));
        }
        // Batched INT8 ONNX inference: the whole eligible pool in one padded
        // forward pass (length-sorted internally to minimize padding waste).
        let mut scores: std::collections::HashMap<usize, f32> = std::collections::HashMap::new();
        let passages: Vec<String> = contexts.iter().map(|(_, c)| c.clone()).collect();
        // Deterministic temporal boost (workstream 2B): when the query carries
        // an explicit date/month/year/range, eligible passages whose
        // occurred_at falls inside the window receive a bounded additive
        // rerank bonus. Undated passages are untouched (neutral), hard as_of
        // eligibility is unaffected (it already ran in fetch), and queries
        // without a temporal parse — every undated doc corpus — are inert.
        let temporal_window = crate::temporal::parse_temporal_query(query);
        let temporal_boost: f32 = std::env::var("GANESH_TEMPORAL_BOOST")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(1.5);
        if let Some(sc) = crate::rerank::score_batch(query, &passages) {
            for ((i, _), s) in contexts.iter().zip(sc.iter()) {
                let mut v = *s;
                if let Some(w) = &temporal_window {
                    let occ = view
                        .candidates
                        .iter()
                        .find(|c| c.passage_id == rows[*i].passage_id)
                        .map(|c| c.occurred_at.clone())
                        .unwrap_or_default();
                    if !occ.is_empty() && temporal_in_window(&occ, w) {
                        v += temporal_boost;
                    }
                }
                scores.insert(*i, v);
            }
        }
        for (i, _) in &contexts {
            scored.push((*i, scores.get(i).cloned().unwrap_or(f32::MIN)));
        }
        scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
        for (i, s) in &scored {
            debug.rerank_scores.push((rows[*i].passage_id.clone(), *s));
        }
        rerank_order = Some(scored.into_iter().map(|(i, _)| i).collect());
    }

    // Complementary selection: keep the best BM25 candidate, then add the
    // candidate with the largest weighted marginal coverage of query terms not
    // already covered. When no candidate adds a term, fill by original rank.
    // Extraction as a closure is not cosmetics: authority-loser resolution
    // must rerun selection over the loser-free pool BEFORE acceptance, so the
    // winner is substituted and acceptance evaluates the final passage set
    // rather than one built partly from retired evidence.
    let do_selection = |eligible: &[usize], rerank_order: &Option<Vec<usize>>| -> Vec<usize> {
    let want = cfg.top_k.min(eligible.len());
    let mut selected: Vec<usize> = Vec::new();
    if let Some(order) = rerank_order {
        // Slots 1..want-1: greedy cross-encoder order with Jaccard >= 0.7
        // diversity skip. Final slot: highest-scored remaining candidate that
        // adds at least one uncovered query term if any exist (hybrid
        // coverage slot, predeclared); otherwise next cross-encoder candidate.
        let mut covered = std::collections::BTreeSet::new();
        // Per-revision diversity cap (conversational/multi-hop mode only —
        // top_k = 3 factual gates stay bit-identical): overlapping windows
        // mean one session can fill every slot with near-duplicate chunks,
        // starving cross-session evidence. Pass 1 admits at most max_per_rev
        // passages per revision; over-cap candidates are skipped here and
        // naturally backfilled by the final fill pass below in rerank order.
        let diversity_mode = cfg.top_k > 3;
        let max_per_rev: usize = std::env::var("GANESH_MAX_PER_REV")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(2);
        let mut rev_counts: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        for &idx in order.iter() {
            if selected.len() >= want.saturating_sub(1) || selected.len() >= want {
                break;
            }
            let dup = selected
                .iter()
                .any(|&sel| token_jaccard(&candidate_texts[sel].1, &candidate_texts[idx].1) >= 0.7);
            if !dup && !selected.contains(&idx) {
                if diversity_mode && !rev_cap_admits(&mut rev_counts, &rows[idx].passage_id, max_per_rev) {
                    continue;
                }
                for t in &terms {
                    if term_present(t, &candidate_texts[idx].1) {
                        covered.insert(t.clone());
                    }
                }
                selected.push(idx);
            }
        }
        if selected.len() < want {
            let mut pick: Option<usize> = None;
            for &idx in order.iter() {
                if selected.contains(&idx) {
                    continue;
                }
                let adds = terms.iter().any(|t| !covered.contains(t) && term_present(t, &candidate_texts[idx].1));
                if adds {
                    pick = Some(idx);
                    break;
                }
            }
            if let Some(idx) = pick {
                selected.push(idx);
            }
            for &idx in order.iter() {
                if selected.len() >= want {
                    break;
                }
                if !selected.contains(&idx) {
                    selected.push(idx);
                }
            }
        }
        // No re-sorting: the cross-encoder IS the ranking. The selected
        // indices refer to the fused candidate array, so a numeric sort here
        // would silently restore BM25/fused order and discard the rerank
        // order the greedy pass just applied — top-passage designation,
        // top-coverage acceptance inputs, hit ranks and citation order all
        // follow the cross-encoder, as documented.
    } else if want > 0 {
        match promoted {
            Some(idx) if date_scores[eligible[0]] <= 0.0 && idx != eligible[0] => {
                selected.push(idx);
                selected.push(eligible[0]);
            }
            Some(idx) if idx != eligible[0] => {
                selected.push(eligible[0]);
                if selected.len() < want && !selected.contains(&idx) {
                    selected.push(idx);
                }
            }
            _ => {
                selected.push(eligible[0]);
            }
        }
        let mut covered = std::collections::BTreeSet::new();
        for &sel_idx in &selected {
            for t in &terms {
                if term_present(t, &candidate_texts[sel_idx].1) {
                    covered.insert(t.clone());
                }
            }
        }
        while selected.len() < want {
            let mut best: Option<(usize, f64)> = None;
            for &idx in eligible.iter().skip(1) {
                if selected.contains(&idx) {
                    continue;
                }
                let marginal: f64 = terms.iter()
                    .filter(|t| !covered.contains(*t) && term_present(t, &candidate_texts[idx].1))
                    .map(|t| weight_of(t))
                    .sum();
                if marginal > 0.0 && best.map(|(_, b)| marginal > b).unwrap_or(true) {
                    best = Some((idx, marginal));
                }
            }
            let next = match best {
                Some((idx, _)) => idx,
                None => *eligible.iter().find(|idx| !selected.contains(idx)).unwrap(),
            };
            for t in &terms {
                if term_present(t, &candidate_texts[next].1) {
                    covered.insert(t.clone());
                }
            }
            selected.push(next);
        }
        // Fallback order is the original BM25/fused rank order — intended
        // here because no cross-encoder opinion exists to preserve.
        selected.sort_unstable();
    }
    selected
    };
    let mut selected: Vec<usize> = do_selection(&eligible, &rerank_order);

    // Authority-loser resolution BEFORE acceptance, iterated to a FIXED
    // POINT. Each pass seeds claim keys from the current selection, retires
    // newly-seen lower-authority losers from the pool, and reselects — but
    // reselection can admit passages whose claim keys no prior selection
    // seeded, and those claims carry losers of their own. A single pass
    // therefore still let acceptance evaluate evidence the final pass would
    // retire. The loop terminates because every continuing iteration retires
    // at least one NEW revision from a finite pool; at fixpoint no selected
    // claim introduces unresolved losers, so acceptance below evaluates
    // exactly the passage set the answer ships and no post-acceptance loser
    // removal ever happens. Rerank scores are positional over the candidate
    // array, so filtering the order vectors costs no second cross-encoder
    // pass however many iterations run.
    let mut authority_losers: std::collections::HashSet<String> = std::collections::HashSet::new();
    loop {
        let ids: Vec<String> = selected.iter().map(|idx| candidate_texts[*idx].0.clone()).collect();
        let (_conflicted, losers) = conflicting_revisions(&ids, &view.candidates);
        let new_losers: Vec<String> = losers.iter().filter(|l| !authority_losers.contains(*l)).cloned().collect();
        if new_losers.is_empty() {
            break;
        }
        for l in new_losers {
            authority_losers.insert(l);
        }
        let keeps = |idx: usize| !authority_losers.contains(&view.candidates[idx].revision);
        let filtered_eligible: Vec<usize> = eligible.iter().cloned().filter(|&i| keeps(i)).collect();
        let filtered_order: Option<Vec<usize>> = rerank_order
            .as_ref()
            .map(|o| o.iter().cloned().filter(|&i| keeps(i)).collect());
        if filtered_eligible.is_empty() {
            selected = Vec::new();
            break;
        }
        selected = do_selection(&filtered_eligible, &filtered_order);
    }

    let passage_texts: Vec<(String, Vec<String>)> = selected.iter()
        .map(|idx| (candidate_texts[*idx].0.clone(), candidate_texts[*idx].1.clone()))
        .collect();

    let framing = framing_stems();
    let total = terms.len() as f64;
    let mut union_matched = std::collections::BTreeSet::new();
    for (_, tokens) in &passage_texts {
        for t in &terms {
            if term_present(t, tokens) {
                union_matched.insert(t.clone());
            }
        }
    }
    // Framing words never appear in decisive evidence; typed verification
    // carries their sufficiency. They count as covered for coverage math only.
    for t in &terms {
        if framing.contains(t.as_str()) {
            union_matched.insert(t.clone());
        }
    }
    let union_coverage = union_matched.len() as f64 / total;
    let top_coverage = passage_texts
        .first()
        .map(|(_, tokens)| terms.iter().filter(|t| term_present(t, tokens) || framing.contains(t.as_str())).count() as f64 / total)
        .unwrap_or(0.0);
    debug.unmatched_terms.retain(|t| !framing.contains(t.as_str()));
    debug.union_coverage = union_coverage;
    debug.top_coverage = top_coverage;

    // IDF-weighted coverage: rare query terms weigh more; terms absent from the
    // corpus entirely weigh the most and can never be covered. Missing-evidence
    // questions hinge on critical detail terms the corpus does not contain, so
    // their weighted coverage stays low.
    {
        let weight = |t: &str| -> f64 { weight_of(t) };
        let total_w: f64 = terms.iter().map(|t| weight(t)).sum();
        if total_w > 0.0 {
            let mut union_w = 0.0;
            let mut unmatched = Vec::new();
            for t in &terms {
                let hit_any = passage_texts.iter().any(|(_, tokens)| term_present(t, tokens));
                if hit_any || framing.contains(t.as_str()) {
                    union_w += weight(t);
                } else {
                    unmatched.push(t.clone());
                }
            }
            unmatched.retain(|t| !framing.contains(t.as_str()));
            debug.unmatched_terms = unmatched;
            debug.idf_union_coverage = union_w / total_w;
            // Squared-weight variant: emphasizes rare critical terms further.
            let total_w2: f64 = terms.iter().map(|t| weight(t).powi(2)).sum();
            if total_w2 > 0.0 {
                let union_w2: f64 = terms.iter()
                    .filter(|t| passage_texts.iter().any(|(_, tokens)| term_present(t, tokens)))
                    .map(|t| weight(t).powi(2)).sum();
                debug.idf2_union_coverage = union_w2 / total_w2;
            }
            if let Some((_, tokens0)) = passage_texts.first() {
                let top_w: f64 = terms.iter().filter(|t| term_present(t, tokens0)).map(|t| weight(t)).sum();
                debug.idf_top_coverage = top_w / total_w;
            }
        }
    }

    // Acceptance decision (issue #163): extracted into accept::decide so every
    // rule records the sentence span it relied on. Verbatim text of the
    // selected passages is loaded here for sentence-level evidence analysis;
    // ranking and selection above are unaffected.
    let mut verbatim_by_id: std::collections::HashMap<String, (String, String)> = std::collections::HashMap::new();
    for (pid, _) in &passage_texts {
        let row: (String, String) = view
            .candidates
            .iter()
            .find(|c| &c.passage_id == pid)
            .map(|c| (c.text.clone(), c.section.clone()))
            .unwrap_or_default();
        verbatim_by_id.insert(pid.clone(), row);
    }
    let selected_full: Vec<(String, String, String, Vec<String>)> = passage_texts.iter()
        .map(|(pid, tokens)| {
            let (text, section) = verbatim_by_id.get(pid).cloned().unwrap_or_default();
            (pid.clone(), text, section, tokens.clone())
        })
        .collect();
    debug.selected = passage_texts.iter().map(|(pid, _)| pid.clone()).collect();

    // M2 phase 2: assemble guard-scanning pool context — passages that entered
    // the fused pool but were not selected. Disqualifying epistemic evidence
    // (rejection/exemption/indecision) anywhere in this pool blocks waiver.
    let mut pool_context: Vec<(String, String, String, Vec<String>)> = Vec::new();
    {
        let selected_ids: std::collections::BTreeSet<String> =
            passage_texts.iter().map(|(pid, _)| pid.clone()).collect();
        for c in view.candidates.iter().take(16) {
            if selected_ids.contains(&c.passage_id) || pool_context.len() >= 12 {
                continue;
            }
            // Candidates carry their verbatim text directly — resolving through
            // verbatim_by_id would yield empty strings for unselected passages
            // and blind the epistemic guards.
            if c.text.is_empty() {
                continue;
            }
            let toks = crate::search::stemmed_tokens(&c.text);
            pool_context.push((c.passage_id.clone(), c.text.clone(), c.section.clone(), toks));
        }
    }

    // Query terms that name a source subject are not measured properties.
    let mut subject_query_terms = std::collections::BTreeSet::new();
    for (_, title) in &view.sources {
        for t in title_subject_terms(title) {
            if terms.contains(&t) {
                subject_query_terms.insert(t);
            }
        }
    }

    let quantity = quantity_question(query);
    let quantity_unit_missing = quantity && terms.iter().any(|t| exact_number_unit(t))
        && terms.iter().filter(|t| exact_number_unit(t)).any(|t| !passage_texts.iter().any(|(_, tokens)| term_present(t, tokens)));
    let any_numeric = passage_texts.iter().any(|(_, tokens)| tokens.iter().any(|t| numeric_token(t)));
    // Cue-aware coverage (experiment B): state/transition questions often use
    // cue vocabulary the evidence expresses with different words ("verified"
    // vs "deployed ... passed"). A question cue term counts as covered when a
    // class-compatible cue appears in the selected passages.
    if cfg.transition_check || cfg.proposition_check {
        if let Some(required) = accept::cue_class_of(&terms) {
            let all_tokens: Vec<String> = passage_texts.iter().flat_map(|(_, t)| t.clone()).collect();
            let mut adjusted = debug.unmatched_terms.clone();
            adjusted.retain(|t| {
                let is_cue = accept::VERIFY_CUES.contains(&t.as_str())
                    || accept::PROPOSE_CUES.contains(&t.as_str())
                    || accept::ATTEMPT_CUES.contains(&t.as_str())
                    || accept::TRANSITION_CUES.contains(&t.as_str());
                if !is_cue {
                    return true;
                }
                let class_of_stem = |stem: &str| -> Option<&'static str> {
                    if accept::VERIFY_CUES.contains(&stem) { Some("verify") }
                    else if accept::PROPOSE_CUES.contains(&stem) { Some("propose") }
                    else if accept::ATTEMPT_CUES.contains(&stem) { Some("attempt") }
                    else if accept::TRANSITION_CUES.contains(&stem) { Some("transition") }
                    else { None }
                };
                let compat = accept::VERIFY_CUES.iter().chain(accept::PROPOSE_CUES.iter()).chain(accept::ATTEMPT_CUES.iter()).chain(accept::TRANSITION_CUES.iter())
                    .any(|cue| all_tokens.iter().any(|tok| tok == cue) && class_of_stem(cue).map(|c| accept::class_satisfies(required, c)).unwrap_or(false));
                !compat
            });
            if adjusted.len() < debug.unmatched_terms.len() {
                let total_w: f64 = terms.iter().map(|t| weight_of(t)).sum();
                if total_w > 0.0 {
                    let union_w: f64 = terms.iter()
                        .filter(|t| !adjusted.contains(*t) && passage_texts.iter().any(|(_, tokens)| term_present(t, tokens)) || !adjusted.contains(*t) && accept::VERIFY_CUES.iter().chain(accept::PROPOSE_CUES.iter()).chain(accept::ATTEMPT_CUES.iter()).chain(accept::TRANSITION_CUES.iter()).any(|c| c == t))
                        .map(|t| weight_of(t))
                        .sum();
                    debug.idf_union_coverage = union_w / total_w;
                    debug.unmatched_terms = adjusted;
                }
            }
        }
    }

    let input = accept::DecideInput {
        query,
        terms: &terms,
        subject_terms: &subject_query_terms,
        passages: &selected_full,
        idf_union_coverage: debug.idf_union_coverage,
        union_coverage,
        top_coverage,
        min_idf_union_coverage: cfg.min_idf_union_coverage,
        min_union_coverage: cfg.min_union_coverage,
        min_top_coverage: cfg.min_top_coverage,
        quantity_question: quantity,
        quantity_unit_missing,
        any_numeric_token: any_numeric,
        quantity_binding: cfg.quantity_binding,
        dense_support: passage_texts.iter().any(|(pid, _)| {
            view.candidates.iter().any(|c| c.passage_id == *pid && c.dense_rank.is_some())
        }),
        transition_check: cfg.transition_check || cfg.proposition_check,
        proposition_check: cfg.proposition_check,
        context_chain: cfg.context_chain,
        action_check: cfg.action_check,
        pool_context: &pool_context,
    };
    let trace = accept::decide(&input);
    let abstain = trace.decision != "ok";
    debug.trace = trace;
    if abstain {
        return (empty("insufficient_context"), debug);
    }

    let mut hits = Vec::new();
    for (i, (pid, _)) in passage_texts.iter().enumerate().take(cfg.top_k) {
        let row = view
            .candidates
            .iter()
            .find(|c| &c.passage_id == pid)
            .map(|c| (c.revision.clone(), c.section.clone(), c.text.clone(), c.article_id.clone()));
        if let Some((revision, section, text, article_id)) = row {
            let cand = view.candidates.iter().find(|c| c.passage_id == *pid);
            hits.push(PassageHit {
                rank: i as u32 + 1,
                passage_id: pid.clone(),
                revision,
                article_id,
                section,
                text,
                citation: citation::token_for(pid),
                scope: cand.map(|c| c.scope.clone()).unwrap_or_default(),
                provenance: cand
                    .map(|c| {
                        if c.author.is_empty() {
                            c.source_type.clone()
                        } else if c.source_type.is_empty() {
                            c.author.clone()
                        } else {
                            format!("{} ({})", c.author, c.source_type)
                        }
                    })
                    .unwrap_or_default(),
                effective_from: cand.map(|c| c.effective_from.clone()).unwrap_or_default(),
                effective_until: cand.map(|c| c.effective_until.clone()).unwrap_or_default(),
            });
        }
    }

    // Conflict status only — losers were resolved to a fixed point BEFORE
    // acceptance, so there is no post-acceptance retirement pass at all:
    // nothing the answer ships can be removed after acceptance evaluated it.
    let (conflicted, _loser_revs) = conflicting_revisions(
        &hits.iter().map(|h| h.passage_id.clone()).collect::<Vec<_>>(),
        &view.candidates,
    );

    // Structural invariant: ok can never ship an empty passage list. Loser
    // retirement before acceptance already reselects and re-evaluates, but if
    // every survivor is nevertheless retired — or the pool itself was nothing
    // but losers — the honest answer is insufficient context, not a vacuous
    // ok. This guard is deliberately unreachable in the common path; it is
    // the load-bearing wall for exactly the envelope the review reproduced.
    if hits.is_empty() {
        return (empty("insufficient_context"), debug);
    }

    let margin = if debug.rerank_scores.len() >= 2 {
        Some((debug.rerank_scores[0].1 - debug.rerank_scores[1].1) as f64)
    } else {
        None
    };
    let qa_margin = debug.trace.qa_margin.unwrap_or(0.0) as f64;
    // Confidence calibration levers (dev-tuned): a supported claim needs both
    // strong coverage and a clear extraction margin; anything weaker is
    // honestly uncertain rather than confidently wrong.
    let supported_margin: f64 = std::env::var("GANESH_SUPPORTED_MARGIN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.5);
    let supported_coverage: f64 = std::env::var("GANESH_SUPPORTED_COVERAGE")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(0.9);
    let confidence = if debug.idf_union_coverage >= supported_coverage && qa_margin >= supported_margin {
        "supported"
    } else {
        "uncertain"
    };

    let qa_margin_dbg = debug.trace.qa_margin.unwrap_or(f32::NEG_INFINITY);
    let idf_dbg = debug.idf_union_coverage;
    let dbg_on = std::env::var("GANESH_DEBUG_RESPONSE").ok().as_deref() == Some("1");
    (SearchResponse {
        status: if conflicted { "conflicting_evidence".to_string() } else { "ok".to_string() },
        query: query.to_string(),
        passages: hits,
        confidence: confidence.to_string(),
        top_margin: margin,
        effective_time: crate::types::now_iso(),
        qa_margin: if dbg_on && qa_margin_dbg.is_finite() { Some(qa_margin_dbg as f64) } else { None },
        idf_union_coverage: if dbg_on { Some(idf_dbg) } else { None },
        qa_passages: if dbg_on && !debug.trace.qa_verdicts.is_empty() {
            Some(debug.trace.qa_verdicts.iter().map(|(pid, m, n, bs, span)| serde_json::json!({
                "passage_id": pid, "margin": m, "null_score": n, "span_score": bs, "span": span,
            })).collect())
        } else { None },
    }, debug)
}



/// occurred_at (ISO or ISO-prefixed) inside the temporal window? Open bounds
/// are empty strings; malformed dates never match.
pub(crate) fn temporal_in_window(occ: &str, w: &crate::temporal::TemporalWindow) -> bool {
    let date = occ.get(..10).unwrap_or(occ);
    if date.len() != 10 || date.as_bytes().get(4) != Some(&b'-') {
        return false;
    }
    (w.start.is_empty() || date >= w.start.as_str()) && (w.end.is_empty() || date <= w.end.as_str())
}
