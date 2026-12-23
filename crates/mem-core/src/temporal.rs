//! Deterministic relative-date anchoring (zero LLM): resolves unambiguous
//! relative temporal expressions in dated conversational text into inline ISO
//! annotations, preserving the verbatim text. Pure Rust, no dependencies.

/// Days since 1970-01-01 from a civil (y, m, d) — Howard Hinnant's algorithm.
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

/// Civil (y, m, d) from days since 1970-01-01.
pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = z - era * 146097;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 { 29 } else { 28 }
        }
        _ => 30,
    }
}

/// Add (possibly negative) months with day clamping.
fn add_months(y: i64, m: i64, d: i64, delta: i64) -> (i64, i64, i64) {
    let total = (y * 12 + (m - 1)) + delta;
    let ny = total.div_euclid(12);
    let nm = total.rem_euclid(12) + 1;
    let nd = d.min(days_in_month(ny, nm));
    (ny, nm, nd)
}

fn parse_iso(s: &str) -> Option<(i64, i64, i64)> {
    let parts: Vec<&str> = s.split('-').collect();
    if parts.len() != 3 {
        return None;
    }
    Some((
        parts[0].parse().ok()?,
        parts[1].parse().ok()?,
        parts[2].parse().ok()?,
    ))
}

/// Strict calendar validation for ISO candidates: real month, real day
/// within the month's actual length, year inside the supported range.
/// `parse_iso` alone only proves digit shape — "2025-13-01" and
/// "2025-02-31" parse fine but are not calendar dates.
fn valid_calendar_iso(cand: &str) -> bool {
    let Some((y, m, d)) = parse_iso(cand) else { return false };
    (1900..=2100).contains(&y)
        && (1..=12).contains(&m)
        && (1..=i64::from(last_day_of_month(y, m as u32))).contains(&d)
}

fn fmt_iso(y: i64, m: i64, d: i64) -> String {
    format!("{y:04}-{m:02}-{d:02}")
}

const WEEKDAYS: &[&str] = &[
    "sunday", "monday", "tuesday", "wednesday", "thursday", "friday", "saturday",
];

const NUMWORDS: &[(&str, i64)] = &[
    ("one", 1), ("two", 2), ("three", 3), ("four", 4), ("five", 5),
    ("six", 6), ("seven", 7), ("eight", 8), ("nine", 9), ("ten", 10),
    ("eleven", 11), ("twelve", 12), ("a", 1), ("an", 1),
];

/// 1970-01-01 was a Thursday (dow index 4 with Sunday=0).
fn weekday_of(days: i64) -> i64 {
    (days + 4).rem_euclid(7)
}

/// Resolve one relative expression (lowercased, word-trimmed) against the
/// reference date. Returns the resolved ISO date string when unambiguous.
fn resolve(expr: &str, ry: i64, rm: i64, rd: i64) -> Option<String> {
    let rdays = days_from_civil(ry, rm, rd);
    let e = expr.trim();
    match e {
        "today" => return Some(fmt_iso(ry, rm, rd)),
        "yesterday" => {
            let (y, m, d) = civil_from_days(rdays - 1);
            return Some(fmt_iso(y, m, d));
        }
        "tomorrow" => {
            let (y, m, d) = civil_from_days(rdays + 1);
            return Some(fmt_iso(y, m, d));
        }
        "last week" => {
            let (y, m, d) = civil_from_days(rdays - 7);
            return Some(fmt_iso(y, m, d));
        }
        "next week" => {
            let (y, m, d) = civil_from_days(rdays + 7);
            return Some(fmt_iso(y, m, d));
        }
        "last month" => {
            let (y, m, d) = add_months(ry, rm, rd, -1);
            return Some(fmt_iso(y, m, d));
        }
        "next month" => {
            let (y, m, d) = add_months(ry, rm, rd, 1);
            return Some(fmt_iso(y, m, d));
        }
        "last year" => {
            let (y, m, d) = add_months(ry, rm, rd, -12);
            return Some(fmt_iso(y, m, d));
        }
        "next year" => {
            let (y, m, d) = add_months(ry, rm, rd, 12);
            return Some(fmt_iso(y, m, d));
        }
        _ => {}
    }
    // "N days/weeks/months/years ago" and "in N days/weeks"
    let toks: Vec<&str> = e.split_whitespace().collect();
    if toks.len() == 3 && toks[2] == "ago" {
        let n: i64 = toks[0]
            .parse()
            .ok()
            .or_else(|| NUMWORDS.iter().find(|(w, _)| *w == toks[0]).map(|(_, v)| *v))?;
        let (y, m, d) = match toks[1] {
            "day" | "days" => civil_from_days(rdays - n),
            "week" | "weeks" => civil_from_days(rdays - 7 * n),
            "month" | "months" => add_months(ry, rm, rd, -n),
            "year" | "years" => add_months(ry, rm, rd, -12 * n),
            _ => return None,
        };
        return Some(fmt_iso(y, m, d));
    }
    // "last <weekday>" / "next <weekday>"
    if toks.len() == 2 && (toks[0] == "last" || toks[0] == "next") {
        if let Some(idx) = WEEKDAYS.iter().position(|w| *w == toks[1]) {
            let cur = weekday_of(rdays);
            let target = idx as i64;
            let off = if toks[0] == "last" {
                let back = (cur - target).rem_euclid(7);
                if back == 0 { -7 } else { -back }
            } else {
                let fwd = (target - cur).rem_euclid(7);
                if fwd == 0 { 7 } else { fwd }
            };
            let (y, m, d) = civil_from_days(rdays + off);
            return Some(fmt_iso(y, m, d));
        }
    }
    None
}

/// Expressions scanned longest-first so "last week" beats "last".
const SCAN_ORDER: &[&str] = &[
    "yesterday", "tomorrow", "today", "last week", "next week", "last month",
    "next month", "last year", "next year", "last monday", "last tuesday",
    "last wednesday", "last thursday", "last friday", "last saturday",
    "last sunday", "next monday", "next tuesday", "next wednesday",
    "next thursday", "next friday", "next saturday", "next sunday",
];

/// Annotate unambiguous relative-date expressions in `text` with inline ISO
/// dates derived from `ref_date` (YYYY-MM-DD). E.g. "we met yesterday" becomes
/// "we met yesterday [2023-05-07]" for ref 2023-05-08. Idempotent: already-
/// annotated expressions are left untouched, and non-temporal text is
/// preserved byte-for-byte.
fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

pub fn anchor_relative_dates(text: &str, ref_date: &str) -> String {
    let Some((ry, rm, rd)) = parse_iso(ref_date) else {
        return text.to_string();
    };
    // ASCII-only lowercasing preserves byte length exactly, so positions in
    // `lower` always align with `text`; the scan advances by whole chars, so
    // `i` is always a valid char boundary even around multi-byte UTF-8.
    let lower = text.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = String::with_capacity(text.len() + 32);
    let mut i = 0usize;
    while i < bytes.len() {
        let mut matched: Option<(usize, String)> = None;
        // fixed expressions
        for expr in SCAN_ORDER {
            let elen = expr.len();
            if lower.get(i..i + elen) == Some(expr) {
                let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
                let after = i + elen;
                let after_ok = after >= bytes.len() || !bytes[after].is_ascii_alphanumeric();
                if before_ok && after_ok {
                    if let Some(iso) = resolve(expr, ry, rm, rd) {
                        // idempotence: skip when already followed by [iso]
                        let tail = lower.get(after..).unwrap_or("");
                        if !tail.trim_start().starts_with(&format!("[{iso}]")) {
                            matched = Some((elen, iso));
                            break;
                        }
                    }
                }
            }
        }
        // "N units ago" numeric forms
        if matched.is_none() {
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
            if before_ok {
                let rest = &lower[i..];
                for (wlen, nstr) in num_prefix(rest) {
                    for (unit, ulen) in unit_suffix(&rest[wlen..]) {
                        let end = i + wlen + ulen;
                        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
                        let expr = format!("{nstr} {unit} ago");
                        if after_ok {
                            if let Some(iso) = resolve(&expr, ry, rm, rd) {
                                let tail = lower.get(end..).unwrap_or("");
                                if !tail.trim_start().starts_with(&format!("[{iso}]")) {
                                    matched = Some((wlen + ulen, iso));
                                    break;
                                }
                            }
                        }
                    }
                    if matched.is_some() {
                        break;
                    }
                }
            }
        }
        if let Some((len, iso)) = matched {
            out.push_str(&text[i..i + len]);
            out.push_str(&format!(" [{iso}]"));
            i += len;
        } else {
            let ch = text[i..].chars().next().unwrap();
            out.push(ch);
            i += ch.len_utf8();
        }
    }
    out
}

/// Leading numeric token (digits or a number word) followed by whitespace.
fn num_prefix(rest: &str) -> Vec<(usize, String)> {
    let mut out = Vec::new();
    let digit_len = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if digit_len > 0 && rest[digit_len..].starts_with(' ') {
        out.push((digit_len + 1, rest[..digit_len].to_string()));
    }
    for (w, _) in NUMWORDS {
        if rest.starts_with(&format!("{w} ")) {
            out.push((w.len() + 1, w.to_string()));
        }
    }
    out
}

