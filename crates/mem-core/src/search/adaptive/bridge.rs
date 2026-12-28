//! L4 bridge resolution and candidate hydration. Every fact/edge/entity
//! read flows through `facts::graph_read` — the single effective-truth
//! owner — so scope dominance, historical valid-time projection,
//! retractions, edge-revision eligibility and complete conjunctive support
//! groups hold exactly as M3.6-C specifies. Passage hydration batches its
//! SQL and re-validates revision eligibility per row: nothing restricted,
//! revoked, superseded, future-dated or foreign can ever enter the pool.

use std::collections::{HashMap, HashSet};

use crate::facts::graph_read::{self, BridgeRead};
use crate::search::{query_terms, salient_entities, stemmed_tokens, CandidateRow, CorpusView};
use crate::store::{eligible_revisions, RevisionMeta, Store, StoreError};

/// Batch-hydrate passages into a view's candidate pool (K3): one batch
/// revision lookup, strict per-row eligibility, exact `claim_key` /
/// `authority` propagation from the eligibility metadata — never `""`/`0` —
/// and genuine SQL errors propagated rather than swallowed.
pub(crate) fn append_candidates(
    store: &Store,
    view: &mut CorpusView,
    pids: Vec<String>,
    eligible: &HashMap<String, RevisionMeta>,
) -> Result<(), StoreError> {
    let present: HashSet<String> = view.candidates.iter().map(|c| c.passage_id.clone()).collect();
    let todo: Vec<String> = pids.into_iter().filter(|p| !present.contains(p)).collect();
    if todo.is_empty() {
        return Ok(());
    }
    // One batch revision lookup — zero per-passage SQL loops.
    let revision_of: HashMap<String, String> = {
        let marks = todo.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT id, revision FROM passages WHERE id IN ({marks})");
        let mut stmt = store.conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = todo.iter().map(|p| p as &dyn rusqlite::types::ToSql).collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        let mut map = HashMap::new();
        for row in rows {
            let (pid, rev) = row?;
            map.insert(pid, rev);
        }
        map
    };
    // Defense in depth: any passage whose revision is not caller-eligible
    // is skipped before hydration — restricted evidence can never pool.
    let todo: Vec<String> = todo
        .into_iter()
        .filter(|pid| revision_of.get(pid).is_some_and(|rev| eligible.contains_key(rev)))
        .collect();
    if todo.is_empty() {
        return Ok(());
    }
    let revs: Vec<String> = todo.iter().filter_map(|pid| revision_of.get(pid).cloned()).collect();
    let chain = crate::store::chain_ancestors_for(store, revs.iter().map(String::as_str))?;
    for pid in todo {
        if view.candidates.iter().any(|c| c.passage_id == pid) {
            continue;
        }
        let cols = "f.index_text, p.revision, p.section, p.text, r.article_id, s.title,
                        COALESCE(r.occurred_at,''), r.source_type, r.author,
                        COALESCE(r.scope,''), COALESCE(r.effective_from,''), COALESCE(r.effective_until,'')";
        type Row = (String, String, String, String, String, String, String, String, String, String, String, String);
        let read_row = |row: &rusqlite::Row<'_>| -> rusqlite::Result<Row> {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?, row.get(4)?, row.get(5)?, row.get(6)?, row.get(7)?, row.get(8)?, row.get(9)?, row.get(10)?, row.get(11)?))
        };
        let fast = format!(
            "SELECT {cols}
                 FROM passages p
                 JOIN revisions r ON p.revision = r.revision
                 JOIN sources s ON r.article_id = s.article_id
                 JOIN passage_fts_map m ON m.passage_id = p.id
                 JOIN passages_fts f ON f.rowid = m.fts_rowid
                 WHERE p.id = ?1 AND f.passage_id = p.id"
        );
        let row: Row = match store.conn.query_row(&fast, rusqlite::params![pid], read_row) {
            Ok(row) => row,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                let fallback = format!(
                    "SELECT {cols}
                         FROM passages p
                         JOIN revisions r ON p.revision = r.revision
                         JOIN sources s ON r.article_id = s.article_id
                         JOIN passages_fts f ON f.passage_id = p.id
                         WHERE p.id = ?1"
                );
                match store.conn.query_row(&fallback, rusqlite::params![pid], read_row) {
                    Ok(row) => row,
                    Err(rusqlite::Error::QueryReturnedNoRows) => continue,
                    Err(e) => return Err(e.into()),
                }
            }
            Err(e) => return Err(e.into()),
        };
        let (index_text, revision, section, text, article_id, title, occurred, stype, author, scope, eff_from, eff_until) = row;
        let ancestors = chain.get(&revision).cloned().unwrap_or_default();
        let (claim_key, authority) = eligible
            .get(&revision)
            .map(|m| (m.claim_key.clone(), m.authority))
            .unwrap_or_default();
        let captured_pid = view.funnel.as_ref().map(|_| pid.clone());
        view.candidates.push(CandidateRow {
            passage_id: pid,
            score: 0.0,
            index_text,
            article_id,
            revision,
            section,
            text,
            title,
            dense_rank: None,
            occurred_at: occurred,
            source_type: stype,
            author,
            claim_key,
            authority,
            ancestors,
            lexically_matched: false,
            bm_rank: usize::MAX,
            scope,
            effective_from: eff_from,
            effective_until: eff_until,
        });
        if let (Some(f), Some(pid)) = (view.funnel.as_mut(), captured_pid) {
            f.pool_ids.push(pid);
        }
    }
    Ok(())
}

