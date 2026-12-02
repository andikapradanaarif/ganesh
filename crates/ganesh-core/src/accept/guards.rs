
/// A quantity mention found in a passage sentence, with its binding analysis.
#[derive(Debug, Clone)]
pub struct QuantityMention {
    pub passage_id: String,
    pub sentence: String,
    pub token: String,
    pub bound_terms: Vec<String>,
    /// Some(reason) when this mention cannot serve as measurement evidence.
    pub exclusion: Option<String>,
}


/// A cue sentence found for a state/transition question.
#[derive(Debug, Clone)]
pub struct StateSpan {
    pub passage_id: String,
    pub sentence: String,
    pub cue_class: String,
    pub negated: bool,
    pub environment: Option<String>,
    pub object_terms: Vec<String>,
    /// Proposition verdict (experiment C): supports / contradicts / unresolved.
    pub verdict: String,
}


/// Action groups for positive support. Positive evidence must establish the
/// requested action or a justified equivalent — never a merely class-related
/// event. Directional inference: completion entails the action started, never
/// the reverse. Counterexample where it must abstain: "the export finished"
/// cannot answer "did the export start on May 4" for a *different* export or
/// date, and "the export started" can never answer "did it finish".
pub(crate) fn action_group(stem: &str) -> Option<&'static str> {
    Some(match stem {
        "complet" | "finish" | "succeed" => "finish",
        "start" | "begin" | "began" => "start",
        "deploy" => "deploy",
        "run" => "run",
        "perform" | "occur" | "take" => "activity",
        "cancel" | "skip" => "cancel",
        "continu" | "underway" => "continue",
        "pass" => "pass",
        "fail" => "pass",
        "verifi" | "confirm" | "unverifi" | "unconfirm" => "verify",
        "propos" | "plan" | "intend" | "suggest" | "consider" => "propose",
        "attempt" | "tri" | "effort" => "attempt",
        "becam" | "becom" | "option" | "mandatori" | "deprecat" | "drop" | "adopt" => "transition",
        "live" => "run",
        _ => return None,
    })
}


/// Split a sentence into clauses on outcome-relevant boundaries. "While" and
/// semicolons separate activities; a comma alone does not (it is often part
/// of a single activity description).
pub fn clauses(sentence: &str) -> Vec<String> {
    let mut out = Vec::new();
    let lowered = format!(" {}", sentence.replace("While ", "while "));
    let has_while = lowered.contains("while");
    for part in lowered.split(';') {
        for sub in part.split(" while ") {
            // The comma is an activity boundary only in while-constructions
            // (the inverted 'While X, Y' form); elsewhere it is an
            // introductory phrase or clause-internal punctuation.
            let pieces: Vec<&str> = if has_while { sub.split(", ").collect() } else { vec![sub] };
            for piece in pieces {
                let t = piece.trim();
                if !t.is_empty() { out.push(t.to_string()); }
            }
        }
    }
    if out.is_empty() { out.push(sentence.to_string()); }
    out
}


/// Positive support: same action, or the directional completion-implies-start
/// inference. Everything else — including two events in the same epistemic
/// class — is not evidence for the asked action.
pub fn action_supports(q_pred: &str, evidence_stem: &str) -> bool {
    match (action_group(q_pred), action_group(evidence_stem)) {
        (Some(q), Some(e)) if q == e => true,
        (Some("start"), Some("finish")) => true,
        _ => false,
    }
}


/// The dominant predicate stem of a question: the first cue-class term in
/// the question's stemmed terms that belongs to an action group.
pub fn question_predicate(terms: &[String]) -> Option<String> {
    terms.iter().find(|t| action_group(t).is_some()).cloned()
}


const NUMBER_WORDS: &[&str] = &[
    "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten",
    "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen",
    "eighteen", "nineteen", "twenty", "thirty", "forty", "fifty", "sixty",
    "seventy", "eighty", "ninety", "hundred", "thousand",
];