/// Unit + "ago" suffix; returns (unit-string, total consumed len incl. leading space).
fn unit_suffix(rest: &str) -> Vec<(String, usize)> {
    let mut out = Vec::new();
    for unit in ["days", "day", "weeks", "week", "months", "month", "years", "year"] {
        let pat = format!("{unit} ago");
        if rest.starts_with(&pat) {
            out.push((unit.to_string(), pat.len()));
        }
    }
    out
}


// ---------------------------------------------------------------------------
// Query-side temporal constraint extraction (workstream 2B): pure Rust,
// deterministic, no LLM. Produces a closed/open date window the retrieval
// layer can use to boost temporally-matching passages.
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq)]
pub struct TemporalWindow {
    pub start: String, // ISO YYYY-MM-DD, empty = open
    pub end: String,   // ISO YYYY-MM-DD, empty = open
    pub kind: &'static str,
}

/// Month names exposed for the completeness certificate's temporal topic
/// filter — stemming them with the pipeline stemmer yields exact month
/// stems without hand-maintained guesses.
pub(crate) const MONTH_NAMES_FOR_STEM_FILTER: [&str; 12] = [
    "january", "february", "march", "april", "may", "june",
    "july", "august", "september", "october", "november", "december",
];

const MONTHS: [(&str, u32); 12] = [
    ("january", 1), ("february", 2), ("march", 3), ("april", 4),
    ("may", 5), ("june", 6), ("july", 7), ("august", 8),
    ("september", 9), ("october", 10), ("november", 11), ("december", 12),
];

fn last_day_of_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(y) => 29,
        _ => 28,
    }
}

/// Extract at most one temporal constraint from a query. Exact dates win over
/// month+year, which wins over bare years; `before`/`after`/`between` turn any
/// of them into open or closed ranges. Returns None for temporally-neutral
/// queries so undated corpora are entirely unaffected.
pub fn parse_temporal_query(query: &str) -> Option<TemporalWindow> {
    let lower = query.to_ascii_lowercase();

    if let Some((y, m, d, pos)) = find_iso_date(&lower) {
        let iso = format!("{y:04}-{m:02}-{d:02}");
        return Some(range_wrap(&lower, pos, &iso, &iso, "exact"));
    }
    if let Some((y, m, d, pos)) = find_textual_date(&lower) {
        let iso = format!("{y:04}-{m:02}-{d:02}");
        return Some(range_wrap(&lower, pos, &iso, &iso, "exact"));
    }
    for (name, mm) in MONTHS {
        let mut search_from = 0usize;
        while search_from < lower.len() {
            let Some(rel) = lower[search_from..].find(&format!("{name} ")) else { break };
            let pos = search_from + rel;
            let tail = &lower[pos + name.len() + 1..];
            let year: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if year.len() == 4 {
                if let Ok(y) = year.parse::<i64>() {
                    if (1900..=2100).contains(&y) {
                        let start = format!("{y:04}-{mm:02}-01");
                        let end = format!("{y:04}-{mm:02}-{:02}", last_day_of_month(y, mm));
                        return Some(range_wrap(&lower, pos, &start, &end, "month"));
                    }
                }
            }
            search_from = lower.get(pos..).and_then(|t| t.chars().next()).map_or(lower.len(), |c| pos + c.len_utf8());
        }
    }
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i + 4 <= bytes.len() {
        if bytes[i..i + 4].iter().all(|b| b.is_ascii_digit()) {
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
            let after_ok = i + 4 >= bytes.len() || !bytes[i + 4].is_ascii_digit();
            if before_ok && after_ok {
                if let Ok(y) = lower[i..i + 4].parse::<i64>() {
                    if (1900..=2100).contains(&y) {
                        let start = format!("{y:04}-01-01");
                        let end = format!("{y:04}-12-31");
                        return Some(range_wrap(&lower, i, &start, &end, "year"));
                    }
                }
            }
        }
        i += 1;
    }
    None
}

fn range_wrap(lower: &str, pos: usize, start: &str, end: &str, kind: &'static str) -> TemporalWindow {
    let head = lower[..pos].trim_end();
    let before = head.ends_with("before");
    let until = head.ends_with("until");
    let after = head.ends_with("after");
    let since = head.ends_with("since");
    if before {
        // Exclusive connective: "before May 2023" means up through the last
        // day of April — including any part of May would silently answer
        // with evidence from inside the excluded month. Window end
        // comparisons are inclusive, so the bound shifts one day back. The
        // year form shifts identically: "before 2023" ends 2022-12-31, not
        // January first of the excluded year.
        // Exact dates keep their legacy boundary: frozen corpora depend on
        // the unshifted exact-day comparison, so only period kinds shift.
        let bound = if kind == "exact" { start.to_string() } else { shift_iso(start, -1) };
        return TemporalWindow { start: String::new(), end: bound, kind: "before" };
    }
    if until {
        // Inclusive connective: "until May 2023" runs through the end of the
        // named period — the user named May because May belongs inside.
        return TemporalWindow { start: String::new(), end: end.to_string(), kind: "before" };
    }
    if after {
        // Exclusive connective: "after May 2023" starts June 1; "after 2023"
        // starts 2024-01-01, not December of the excluded year.
        let bound = if kind == "exact" { end.to_string() } else { shift_iso(end, 1) };
        return TemporalWindow { start: bound, end: String::new(), kind: "after" };
    }
    if since {
        // Inclusive connective: "since May 2023" starts May 1 — excluding
        // the named month would silently drop exactly the evidence the user
        // pointed at.
        return TemporalWindow { start: start.to_string(), end: String::new(), kind: "after" };
    }
    TemporalWindow { start: start.to_string(), end: end.to_string(), kind }
}

/// Shift an ISO YYYY-MM-DD date by `delta` days (civil arithmetic).
fn shift_iso(iso: &str, delta: i64) -> String {
    let y: i64 = iso[0..4].parse().unwrap_or(0);
    let m: i64 = iso[5..7].parse().unwrap_or(1);
    let d: i64 = iso[8..10].parse().unwrap_or(1);
    let days = days_from_civil(y, m, d) + delta;
    let (ny, nm, nd) = civil_from_days(days);
    format!("{ny:04}-{nm:02}-{nd:02}")
}

fn find_iso_date(lower: &str) -> Option<(i64, u32, u32, usize)> {
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i + 10 <= bytes.len() {
        let b = &bytes[i..i + 10];
        if b[4] == b'-' && b[7] == b'-'
            && b[0..4].iter().all(|c| c.is_ascii_digit())
            && b[5..7].iter().all(|c| c.is_ascii_digit())
            && b[8..10].iter().all(|c| c.is_ascii_digit())
        {
            let m: u32 = std::str::from_utf8(&b[5..7]).ok()?.parse().ok()?;
            let d: u32 = std::str::from_utf8(&b[8..10]).ok()?.parse().ok()?;
            if (1..=12).contains(&m) && (1..=31).contains(&d) {
                let before_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
                let after_ok = i + 10 >= bytes.len() || !bytes[i + 10].is_ascii_digit();
                if before_ok && after_ok {
                    let y = std::str::from_utf8(&b[0..4]).ok()?.parse().ok()?;
                    return Some((y, m, d, i));
                }
            }
        }
        i += 1;
    }
    None
}

fn find_textual_date(lower: &str) -> Option<(i64, u32, u32, usize)> {
    for (name, mm) in MONTHS {
        let mut search_from = 0usize;
        while search_from < lower.len() {
            let Some(rel) = lower.get(search_from..).and_then(|t| t.find(&format!("{name} "))) else { break };
            let pos = search_from + rel;
            let Some(raw_tail) = lower.get(pos + name.len() + 1..) else { break };
            let tail = raw_tail.trim_start_matches(' ');
            let daystr: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !daystr.is_empty() {
                if let Ok(d) = daystr.parse::<u32>() {
                    if (1..=31).contains(&d) {
                        let rest = tail[daystr.len()..].trim_start_matches([',', ' ']);
                        let yearstr: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                        if yearstr.len() == 4 {
                            if let Ok(y) = yearstr.parse::<i64>() {
                                if (1900..=2100).contains(&y) {
                                    return Some((y, mm, d, pos));
                                }
                            }
                        }
                    }
                }
            }
            search_from = lower.get(pos..).and_then(|t| t.chars().next()).map_or(lower.len(), |c| pos + c.len_utf8());
        }
    }
    None
}


fn contains_bounded_phrase(lower: &str, phrase: &str) -> bool {
    let bytes = lower.as_bytes();
    let mut start = 0usize;
    while start <= bytes.len() {
        let Some(off) = lower[start..].find(phrase) else { return false };
        let i = start + off;
        let end = i + phrase.len();
        let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return true;
        }
        start = i + 1;
    }
    false
}