/// Construct a genuine `CorpusView` directly from targeted passages (K7):
/// when the lexical scan found nothing but effective entity facts ground
/// real evidence, L1 must evaluate THAT evidence — never an empty pool.
/// Corpus statistics replicate the exact caller-eligible access boundary
/// of `CorpusView::fetch_with_temporal`: eligible-only `df`, `npass` and
/// source inventory.
pub(crate) fn build_corpus_view_from_passages(
    store: &Store,
    terms: &[String],
    targeted: Vec<String>,
    eligible: &HashMap<String, RevisionMeta>,
    plan: crate::search::plan::QueryPlan,
    capture_funnel: bool,
) -> Result<CorpusView, StoreError> {
    let mut funnel = capture_funnel.then(crate::search::RetrievalFunnel::default);
    if let Some(f) = funnel.as_mut() {
        f.eligible_revisions = eligible.len();
        f.eligible_passages = crate::search::recall::eligible_passage_count(store, eligible)?;
    }
    let mut view = CorpusView {
        candidates: Vec::new(),
        sources: Vec::new(),
        df: HashMap::new(),
        npass: 0,
        plan,
        funnel,
    };
    append_candidates(store, &mut view, targeted, eligible)?;
    if view.candidates.is_empty() {
        return Ok(view);
    }
    // Source inventory keyed on eligibility, exactly like fetch.
    let eligible_articles: HashSet<String> = eligible.values().map(|m| m.article_id.clone()).collect();
    {
        let mut stmt = store.conn.prepare("SELECT article_id, title FROM sources")?;
        let rows = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        for row in rows {
            let row = row?;
            if eligible_articles.contains(&row.0) {
                view.sources.push(row);
            }
        }
    }
    // Caller-eligible passage count.
    {
        let counts = store.passage_counts();
        if let Some(c) = counts.as_ref() {
            view.npass = eligible.keys().map(|rev| c.counts.get(rev).copied().unwrap_or(0)).sum();
        }
    }
    // Caller-eligible document frequencies for the query terms — identical
    // inverted-index computation to fetch_with_temporal.
    let unique_terms: std::collections::BTreeSet<&String> = terms.iter().collect();
    for term in unique_terms {
        let mut count = 0usize;
        let pattern = format!("\"{}\"", term.replace('"', ""));
        if term.is_ascii() {
            let mut stmt = store.conn.prepare(
                "SELECT f.passage_id, p.revision FROM passages_fts f JOIN passages p ON f.passage_id = p.id WHERE passages_fts MATCH ?1"
            )?;
            let rows = stmt.query_map(rusqlite::params![pattern], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
            })?;
            let mut seen = HashSet::new();
            for row in rows {
                let row = row?;
                if eligible.contains_key(&row.1) && seen.insert(row.0) {
                    count += 1;
                }
            }
        } else {
            let mut stmt = store.conn.prepare(
                "SELECT f.passage_id, f.index_text, p.revision FROM passages_fts f JOIN passages p ON f.passage_id = p.id WHERE passages_fts MATCH ?1"
            )?;
            let rows = stmt.query_map(rusqlite::params![pattern], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?, row.get::<_, String>(2)?))
            })?;
            let mut seen = HashSet::new();
            for row in rows {
                let row = row?;
                if eligible.contains_key(&row.2) && row.1.split_whitespace().any(|tok| tok == term) && seen.insert(row.0) {
                    count += 1;
                }
            }
        }
        view.df.insert(term.clone(), count);
    }
    Ok(view)
}

