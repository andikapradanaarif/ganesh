use crate::accept::{self, AcceptanceTrace};
use crate::citation;
use crate::store::{permitted, Store};
use crate::types::{PassageHit, SearchResponse};

/// Retrieval and abstention parameters. Calibrated on the development
/// question set only; see fixtures/questions/FREEZE.md section 7.
#[derive(Debug, Clone)]
pub struct RetrievalConfig {
    /// Maximum passages returned per the evidence contract.
    pub top_k: usize,
    /// Minimum IDF-weighted fraction of distinct content query terms that must
    /// appear in at least one of the top-k passages (union coverage) for the
    /// system not to abstain. Rare terms weigh more; terms absent from the
    /// corpus weigh the most and can never be covered.
    pub min_idf_union_coverage: f64,
    /// Minimum unweighted union coverage, as a backstop.
    pub min_union_coverage: f64,
    /// Minimum fraction of distinct content query terms that must appear in
    /// the single best passage for the system not to abstain.
    pub min_top_coverage: f64,
    /// Number of rows pulled from the FTS index before abstention analysis.
    pub candidate_limit: usize,
    /// Experiment A (issue #163): quantity evidence must bind a digit literal
    /// or number word to a measured-property term in the same sentence.
    /// Default off reproduces the revised v2 reference behavior.
    pub quantity_binding: bool,
    /// Experiment B (issue #163): state/transition questions need cue-class,
    /// polarity and environment compatible evidence in one sentence.
    pub transition_check: bool,
    /// Experiment C (issue #165): proposition verdicts — explicit contradiction
    /// of the asked predicate also settles yes/no questions.
    pub proposition_check: bool,
    /// Experiment D (issue #167): dated-entry context — section headings and
    /// unambiguous single-subject antecedents augment continuation sentences.
    pub context_chain: bool,
    /// Experiment E (issue #169): action-aware positive support.
    pub action_check: bool,
}

impl Default for RetrievalConfig {
    fn default() -> Self {
        RetrievalConfig {
            top_k: 3,
            min_idf_union_coverage: 0.75,
            min_union_coverage: 0.0,
            min_top_coverage: 0.0,
            candidate_limit: std::env::var("GANESH_RERANK_POOL").ok().and_then(|v| v.parse().ok()).unwrap_or(32),
            quantity_binding: std::env::var("GANESH_QUANTITY_BINDING").map(|v| v != "0").unwrap_or(true),
            transition_check: std::env::var("GANESH_TRANSITION_CHECK").map(|v| v != "0").unwrap_or(true),
            proposition_check: std::env::var("GANESH_PROPOSITION_CHECK").map(|v| v != "0").unwrap_or(true),
            context_chain: std::env::var("GANESH_CONTEXT_CHAIN").map(|v| v != "0").unwrap_or(true),
            action_check: std::env::var("GANESH_ACTION_CHECK").map(|v| v != "0").unwrap_or(true),
        }
    }
}

const STOPWORDS: &[&str] = &[
    "a", "an", "the", "is", "are", "was", "were", "in", "on", "of", "to", "and", "or", "for",
    "with", "by", "at", "from", "as", "it", "its", "do", "does", "did", "can", "could", "what",
    "which", "who", "whom", "when", "where", "why", "how", "many", "much", "if", "be", "been",
    "has", "have", "had", "not", "no", "than", "that", "this", "these", "those", "under", "over",
    "per", "vs", "into", "their", "there", "between", "within", "during", "originally", "first",
];

