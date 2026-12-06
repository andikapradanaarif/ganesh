use crate::citation;
use crate::types::PassageHit;
use super::CorpusView;

pub(crate) fn build_hits(view: &CorpusView, passage_texts: &[(String, Vec<String>)], top_k: usize) -> Vec<PassageHit> {
let mut hits = Vec::new();
for (i, (pid, _)) in passage_texts.iter().enumerate().take(top_k) {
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
            occurred_at: cand.map(|c| c.occurred_at.clone()).unwrap_or_default(),
        });
    }
}

    hits
}