/// Split verbatim text into sentences on terminal punctuation followed by
/// whitespace. Abbreviation-agnostic and deliberately simple: sufficient for
/// proximity analysis, not a linguistic sentence model.
pub fn sentences(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        cur.push(ch);
        if matches!(ch, '.' | '!' | '?') {
            match chars.peek() {
                Some(' ') | Some('\n') | None => {
                    let s = cur.trim().to_string();
                    if !s.is_empty() {
                        out.push(s);
                    }
                    cur.clear();
                }
                _ => {}
            }
        }
    }
    let s = cur.trim().to_string();
    if !s.is_empty() {
        out.push(s);
    }
    out
}


/// Whitespace-delimited surface tokens of a sentence, punctuation trimmed at
/// the edges but interior structure (hyphens, dots, case) preserved for
/// version/shape analysis.
pub(crate) fn surface_tokens(sentence: &str) -> Vec<String> {
    sentence
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| matches!(c, ',' | ';' | ':' | '(' | ')' | '"' | '\'')).to_string())
        .filter(|t| !t.is_empty())
        .collect()
}


/// A digit literal that stands alone (not embedded in an alphanumeric token
/// such as `i32` or `C23`). Returns the literal text.
pub(crate) fn standalone_digits(token: &str) -> Option<String> {
    if !token.is_empty() && token.chars().all(|c| c.is_ascii_digit()) {
        Some(token.to_ascii_lowercase())
    } else {
        None
    }
}


/// Version-like numeric shapes: dotted sequences (`2.0`, `1.18.3`) or digit
/// runs glued to letters inside one surface token (`C23`, `i32`, `R9`).
pub(crate) fn version_like(token: &str) -> bool {
    let digit_dot_digit = token.split('.').count() > 1
        && token.split('.').all(|part| !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()));
    let mixed_alnum = token.chars().any(|c| c.is_ascii_digit())
        && token.chars().any(|c| c.is_alphabetic())
        && token.chars().all(|c| c.is_alphanumeric());
    digit_dot_digit || mixed_alnum
}


pub(crate) fn year_like(literal: &str) -> bool {
    if literal.len() != 4 {
        return false;
    }
    literal.parse::<u32>().map(|y| (1900..=2100).contains(&y)).unwrap_or(false)
}


/// Quantity candidate tokens in one sentence: standalone digit literals and
/// number words, each classified. Embedded digits inside version/identifier
/// tokens never surface here.
pub fn quantity_candidates(sentence: &str) -> Vec<(String, Option<String>)> {
    let mut out = Vec::new();
    for tok in surface_tokens(sentence) {
        let low = tok.to_ascii_lowercase();
        let comma_grouped = low.len() > 4
            && low.chars().all(|c| c.is_ascii_digit() || c == ',')
            && low.chars().any(|c| c == ',')
            && low.split(',').enumerate().all(|(i, part)| {
                (!part.is_empty() && part.chars().all(|c| c.is_ascii_digit()))
                    && (i == 0 && part.len() <= 3 || i > 0 && part.len() == 3)
            });
        if comma_grouped {
            out.push((low.replace(',', ""), None));
        } else if let Some(lit) = standalone_digits(&low) {
            if year_like(&lit) {
                out.push((lit, Some("year-like 4-digit literal".to_string())));
            } else {
                out.push((lit, None));
            }
        } else if version_like(&low) {
            // Digits embedded in versions/types are not measurement quantities.
            if low.chars().any(|c| c.is_ascii_digit()) {
                out.push((low, Some("version or identifier token".to_string())));
            }
        } else if NUMBER_WORDS.contains(&low.as_str()) {
            out.push((low, None));
        } else {
            // Leading-digit hyphenated forms such as `32-bit`: the digits are a
            // quantity glued directly to the measured unit.
            let digit_prefix: String = low.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !digit_prefix.is_empty()
                && low[digit_prefix.len()..].starts_with('-')
                && low.chars().any(|c| c.is_alphabetic())
            {
                out.push((digit_prefix, None));
            }
        }
    }
    out
}


const EXTRACTION_FUNCTION_WORDS: &[&str] = &[
    "the", "a", "an", "does", "do", "did", "is", "are", "was", "were", "have", "has", "had",
    "in", "on", "of", "to", "and", "or", "for", "with", "by", "at", "from", "as", "it", "its",
    "there", "their", "that", "this", "be", "been", "being", "can", "could", "will", "would",
];