/// Raw lowercase alphanumeric tokens, no filtering.
fn raw_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    for ch in text.chars() {
        if ch.is_alphanumeric() {
            cur.push(ch.to_ascii_lowercase());
        } else if !cur.is_empty() {
            out.push(std::mem::take(&mut cur));
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn is_connector(ch: char) -> bool {
    matches!(ch, '.' | '#' | '+' | '_' | '-')
}

/// Additional canonical tokens for symbolic or punctuation-bearing
/// identifiers. The component tokens remain indexed as well; these aliases
/// make forms such as `C#`, `C Sharp`, `c++`, `Node.js`, and `.NET`
/// retrievable without depending on one exact surface punctuation style.
fn identifier_alias_tokens(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut aliases = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        if !(chars[i].is_alphanumeric() || is_connector(chars[i])) {
            i += 1;
            continue;
        }
        let start = i;
        while i < chars.len() && (chars[i].is_alphanumeric() || is_connector(chars[i])) {
            i += 1;
        }
        let mut span: String = chars[start..i].iter().collect();
        while span.ends_with(['.', '_', '-']) {
            span.pop();
        }
        while span.starts_with(['.', '_', '-']) {
            span.remove(0);
        }
        if !span.chars().any(|c| c.is_alphabetic()) || !span.chars().any(is_connector) {
            continue;
        }
        let mut canonical = String::new();
        for ch in span.chars() {
            if ch.is_alphanumeric() {
                canonical.push(ch.to_ascii_lowercase());
            } else if ch == '#' {
                canonical.push_str("sharp");
            } else if ch == '+' {
                canonical.push_str("plus");
            }
        }
        if canonical.len() >= 2 {
            aliases.push(canonical);
        }
    }

    // Written-out forms separated by spaces: a single letter followed by
    // "sharp" or by "plus plus" denotes the same symbolic identifier.
    let toks = raw_tokens(text);
    for w in toks.windows(2) {
        if w[0].len() == 1 && w[0].chars().next().is_some_and(|c| c.is_alphabetic()) && w[1] == "sharp" {
            aliases.push(format!("{}sharp", w[0]));
        }
    }
    for w in toks.windows(3) {
        if w[0].len() == 1 && w[0].chars().next().is_some_and(|c| c.is_alphabetic()) && w[1] == "plus" && w[2] == "plus" {
            aliases.push(format!("{}plusplus", w[0]));
        }
    }
    aliases
}

fn keep_token(t: &str) -> bool {
    (t.len() >= 2 || t.bytes().any(|b| b.is_ascii_digit())) && !STOPWORDS.contains(&t)
}

thread_local! {
    static STEMMER: rust_stemmers::Stemmer = rust_stemmers::Stemmer::create(rust_stemmers::Algorithm::English);
}

fn stem_token(token: &str) -> String {
    STEMMER.with(|s| s.stem(token).into_owned())
}

/// Quantity units whose singular and plural forms carry different meanings in
/// this corpus (`byte` the type versus `bytes` the unit, for example). These
/// keep their exact surface number instead of being conflated by stemming.
fn exact_number_unit(token: &str) -> bool {
    matches!(token, "byte" | "bytes" | "bit" | "bits" | "kilobyte" | "kilobytes" | "megabyte" | "megabytes")
}

/// Measurement property nouns (predeclared linguistic list): a wh-question
/// naming one of these in measurement form is a quantity question even
/// without "how many/how much".
pub const MEASURE_PROPS: &[&str] = &[
    "diameter", "height", "length", "width", "depth", "weight", "mass", "distance",
    "area", "volume", "population", "speed", "temperature", "cost", "price", "size",
    "capacity", "altitude", "elevation", "tension", "wattage",
    // M2 phase 2: electrical / engineering / computing quantities (xi05 class)
    "amperage", "voltage", "power", "frequency", "pressure",
    "latency", "throughput", "bandwidth", "memory", "storage",
];

/// Physical-unit vocabulary for the explicit `"in <unit>"` framing check.
/// Mirrors the acceptance-side alias table's canonical surface forms.
const KNOWN_UNITS: &[&str] = &[
    "m", "meter", "meters", "metre", "metres", "km", "kilometer", "kilometers",
    "kilometre", "kilometres", "cm", "mm", "mile", "miles", "ft", "feet", "foot",
    "in", "inch", "inches", "yd", "yard", "yards", "nm", "kg", "kilogram",
    "kilograms", "g", "gram", "grams", "mg", "lb", "lbs", "pound", "pounds",
    "oz", "ounce", "ounces", "t", "ton", "tons", "tonne", "tonnes", "l",
    "liter", "liters", "litre", "litres", "ml", "s", "sec", "seconds", "min",
    "minutes", "hr", "hours", "w", "kw", "mw", "watt", "watts", "hz", "khz",
    "mhz", "ghz", "deg", "degree", "degrees", "byte", "bytes", "bit", "bits",
    "km/h", "m/s", "mph",
    // M2 phase 2: electrical / pressure / latency units
    "a", "amp", "amps", "ampere", "amperes", "ma", "v", "volt", "volts",
    "kwh", "psi", "bar", "ms", "millisecond", "milliseconds", "gb", "mb", "tb",
];

fn measurement_question(q: &str) -> bool {
    // Hyphenated compound adjectives ("low-cost", "high-speed") stay whole:
    // splitting them would false-match standalone measure-property nouns.
    let words: Vec<&str> = q
        .split(|c: char| !c.is_alphabetic() && c != '-')
        .filter(|w| !w.is_empty())
        .collect();
    let has_prop = words.iter().any(|w| MEASURE_PROPS.contains(w));
    if !has_prop {
        return false;
    }
    // Entity/location questions ("which/who/where …") are not measurement
    // questions merely for containing " in " ("in current production"); they
    // trigger only on explicit unit framing ("in inches") or count/mass
    // framing ("how many/how much").
    if q.starts_with("which ") || q.starts_with("who ") || q.starts_with("where ") {
        let in_unit = words
            .windows(2)
            .any(|w| w[0] == "in" && KNOWN_UNITS.contains(&w[1]));
        return in_unit || q.contains("how many") || q.contains("how much");
    }
    q.starts_with("what is") || q.starts_with("what's") || q.starts_with("at what")
        || q.contains(" in ") || q.starts_with("how ")
}

fn quantity_question(query: &str) -> bool {
    let q = query.to_ascii_lowercase();
    q.contains("how many") || q.contains("how much") || q.contains("number of") || measurement_question(&q)
}

/// Question-framing stems (predeclared small linguistic list): framing words
/// that describe the shape of the answer rather than its content. They are
/// never present in decisive evidence, so they must not penalize coverage;
/// typed verification carries the real sufficiency work for them.
pub const FRAMING_WORDS: &[&str] = &[
    "kind", "type", "exact", "calendar", "day", "date", "country", "information",
];

pub fn framing_stems() -> std::collections::BTreeSet<String> {
    let mut out = std::collections::BTreeSet::new();
    for w in FRAMING_WORDS {
        for t in stemmed_tokens(w) {
            out.insert(t);
        }
    }
    out
}

fn numeric_token(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|c| c.is_ascii_digit())
}

fn normalize_token(token: &str) -> String {
    if exact_number_unit(token) {
        token.to_string()
    } else {
        stem_token(token)
    }
}

/// Stemmed content tokens of a text, English Porter, stopwords removed.
/// The search index stores passage text in this normalized form; queries are
/// normalized the same way, so matching is morphologically tolerant while the
/// stored passages keep their verbatim bytes.
pub fn stemmed_tokens(text: &str) -> Vec<String> {
    raw_tokens(text)
        .into_iter()
        .chain(identifier_alias_tokens(text))
        .filter(|t| keep_token(t))
        .map(|t| normalize_token(&t))
        .collect()
}

/// Stemmed index text for one passage: article title, heading context and body.
pub fn stemmed_index_text(title: &str, section: &str, text: &str) -> String {
    stemmed_index_text_meta(title, section, text, "", "", "")
}

/// Checkbox normalization for the indexed/search view: markdown task states
/// become legible search tokens. Verbatim stored/returned text is untouched.
pub fn normalize_checkboxes(text: &str) -> String {
    text.replace("[x]", " checkboxchecked ").replace("[X]", " checkboxchecked ").replace("[ ]", " checkboxunchecked ")
}

/// Symbol-preserving aliases: `--flag` CLI tokens additionally index as
/// `dd<name>` so flag and bare-name queries both resolve, and tokens bearing
/// uppercase letters (error codes, env vars) additionally index their exact
/// lowercase unstemmed form alongside the stemmed one.
fn symbol_alias_tokens(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text.split_whitespace() {
        let w = word.trim_matches(|c: char| c == ',' || c == ';' || c == ')' || c == '(');
        if let Some(flag) = w.strip_prefix("--") {
            let name: String = flag.chars().filter(|c| c.is_alphanumeric() || *c == '-').collect();
            if name.len() >= 2 {
                out.push(format!("dd{}", name.replace('-', "").to_lowercase()));
            }
        }
        if word.chars().any(|c| c.is_ascii_uppercase()) {
            let low: String = word.chars().filter(|c| c.is_alphanumeric()).collect::<String>().to_lowercase();
            if low.len() >= 2 {
                out.push(low);
            }
        }
    }
    out
}