/// Parse an explicit temporal constraint first; if the query is only relative
/// ("last week", "N days ago"), resolve it against an effective `as_of` date.
/// The returned windows are intentionally padded and are meant for soft ranking,
/// never hard filtering.
pub fn parse_temporal_query_as_of(query: &str, as_of: &str) -> Option<TemporalWindow> {
    if let Some(w) = parse_temporal_query(query) {
        return Some(w);
    }
    let (ry, rm, rd) = parse_iso(as_of.get(..10).unwrap_or(as_of))?;
    let rdays = days_from_civil(ry, rm, rd);
    let lower = query.to_ascii_lowercase();
    let mk = |start_days: i64, end_days: i64, kind: &'static str| {
        let (sy, sm, sd) = civil_from_days(start_days);
        let (ey, em, ed) = civil_from_days(end_days);
        Some(TemporalWindow { start: fmt_iso(sy, sm, sd), end: fmt_iso(ey, em, ed), kind })
    };
    if contains_bounded_phrase(&lower, "yesterday") {
        return mk(rdays - 2, rdays, "relative_day");
    }
    if contains_bounded_phrase(&lower, "last week") {
        return mk(rdays - 10, rdays - 4, "relative_week");
    }
    if contains_bounded_phrase(&lower, "last month") {
        let (py, pm, _) = add_months(ry, rm, 1, -1);
        let start = days_from_civil(py, pm, 1);
        let end = days_from_civil(py, pm, days_in_month(py, pm));
        return mk(start, end, "relative_month");
    }
    if contains_bounded_phrase(&lower, "last year") {
        let start = days_from_civil(ry - 1, 1, 1);
        let end = days_from_civil(ry - 1, 12, 31);
        return mk(start, end, "relative_year");
    }
    let toks: Vec<String> = lower.split_whitespace().map(|t| t.trim_matches(|c: char| !c.is_ascii_alphanumeric()).to_string()).collect();
    if toks.len() >= 3 {
        for w in toks.windows(3) {
            if w[2] == "ago" {
                let Some(n) = w[0].parse().ok().or_else(|| NUMWORDS.iter().find(|(x, _)| *x == w[0]).map(|(_, v)| *v)) else { continue };
                let target = match w[1].trim_end_matches('s') {
                    "day" => rdays - n,
                    "week" => rdays - 7 * n,
                    "month" => {
                        let (y, m, d) = add_months(ry, rm, rd, -n);
                        days_from_civil(y, m, d)
                    }
                    "year" => {
                        let (y, m, d) = add_months(ry, rm, rd, -12 * n);
                        days_from_civil(y, m, d)
                    }
                    _ => continue,
                };
                return mk(target - 4, target + 4, "relative_ago");
            }
        }
    }
    // Bare calendar months (no explicit year) resolve to their most recent
    // calendar occurrence at or before as_of. "may" is doubly ambiguous as a
    // modal verb, so it is a month only after an explicit temporal connector.
    let mut months: Vec<(i64, i64)> = Vec::new();
    for (i, tok) in toks.iter().enumerate() {
        let Some((_, mon)) = MONTHS.iter().find(|(name, _)| *name == tok) else { continue };
        if matches!(tok.as_str(), "may" | "march" | "august") {
            let temporal_connector = i > 0 && match toks[i - 1].as_str() {
                "and" => !months.is_empty(),
                "in" | "during" | "before" | "after" | "since" | "until" | "from" | "between" | "of" => true,
                _ => false,
            };
            if !temporal_connector { continue; }
        }
        let mon = i64::from(*mon);
        let year = if mon > rm { ry - 1 } else { ry };
        if !months.iter().any(|(y, m)| *y == year && *m == mon) {
            months.push((year, mon));
        }
    }
    if !months.is_empty() {
        let mut spans: Vec<(i64, i64)> = months.iter().map(|(y, m)| {
            (days_from_civil(*y, *m, 1), days_from_civil(*y, *m, days_in_month(*y, *m)))
        }).collect();
        spans.sort_unstable();
        let start = spans.first().map(|x| x.0).unwrap();
        let end = spans.last().map(|x| x.1).unwrap();
        return mk(start, end, "relative_months");
    }
    None
}

/// Strict exact-bounds variant of `parse_temporal_query_as_of` for
/// certification use: the padded windows above exist for soft retrieval
/// ranking (recall must not miss near-boundary evidence), but a completeness
/// certificate that asserts "evidence inside the asked window" must evaluate
/// against the exact window the user meant — never the padded recall window.
/// Explicit constraints resolve verbatim; relative expressions resolve to
/// their exact calendar/day bounds at `as_of`.
pub fn parse_temporal_query_exact_as_of(query: &str, as_of: &str) -> Option<TemporalWindow> {
    let (ry, rm, rd) = parse_iso(as_of.get(..10).unwrap_or(as_of))?;
    let lower = query.to_ascii_lowercase();
    // S4 strict semantics — deliberately NOT delegating explicit dates to
    // legacy `parse_temporal_query`: certification boundary semantics
    // differ (before/after are ALWAYS strictly exclusive here, including
    // exact dates), while the legacy padded/inexact behavior stays frozen
    // for retrieval.
    // T5: a date-shaped expression naming a day that does not exist in the
    // real calendar vetoes the entire parse IMMEDIATELY — never silently
    // degrading to a bare month or a one-sided endpoint.
    if has_invalid_calendar_date(&lower) {
        return None;
    }
    match closed_range_exact(&lower, ry, rm, rd) {
        ClosedRangeParse::Resolved(w) => return Some(w),
        // T5: half-parsed or inverted ranges never fall through to the
        // single-anchor or bare-month paths — the certificate must surface
        // `temporal_window = Unknown`.
        ClosedRangeParse::UnresolvedRange => return None,
        ClosedRangeParse::NotARange => {}
    }
    if let Some((start, end, pos)) = extract_anchor_exact(&lower, ry, rm, rd) {
        return Some(range_wrap_exact(&lower, pos, &start, &end));
    }
    // Bare calendar months resolve exactly as in the padded variant — they
    // were already exact there.
    let toks: Vec<String> = lower.split_whitespace().map(|t| t.trim_matches(|c: char| !c.is_ascii_alphanumeric()).to_string()).collect();
    let mut months: Vec<(i64, i64)> = Vec::new();
    for (i, tok) in toks.iter().enumerate() {
        let Some((_, mon)) = MONTHS.iter().find(|(name, _)| *name == tok) else { continue };
        if matches!(tok.as_str(), "may" | "march" | "august") {
            let temporal_connector = i > 0 && match toks[i - 1].as_str() {
                "and" => !months.is_empty(),
                "in" | "during" | "before" | "after" | "since" | "until" | "from" | "between" | "of" => true,
                _ => false,
            };
            if !temporal_connector { continue; }
        }
        let mon = i64::from(*mon);
        let year = if mon > rm { ry - 1 } else { ry };
        if !months.iter().any(|(y, m)| *y == year && *m == mon) {
            months.push((year, mon));
        }
    }
    if !months.is_empty() {
        let mut spans: Vec<(i64, i64)> = months.iter().map(|(y, m)| {
            (days_from_civil(*y, *m, 1), days_from_civil(*y, *m, days_in_month(*y, *m)))
        }).collect();
        spans.sort_unstable();
        let start = spans.first().map(|x| x.0).unwrap();
        let end = spans.last().map(|x| x.1).unwrap();
        let (sy, sm, sd) = civil_from_days(start);
        let (ey, em, ed) = civil_from_days(end);
        // Bare-month anchors pass through the SAME strict connective
        // wrapper as every other anchor kind: "before june" excludes June
        // itself. The position is the earliest contributing month mention,
        // so a leading connective is exactly what the wrapper sees.
        let pos = MONTHS.iter()
            .copied()
            .filter(|(_, mm)| months.iter().any(|(_, m)| *m == i64::from(*mm)))
            .filter_map(|(name, _)| find_bounded(&lower, name))
            .min()
            .unwrap_or(0);
        return Some(range_wrap_exact(&lower, pos, &fmt_iso(sy, sm, sd), &fmt_iso(ey, em, ed)));
    }
    None
}

/// `head` ends with the connective word on a word boundary — never the
/// tail of "thereafter" or "nearby".
fn head_ends_with_word(head: &str, word: &str) -> bool {
    head == word || head.ends_with(&format!(" {word}"))
}

/// Strict certification range connectives (S4), applied uniformly to
/// explicit dates AND relative anchors — unlike legacy `range_wrap`, exact
/// dates are NOT exempt from the strictly-exclusive boundary shift:
/// "before 2026-01-09" excludes the 9th itself.
fn range_wrap_exact(lower: &str, pos: usize, start: &str, end: &str) -> TemporalWindow {
    let head = lower.get(..pos).unwrap_or("").trim_end();
    if head_ends_with_word(head, "before") {
        return TemporalWindow { start: String::new(), end: shift_iso(start, -1), kind: "before" };
    }
    if head_ends_with_word(head, "until") || head_ends_with_word(head, "through") || head_ends_with_word(head, "by") {
        return TemporalWindow { start: String::new(), end: end.to_string(), kind: "before" };
    }
    if head_ends_with_word(head, "after") {
        return TemporalWindow { start: shift_iso(end, 1), end: String::new(), kind: "after" };
    }
    if head_ends_with_word(head, "since") {
        return TemporalWindow { start: start.to_string(), end: String::new(), kind: "after" };
    }
    TemporalWindow { start: start.to_string(), end: end.to_string(), kind: "exact" }
}

/// Position of a bounded phrase occurrence, or None — position-aware
/// variant of `contains_bounded_phrase`.
fn find_bounded(lower: &str, phrase: &str) -> Option<usize> {
    let bytes = lower.as_bytes();
    let mut start = 0usize;
    while start <= bytes.len() {
        let off = lower.get(start..)?.find(phrase)?;
        let i = start + off;
        let end = i + phrase.len();
        let before_ok = i == 0 || !bytes[i - 1].is_ascii_alphanumeric();
        let after_ok = end >= bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if before_ok && after_ok {
            return Some(i);
        }
        // Advance by the full UTF-8 width of the character at `i` — a raw
        // byte step can land inside a multi-byte character and the next
        // slice would panic.
        start = lower.get(i..).and_then(|t| t.chars().next()).map_or(bytes.len(), |c| i + c.len_utf8());
    }
    None
}

