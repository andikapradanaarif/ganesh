//! Generation-keyed per-revision passage-count cache.
//!
//! Retrieval needs the number of passages in the caller-visible corpus for
//! IDF normalization. Counting or scanning the passages table on every query
//! makes each search linear in total corpus size even when the FTS inverted
//! index touches only a handful of postings. The underlying counts change
//! only on content mutation, so they are cached under the same storage token
//! as the dense matrix and dropped eagerly by `note_content_mutation()`.

use super::*;

pub(crate) struct RevisionPassageCounts {
    pub token: (u64, i64),
    pub counts: std::collections::HashMap<String, usize>,
}

impl Store {
    pub(crate) fn passage_counts(&self) -> std::cell::Ref<'_, Option<RevisionPassageCounts>> {
        let token = self.storage_version_token();
        let fresh = matches!(&*self.passage_count_cache.borrow(), Some(c) if c.token == token);
        if !fresh {
            let mut counts = std::collections::HashMap::new();
            if let Ok(mut stmt) = self.conn.prepare("SELECT revision, COUNT(*) FROM passages GROUP BY revision") {
                if let Ok(rows) = stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))) {
                    for row in rows.flatten() {
                        counts.insert(row.0, row.1 as usize);
                    }
                }
            }
            *self.passage_count_cache.borrow_mut() = Some(RevisionPassageCounts { token, counts });
        }
        self.passage_count_cache.borrow()
    }
}