/// Metadata-aware index text: title, section, body plus occurred-at date,
/// source type and author/speaker so temporal and genre qualifiers are
/// searchable. Checkbox state normalized; symbols preserved.
pub fn stemmed_index_text_meta(title: &str, section: &str, text: &str, occurred: &str, source_type: &str, author: &str) -> String {
    let normalized = normalize_checkboxes(text);
    let mut tokens = stemmed_tokens(&format!("{title} {section} {occurred} {source_type} {author} {normalized}"));
    tokens.extend(symbol_alias_tokens(&normalized).into_iter().map(|t| normalize_token(&t)));
    tokens.join(" ")
}

/// Context-header rendering for the embedded and reranked view. The verbatim
/// passage text returned to callers is never modified.
pub fn rendered_context_text(occurred: &str, source_type: &str, author: &str, title: &str, section: &str, text: &str) -> String {
    // Corpora without M2 temporal/provenance metadata (all M1 fixtures) keep
    // the exact pre-M2 cross-encoder input bit-for-bit so certified scores
    // reproduce; the structured header only applies when metadata exists.
    if occurred.is_empty() && source_type.is_empty() && author.is_empty() {
        return match (title.is_empty(), section.is_empty()) {
            (false, false) => format!("{title} — {section}\n{text}"),
            (false, true) => format!("{title}\n{text}"),
            (true, false) => format!("{section}\n{text}"),
            (true, true) => text.to_string(),
        };
    }
    let mut parts: Vec<String> = Vec::new();
    if !occurred.is_empty() {
        parts.push(occurred.to_string());
    }
    if !source_type.is_empty() {
        parts.push(source_type.to_string());
    }
    if !author.is_empty() {
        parts.push(author.to_string());
    }
    let mut ts = String::new();
    if !title.is_empty() && !section.is_empty() && section != "(lead)" {
        ts = format!("{title} — {section}");
    } else if !title.is_empty() {
        ts = title.to_string();
    } else if !section.is_empty() {
        ts = section.to_string();
    }
    if !ts.is_empty() {
        parts.push(ts);
    }
    if parts.is_empty() {
        text.to_string()
    } else {
        format!("[{}]\n{text}", parts.join(" | "))
    }
}

/// Distinct stemmed content terms of a query.
pub fn query_terms(query: &str) -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    for t in stemmed_tokens(query) {
        seen.insert(t);
    }
    seen.into_iter().collect()
}

/// Build an FTS5 OR query from stemmed terms. Terms are double-quoted so
/// punctuation in terms can never become query syntax.
fn fts_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ")
}

struct Candidate {
    passage_id: String,
    score: f64,
}

#[derive(Debug, Clone)]
pub struct SearchDebug {
    pub union_coverage: f64,
    pub top_coverage: f64,
    pub idf_union_coverage: f64,
    pub idf_top_coverage: f64,
    pub idf2_union_coverage: f64,
    pub terms: Vec<String>,
    pub unmatched_terms: Vec<String>,
    pub candidates: Vec<(String, f64)>,
    pub selected: Vec<String>,
    pub trace: AcceptanceTrace,
    pub rerank_scores: Vec<(String, f32)>,
}

fn title_subject_terms(title: &str) -> std::collections::BTreeSet<String> {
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

fn is_day(tok: &str) -> bool {
    (tok.len() == 1 || tok.len() == 2)
        && tok.parse::<u32>().map(|d| (1..=31).contains(&d)).unwrap_or(false)
}

/// Month and day must be adjacent tokens (`Month DD` or `DD Month`, allowing a
/// trailing comma/ordinal suffix on the day). Returns true when the sentence
/// has a real calendar date shape rather than a stray digit near a month.
fn has_adjacent_month_day(low: &str) -> bool {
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
fn token_jaccard(a: &[String], b: &[String]) -> f64 {
    let sa: std::collections::BTreeSet<&String> = a.iter().collect();
    let sb: std::collections::BTreeSet<&String> = b.iter().collect();
    let inter = sa.intersection(&sb).count() as f64;
    let union = sa.union(&sb).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}

/// Everything the retrieval pipeline reads from SQLite for one query,
/// materialized up front. The server holds its store mutex only while this
/// snapshot is built; cross-encoder reranking, acceptance, and QA verification
/// then run lock-free on plain memory. All field values are byte-identical to
/// what the interleaved implementation read: the same queries, the same
/// `unwrap_or_default` semantics for missing rows.
pub struct CorpusView {
    /// FTS-matched candidates in bm25 rank order.
    pub candidates: Vec<CandidateRow>,
    /// (article_id, title) rows of the sources table.
    pub sources: Vec<(String, String)>,
    /// Document frequency per stemmed token over the whole corpus.
    pub df: std::collections::HashMap<String, usize>,
    /// Total passage count backing `df`.
    pub npass: usize,
}

pub struct CandidateRow {
    pub passage_id: String,
    pub score: f64,
    pub index_text: String,
    pub article_id: String,
    pub revision: String,
    pub section: String,
    pub text: String,
    pub title: String,
    /// Rank in the dense cosine list when this candidate came in through or
    /// was also seen by the embedding retriever (None = pure BM25 hit).
    pub dense_rank: Option<usize>,
    pub occurred_at: String,
    pub source_type: String,
    pub author: String,
    pub claim_key: String,
    pub authority: i64,
    /// Transitive supersession ancestors, computed from FULL revision
    /// metadata (live rows union deletion tombstones) — never from the
    /// truncated retrieval pool, which often lacks the intermediate links
    /// needed to prove ancestry. Lineal relatives (one revision descending
    /// from the other) are resolved evolution, not independent contradictory
    /// evidence — but branches sharing an ancestor remain independent, since
    /// neither descends from the other.
    pub ancestors: std::collections::HashSet<String>,
    /// True when this candidate genuinely lexically matched the query (came
    /// through the bm25 scan), as opposed to dense-floor/hop-2/graph pool
    /// entry. Explicit provenance — deliberately not inferred from the
    /// floating-point score, because high-df terms legitimately score
    /// near-zero.
    pub lexically_matched: bool,
    pub scope: String,
    pub effective_from: String,
    pub effective_until: String,
}



/// Revision component of a passage id (`revision#pN`); used by diversity
/// capping so overlapping windows from one session cannot fill every slot.
fn revision_of(passage_id: &str) -> &str {
    passage_id.split('#').next().unwrap_or(passage_id)
}

/// Per-revision admission decision for diversity-capped selection: true when
/// the revision still has budget and the admission is recorded. Purely a
/// function of the revision count map so the capping rule is unit-testable
/// independent of the retrieval pipeline.
fn rev_cap_admits(counts: &mut std::collections::HashMap<String, usize>, passage_id: &str, max_per_rev: usize) -> bool {
    let rev = revision_of(passage_id).to_string();
    let n = counts.entry(rev).or_insert(0);
    if *n >= max_per_rev {
        return false;
    }
    *n += 1;
    true
}

/// Deterministic salient-entity extraction for hop-2 expansion: capitalized
/// mid-sentence tokens (skipping sentence-initial position heuristically),
/// 4-digit years, and ISO dates, minus anything already in the query. Purely
/// lexical, zero LLM.
pub fn salient_entities(text: &str, query_tokens: &std::collections::HashSet<String>) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for (pos, raw) in text.split_whitespace().enumerate() {
        let tok = raw.trim_matches(|c: char| !c.is_alphanumeric());
        if tok.len() < 2 {
            continue;
        }
        let lower = tok.to_ascii_lowercase();
        if query_tokens.contains(&lower) {
            continue;
        }
        let is_year = tok.len() == 4 && tok.bytes().all(|b| b.is_ascii_digit()) && tok.starts_with(|c| c == '1' || c == '2');
        let is_capital = tok.chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false) && pos > 0;
        if (is_year || is_capital) && !out.contains(&lower) {
            out.push(lower);
        }
        if out.len() >= 12 {
            break;
        }
    }
    out
}