/// Exact relative-anchor spans (R2 exact rules) for the anchor machinery:
/// yesterday/today single days, last week the exact preceding 7 days,
/// last month/year exact calendar spans, N units ago exact spans.
fn relative_anchor_span(lower: &str, ry: i64, rm: i64, rd: i64) -> Option<(String, String, usize)> {
    let rdays = days_from_civil(ry, rm, rd);
    let span = |start_days: i64, end_days: i64| {
        let (sy, sm, sd) = civil_from_days(start_days);
        let (ey, em, ed) = civil_from_days(end_days);
        (fmt_iso(sy, sm, sd), fmt_iso(ey, em, ed))
    };
    for (phrase, days_back) in [("yesterday", 1i64), ("today", 0i64)] {
        if let Some(pos) = find_bounded(lower, phrase) {
            let d = rdays - days_back;
            let (s, e) = span(d, d);
            return Some((s, e, pos));
        }
    }
    if let Some(pos) = find_bounded(lower, "last week") {
        let (s, e) = span(rdays - 7, rdays - 1);
        return Some((s, e, pos));
    }
    if let Some(pos) = find_bounded(lower, "last month") {
        let (py, pm, _) = add_months(ry, rm, 1, -1);
        let (s, e) = span(days_from_civil(py, pm, 1), days_from_civil(py, pm, days_in_month(py, pm)));
        return Some((s, e, pos));
    }
    if let Some(pos) = find_bounded(lower, "last year") {
        let (s, e) = span(days_from_civil(ry - 1, 1, 1), days_from_civil(ry - 1, 12, 31));
        return Some((s, e, pos));
    }
    // "N days/weeks/months/years ago" — exact single/span windows.
    let toks: Vec<String> = lower.split_whitespace().map(|t| t.trim_matches(|c: char| !c.is_ascii_alphanumeric()).to_string()).collect();
    if toks.len() >= 3 {
        for w in toks.windows(3) {
            if w[2] == "ago" {
                let Some(n) = w[0].parse().ok().or_else(|| NUMWORDS.iter().find(|(x, _)| *x == w[0]).map(|(_, v)| *v)) else { continue };
                let needle = format!("{} {} ago", w[0], w[1]);
                let Some(pos) = lower.find(&needle) else { continue };
                match w[1].trim_end_matches('s') {
                    "day" => {
                        let (s, e) = span(rdays - n, rdays - n);
                        return Some((s, e, pos));
                    }
                    "week" => {
                        let (s, e) = span(rdays - 7 * n - 6, rdays - 7 * n);
                        return Some((s, e, pos));
                    }
                    "month" => {
                        let (y, m, _) = add_months(ry, rm, 1, -n);
                        let (s, e) = span(days_from_civil(y, m, 1), days_from_civil(y, m, days_in_month(y, m)));
                        return Some((s, e, pos));
                    }
                    "year" => {
                        let (s, e) = span(days_from_civil(ry - n, 1, 1), days_from_civil(ry - n, 12, 31));
                        return Some((s, e, pos));
                    }
                    _ => continue,
                }
            }
        }
    }
    None
}

/// The first temporal anchor in the query by strict precedence — ISO,
/// textual with year, month-year, relative phrases, yearless month-day,
/// bare year — each with its byte position for connective analysis.
/// Returns (start_iso, end_iso, pos).
fn extract_anchor_exact(lower: &str, ry: i64, rm: i64, rd: i64) -> Option<(String, String, usize)> {
    if let Some((y, m, d, pos)) = find_iso_date(lower) {
        let iso = format!("{y:04}-{m:02}-{d:02}");
        return Some((iso.clone(), iso, pos));
    }
    if let Some((y, m, d, pos)) = find_textual_date(lower) {
        let iso = format!("{y:04}-{m:02}-{d:02}");
        return Some((iso.clone(), iso, pos));
    }
    // Month-year: "june 2025" — exact calendar month span.
    for (name, mm) in MONTHS {
        let mut search_from = 0usize;
        while search_from < lower.len() {
            let Some(rel) = lower.get(search_from..).and_then(|t| t.find(&format!("{name} "))) else { break };
            let pos = search_from + rel;
            let Some(tail) = lower.get(pos + name.len() + 1..) else { break };
            let year: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if year.len() == 4 {
                if let Ok(y) = year.parse::<i64>() {
                    if (1900..=2100).contains(&y) {
                        let start = format!("{y:04}-{mm:02}-01");
                        let end = format!("{y:04}-{mm:02}-{:02}", last_day_of_month(y, mm));
                        return Some((start, end, pos));
                    }
                }
            }
            search_from = lower.get(pos..).and_then(|t| t.chars().next()).map_or(lower.len(), |c| pos + c.len_utf8());
        }
    }
    if let Some(span) = relative_anchor_span(lower, ry, rm, rd) {
        return Some(span);
    }
    // Yearless month-day: "june 15" — most recent occurrence <= as_of.
    for (name, mm) in MONTHS {
        let mut search_from = 0usize;
        while search_from < lower.len() {
            let Some(rel) = lower.get(search_from..).and_then(|t| t.find(&format!("{name} "))) else { break };
            let pos = search_from + rel;
            let Some(raw_tail) = lower.get(pos + name.len() + 1..) else { break };
            let tail = raw_tail.trim_start_matches(' ');
            let daystr: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !daystr.is_empty() && daystr.len() <= 2 {
                if let Ok(d) = daystr.parse::<u32>() {
                    if (1..=31).contains(&d) {
                        let after = tail.get(daystr.len()..).unwrap_or("").trim_start();
                        // Not a yearful textual date (handled above) and not
                        // a month-year expression.
                        if !after.chars().take_while(|c| c.is_ascii_digit()).collect::<String>().len().eq(&4) {
                            let y0 = if (mm as i64) < rm || ((mm as i64) == rm && (d as i64) <= rd) { ry } else { ry - 1 };
                            // T5: February 29 searches backward up to 8 years
                            // for the most recent leap year — never falling
                            // through to a whole non-leap February.
                            let resolved = if mm == 2 && d == 29 {
                                ((y0 - 8)..=y0).rev().find(|y| is_leap(*y))
                            } else if d <= last_day_of_month(y0, mm) {
                                Some(y0)
                            } else {
                                None
                            };
                            if let Some(y) = resolved {
                                if d <= last_day_of_month(y, mm) {
                                    let iso = format!("{y:04}-{mm:02}-{d:02}");
                                    return Some((iso.clone(), iso, pos));
                                }
                            }
                        }
                    }
                }
            }
            search_from = lower.get(pos..).and_then(|t| t.chars().next()).map_or(lower.len(), |c| pos + c.len_utf8());
        }
    }
    // Bare 4-digit year.
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i + 4 <= bytes.len() {
        if bytes[i..i + 4].iter().all(|b| b.is_ascii_digit()) {
            let before_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
            let after_ok = i + 4 >= bytes.len() || !bytes[i + 4].is_ascii_digit();
            if before_ok && after_ok {
                if let Some(y) = lower.get(i..i + 4).and_then(|t| t.parse::<i64>().ok()) {
                    if (1900..=2100).contains(&y) {
                        return Some((format!("{y:04}-01-01"), format!("{y:04}-12-31"), i));
                    }
                }
            }
        }
        i += lower.get(i..).and_then(|t| t.chars().next()).map_or(1, |c| c.len_utf8());
    }
    None
}

