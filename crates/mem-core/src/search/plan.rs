//! Hybrid structural/semantic query planning for conversational retrieval.
//! Structural rules remain deterministic anchors; dense intent centroids only
//! arbitrate queries whose surface grammar is structurally ambiguous. Planning
//! changes recall breadth solely in top_k > 3 mode and is completely inert for
//! the frozen top_k = 3 gates.

use std::sync::{Arc, Mutex, OnceLock};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryIntent {
    Single,
    ListOrCount,
    MultiHop,
    Temporal,
    CurrentState,
    PreferenceInference,
}

impl QueryIntent {
    fn weight(self, weights: &IntentWeights) -> f32 {
        match self {
            QueryIntent::Single => weights.single,
            QueryIntent::ListOrCount => weights.list_or_count,
            QueryIntent::MultiHop => weights.multi_hop,
            QueryIntent::Temporal => weights.temporal,
            QueryIntent::CurrentState => weights.current_state,
            QueryIntent::PreferenceInference => weights.preference_inference,
        }
    }

    fn set_weight(self, weights: &mut IntentWeights, value: f32) {
        match self {
            QueryIntent::Single => weights.single = value,
            QueryIntent::ListOrCount => weights.list_or_count = value,
            QueryIntent::MultiHop => weights.multi_hop = value,
            QueryIntent::Temporal => weights.temporal = value,
            QueryIntent::CurrentState => weights.current_state = value,
            QueryIntent::PreferenceInference => weights.preference_inference = value,
        }
    }
}

/// Soft intent evidence used for auditing and wide-mode routing. Non-Single
/// semantic scores are scaled margins over the Single centroid; the Single
/// score is the reverse margin over the strongest non-Single centroid. A
/// structural anchor raises its own score to 1.0 because an explicit grammar
/// cue is stronger evidence than a dense-prototype margin.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct IntentWeights {
    pub single: f32,
    pub list_or_count: f32,
    pub multi_hop: f32,
    pub temporal: f32,
    pub current_state: f32,
    pub preference_inference: f32,
    pub semantic_used: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct QueryPlan {
    pub intent: QueryIntent,
    pub expanded_recall: bool,
    pub intent_weights: IntentWeights,
}

impl QueryPlan {
    /// Compatibility plan for low-level fetch paths that receive only stemmed
    /// terms and therefore cannot classify the raw query. It is deliberately
    /// narrow; production fetch_phase/search_full/search_debug all pass a real
    /// query plan computed before recall sizing.
    pub fn narrow() -> Self {
        Self {
            intent: QueryIntent::Single,
            expanded_recall: false,
            intent_weights: IntentWeights::default(),
        }
    }
}

fn has_any(lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| lower.contains(n))
}


fn lexical_tokens(query: &str) -> Vec<String> {
    query.to_ascii_lowercase().split(|c: char| !c.is_ascii_alphanumeric()).filter(|t| !t.is_empty()).map(str::to_string).collect()
}

const DUAL_NOUN_VERB_PLURALS: &[&str] = &[
    "works", "plays", "means", "shows", "runs", "calls", "turns", "moves", "starts", "stops",
];

fn pluralish(token: &str) -> bool {
    matches!(token, "people" | "men" | "women" | "children" | "data" | "criteria")
        || (token.len() > 3 && token.ends_with('s') && !token.ends_with("ss") && !token.ends_with("us") && !token.ends_with("is")
            && !matches!(token, "does" | "makes" | "says" | "gives" | "takes" | "gets" | "goes" | "uses" | "sees" | "likes" | "loves" | "wants" | "needs" | "feels" | "thinks" | "knows" | "looks" | "seems" | "comes" | "keeps" | "holds" | "lives" | "owns" | "prefers" | "enjoys" | "happens" | "becomes" | "belongs" | "reminds" | "stands" | "symbolizes" | "represents" | "describes" | "helps" | "brings" | "tells" | "asks" | "tries" | "leaves" | "stays"))
}

fn auxiliary(token: &str) -> bool {
    matches!(token, "does" | "did" | "do" | "is" | "was" | "were" | "are" | "has" | "have" | "had" | "will" | "would" | "can" | "could" | "should" | "might" | "may")
}

fn structural_list_or_count(query: &str, lower: &str) -> bool {
    if has_any(lower, &[
        "how many", "in what ways", "list all", "list every", "all of the", "what kinds", "which kinds",
        "tell me everything", "everything she", "everything he", "everything they",
    ]) {
        return true;
    }
    let toks = lexical_tokens(query);
    let multi_quantifier = toks.windows(2).any(|w| {
        (w[0] == "the" && matches!(w[1].as_str(), "two" | "three" | "four" | "five" | "six" | "seven" | "eight" | "nine" | "ten"))
            || w[0] == "both"
            || (w[0] == "all" && w[1] == "the")
    }) || toks.first().is_some_and(|t| t == "list") || toks.iter().any(|t| t == "every");
    if multi_quantifier {
        return true;
    }
    // Present-perfect aggregation: "where has X camped" / "what has X painted".
    if toks.len() >= 4 && matches!(toks[0].as_str(), "where" | "what") && matches!(toks[1].as_str(), "has" | "have") {
        return true;
    }
    // wh-word followed by zero to two modifiers and then a plural noun. This is
    // deliberately grammatical rather than benchmark vocabulary-specific.
    for (i, tok) in toks.iter().enumerate() {
        if !matches!(tok.as_str(), "what" | "which") || i > 2 {
            continue;
        }
        if toks.get(i + 1).is_some_and(|t| t == "kinds") && toks.get(i + 2).is_some_and(|t| t == "of") {
            return true;
        }
        let plural_copula = toks.get(i + 1).is_some_and(|t| matches!(t.as_str(), "are" | "were"));
        let scan_start = if plural_copula { i + 2 } else { i + 1 };
        for (j, tok) in toks.iter().enumerate().skip(scan_start).take(3) {
            if auxiliary(tok) {
                break;
            }
            let dual_allowed = plural_copula
                || toks.get(j + 1).is_some_and(|t| matches!(t.as_str(), "did" | "does" | "has" | "have" | "had" | "do" | "can" | "could" | "would" | "will" | "should" | "are" | "were"));
            if pluralish(tok) && (!DUAL_NOUN_VERB_PLURALS.contains(&tok.as_str()) || dual_allowed) {
                return true;
            }
        }
    }
    false
}