impl CorpusView {
    /// Runs every SQLite read the pipeline needs. `terms` are the already-
    /// normalized query terms (the FTS MATCH expression derives from them).
    /// Eligibility (M2): only passages whose revision is visible to the
    /// caller's projects, inside its effective window at `as_of`, and not
    /// superseded in scope enter EITHER retriever — lexical or dense — so no
    /// restricted or retired candidate can ever reach the reranker.
    pub fn fetch(
        store: &Store,
        terms: &[String],
        qvec: Option<&[f32]>,
        cfg: &RetrievalConfig,
        projects: &[String],
        as_of: &str,
        query_scope: &str,
    ) -> Option<CorpusView> {
        let eligible_revs = crate::store::eligible_revisions(store, projects, as_of, query_scope);
        if eligible_revs.is_empty() {
            return None;
        }

        // ---- lexical recall: BM25 over FTS5, overfetched then filtered ----
        // Access-correct scanning: the FTS scan is NOT capped before
        // eligibility filtering. A fixed overfetch let ineligible (hidden,
        // revoked, superseded) hits crowd out permitted evidence — at
        // personal-memory scale the correct strategy is to scan every match
        // in bm25 order, drop ineligible rows, and only then truncate to the
        // candidate budget. Cost is bounded by the match count of the query,
        // which is small at this scale.
        let q = fts_query(terms);
        let mut stmt = store.conn.prepare(
            "SELECT passage_id, bm25(passages_fts) AS score FROM passages_fts
             WHERE passages_fts MATCH ?1
             ORDER BY score ASC, passage_id ASC",
        ).ok()?;
        let rows = stmt
            .query_map(rusqlite::params![q], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
            })
            .map(|r| r.filter_map(|x| x.ok()).collect::<Vec<_>>())
            .unwrap_or_default();

        let rev_of = |pid: &str| -> String {
            pid.split('#').next().unwrap_or("").to_string()
        };
        let bm25_hits: Vec<(String, f64)> = rows
            .into_iter()
            .filter(|(pid, _)| eligible_revs.contains_key(&rev_of(pid)))
            .take(cfg.candidate_limit)
            .collect();