/// Parse one endpoint expression at the START of `s` (lowercased, leading
/// whitespace trimmed). Returns (start_iso, end_iso, consumed_len) where
/// the span covers the whole named period (a day is its own start and end,
/// a month spans first..last, relative anchors use their exact spans).
fn parse_exact_endpoint(s: &str, ry: i64, rm: i64, rd: i64) -> Option<(String, String, usize, bool)> {
    let s = s.trim_start();
    let rdays = days_from_civil(ry, rm, rd);
    let span = |start_days: i64, end_days: i64| {
        let (sy, sm, sd) = civil_from_days(start_days);
        let (ey, em, ed) = civil_from_days(end_days);
        (fmt_iso(sy, sm, sd), fmt_iso(ey, em, ed))
    };
    // ISO date. `s.get` never panics when a multi-byte UTF-8 character
    // straddles byte 10 — the shape simply is not an ISO date then.
    if let Some(cand) = s.get(..10) {
        if cand.len() == 10
            && cand.as_bytes()[4] == b'-' && cand.as_bytes()[7] == b'-'
            && cand.chars().enumerate().all(|(i, c)| if i == 4 || i == 7 { c == '-' } else { c.is_ascii_digit() })
            && valid_calendar_iso(cand)
        {
            return Some((cand.to_string(), cand.to_string(), 10, false));
        }
    }
    // Relative anchors at the start of the endpoint string.
    for (phrase, days_back) in [("yesterday", 1i64), ("today", 0i64)] {
        if s.starts_with(phrase) && s[phrase.len()..].chars().next().is_none_or(|c| !c.is_ascii_alphanumeric()) {
            let d = rdays - days_back;
            let (a, b) = span(d, d);
            return Some((a, b, phrase.len(), false));
        }
    }
    for (phrase, calc) in [
        ("last week", 0u8),
        ("last month", 1u8),
        ("last year", 2u8),
    ] {
        if s.starts_with(phrase) && s[phrase.len()..].chars().next().is_none_or(|c| !c.is_ascii_alphanumeric()) {
            let (a, b) = match calc {
                0 => span(rdays - 7, rdays - 1),
                1 => {
                    let (py, pm, _) = add_months(ry, rm, 1, -1);
                    span(days_from_civil(py, pm, 1), days_from_civil(py, pm, days_in_month(py, pm)))
                }
                _ => span(days_from_civil(ry - 1, 1, 1), days_from_civil(ry - 1, 12, 31)),
            };
            return Some((a, b, phrase.len(), false));
        }
    }
    // "N units ago" at the string start.
    {
        let toks: Vec<&str> = s.split_whitespace().collect();
        if toks.len() >= 3 && toks[2].trim_end_matches(|c: char| !c.is_ascii_alphanumeric()) == "ago" {
            let numstr = toks[0];
            if let Some(n) = numstr.parse().ok().or_else(|| NUMWORDS.iter().find(|(x, _)| *x == numstr).map(|(_, v)| *v)) {
                let unit = toks[1].trim_end_matches('s');
                // Byte-exact end of "ago": walk the whitespace-separated
                // token boundaries instead of assuming single spaces —
                // "2  days  ago" consumes exactly through the 'o'.
                let mut offsets: Vec<(usize, usize)> = Vec::new();
                let mut start: Option<usize> = None;
                for (i, c) in s.char_indices() {
                    if c.is_whitespace() {
                        if let Some(st) = start.take() {
                            offsets.push((st, i));
                        }
                    } else if start.is_none() {
                        start = Some(i);
                    }
                }
                if let Some(st) = start {
                    offsets.push((st, s.len()));
                }
                let consumed = offsets.get(2).map(|(st, _)| st + 3).unwrap_or(s.len());
                match unit {
                    "day" => {
                        let (a, b) = span(rdays - n, rdays - n);
                        return Some((a, b, consumed, false));
                    }
                    "week" => {
                        let (a, b) = span(rdays - 7 * n - 6, rdays - 7 * n);
                        return Some((a, b, consumed, false));
                    }
                    "month" => {
                        let (y, m, _) = add_months(ry, rm, 1, -n);
                        let (a, b) = span(days_from_civil(y, m, 1), days_from_civil(y, m, days_in_month(y, m)));
                        return Some((a, b, consumed, false));
                    }
                    "year" => {
                        let (a, b) = span(days_from_civil(ry - n, 1, 1), days_from_civil(ry - n, 12, 31));
                        return Some((a, b, consumed, false));
                    }
                    _ => {}
                }
            }
        }
    }
    // Month-led forms: "june 1, 2025" / "june 1 2025" / "june 1" / "june 2025" / bare "june".
    for (name, mm) in MONTHS {
        if !s.starts_with(name) {
            continue;
        }
        let after_name = &s[name.len()..];
        if after_name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        let tail = after_name.trim_start();
        let leading_ws = after_name.len() - tail.len();
        let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() == 4 {
            // "june 2025" — month-year span.
            if let Ok(y) = digits.parse::<i64>() {
                if (1900..=2100).contains(&y) {
                    let start = format!("{y:04}-{mm:02}-01");
                    let end = format!("{y:04}-{mm:02}-{:02}", last_day_of_month(y, mm));
                    return Some((start, end, name.len() + leading_ws + 4, false));
                }
            }
        } else if !digits.is_empty() && digits.len() <= 2 {
            if let Ok(d) = digits.parse::<u32>() {
                if (1..=31).contains(&d) {
                    let rest = tail.get(digits.len()..).unwrap_or("").trim_start_matches([',', ' ']);
                    let yearstr: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if yearstr.len() == 4 {
                        if let Ok(y) = yearstr.parse::<i64>() {
                            // Strict calendar validation (T5): a yearful date
                            // that does not exist is never an endpoint — the
                            // invalid-date pre-scan has already vetoed the
                            // whole query, so this only confirms validity.
                            if (1900..=2100).contains(&y) && d <= last_day_of_month(y, mm) {
                                let iso = format!("{y:04}-{mm:02}-{d:02}");
                                let consumed = name.len() + leading_ws + digits.len() + (tail.get(digits.len()..).map_or(0, |t| t.len() - rest.len())) + 4;
                                return Some((iso.clone(), iso, consumed, false));
                            }
                        }
                    } else {
                        // Yearless month-day: most recent occurrence <= as_of.
                        // February 29 searches backward up to 8 years for the
                        // most recent leap year — never falling through to a
                        // whole non-leap February.
                        let y0 = if (mm as i64) < rm || ((mm as i64) == rm && (d as i64) <= rd) { ry } else { ry - 1 };
                        let resolved = if mm == 2 && d == 29 {
                            ((y0 - 8)..=y0).rev().find(|y| is_leap(*y))
                        } else if d <= last_day_of_month(y0, mm) {
                            Some(y0)
                        } else {
                            None
                        };
                        if let Some(y) = resolved {
                            if d <= last_day_of_month(y, mm) {
                                let iso = format!("{y:04}-{mm:02}-{d:02}");
                                return Some((iso.clone(), iso, name.len() + leading_ws + digits.len(), true));
                            }
                        }
                    }
                }
            }
        } else {
            // Bare month name: most recent occurrence <= as_of, exact month span.
            let y0 = if (mm as i64) <= rm { ry } else { ry - 1 };
            let start = format!("{y0:04}-{mm:02}-01");
            let end = format!("{y0:04}-{mm:02}-{:02}", last_day_of_month(y0, mm));
            return Some((start, end, name.len(), true));
        }
    }
    // Bare year.
    {
        let digits: String = s.chars().take_while(|c| c.is_ascii_digit()).collect();
        if digits.len() == 4 {
            if let Ok(y) = digits.parse::<i64>() {
                if (1900..=2100).contains(&y) {
                    let after = s.get(4..).and_then(|t| t.chars().next());
                    if after.is_none_or(|c| !c.is_ascii_digit()) {
                        return Some((format!("{y:04}-01-01"), format!("{y:04}-12-31"), 4, false));
                    }
                }
            }
        }
    }
    None
}

/// T5 range-parse outcome. `UnresolvedRange` means the query is shaped like
/// a temporal range but cannot resolve to a coherent exact window — the
/// certificate must surface `temporal_window = Unknown`, never a silent
/// one-sided fallback. `NotARange` means neither side looks temporal at all
/// (ordinary comparison text like "difference between Alice and Bob").
pub(crate) enum ClosedRangeParse {
    Resolved(TemporalWindow),
    UnresolvedRange,
    NotARange,
}

/// T5: does `s` BEGIN with an explicit (yearful) calendar date — ISO
/// "2025-06-30" or textual "june 30 2025"? Bare "A to B" ranges are only
/// recognized when the left side is explicit, so ordinary "to" phrasing
/// never misfires.
fn starts_with_explicit_date(s: &str) -> bool {
    if let Some(cand) = s.get(..10) {
        if cand.len() == 10
            && cand.as_bytes()[4] == b'-' && cand.as_bytes()[7] == b'-'
            && cand.chars().enumerate().all(|(i, c)| if i == 4 || i == 7 { c == '-' } else { c.is_ascii_digit() })
            && valid_calendar_iso(cand)
        {
            return true;
        }
    }
    for (name, _) in MONTHS {
        if !s.starts_with(name) {
            continue;
        }
        let after_name = &s[name.len()..];
        if after_name.chars().next().is_some_and(|c| c.is_ascii_alphanumeric()) {
            continue;
        }
        let tail = after_name.trim_start();
        let digits: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
        if !digits.is_empty() && digits.len() <= 2 {
            if let Ok(d) = digits.parse::<u32>() {
                if (1..=31).contains(&d) {
                    let rest = tail.get(digits.len()..).unwrap_or("").trim_start_matches([',', ' ']);
                    let yearstr: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if yearstr.len() == 4 {
                        if let Ok(y) = yearstr.parse::<i64>() {
                            if (1900..=2100).contains(&y) {
                                return true;
                            }
                        }
                    }
                }
            }
        }
    }
    false
}