/// Explicit enumeration cues for evidence requirements — the same grammar
/// as `structural_list_or_count` EXCEPT the bare-`both` quantifier window:
/// "both Alice and Bob" without a list/plural/all/every/how-many cue is a
/// comparison (multi-hop), not an enumeration. Orthogonal to intent routing:
/// a preference or multi-hop question can still enumerate.
fn structural_enumeration(query: &str, lower: &str) -> bool {
    if has_any(lower, &[
        "how many", "in what ways", "list all", "list every", "all of the", "what kinds", "which kinds",
        "tell me everything", "everything she", "everything he", "everything they",
    ]) {
        return true;
    }
    let toks = lexical_tokens(query);
    let multi_quantifier = toks.windows(2).any(|w| {
        (w[0] == "the" && matches!(w[1].as_str(), "two" | "three" | "four" | "five" | "six" | "seven" | "eight" | "nine" | "ten"))
            || (w[0] == "all" && w[1] == "the")
    }) || toks.first().is_some_and(|t| t == "list") || toks.iter().any(|t| t == "every");
    if multi_quantifier {
        return true;
    }
    // R3+S6 polite & imperative enumeration: "enumerate" anywhere, or
    // "list" in an imperative/polite frame — leading position, directly
    // before "of" ("Give me a list of"), or followed by an object and
    // preceded (within up to two intervening -ly adverbs / softeners) by a
    // polite/modal/imperative cue ("Please briefly list", "Could you
    // quickly list", "I'd like you to list"). Universal quantifiers: "all
    // of" anywhere, "all" directly after an imperative display verb, or
    // "all" with a plural noun close behind. The negative space stays
    // exact: the noun "list" in "Where did Alice leave the shopping list?"
    // or "Did Alice finish the grocery list?" fires nothing.
    if toks.iter().any(|t| t == "enumerate") {
        return true;
    }
    const LIST_CUES: &[&str] = &["please", "kindly", "you", "to", "can", "could", "would", "will", "me", "just", "also", "and"];
    // Softeners that may intervene between cue and verb. please/kindly are
    // deliberately NOT here: they are cues themselves, so the backward scan
    // must stop on them and let the cue check fire — skipping them would
    // consume the very cue it is looking for.
    const SKIPPABLE: &[&str] = &["just", "also"];
    for (i, tok) in toks.iter().enumerate() {
        if tok != "list" {
            continue;
        }
        let of_frame = toks.get(i + 1).is_some_and(|t| t == "of");
        if of_frame {
            return true;
        }
        if i + 1 >= toks.len() {
            continue;
        }
        // Scan backwards skipping up to 2 softeners/-ly adverbs; a cue in
        // the imperative frame makes this an enumeration request.
        let mut j = i;
        let mut skipped = 0;
        while j > 0 && skipped < 2 {
            let prev = &toks[j - 1];
            // T6: the cue check comes FIRST — "kindly" ends in `ly` and
            // "just" is a softener, so testing the skip conditions before
            // the cue would consume the very cue the scan is looking for.
            if LIST_CUES.contains(&prev.as_str()) {
                return true;
            }
            if SKIPPABLE.contains(&prev.as_str()) || prev.ends_with("ly") {
                j -= 1;
                skipped += 1;
            } else {
                break;
            }
        }
        if j > 0 && LIST_CUES.contains(&toks[j - 1].as_str()) {
            return true;
        }
    }
    // Universal-quantifier enumeration frames.
    const DISPLAY_VERBS: &[&str] = &["show", "name", "give", "tell", "find", "get", "fetch", "display", "print", "return", "provide"];
    for (i, tok) in toks.iter().enumerate() {
        if tok == "all" && toks.get(i + 1).is_some_and(|t| t == "of") {
            return true;
        }
        if tok != "all" {
            continue;
        }
        if i > 0 && DISPLAY_VERBS.contains(&toks[i - 1].as_str()) {
            return true;
        }
        // "all" followed within 4 tokens (before any auxiliary) by a plural noun.
        for (j, t) in toks.iter().enumerate().skip(i + 1).take(4) {
            if auxiliary(t) {
                break;
            }
            if pluralish(t) && j - i <= 4 {
                return true;
            }
        }
    }
    // Present-perfect aggregation: "where has X camped" / "what has X painted".
    if toks.len() >= 4 && matches!(toks[0].as_str(), "where" | "what") && matches!(toks[1].as_str(), "has" | "have") {
        return true;
    }
    for (i, tok) in toks.iter().enumerate() {
        if !matches!(tok.as_str(), "what" | "which") || i > 2 {
            continue;
        }
        if toks.get(i + 1).is_some_and(|t| t == "kinds") && toks.get(i + 2).is_some_and(|t| t == "of") {
            return true;
        }
        let plural_copula = toks.get(i + 1).is_some_and(|t| matches!(t.as_str(), "are" | "were"));
        let scan_start = if plural_copula { i + 2 } else { i + 1 };
        for (j, tok) in toks.iter().enumerate().skip(scan_start).take(5) {
            if auxiliary(tok) {
                break;
            }
            let dual_allowed = plural_copula
                || toks.get(j + 1).is_some_and(|t| matches!(t.as_str(), "did" | "does" | "has" | "have" | "had" | "do" | "can" | "could" | "would" | "will" | "should" | "are" | "were"));
            if pluralish(tok) && (!DUAL_NOUN_VERB_PLURALS.contains(&tok.as_str()) || dual_allowed) {
                return true;
            }
        }
    }
    false
}

