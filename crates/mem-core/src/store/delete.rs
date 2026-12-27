use rusqlite::{params, Connection};
use super::*;


/// Delete one revision and its derived rows (passages, citations, embeddings)
/// under the retention policy. Returns the number of passages removed.
///
/// Fail-closed contract: derived tables are always created up front by
/// `Store::open` — never lazily — so every derived-row delete executes inside
/// the deletion transaction and any derived delete error (including a missing
/// or stale `passage_fts_map` row) propagates as `Err` and rolls the whole
/// transaction back rather than reporting a false `deleted` status over
/// half-purged state.
pub fn delete_revision(store: &Store, revision: &str) -> Result<usize, StoreError> {
    delete_revision_with_actor(store, revision, "")
}


/// Actor-attributed variant for the owner API: identical purge semantics to
/// `delete_revision`, but the audit detail records WHO deleted and WHY —
/// `"{actor_detail} — {n} passages removed"`, the same attribution shape as
/// `delete_source` and `withdraw_revision`. The actor label is the policy
/// identity plus optional owner reason, never a credential. Empty actor
/// detail preserves the exact pre-existing audit text, so callers that have
/// no actor context (cascade inside `delete_source`) are byte-identical.
pub fn delete_revision_with_actor(store: &Store, revision: &str, actor_detail: &str) -> Result<usize, StoreError> {
    let tx = store.conn.unchecked_transaction()?;
    let n = delete_revision_rows_audited(&tx, revision, actor_detail)?;
    tx.commit()?;
    store.note_content_mutation();
    Ok(n)
}


/// The owning project of a revision, keyed on pure existence rather than
/// visibility: withdrawal and revocation hide a revision from every listing
/// while ownership persists. Deletion authority must key on this — gating on
/// `list_revisions` would deadlock retention compliance exactly when an owner
/// withdraws first and purges later. Returns None when the revision does not
/// exist at all (including already-purged tombstones: a purged revision has
/// no owner left to authorize against, and re-deletion is a no-op 404).
pub fn revision_owner_project(store: &Store, revision: &str) -> Option<String> {
    store.conn
        .prepare("SELECT project FROM revisions WHERE revision = ?1")
        .and_then(|mut stmt| stmt.query_row(params![revision], |row| row.get::<_, String>(0)))
        .ok()
}


/// Canonical row deletion for one revision, no transaction management — the
/// caller owns the transaction boundary so `delete_source` can atomically
/// cover every revision plus the source row. Removes citations, embeddings,
/// passages, supports, the revision row and the audit event. Derived rows
/// (FTS, entity extraction, the rowid mapping) are deleted fail-closed inside
/// the same transaction: `Store::open` always creates the derived tables up
/// front, so a deletion error there is real corruption or interference, and
/// the v1 contract rolls the whole deletion transaction back rather than
/// reporting a false `deleted` status over surviving derived copies.
pub(crate) fn delete_revision_rows(conn: &Connection, revision: &str) -> Result<usize, StoreError> {
    delete_revision_rows_audited(conn, revision, "")
}


/// Row deletion with actor-attributed audit text; see
/// `delete_revision_with_actor` for the attribution contract.
pub(crate) fn delete_revision_rows_audited(conn: &Connection, revision: &str, actor_detail: &str) -> Result<usize, StoreError> {
    let pids: Vec<String> = {
        let mut stmt = conn.prepare("SELECT id FROM passages WHERE revision = ?1")?;
        let rows = stmt.query_map(params![revision], |row| row.get::<_, String>(0))?;
        rows.collect::<Result<Vec<String>, _>>()?
    };
    let n = pids.len();
    for pid in &pids {
        conn.execute("DELETE FROM citations WHERE passage_id = ?1", params![pid])?;
        conn.execute("DELETE FROM embeddings WHERE passage_id = ?1", params![pid])?;
        conn.execute("DELETE FROM embedding_migration_passages WHERE passage_id = ?1", params![pid])?;
        // Indexed FTS deletion (F5/G2): the mapping table resolves the FTS
        // docid in one indexed lookup instead of scanning the virtual table
        // for the UNINDEXED passage_id column. Every step is fail-closed —
        // a lookup error or a delete error propagates and rolls back the
        // deletion transaction. The rowid-targeted delete is IDENTITY-
        // VERIFIED (`AND passage_id = ?2`): a stale in-session mapping
        // pointing at another passage's docid can never delete that
        // passage's indexed text — zero rows matched means the mapping was
        // wrong, so the correct row is removed by passage_id instead.
        let fts_rowid: Option<i64> = match conn
            .query_row("SELECT fts_rowid FROM passage_fts_map WHERE passage_id = ?1", params![pid], |r| r.get(0))
        {
            Ok(id) => Some(id),
            Err(rusqlite::Error::QueryReturnedNoRows) => None,
            Err(e) => return Err(e.into()),
        };
        match fts_rowid {
            Some(rowid) => {
                let deleted = conn.execute(
                    "DELETE FROM passages_fts WHERE rowid = ?1 AND passage_id = ?2",
                    params![rowid, pid],
                )?;
                if deleted == 0 {
                    conn.execute("DELETE FROM passages_fts WHERE passage_id = ?1", params![pid])?;
                }
            }
            None => {
                conn.execute("DELETE FROM passages_fts WHERE passage_id = ?1", params![pid])?;
            }
        }
        conn.execute("DELETE FROM passage_fts_map WHERE passage_id = ?1", params![pid])?;
        conn.execute("DELETE FROM passage_entities WHERE passage_id = ?1", params![pid])?;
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
    // Tier-2 fact grounding stores byte spans only — no quotation text — and
    // its rows are derived linkage to the purged passage, never durable
    // content. Remove them in the same transaction; facts that lose their
    // last support then fail closed on every read.
    for pid in &pids {
        conn.execute("DELETE FROM fact_supports WHERE passage_id = ?1", params![pid])?;
        // Support-group rows are the same derived byte-span linkage: purging
        // the passage breaks any conjunctive group it participated in, which
        // is exactly the fail-closed contract — the assertion record itself
        // survives as immutable write metadata but loses evidentiary force.
        // Compliance purges delete whole conjunctive GROUPS, never single
        // spans: deleting only the purged span would leave a broken (A AND
        // B) group looking like a complete (B)-only group and silently
        // RESURRECT a claim the revocation had already withdrawn. The
        // write-time group_size column independently guards completeness,
        // but the cascade removes the derived linkage wholesale so even
        // pre-group_size rows fail closed.
        conn.execute(
            "DELETE FROM fact_support_groups WHERE group_id IN (SELECT DISTINCT group_id FROM fact_support_groups WHERE passage_id = ?1)",
            params![pid],
        )?;
        conn.execute("DELETE FROM fact_support_groups WHERE passage_id = ?1", params![pid])?;
    }
    conn.execute("DELETE FROM passages WHERE revision = ?1", params![revision])?;
    conn.execute("DELETE FROM revision_audiences WHERE revision = ?1", params![revision])?;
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
    let audit_detail = if actor_detail.is_empty() {
        format!("{n} passages removed")
    } else {
        format!("{actor_detail} — {n} passages removed")
    };
    conn.execute(
        "INSERT INTO audit_events (ts, event, revision, detail) VALUES (?1, 'delete', ?2, ?3)",
        params![crate::types::now_iso(), revision, audit_detail],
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
    store.note_content_mutation();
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