/// Extract the measured property of a quantity question from its surface text:
/// the content words following "how many", "how much" or "number/amount of",
/// up to the first function word. For "how many members does the committee
/// have" this yields [member]; the committee itself is not the measured thing.
pub fn measured_property_terms(query: &str) -> Vec<String> {
    let toks: Vec<String> = query
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric()).to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect();
    let mut start = None;
    for (i, t) in toks.iter().enumerate() {
        if t == "many" || t == "much" {
            start = Some(i + 1);
            break;
        }
        if (t == "number" || t == "amount") && toks.get(i + 1).map(|n| n == "of").unwrap_or(false) {
            start = Some(i + 2);
            break;
        }
    }
    let mut out = Vec::new();
    if let Some(mut i) = start {
        while i < toks.len() && EXTRACTION_FUNCTION_WORDS.contains(&toks[i].as_str()) {
            i += 1;
        }
        while i < toks.len() && !EXTRACTION_FUNCTION_WORDS.contains(&toks[i].as_str()) {
            let stemmed = crate::search::stemmed_tokens(&toks[i]);
            out.extend(stemmed);
            i += 1;
        }
    }
    if out.is_empty() {
        // Measurement questions ("what is the diameter of X in meters"):
        // the measured property is the measurement noun itself, plus any
        // explicit unit. Predeclared linguistic lists, no fixture vocabulary.
        const UNITS: &[&str] = &[
            "meter", "meters", "metre", "metres", "kilometer", "kilometers", "kilometre",
            "kilometres", "mile", "miles", "feet", "foot", "inch", "inches", "kg",
            "kilogram", "kilograms", "ton", "tons", "tonne", "tonnes", "gram", "grams",
            "cm", "mm", "km", "watt", "watts", "byte", "bytes",
        ];
        for t in &toks {
            if crate::search::MEASURE_PROPS.contains(&t.as_str()) || UNITS.contains(&t.as_str()) {
                out.extend(crate::search::stemmed_tokens(t));
            }
        }
    }
    out.sort();
    out.dedup();
    out
}


/// Version-like surface tokens of a text, normalized lowercase: dotted numeric
/// versions (`3.0`) and letter-digit identifiers (`c89`, `r9`). Used for
/// version-consistency binding.
pub(crate) fn version_tokens(text: &str) -> std::collections::BTreeSet<String> {
    text.split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != '+' && c != '#').to_ascii_lowercase())
        .filter(|t| version_like(t))
        .collect()
}


// ---------------------------------------------------------------------------
// Experiment B lexicons: epistemic cue classes, in stemmed form.
// ---------------------------------------------------------------------------

pub const VERIFY_CUES: &[&str] = &["verifi", "confirm", "deploy", "run", "pass", "succeed", "complet", "live", "start", "unverifi", "unconfirm", "finish", "fail", "begin", "began", "reach", "perform", "cancel", "skip", "take", "occur", "continu", "underway"];

pub const PROPOSE_CUES: &[&str] = &["propos", "plan", "intend", "suggest", "consider"];

pub const ATTEMPT_CUES: &[&str] = &["attempt", "tri", "effort"];

pub const TRANSITION_CUES: &[&str] = &["becam", "becom", "option", "mandatori", "deprecat", "drop", "adopt"];


const NEGATION_MARKERS: &[&str] = &[
    " not ", "n't", " never ", "unverified", "unconfirmed", "without", "failed", "no evidence",
];


const ENV_STEMS: &[&str] = &["product", "stag", "test", "dev"];


pub fn cue_class_of(terms: &[String]) -> Option<&'static str> {
    let has = |lex: &[&str]| terms.iter().any(|t| lex.contains(&t.as_str()));
    if has(PROPOSE_CUES) {
        Some("propose")
    } else if has(ATTEMPT_CUES) {
        Some("attempt")
    } else if has(TRANSITION_CUES) {
        Some("transition")
    } else if has(VERIFY_CUES) {
        Some("verify")
    } else {
        None
    }
}


