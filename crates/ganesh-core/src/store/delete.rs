use rusqlite::{params, Connection};
use super::*;


/// Delete one revision and its derived rows (passages, citations, embeddings)
/// under the retention policy. Returns the number of passages removed.
pub fn delete_revision(store: &Store, revision: &str) -> Result<usize, StoreError> {
    let tx = store.conn.unchecked_transaction()?;
    let n = delete_revision_rows(&tx, revision)?;
    tx.commit()?;
    Ok(n)
}


/// Canonical row deletion for one revision, no transaction management — the
/// caller owns the transaction boundary so `delete_source` can atomically
/// cover every revision plus the source row. Removes citations, embeddings,
/// passages, supports, the revision row and the audit event. Derived rows
/// (FTS, entity extraction) are deleted best-effort inside the same
/// transaction — tolerating a missing derived table — because the roadmap
/// requires deletion to cover derived copies of content, and candidate
/// materialization joins against canonical passages regardless.
pub(crate) fn delete_revision_rows(conn: &Connection, revision: &str) -> Result<usize, StoreError> {
    let pids: Vec<String> = {
        let mut stmt = conn.prepare("SELECT id FROM passages WHERE revision = ?1")?;
        stmt.query_map(params![revision], |row| row.get(0))
            .map(|r| r.filter_map(|x| x.ok()).collect())
            .unwrap_or_default()
    };
    let n = pids.len();
    for pid in &pids {
        conn.execute("DELETE FROM citations WHERE passage_id = ?1", params![pid])?;
        conn.execute("DELETE FROM embeddings WHERE passage_id = ?1", params![pid])?;
        let _ = conn.execute("DELETE FROM passages_fts WHERE passage_id = ?1", params![pid]);
        let _ = conn.execute("DELETE FROM passage_entities WHERE passage_id = ?1", params![pid]);
    }
    // Chain tombstone: deletion purges content but must not destroy chain
    // LINKAGE. With r1 <- r2 <- r3 (all full), purging intermediate r2 under
    // retention compliance would otherwise resurrect r1 into current reads
    // even though live head r3 still asserts replacement of the line. The
    // tombstone preserves only supersession linkage metadata — target, mode,
    // scope — never content, so chain semantics survive the purge.
    conn.execute(
        "INSERT OR REPLACE INTO revision_tombstones (revision, supersedes, supersede_mode, scope, project, digest, bytes, deleted_at)
         SELECT revision, COALESCE(supersedes,''), COALESCE(supersede_mode,''), COALESCE(scope,''), project, digest, bytes, ?2
         FROM revisions WHERE revision = ?1",
        params![revision, crate::types::now_iso()],
    )?;
    conn.execute("DELETE FROM passages WHERE revision = ?1", params![revision])?;
    // Outgoing support links (this revision's own claims) die with it, but
    // INCOMING links — dependents naming this revision as their support —
    // must survive as dangling references. The support they required no
    // longer exists in revisions/grounded, so every dependent fails closed:
    // a lesson whose last backing evidence is deleted withdraws everywhere
    // instead of silently losing its grounding requirement.
    conn.execute("DELETE FROM supports WHERE claim_revision = ?1", params![revision])?;
    // Tier-2 typed metadata is content: purged with the revision, same
    // transaction — a deleted lesson must leave no typed residue behind.
    conn.execute("DELETE FROM tier2_meta WHERE revision = ?1", params![revision])?;
    // Usage-ledger rows keep their shape (deliveries and outcomes are
    // historical fact needed for honest value auditing) but user-supplied
    // free-text notes are content and purged with the source — same
    // retention contract as tombstones: linkage survives, content does not.
    conn.execute("UPDATE usage_events SET detail = '[purged]' WHERE revision = ?1 AND detail != ''", params![revision])?;
    conn.execute("DELETE FROM revisions WHERE revision = ?1", params![revision])?;
    conn.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'delete', ?2, ?3)",
        params![crate::types::now_iso(), revision, format!("{n} passages removed")],
    )?;
    Ok(n)
}


/// Delete an entire source: every revision of the article with all derived
/// rows (passages, FTS, embeddings, citations), then the source row itself.
/// Returns (revisions removed, passages removed).
pub fn delete_source(store: &Store, article_id: &str, actor_detail: &str) -> Result<(usize, usize), StoreError> {
    let revs: Vec<String> = {
        let mut stmt = store.conn.prepare("SELECT revision FROM revisions WHERE article_id = ?1")?;
        stmt.query_map(params![article_id], |row| row.get(0))
            .map(|r| r.filter_map(|x| x.ok()).collect())
            .unwrap_or_default()
    };
    // One transaction across the whole source: a failure on revision 3 of 5
    // must not leave a half-deleted source. Per-revision transactions would
    // re-create the same corruption class one level up.
    let tx = store.conn.unchecked_transaction()?;
    let mut total_passages = 0usize;
    let nrevs = revs.len();
    for rev in &revs {
        total_passages += delete_revision_rows(&tx, rev)?;
    }
    tx.execute("DELETE FROM sources WHERE article_id = ?1", params![article_id])?;
    tx.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'delete-source', ?2, ?3)",
        params![
            crate::types::now_iso(),
            article_id,
            format!("{actor_detail} — {nrevs} revisions, {total_passages} passages purged")
        ],
    )?;
    tx.commit()?;
    Ok((nrevs, total_passages))
}


/// Deletion authority keyed on OWNERSHIP, not visibility: count the
/// source's revisions whose owning project is outside the caller's project
/// set. Revocation status and audience/read grants are irrelevant — a
/// revision shared with you is not yours to destroy, and a revision you
/// withdrew is still yours to delete. Returns (total, non_owned).
pub fn source_deletion_authority(store: &Store, article_id: &str, projects: &[String]) -> (usize, usize) {
    let rows: Vec<String> = store
        .conn
        .prepare("SELECT project FROM revisions WHERE article_id = ?1")
        .and_then(|mut stmt| {
            stmt.query_map(params![article_id], |row| row.get::<_, String>(0))
                .map(|r| r.filter_map(|x| x.ok()).collect())
        })
        .unwrap_or_default();
    let total = rows.len();
    let non_owned = rows.iter().filter(|p| !projects.iter().any(|cp| cp == *p)).count();
    (total, non_owned)
}


/// Count revisions belonging to one source article (authorization use:
/// deletion requires the caller-visible subset to cover all of them).
pub fn count_source_revisions(store: &Store, article_id: &str) -> usize {
    store
        .conn
        .query_row(
            "SELECT COUNT(*) FROM revisions WHERE article_id = ?1",
            params![article_id],
            |row| row.get::<_, i64>(0),
        )
        .unwrap_or(0) as usize
}