fn structural_preference_inference(query: &str, lower: &str) -> bool {
    if has_any(lower, &[
        "favorite", "favourite", "prefer", "preference", "personality", "political leaning",
        "political values", "values", "what kind of", "what kinds of",
        "recommend", "recommendation", "suggest", "suggestion", "tailored to my",
        "my current setup", "might find interesting",
    ]) {
        return true;
    }
    let modal = has_any(lower, &["would", "might", "could"]);
    let comparative_idiom = has_any(lower, &[
        "look like", "looks like", "looked like", "sound like", "sounds like", "sounded like",
        "seem like", "seems like", "seemed like", "taste like", "tastes like", "tasted like",
        "smell like", "smells like", "smelled like", "feel like", "feels like", "felt like",
    ]);
    let toks = lexical_tokens(query);
    let like_token = toks.iter().any(|t| t == "like");
    if modal && !comparative_idiom && (like_token || has_any(lower, &[
        " likely", " enjoy", " want", " pursue", " prefer", " get into", " be into", " interested in",
    ])) {
        return true;
    }
    // Direct preference questions ("what does X like/enjoy?") are profile
    // questions even without a hypothetical modal. The look-like comparative
    // idiom is explicitly excluded because it asks for resemblance, not taste.
    if let Some(last) = toks.last() {
        if matches!(last.as_str(), "like" | "enjoy" | "love" | "prefer")
            && toks.iter().any(|t| matches!(t.as_str(), "do" | "does" | "did"))
            && !toks.iter().any(|t| matches!(t.as_str(), "look" | "looks" | "looked" | "sound" | "sounds" | "sounded" | "seem" | "seems" | "seemed" | "taste" | "tastes" | "tasted" | "smell" | "smells" | "smelled" | "feel" | "feels" | "felt"))
        {
            return true;
        }
    }
    false
}

fn structural_multihop(lower: &str) -> bool {
    has_any(lower, &[" both ", " in common", "compare", "compared to", "same as", "difference between"])
}

fn structural_temporal(lower: &str) -> bool {
    has_any(lower, &["yesterday", "last week", "last month", "last year", " ago", "before ", "after ", "since "])
}

/// Broader temporal-requirement detection for evidence certification (S4):
/// everything `structural_temporal` catches PLUS temporal cues the exact
/// resolver may not know — the obligation must still surface (unresolved)
/// rather than silently dropping to Complete. Routing NEVER uses this;
/// only `evidence_requirements` does.
fn structural_temporal_requirement(query: &str, lower: &str) -> bool {
    if structural_temporal(lower) {
        return true;
    }
    if has_any(lower, &[
        "last weekend", "this weekend", "last quarter", "last night", "earlier this ", "until ", "recently", "today", "tomorrow",
    ]) {
        return true;
    }
    // "between ..." paired with temporal/date/month tokens is a temporal
    // range requirement even when the exact resolver cannot parse it.
    if lower.contains("between ") {
        let month_hit = MONTH_NAME_TOKENS.iter().any(|m| lower.contains(m));
        let date_hit = lower.chars().any(|c| c.is_ascii_digit())
            || has_any(lower, &["yesterday", "today", "week", "month", "year", "day", " ago"]);
        if month_hit || date_hit {
            return true;
        }
    }
    // T5: invalid calendar dates veto the exact parse entirely — the
    // obligation must surface as `temporal_window = Unknown`, never silently
    // dropping to Complete.
    if crate::temporal::has_invalid_calendar_date(lower) {
        return true;
    }
    // T5: explicit-date shapes (ISO `YYYY-MM-DD` or month+day expressions)
    // and range frames built on them are temporal requirements even without
    // cue words — including inverted ranges the strict resolver rejects.
    if iso_date_shape_present(lower) || month_day_shape_present(lower) {
        return true;
    }
    let _ = query;
    false
}

/// T5: any `\d{4}-\d{2}-\d{2}`-shaped token — valid or not.
fn iso_date_shape_present(lower: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i + 10 <= bytes.len() {
        if bytes[i].is_ascii_digit() {
            if let Some(cand) = lower.get(i..i + 10) {
                let b = cand.as_bytes();
                if b.len() == 10
                    && b[4] == b'-' && b[7] == b'-'
                    && cand.chars().enumerate().all(|(k, c)| if k == 4 || k == 7 { c == '-' } else { c.is_ascii_digit() })
                {
                    return true;
                }
            }
        }
        i += lower.get(i..).and_then(|t| t.chars().next()).map_or(1, |c| c.len_utf8());
    }
    false
}