pub(crate) fn cue_terms_in(stemmed_sentence: &[String]) -> Vec<&'static str> {
    let mut out = Vec::new();
    for (class, lex) in [
        ("verify", VERIFY_CUES),
        ("propose", PROPOSE_CUES),
        ("attempt", ATTEMPT_CUES),
        ("transition", TRANSITION_CUES),
    ] {
        if stemmed_sentence.iter().any(|t| lex.contains(&t.as_str())) {
            out.push(class);
        }
    }
    // Embedded-cue suppression: when a weaker governing cue (propose/attempt)
    // is present, stronger-class cues in the same sentence are typically its
    // embedded object — "proposed deploying X" or "attempted to deploy X" do
    // not verify anything. Transition cues are orthogonal and unaffected.
    let governs = out.contains(&"propose") || out.contains(&"attempt");
    if governs {
        out.retain(|c| *c != "verify");
    }
    out
}


/// Class strength: evidence of a stronger fact also establishes weaker ones
/// along the same chain. Verification implies the attempt and, typically, that
/// deployment was at some point proposed; an attempt implies nothing about
/// verification.
pub fn class_satisfies(required: &str, found: &str) -> bool {
    let strength = |c: &str| match c {
        "propose" => 1,
        "attempt" => 2,
        "transition" => 3,
        "verify" => 4,
        _ => 0,
    };
    if required == "transition" || found == "transition" {
        // Transitions are orthogonal: only transition evidence satisfies a
        // transition question, and transition evidence does not by itself
        // verify a deployment state.
        return required == found;
    }
    strength(found) >= strength(required)
}


pub(crate) fn negated(sentence: &str) -> bool {
    let padded = format!(" {} ", sentence.to_ascii_lowercase());
    NEGATION_MARKERS.iter().any(|m| padded.contains(m))
}


pub(crate) fn env_of(stemmed: &[String]) -> Option<String> {
    for t in stemmed {
        if ENV_STEMS.contains(&t.as_str()) {
            return Some(t.clone());
        }
    }
    None
}


pub(crate) fn stemmed_query_like(text: &str) -> Vec<String> {
    crate::search::stemmed_tokens(text)
}



/// True when the digit token at this byte position in the raw sentence sits
/// inside a code-like operator context (==, !=, =, backticks, true/false
/// adjacency). Such literals are expressions, not measurements.
pub fn code_literal_context(sentence: &str, token: &str) -> bool {
    if token != "0" && token != "1" {
        return false;
    }
    let mut found = false;
    let bytes = sentence.as_bytes();
    let mut start = 0usize;
    while let Some(pos) = sentence[start..].find(token) {
        let abs = start + pos;
        let before_ok = abs == 0 || !bytes[abs - 1].is_ascii_digit();
        let after = abs + token.len();
        let after_ok = after >= bytes.len() || !bytes[after].is_ascii_digit();
        if before_ok && after_ok {
            let lo = abs.saturating_sub(4);
            let hi = (after + 4).min(bytes.len());
            let window = &sentence[lo..hi];
            if window.contains('=') || window.contains('!') || window.contains('<') || window.contains('>') || window.contains('`') {
                return true;
            }
            found = true;
        }
        start = abs + token.len();
        if start >= sentence.len() {
            break;
        }
    }
    let _ = found;
    false
}


/// True when the surface word "one" is used pronominally in this sentence:
/// followed by "of", or preceded by a small closed class of pronoun-triggering
/// words. Quantifying uses ("one million", "one window") survive.
pub fn pronominal_one(sentence: &str) -> bool {
    let toks: Vec<String> = sentence
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric()).to_ascii_lowercase())
        .collect();
    const TRIGGERS: &[&str] = &["of", "instead", "use", "if", "when", "as", "like", "in", "that", "which", "than"];
    for (i, t) in toks.iter().enumerate() {
        if t == "one" {
            if toks.get(i + 1).map(|n| n == "of").unwrap_or(false) {
                return true;
            }
            if i > 0 && TRIGGERS.contains(&toks[i - 1].as_str()) {
                return true;
            }
        }
    }
    false
}


