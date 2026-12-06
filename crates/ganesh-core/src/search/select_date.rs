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
        let tcore = t.trim_end_matches(['s', 't', 'r', 'd', 'h', 'n']);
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
        .any(|w| w.len() == 4 && ("1000"..="2099").contains(&w));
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
    body.split(['.', '\n'])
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