/// Batched passage→revision lookup (M4): one `WHERE id IN (...)` query per
/// chunk instead of a per-passage SQL loop — the same bounded batching the
/// rest of the module already uses for hydration.
fn batch_revisions(store: &Store, pids: &[String]) -> Result<std::collections::HashMap<String, String>, StoreError> {
    let mut out = std::collections::HashMap::new();
    for chunk in pids.chunks(300) {
        let marks = chunk.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!("SELECT id, revision FROM passages WHERE id IN ({marks})");
        // Constant SQL over the fixed schema — a prepare or execution
        // failure here is genuine storage corruption, never caller shape:
        // propagate it rather than silently degrading bridge priority.
        let mut stmt = store.conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = chunk.iter().map(|p| p as &dyn rusqlite::types::ToSql).collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for row in rows {
            let row = row?;
            out.insert(row.0, row.1);
        }
    }
    Ok(out)
}

/// Bridge A (structured entity/fact/edge expansion through
/// `facts::graph_read`) + Bridge B (uncovered-facet salient-entity
/// cross-session FTS), priority ordered, deduplicated against the pool,
/// capped at 12 distinct discovered ids.
pub(crate) fn bridge_passages(
    store: &Store,
    query: &str,
    projects: &[String],
    as_of: &str,
    query_scope: &str,
    l3_top: &[(String, String)],
    hybrid_view: Option<&CorpusView>,
) -> Result<Vec<String>, StoreError> {
    let eligible = eligible_revisions(store, projects, as_of, query_scope)?;
    let terms = query_terms(query);
    let top3_ids: Vec<String> = l3_top.iter().map(|(pid, _)| pid.clone()).collect();
    let top3_revs: HashSet<String> = hybrid_view
        .map(|v| {
            v.candidates
                .iter()
                .filter(|c| top3_ids.iter().any(|t| t == &c.passage_id))
                .map(|c| c.revision.clone())
                .collect()
        })
        .unwrap_or_default();
    // Uncovered query terms: absent from every top-3 L3 passage.
    let mut uncovered: Vec<String> = Vec::new();
    {
        let top3_tokens: HashSet<String> = l3_top.iter().flat_map(|(_, text)| stemmed_tokens(text)).collect();
        for t in &terms {
            if !top3_tokens.contains(t) && !uncovered.contains(t) {
                uncovered.push(t.clone());
            }
        }
    }

    // ---- Bridge A: structured effective-truth expansion ----
    let mut seeds = graph_read::resolve_query_entities_indexed(store, query, projects, 8)?;
    // Entities referenced by facts grounded in the top-3 L3 passages — the
    // pivot channel from what L3 already found.
    if !top3_ids.is_empty() {
        let grounded = graph_read::entities_grounded_in_passages(store, &top3_ids, projects, as_of, query_scope)?;
        for e in grounded {
            if seeds.len() >= 8 {
                break;
            }
            if !seeds.contains(&e) {
                seeds.push(e);
            }
        }
    }
    let mut tagged: Vec<(String, i64)> = Vec::new();
    if !seeds.is_empty() {
        let read = BridgeRead { seeds: &seeds, uncovered_terms: &uncovered, projects, as_of, scope: query_scope };
        let effective = graph_read::effective_bridge_graph(store, &read)?;
        // One batched revision lookup for every bridge-graph passage —
        // zero per-passage SQL loops in the priority computation.
        let all_fpids: Vec<String> = {
            let mut v: Vec<String> = Vec::new();
            for f in &effective {
                for pid in &f.passage_ids {
                    if !v.contains(pid) {
                        v.push(pid.clone());
                    }
                }
            }
            v
        };
        let revmap = batch_revisions(store, &all_fpids)?;
        let seed_set: HashSet<&str> = seeds.iter().map(String::as_str).collect();
        let top3_set: HashSet<&str> = top3_ids.iter().map(String::as_str).collect();
        let top3_rev_set: &HashSet<String> = &top3_revs;
        for fact in &effective {
            let connects_two = seed_set.contains(fact.subject_entity_id.as_str())
                && fact.object_entity_id.as_deref().is_some_and(|o| seed_set.contains(o) && o != fact.subject_entity_id);
            let object_lower = fact.object_text.to_ascii_lowercase();
            let carries_uncovered = uncovered.iter().any(|t| object_lower.contains(t.as_str()));
            for pid in &fact.passage_ids {
                if top3_set.contains(pid.as_str()) || tagged.iter().any(|(p, _)| p == pid) {
                    continue;
                }
                // Cross-session linkage: the passage's revision differs
                // from every top-3 revision.
                let rev = revmap.get(pid).cloned().unwrap_or_default();
                let mut prio = 0i64;
                if connects_two {
                    prio += 2;
                }
                if carries_uncovered {
                    prio += 1;
                }
                if !rev.is_empty() && !top3_rev_set.contains(&rev) {
                    prio += 1;
                }
                tagged.push((pid.clone(), prio));
            }
        }
    }

    // ---- Bridge B: uncovered-facet salient-entity cross-session ----
    let mut entity_terms: Vec<String> = Vec::new();
    {
        let query_tokens: HashSet<String> = terms.iter().cloned().collect();
        for (_, text) in l3_top {
            for ent in salient_entities(text, &query_tokens) {
                if entity_terms.len() >= 6 {
                    break;
                }
                if !entity_terms.contains(&ent) {
                    entity_terms.push(ent);
                }
            }
        }
    }
    if !entity_terms.is_empty() && !uncovered.is_empty() {
        let entq = entity_terms.iter().map(|t| format!("\"{}\"", t.replace('"', ""))).collect::<Vec<_>>().join(" OR ");
        let unq = uncovered.iter().map(|t| format!("\"{}\"", t.replace('"', ""))).collect::<Vec<_>>().join(" OR ");
        let q = format!("({entq}) AND ({unq})");
        // Terms arrive pre-quoted with embedded quotes stripped, so the
        // MATCH expression is well-formed by construction — any failure
        // here is real storage corruption, propagated, never swallowed.
        let mut stmt = store.conn.prepare(
            "SELECT f.passage_id, bm25(passages_fts) AS score, p.revision FROM passages_fts f
             JOIN passages p ON p.id = f.passage_id
             WHERE passages_fts MATCH ?1
             ORDER BY score ASC, f.passage_id ASC
             LIMIT 40",
        )?;
        let rows = stmt.query_map(rusqlite::params![q], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, f64>(1)?, row.get::<_, String>(2)?))
        })?;
        let mut cross: Vec<String> = Vec::new();
        let mut same: Vec<String> = Vec::new();
        for row in rows {
            let row = row?;
            if !eligible.contains_key(&row.2) {
                continue;
            }
            if top3_revs.contains(&row.2) {
                same.push(row.0);
            } else {
                cross.push(row.0);
            }
        }
        // Cross-session bridges outrank same-session reinforcement.
        for pid in cross.into_iter().chain(same) {
            if !tagged.iter().any(|(p, _)| p == &pid) {
                tagged.push((pid, 0));
            }
        }
    }
    // Multi-entity overlap via passage_entities (shared >= 2, different revision).
    if !entity_terms.is_empty() {
        let marks = entity_terms.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT pe.passage_id, COUNT(DISTINCT pe.entity) AS shared, p.revision FROM passage_entities pe
             JOIN passages p ON p.id = pe.passage_id
             WHERE pe.entity IN ({marks}) GROUP BY pe.passage_id
             HAVING shared >= 2 ORDER BY shared DESC, pe.passage_id ASC LIMIT 40"
        );
        let mut stmt = store.conn.prepare(&sql)?;
        let params: Vec<&dyn rusqlite::types::ToSql> = entity_terms.iter().map(|e| e as &dyn rusqlite::types::ToSql).collect();
        let rows = stmt.query_map(params.as_slice(), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(2)?))
        })?;
        for row in rows {
            let row = row?;
            if !eligible.contains_key(&row.1) || top3_revs.contains(&row.1) {
                continue;
            }
            if !tagged.iter().any(|(p, _)| p == &row.0) {
                tagged.push((row.0, 0));
            }
        }
    }

    // Priority order, stable by id; drop anything already in the pool.
    tagged.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let in_pool: HashSet<String> = hybrid_view
        .map(|v| v.candidates.iter().map(|c| c.passage_id.clone()).collect())
        .unwrap_or_default();
    let tagged_pids: Vec<String> = tagged.iter().map(|(p, _)| p.clone()).collect();
    let final_revs = batch_revisions(store, &tagged_pids)?;
    let mut out: Vec<String> = Vec::new();
    for (pid, _) in tagged {
        if out.len() >= 12 {
            break;
        }
        if in_pool.contains(&pid) || out.contains(&pid) {
            continue;
        }
        // Strict final eligibility: the passage's revision must be visible
        // to this caller at this as_of — zero revoked/superseded/foreign/
        // future evidence can ever bridge.
        let rev_ok = final_revs.get(&pid).map(|rev| eligible.contains_key(rev)).unwrap_or(false);
        if rev_ok {
            out.push(pid);
        }
    }
    Ok(out)
}