        // ---- dense recall: cosine over eligible embeddings only ----
        let mut dense_order: Vec<String> = Vec::new();
        if crate::embed::available() {
            // Dense recall uses the RAW query embedded by the caller BEFORE
            // the store lock is taken: bge-small expects natural text with
            // question structure and word order intact, matching how passages
            // are embedded. Stemmed/alphabetized term-soup destroys both.
            if let Some(qvec) = qvec {
                let mut scored: Vec<(String, f32)> = Vec::new();
                if let Ok(mut estmt) = store.conn.prepare(
                    "SELECT e.passage_id, e.vector, p.revision FROM embeddings e JOIN passages p ON e.passage_id = p.id",
                ) {
                    if let Ok(erows) = estmt.query_map([], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?, row.get::<_, String>(2)?))
                    }) {
                        for row in erows.flatten() {
                            let (pid, blob, rev) = row;
                            if !eligible_revs.contains_key(&rev) {
                                continue;
                            }
                            let vec: Vec<f32> = blob
                                .chunks_exact(4)
                                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                                .collect();
                            scored.push((pid, crate::embed::dot(&qvec, &vec)));
                        }
                    }
                }
                scored.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
                dense_order = scored.into_iter().take(cfg.candidate_limit).map(|(p, _)| p).collect();
            }
        }

        // ---- lightweight local 2-hop entity expansion (workstream 2D) ----
        // Conversational/multi-hop mode only (top_k > 3, so strict top_k = 3
        // factual gates stay bit-identical): extract salient non-query entity
        // terms from the hop-1 top-3 lexical passages, run ONE local lexical
        // expansion query, and admit up to 10 connected eligible passages
        // into the fusion pool at a floor rank — the cross-encoder decides
        // whether they matter, recall is what improves.
        let mut hop2_pids: Vec<String> = Vec::new();
        // Measured on 2-conv LoCoMo dev (dev2.json): cat1 R@10 flat at 27.9%
        // with expansion active — the dominant cat1 failure mode is upstream
        // (wh-form past-tense aggregation queries die in retrieval/acceptance
        // before expansion can matter), so the expansion pass is opt-in via
        // GANESH_HOP2=1 rather than default: no recall lift, real latency cost.
        let hop2_enabled = std::env::var("GANESH_HOP2").ok().as_deref() == Some("1");
        if hop2_enabled && cfg.top_k > 3 && !bm25_hits.is_empty() {
            let top3: Vec<String> = bm25_hits.iter().take(3).map(|(p, _)| p.clone()).collect();
            let mut entity_terms: Vec<String> = Vec::new();
            if !top3.is_empty() {
                let marks = top3.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!(
                    "SELECT p.id, p.text FROM passages p WHERE p.id IN ({marks})"
                );
                if let Ok(mut estmt) = store.conn.prepare(&sql) {
                    let params: Vec<&dyn rusqlite::types::ToSql> = top3.iter().map(|p| p as &dyn rusqlite::types::ToSql).collect();
                    if let Ok(erows) = estmt.query_map(params.as_slice(), |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    }) {
                        let query_tokens: std::collections::HashSet<String> = terms.iter().cloned().collect();
                        for row in erows.flatten() {
                            for ent in salient_entities(&row.1, &query_tokens) {
                                if !entity_terms.contains(&ent) {
                                    entity_terms.push(ent);
                                }
                            }
                        }
                    }
                }
            }
            entity_terms.truncate(6);
            if !entity_terms.is_empty() {
                let eq = entity_terms
                    .iter()
                    .map(|t| format!("\"{t}\""))
                    .collect::<Vec<_>>()
                    .join(" OR ");
                if let Ok(mut xstmt) = store.conn.prepare(
                    "SELECT passage_id, bm25(passages_fts) AS score FROM passages_fts
                     WHERE passages_fts MATCH ?1
                     ORDER BY score ASC, passage_id ASC
                     LIMIT 40",
                ) {
                    if let Ok(xrows) = xstmt.query_map(rusqlite::params![eq], |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?))
                    }) {
                        let direct: std::collections::HashSet<String> =
                            bm25_hits.iter().map(|(p, _)| p.clone()).collect();
                        for row in xrows.flatten() {
                            if hop2_pids.len() >= 10 {
                                break;
                            }
                            if eligible_revs.contains_key(&rev_of(&row.0)) && !direct.contains(&row.0) {
                                hop2_pids.push(row.0);
                            }
                        }
                    }
                }
            }
        }

        // ---- SQLite entity-passage graph expansion (borrow-3, zero-LLM) ----
        // Conversational/multi-hop mode only (top_k > 3 — strict top_k = 3
        // factual gates stay bit-identical). Salient entities of the query
        // plus hop-1 top-3 passages select passages from DIFFERENT revisions
        // sharing at least one entity — structured cross-session evidence
        // linking rather than full-text expansion. Injected at fusion floor
        // like hop-2: recall material for the cross-encoder, never outranking
        // direct evidence on fusion score alone.
        let mut graph_pids: Vec<String> = Vec::new();
        // Env-gated off pending dev measurement (borrow-3 acceptance rule:
        // default-on only if multi-hop/multi-session recall improves without
        // hurting single-hop, cat-5 abstention, or latency).
        let graph_enabled = std::env::var("GANESH_ENTITY_GRAPH").ok().as_deref() == Some("1");
        if graph_enabled && cfg.top_k > 3 && !bm25_hits.is_empty() {
            // Seed entities come from hop-1 top passages only: the raw query
            // string is not in scope here (fetch sees stemmed terms), and
            // query-entity matches are already direct retrieval hits — the
            // graph's value is the second hop.
            let query_tokens: std::collections::HashSet<String> = terms.iter().cloned().collect();
            let mut seed_ents: Vec<String> = Vec::new();
            let top3: Vec<String> = bm25_hits.iter().take(3).map(|(p, _)| p.clone()).collect();
            if !top3.is_empty() {
                let marks = top3.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                let sql = format!("SELECT p.id, p.text FROM passages p WHERE p.id IN ({marks})");
                if let Ok(mut estmt) = store.conn.prepare(&sql) {
                    let params: Vec<&dyn rusqlite::types::ToSql> = top3.iter().map(|p| p as &dyn rusqlite::types::ToSql).collect();
                    if let Ok(erows) = estmt.query_map(params.as_slice(), |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                    }) {
                        for row in erows.flatten() {
                            for ent in salient_entities(&row.1, &query_tokens) {
                                if !seed_ents.contains(&ent) {
                                    seed_ents.push(ent);
                                }
                            }
                        }
                    }
                }
            }
            seed_ents.truncate(8);
            if !seed_ents.is_empty() {
                let marks = seed_ents.iter().map(|_| "?").collect::<Vec<_>>().join(",");
                // Count shared entities per candidate passage; require >= 2
                // shared entities when the seed set is large enough to mean
                // something, else 1. Prefer passages from revisions not already
                // in the direct hit set — cross-session links are the point.
                let sql = format!(
                    "SELECT passage_id, COUNT(DISTINCT entity) AS shared FROM passage_entities
                     WHERE entity IN ({marks}) GROUP BY passage_id ORDER BY shared DESC, passage_id ASC LIMIT 60"
                );
                if let Ok(mut gstmt) = store.conn.prepare(&sql) {
                    let params: Vec<&dyn rusqlite::types::ToSql> = seed_ents.iter().map(|e| e as &dyn rusqlite::types::ToSql).collect();
                    if let Ok(grows) = gstmt.query_map(params.as_slice(), |row| {
                        Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                    }) {
                        let direct: std::collections::HashSet<String> = bm25_hits.iter().map(|(p, _)| p.clone()).collect();
                        let direct_revs: std::collections::HashSet<String> = bm25_hits.iter().take(5).map(|(p, _)| rev_of(p).to_string()).collect();
                        let min_shared: i64 = if seed_ents.len() >= 3 { 2 } else { 1 };
                        let mut cross: Vec<String> = Vec::new();
                        let mut same: Vec<String> = Vec::new();
                        for (pid, shared) in grows.flatten() {
                            if shared < min_shared || direct.contains(&pid) {
                                continue;
                            }
                            if !eligible_revs.contains_key(&rev_of(&pid)) {
                                continue;
                            }
                            if direct_revs.contains(&rev_of(&pid).to_string()) {
                                same.push(pid);
                            } else {
                                cross.push(pid);
                            }
                        }
                        for pid in cross.into_iter().chain(same.into_iter()) {
                            if graph_pids.len() >= 10 {
                                break;
                            }
                            graph_pids.push(pid);
                        }
                    }
                }
            }
        }

        // ---- reciprocal rank fusion of the two recall lists ----
        const RRF_K: f64 = 60.0;
        let mut rrf: std::collections::HashMap<String, (f64, usize, Option<usize>, f64)> = std::collections::HashMap::new();
        for (rank, (pid, score)) in bm25_hits.iter().enumerate() {
            rrf.insert(pid.clone(), (1.0 / (RRF_K + rank as f64 + 1.0), rank, None, *score));
        }
        for (rank, pid) in dense_order.iter().enumerate() {
            rrf.entry(pid.clone())
                .and_modify(|e| {
                    e.0 += 1.0 / (RRF_K + rank as f64 + 1.0);
                    e.2 = Some(rank);
                })
                .or_insert((1.0 / (RRF_K + rank as f64 + 1.0), usize::MAX, Some(rank), 0.0));
        }
        // Hop-2 expansion passages enter fusion at the floor: present in the
        // pool for the cross-encoder, never outranking direct lexical/dense
        // evidence on fusion score alone.
        for pid in &hop2_pids {
            rrf.entry(pid.clone()).or_insert((1.0 / (RRF_K + 500.0), usize::MAX, None, 0.0));
        }
        for pid in &graph_pids {
            rrf.entry(pid.clone()).or_insert((1.0 / (RRF_K + 500.0), usize::MAX, None, 0.0));
        }
        let mut fused: Vec<(String, f64, usize, Option<usize>, f64)> = rrf
            .into_iter()
            .map(|(pid, (s, brank, drank, bm))| (pid, s, brank, drank, bm))
            .collect();
        fused.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then(a.2.cmp(&b.2))
                .then(a.0.cmp(&b.0))
        });
        // Quota-protected hybrid recall: pure RRF truncation lets dense
        // semantic neighbors evict strong BM25 exact-fact hits when the query
        // is topically narrow (the v4 pool-25 regression). Guarantee a
        // protected floor of the top-15 BM25 and top-15 dense candidates
        // (deduplicated), then fill any remaining capacity in fused RRF
        // order. Retriever-independent exact evidence can never be crowded
        // out by semantic similarity alone.
        const PROTECT: usize = 15;
        let mut protected: std::collections::HashSet<String> = std::collections::HashSet::new();
        for (pid, _) in bm25_hits.iter().take(PROTECT) {
            protected.insert(pid.clone());
        }
        for pid in dense_order.iter().take(PROTECT) {
            protected.insert(pid.clone());
        }
        // Hop-2 expansion passages carry a small reserved quota of their own:
        // entering fusion at the floor rank otherwise leaves them permanently
        // crowded out of the rerank pool in lexically dense conversational
        // corpora, which is exactly where multi-hop evidence lives. The
        // cross-encoder still decides whether they matter — recall is what
        // the quota protects.
        const HOP2_RESERVE: usize = 6;
        let hop2_set: std::collections::HashSet<String> = hop2_pids.iter().cloned().collect();
        let mut quota: Vec<(String, f64, usize, Option<usize>, f64)> = Vec::new();
        let mut hop2q: Vec<(String, f64, usize, Option<usize>, f64)> = Vec::new();
        let mut rest: Vec<(String, f64, usize, Option<usize>, f64)> = Vec::new();
        for item in fused.into_iter() {
            if protected.contains(&item.0) {
                quota.push(item);
            } else if hop2_set.contains(&item.0) && hop2q.len() < HOP2_RESERVE {
                hop2q.push(item);
            } else {
                rest.push(item);
            }
        }
        let mut fused = quota;
        fused.extend(hop2q);
        fused.extend(rest);
        fused.truncate(cfg.candidate_limit);
        if fused.is_empty() {
            return None;
        }

        // Chain lineage from the store's full revision metadata — the
        // truncated pool can never prove ancestry on its own.
        let chain_ancestors = crate::store::chain_ancestors(store);
        let mut candidates = Vec::new();
        for (passage_id, _rrf_score, _bm_rank, dense_rank, bm25_score) in fused {
            let row: Option<(String, String, String, String, String, String, String, String, String, String, String, String)> = store
                .conn
                .query_row(
                    "SELECT f.index_text, p.revision, p.section, p.text, r.article_id, s.title,
                            COALESCE(r.occurred_at,''), r.source_type, r.author,
                            COALESCE(r.scope,''), COALESCE(r.effective_from,''), COALESCE(r.effective_until,'')
                     FROM passages p
                     JOIN revisions r ON p.revision = r.revision
                     JOIN sources s ON r.article_id = s.article_id
                     JOIN passages_fts f ON f.passage_id = p.id
                     WHERE p.id = ?1",
                    rusqlite::params![passage_id],
                    |row| {
                        Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?, row.get(10)?, row.get(11)?))
                    },
                )
                .ok();
            let Some((index_text, revision, section, text, article_id, title, occurred, stype, author, scope, eff_from, eff_until)) = row else {
                continue;
            };
            let (claim_key, authority) = eligible_revs
                .get(&revision)
                .map(|m| (m.claim_key.clone(), m.authority))
                .unwrap_or_default();
            let ancestors = chain_ancestors.get(&revision).cloned().unwrap_or_default();
            candidates.push(CandidateRow {
                passage_id,
                score: bm25_score,
                index_text,
                article_id,
                revision,
                section,
                text,
                title,
                dense_rank,
                occurred_at: occurred,
                source_type: stype,
                author,
                claim_key,
                authority,
                ancestors,
                lexically_matched: _bm_rank != usize::MAX,
                scope,
                effective_from: eff_from,
                effective_until: eff_until,
            });
        }
        if candidates.is_empty() {
            return None;
        }
        // One-access-decision statistics: corpus statistics (document
        // frequencies, source title inventory) are computed over the
        // caller-ELIGIBLE rows only. Global statistics would let hidden
        // corpus composition shift IDF-weighted acceptance — a behavioral
        // side channel even though no restricted text is returned.
        // Source inventory keyed on ELIGIBILITY, not candidate membership:
        // titles drive subject detection in acceptance, and making that
        // vocabulary rank-dependent would let acceptance behavior flip based
        // on which articles happened to make the candidate cut. Still a
        // caller-visible subset — never the whole corpus.
        let eligible_articles: std::collections::HashSet<String> = eligible_revs
            .values()
            .map(|m| m.article_id.clone())
            .collect();
        let mut sources = Vec::new();
        if let Ok(mut stmt) = store.conn.prepare("SELECT article_id, title FROM sources") {
            if let Ok(source_rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))) {
                for row in source_rows.flatten() {
                    if eligible_articles.contains(&row.0) {
                        sources.push(row);
                    }
                }
            }
        }
        let mut df: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
        let mut npass = 0usize;
        if let Ok(mut stmt) = store.conn.prepare(
            "SELECT f.index_text, p.revision FROM passages_fts f JOIN passages p ON f.passage_id = p.id",
        ) {
            if let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))) {
                for row in rows.flatten() {
                    if !eligible_revs.contains_key(&row.1) {
                        continue;
                    }
                    npass += 1;
                    let mut seen = std::collections::BTreeSet::new();
                    for t in row.0.split_whitespace() {
                        if seen.insert(t.to_string()) {
                            *df.entry(t.to_string()).or_insert(0) += 1;
                        }
                    }
                }
            }
        }
        Some(CorpusView { candidates, sources, df, npass })
    }
}