/// T5: any month name immediately followed by a 1–2 digit day — valid or not.
fn month_day_shape_present(lower: &str) -> bool {
    for name in MONTH_NAME_TOKENS.iter().filter(|m| !m.contains(' ')) {
        let mut scan = 0usize;
        while scan < lower.len() {
            let Some(rel) = lower.get(scan..).and_then(|t| t.find(&format!("{name} "))) else { break };
            let pos = scan + rel;
            let before_ok = pos == 0 || lower.as_bytes().get(pos - 1).is_some_and(|b| !b.is_ascii_alphanumeric());
            if before_ok {
                if let Some(tail) = lower.get(pos + name.len() + 1..) {
                    let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if !digits.is_empty() && digits.len() <= 2 {
                        return true;
                    }
                }
            }
            scan = lower.get(pos..).and_then(|t| t.chars().next()).map_or(lower.len(), |c| pos + c.len_utf8());
        }
    }
    false
}

/// Month name tokens for temporal-requirement detection.
const MONTH_NAME_TOKENS: &[&str] = &[
    "january", "february", "march", "april", "may", "june",
    "july", "august", "september", "october", "november", "december",
    "jan ", "feb ", "mar ", "apr ", "jun ", "jul ", "aug ", "sep ", "sept ", "oct ", "nov ", "dec ",
];

fn structural_current_state(query: &str, lower: &str) -> bool {
    // "status" is a genuine state-of-affairs noun: asking for the status of a
    // relationship, job or project is asking for its current state even when
    // no explicit time marker is present.
    let status_state = lexical_tokens(query).iter().any(|t| t == "status" || t == "statuses");
    status_state || has_any(lower, &["current", "currently", " now", "latest", "still ", "most recent", "these days", "nowadays", "at present"])
}

fn structural_intent(query: &str) -> QueryIntent {
    let l = query.to_ascii_lowercase();
    let list = structural_list_or_count(query, &l);
    let multihop = structural_multihop(&l);
    let temporal = structural_temporal(&l);
    let current = structural_current_state(query, &l);
    let preference = structural_preference_inference(query, &l);
    if multihop {
        QueryIntent::MultiHop
    } else if preference {
        QueryIntent::PreferenceInference
    } else if list {
        QueryIntent::ListOrCount
    } else if temporal {
        QueryIntent::Temporal
    } else if current {
        QueryIntent::CurrentState
    } else {
        QueryIntent::Single
    }
}

/// Orthogonal evidence requirements of a query — independent of which
/// single intent the router picked. A question can enumerate AND multi-hop
/// AND be temporal at once; the router collapses to one intent for ranking,
/// but evidence obligations must never drop the secondary signals.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EvidenceRequirements {
    pub enumeration: bool,
    pub multi_hop: bool,
    pub temporal: bool,
    pub current_state: bool,
    pub preference_inference: bool,
    pub multipart: bool,
}

/// Compute the orthogonal evidence requirements of a query: each signal is
/// the routed intent OR the structural cue, so secondary intents are never
/// dropped. Purely lexical/structural — deterministic, zero model calls.
pub fn evidence_requirements(query: &str, plan: &QueryPlan) -> EvidenceRequirements {
    let lower = query.to_ascii_lowercase();
    // A polar event question ("Did Alice finish the grocery list?") is a
    // yes/no question about whether something happened — never an
    // open-world enumeration request, no matter what the similarity router
    // makes of a bare noun like "list". The suppression is scoped to the
    // routing-derived requirement only: structural detection is precise by
    // construction and its cues (an imperative/polite "list" frame, a
    // universal quantifier) never open with do/does/did anyway.
    let polar_event_question = lower.starts_with("do ") || lower.starts_with("does ") || lower.starts_with("did ");
    EvidenceRequirements {
        enumeration: (plan.intent == QueryIntent::ListOrCount && !polar_event_question) || structural_enumeration(query, &lower),
        multi_hop: plan.intent == QueryIntent::MultiHop || structural_multihop(&lower),
        temporal: plan.intent == QueryIntent::Temporal || structural_temporal_requirement(query, &lower),
        current_state: plan.intent == QueryIntent::CurrentState || structural_current_state(query, &lower),
        preference_inference: plan.intent == QueryIntent::PreferenceInference || structural_preference_inference(query, &lower),
        multipart: crate::search::multipart::detect(query).is_some_and(|mp| mp.clauses.len() >= 2),
    }
}

const INTENTS: [QueryIntent; 6] = [
    QueryIntent::Single,
    QueryIntent::ListOrCount,
    QueryIntent::MultiHop,
    QueryIntent::Temporal,
    QueryIntent::CurrentState,
    QueryIntent::PreferenceInference,
];

/// Domain-neutral semantic prototypes. They intentionally contain no dataset
/// names, people, hobbies, locations, or benchmark-specific vocabulary: the
/// bank models query shape and epistemic intent, not evaluation answers.
const INTENT_EXEMPLARS: [[&str; 5]; 6] = [
    [
        "What is the capital of the country?",
        "Who wrote this book?",
        "What color is the car?",
        "Where did she leave the keys?",
        "What did the report say?",
    ],
    [
        "What kinds of activities has she tried?",
        "How many places did they visit?",
        "List all the projects he worked on.",
        "Which items did they mention?",
        "Tell me everything she has created.",
    ],
    [
        "What do these two people have in common?",
        "How are the two events connected?",
        "Compare their careers and achievements.",
        "What is the relationship between the author and the composer?",
        "Which interest do both friends share?",
    ],
    [
        "What did I have for lunch following my workout?",
        "What happened before the journey began?",
        "What did we talk about last week?",
        "What has changed since last month?",
        "What did she do earlier that morning?",
    ],
    [
        "Where am I living at present?",
        "What is my current occupation?",
        "Where is he staying nowadays?",
        "What is her most recent project?",
        "Which team does she play for currently?",
    ],
    [
        "Would she probably enjoy orchestral music?",
        "Could he develop an interest in improvisational music?",
        "What kind of books would she like?",
        "Which hobbies are his favorites?",
        "Does she prefer calm or adventurous activities?",
    ],
];

