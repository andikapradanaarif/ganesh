//! Token-budgeted entity-profile packing, relevance filtering and
//! evidence-gap gating (M4-A). Everything here is deterministic, zero-dep and
//! makes no model-provider calls: the pipeline consumes already-authorized,
//! already-scored profile candidates and decides which whole items survive
//! into the rendered `entity_profiles` JSON. Truth resolution is never
//! repeated or altered — resolve truth once, rank and present it many ways.
//!
//! The subtractive exclusion filters (`exclude_fact_ids`, `exclude_citations`)
//! are applied ONLY over caller-visible authorized candidates, strictly after
//! truth resolution and visibility: a foreign or nonexistent id/token can
//! never match anything, so the packing counters are oracle-free by
//! construction — they cannot leak the existence of any row the caller could
//! not already read.

use super::profile::{EntityProfile, EntityProfileCategory, EntityProfileItem, EntityProfileResponse};
use crate::search::plan::{plan_query, QueryIntent};

/// Deterministic zero-dependency token estimator calibrated for JSON
/// envelopes plus English text. The exact formula, by construction O(N),
/// monotone in concatenation and independent of platform/locale:
///
/// - Maximal runs of ASCII-alphanumeric characters of length `n` contribute
///   `n.div_ceil(4)` tokens — approximating BPE subword splitting on ordinary
///   words (4–5 chars/token in English) and on 24-char hex citation tokens
///   (exactly 6 tokens each).
/// - Maximal runs of non-whitespace punctuation/symbol characters of length
///   `m` contribute `m.div_ceil(2)` tokens — structural JSON punctuation
///   (`":"`, `","`, brackets) prices at roughly half a token per character,
///   matching observed BPE behavior on serialization noise.
/// - Whitespace and non-ASCII-alphanumeric bytes inside neither class
///   contribute nothing on their own; they only terminate runs.
///
/// Non-ASCII alphanumeric characters (Unicode letters) are treated as part
/// of alphanumeric runs, one character each — the estimate stays a strict
/// function of the input string with no hidden state.
pub fn estimate_tokens(text: &str) -> usize {
    let mut tokens = 0usize;
    let mut alnum = 0usize;
    let mut punct = 0usize;
    let mut flush = |alnum: &mut usize, punct: &mut usize| {
        if *alnum > 0 {
            tokens += (*alnum).div_ceil(4);
            *alnum = 0;
        }
        if *punct > 0 {
            tokens += (*punct).div_ceil(2);
            *punct = 0;
        }
    };
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            if punct > 0 {
                flush(&mut alnum, &mut punct);
            }
            alnum += 1;
        } else if ch.is_whitespace() {
            flush(&mut alnum, &mut punct);
        } else {
            if alnum > 0 {
                flush(&mut alnum, &mut punct);
            }
            punct += 1;
        }
    }
    flush(&mut alnum, &mut punct);
    tokens
}

/// Typed packing/gating options for one profile request. All fields are
/// additive and optional: a request carrying none of them (`is_active() ==
/// false`) must produce byte-identical output to the legacy unpackced path,
/// with the `packing` summary omitted entirely.
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize, PartialEq)]
pub struct ProfilePackOptions {
    /// Hard whole-item token budget for the rendered `entity_profiles` JSON.
    /// `Some(0)` deterministically returns an empty packed profile
    /// (`gated_out_budget`) before any SQL work.
    #[serde(default)]
    pub token_budget: Option<usize>,
    /// When true, apply query-intent gating (`should_attach_entity_profile`)
    /// BEFORE doing SQL/ranking work when possible, returning
    /// `gated_out_intent`.
    #[serde(default)]
    pub intent_gate: bool,
    /// When true, require at least one relevant net-new item (not in
    /// `exclude_fact_ids` and carrying at least one citation not in
    /// `exclude_citations`); otherwise gate the entire profile out
    /// (`gated_out_no_evidence_gap`).
    #[serde(default)]
    pub evidence_gap_only: bool,
    /// Caller-already-retrieved fact IDs to exclude from profile output.
    #[serde(default)]
    pub exclude_fact_ids: Vec<String>,
    /// Caller-already-retrieved passage citation tokens used to measure
    /// passage overlap.
    #[serde(default)]
    pub exclude_citations: Vec<String>,
    /// Optional override for the relevance score floor. When `None` and
    /// packing/gating is active, use the intent-calibrated default floor.
    #[serde(default)]
    pub min_relevance: Option<f64>,
}

impl ProfilePackOptions {
    pub fn is_active(&self) -> bool {
        self.token_budget.is_some()
            || self.intent_gate
            || self.evidence_gap_only
            || !self.exclude_fact_ids.is_empty()
            || !self.exclude_citations.is_empty()
            || self.min_relevance.is_some()
    }
}

/// Observability report for one packed profile response. Additive-only on
/// the wire: present exactly when the caller requested packing/gating.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize, PartialEq, Eq)]
pub struct ProfilePackingSummary {
    pub token_budget: Option<usize>,
    pub estimated_tokens: usize,
    pub serialized_bytes: usize,
    pub intent: String,
    /// "attached" | "gated_out_intent" | "gated_out_no_evidence_gap" |
    /// "gated_out_budget" | "gated_out_empty"
    pub gate_decision: String,
    pub candidates_total: usize,
    pub dropped_by_fact_dedup: usize,
    /// Same `fact_id` already accepted under a higher-priority entity in
    /// this packed response — global dedup inside Stage 3 selection.
    #[serde(default)]
    pub dropped_by_duplicate_fact: usize,
    pub dropped_by_relevance: usize,
    pub dropped_by_passage_overlap: usize,
    /// Skipped because the entity already carries `max_facts_per_entity`
    /// accepted items.
    #[serde(default)]
    pub dropped_by_entity_cap: usize,
    pub dropped_by_budget: usize,
    pub items_kept: usize,
    pub net_new_items_kept: usize,
}

impl ProfilePackingSummary {
    /// Universal accounting invariant: every authorized candidate ends in
    /// exactly one bucket on EVERY return path — attached or gated out.
    /// Pre-SQL gated responses are trivially conserved at zero.
    pub fn is_conserved(&self) -> bool {
        self.candidates_total
            == self.items_kept
                + self.dropped_by_fact_dedup
                + self.dropped_by_duplicate_fact
                + self.dropped_by_relevance
                + self.dropped_by_passage_overlap
                + self.dropped_by_entity_cap
                + self.dropped_by_budget
    }
}

pub fn intent_name(intent: QueryIntent) -> &'static str {
    match intent {
        QueryIntent::Single => "single",
        QueryIntent::ListOrCount => "list_or_count",
        QueryIntent::MultiHop => "multi_hop",
        QueryIntent::Temporal => "temporal",
        QueryIntent::CurrentState => "current_state",
        QueryIntent::PreferenceInference => "preference_inference",
    }
}

/// One fully-authorized, fully-scored profile candidate — the pipeline input.
/// Assembly data is carried whole so packing never needs to touch the store
/// or re-resolve truth.
#[derive(Debug, Clone)]
pub(crate) struct PackItem {
    pub entity: String,
    pub entity_id: String,
    pub category: &'static str,
    pub score: f64,
    pub lexical: f64,
    pub dense: f64,
    pub fact_id: String,
    pub subject: String,
    pub predicate: String,
    pub object: String,
    pub valid_from: String,
    pub valid_from_epoch: i64,
    pub asserted_at: String,
    pub tags: Vec<String>,
    pub citations: Vec<String>,
}

/// Broad-trait/summary cue detection for the embedder-unavailable exception.
/// Deliberately conservative and deterministic: only explicit aggregate/
/// trait summary phrasing qualifies — never mere topical overlap failure.
fn broad_trait_summary_query(query: &str) -> bool {
    let lower = query.to_ascii_lowercase();
    ["everything", "personality", "tell me about", "describe ", "summarize", "summary of", "what is she like", "what is he like", "what are they like"]
        .iter()
        .any(|cue| lower.contains(cue))
}

/// The intent-calibrated relevance floor. Dense scores in this system are
/// cosine x 6.0 of the bge-small-en-v1.5 embedding against the canonical
/// fact text — WHICH INCLUDES THE SUBJECT ENTITY NAME. That composition
/// matters: the model is heavily anisotropic and the shared subject token
/// dominates, so the measured baseline distribution is far above zero:
///
///   - same-entity unrelated trivia ("camping", "sister birthday",
///     "spreadsheet license", "dentist", "mint tea") vs topical queries:
///     dense 3.2-4.0 across Single/List/Preference query shapes;
///   - genuinely relevant items and zero-lexical paraphrases
///     ("lives in Paris", "apartment in the 7th arrondissement",
///     "adores impressionist art"): dense 4.4-5.0;
///   - cross-entity / entity-free noise: dense 2.0-2.65.
///
/// The thresholds below sit inside the measured separation band: strict
/// tier 4.2 (cos 0.70) admits the weakest measured positive paraphrase
/// (4.41+) while rejecting the strongest measured same-entity trivia
/// (4.00); medium/broad tier 3.9 (cos 0.65) rejects the strongest measured
/// preference-query trivia (3.86) while keeping broader directional
/// evidence for list/aggregate and trait-inference intents. In
/// embedder-unavailable mode the dense component is identically zero, so
/// the unified `lexical >= 1.0 OR dense >= threshold` rule collapses to the
/// lexical-only floor — the only mode-dependent behavior is the
/// broad-trait exception, which applies only when no embedder exists, the
/// query is an explicit trait/summary ask, and NO candidate has any content
/// overlap at all.
/// Scale a raw cosine floor into the dense-score domain (cosine x 6.0).
/// Bit-exactness note: IEEE multiplication rounds the two frozen defaults
/// one ulp off the historical literals (0.70*6.0 != 4.2 in f64), so the
/// calibrated defaults are pinned to the exact constants — any other value
/// (a foreign model's calibration) scales by multiplication, where the
/// one-ulp rounding is immaterial because no frozen comparison depends on it.
fn scaled_floor(cosine: f64) -> f64 {
    if cosine == 0.70 {
        return 4.2;
    }
    if cosine == 0.65 {
        return 3.9;
    }
    cosine * 6.0
}

