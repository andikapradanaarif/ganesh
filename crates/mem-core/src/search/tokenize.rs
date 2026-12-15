

thread_local! {
    static STEMMER: rust_stemmers::Stemmer = rust_stemmers::Stemmer::create(rust_stemmers::Algorithm::English);
}



const STOPWORDS: &[&str] = &[
    "a", "an", "the", "is", "are", "was", "were", "in", "on", "of", "to", "and", "or", "for",
    "with", "by", "at", "from", "as", "it", "its", "do", "does", "did", "can", "could", "what",
    "which", "who", "whom", "when", "where", "why", "how", "many", "much", "if", "be", "been",
    "has", "have", "had", "not", "no", "than", "that", "this", "these", "those", "under", "over",
    "per", "vs", "into", "their", "there", "between", "within", "during", "originally", "first",
];


/// Raw lowercase alphanumeric tokens, no filtering.
pub(crate) fn raw_tokens(text: &str) -> Vec<String> {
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


pub(crate) fn is_connector(ch: char) -> bool {
    matches!(ch, '.' | '#' | '+' | '_' | '-')
}


/// Additional canonical tokens for symbolic or punctuation-bearing
/// identifiers. The component tokens remain indexed as well; these aliases
/// make forms such as `C#`, `C Sharp`, `c++`, `Node.js`, and `.NET`
/// retrievable without depending on one exact surface punctuation style.
pub(crate) fn identifier_alias_tokens(text: &str) -> Vec<String> {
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


pub(crate) fn keep_token(t: &str) -> bool {
    (t.len() >= 2 || t.bytes().any(|b| b.is_ascii_digit())) && !STOPWORDS.contains(&t)
}


pub(crate) fn stem_token(token: &str) -> String {
    STEMMER.with(|s| s.stem(token).into_owned())
}


/// Quantity units whose singular and plural forms carry different meanings in
/// this corpus (`byte` the type versus `bytes` the unit, for example). These
/// keep their exact surface number instead of being conflated by stemming.
pub(crate) fn exact_number_unit(token: &str) -> bool {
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


pub(crate) fn measurement_question(q: &str) -> bool {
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


pub(crate) fn quantity_question(query: &str) -> bool {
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


pub(crate) fn numeric_token(token: &str) -> bool {
    !token.is_empty() && token.chars().all(|c| c.is_ascii_digit())
}


pub(crate) fn normalize_token(token: &str) -> String {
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
pub(crate) fn symbol_alias_tokens(text: &str) -> Vec<String> {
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
pub(crate) fn fts_query(terms: &[String]) -> String {
    terms
        .iter()
        .map(|t| format!("\"{}\"", t.replace('"', "")))
        .collect::<Vec<_>>()
        .join(" OR ")
}