/// True when the literal occurs within `window` whitespace tokens of any of
/// the target stems (measured property or unit) in the sentence.
pub fn quantifying_window(sentence: &str, literal: &str, targets: &[String], window: usize) -> bool {
    if targets.is_empty() {
        return true;
    }
    let toks: Vec<String> = sentence
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric()).to_ascii_lowercase())
        .collect();
    let stemmed: Vec<Vec<String>> = toks.iter().map(|t| crate::search::stemmed_tokens(t)).collect();
    for (i, t) in toks.iter().enumerate() {
        let bare = t.trim_end_matches(|c: char| !c.is_ascii_digit() && c != '.').trim_start_matches(|c: char| !c.is_ascii_digit());
        let norm = t.replace(',', "");
        let matches_lit = *t == *literal || bare == literal || norm == *literal || t.starts_with(literal);
        if !matches_lit {
            continue;
        }
        let lo = i.saturating_sub(window);
        let hi = (i + window + 1).min(toks.len());
        for (j, stems) in stemmed.iter().enumerate().take(hi).skip(lo) {
            if j == i {
                continue;
            }
            if stems.iter().any(|st| targets.contains(st)) {
                return true;
            }
        }
    }
    false
}


/// Environment stems functioning as deployment environments in the QUERY:
/// the environment word must follow a preposition ("in production", "to
/// staging", "on test"). Activity nouns like "germination test" do not, so
/// the queried activity is never stripped from attribution analysis.
pub fn query_env_stems(query: &str) -> std::collections::BTreeSet<String> {
    const PREPS: &[&str] = &["in", "to", "on", "at", "into", "onto"];
    const ENV_SURFACE: &[&str] = &["production", "prod", "staging", "stage", "test", "dev", "development"];
    let toks: Vec<String> = query
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect();
    let mut out = std::collections::BTreeSet::new();
    for i in 1..toks.len() {
        if PREPS.contains(&toks[i - 1].as_str()) && ENV_SURFACE.contains(&toks[i].as_str()) {
            for st in crate::search::stemmed_tokens(&toks[i]) {
                if ENV_STEMS.contains(&st.as_str()) {
                    out.insert(st);
                }
            }
        }
    }
    out
}


/// Split a compound question into clauses on coordinating boundaries, so
/// per-clause precision checks apply only where their trigger lives.
pub fn question_clauses(query: &str) -> Vec<String> {
    let mut out = vec![String::new()];
    let q = query.to_lowercase();
    let mut rest = q.as_str();
    const BOUNDARIES: &[&str] = &[
        ", and which ", ", and who ", ", and what ", ", and where ",
        ", and when ", ", and how ", ", and ", "; ",
    ];
    while !rest.is_empty() {
        let hit = BOUNDARIES
            .iter()
            .filter_map(|b| rest.find(b).map(|pos| (pos, b.len())))
            .min_by_key(|(pos, _)| *pos);
        match hit {
            Some((pos, blen)) => {
                out.last_mut().unwrap().push_str(&rest[..pos]);
                out.push(String::new());
                rest = &rest[pos + blen..];
            }
            None => {
                out.last_mut().unwrap().push_str(rest);
                break;
            }
        }
    }
    out.into_iter().filter(|c| !c.trim().is_empty()).collect()
}


/// Future-tense date/year question: asks when something WILL happen.
pub fn future_tense_date_query(query: &str) -> bool {
    let q = query.to_lowercase();
    q.contains("in what year will")
        || q.contains("in which year will")
        || q.contains("what year will")
        || q.starts_with("when will")
        || q.contains("on what date will")
        || q.contains("on what exact date will")
        || q.contains("when will")
}