/// The domain-neutral intent prototype bank, exposed for the offline
/// `mem-bench model-probe` calibration tool — measuring per-model prototype
/// separation requires the exact exemplar texts the router uses.
pub fn intent_exemplars() -> &'static [[&'static str; 5]; 6] {
    &INTENT_EXEMPLARS
}

/// The router's intent ordering, parallel to `intent_exemplars()` rows.
pub fn intent_order() -> &'static [QueryIntent; 6] {
    &INTENTS
}

struct IntentCentroids {
    dim: usize,
    vectors: [Vec<f32>; 6],
}

static CENTROIDS: OnceLock<Mutex<std::collections::HashMap<String, Arc<IntentCentroids>>>> = OnceLock::new();

fn normalized_mean(vectors: &[Vec<f32>]) -> Option<Vec<f32>> {
    let dim = vectors.first()?.len();
    if dim == 0 || vectors.iter().any(|v| v.len() != dim) {
        return None;
    }
    let mut out = vec![0.0f32; dim];
    for v in vectors {
        for (o, x) in out.iter_mut().zip(v.iter()) {
            *o += *x / vectors.len() as f32;
        }
    }
    let norm = out.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm <= f32::EPSILON {
        return None;
    }
    for x in &mut out {
        *x /= norm;
    }
    Some(out)
}

fn compute_centroids() -> Option<IntentCentroids> {
    let mut texts = Vec::with_capacity(30);
    for exemplars in &INTENT_EXEMPLARS {
        texts.extend(exemplars.iter().map(|s| s.to_string()));
    }
    // INTENT EXEMPLARS ARE QUERIES: they must embed in query space. For
    // asymmetric models (query_prefix != doc_prefix) embedding them as
    // documents would compare query vectors against document-space
    // centroids — a systematic routing error. Bit-identical when both
    // prefixes are empty (the legacy bge-small configuration).
    let embedded = crate::embed::embed_query_batch(&texts)?;
    if embedded.len() != texts.len() {
        return None;
    }
    let mut grouped: Vec<Vec<Vec<f32>>> = vec![Vec::new(); 6];
    for (idx, vector) in embedded.into_iter().enumerate() {
        grouped[idx / 5].push(vector);
    }
    let mut vectors: Vec<Vec<f32>> = Vec::with_capacity(6);
    for group in &grouped {
        vectors.push(normalized_mean(group)?);
    }
    let dim = vectors.first()?.len();
    let vectors: [Vec<f32>; 6] = vectors.try_into().ok()?;
    Some(IntentCentroids { dim, vectors })
}

fn centroids_for(dim: usize) -> Option<Arc<IntentCentroids>> {
    // Static caching is safe only for the process-local model whose identity
    // is a bundle hash. Test/remote overrides are allowed to share or change
    // identity strings out from under that assumption, so the override path
    // deliberately recomputes rather than risking a stale foreign centroid.
    let override_active = crate::models::embedder_override().is_some();
    let key = crate::embed::model_hash();
    if !override_active {
        let cache = CENTROIDS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        if let Some(hit) = cache.lock().ok()?.get(&key) {
            if hit.dim == dim {
                return Some(Arc::clone(hit));
            }
        }
    }
    let computed = Arc::new(compute_centroids()?);
    if computed.dim != dim {
        return None;
    }
    if !override_active {
        let cache = CENTROIDS.get_or_init(|| Mutex::new(std::collections::HashMap::new()));
        cache.lock().ok()?.insert(key, Arc::clone(&computed));
    }
    Some(computed)
}

// Measured margins of bge-small intent prototypes are small even when their
// ordering is unambiguous; the default calibration margin scale 0.05 (now
// carried by EmbedderCalibration::default) maps a clear 2.25-point cosine
// margin to the routing threshold 0.45 without letting sub-noise ties
// dominate. This is a soft routing weight, not a probability calibration.
const SEMANTIC_ACTIVATION_WEIGHT: f32 = 0.45;
// Runner-up separation required for semantic-only routing (default 0.01, now
// carried by EmbedderCalibration::default). Prototype families are
// deliberately close in embedding space (all six are questions), so a winner
// barely ahead of another non-Single family is treated as topical similarity
// noise rather than an intent signal.

struct SemanticScorecard {
    weights: IntentWeights,
    best_non_single: QueryIntent,
    best_margin: f32,
    best_separation: f32,
}

/// Pure scorecard arithmetic over precomputed cosine similarities, factored
/// out of the embedding-dependent driver so the calibration wiring is
/// unit-testable without ONNX weights. `margin_scale` replaces the frozen
/// SEMANTIC_MARGIN_SCALE constant 1:1 — with the default calibration
/// (0.05, same f32 bit pattern) the arithmetic is bit-identical.
fn scorecard_from_sims(sims: &[f32], margin_scale: f32) -> SemanticScorecard {
    let mut out = IntentWeights::default();
    let single_sim = sims[0];
    let mut best_non_single_sim = f32::MIN;
    let mut runner_up_sim = f32::MIN;
    let mut best_non_single = QueryIntent::Single;
    for (idx, intent) in INTENTS.iter().enumerate() {
        if *intent == QueryIntent::Single {
            continue;
        }
        if sims[idx] > best_non_single_sim {
            runner_up_sim = best_non_single_sim;
            best_non_single_sim = sims[idx];
            best_non_single = *intent;
        } else {
            runner_up_sim = runner_up_sim.max(sims[idx]);
        }
        let margin = ((sims[idx] - single_sim) / margin_scale).clamp(0.0, 1.0);
        intent.set_weight(&mut out, margin);
    }
    out.single = ((single_sim - best_non_single_sim) / margin_scale).clamp(0.0, 1.0);
    out.semantic_used = true;
    SemanticScorecard {
        weights: out,
        best_non_single,
        best_margin: best_non_single_sim - single_sim,
        best_separation: best_non_single_sim - runner_up_sim,
    }
}

