

/// Entity-binding protection for the semantic coverage override. Extractive
/// QA cannot represent entity binding: asked "In what year did Yang Zhifa
/// discover the tomb of Tutankhamun?", the Carter passage yields a confident
///
/// Dialogue-turn parse for conversational passages shaped
/// `[D2:1] [2023-05-25] Melanie: utterance`. Returns (speaker, turn-text)
/// pairs in order. Hand-rolled scan: a turn marker is a `]` followed by
/// whitespace-free capitalized alpha name and a colon. Inert (empty) on
/// non-dialogue corpora — Wikipedia/docs/notes never match this shape.
pub fn dialogue_turns(text: &str) -> Vec<(String, String)> {
    let b = text.as_bytes();
    let mut marks: Vec<(usize, usize, String)> = Vec::new(); // (name_start, content_start, name)
    let mut i = 0;
    while i < b.len() {
        if b[i] == b']' {
            let mut j = i + 1;
            while j < b.len() && (b[j] == b' ' || b[j] == b'\t') {
                j += 1;
            }
            let name_start = j;
            if j < b.len() && b[j].is_ascii_uppercase() {
                while j < b.len() && b[j].is_ascii_alphabetic() {
                    j += 1;
                }
                if j > name_start + 1 && j < b.len() && b[j] == b':' {
                    let name = text[name_start..j].to_string();
                    marks.push((name_start, j + 1, name));
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }
    let mut turns = Vec::new();
    for (k, (_, content_start, name)) in marks.iter().enumerate() {
        let end = if k + 1 < marks.len() {
            // turn ends just before the next marker's opening bracket run;
            // the exact bracket position is irrelevant for containment checks
            marks[k + 1].0.saturating_sub(1)
        } else {
            text.len()
        };
        if *content_start <= end && end <= text.len() {
            turns.push((name.clone(), text[*content_start..end].to_string()));
        }
    }
    turns
}


/// Whitespace/punctuation-insensitive containment probe: lowercase and drop
/// every non-alphanumeric byte so tokenizer spacing (`2023 - 07 - 20`,
/// `self - care`) matches the source surface form.
pub(crate) fn squashed(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}


/// Locate the speaker of the dialogue turn containing `span`, with the
/// turn's text. None when the passage is not dialogue-shaped or the span
/// cannot be placed.
pub fn span_turn(text: &str, span: &str) -> Option<(String, String)> {
    let needle = squashed(span);
    if needle.len() < 2 {
        return None;
    }
    for (speaker, turn) in dialogue_turns(text) {
        if squashed(&turn).contains(&needle) {
            return Some((speaker, turn));
        }
    }
    None
}


/// Locate the speaker of the dialogue turn containing `span`. None when the
/// passage is not dialogue-shaped or the span cannot be placed.
pub fn span_turn_speaker(text: &str, span: &str) -> Option<String> {
    span_turn(text, span).map(|(s, _)| s)
}


/// Speakers participating anywhere in the given passage texts.
pub fn dialogue_speakers(texts: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for t in texts {
        for (spk, _) in dialogue_turns(t) {
            if !out.contains(&spk) {
                out.push(spk);
            }
        }
    }
    out
}


/// Capitalized tokens of the question that name a corpus speaker — the
/// question's explicit subject(s). Capitalization is significant: it keeps
/// common nouns (grandma, necklace) out of the subject set.
pub fn question_subjects(query: &str, speakers: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    for w in query.split(|c: char| !c.is_alphabetic()) {
        if w.len() > 1
            && w.chars().next().map(|c| c.is_uppercase()).unwrap_or(false)
            && speakers.iter().any(|s| s == w)
            && !out.iter().any(|o: &String| o == w)
        {
            out.push(w.to_string());
        }
    }
    out
}


/// "1922" regardless of the asked entity, so a strong QA margin cannot vouch
/// for responsiveness when the question bears entities the evidence never
/// mentions. Lexical coverage is the only entity signal the system has — so
/// when any mid-sentence capitalized proper-noun token of the raw query is
/// completely absent from the selected passages, the coverage waiver must
/// not fire. Lowercase paraphrased verbs/common nouns ("jogging", "abandon")
/// carry no entity signal and continue to be waived normally.
pub fn entity_coverage_blocks_override(
    query: &str,
    passages: &[(String, String, String, Vec<String>)],
) -> bool {
    const MONTHS_DAYS: &[&str] = &[
        "january", "february", "march", "april", "may", "june", "july", "august",
        "september", "october", "november", "december", "monday", "tuesday",
        "wednesday", "thursday", "friday", "saturday", "sunday",
    ];
    // Evidence surface, case-folded: passage id (carries the article prefix),
    // verbatim text, section heading and stemmed index tokens.
    let evidence = passages
        .iter()
        .map(|p| format!("{} {} {} {}", p.0, p.1, p.2, p.3.join(" ")).to_lowercase())
        .collect::<Vec<_>>()
        .join(" ");
    for (i, tok) in query.split_whitespace().enumerate() {
        if i == 0 {
            continue; // sentence-initial capitalization is ambiguous
        }
        let stripped = tok.trim_end_matches(|c: char| !c.is_alphanumeric());
        let stripped = stripped.strip_suffix("\'s").unwrap_or(stripped);
        if stripped.len() < 2 {
            continue; // single-letter tokens ("I") carry no entity signal
        }
        if !stripped.chars().next().map(|c| c.is_uppercase()).unwrap_or(false) {
            continue;
        }
        let low = stripped.to_lowercase();
        if MONTHS_DAYS.contains(&low.as_str()) {
            continue;
        }
        if !evidence.contains(&low) {
            return true;
        }
    }
    false
}