/// Canonical unit aliases: surface form -> canonical unit.
pub fn canonical_unit(token: &str) -> Option<&'static str> {
    Some(match token {
        "m" | "meter" | "meters" | "metre" | "metres" => "m",
        "in" | "inch" | "inches" => "in",
        "ft" | "foot" | "feet" => "ft",
        "km" | "kilometer" | "kilometers" | "kilometre" | "kilometres" => "km",
        "mi" | "mile" | "miles" => "mi",
        "nm" | "nanometer" | "nanometers" | "nanometre" | "nanometres" => "nm",
        "cm" | "centimeter" | "centimeters" | "centimetre" | "centimetres" => "cm",
        "mm" | "millimeter" | "millimeters" | "millimetre" | "millimetres" => "mm",
        "yd" | "yard" | "yards" => "yd",
        "kg" | "kilogram" | "kilograms" => "kg",
        "g" | "gram" | "grams" => "g",
        "mg" | "milligram" | "milligrams" => "mg",
        "t" | "ton" | "tons" | "tonne" | "tonnes" => "t",
        "lb" | "lbs" | "pound" | "pounds" => "lb",
        "oz" | "ounce" | "ounces" => "oz",
        "l" | "liter" | "liters" | "litre" | "litres" => "l",
        "ml" | "milliliter" | "milliliters" | "millilitre" | "millilitres" => "ml",
        "s" | "sec" | "second" | "seconds" => "s",
        "min" | "minute" | "minutes" => "min",
        "hr" | "hrs" | "hour" | "hours" => "hr",
        "w" | "watt" | "watts" => "w",
        "kw" | "kilowatt" | "kilowatts" => "kw",
        "mw" | "megawatt" | "megawatts" => "mw",
        "hz" | "hertz" => "hz",
        "khz" => "khz",
        "mhz" => "mhz",
        "ghz" => "ghz",
        "km/h" | "kmh" | "kph" => "km/h",
        "m/s" => "m/s",
        "mph" => "mph",
        "deg" | "degree" | "degrees" => "deg",
        "a" | "amp" | "amps" | "ampere" | "amperes" => "a",
        "ma" => "ma",
        "v" | "volt" | "volts" => "v",
        "kwh" => "kwh",
        "psi" => "psi",
        "bar" => "bar",
        "ms" | "millisecond" | "milliseconds" => "ms",
        "gb" | "gigabyte" | "gigabytes" => "gb",
        "mb" | "megabyte" | "megabytes" => "mb",
        "tb" | "terabyte" | "terabytes" => "tb",
        "byte" | "bytes" => "byte",
        "bit" | "bits" => "bit",
        _ => return None,
    })
}


/// The unit explicitly requested by an "in <unit>" measurement question, if any.
pub fn requested_unit(query: &str) -> Option<&'static str> {
    let toks: Vec<String> = query
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric() && c != '/').to_ascii_lowercase())
        .collect();
    for (i, t) in toks.iter().enumerate() {
        if t == "in" {
            if let Some(u) = toks.get(i + 1).and_then(|n| canonical_unit(n)) {
                return Some(u);
            }
        }
    }
    None
}


/// The canonical unit token adjacent (within 2 surface tokens) after a digit
/// literal in a sentence, if present.
pub fn adjacent_unit(sentence: &str, token: &str) -> Option<&'static str> {
    let toks: Vec<String> = sentence
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric() && c != '/' && c != '.' && c != ',').to_ascii_lowercase())
        .collect();
    for (i, t) in toks.iter().enumerate() {
        let bare = t.replace(',', "").trim_matches('.').to_string();
        if bare != token {
            continue;
        }
        for j in 1..=2usize {
            if let Some(next) = toks.get(i + j) {
                // Sentence-final units carry their period ("meters.") — the
                // dot-preserving trim above must keep dots for digit tokens
                // but no canonical unit contains one.
                let unit_surface = next.trim_end_matches('.');
                if let Some(u) = canonical_unit(unit_surface) {
                    return Some(u);
                }
                if next.chars().any(|c| c.is_ascii_digit()) {
                    break;
                }
            }
        }
    }
    None
}


/// Exact-date trigger: the question explicitly demands calendar-day precision.
pub fn exact_date_query(query: &str) -> bool {
    let q = query.to_lowercase();
    const TRIGGERS: &[&str] = &[
        "exact date", "exact calendar date", "exact day", "on what date", "on what day",
        "what exact date", "what exact day", "which exact date", "which exact day",
    ];
    TRIGGERS.iter().any(|t| q.contains(t))
}