fn semantic_scorecard(qvec: &[f32]) -> SemanticScorecard {
    let empty = SemanticScorecard {
        weights: IntentWeights::default(),
        best_non_single: QueryIntent::Single,
        best_margin: 0.0,
        best_separation: 0.0,
    };
    let Some(centroids) = centroids_for(qvec.len()) else {
        return empty;
    };
    if centroids.dim != qvec.len() {
        return empty;
    }
    let sims: Vec<f32> = centroids.vectors.iter().map(|c| crate::embed::dot(qvec, c)).collect();
    // Intent-routing calibration follows the active embedder manifest; the
    // default calibration constants are the exact frozen values, so an
    // absent mem_model.json is bit-identical to the constant-driven path.
    scorecard_from_sims(&sims, crate::embed::active_calibration().intent_margin_scale)
}

/// Plan with an optional already-computed query embedding. The embedding is
/// consumed only for cosine comparisons against cached exemplar centroids; no
/// additional per-query ONNX invocation is made here.
pub fn plan_query_with_embedding(query: &str, top_k: usize, qvec: Option<&[f32]>) -> QueryPlan {
    let structural = structural_intent(query);
    let scorecard = qvec.map(semantic_scorecard);
    let mut weights = scorecard.as_ref().map(|s| s.weights).unwrap_or_default();
    let mut intent = structural;
    if structural != QueryIntent::Single {
        structural.set_weight(&mut weights, 1.0);
    } else if let Some(card) = scorecard.as_ref().filter(|s| s.weights.semantic_used) {
        let best_weight = card.best_non_single.weight(&weights);
        if best_weight >= SEMANTIC_ACTIVATION_WEIGHT
            && card.best_margin > 0.0
            && card.best_separation >= crate::embed::active_calibration().intent_min_separation
        {
            intent = card.best_non_single;
        }
    }
    QueryPlan {
        intent,
        expanded_recall: top_k > 3 && matches!(intent, QueryIntent::ListOrCount | QueryIntent::MultiHop | QueryIntent::PreferenceInference),
        intent_weights: weights,
    }
}

/// Structural-only compatibility wrapper. Production retrieval uses
/// [`plan_query_with_embedding`] with the query vector it already computed for
/// dense recall, so parity never requires a second query embedding.
pub fn plan_query(query: &str, top_k: usize) -> QueryPlan {
    plan_query_with_embedding(query, top_k, None)
}

/// Whether a wide Mode-2 reader read should attach the aggregated entity
/// profile. Profile aggregation pays off for list/count, comparison,
/// preference-inference and current-state questions, whose answers are
/// distributed across sessions; for narrow single-fact or temporal lookups
/// the profile is pure context dilution (the answer is one concrete passage
/// detail) and is therefore withheld.
pub fn should_attach_entity_profile(query: &str) -> bool {
    matches!(
        plan_query(query, 3).intent,
        QueryIntent::ListOrCount | QueryIntent::MultiHop | QueryIntent::PreferenceInference | QueryIntent::CurrentState
    )
}

/// Deliberately returns 2: c6b8523 restored this after 1 dropped LoCoMo
/// r10 from 238/304 to 232/304 (cat1 17→14, cat4 106→103).
/// `MEM_MAX_PER_REV` remains the explicit override.
pub fn planned_max_per_rev(_query: &str, _top_k: usize) -> usize {
    if let Ok(v) = mem_brand::env_var("MAX_PER_REV") {
        if let Ok(n) = v.parse::<usize>() {
            return n.max(1);
        }
    }
    2
}

pub fn planned_candidate_limit_with_plan(plan: &QueryPlan, configured: usize) -> usize {
    if plan.expanded_recall { configured.max(64) } else { configured }
}

pub fn planned_candidate_limit(query: &str, top_k: usize, configured: usize) -> usize {
    planned_candidate_limit_with_plan(&plan_query(query, top_k), configured)
}