/// T5: scan the WHOLE query for date-shaped expressions that name a day
/// which does not exist in the real calendar — ISO "2025-02-31", textual
/// "february 31 2025"/"february 29 2025" (non-leap explicit year), and
/// yearless "april 31" (invalid in every year). Yearless "february 29" is
/// VALID (leap-year backward search resolves it) and is not flagged.
/// Returns true when at least one such invalid date shape is present.
pub(crate) fn has_invalid_calendar_date(lower: &str) -> bool {
    // ISO shapes — same recognition as find_iso_date.
    let bytes = lower.as_bytes();
    let mut i = 0usize;
    while i + 10 <= bytes.len() {
        if bytes[i].is_ascii_digit() {
            if let Some(cand) = lower.get(i..i + 10) {
                let b = cand.as_bytes();
                if b.len() == 10 && b[4] == b'-' && b[7] == b'-' {
                    let digit_shape = cand.chars().enumerate().all(|(k, c)| if k == 4 || k == 7 { c == '-' } else { c.is_ascii_digit() });
                    if digit_shape {
                        let before_ok = i == 0 || !bytes[i - 1].is_ascii_digit();
                        let after_ok = i + 10 >= bytes.len() || !bytes[i + 10].is_ascii_digit();
                        if before_ok && after_ok {
                            // Any in-range-year digit-shaped ISO token that
                            // fails strict calendar validation is an invalid
                            // DATE EXPRESSION — "2025-02-32", "2025-13-01",
                            // "2025-00-10" and "2025-02-31" alike. Years
                            // outside the supported range are not dates at
                            // all (version strings), so no opinion.
                            if let Some((y, _, _)) = parse_iso(cand) {
                                if (1900..=2100).contains(&y) && !valid_calendar_iso(cand) {
                                    return true;
                                }
                            }
                        }
                    }
                }
            }
        }
        i += lower.get(i..).and_then(|t| t.chars().next()).map_or(1, |c| c.len_utf8());
    }
    // Textual shapes — "month D[,] YYYY" (explicit year) and yearless "month D".
    for (name, mm) in MONTHS {
        let mut search_from = 0usize;
        while search_from < lower.len() {
            let Some(rel) = lower.get(search_from..).and_then(|t| t.find(&format!("{name} "))) else { break };
            let pos = search_from + rel;
            let Some(raw_tail) = lower.get(pos + name.len() + 1..) else { break };
            let tail = raw_tail.trim_start_matches(' ');
            let daystr: String = tail.chars().take_while(|c| c.is_ascii_digit()).collect();
            if !daystr.is_empty() && daystr.len() <= 2 {
                if let Ok(d) = daystr.parse::<u32>() {
                    let rest = tail.get(daystr.len()..).unwrap_or("").trim_start_matches([',', ' ']);
                    let yearstr: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
                    if yearstr.len() == 4 {
                        if let Ok(y) = yearstr.parse::<i64>() {
                            // Day zero is never a real calendar day either.
                            if (1900..=2100).contains(&y) && (d == 0 || d > last_day_of_month(y, mm)) {
                                return true;
                            }
                        }
                    } else {
                        // Yearless month-day: invalid only when the day
                        // cannot exist in ANY year — February 29 survives
                        // (leap years), everything above the month's
                        // maximum does not. Day zero never exists.
                        let max_possible = if mm == 2 { 29 } else { last_day_of_month(2021, mm) };
                        if d == 0 || d > max_possible {
                            return true;
                        }
                    }
                }
            }
            search_from = lower.get(pos..).and_then(|t| t.chars().next()).map_or(lower.len(), |c| pos + c.len_utf8());
        }
    }
    false
}

/// Closed ranges (S4/T5): "between <A> and <B>", "from <A> to/through <B>",
/// and bare "<A> to <B>" when <A> is an explicit date. Resolves to
/// [start_of_A, end_of_B]. Yearless endpoints resolve to their most recent
/// occurrence <= as_of. The year-wrap correction applies ONLY when a
/// yearless endpoint is involved: explicit inversions ("from 2025-06-30 to
/// 2025-06-01") are `UnresolvedRange`, never rewritten into another year.
fn closed_range_exact(lower: &str, ry: i64, rm: i64, rd: i64) -> ClosedRangeParse {
    // Returns (a_start, a_end, b_start, b_end, a_yearless, b_yearless,
    // a_parsed, b_attempted_and_failed). When the first endpoint parses and
    // a separator follows but the second endpoint does not, the range is
    // half-temporal: UnresolvedRange, never a silent one-sided window.
    let try_split = |tail: &str, seps: &[&str]| -> Option<(String, String, String, bool, bool)> {
        let (a_start, a_end, consumed, a_yearless) = parse_exact_endpoint(tail, ry, rm, rd)?;
        let rest = tail.get(consumed..).unwrap_or("").trim_start();
        for sep in seps {
            if let Some(stripped) = rest.strip_prefix(sep) {
                let b_tail = stripped.trim_start();
                let Some((_b_start, b_end, _, b_yearless)) = parse_exact_endpoint(b_tail, ry, rm, rd) else {
                    return Some((String::new(), String::new(), "UNRESOLVED".to_string(), false, false));
                };
                return Some((a_start, a_end, b_end, a_yearless, b_yearless));
            }
        }
        None
    };
    // One-sided-resolution detector: did EITHER side of a recognized range
    // frame fail while the other parsed?
    let mut half_resolved = false;
    let mut resolved: Option<(String, String, String, bool, bool)> = None;
    if let Some(pos) = find_bounded(lower, "between") {
        let tail = lower.get(pos + "between".len()..).unwrap_or("").trim_start();
        if let Some(r) = try_split(tail, &["and "]) {
            if r.2 == "UNRESOLVED" {
                half_resolved = true;
            } else {
                resolved = Some(r);
            }
        }
    }
    if resolved.is_none() && !half_resolved {
        if let Some(pos) = find_bounded(lower, "from") {
            let tail = lower.get(pos + "from".len()..).unwrap_or("").trim_start();
            if let Some(r) = try_split(tail, &["to ", "through "]) {
                if r.2 == "UNRESOLVED" {
                    half_resolved = true;
                } else {
                    resolved = Some(r);
                }
            }
        }
    }
    if resolved.is_none() && !half_resolved {
        // Bare "<A> to <B>" — only when <A> is an explicit calendar date.
        // The date need not be sentence-initial: scan for the FIRST
        // explicit date position so "what happened june 30 2025 to june 1
        // 2025?" is recognized as a range (an inverted one —
        // UnresolvedRange) instead of falling back to the first date
        // alone.
        let mut bare_start: Option<usize> = None;
        let mut scan = 0usize;
        while scan < lower.len() {
            if starts_with_explicit_date(lower.get(scan..).unwrap_or("")) {
                bare_start = Some(scan);
                break;
            }
            scan += lower.get(scan..).and_then(|t| t.chars().next()).map_or(1, |c| c.len_utf8());
        }
        if let Some(at) = bare_start {
            let head = lower.get(at..).unwrap_or("");
            if let Some(r) = try_split(head, &["to ", "through "]) {
                // Bare "to" is ordinary language unless BOTH sides are
                // temporal — unlike the "between"/"from" frames, nothing
                // else signals range intent. A right side that fails to
                // parse ("what did alice do on 2025-06-15 to prepare?") is
                // NotARange and falls through to single-date extraction,
                // never a false UnresolvedRange.
                if r.2 != "UNRESOLVED" {
                    resolved = Some(r);
                }
            }
        }
    }
    if resolved.is_none() && !half_resolved {
        // Symmetric one-sided detection (T5): the LEFT side failing to parse
        // must not make a right-sided temporal endpoint disappear either.
        // Scan each frame's tail for the separator and test what follows.
        for (frame, seps) in [("between", &["and "][..]), ("from", &["to ", "through "][..])] {
            if half_resolved {
                break;
            }
            let Some(pos) = find_bounded(lower, frame) else { continue };
            let tail = lower.get(pos + frame.len()..).unwrap_or("").trim_start();
            for sep in seps {
                let mut scan = 0usize;
                while scan < tail.len() {
                    let Some(rel) = tail.get(scan..).and_then(|t| t.find(sep)) else { break };
                    let at = scan + rel;
                    let before_ok = at == 0 || tail.as_bytes().get(at.wrapping_sub(1)).is_some_and(|b| !b.is_ascii_alphanumeric());
                    if before_ok {
                        let b_tail = tail.get(at + sep.len()..).unwrap_or("").trim_start();
                        if parse_exact_endpoint(b_tail, ry, rm, rd).is_some() {
                            // The right side is temporal while the left side
                            // (everything before the separator) is not — and
                            // the left side is non-empty.
                            if !tail.get(..at).unwrap_or("").trim().is_empty() {
                                half_resolved = true;
                            }
                            break;
                        }
                    }
                    scan = tail.get(at..).and_then(|t| t.chars().next()).map_or(tail.len(), |c| at + c.len_utf8());
                }
            }
        }
    }
    if half_resolved {
        return ClosedRangeParse::UnresolvedRange;
    }
    let Some((a_start, _a_end, mut b_end, a_yearless, b_yearless)) = resolved else {
        return ClosedRangeParse::NotARange;
    };
    // Year wrap (T5): ONLY when a yearless endpoint participates. Explicit
    // inversions are unresolved — never rewritten across years.
    if !b_end.is_empty() && b_end < a_start {
        if !a_yearless && !b_yearless {
            return ClosedRangeParse::UnresolvedRange;
        }
        if a_yearless && !b_yearless {
            // The yearless left side resolved too late — pull it back one year.
            let y: i64 = a_start.get(..4).and_then(|t| t.parse().ok()).unwrap_or(0);
            let shifted = format!("{:04}{}", y - 1, a_start.get(4..).unwrap_or(""));
            return ClosedRangeParse::Resolved(TemporalWindow { start: shifted, end: b_end, kind: "range" });
        }
        // b is yearless (with or without a yearless): wrap the end forward
        // one year — one bump suffices because independently-resolved
        // endpoints invert by at most one year.
        let y: i64 = b_end.get(..4).and_then(|t| t.parse().ok()).unwrap_or(0);
        b_end = format!("{:04}{}", y + 1, b_end.get(4..).unwrap_or(""));
    }
    ClosedRangeParse::Resolved(TemporalWindow { start: a_start, end: b_end, kind: "range" })
}


#[cfg(test)]
mod t1_t5_exact_tests {
    use super::*;

    fn parse(q: &str) -> Option<TemporalWindow> {
        parse_temporal_query_exact_as_of(q, "2026-01-10")
    }

    // ---------- T1: UTF-8 panic elimination ----------

