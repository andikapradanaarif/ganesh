use std::collections::HashMap;

/// Bounded Damerau-Levenshtein distance (insertion, deletion,
/// substitution, adjacent transposition). Returns `max + 1` once the
/// ceiling is provably exceeded.
pub(crate) fn damerau_levenshtein(a: &str, b: &str, max: usize) -> usize {
    let a: Vec<char> = a.chars().collect();
    let b: Vec<char> = b.chars().collect();
    if a.len().abs_diff(b.len()) > max { return max + 1; }
    let mut prev: Vec<usize> = (0..=b.len()).collect();
    let mut prevprev: Vec<usize> = vec![0; b.len() + 1];
    for i in 1..=a.len() {
        let mut cur = vec![i; b.len() + 1];
        let mut row_min = cur[0];
        for j in 1..=b.len() {
            let cost = usize::from(a[i - 1] != b[j - 1]);
            let mut v = (prev[j] + 1).min(cur[j - 1] + 1).min(prev[j - 1] + cost);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                v = v.min(prevprev[j - 2] + 1);
            }
            cur[j] = v;
            row_min = row_min.min(v);
        }
        if row_min > max { return max + 1; }
        prevprev = prev;
        prev = cur;
    }
    prev[b.len()]
}


/// Caller-eligible typo vocabulary. `raw_df` counts lowercase surface word
/// occurrences per passage; `stem_df` counts the indexed stemmed terms per
/// passage. Keeping both is necessary because Porter stemming can make an
/// edit-distance correction impossible in stem space (`migration`/`migrat`).
#[derive(Default)]
pub(crate) struct TypoVocabulary {
    pub raw_df: HashMap<String, usize>,
    pub stem_df: HashMap<String, usize>,
}

fn first_two_transposed(a: &str, b: &str) -> bool {
    let ac: Vec<char> = a.chars().take(2).collect();
    let bc: Vec<char> = b.chars().take(2).collect();
    ac.len() == 2 && bc.len() == 2 && ac[0] == bc[1] && ac[1] == bc[0]
}

fn correctable_core(surface: &str) -> Option<String> {
    let core = surface.trim_matches(|c: char| !c.is_alphanumeric());
    if core.len() < 5 || !core.chars().all(|c| c.is_ascii_alphabetic()) {
        return None;
    }
    Some(core.to_ascii_lowercase())
}

/// Correct only OOV raw query words, then re-stem the replacement into the
/// lexical term set used by FTS and coverage. The response still carries the
/// original query string; this is retrieval normalization, not query rewriting.
pub(crate) fn correct_query_terms(query: &str, base_terms: &[String], vocab: &TypoVocabulary) -> Vec<String> {
    let base: std::collections::BTreeSet<&str> = base_terms.iter().map(String::as_str).collect();
    let mut replacements: HashMap<String, String> = HashMap::new();
    for (pos, surface) in query.split_whitespace().enumerate() {
        let trimmed = surface.trim_matches(|c: char| !c.is_alphanumeric());
        let Some(raw) = correctable_core(surface) else { continue; };
        let proper = pos > 0 && trimmed.chars().next().is_some_and(|c| c.is_ascii_uppercase());
        let stems = super::stemmed_tokens(&raw);
        if stems.len() != 1 || !base.contains(stems[0].as_str()) {
            continue;
        }
        let original_stem = &stems[0];
        if vocab.stem_df.get(original_stem).copied().unwrap_or(0) != 0 {
            continue;
        }
        let Some(corrected) = correction_for(&raw, &vocab.raw_df, proper) else { continue; };
        let corrected_stems = super::stemmed_tokens(&corrected);
        if corrected_stems.len() == 1 {
            replacements.insert(original_stem.clone(), corrected_stems[0].clone());
        }
    }
    base_terms
        .iter()
        .map(|t| replacements.get(t).cloned().unwrap_or_else(|| t.clone()))
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// Choose a unique highest-df correction in the caller-eligible vocabulary.
/// `proper` marks capitalized mid-sentence proper nouns, which are never
/// rewritten. Tokens are already normalized/stemmed; punctuation-bearing raw
/// versions are filtered before they reach this function.
pub(crate) fn correction_for(token: &str, vocab_df: &HashMap<String, usize>, proper: bool) -> Option<String> {
    if proper || token.len() < 5 || token.bytes().any(|b| b.is_ascii_digit()) || vocab_df.get(token).copied().unwrap_or(0) > 0 {
        return None;
    }
    let ceiling = if token.len() <= 7 { 1 } else { 2 };
    let mut best: Option<(&String, usize, usize)> = None;
    let mut tied = false;
    for (cand, df) in vocab_df {
        if cand == token || cand.len() < 5 { continue; }
        let same_first = cand.chars().next() == token.chars().next();
        let transposed_firsts = first_two_transposed(token, cand);
        if !same_first && !transposed_firsts { continue; }
        let d = damerau_levenshtein(token, cand, ceiling);
        if d == 0 || d > ceiling { continue; }
        match best {
            None => { best = Some((cand, *df, d)); tied = false; }
            Some((_, bdf, _)) if *df > bdf => { best = Some((cand, *df, d)); tied = false; }
            Some((_, bdf, _)) if *df == bdf => tied = true,
            _ => {}
        }
    }
    if tied { None } else { best.map(|(c, _, _)| c.clone()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn positive_controls() {
        let v: HashMap<String, usize> = [("festival",10),("kubernetes",8),("migration",6)].into_iter().map(|(a,b)|(a.to_string(),b)).collect();
        assert_eq!(correction_for("fesetival",&v,false).as_deref(),Some("festival"));
        assert_eq!(correction_for("kubernets",&v,false).as_deref(),Some("kubernetes"));
        assert_eq!(correction_for("migratoin",&v,false).as_deref(),Some("migration"));
    }
    #[test]
    fn negative_controls() {
        let v: HashMap<String, usize> = [("melissa",10),("festival",2)].into_iter().map(|(a,b)|(a.to_string(),b)).collect();
        assert_eq!(correction_for("melanie",&v,true),None);
        assert_eq!(correction_for("v241",&v,false),None);
    }

    fn vocab_with(words: &[&str]) -> TypoVocabulary {
        TypoVocabulary {
            raw_df: words.iter().map(|w| (w.to_string(), 5)).collect(),
            stem_df: HashMap::new(),
        }
    }

    #[test]
    fn raw_query_terms_correct_before_stemming() {
        for (misspelled, corrected) in [("fesetival", "festival"), ("kubernets", "kubernetes"), ("migratoin", "migration")] {
            let vocab = vocab_with(&[corrected]);
            let base = crate::search::query_terms(&format!("when is the {misspelled}"));
            let corrected_terms = correct_query_terms(&format!("when is the {misspelled}"), &base, &vocab);
            let expected = crate::search::stemmed_tokens(corrected);
            assert!(expected.iter().any(|t| corrected_terms.contains(t)), "{misspelled} must recover {corrected}: {corrected_terms:?}");
        }
    }

    #[test]
    fn empty_eligible_vocabulary_offers_no_correction() {
        let vocab = TypoVocabulary::default();
        let q = "harpon zzzmissing qqmissing";
        let base = crate::search::query_terms(q);
        assert_eq!(correct_query_terms(q, &base, &vocab), base);
    }

    #[test]
    fn proper_noun_and_version_tokens_are_not_rewritten() {
        let vocab = vocab_with(&["melissa", "festival"]);
        let q = "where did Melanie deploy v2.4.1";
        let base = crate::search::query_terms(q);
        assert_eq!(correct_query_terms(q, &base, &vocab), base);
    }
}