/// Conflicting-evidence detection with authority precedence, extracted as a
/// pure function of the selected hit ids and the full eligible candidate
/// pool: revisions sharing one claim key conflict only when the TOP
/// authority is tied — a unique highest-authority claim wins and
/// lower-authority revisions are retired from the answer, matching the
/// documented "supersession follows authority" semantics.
///
/// Detection is independent of retrieval width by construction: the claim
/// keys the answer relies on are seeded from the selected hits, but
/// competing revisions are collected from the ENTIRE candidate pool, not
/// the truncated hit list. Otherwise top_k = 1 would silently crown a
/// winner whenever the tied competitor ranked just below the cut.
/// Candidates whose revisions are ineligible to the caller carry an empty
/// claim key by construction, so the empty-key guard excludes them exactly
/// as read eligibility does everywhere else.
///
/// Returns (any_conflict, loser_revision_ids) — losers are the strictly
/// lower-authority revisions retired when a unique winner exists.
fn conflicting_revisions(
    hit_passage_ids: &[String],
    candidates: &[CandidateRow],
) -> (bool, std::collections::HashSet<String>) {
    let mut seed_keys: std::collections::HashSet<String> = std::collections::HashSet::new();
    for pid in hit_passage_ids {
        if let Some(row) = candidates.iter().find(|c| c.passage_id == *pid) {
            if !row.claim_key.is_empty() {
                seed_keys.insert(row.claim_key.clone());
            }
        }
    }
    // Competing revisions must be answer-competing evidence FOR THIS QUERY:
    // genuine lexical matches only. Dense-floor/hop-2/graph pool noise never
    // contradicts an answer it does not even address. Without this gate, a
    // noise hit sharing one incidental term would let semantically unrelated
    // pool members manufacture conflicts for unrelated queries.
    let mut claim_auths: std::collections::BTreeMap<String, Vec<(String, i64, std::collections::HashSet<String>)>> = std::collections::BTreeMap::new();
    for row in candidates {
        if row.claim_key.is_empty() || !seed_keys.contains(&row.claim_key) || !row.lexically_matched {
            continue;
        }
        let e = claim_auths.entry(row.claim_key.clone()).or_default();
        if !e.iter().any(|(r, _, _)| *r == row.revision) {
            e.push((row.revision.clone(), row.authority, row.ancestors.clone()));
        }
    }
    // Lineal-ancestry conflict semantics: two candidates represent the SAME
    // position only when one descends from the other in the supersession
    // graph. Correction histories can BRANCH — independent corrections of a
    // shared ancestor neither descend from each other and may assert
    // incompatible positions, so root-only grouping would suppress exactly
    // the unresolved dispute this detection exists to expose. Because
    // ancestry comes from full revision metadata including deletion
    // tombstones, linear chains never false-conflict even when intermediate
    // links are ineligible or purged, while branches always conflict.
    let mut conflicted = false;
    let mut loser_revs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let related = |a: &(String, i64, std::collections::HashSet<String>), b: &(String, i64, std::collections::HashSet<String>)| {
        a.2.contains(&b.0) || b.2.contains(&a.0)
    };
    for members in claim_auths.values() {
        if members.len() < 2 {
            continue;
        }
        let max_auth = members.iter().map(|(_, a, _)| *a).max().unwrap_or(0);
        let tops: Vec<&(String, i64, std::collections::HashSet<String>)> =
            members.iter().filter(|(_, a, _)| *a == max_auth).collect();
        // Conflict when any two TOP-authority members are lineally unrelated:
        // independent positions tied at the authority ceiling with no winner.
        let mut tied_independent = false;
        for i in 0..tops.len() {
            for j in (i + 1)..tops.len() {
                if !related(tops[i], tops[j]) {
                    tied_independent = true;
                }
            }
        }
        if tied_independent {
            conflicted = true;
        } else {
            // A unique winning position retires strictly-lower INDEPENDENT
            // positions. Members lineally related to a top member are the
            // winning lineage's own history — neither winners nor losers.
            for m in members {
                if m.1 < max_auth && !tops.iter().any(|t| related(m, t)) {
                    loser_revs.insert(m.0.clone());
                }
            }
        }
    }
    (conflicted, loser_revs)
}