/// Pure calibration-driven floor, factored for model-free testing: strict
/// intents use floor_strict, broad intents floor_broad.
pub(crate) fn dense_threshold_calibrated(intent: QueryIntent, cal: &crate::model_manifest::EmbedderCalibration) -> f64 {
    match intent {
        QueryIntent::Single | QueryIntent::Temporal | QueryIntent::CurrentState => scaled_floor(cal.profile_dense_floor_strict),
        QueryIntent::ListOrCount | QueryIntent::MultiHop | QueryIntent::PreferenceInference => scaled_floor(cal.profile_dense_floor_broad),
    }
}

pub(crate) fn dense_threshold(intent: QueryIntent) -> f64 {
    // The active embedder manifest carries the floors; the default
    // calibration reproduces the exact frozen 4.2/3.9 constants, so an
    // absent mem_model.json is bit-identical to the hardcoded tier table.
    dense_threshold_calibrated(intent, &crate::embed::active_calibration())
}

fn floor_passes(
    intent: QueryIntent,
    item: &PackItem,
    min_relevance: Option<f64>,
    waive_floor: bool,
) -> bool {
    if let Some(floor) = min_relevance {
        return item.score >= floor;
    }
    if waive_floor {
        return true;
    }
    item.lexical >= 1.0 || item.dense >= dense_threshold(intent)
}

/// The empty pre-SQL gated response: constructed without touching the store,
/// shared by the core early-exit path and the REST adapter's lock-free
/// short-circuit so both byte-match.
pub fn gated_pack_response(query: &str, as_of: &str, gate_decision: &str, token_budget: Option<usize>) -> EntityProfileResponse {
    let intent = plan_query(query, 3).intent;
    EntityProfileResponse {
        status: "insufficient_context".to_string(),
        query: query.to_string(),
        entity_profiles: Vec::new(),
        effective_time: as_of.to_string(),
        packing: Some(ProfilePackingSummary {
            token_budget,
            estimated_tokens: 0,
            serialized_bytes: 0,
            intent: intent_name(intent).to_string(),
            gate_decision: gate_decision.to_string(),
            candidates_total: 0,
            dropped_by_fact_dedup: 0,
            dropped_by_duplicate_fact: 0,
            dropped_by_relevance: 0,
            dropped_by_passage_overlap: 0,
            dropped_by_entity_cap: 0,
            dropped_by_budget: 0,
            items_kept: 0,
            net_new_items_kept: 0,
        }),
    }
}

/// Whether the pre-SQL early exit applies: intent-gated-out queries and
/// zero-budget requests never need truth resolution, SQL or ONNX.
pub fn presql_gate_decision(query: &str, options: &ProfilePackOptions) -> Option<&'static str> {
    if options.token_budget == Some(0) {
        return Some("gated_out_budget");
    }
    if options.intent_gate && !crate::search::plan::should_attach_entity_profile(query) {
        return Some("gated_out_intent");
    }
    None
}

/// Canonical category ordering shared with the legacy assembler — packed
/// output must be presentation-identical in shape to unpacked output.
const CATEGORY_ORDER: &[&str] = &[
    "places_travel", "activities_hobbies", "events", "work_projects", "preferences_tools",
    "items_purchases", "people_family", "health_food", "plans_goals", "other",
];

fn item_json(item: &EntityProfileItem) -> String {
    serde_json::to_string(item).unwrap_or_default()
}


// ---------------------------------------------------------------------------
// Exact incremental token accounting (I5). `estimate_tokens` depends solely
// on maximal contiguous runs of alphanumeric (`n.div_ceil(4)`) and
// non-whitespace punctuation (`m.div_ceil(2)`) characters, so any string
// reduces to its first run, its last run, and the fully-charged interior —
// an exact associative monoid under concatenation. Boundary runs merge when
// kinds match, and the merge algebra below is bit-for-bit identical to
// `estimate_tokens(a + b)` for ALL strings, verified by exhaustive property
// tests plus a differential test against the reference whole-envelope trial
// packer.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RunKind {
    Alnum,
    Punct,
}