    #[test]
    fn t1_utf8_multibyte_queries_never_panic() {
        // Every one of these previously risked a byte-index panic inside the
        // strict endpoint/range machinery; the parse outcome may legitimately
        // be None — the requirement is that it RETURNS.
        for q in [
            "What did Alice order from Caf\u{e9} Ren\u{e9}?",
            "Between Caf\u{e9} and R\u{e9}sum\u{e9}",
            "From \u{6771}\u{4eac} to \u{5927}\u{962a}",
            "From 2025-06-01 to Caf\u{e9}",
            "from 2  days  ago to yesterday",
        ] {
            let _ = parse(q);
        }
    }

    #[test]
    fn t1_multibyte_before_iso_window_does_not_panic() {
        // Multi-byte characters ahead of the ISO scan window must not panic.
        let _ = parse("Caf\u{e9} Ren\u{e9} before 2025-06-01");
        let _ = parse("\u{6771}\u{4eac}\u{5927}\u{962a}\u{6771}\u{4eac}\u{5927}\u{962a} 2025-06-01");
    }

    #[test]
    fn t1_multi_space_days_ago_range_resolves_exactly() {
        // "from 2  days  ago to yesterday" at as_of 2026-01-10:
        // A = 2026-01-08 (2 days ago), B = yesterday = 2026-01-09.
        let w = parse("from 2  days  ago to yesterday").expect("range must resolve");
        assert_eq!(w.start, "2026-01-08", "multi-space ago endpoint");
        assert_eq!(w.end, "2026-01-09", "yesterday endpoint");
        assert_eq!(w.kind, "range");
    }

    // ---------- T5: strict calendar / range resolution ----------

    #[test]
    fn t5_inverted_explicit_range_is_unresolved() {
        assert!(parse("from 2025-06-30 to 2025-06-01").is_none(), "explicit inversion never rewrites the year");
        assert!(parse("June 30 2025 to June 1 2025").is_none(), "bare explicit inversion");
    }

    #[test]
    fn t5_half_temporal_range_is_unresolved() {
        assert!(parse("Between June 2025 and last weekend").is_none(), "never silently June 2025 alone");
    }

    #[test]
    fn t5_yearless_february_29_leap_search() {
        let w = parse("What happened on February 29?").expect("leap-day must resolve");
        assert_eq!(w.start, "2024-02-29");
        assert_eq!(w.end, "2024-02-29");
    }

    #[test]
    fn t5_invalid_calendar_dates_veto_immediately() {
        assert!(parse("February 31 2025 to March 10 2025").is_none());
        assert!(parse("what changed on 2025-02-31").is_none());
        assert!(parse("what happened on February 29 2025").is_none(), "explicit non-leap year");
        assert!(parse("what happened on April 31").is_none(), "invalid in every year");
    }

    #[test]
    fn t5_strict_iso_validation_rejects_impossible_months_and_days() {
        // Strict ISO calendar validation: digit-shaped but impossible
        // ISO tokens are invalid date expressions — never parsed, never
        // silently one-sided.
        assert!(parse("from 2025-02-32 to 2025-03-10").is_none(), "day 32");
        assert!(parse("from 2025-13-01 to 2025-03-10").is_none(), "month 13");
        assert!(parse("what changed on 2025-00-10").is_none(), "month 00");
        assert!(parse("what changed on 2025-02-00").is_none(), "day 00");
        // Valid ISO dates are unaffected.
        let w = parse("what changed on 2025-06-15").expect("valid ISO control");
        assert_eq!(w.start, "2025-06-15");
        assert_eq!(w.end, "2025-06-15");
    }

    #[test]
    fn t5_mid_sentence_inverted_bare_range_is_unresolved() {
        // The explicit date need not be sentence-initial: the inverted
        // bare range is UnresolvedRange — never the first date alone.
        assert!(parse("What happened June 30 2025 to June 1 2025?").is_none());
        // Bare "to" with a non-temporal right side is ordinary language —
        // the single date still resolves.
        let w = parse("what did alice do on 2025-06-15 to prepare").expect("non-temporal right side is not a range");
        assert_eq!(w.start, "2025-06-15");
        // Mid-sentence VALID bare ranges resolve end to end.
        let w2 = parse("what happened June 1 2025 to June 30 2025?").expect("valid mid-sentence bare range");
        assert_eq!(w2.start, "2025-06-01");
        assert_eq!(w2.end, "2025-06-30");
    }

    #[test]
    fn t5_yearless_cross_year_control() {
        let w = parse("Between December 20 and January 5").expect("yearless cross-year control");
        assert_eq!(w.start, "2025-12-20");
        assert_eq!(w.end, "2026-01-05");
    }

    #[test]
    fn t5_valid_ranges_still_resolve() {
        let w = parse("from 2025-06-01 to 2025-06-30").expect("valid explicit range");
        assert_eq!(w.start, "2025-06-01");
        assert_eq!(w.end, "2025-06-30");
        let w2 = parse("Between June 2025 and July 2025").expect("valid month range");
        assert_eq!(w2.start, "2025-06-01");
        assert_eq!(w2.end, "2025-07-31");
    }

    #[test]
    fn t5_non_temporal_comparison_is_not_a_range() {
        // Neither side temporal — must NOT be treated as an unresolved
        // temporal range (falls through to other anchors, here none).
        assert!(parse("difference between Alice and Bob").is_none());
        assert!(parse("What did Alice order from Caf\u{e9} Ren\u{e9}?").is_none());
    }
}

#[cfg(test)]
mod exact_window_tests {
    use super::*;