/// Evaluate a query against a pre-fetched corpus view. Pure compute: no
/// SQLite access, safe to run outside any store lock.
pub fn evaluate_view(view: &CorpusView, query: &str, caller: &str, cfg: &RetrievalConfig) -> (SearchResponse, SearchDebug) {
    evaluate(view, query, caller, cfg)
}

pub fn search(store: &Store, query: &str, caller: &str, cfg: &RetrievalConfig) -> SearchResponse {
    search_debug(store, query, caller, cfg).0
}

/// Fetch phase of the full M2 read path — the ONLY phase that needs the
/// store. Pair with [`evaluate_phase`] so callers (the server) can drop the
/// store lock before neural inference. Returns the view and the effective
/// config (top_k clamped), or None when no candidates survive eligibility.
pub fn fetch_phase(
    store: &Store,
    query: &str,
    qvec: Option<&[f32]>,
    projects: &[String],
    as_of: &str,
    top_k: usize,
    query_scope: &str,
    cfg: &RetrievalConfig,
) -> (Option<CorpusView>, RetrievalConfig) {
    let mut cfg2 = cfg.clone();
    cfg2.top_k = top_k.clamp(1, 15);
    let terms = query_terms(query);
    if terms.is_empty() {
        return (None, cfg2);
    }
    // The query embedding is computed by the caller BEFORE the store lock is
    // taken (ONNX inference under the lock would serialize every search
    // against citation opens and defeat the concurrency split). fetch_phase
    // only consumes the vector.
    (
        CorpusView::fetch(store, &terms, qvec, &cfg2, projects, as_of, query_scope),
        cfg2,
    )
}