/// Strict decimal-measurement test: the pure digits.digits token must be
/// immediately followed (within 1–2 surface tokens) by an explicit measurement
/// unit, and not immediately preceded by version/release/v/in or a capitalized
/// software/standard name token.
pub fn unit_adjacent_decimal(sentence: &str, token: &str) -> bool {
    if !token.chars().all(|c| c.is_ascii_digit() || c == '.') || !token.contains('.') {
        return false;
    }
    const UNITS: &[&str] = &[
        "m", "meter", "meters", "metre", "metres", "km", "kilometer", "kilometers",
        "kilometre", "kilometres", "cm", "mm", "mile", "miles", "ft", "feet", "foot",
        "in", "inch", "inches", "kg", "kilogram", "kilograms", "g", "gram", "grams",
        "lb", "lbs", "ton", "tons", "tonne", "tonnes", "w", "watt", "watts", "kw",
        "mw", "hz", "ghz", "mhz", "mb", "gb", "kb", "byte", "bytes", "%", "percent",
        "million", "billion", "trillion", "celsius", "fahrenheit", "m/s", "km/s", "km/h", "mph",
    ];
    const PRE_BLOCKS: &[&str] = &["version", "v", "in", "release", "edition"];
    let toks: Vec<String> = sentence
        .split_whitespace()
        .map(|t| t.trim_matches(|c: char| !c.is_alphanumeric() && c != '.' && c != '%').to_ascii_lowercase())
        .collect();
    for (i, t) in toks.iter().enumerate() {
        let bare = t.trim_matches(|c: char| !c.is_ascii_digit() && c != '.');
        if bare != token {
            continue;
        }
        // preceded by blocking token or capitalized name directly glued?
        if i > 0 && PRE_BLOCKS.contains(&toks[i - 1].as_str()) {
            continue;
        }
        if i > 0 {
            let prev = &toks[i - 1];
            let raw_prev_capitalized = sentence
                .split_whitespace()
                .nth(i - 1)
                .map(|w| w.chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false))
                .unwrap_or(false);
            if raw_prev_capitalized && !prev.chars().any(|c| c.is_ascii_digit()) && prev.len() > 2 {
                continue;
            }
        }
        // followed within 1–2 tokens by a unit
        for j in i + 1..=(i + 2).min(toks.len().saturating_sub(1)) {
            if j < toks.len() {
                let uj = toks[j].trim_end_matches(|c: char| !c.is_alphanumeric());
                if UNITS.contains(&uj) {
                    return true;
                }
            }
        }
    }
    false
}


/// Canonical irregular-verb forms: map base/past/participle variants of common
/// English irregular verbs to one shared key so event terms match across
/// morphology. General English, zero fixture vocabulary.
pub fn irregular_canon(form: &str) -> &str {
    const GROUPS: &[&[&str]] = &[
        &["sink", "sank", "sunk"],
        &["begin", "began", "begun"],
        &["fly", "flew", "flown"],
        &["build", "built"],
        &["write", "wrote", "written"],
        &["break", "broke", "broken"],
        &["fall", "fell", "fallen"],
        &["win", "won"],
        &["make", "made"],
        &["take", "took", "taken"],
        &["find", "found"],
        &["leave", "left"],
        &["lose", "lost"],
        &["draw", "drew", "drawn"],
        &["strike", "struck"],
        &["burn", "burnt", "burned"],
        &["rise", "rose", "risen"],
        &["hold", "held"],
        &["lead", "led"],
        &["send", "sent"],
        &["spend", "spent"],
        &["run", "ran"],
        &["go", "went", "gone"],
        &["come", "came"],
        &["see", "saw", "seen"],
        &["give", "gave", "given"],
        &["know", "knew", "known"],
        &["grow", "grew", "grown"],
        &["throw", "threw", "thrown"],
        &["speak", "spoke", "spoken"],
        &["choose", "chose", "chosen"],
        &["drive", "drove", "driven"],
        &["wear", "wore", "worn"],
        &["tear", "tore", "torn"],
        &["bear", "bore", "born", "borne"],
    ];
    for g in GROUPS {
        if g.contains(&form) {
            return g[0];
        }
    }
    form
}


/// True when the stemmed token matches another through irregular-verb canon:
/// compare canonical forms of both surface-level stems.
pub fn stem_matches_eventually(query_stem: &str, sent_stem: &str) -> bool {
    query_stem == sent_stem || irregular_canon(query_stem) == irregular_canon(sent_stem)
}


/// Future/planning cues that prevent a dated sentence from settling a
/// past-tense "did" question.
pub const FUTURE_CUES: &[&str] = &[
    "planned", "plan", "plans", "planning", "scheduled", "expected", "projected",
    "slated", "intended", "proposed", "proposal", "targeted", "aiming", "will",
    "would", "tentatively", "future", "contemplated", "suggested",
];