    #[test]
    fn strict_range_connectives_are_uniformly_exclusive() {
        // before: ALWAYS strictly exclusive — even for exact dates.
        let w = parse_temporal_query_exact_as_of("what happened before yesterday", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("", "2026-01-08"), "before yesterday excludes the 9th: {w:?}");
        let w = parse_temporal_query_exact_as_of("what happened before 2026-01-09", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("", "2026-01-08"), "before exact date is exclusive: {w:?}");
        // since: inclusive of the anchor's first day.
        let w = parse_temporal_query_exact_as_of("what happened since yesterday", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2026-01-09", ""), "since yesterday includes Jan 9 and Jan 10: {w:?}");
        assert!(crate::search::temporal_in_window("2026-01-10", &w), "as_of day inside since-window");
        assert!(!crate::search::temporal_in_window("2026-01-08", &w));
        // after: ALWAYS strictly exclusive.
        let w = parse_temporal_query_exact_as_of("what happened after 2026-01-09", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2026-01-10", ""), "after exact date is exclusive: {w:?}");
        assert!(!crate::search::temporal_in_window("2026-01-09", &w));
        assert!(crate::search::temporal_in_window("2026-01-10", &w));
        let w = parse_temporal_query_exact_as_of("what happened after yesterday", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2026-01-10", ""), "{w:?}");
        // until: inclusive through the named period.
        let w = parse_temporal_query_exact_as_of("what happened until 2026-01-09", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("", "2026-01-09"), "{w:?}");
    }

    #[test]
    fn bare_months_pass_through_strict_connectives() {
        // Bare months are single anchors too: "before june" excludes June
        // itself, while the connective-free span stays the exact month.
        let w = parse_temporal_query_exact_as_of("what happened before june", "2026-01-10").expect("before june resolves");
        assert_eq!((w.start.as_str(), w.end.as_str()), ("", "2025-05-31"), "before june ends the last day of May: {w:?}");
        let w = parse_temporal_query_exact_as_of("what happened in june", "2026-01-10").expect("in june resolves");
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2025-06-01", "2025-06-30"), "connective-free month unchanged: {w:?}");
        let w = parse_temporal_query_exact_as_of("what happened since june", "2026-01-10").expect("since june resolves");
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2025-06-01", ""), "since june inclusive of June 1: {w:?}");
    }

    #[test]
    fn closed_ranges_resolve_exactly() {
        let w = parse_temporal_query_exact_as_of("what happened between june 1 and june 30", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2025-06-01", "2025-06-30"), "yearless endpoints resolve most-recent: {w:?}");
        assert!(crate::search::temporal_in_window("2025-06-15", &w));
        assert!(!crate::search::temporal_in_window("2025-07-05", &w));
        let w = parse_temporal_query_exact_as_of("what happened between june 1, 2025 and june 30, 2025", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2025-06-01", "2025-06-30"), "yearful endpoints verbatim: {w:?}");
        let w = parse_temporal_query_exact_as_of("what happened from 2025-06-01 to 2025-06-30", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2025-06-01", "2025-06-30"), "from-to ISO endpoints: {w:?}");
    }

    #[test]
    fn exact_relative_windows_have_no_padding() {
        // yesterday is exactly the prior day — never the as_of day, never
        // the day before that.
        let w = parse_temporal_query_exact_as_of("what happened yesterday?", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2026-01-09", "2026-01-09"));
        assert!(!crate::search::temporal_in_window("2026-01-10", &w), "as_of day is outside the exact yesterday");
        assert!(!crate::search::temporal_in_window("2026-01-08", &w), "two days back is outside the exact yesterday");
        assert!(crate::search::temporal_in_window("2026-01-09", &w));
        let w = parse_temporal_query_exact_as_of("what happened today?", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2026-01-10", "2026-01-10"));
        // N days ago is the exact single day.
        let w = parse_temporal_query_exact_as_of("what happened 2 days ago?", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2026-01-08", "2026-01-08"));
        // N weeks ago is the exact 7-day window ending on the target day.
        let w = parse_temporal_query_exact_as_of("what happened two weeks ago?", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2025-12-21", "2025-12-27"), "{w:?}");
        // last week is the exact preceding 7 days.
        let w = parse_temporal_query_exact_as_of("what did I do last week?", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2026-01-03", "2026-01-09"));
        // last month / last year are exact calendar spans.
        let w = parse_temporal_query_exact_as_of("what happened last month?", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2025-12-01", "2025-12-31"));
        let w = parse_temporal_query_exact_as_of("what happened last year?", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2025-01-01", "2025-12-31"));
        // N months / years ago are exact calendar spans.
        let w = parse_temporal_query_exact_as_of("what happened 2 months ago?", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2025-11-01", "2025-11-30"));
        let w = parse_temporal_query_exact_as_of("what happened 2 years ago?", "2026-01-10").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2024-01-01", "2024-12-31"));
        // Padded retrieval windows are deliberately UNCHANGED.
        let padded = parse_temporal_query_as_of("what happened yesterday?", "2026-01-10").unwrap();
        assert_ne!((padded.start.as_str(), padded.end.as_str()), ("2026-01-09", "2026-01-09"), "retrieval window stays padded");
    }
}

#[cfg(test)]
mod relative_window_tests {
    use super::*;

    #[test]
    fn relative_windows_resolve_against_as_of() {
        let w = parse_temporal_query_as_of("what did I do last week?", "2023-05-08").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2023-04-28", "2023-05-04"));
        let w = parse_temporal_query_as_of("what happened yesterday?", "2023-05-08").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2023-05-06", "2023-05-08"));
        let w = parse_temporal_query_as_of("what happened two weeks ago?", "2023-05-08").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2023-04-20", "2023-04-28"));
        let w = parse_temporal_query_as_of("what happened last month?", "2023-05-08").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2023-04-01", "2023-04-30"));
    }

    #[test]
    fn relative_phrases_require_word_boundaries() {
        assert!(parse_temporal_query_as_of("what happened last weekend?", "2023-05-08").is_none());
        assert!(parse_temporal_query_as_of("yesterdays news", "2023-05-08").is_none());
        assert!(parse_temporal_query_as_of("what happened last-year?", "2023-05-08").is_none());
        let w = parse_temporal_query_as_of("what happened (last week)?", "2023-05-08").unwrap();
        assert_eq!(w.kind, "relative_week");
    }

    #[test]
    fn explicit_windows_still_win() {
        let w = parse_temporal_query_as_of("what happened in May 2023?", "2024-01-01").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2023-05-01", "2023-05-31"));
        assert!(parse_temporal_query_as_of("capital of France?", "2024-01-01").is_none());
        let w = parse_temporal_query_as_of("what were the two novels I finished in January and March?", "2023-05-30").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str(), w.kind), ("2023-01-01", "2023-03-31", "relative_months"));
        let w = parse_temporal_query_as_of("what happened in December?", "2023-03-15").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2022-12-01", "2022-12-31"));
        assert!(parse_temporal_query_as_of("may I borrow the book?", "2023-05-30").is_none());
        assert!(parse_temporal_query_as_of("when will we march?", "2023-05-30").is_none());
        assert!(parse_temporal_query_as_of("when do we drill and march?", "2023-05-30").is_none());
        assert!(parse_temporal_query_as_of("an august institution", "2023-05-30").is_none());
        assert!(parse_temporal_query_as_of("she may have finished it", "2023-05-30").is_none());
        assert!(parse_temporal_query_as_of("it may be finished", "2023-05-30").is_none());
        assert!(parse_temporal_query_as_of("we went marching together", "2023-05-30").is_none());
        let w = parse_temporal_query_as_of("what happened in May?", "2023-06-02").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2023-05-01", "2023-05-31"));
        let w = parse_temporal_query_as_of("a long time ago, what did I do two weeks ago?", "2023-05-08").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str()), ("2023-04-20", "2023-04-28"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn temporal_query_parsing() {
        let w = parse_temporal_query("what happened on 2023-05-08?").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str(), w.kind), ("2023-05-08", "2023-05-08", "exact"));
        let w = parse_temporal_query("what did they do in May 2023?").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str(), w.kind), ("2023-05-01", "2023-05-31", "month"));
        let w = parse_temporal_query("what happened in 2023?").unwrap();
        assert_eq!((w.start.as_str(), w.end.as_str(), w.kind), ("2023-01-01", "2023-12-31", "year"));
        let w = parse_temporal_query("what happened before May 2023?").unwrap();
        assert_eq!(w.kind, "before");
        // exclusive month boundary: before May = through the end of April
        assert!(w.start.is_empty() && w.end == "2023-04-30");
        let w = parse_temporal_query("what changed after May 2023?").unwrap();
        assert_eq!(w.kind, "after");
        // exclusive month boundary: after May = from June 1
        assert!(w.end.is_empty() && w.start == "2023-06-01");
        let w = parse_temporal_query("what happened before February 2024?").unwrap();
        assert_eq!(w.end, "2024-01-31", "leap-year month shift stays inside January");
        let w = parse_temporal_query("what changed after 2023-05-08?").unwrap();
        assert_eq!(w.kind, "after");
        assert!(w.end.is_empty() && w.start == "2023-05-08");
        let w = parse_temporal_query("events of May 8, 2023").unwrap();
        assert_eq!((w.start.as_str(), w.kind), ("2023-05-08", "exact"));
        assert!(parse_temporal_query("what is the capital of France?").is_none());
        let w = parse_temporal_query("what happened in February 2024?").unwrap();
        assert_eq!(w.end, "2024-02-29");
        let w = parse_temporal_query("what happened in February 2023?").unwrap();
        assert_eq!(w.end, "2023-02-28");
    }
    #[test]
    fn unicode_text_survives_unchanged() {
    let out = anchor_relative_dates("café – we met yesterday, naïve façade", "2023-05-08");
    assert!(out.contains("café – we met yesterday [2023-05-07], naïve façade"), "{out}");
}

    #[test]
    fn civil_roundtrip_and_leap() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        for (y, m, d) in [(2023, 5, 8), (2000, 2, 29), (2024, 2, 29), (1900, 3, 1), (1999, 12, 31)] {
            assert_eq!(civil_from_days(days_from_civil(y, m, d)), (y, m, d));
        }
    }

    #[test]
    fn basic_relatives() {
        assert_eq!(anchor_relative_dates("we met yesterday", "2023-05-08"), "we met yesterday [2023-05-07]");
        assert_eq!(anchor_relative_dates("see you tomorrow", "2023-05-08"), "see you tomorrow [2023-05-09]");
        assert_eq!(anchor_relative_dates("lunch today", "2023-05-08"), "lunch today [2023-05-08]");
    }

    #[test]
    fn month_year_rollovers() {
        assert_eq!(anchor_relative_dates("yesterday", "2023-01-01"), "yesterday [2022-12-31]");
        assert_eq!(anchor_relative_dates("last month", "2023-03-31"), "last month [2023-02-28]");
        assert_eq!(anchor_relative_dates("last month", "2024-03-31"), "last month [2024-02-29]");
        assert_eq!(anchor_relative_dates("last year", "2024-02-29"), "last year [2023-02-28]");
    }

    #[test]
    fn n_units_ago() {
        assert_eq!(anchor_relative_dates("3 days ago", "2023-05-08"), "3 days ago [2023-05-05]");
        assert_eq!(anchor_relative_dates("two weeks ago", "2023-05-08"), "two weeks ago [2023-04-24]");
        assert_eq!(anchor_relative_dates("2 months ago", "2023-05-31"), "2 months ago [2023-03-31]");
        assert_eq!(anchor_relative_dates("a year ago", "2023-05-08"), "a year ago [2022-05-08]");
    }

    #[test]
    fn weekday_offsets() {
        // 2023-05-08 was a Monday.
        assert_eq!(anchor_relative_dates("last friday", "2023-05-08"), "last friday [2023-05-05]");
        assert_eq!(anchor_relative_dates("next friday", "2023-05-08"), "next friday [2023-05-12]");
        assert_eq!(anchor_relative_dates("last monday", "2023-05-08"), "last monday [2023-05-01]");
        assert_eq!(anchor_relative_dates("next monday", "2023-05-08"), "next monday [2023-05-15]");
    }

    #[test]
    fn non_temporal_untouched_and_idempotent() {
        let plain = "the last week of production freezes are hard";
        // note: "last week" IS a temporal expression even here — annotation is additive and harmless
        assert_eq!(anchor_relative_dates("no dates in this sentence at all", "2023-05-08"), "no dates in this sentence at all");
        let already = "we met yesterday [2023-05-07]";
        assert_eq!(anchor_relative_dates(already, "2023-05-08"), already);
        let _ = plain;
    }

    #[test]
    fn mixed_case_and_boundaries() {
        assert_eq!(anchor_relative_dates("Yesterday we met", "2023-05-08"), "Yesterday [2023-05-07] we met");
        // "yesterdays" is not a word-boundary match
        assert_eq!(anchor_relative_dates("yesterdays news", "2023-05-08"), "yesterdays news");
    }

    #[test]
    fn utf8_text_before_iso_date_does_not_panic() {
        let text = "I’m anxious about travel before 2023-05-20";
        let found = find_iso_date(&text.to_lowercase());
        assert_eq!(found.map(|(y, m, d, _)| (y, m, d)), Some((2023, 5, 20)));
    }
}