impl RunKind {
    fn cost(self, len: usize) -> usize {
        match self {
            RunKind::Alnum => len.div_ceil(4),
            RunKind::Punct => len.div_ceil(2),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct TokenMonoid {
    /// First maximal run of the string.
    first: Option<(RunKind, usize)>,
    /// Charged interior runs, i.e. every maximal run except the boundary
    /// runs carried in `first` / `last`.
    mid_tokens: usize,
    /// Last maximal run — `None` when the string has zero or one run (a
    /// single run lives in `first` only, never double-counted).
    last: Option<(RunKind, usize)>,
    /// Any characters at all — whitespace-only strings are NOT the empty
    /// monoid element: they are pure separators that block boundary merging.
    nonempty: bool,
    /// First character is whitespace — blocks merging on the leading edge.
    leading_ws: bool,
    /// Last character is whitespace — blocks merging on the trailing edge.
    trailing_ws: bool,
}

impl TokenMonoid {
    fn of(s: &str) -> Self {
        let mut runs: Vec<(RunKind, usize)> = Vec::new();
        // Whitespace contributes nothing itself but TERMINATES the open run —
        // exactly like the reference estimator's flush — so track openness
        // explicitly instead of inferring it from the last pushed run.
        let mut open: Option<RunKind> = None;
        for ch in s.chars() {
            let kind = if ch.is_alphanumeric() {
                RunKind::Alnum
            } else if ch.is_whitespace() {
                open = None;
                continue;
            } else {
                RunKind::Punct
            };
            if open == Some(kind) {
                if let Some((_, n)) = runs.last_mut() {
                    *n += 1;
                }
            } else {
                runs.push((kind, 1));
            }
            open = Some(kind);
        }
        let mut mono = TokenMonoid {
            nonempty: !s.is_empty(),
            leading_ws: s.chars().next().is_some_and(|c| c.is_whitespace()),
            trailing_ws: s.chars().next_back().is_some_and(|c| c.is_whitespace()),
            ..TokenMonoid::default()
        };
        for (i, (kind, len)) in runs.iter().enumerate() {
            if i == 0 {
                mono.first = Some((*kind, *len));
            } else if i == runs.len() - 1 {
                mono.last = Some((*kind, *len));
            } else {
                mono.mid_tokens += kind.cost(*len);
            }
        }
        mono
    }

    fn cost_of(run: (RunKind, usize)) -> usize {
        run.0.cost(run.1)
    }

    fn has_runs(self) -> bool {
        self.first.is_some()
    }

    /// Associative exact concatenation, bit-identical to
    /// `estimate_tokens(a + b)` for ALL strings — verified by exhaustive
    /// property tests over the run alphabet including whitespace. Boundary
    /// runs merge only when kinds match AND neither side is separated by
    /// whitespace; whitespace-only operands act as pure separators.
    fn concat(self, rhs: Self) -> Self {
        let (a, b) = (self, rhs);
        if !a.nonempty {
            return b;
        }
        if !b.nonempty {
            return a;
        }
        if !a.has_runs() {
            // Whitespace-only `a`: pure leading separator, b's runs intact.
            let mut out = b;
            out.leading_ws = true;
            return out;
        }
        if !b.has_runs() {
            let mut out = a;
            out.trailing_ws = true;
            return out;
        }
        let a_trail = a.last.or(a.first).expect("string with runs has a trailing run");
        let b_lead = b.first.expect("string with runs has a leading run");
        let can_merge = !a.trailing_ws && !b.leading_ws && a_trail.0 == b_lead.0;
        let (first, mid_tokens, last) = if can_merge {
            // Boundary merge: the merged run is maximal in the result. Which
            // boundary positions it occupies depends on whether each side is
            // a single run (last == None).
            let merged = (a_trail.0, a_trail.1 + b_lead.1);
            let a_single = a.last.is_none();
            let b_single = b.last.is_none();
            let first = if a_single { Some(merged) } else { a.first };
            let last = if b_single {
                if a_single {
                    // Both single runs: the whole result is the merged run,
                    // carried in `first` only by invariant.
                    None
                } else {
                    Some(merged)
                }
            } else {
                b.last
            };
            let mid = a.mid_tokens
                + b.mid_tokens
                + if a_single || b_single { 0 } else { Self::cost_of(merged) };
            (first, mid, last)
        } else {
            // No merge: trailing run of `a` becomes interior unless it is the
            // result's leading boundary (single-run `a`); symmetric for `b`.
            let mid = a.mid_tokens
                + b.mid_tokens
                + if a.last.is_some() { Self::cost_of(a_trail) } else { 0 }
                + if b.last.is_some() { Self::cost_of(b_lead) } else { 0 };
            (a.first, mid, b.last.or(b.first))
        };
        TokenMonoid {
            first,
            mid_tokens,
            last,
            nonempty: true,
            leading_ws: a.leading_ws,
            trailing_ws: b.trailing_ws,
        }
    }

    fn tokens(self) -> usize {
        self.first.map_or(0, Self::cost_of) + self.mid_tokens + self.last.map_or(0, Self::cost_of)
    }
}

impl<'a> std::iter::FromIterator<&'a str> for TokenMonoid {
    fn from_iter<I: IntoIterator<Item = &'a str>>(iter: I) -> Self {
        iter.into_iter().fold(TokenMonoid::default(), |acc, s| acc.concat(TokenMonoid::of(s)))
    }
}

/// Fragment monoid memoizer. Envelope fragments (serde punctuation, escaped
/// entity/category strings) repeat across every trial of a request, so one
/// small map eliminates all per-trial serialization and allocation.
#[derive(Default)]
struct FragCache {
    monos: std::collections::HashMap<String, TokenMonoid>,
}

impl FragCache {
    fn frag(&mut self, s: &str) -> TokenMonoid {
        if let Some(m) = self.monos.get(s) {
            return *m;
        }
        let m = TokenMonoid::of(s);
        self.monos.insert(s.to_string(), m);
        m
    }

    /// The exact serde_json rendering of one string value, memoized — using
    /// serde itself keeps escaping byte-identical to whole-envelope
    /// serialization for arbitrary unicode/control content.
    fn serde_str(&mut self, s: &str) -> TokenMonoid {
        let rendered = serde_json::to_string(s).unwrap_or_default();
        self.frag(&rendered)
    }
}

/// One packed candidate's memoized exact item-object monoid. The item JSON
/// is serialized at most once per request (on first trial), with the
/// relevance rank it would carry as the next selected item — append-only
/// selection means that rank is final, so the memo is exact.
#[derive(Clone, Copy)]
struct ItemMemo {
    mono: TokenMonoid,
}

/// Per-category accumulation: entries sorted by presentation order
/// (valid_from_epoch asc, fact_id asc) with the exact items-array monoid
/// refolded on change. Category sizes are bounded by `max_facts_per_entity`
/// (clamped <= 200), so refolding is constant-work per trial.
struct CatAcc {
    entries: Vec<(i64, String, TokenMonoid)>,
    mono: TokenMonoid,
    relevance: f64,
}

impl CatAcc {
    fn fold_entries(entries: &[(i64, String, TokenMonoid)], frags: &mut FragCache) -> TokenMonoid {
        let mut body = TokenMonoid::default();
        for (i, (_, _, mono)) in entries.iter().enumerate() {
            if i > 0 {
                body = body.concat(frags.frag(","));
            }
            body = body.concat(*mono);
        }
        frags.frag("[").concat(body).concat(frags.frag("]"))
    }

    fn insert(&mut self, epoch: i64, fact_id: &str, memo: ItemMemo, relevance: f64, frags: &mut FragCache) {
        let pos = self
            .entries
            .binary_search_by(|(e, f, _)| e.cmp(&epoch).then(f.as_str().cmp(fact_id)))
            .unwrap_or_else(|p| p);
        self.entries.insert(pos, (epoch, fact_id.to_string(), memo.mono));
        self.relevance += relevance;
        self.mono = Self::fold_entries(&self.entries, frags);
    }

    /// Hypothetical items-array monoid with one entry inserted — pure, no
    /// mutation, exact same fold as `insert` would produce.
    fn trial_mono(&self, epoch: i64, fact_id: &str, memo: ItemMemo, frags: &mut FragCache) -> TokenMonoid {
        let pos = self
            .entries
            .binary_search_by(|(e, f, _)| e.cmp(&epoch).then(f.as_str().cmp(fact_id)))
            .unwrap_or_else(|p| p);
        let n = self.entries.len();
        let mut body = TokenMonoid::default();
        for i in 0..=n {
            let mono = match i.cmp(&pos) {
                std::cmp::Ordering::Less => self.entries[i].2,
                std::cmp::Ordering::Equal => memo.mono,
                std::cmp::Ordering::Greater => self.entries[i - 1].2,
            };
            if i > 0 {
                body = body.concat(frags.frag(","));
            }
            body = body.concat(mono);
        }
        frags.frag("[").concat(body).concat(frags.frag("]"))
    }

    fn object_mono(&self, cat: &'static str, frags: &mut FragCache) -> TokenMonoid {
        cat_object_mono(cat, self.mono, frags)
    }
}

fn cat_object_mono(cat: &str, items_mono: TokenMonoid, frags: &mut FragCache) -> TokenMonoid {
    frags.frag("{\"name\":")
        .concat(frags.serde_str(cat))
        .concat(frags.frag(",\"items\":"))
        .concat(items_mono)
        .concat(frags.frag("}"))
}

/// Per-entity accumulation. Only collision-independent state is cached: the
/// joined categories body. The entity header depends on the global
/// display-name collision set, so it is folded just-in-time (O(1), all
/// fragments memoized) — collision flips never invalidate anything.
struct EntityAcc {
    entity: String,
    entity_id: String,
    cats: std::collections::HashMap<&'static str, CatAcc>,
    /// Collision-independent joined-categories monoid cache, refreshed on
    /// every accepted insertion into this entity.
    cats_joined: TokenMonoid,
}

impl EntityAcc {
    /// Category objects joined in final presentation order (relevance desc,
    /// canonical category order), collision-independent. Bounded by the
    /// fixed 10-category universe.
    fn cats_joined_mono(&self, override_cat: Option<(&'static str, TokenMonoid, f64)>, frags: &mut FragCache) -> TokenMonoid {
        let mut rows: Vec<(f64, &'static str, TokenMonoid)> = Vec::with_capacity(self.cats.len() + 1);
        for (cat, acc) in &self.cats {
            if Some(*cat) == override_cat.map(|(c, _, _)| c) {
                continue;
            }
            rows.push((acc.relevance, *cat, acc.object_mono(cat, frags)));
        }
        if let Some((cat, mono, relevance)) = override_cat {
            rows.push((relevance, cat, cat_object_mono(cat, mono, frags)));
        }
        rows.sort_by(|a, b| {
            b.0.total_cmp(&a.0).then(
                CATEGORY_ORDER.iter().position(|x| *x == a.1).unwrap_or(99)
                    .cmp(&CATEGORY_ORDER.iter().position(|x| *x == b.1).unwrap_or(99)),
            )
        });
        let mut body = TokenMonoid::default();
        for (i, (_, _, mono)) in rows.iter().enumerate() {
            if i > 0 {
                body = body.concat(frags.frag(","));
            }
            body = body.concat(*mono);
        }
        body
    }

    /// Full entity-object monoid under the given display name — exact serde
    /// layout `{"entity":..,"entity_id":..,"categories":[..]}`.
    fn envelope_mono(&self, display: &str, cats_joined: TokenMonoid, frags: &mut FragCache) -> TokenMonoid {
        frags.frag("{\"entity\":")
            .concat(frags.serde_str(display))
            .concat(frags.frag(",\"entity_id\":"))
            .concat(frags.serde_str(&self.entity_id))
            .concat(frags.frag(",\"categories\":["))
            .concat(cats_joined)
            .concat(frags.frag("]}"))
    }
}

/// Display-name resolution shared by the incremental fold and the final
/// renderer: distinct entity ids sharing one display name get the
/// id-disambiguated label. `extra` layers one hypothetical entity into the
/// collision set so trial evaluation is exact without mutation.
fn display_map<'a>(
    entities: impl Iterator<Item = (&'a str, &'a str)>,
    extra: Option<(&'a str, &'a str)>,
) -> std::collections::HashMap<&'a str, String> {
    let mut name_ids: std::collections::HashMap<&str, std::collections::HashSet<&str>> = std::collections::HashMap::new();
    for (entity, entity_id) in entities.chain(extra) {
        name_ids.entry(entity).or_default().insert(entity_id);
    }
    let mut out = std::collections::HashMap::new();
    for (entity, ids) in name_ids {
        for id in &ids {
            let display = if ids.len() > 1 { format!("{entity} [{id}]") } else { entity.to_string() };
            out.insert(*id, display);
        }
    }
    out
}

/// Render the selected candidates into the final grouped profile structure.
/// Shared verbatim by the budget trial-fit loop and the final assembly so
/// the measured envelope is byte-identical to the emitted one. Assigns
/// ordinal relevance ranks in global selection order and applies
/// display-name disambiguation whenever two distinct surviving entity ids
/// share one display name.
fn render_selected(selected: &[&PackItem]) -> Vec<EntityProfile> {
    // Display-name collision detection across the surviving set.
    let mut name_ids: std::collections::HashMap<&str, std::collections::HashSet<&str>> = std::collections::HashMap::new();
    for item in selected {
        name_ids.entry(item.entity.as_str()).or_default().insert(item.entity_id.as_str());
    }
    let display_for = |entity: &str, entity_id: &str| -> String {
        if name_ids.get(entity).is_some_and(|ids| ids.len() > 1) {
            format!("{entity} [{entity_id}]")
        } else {
            entity.to_string()
        }
    };
    // Group by entity → category, preserving first-seen entity order by
    // sorted entity/id for determinism.
    type EntityGroups<'a> = std::collections::BTreeMap<(String, String), std::collections::HashMap<&'static str, Vec<(usize, &'a PackItem)>>>;
    let mut by_entity: EntityGroups = std::collections::BTreeMap::new();
    for (rank, item) in selected.iter().enumerate() {
        by_entity
            .entry((item.entity.clone(), item.entity_id.clone()))
            .or_default()
            .entry(item.category)
            .or_default()
            .push((rank + 1, item));
    }
    let mut profiles = Vec::new();
    for ((entity, entity_id), cats) in by_entity {
        let mut cat_rows: Vec<(f64, &'static str, Vec<EntityProfileItem>)> = Vec::new();
        for (cat, mut items) in cats {
            let relevance = items.iter().map(|(_, i)| i.score).sum::<f64>();
            items.sort_by(|a, b| a.1.valid_from_epoch.cmp(&b.1.valid_from_epoch).then(a.1.fact_id.cmp(&b.1.fact_id)));
            let rendered = items
                .into_iter()
                .map(|(rank, i)| EntityProfileItem {
                    fact_id: i.fact_id.clone(),
                    subject: i.subject.clone(),
                    predicate: i.predicate.clone(),
                    object: i.object.clone(),
                    valid_from: i.valid_from.clone(),
                    asserted_at: i.asserted_at.clone(),
                    relevance_rank: rank,
                    tags: i.tags.clone(),
                    citations: i.citations.clone(),
                })
                .collect::<Vec<_>>();
            if !rendered.is_empty() {
                cat_rows.push((relevance, cat, rendered));
            }
        }
        cat_rows.sort_by(|a, b| {
            b.0.total_cmp(&a.0).then(
                CATEGORY_ORDER.iter().position(|x| *x == a.1).unwrap_or(99)
                    .cmp(&CATEGORY_ORDER.iter().position(|x| *x == b.1).unwrap_or(99)),
            )
        });
        let categories = cat_rows
            .into_iter()
            .map(|(_, name, items)| EntityProfileCategory { name: name.to_string(), items })
            .collect::<Vec<_>>();
        if !categories.is_empty() {
            profiles.push(EntityProfile {
                entity: display_for(&entity, &entity_id),
                entity_id,
                categories,
            });
        }
    }
    profiles.sort_by(|a, b| a.entity.cmp(&b.entity).then(a.entity_id.cmp(&b.entity_id)));
    profiles
}

fn profiles_json(profiles: &[EntityProfile]) -> String {
    serde_json::to_string(profiles).unwrap_or_default()
}

/// The exact 3-stage packing pipeline over authorized scored candidates.
/// Never truncates item text, never strips or truncates citation tokens:
/// every surviving item is byte-complete.
pub(crate) fn pack_candidates(
    query: &str,
    as_of: &str,
    candidates: Vec<PackItem>,
    max_facts_per_entity: usize,
    options: &ProfilePackOptions,
    dense_available: bool,
) -> EntityProfileResponse {
    let intent = plan_query(query, 3).intent;
    let intent_str = intent_name(intent).to_string();
    let mut summary = ProfilePackingSummary {
        token_budget: options.token_budget,
        estimated_tokens: 0,
        serialized_bytes: 0,
        intent: intent_str,
        gate_decision: String::new(),
        candidates_total: candidates.len(),
        dropped_by_fact_dedup: 0,
        dropped_by_duplicate_fact: 0,
        dropped_by_relevance: 0,
        dropped_by_passage_overlap: 0,
        dropped_by_entity_cap: 0,
        dropped_by_budget: 0,
        items_kept: 0,
        net_new_items_kept: 0,
    };
    let finish = |status: &str, profiles: Vec<EntityProfile>, summary: ProfilePackingSummary| -> EntityProfileResponse {
        EntityProfileResponse {
            status: status.to_string(),
            query: query.to_string(),
            entity_profiles: profiles,
            effective_time: as_of.to_string(),
            packing: Some(summary),
        }
    };

    // ---- Stage 1: fact deduplication + relevance floor, strictly over the
    // caller-visible authorized candidate set. candidates_total was captured
    // BEFORE any exclusion, so exclusion filters cannot reveal foreign facts.
    let exclude_facts: std::collections::HashSet<&str> = options.exclude_fact_ids.iter().map(String::as_str).collect();
    let any_overlap = candidates.iter().any(|c| c.lexical >= 1.0);
    let waive_floor = !dense_available
        && !any_overlap
        && matches!(intent, QueryIntent::ListOrCount | QueryIntent::MultiHop | QueryIntent::PreferenceInference)
        && broad_trait_summary_query(query);
    let mut remaining: Vec<PackItem> = Vec::new();
    for cand in candidates {
        if exclude_facts.contains(cand.fact_id.as_str()) {
            summary.dropped_by_fact_dedup += 1;
            continue;
        }
        if !floor_passes(intent, &cand, options.min_relevance, waive_floor) {
            summary.dropped_by_relevance += 1;
            continue;
        }
        remaining.push(cand);
    }

    // ---- Stage 2: passage-overlap measurement + evidence-gap gate.
    let exclude_cites: std::collections::HashSet<&str> = options.exclude_citations.iter().map(String::as_str).collect();
    let is_net_new = |item: &PackItem| item.citations.iter().any(|c| !exclude_cites.contains(c.as_str()));
    let net_new_count = remaining.iter().filter(|c| is_net_new(c)).count();
    if options.evidence_gap_only {
        if net_new_count == 0 {
            summary.dropped_by_passage_overlap += remaining.len();
            summary.gate_decision = "gated_out_no_evidence_gap".to_string();
            return finish("insufficient_context", Vec::new(), summary);
        }
        if intent != QueryIntent::ListOrCount {
            // Strictly net-new cross-session evidence; list/count keeps
            // passage-covered siblings so multi-occurrence lists are not
            // artificially split (net-new still wins priority in the sort).
            let mut kept = Vec::new();
            for cand in remaining {
                if is_net_new(&cand) {
                    kept.push(cand);
                } else {
                    summary.dropped_by_passage_overlap += 1;
                }
            }
            remaining = kept;
        }
    }

    // ---- Stage 3: deterministic global ordering, whole-item greedy
    // token-budgeted packing, per-entity output cap, final assembly.
    remaining.sort_by(|a, b| {
        (!is_net_new(a))
            .cmp(&(!is_net_new(b)))
            .then(b.score.total_cmp(&a.score))
            .then(b.valid_from_epoch.cmp(&a.valid_from_epoch))
            .then(a.fact_id.cmp(&b.fact_id))
            .then(a.entity_id.cmp(&b.entity_id))
    });
    let max_facts = max_facts_per_entity.clamp(1, 200);
    let mut per_entity: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
    let mut seen_fact_ids: std::collections::HashSet<&str> = std::collections::HashSet::new();
    let mut selected: Vec<&PackItem> = Vec::new();
    // I5: incremental exact token-accounting state. Active only when a
    // budget applies; every fragment is memoized, every candidate is
    // serialized at most once, and no trial ever re-renders the envelope.
    let accounting = options.token_budget.is_some();
    let mut frags = FragCache::default();
    let mut acc_entities: std::collections::HashMap<&str, EntityAcc> = std::collections::HashMap::new();
    let mut net_new_selected = 0usize;
    let mut net_new_dropped_by_budget = 0usize;

    for cand in &remaining {
        let cand_net_new = is_net_new(cand);
        // I1 strict evidence-gap ordering: every net-new candidate sorts
        // strictly before every passage-covered sibling, so once a covered
        // candidate is reached `net_new_selected` is final. While it is zero
        // the covered sibling is ineligible outright — it can never ride the
        // budget into an attached profile carrying zero net-new evidence.
        if options.evidence_gap_only && !cand_net_new && net_new_selected == 0 {
            summary.dropped_by_passage_overlap += 1;
            continue;
        }
        // I4: global fact dedup across entity placements. The global sort
        // tries the highest-priority placement first; the id enters the seen
        // set only on acceptance, so a fact skipped here (entity full,
        // over-budget) can still legitimately appear under another entity.
        if seen_fact_ids.contains(cand.fact_id.as_str()) {
            summary.dropped_by_duplicate_fact += 1;
            continue;
        }
        let count = per_entity.get(cand.entity_id.as_str()).copied().unwrap_or(0);
        if count >= max_facts {
            summary.dropped_by_entity_cap += 1;
            continue;
        }
        let mut accepted_memo: Option<(ItemMemo, TokenMonoid, f64)> = None;
        if let Some(budget) = options.token_budget {
            // Serialize the candidate exactly once, with the relevance rank
            // it carries as the next selected item — append-only selection
            // makes that rank final, so the memo is exact.
            let item_json_once = item_json(&EntityProfileItem {
                fact_id: cand.fact_id.clone(),
                subject: cand.subject.clone(),
                predicate: cand.predicate.clone(),
                object: cand.object.clone(),
                valid_from: cand.valid_from.clone(),
                asserted_at: cand.asserted_at.clone(),
                relevance_rank: selected.len() + 1,
                tags: cand.tags.clone(),
                citations: cand.citations.clone(),
            });
            let memo = ItemMemo { mono: TokenMonoid::of(&item_json_once) };
            let entity_id = cand.entity_id.as_str();
            let cat = cand.category;
            // Hypothetical category state — pure, nothing mutates on trial.
            let (trial_cat_mono, trial_cat_rel) = match acc_entities.get(entity_id).and_then(|e| e.cats.get(cat)) {
                Some(acc) => (
                    acc.trial_mono(cand.valid_from_epoch, &cand.fact_id, memo, &mut frags),
                    acc.relevance + cand.score,
                ),
                None => (
                    frags.frag("[").concat(memo.mono).concat(frags.frag("]")),
                    cand.score,
                ),
            };
            let trial_tokens = root_tokens_trial(
                &acc_entities,
                (entity_id, cand.entity.as_str(), cat, trial_cat_mono, trial_cat_rel),
                &mut frags,
            );
            if trial_tokens > budget {
                summary.dropped_by_budget += 1;
                if cand_net_new {
                    net_new_dropped_by_budget += 1;
                }
                continue;
            }
            accepted_memo = Some((memo, trial_cat_mono, trial_cat_rel));
        }
        // Accept: apply the insertion to the incremental state.
        if accounting {
            let (memo, _, _) = accepted_memo.expect("memo computed whenever accounting runs");
            let entity_id = cand.entity_id.as_str();
            let ent = acc_entities.entry(entity_id).or_insert_with(|| EntityAcc {
                entity: cand.entity.clone(),
                entity_id: cand.entity_id.clone(),
                cats: std::collections::HashMap::new(),
                cats_joined: TokenMonoid::default(),
            });
            {
                let cat_acc = ent.cats.entry(cand.category).or_insert_with(|| CatAcc {
                    entries: Vec::new(),
                    mono: TokenMonoid::default(),
                    relevance: 0.0,
                });
                cat_acc.insert(cand.valid_from_epoch, &cand.fact_id, memo, cand.score, &mut frags);
            }
            ent.cats_joined = ent.cats_joined_mono(None, &mut frags);
        }
        selected.push(cand);
        seen_fact_ids.insert(cand.fact_id.as_str());
        per_entity.insert(cand.entity_id.as_str(), count + 1);
        if cand_net_new {
            net_new_selected += 1;
        }
    }

    let profiles = render_selected(&selected);
    let rendered = profiles_json(&profiles);
    summary.estimated_tokens = estimate_tokens(&rendered);
    summary.serialized_bytes = rendered.len();
    summary.items_kept = selected.len();
    summary.net_new_items_kept = selected.iter().filter(|c| is_net_new(c)).count();
    if accounting {
        // I5 agreement proof: the incremental monoid accounting must be
        // bit-identical to the exact whole-envelope measurement — every
        // trial decision was made on these numbers.
        let incremental = root_tokens_trial(&acc_entities, ("", "", "other", TokenMonoid::default(), 0.0), &mut frags);
        debug_assert_eq!(
            incremental, summary.estimated_tokens,
            "incremental monoid accounting diverged from exact envelope measurement"
        );
    }
    // I1 fail-closed guard: with the evidence-gap gate active a profile
    // carrying zero net-new evidence never attaches, whatever the budget
    // arithmetic produced. Covered-only selection is already impossible by
    // the in-loop ordering rule; this guard is the defense-in-depth layer.
    if options.evidence_gap_only && summary.net_new_items_kept == 0 {
        summary.estimated_tokens = 0;
        summary.serialized_bytes = 0;
        debug_assert_eq!(summary.items_kept, 0, "covered-only selection must be impossible");
        summary.items_kept = 0;
        summary.gate_decision = if net_new_dropped_by_budget > 0 {
            "gated_out_budget".to_string()
        } else {
            "gated_out_no_evidence_gap".to_string()
        };
        return finish("insufficient_context", Vec::new(), summary);
    }
    let (status, decision) = if summary.items_kept > 0 {
        ("ok", "attached")
    } else if summary.dropped_by_budget > 0 {
        ("insufficient_context", "gated_out_budget")
    } else {
        ("insufficient_context", "gated_out_empty")
    };
    summary.gate_decision = decision.to_string();
    debug_assert!(summary.is_conserved(), "counter conservation violated: {summary:?}");
    finish(status, profiles, summary)
}

/// Exact root-array token count for the current accumulation state plus one
/// hypothetical candidate insertion — pure (nothing mutates), so rejected
/// trials leave no trace. Entity envelopes fold just-in-time from memoized
/// collision-independent parts; ordering at every level replicates
/// `render_selected` exactly.
fn root_tokens_trial(
    acc_entities: &std::collections::HashMap<&str, EntityAcc>,
    trial: (&str, &str, &'static str, TokenMonoid, f64),
    frags: &mut FragCache,
) -> usize {
    let (trial_eid, trial_entity, trial_cat, trial_cat_mono, trial_cat_rel) = trial;
    let has_trial = !trial_eid.is_empty();
    let displays = display_map(
        acc_entities.values().map(|e| (e.entity.as_str(), e.entity_id.as_str())),
        has_trial.then_some((trial_entity, trial_eid)),
    );
    let mut rows: Vec<(&str, &str, TokenMonoid)> = Vec::with_capacity(acc_entities.len() + 1);
    let mut trial_pending = has_trial;
    for e in acc_entities.values() {
        let is_target = e.entity_id == trial_eid;
        let cats_joined = if is_target {
            trial_pending = false;
            e.cats_joined_mono(Some((trial_cat, trial_cat_mono, trial_cat_rel)), frags)
        } else {
            e.cats_joined
        };
        let display = displays.get(e.entity_id.as_str()).cloned().unwrap_or_else(|| e.entity.clone());
        rows.push((e.entity_id.as_str(), "", e.envelope_mono(&display, cats_joined, frags)));
    }
    if trial_pending {
        // Brand-new entity: the joined categories body is the single trial
        // category object.
        let new_ent = EntityAcc {
            entity: trial_entity.to_string(),
            entity_id: trial_eid.to_string(),
            cats: std::collections::HashMap::new(),
            cats_joined: TokenMonoid::default(),
        };
        let cats_joined = cat_object_mono(trial_cat, trial_cat_mono, frags);
        let display = displays.get(trial_eid).cloned().unwrap_or_else(|| trial_entity.to_string());
        rows.push((trial_eid, "", new_ent.envelope_mono(&display, cats_joined, frags)));
    }
    // Final entity ordering: display name asc, then entity id asc — exactly
    // the renderer's closing sort.
    let mut order: Vec<usize> = (0..rows.len()).collect();
    let display_of = |eid: &str| displays.get(eid).cloned().unwrap_or_default();
    order.sort_by(|a, b| {
        let da = display_of(rows[*a].0);
        let db = display_of(rows[*b].0);
        da.cmp(&db).then(rows[*a].0.cmp(rows[*b].0))
    });
    let mut body = TokenMonoid::default();
    for (i, idx) in order.iter().enumerate() {
        if i > 0 {
            body = body.concat(frags.frag(","));
        }
        body = body.concat(rows[*idx].2);
    }
    frags.frag("[").concat(body).concat(frags.frag("]")).tokens()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimator_is_deterministic_monotone_and_sane() {
        let a = "Alice likes mint tea";
        let b = " every morning";
        assert_eq!(estimate_tokens(a), estimate_tokens(a), "deterministic");
        assert!(estimate_tokens(a) <= estimate_tokens(&format!("{a}{b}")), "monotone in concatenation");
        assert!(estimate_tokens("x") >= 1, "non-zero for content");
        // English sentence: ~4-5 chars/token → 21 chars ≈ 5-6 tokens.
        let sentence = "Alice likes tea";
        let est = estimate_tokens(sentence);
        assert!((3..=8).contains(&est), "sane English estimate {est} for {sentence:?}");
        // A 24-char hex citation token costs exactly 6 tokens.
        assert_eq!(estimate_tokens("0123456789abcdef01234567"), 6);
        // JSON envelope punctuation is priced but dominated by content.
        let jsonish = r#"{"fact_id":"f1","citations":["0123456789abcdef01234567"]}"#;
        let je = estimate_tokens(jsonish);
        assert!((10..=40).contains(&je), "sane JSON estimate {je}");
        // Empty and whitespace-only inputs are zero.
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("   \n\t "), 0);
    }

    #[test]
    fn estimator_monotonicity_holds_piecewise() {
        for (a, b) in [
            ("hello", " world"),
            ("{\"a\":", "\"bcdef\"}"),
            ("tok0123456789abcdef0123456", "7"),
        ] {
            assert!(estimate_tokens(a) <= estimate_tokens(&format!("{a}{b}")), "{a:?} + {b:?}");
            assert!(estimate_tokens(b) <= estimate_tokens(&format!("{a}{b}")), "{a:?} + {b:?}");
        }
    }

    #[test]
    fn options_activity_tracking() {
        assert!(!ProfilePackOptions::default().is_active());
        assert!(ProfilePackOptions { token_budget: Some(0), ..Default::default() }.is_active());
        assert!(ProfilePackOptions { intent_gate: true, ..Default::default() }.is_active());
        assert!(ProfilePackOptions { evidence_gap_only: true, ..Default::default() }.is_active());
        assert!(ProfilePackOptions { exclude_fact_ids: vec!["f".into()], ..Default::default() }.is_active());
        assert!(ProfilePackOptions { exclude_citations: vec!["c".into()], ..Default::default() }.is_active());
        assert!(ProfilePackOptions { min_relevance: Some(1.0), ..Default::default() }.is_active());
    }

    // ---- Pipeline fixtures: fully deterministic synthetic candidates, no
    // store, no embedder. Dense values are written directly into the items.

    #[allow(clippy::too_many_arguments)]
    fn item(fact_id: &str, entity: &str, entity_id: &str, category: &'static str, object: &str,
            lexical: f64, dense: f64, epoch: i64, citations: &[&str]) -> PackItem {
        PackItem {
            entity: entity.to_string(),
            entity_id: entity_id.to_string(),
            category,
            score: lexical + dense,
            lexical,
            dense,
            fact_id: fact_id.to_string(),
            subject: entity.to_string(),
            predicate: "lives_in".to_string(),
            object: object.to_string(),
            valid_from: "2026-01-01".to_string(),
            valid_from_epoch: epoch,
            asserted_at: "2026-01-02".to_string(),
            tags: vec!["residence".to_string()],
            citations: citations.iter().map(|s| s.to_string()).collect(),
        }
    }

    fn packed_items(out: &EntityProfileResponse) -> Vec<&EntityProfileItem> {
        out.entity_profiles.iter().flat_map(|p| p.categories.iter()).flat_map(|c| c.items.iter()).collect()
    }

    /// "Where does Alice live?" — a structural Single-intent query.
    const SINGLE_QUERY: &str = "Where does Alice live?";

    #[test]
    fn relevance_floor_defeats_cat4_trivia_flooding() {
        // The cat4 failure shape: one query-relevant fact already retrieved
        // (excluded) plus a crowd of unrelated entity trivia. Every trivia
        // item must die on the relevance floor — none may fill the budget.
        let mut candidates = vec![item("f-live", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c-live"])];
        for (i, trivia) in ["camping in the woods", "dog named biscuit", "sister birthday march",
                            "bought a kayak paddle", "mint tea preference", "piano recital practice",
                            "new running shoes", "weekend painting class", "sourdough baking experiment",
                            "office desk plant"].iter().enumerate() {
            candidates.push(item(&format!("f-trivia-{i}"), "Alice", "e1", "activities_hobbies", trivia, 0.0, 0.5, 100 + i as i64, &[&format!("c-trivia-{i}")]));
        }
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates, 80, &ProfilePackOptions {
            token_budget: Some(600),
            evidence_gap_only: true,
            exclude_fact_ids: vec!["f-live".to_string()],
            exclude_citations: vec![],
            ..Default::default()
        }, true);
        let packing = out.packing.as_ref().unwrap();
        assert_eq!(packing.candidates_total, 11);
        assert_eq!(packing.dropped_by_fact_dedup, 1, "the already-retrieved fact deducts exactly once");
        assert_eq!(packing.dropped_by_relevance, 10, "every unrelated trivia item dies on the floor");
        assert!(out.entity_profiles.is_empty(), "zero filler trivia emitted: {:?}", out.entity_profiles);
        assert_eq!(out.status, "insufficient_context");
        assert!(matches!(packing.gate_decision.as_str(), "gated_out_no_evidence_gap" | "gated_out_empty"), "{}", packing.gate_decision);
    }

    #[test]
    fn calibration_wiring_defaults_exact_and_custom_effective() {
        use crate::model_manifest::EmbedderCalibration;
        use crate::search::plan::QueryIntent;
        // Defaults reproduce the exact frozen constants — bit-for-bit, not
        // the 1-ulp-off multiplication result.
        let cal = EmbedderCalibration::default();
        assert_eq!(super::dense_threshold_calibrated(QueryIntent::Single, &cal), 4.2f64);
        assert_eq!(super::dense_threshold_calibrated(QueryIntent::Temporal, &cal), 4.2f64);
        assert_eq!(super::dense_threshold_calibrated(QueryIntent::CurrentState, &cal), 4.2f64);
        assert_eq!(super::dense_threshold_calibrated(QueryIntent::MultiHop, &cal), 3.9f64);
        assert_eq!(super::dense_threshold_calibrated(QueryIntent::ListOrCount, &cal), 3.9f64);
        assert_eq!(super::dense_threshold_calibrated(QueryIntent::PreferenceInference, &cal), 3.9f64);
        assert_eq!(4.2f64.to_bits(), super::dense_threshold_calibrated(QueryIntent::Single, &cal).to_bits(), "exact bit pattern");
        // The global wiring path agrees with the pure function under the
        // default (no-manifest) calibration active in tests.
        assert_eq!(super::dense_threshold(QueryIntent::Single), 4.2f64);
        assert_eq!(super::dense_threshold(QueryIntent::MultiHop), 3.9f64);
        // Custom calibration takes effect cleanly — a foreign model's
        // measured floors rescale both tiers.
        let custom = EmbedderCalibration {
            profile_dense_floor_strict: 0.55,
            profile_dense_floor_broad: 0.40,
            ..Default::default()
        };
        assert!((super::dense_threshold_calibrated(QueryIntent::Single, &custom) - 3.3).abs() < 1e-12);
        assert!((super::dense_threshold_calibrated(QueryIntent::MultiHop, &custom) - 2.4).abs() < 1e-12);
        // The scaled comparison boundary behaves correctly at the floor.
        let strict = super::dense_threshold_calibrated(QueryIntent::Single, &custom);
        assert!(3.31f64 >= strict && 3.29f64 < strict, "custom floor gates at its own value");
    }

    #[test]
    fn dense_thresholds_are_intent_calibrated() {
        // The strict tier (4.2) sits above the broad tier (3.9): dense 4.0
        // passes a preference query but fails single-hop — directional
        // evidence broadens strictly by intent, never by operator mood.
        // Values sit inside the measured bge-small baseline band documented
        // on dense_threshold.
        let pref_query = "What personality traits does Alice value in friends?";
        assert_eq!(crate::search::plan::plan_query(pref_query, 3).intent, crate::search::plan::QueryIntent::PreferenceInference);
        let mk = || vec![item("f1", "Alice", "e1", "preferences_tools", "honesty in friendships", 0.0, 4.0, 100, &["c1"])];
        let pref = pack_candidates(pref_query, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, true);
        assert_eq!(pref.packing.as_ref().unwrap().items_kept, 1, "dense 4.0 clears the 3.9 preference floor");
        let single = pack_candidates(SINGLE_QUERY, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, true);
        let sp = single.packing.as_ref().unwrap();
        assert_eq!(sp.dropped_by_relevance, 1, "dense 4.0 fails the strict 4.2 single-hop floor");
        assert_eq!(sp.items_kept, 0);
    }

    #[test]
    fn evidence_gap_gates_passage_covered_profiles() {
        // Covered control: every relevant item's citations are already inside
        // exclude_citations — zero evidence gap, whole profile gates out.
        let covered = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f1", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c-shared", "c-other"]),
        ], 80, &ProfilePackOptions {
            token_budget: Some(600),
            evidence_gap_only: true,
            exclude_citations: vec!["c-shared".to_string(), "c-other".to_string()],
            ..Default::default()
        }, true);
        let cp = covered.packing.as_ref().unwrap();
        assert_eq!(cp.gate_decision, "gated_out_no_evidence_gap");
        assert!(covered.entity_profiles.is_empty());
        assert_eq!(cp.dropped_by_passage_overlap, 1);

        // Net-new control: one citation outside the exclusion set — the
        // profile attaches with exactly the net-new evidence.
        let netnew = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f1", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c-shared", "c-fresh"]),
        ], 80, &ProfilePackOptions {
            token_budget: Some(600),
            evidence_gap_only: true,
            exclude_citations: vec!["c-shared".to_string()],
            ..Default::default()
        }, true);
        let np = netnew.packing.as_ref().unwrap();
        assert_eq!(np.gate_decision, "attached");
        assert_eq!(np.net_new_items_kept, 1);
        assert_eq!(netnew.status, "ok");
    }

    #[test]
    fn evidence_gap_drops_covered_siblings_except_list_intent() {
        // Non-list intents carry STRICTLY net-new evidence: the covered
        // sibling drops even though it is relevant.
        let candidates = || vec![
            item("f-new", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c-fresh"]),
            item("f-covered", "Alice", "e1", "places_travel", "Berlin", 1.0, 2.9, 99, &["c-covered"]),
        ];
        let single = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates(), 80, &ProfilePackOptions {
            token_budget: Some(600), evidence_gap_only: true,
            exclude_citations: vec!["c-covered".to_string()], ..Default::default()
        }, true);
        let sp = single.packing.as_ref().unwrap();
        assert_eq!(sp.dropped_by_passage_overlap, 1, "covered sibling drops on single-hop");
        assert_eq!(sp.items_kept, 1);

        // ListOrCount keeps covered siblings AFTER net-new items so a
        // multi-occurrence count is not artificially split — but net-new
        // still wins priority order.
        let list_query = "Which cities has Alice lived in?";
        assert_eq!(crate::search::plan::plan_query(list_query, 3).intent, crate::search::plan::QueryIntent::ListOrCount);
        let list = pack_candidates(list_query, "2026-01-15", candidates(), 80, &ProfilePackOptions {
            token_budget: Some(600), evidence_gap_only: true,
            exclude_citations: vec!["c-covered".to_string()], ..Default::default()
        }, true);
        let lp = list.packing.as_ref().unwrap();
        assert_eq!(lp.dropped_by_passage_overlap, 0, "list/count keeps covered siblings");
        assert_eq!(lp.items_kept, 2);
        assert_eq!(lp.net_new_items_kept, 1);

        // Fully-covered list control: every occurrence already retrieved —
        // the whole list gates out.
        let all_covered = pack_candidates(list_query, "2026-01-15", candidates(), 80, &ProfilePackOptions {
            token_budget: Some(600), evidence_gap_only: true,
            exclude_citations: vec!["c-covered".to_string(), "c-fresh".to_string()], ..Default::default()
        }, true);
        assert_eq!(all_covered.packing.as_ref().unwrap().gate_decision, "gated_out_no_evidence_gap");
    }

    #[test]
    fn zero_budget_gates_presql_and_empty_budget_decision() {
        assert_eq!(presql_gate_decision(SINGLE_QUERY, &ProfilePackOptions {
            token_budget: Some(0), ..Default::default()
        }), Some("gated_out_budget"));
        let gated = gated_pack_response(SINGLE_QUERY, "2026-01-15", "gated_out_budget", Some(0));
        assert_eq!(gated.status, "insufficient_context");
        assert!(gated.entity_profiles.is_empty());
        let p = gated.packing.as_ref().unwrap();
        assert_eq!(p.gate_decision, "gated_out_budget");
        assert_eq!(p.candidates_total, 0, "pre-SQL: zero store work happened");
    }

    #[test]
    fn intent_gate_short_circuits_profile_free_queries() {
        // A narrow single-fact lookup is structurally profile-free.
        assert_eq!(presql_gate_decision(SINGLE_QUERY, &ProfilePackOptions {
            intent_gate: true, ..Default::default()
        }), Some("gated_out_intent"));
        // An aggregate query passes the gate (no early exit).
        assert_eq!(presql_gate_decision("Which cities has Alice lived in?", &ProfilePackOptions {
            intent_gate: true, ..Default::default()
        }), None);
        let gated = gated_pack_response(SINGLE_QUERY, "2026-01-15", "gated_out_intent", None);
        assert_eq!(gated.packing.as_ref().unwrap().gate_decision, "gated_out_intent");
        assert_eq!(gated.packing.as_ref().unwrap().intent, "single");
    }

    #[test]
    fn whole_item_budget_never_truncates_text_or_citations() {
        // Three relevant net-new items, budget tuned so not all fit: every
        // survivor must be byte-complete with its full citation array, and
        // the measured envelope must respect the budget.
        let candidates = vec![
            item("f1", "Alice", "e1", "places_travel", "Paris the city of lights and long walks", 1.0, 3.0, 100, &["c1", "c1b"]),
            item("f2", "Alice", "e1", "places_travel", "Berlin with its long complicated compound nouns", 1.0, 2.9, 99, &["c2"]),
            item("f3", "Alice", "e1", "places_travel", "Rome", 1.0, 2.8, 98, &["c3", "c3b", "c3c"]),
        ];
        // Measured envelope costs for this fixture: one item ≈ 139 tokens
        // in-envelope, two ≈ 230 — budget 200 admits exactly the first.
        let budget = 200usize;
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates, 80, &ProfilePackOptions {
            token_budget: Some(budget), ..Default::default()
        }, true);
        let packing = out.packing.as_ref().unwrap();
        assert!(packing.estimated_tokens <= budget, "envelope respects budget: {} > {budget}", packing.estimated_tokens);
        assert!(packing.items_kept >= 1, "smaller items still pack when larger ones overflow");
        assert!(packing.dropped_by_budget >= 1, "overflow items counted");
        for item in packed_items(&out) {
            assert!(!item.citations.is_empty(), "surviving items carry complete citations");
            assert!(item.object.len() >= 4, "object text never truncated: {:?}", item.object);
        }
        // Budget-free control: everything fits.
        let free = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f1", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c1"]),
            item("f2", "Alice", "e1", "places_travel", "Berlin", 1.0, 2.9, 99, &["c2"]),
        ], 80, &ProfilePackOptions { evidence_gap_only: false, min_relevance: Some(0.0), ..Default::default() }, true);
        assert_eq!(free.packing.as_ref().unwrap().items_kept, 2);
    }

    #[test]
    fn display_name_collision_disambiguates_entities() {
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f1", "Paris", "e-paris-fr", "places_travel", " Seine riverbanks", 1.0, 3.0, 100, &["c1"]),
            item("f2", "Paris", "e-paris-tx", "places_travel", " the Texas courthouse", 1.0, 2.9, 99, &["c2"]),
        ], 80, &ProfilePackOptions { min_relevance: Some(0.0), ..Default::default() }, true);
        let names: Vec<&str> = out.entity_profiles.iter().map(|p| p.entity.as_str()).collect();
        assert_eq!(names.len(), 2);
        assert!(names.iter().all(|n| n.contains('[') && n.contains(']')), "colliding display names disambiguated: {names:?}");
        assert!(names.iter().any(|n| n.contains("e-paris-fr")), "{names:?}");
        // Single-entity control: no disambiguation noise.
        let one = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f1", "Paris", "e-paris-fr", "places_travel", "Seine", 1.0, 3.0, 100, &["c1"]),
        ], 80, &ProfilePackOptions { min_relevance: Some(0.0), ..Default::default() }, true);
        assert_eq!(one.entity_profiles[0].entity, "Paris");
    }

    #[test]
    fn min_relevance_override_replaces_intent_floor() {
        let candidates = vec![
            item("f1", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c1"]),
            item("f2", "Alice", "e1", "places_travel", "Berlin", 0.0, 0.2, 99, &["c2"]),
        ];
        // Override at 0.5: the weak item (score 0.2) drops even though the
        // intent floor is irrelevant once the override is set.
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates.clone(), 80, &ProfilePackOptions {
            min_relevance: Some(0.5), ..Default::default()
        }, true);
        assert_eq!(out.packing.as_ref().unwrap().dropped_by_relevance, 1);
        assert_eq!(out.packing.as_ref().unwrap().items_kept, 1);
        // Override at 0.0: everything survives the floor.
        let open = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates, 80, &ProfilePackOptions {
            min_relevance: Some(0.0), ..Default::default()
        }, true);
        assert_eq!(open.packing.as_ref().unwrap().items_kept, 2);
    }

    #[test]
    fn foreign_exclusion_tokens_match_nothing() {
        // Oracle safety at the pipeline level: exclusion ids/tokens that do
        // not correspond to any caller-visible candidate are indistinguishable
        // from random strings — counters are bit-identical.
        let mk = || vec![item("f1", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c1"])];
        let foreign = pack_candidates(SINGLE_QUERY, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600),
            exclude_fact_ids: vec!["foreign-beta-fact".to_string()],
            exclude_citations: vec!["foreign-beta-citation".to_string()],
            ..Default::default()
        }, true);
        let random = pack_candidates(SINGLE_QUERY, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600),
            exclude_fact_ids: vec!["random-nonexistent".to_string()],
            exclude_citations: vec!["random-nonexistent".to_string()],
            ..Default::default()
        }, true);
        assert_eq!(foreign.packing, random.packing, "foreign and random exclusions are indistinguishable");
        assert_eq!(foreign.status, random.status);
        assert_eq!(serde_json::to_string(&foreign.entity_profiles).unwrap(), serde_json::to_string(&random.entity_profiles).unwrap());
    }

    #[test]
    fn broad_trait_exception_applies_only_without_dense_overlap() {
        // Embedder-unavailable broad-trait ask: zero content overlap anywhere,
        // explicit trait phrasing → the floor is waived so entity-matched
        // items survive to the evidence-gap stage.
        let query = "Tell me everything about Alice";
        let mk = || vec![item("f1", "Alice", "e1", "activities_hobbies", "painting landscapes", 0.0, 0.0, 100, &["c1"])];
        let waived = pack_candidates(query, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, false);
        assert_eq!(waived.packing.as_ref().unwrap().items_kept, 1, "broad-trait exception waives the lexical floor in lexical-only mode");
        // Same query WITH an embedder: no exception — the unified floor applies.
        let dense_mode = pack_candidates(query, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, true);
        assert_eq!(dense_mode.packing.as_ref().unwrap().dropped_by_relevance, 1, "no exception when dense retrieval exists");
        // Non-trait narrow query, lexical-only: floor applies.
        let narrow = pack_candidates(SINGLE_QUERY, "2026-01-15", mk(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, false);
        assert_eq!(narrow.packing.as_ref().unwrap().dropped_by_relevance, 1);
    }

    #[test]
    fn empty_candidate_set_gates_out_empty() {
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", Vec::new(), 80, &ProfilePackOptions {
            token_budget: Some(600), ..Default::default()
        }, true);
        let p = out.packing.as_ref().unwrap();
        assert_eq!(p.gate_decision, "gated_out_empty");
        assert_eq!(p.candidates_total, 0);
        assert_eq!(out.status, "insufficient_context");
    }

    #[test]
    fn monoid_is_bit_identical_to_estimate_tokens_property() {
        // Exhaustive small-alphabet property: standalone construction,
        // pairwise concatenation at every split, and associativity on
        // triples — the algebra the incremental packer relies on.
        let alphabet = ['a', '!', ' '];
        let mut strings: Vec<String> = vec![String::new()];
        for len in 1..=4usize {
            let mut cur = vec![String::new()];
            for _ in 0..len {
                let mut next = Vec::new();
                for s in &cur {
                    for c in alphabet {
                        let mut ns = s.clone();
                        ns.push(c);
                        next.push(ns);
                    }
                }
                cur = next;
            }
            strings.extend(cur);
        }
        for a in &strings {
            assert_eq!(TokenMonoid::of(a).tokens(), estimate_tokens(a), "standalone {a:?}");
            for b in &strings {
                let direct = estimate_tokens(&format!("{a}{b}"));
                let via = TokenMonoid::of(a).concat(TokenMonoid::of(b)).tokens();
                assert_eq!(direct, via, "concat {a:?} + {b:?}");
            }
        }
        let tiny: Vec<&String> = strings.iter().filter(|s| s.len() <= 2).collect();
        for a in &tiny {
            for b in &tiny {
                for c in &tiny {
                    let direct = estimate_tokens(&format!("{a}{b}{c}"));
                    let left = TokenMonoid::of(a).concat(TokenMonoid::of(b)).concat(TokenMonoid::of(c)).tokens();
                    let right = TokenMonoid::of(a).concat(TokenMonoid::of(b).concat(TokenMonoid::of(c))).tokens();
                    assert_eq!(direct, left, "left-assoc {a:?}+{b:?}+{c:?}");
                    assert_eq!(direct, right, "right-assoc {a:?}+{b:?}+{c:?}");
                }
            }
        }
        // Multi-byte unicode control: non-ASCII letters join alnum runs.
        for s in ["héllo wörld", "café!", " test", "\u{1f600} emoji"] {
            assert_eq!(TokenMonoid::of(s).tokens(), estimate_tokens(s), "unicode standalone {s:?}");
        }
    }

    /// Reference whole-envelope trial packer — the pre-I5 quadratic
    /// implementation preserved verbatim inside the test module as the
    /// differential oracle. Production must select byte-identically while
    /// never paying this re-serialization cost.
    fn reference_pack_selection(
        remaining: &[PackItem],
        max_facts: usize,
        budget: usize,
        is_net_new: impl Fn(&PackItem) -> bool,
    ) -> Vec<bool> {
        let mut per_entity: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        let mut selected: Vec<&PackItem> = Vec::new();
        let mut accepted = vec![false; remaining.len()];
        for (idx, cand) in remaining.iter().enumerate() {
            let count = per_entity.get(cand.entity_id.as_str()).copied().unwrap_or(0);
            if count >= max_facts {
                continue;
            }
            let mut trial = selected.clone();
            trial.push(cand);
            let trial_tokens = estimate_tokens(&profiles_json(&render_selected(&trial)));
            if trial_tokens > budget {
                continue;
            }
            selected = trial;
            per_entity.insert(cand.entity_id.as_str(), count + 1);
            accepted[idx] = true;
        }
        let _ = is_net_new;
        accepted
    }

    fn differential_packing_matches_reference(
        query: &str,
        candidates: Vec<PackItem>,
        budget: usize,
    ) {
        // Production path.
        let out = pack_candidates(query, "2026-01-15", candidates.clone(), 80, &ProfilePackOptions {
            token_budget: Some(budget),
            min_relevance: Some(0.0),
            ..Default::default()
        }, true);
        // Oracle path: same global ordering rules, reference trial packer.
        let mut remaining = candidates;
        remaining.retain(|c| c.score >= 0.0);
        remaining.sort_by(|a, b| {
            // evidence_gap_only is off and exclude_citations is empty, so
            // every item is net-new and the net-new sort key is constant.
            b.score.total_cmp(&a.score)
                .then(b.valid_from_epoch.cmp(&a.valid_from_epoch))
                .then(a.fact_id.cmp(&b.fact_id))
                .then(a.entity_id.cmp(&b.entity_id))
        });
        let accepted = reference_pack_selection(&remaining, 200, budget, |_| true);
        let ref_selected: Vec<&PackItem> = remaining.iter().zip(&accepted).filter(|(_, a)| **a).map(|(c, _)| c).collect();
        let ref_profiles = render_selected(&ref_selected);
        let ref_json = profiles_json(&ref_profiles);
        let prod_json = profiles_json(&out.entity_profiles);
        assert_eq!(
            prod_json, ref_json,
            "packed profiles diverge from reference at budget {budget}\nprod: {prod_json}\nref:  {ref_json}"
        );
        let packing = out.packing.as_ref().unwrap();
        assert_eq!(packing.estimated_tokens, estimate_tokens(&ref_json), "token measurement diverges at budget {budget}");
        assert_eq!(packing.serialized_bytes, ref_json.len(), "byte measurement diverges at budget {budget}");
        assert!(packing.is_conserved(), "counter conservation: {packing:?}");
    }

    fn diverse_candidates() -> Vec<PackItem> {
        vec![
            item("f1", "Alice", "e1", "places_travel", "Paris the city of lights", 1.0, 3.0, 100, &["c1", "c1b"]),
            item("f2", "Alice", "e1", "places_travel", "Berlin with compound nouns", 1.0, 2.9, 99, &["c2"]),
            item("f3", "Alice", "e1", "activities_hobbies", "oil painting on weekends", 1.0, 2.8, 98, &["c3"]),
            item("f4", "Bob", "e2", "places_travel", "Rome in springtime", 1.0, 2.7, 97, &["c4"]),
            item("f5", "Alice", "e1", "work_projects", "the quarterly report", 1.0, 2.6, 96, &["c5"]),
        ]
    }

    #[test]
    fn differential_packing_is_bit_identical_to_reference() {
        // Single entity, multi-entity, display-name collision, multi-category,
        // tight budgets, and the 200-candidate high-budget workload.
        for budget in [1usize, 160, 200, 240, 300, 600, 32_768] {
            differential_packing_matches_reference(SINGLE_QUERY, diverse_candidates(), budget);
        }
        // Display-name collision: two entity ids sharing the name Paris.
        let collision = vec![
            item("f1", "Paris", "e-paris-fr", "places_travel", " Seine riverbanks", 1.0, 3.0, 100, &["c1"]),
            item("f2", "Paris", "e-paris-tx", "places_travel", " the Texas courthouse", 1.0, 2.9, 99, &["c2"]),
            item("f3", "Paris", "e-paris-fr", "events", " the flood of 1910", 1.0, 2.8, 98, &["c3", "c3b"]),
        ];
        for budget in [1usize, 160, 200, 240, 300, 600, 32_768] {
            differential_packing_matches_reference(SINGLE_QUERY, collision.clone(), budget);
        }
        // 200-candidate workload across three entities.
        let mut big = Vec::new();
        for i in 0..200usize {
            let (entity, eid) = match i % 3 {
                0 => ("Alice", "e1"),
                1 => ("Bob", "e2"),
                _ => ("Carol", "e3"),
            };
            let cat = CATEGORY_ORDER[i % CATEGORY_ORDER.len()];
            big.push(item(
                &format!("f{i}"), entity, eid, cat,
                &format!("object number {i} with some descriptive text"),
                1.0, 3.0 - (i as f64) * 0.001, 100 - (i as i64 % 50), &[&format!("citation-{i}")],
            ));
        }
        for budget in [600usize, 32_768] {
            differential_packing_matches_reference(SINGLE_QUERY, big.clone(), budget);
        }
    }

    #[test]
    fn evidence_gap_covered_sibling_never_attaches_without_net_new() {
        // I1 exact reproduction: short covered sibling fits the budget, long
        // net-new item does not — the profile must gate out rather than
        // attach covered-only content.
        let list_query = "Which cities has Alice visited?";
        assert_eq!(crate::search::plan::plan_query(list_query, 3).intent, crate::search::plan::QueryIntent::ListOrCount);
        let candidates = || vec![
            item("f-berlin", "Alice", "e1", "places_travel", "Berlin the city with very long descriptive text indeed and an extensive additional recounting of everything that happened during the long winter visit including museums galleries long walks along the river cafes theaters bookshops markets train rides across the sprawling districts and endless conversations about architecture history music and the shifting weather over the course of several unforgettable months spent exploring every corner", 1.0, 3.0, 200, &["c-fresh-long"]),
            item("f-paris", "Alice", "e1", "places_travel", "Paris", 1.0, 2.9, 100, &["c-covered"]),
        ];
        let mk_opts = |budget: usize| ProfilePackOptions {
            token_budget: Some(budget),
            evidence_gap_only: true,
            exclude_citations: vec!["c-covered".to_string()],
            min_relevance: Some(0.0),
            ..Default::default()
        };
        // Tight budgets: nothing attaches — zero net-new evidence survived.
        for budget in [1usize, 160, 200, 240] {
            let out = pack_candidates(list_query, "2026-01-15", candidates(), 80, &mk_opts(budget), true);
            let p = out.packing.as_ref().unwrap();
            assert_eq!(out.status, "insufficient_context", "budget {budget}");
            assert_eq!(p.gate_decision, "gated_out_budget", "budget {budget}: {p:?}");
            assert_eq!(p.items_kept, 0, "budget {budget}");
            assert_eq!(p.net_new_items_kept, 0, "budget {budget}");
            assert!(out.entity_profiles.is_empty(), "budget {budget}");
            assert_eq!(p.estimated_tokens, 0, "budget {budget}");
            assert!(p.is_conserved(), "budget {budget}: {p:?}");
        }
        // Mid budget: only the net-new item fits — attached with it alone.
        let mid = pack_candidates(list_query, "2026-01-15", candidates(), 80, &mk_opts(300), true);
        let mp = mid.packing.as_ref().unwrap();
        assert_eq!(mp.gate_decision, "attached", "{mp:?}");
        assert_eq!(mp.net_new_items_kept, 1);
        // Wide budget: net-new first, then the covered sibling joins it.
        let wide = pack_candidates(list_query, "2026-01-15", candidates(), 80, &mk_opts(600), true);
        let wp = wide.packing.as_ref().unwrap();
        assert_eq!(wp.gate_decision, "attached");
        assert_eq!(wp.items_kept, 2, "{wp:?}");
        assert_eq!(wp.net_new_items_kept, 1);
        assert!(wp.is_conserved());
    }

    #[test]
    fn shared_fact_across_entities_dedups_globally() {
        // I4: one relationship fact surfaced through both matched entities is
        // emitted once in its highest-priority placement — never consuming
        // double budget or inflating items_kept.
        let candidates = vec![
            item("f-shared", "Charlie", "e-charlie", "people_family", "knows Danielle well", 1.0, 3.0, 100, &["c1"]),
            item("f-shared", "Danielle", "e-danielle", "people_family", "knows Danielle well", 1.0, 2.9, 100, &["c1"]),
        ];
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates, 80, &ProfilePackOptions {
            token_budget: Some(600),
            min_relevance: Some(0.0),
            ..Default::default()
        }, true);
        let p = out.packing.as_ref().unwrap();
        assert_eq!(p.items_kept, 1, "{p:?}");
        assert_eq!(p.net_new_items_kept, 1);
        assert_eq!(p.dropped_by_duplicate_fact, 1);
        assert!(p.is_conserved(), "{p:?}");
        // The surviving placement is the higher-scored entity (Charlie).
        assert_eq!(out.entity_profiles.len(), 1);
        assert_eq!(out.entity_profiles[0].entity, "Charlie");
    }

    #[test]
    fn entity_cap_is_counted_and_conserved() {
        // I7: two eligible candidates on one entity with cap 1 — the second
        // lands in dropped_by_entity_cap and conservation stays exact.
        let candidates = vec![
            item("f1", "Alice", "e1", "places_travel", "Paris", 1.0, 3.0, 100, &["c1"]),
            item("f2", "Alice", "e1", "places_travel", "Berlin", 1.0, 2.9, 99, &["c2"]),
        ];
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates, 1, &ProfilePackOptions {
            token_budget: Some(600),
            min_relevance: Some(0.0),
            ..Default::default()
        }, true);
        let p = out.packing.as_ref().unwrap();
        assert_eq!(p.items_kept, 1, "{p:?}");
        assert_eq!(p.dropped_by_entity_cap, 1, "{p:?}");
        assert_eq!(p.candidates_total, 2);
        assert!(p.is_conserved(), "{p:?}");
    }


    #[test]
    fn chronological_ordering_and_category_grouping_survive_packing() {
        let out = pack_candidates(SINGLE_QUERY, "2026-01-15", vec![
            item("f-new", "Alice", "e1", "places_travel", "Berlin", 1.0, 3.0, 200, &["c2"]),
            item("f-old", "Alice", "e1", "places_travel", "Paris", 1.0, 2.9, 100, &["c1"]),
        ], 80, &ProfilePackOptions { min_relevance: Some(0.0), ..Default::default() }, true);
        let cat = &out.entity_profiles[0].categories[0];
        let epochs: Vec<&str> = cat.items.iter().map(|i| i.valid_from.as_str()).collect();
        // Presentation is chronological inside the category even though
        // selection priority was relevance-ordered.
        assert_eq!(epochs, vec!["2026-01-01", "2026-01-01"], "same-date fixture control");
        let objects: Vec<&str> = cat.items.iter().map(|i| i.object.as_str()).collect();
        assert_eq!(objects, vec!["Paris", "Berlin"], "epoch 100 precedes epoch 200: {objects:?}");
    }

    /// I5 latency probe (manual, release mode): 200-candidate workload under
    /// unlimited vs tight vs maximal budgets. Pre-monoid the maximal-budget
    /// arm was ~5x the unlimited arm because every candidate trial cloned and
    /// re-serialized the whole selection; post-monoid all three arms must sit
    /// in the same band. Run:
    ///   cargo test --release -p mem-core token_budget_latency_probe -- --ignored --nocapture
    #[test]
    #[ignore = "manual latency probe"]
    fn token_budget_latency_probe() {
        let candidates: Vec<PackItem> = (0..200)
            .map(|i| item(
                &format!("f-{i:03}"), "Alice", "e1", "places_travel",
                &format!("destination number {i} with enough descriptive detail to mimic a realistic object text"),
                1.0, 3.0 - i as f64 * 0.001, 100 + i, &["c1"],
            ))
            .collect();
        let mut report = Vec::new();
        for (label, budget) in [("unlimited", None), ("budget-600", Some(600usize)), ("budget-32768", Some(32_768usize))] {
            // Warmup, then best-of-15 to damp scheduler noise.
            for _ in 0..3 {
                let _ = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates.clone(), 80, &ProfilePackOptions {
                    token_budget: budget, min_relevance: Some(0.0), ..Default::default()
                }, true);
            }
            let mut best = f64::MAX;
            let mut total = 0.0;
            for _ in 0..15 {
                let t = std::time::Instant::now();
                let out = pack_candidates(SINGLE_QUERY, "2026-01-15", candidates.clone(), 80, &ProfilePackOptions {
                    token_budget: budget, min_relevance: Some(0.0), ..Default::default()
                }, true);
                let ms = t.elapsed().as_secs_f64() * 1000.0;
                best = best.min(ms);
                total += ms;
                std::hint::black_box(&out);
            }
            report.push((label, best, total / 15.0));
        }
        // Pre-fix baseline: the quadratic whole-envelope reference trial
        // packer over the same 200-candidate workload at budget 32768.
        let remaining: Vec<PackItem> = candidates.clone();
        let mut best_ref = f64::MAX;
        let mut total_ref = 0.0;
        for _ in 0..15 {
            let t = std::time::Instant::now();
            let accepted = reference_pack_selection(&remaining, 80, 32_768, |_| true);
            let ms = t.elapsed().as_secs_f64() * 1000.0;
            best_ref = best_ref.min(ms);
            total_ref += ms;
            std::hint::black_box(&accepted);
        }
        println!("\nI5 200-candidate packing latency (release, best/mean of 15):");
        for (label, best, mean) in &report {
            println!("  {label:<14} best {best:>7.2} ms   mean {mean:>7.2} ms");
        }
        println!("  {:<14} best {:>7.2} ms   mean {:>7.2} ms   (pre-fix quadratic reference, budget 32768)",
            "reference", best_ref, total_ref / 15.0);
        let monoid_32768 = report.iter().find(|(l, _, _)| *l == "budget-32768").map(|(_, b, _)| *b).unwrap_or(1.0);
        println!("  speedup at budget 32768: {:.1}x", best_ref / monoid_32768.max(0.001));
    }
}