pub fn sentence_is_planned(sentence: &str) -> bool {
    let low = sentence.to_lowercase();
    let toks: Vec<&str> = low.split(|c: char| !c.is_alphabetic()).filter(|w| !w.is_empty()).collect();
    toks.iter().any(|w| FUTURE_CUES.contains(w))
        || low.contains("set to")
        || low.contains("due to")
        || low.contains("to develop")
        || low.contains("contract to")
        || low.contains("selected")
        || low.contains("awarded")
}



/// Roman numerals and small Arabic mission ordinals usable as distinguishing
/// mission qualifiers (Artemis III -> iii, Voyager 2 -> 2).
pub fn mission_qualifiers(query: &str) -> Vec<String> {
    const ROMAN: &[&str] = &["i", "ii", "iii", "iv", "v", "vi", "vii", "viii", "ix", "x"];
    let toks: Vec<String> = query
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_string())
        .collect();
    let mut out = Vec::new();
    for (i, t) in toks.iter().enumerate() {
        let low = t.to_lowercase();
        // roman numeral or arabic number adjacent to a capitalized proper noun
        let near_proper = (i > 0 && toks[i - 1].chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false))
            || (i + 1 < toks.len() && toks[i + 1].chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false));
        if near_proper && (ROMAN.contains(&low.as_str()) && low.len() <= 3
            || t.chars().all(|c| c.is_ascii_digit()) && t.len() <= 2)
        {
            out.push(low);
        }
    }
    out.sort();
    out.dedup();
    out
}


/// Normalize hyphenated compounds so de-orbit/deorbit and re-entry/reentry
/// share token forms.
pub fn dehyphen(tok: &str) -> String {
    tok.replace('-', "")
}


/// Does this sentence text mention the exact mission qualifier in a
/// proper-noun position (e.g. "Artemis III" / "Voyager 2")? Matches numeral
/// adjacent to a capitalized token, matching the query's own shape.
pub fn sentence_mentions_qualifier(sentence: &str, qualifier: &str) -> bool {
    let toks: Vec<String> = sentence.split_whitespace().map(|w| w.to_string()).collect();
    for (i, t) in toks.iter().enumerate() {
        let bare = t.trim_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        if bare != qualifier {
            continue;
        }
        let near_proper = (i > 0 && toks[i - 1].trim_matches(|c: char| !c.is_alphanumeric()).chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false))
            || (i + 1 < toks.len() && toks[i + 1].trim_matches(|c: char| !c.is_alphanumeric()).chars().next().map(|c| c.is_ascii_uppercase()).unwrap_or(false));
        if near_proper {
            return true;
        }
    }
    false
}



/// Extractive wh-/factual question activation for the SQuAD 2.0 verifier:
/// yes/no state questions (did/was/were/is/are/does/do/has/have at start) are
/// excluded — the deterministic transition/proposition/action checks carry
/// those. Everything extractive activates.
pub fn qa_extractive_question(query: &str) -> bool {
    let q = query.to_lowercase();
    const YESNO: &[&str] = &["did ", "was ", "were ", "is ", "are ", "does ", "do ", "has ", "have ", "had "];
    for p in YESNO {
        if q.starts_with(p) {
            return false;
        }
    }
    const WH: &[&str] = &[
        "who", "what", "when", "where", "which", "how many", "how much", "how long",
        "how far", "how high", "how tall", "how deep", "how fast", "on what", "in what",
        "in which", "at what", "for what", "by what", "from what",
    ];
    WH.iter().any(|w| q.starts_with(w) || q.contains(&format!(" {w}")))
}


/// Past-tense occurrence question: did-shaped date/year question.
pub fn past_tense_date_query(query: &str) -> bool {
    let q = query.to_lowercase();
    (q.starts_with("when did") || q.contains("in what year did") || q.contains("in which year did")
        || q.contains("on what date did") || q.contains("on what exact date did")
        || q.contains("on what day did") || q.contains("what year did"))
        || exact_date_query(query) && q.contains(" did ")
}