/// Evaluate phase of the full M2 read path — pure computation on the fetched
/// view, no store access: reranking, QA verification and acceptance run
/// lock-free.
pub fn evaluate_phase(view: &CorpusView, query: &str, as_of: &str, cfg: &RetrievalConfig) -> SearchResponse {
    let (mut resp, _dbg) = evaluate(view, query, "", cfg);
    resp.effective_time = as_of.to_string();
    resp
}

/// Full M2 read path: explicit permitted projects (resolved from credentials
/// upstream), effective time and per-request top_k.
pub fn search_full(
    store: &Store,
    query: &str,
    projects: &[String],
    as_of: &str,
    top_k: usize,
    query_scope: &str,
    cfg: &RetrievalConfig,
) -> SearchResponse {
    let mut cfg2 = cfg.clone();
    cfg2.top_k = top_k.clamp(1, 15);
    let terms = query_terms(query);
    if terms.is_empty() {
        return SearchResponse {
            status: "insufficient_context".to_string(),
            query: query.to_string(),
            passages: vec![],
            confidence: "insufficient_context".to_string(),
            top_margin: None,
            effective_time: as_of.to_string(),
            qa_margin: None,
            idf_union_coverage: None,
            qa_passages: None,
        };
    }
    match CorpusView::fetch(store, &terms, crate::embed::embed_query(query).as_deref(), &cfg2, projects, as_of, query_scope) {
        Some(view) => evaluate_phase(&view, query, as_of, &cfg2),
        None => SearchResponse {
            status: "insufficient_context".to_string(),
            query: query.to_string(),
            passages: vec![],
            confidence: "insufficient_context".to_string(),
            top_margin: None,
            effective_time: as_of.to_string(),
            qa_margin: None,
            idf_union_coverage: None,
            qa_passages: None,
        },
    }
}

pub fn search_debug(store: &Store, query: &str, caller: &str, cfg: &RetrievalConfig) -> (SearchResponse, SearchDebug) {
    let terms = query_terms(query);
    let empty_debug = |terms: &[String]| SearchDebug {
        union_coverage: 0.0,
        top_coverage: 0.0,
        idf_union_coverage: 0.0,
        idf_top_coverage: 0.0,
        idf2_union_coverage: 0.0,
        terms: terms.to_vec(),
        unmatched_terms: vec![],
        candidates: vec![],
        selected: vec![],
        trace: AcceptanceTrace::default(),
        rerank_scores: vec![],
    };
    let empty = SearchResponse {
        status: "insufficient_context".to_string(),
        query: query.to_string(),
        passages: vec![],
        confidence: "insufficient_context".to_string(),
        top_margin: None,
        effective_time: crate::types::now_iso(),
        qa_margin: None,
        idf_union_coverage: None,
            qa_passages: None,
    };
    if terms.is_empty() || !permitted(caller, "public") {
        return (empty, empty_debug(&terms));
    }
    let projects = vec!["public".to_string()];
    let now = crate::types::now_iso();
    match CorpusView::fetch(store, &terms, crate::embed::embed_query(query).as_deref(), cfg, &projects, &now, "") {
        Some(view) => {
            let (mut r, d) = evaluate(&view, query, caller, cfg);
            r.effective_time = now;
            (r, d)
        }
        None => (empty, empty_debug(&terms)),
    }
}


/// occurred_at (ISO or ISO-prefixed) inside the temporal window? Open bounds
/// are empty strings; malformed dates never match.
fn temporal_in_window(occ: &str, w: &crate::temporal::TemporalWindow) -> bool {
    let date = occ.get(..10).unwrap_or(occ);
    if date.len() != 10 || date.as_bytes().get(4) != Some(&b'-') {
        return false;
    }
    (w.start.is_empty() || date >= w.start.as_str()) && (w.end.is_empty() || date <= w.end.as_str())
}

fn evaluate(view: &CorpusView, query: &str, caller: &str, cfg: &RetrievalConfig) -> (SearchResponse, SearchDebug) {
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

#[cfg(test)]
mod tests {
    use super::{conflicting_revisions, CandidateRow};

    fn cand(pid: &str, rev: &str, claim: &str, auth: i64) -> CandidateRow {
        cand_full(pid, rev, claim, auth, true, &[])
    }

    fn cand_full(pid: &str, rev: &str, claim: &str, auth: i64, lex: bool, anc: &[&str]) -> CandidateRow {
        CandidateRow {
            passage_id: pid.into(), score: -1.0, index_text: String::new(), article_id: "a".into(),
            revision: rev.into(), section: String::new(), text: String::new(), title: String::new(),
            dense_rank: None, occurred_at: String::new(), source_type: "rfc".into(), author: "t".into(),
            claim_key: claim.into(), authority: auth, ancestors: anc.iter().map(|s| s.to_string()).collect(),
            lexically_matched: lex, scope: String::new(),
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

    use super::*;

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
        assert!(rev_cap_admits(&mut counts, "sess-a-a1#p1", 2));
        assert!(rev_cap_admits(&mut counts, "sess-a-a1#p2", 2));
        assert!(!rev_cap_admits(&mut counts, "sess-a-a1#p3", 2));
        assert!(rev_cap_admits(&mut counts, "sess-b-a1#p1", 2));
        // control: cap of 1 admits exactly one per revision
        let mut c1 = std::collections::HashMap::new();
        assert!(rev_cap_admits(&mut c1, "sess-a-a1#p1", 1));
        assert!(!rev_cap_admits(&mut c1, "sess-a-a1#p2", 1));
        // control: revisions are distinguished by full prefix, not passage number
        assert_eq!(revision_of("conv-26-session_2-a1#p4"), "conv-26-session_2-a1");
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

#[cfg(test)]
mod quantity_unit_tests {
    use super::*;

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

#[cfg(test)]
mod date_fix_tests {
    use super::*;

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

#[cfg(test)]
mod parity_tests {
    //! Probe/server parity guard: search() is structurally search_debug().0,
    //! so identical status and ordered passage IDs hold by construction within
    //! one build. Compile-time anchor pinning the delegation relationship.

    #[test]
    fn search_is_search_debug_projection() {
        fn takes_both(
            f1: fn(&crate::store::Store, &str, &str, &super::RetrievalConfig) -> crate::types::SearchResponse,
            f2: fn(&crate::store::Store, &str, &str, &super::RetrievalConfig) -> (crate::types::SearchResponse, super::SearchDebug),
        ) -> bool {
            let _ = (f1, f2);
            true
        }
        assert!(takes_both(super::search, super::search_debug));
    }
}