pub fn planned_top_k(query: &str, top_k: usize) -> usize {
    if top_k > 3 && plan_query(query, top_k).expanded_recall { top_k.max(16) } else { top_k }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_structural_intents() {
        assert_eq!(plan_query("What activities did Alice do?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("Which cities has Jon visited?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("How many items did she buy?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What do both Alice and Jon enjoy?", 10).intent, QueryIntent::MultiHop);
        assert_eq!(plan_query("What do Alice and Jon have in common?", 10).intent, QueryIntent::MultiHop);
        assert_eq!(plan_query("What did I do last week?", 10).intent, QueryIntent::Temporal);
        assert_eq!(plan_query("What is my current job?", 10).intent, QueryIntent::CurrentState);
        assert_eq!(plan_query("Where does Alice live?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("What LGBTQ+ events did Melanie attend?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What personality traits does she value?", 10).intent, QueryIntent::PreferenceInference);
        assert_eq!(plan_query("Can you recommend video editing resources?", 10).intent, QueryIntent::PreferenceInference);
        assert_eq!(plan_query("Where has Melanie camped?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What has Melanie painted?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What was the page count of the two novels?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What are the benefits?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("Which are the options?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What are some good restaurants?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What works did Mozart compose?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What plays did she see?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What means did they use?", 10).intent, QueryIntent::ListOrCount);
        assert_eq!(plan_query("What does Alice like?", 10).intent, QueryIntent::PreferenceInference);
        assert_eq!(plan_query("What makes Jon a good mentor?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("What does Melanie's necklace symbolize?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("What color is the car?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("When did she paint the sunrise?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("Could she look like her sister?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("What does the soup taste like?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("Would they look alike?", 10).intent, QueryIntent::Single);
        assert_eq!(plan_query("Would she likely enjoy a quiet concert?", 10).intent, QueryIntent::PreferenceInference);
        assert_eq!(plan_query("Could she get into improvised music?", 10).intent, QueryIntent::PreferenceInference);
        assert_eq!(plan_query("Where is he living these days?", 10).intent, QueryIntent::CurrentState);
        assert_eq!(plan_query("Tell me everything she's painted", 10).intent, QueryIntent::ListOrCount);
    }

    #[test]
    fn expansion_is_inert_for_frozen_topk3() {
        assert!(!plan_query("Which cities has Jon visited?", 3).expanded_recall);
        assert!(!plan_query("What does Alice like?", 3).expanded_recall);
        assert!(!plan_query("Can you recommend video editing resources?", 3).expanded_recall);
        assert_eq!(planned_candidate_limit("Which cities has Jon visited?", 3, 32), 32);
        assert_eq!(planned_candidate_limit("What does Alice like?", 3, 32), 32);
        assert_eq!(planned_max_per_rev("Which cities has Jon visited?", 3), 2);
        assert!(plan_query("Which cities has Jon visited?", 10).expanded_recall);
        assert!(plan_query("What does Alice like?", 10).expanded_recall);
        assert_eq!(planned_candidate_limit("Which cities has Jon visited?", 10, 32), 64);
        assert_eq!(planned_candidate_limit("What does Alice like?", 10, 32), 64);
        assert_eq!(planned_max_per_rev("Which cities has Jon visited?", 10), 2);
    }

    #[test]
    fn structural_only_plans_have_no_semantic_bit() {
        let plan = plan_query("What is my current job?", 10);
        assert_eq!(plan.intent, QueryIntent::CurrentState);
        assert!(!plan.intent_weights.semantic_used);
        assert_eq!(plan.intent_weights.current_state, 1.0);
    }

    #[test]
    fn evidence_requirements_are_orthogonal_to_primary_intent() {
        // Secondary intents never get dropped: enumeration fires alongside
        // multi-hop, temporal alongside enumeration, preference alongside
        // enumeration.
        let req = evidence_requirements("List hobbies both Alice and Bob enjoy", &plan_query("List hobbies both Alice and Bob enjoy", 10));
        assert!(req.multi_hop && req.enumeration, "both at once: {req:?}");
        let req = evidence_requirements("List all the favorite restaurants Alice and Bob visited last year", &plan_query("List all the favorite restaurants Alice and Bob visited last year", 10));
        assert!(req.enumeration && req.temporal, "enumeration + temporal: {req:?}");
        let req = evidence_requirements("What are Alice's favorite hobbies?", &plan_query("What are Alice's favorite hobbies?", 10));
        assert!(req.enumeration && req.preference_inference, "preference + enumeration: {req:?}");
        let req = evidence_requirements("List the favorite hobbies of Alice", &plan_query("List the favorite hobbies of Alice", 10));
        assert!(req.enumeration, "leading list enumerates: {req:?}");
        let req = evidence_requirements("List Alice hobbies", &plan_query("List Alice hobbies", 10));
        assert!(req.enumeration, "{req:?}");
        let req = evidence_requirements("What are Alice's hobbies?", &plan_query("What are Alice's hobbies?", 10));
        assert!(req.enumeration, "wh + plural noun enumerates: {req:?}");
    }

    #[test]
    fn polite_and_imperative_enumeration_cues() {
        for positive in [
            "Please list Alice's favorite hobbies",
            "Could you list Alice's hobbies?",
            "Can you please list all hobbies of Alice?",
            "Give me a list of Alice's favorite hobbies",
            "Please enumerate Alice's hobbies",
            "I'd like you to list Alice's hobbies",
            "List Alice's hobbies",
        ] {
            let req = evidence_requirements(positive, &plan_query(positive, 10));
            assert!(req.enumeration, "expected enumeration for {positive:?}");
        }
        // Negative space: the bare noun "list" without a polite/modal/
        // imperative cue or an of-frame is never an enumeration cue. ("Did
        // you list ...?" DOES fire the "you" cue by design — a conservative
        // advisory-only false positive the spec accepts for recall.)
        for negative in [
            "Where did Alice leave the shopping list?",
            "What is the list price of the violin?",
        ] {
            let req = evidence_requirements(negative, &plan_query(negative, 10));
            assert!(!req.enumeration, "no enumeration for {negative:?}: {req:?}");
        }
        // Routing is untouched: structural_intent never sees these cues.
        assert_eq!(plan_query("Please list Alice's favorite hobbies", 10).intent, structural_intent("Please list Alice's favorite hobbies"));
    }

    #[test]
    fn grammatical_enumeration_frames() {
        for positive in [
            "Show all of Alice's favorite hobbies",
            "Name all Alice's favorite hobbies",
            "Please briefly list Alice's favorite hobbies",
            "Could you quickly list Alice's hobbies?",
            "Tell me all the recipes Alice knows",
        ] {
            let req = evidence_requirements(positive, &plan_query(positive, 10));
            assert!(req.enumeration, "expected enumeration for {positive:?}");
        }
        for negative in [
            "Where did Alice leave the shopping list?",
            "Did Alice finish the grocery list?",
            "Where is Alice's reading list stored?",
        ] {
            let req = evidence_requirements(negative, &plan_query(negative, 10));
            assert!(!req.enumeration, "no enumeration for {negative:?}: {req:?}");
        }
        // Even when the similarity router mistakes a polar event question
        // for ListOrCount (a bare noun like "list" is embedding-adjacent to
        // the enumeration exemplars), the yes/no grammatical frame can never
        // be an open-world enumeration request.
        let mut polar_plan = plan_query("Did Alice finish the grocery list?", 10);
        polar_plan.intent = QueryIntent::ListOrCount;
        let req = evidence_requirements("Did Alice finish the grocery list?", &polar_plan);
        assert!(!req.enumeration, "polar event question never enumerates even under a ListOrCount routing: {req:?}");
        // Control: a genuine enumeration request routed ListOrCount keeps
        // the requirement.
        let mut list_plan = plan_query("Which items did they mention?", 10);
        list_plan.intent = QueryIntent::ListOrCount;
        assert!(evidence_requirements("Which items did they mention?", &list_plan).enumeration);
    }

    #[test]
    fn t6_cue_scan_checks_cues_before_softeners() {
        // "kindly" ends in `ly` and "just" is a softener — either would be
        // consumed by the skip logic unless the cue check fires first.
        for positive in [
            "Kindly list Alice's favorite hobbies",
            "Just list Alice's favorite hobbies",
            "Please briefly list Alice's favorite hobbies",
        ] {
            let req = evidence_requirements(positive, &plan_query(positive, 10));
            assert!(req.enumeration, "T6 enumeration for {positive:?}: {req:?}");
        }
        for negative in [
            "Where did Alice leave the shopping list?",
            "Where is Alice's monthly list stored?",
        ] {
            let req = evidence_requirements(negative, &plan_query(negative, 10));
            assert!(!req.enumeration, "T6 no enumeration for {negative:?}: {req:?}");
        }
    }

    #[test]
    fn bare_both_is_comparison_not_enumeration() {
        // "both" without a list/plural/all/every/how-many cue is a
        // comparison/multi-hop shape — never an enumeration requirement.
        let req = evidence_requirements("What do both Alice and Bob enjoy?", &plan_query("What do both Alice and Bob enjoy?", 10));
        assert!(req.multi_hop, "{req:?}");
        assert!(!req.enumeration, "bare both never enumerates: {req:?}");
        // A plain single-intent question carries no secondary requirements.
        let req = evidence_requirements("Where does Alice live?", &plan_query("Where does Alice live?", 10));
        assert_eq!(req, EvidenceRequirements { enumeration: false, multi_hop: false, temporal: false, current_state: false, preference_inference: false, multipart: false });
    }

    #[test]
    fn entity_profile_gate_attaches_only_for_aggregate_intents() {
        for positive in [
            "What activities does Melanie partake in?",
            "Can you suggest some accessories that would complement my current photography setup?",
            "What is Caroline's relationship status?",
            "How many doctor's appointments did I go to in March?",
            "What have Caroline and Melanie both painted?",
        ] {
            assert!(should_attach_entity_profile(positive), "expected attach for {positive:?}");
        }
        for negative in [
            "What did the posters at the poetry reading say?",
            "When did Caroline go to a pride parade during the summer?",
            "How is Jon's store doing?",
            "What did Gina find for her clothing store on 1 February, 2023?",
        ] {
            assert!(!should_attach_entity_profile(negative), "expected no attach for {negative:?}");
        }
    }

    #[test]
    fn semantic_calibration_defaults_exact_and_custom_flows() {
        // Default calibration constants are bit-identical to the frozen
        // hardcoded routing constants they replaced.
        let cal = crate::model_manifest::EmbedderCalibration::default();
        assert_eq!(cal.intent_margin_scale, 0.05f32);
        assert_eq!(cal.intent_min_separation, 0.01f32);
        assert_eq!(cal.intent_margin_scale.to_bits(), 0.05f32.to_bits());
        // The active calibration in a manifest-less test process IS the default.
        let active = crate::embed::active_calibration();
        assert_eq!(active.intent_margin_scale, 0.05f32);
        assert_eq!(active.intent_min_separation, 0.01f32);
        // Custom margin scale flows through the pure scorecard arithmetic:
        // a margin of 0.025 saturates to weight 0.5 at the default scale
        // (0.025/0.05) but only 0.25 at a doubled scale — the wiring is real.
        let sims = [0.5f32, 0.525, 0.4, 0.4, 0.4, 0.4];
        let default_card = super::scorecard_from_sims(&sims, 0.05);
        let custom_card = super::scorecard_from_sims(&sims, 0.10);
        let w_default = crate::search::plan::QueryIntent::ListOrCount.weight(&default_card.weights);
        let w_custom = crate::search::plan::QueryIntent::ListOrCount.weight(&custom_card.weights);
        assert!((w_default - 0.5).abs() < 1e-6, "default scale: margin 0.025/0.05 -> 0.5, got {w_default}");
        assert!((w_custom - 0.25).abs() < 1e-6, "doubled scale halves the weight, got {w_custom}");
    }
}
