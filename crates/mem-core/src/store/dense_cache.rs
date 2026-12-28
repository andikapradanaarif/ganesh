//! Generation-keyed in-memory dense vector cache (issue #228).
//!
//! The pre-cache dense recall path read every embedding BLOB from SQLite on
//! every query and allocated one `Vec<u8>` plus one `Vec<f32>` per passage —
//! at 50k passages that is 50k pairs of heap allocations and ~80MB of copy
//! work per query before a single dot product runs. The embeddings table is
//! immutable between content mutations, so the matrix is cached flat in
//! memory and invalidated exactly when retrieval-relevant state changes.

use super::*;

/// Flat row-major dense matrix in exact SQLite scan order. Scan order is
/// load-bearing: the stable descending-score sort in dense recall breaks
/// ties by scan position, so the cache reproduces the uncached scan's row
/// order byte-for-byte rather than imposing its own.
pub(crate) struct DenseMatrix {
    /// Validity token the matrix was built under.
    pub token: (u64, i64),
    /// Embedder validity pair the matrix was built under.
    pub dim: usize,
    pub model: String,
    /// (passage_id, revision, start, len) in scan order; variable per-row
    /// widths are preserved exactly so length-mismatched debris rows score
    /// 0.0 through `embed::dot`'s length guard exactly as the uncached path
    /// scored them.
    pub rows: Vec<(String, String, usize, usize)>,
    pub flat: Vec<f32>,
}

impl Store {
    /// Ensure the dense matrix cache matches the current validity token and
    /// embedder identity, rebuilding it from SQLite when stale. Returns a
    /// borrow of the cached matrix (None only when the scan itself fails —
    /// treated as no dense rows, matching the uncached path's
    /// error-swallowing scan semantics).
    pub(crate) fn dense_matrix(&self) -> std::cell::Ref<'_, Option<DenseMatrix>> {
        if !self.embedding_space_matches_active() {
            if self.dense_cache.borrow().is_some() {
                self.dense_cache.borrow_mut().take();
            }
            return self.dense_cache.borrow();
        }
        let token = self.storage_version_token();
        let dim = crate::embed::model_dim();
        let model = crate::embed::model_hash();
        let fresh = matches!(
            &*self.dense_cache.borrow(),
            Some(m) if m.token == token && m.dim == dim && m.model == model
        );
        if !fresh {
            let built = build_dense_matrix(&self.conn, token, dim, model);
            *self.dense_cache.borrow_mut() = built;
        }
        self.dense_cache.borrow()
    }
}

fn build_dense_matrix(conn: &Connection, token: (u64, i64), dim: usize, model: String) -> Option<DenseMatrix> {
    // Identical query to the pre-cache scan — same join, same (deliberately
    // unspecified) scan order, same row shape.
    let mut stmt = conn
        .prepare("SELECT e.passage_id, e.vector, p.revision FROM embeddings e JOIN passages p ON e.passage_id = p.id")
        .ok()?;
    let rows = stmt
        .query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?, row.get::<_, String>(2)?))
        })
        .ok()?;
    let mut out_rows = Vec::new();
    let mut flat = Vec::new();
    for row in rows.flatten() {
        let (pid, blob, rev) = row;
        let start = flat.len();
        // Same conversion as the uncached path: little-endian f32 chunks,
        // trailing sub-4-byte remainder ignored by as_chunks.
        for c in blob.as_chunks::<4>().0.iter() {
            flat.push(f32::from_le_bytes([c[0], c[1], c[2], c[3]]));
        }
        let len = flat.len() - start;
        out_rows.push((pid, rev, start, len));
    }
    Some(DenseMatrix { token, dim, model, rows: out_rows, flat })
}
