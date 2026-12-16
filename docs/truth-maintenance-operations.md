# Truth-Maintenance Operations: Architecture, Trust Boundaries & Recovery

This document is the operational authority for running the durable fact
memory service in production: who owns which identity, exactly what each
credential level may do, what happens to data across its lifecycle, and the
verified recovery runbook. It reflects the two-phase read pipeline (SQL
inputs under `Mutex<Store>`, pure truth resolution off it) — behavior is
unchanged, only the lock discipline is operational surface.

## 1. Provenance identity ownership

Six identities anchor durable memory. Every one is deterministic content
addressing: the same inputs always produce the same id, which is what makes
writes idempotent, replays safe, and citations stable across rebuilds.

| Identity | Derivation (frozen v1 salts) | Owned by | Lifetime |
| --- | --- | --- | --- |
| `entity_id` | `sha256("ganesh-entity-v1\|{project}\|{canonical_norm}")` | write path, per project | forever (project-local namespace) |
| `claim_id` (`fact_id`) | `sha256("ganesh-fact-v1\|{project}\|{idempotency_key}")` | write path, per project | until irreversible purge |
| `assertion_id` | `sha256("ganesh-assertion-v1\|{project}\|{idempotency_key}")` (legacy: `ganesh-assertion-legacy-v1\|{fact_id}(\|{revision})`) | write path | assertion history, never rewritten in place |
| `occurrence_id` | episode/membership occurrence identity inside multi-cardinality slots | write path | merged on exact replay |
| `support_group_id` | conjunctive AND-group identity inside one assertion | write path | write-time cardinality is the completeness oracle forever |
| `fact_version_id` | revision identity of the bi-temporal assertion chain | write path | supersession never deletes prior versions |

**Frozen-salt discipline.** The `ganesh-*-v1` salts are frozen wire/storage
format constants: they appear inside frozen fixtures, keys and reports, and
must remain byte-identical forever regardless of product branding. Changing
one silently forks every derived identity.

**Derived, rebuildable artifacts** — never authoritative, always reconstructible
from the durable rows above:

| Artifact | Content | Rebuild path |
| --- | --- | --- |
| `facts_fts` | FTS5 lexical index over durable fact text | `rebuild_index` (drops and recreates) |
| `embeddings` | dense vectors for passages and facts | `rebuild_index` fills gaps incrementally; semantic watermark certifies model identity |
| `edge_graph_cache` | in-memory immutable edge graph + endpoint/slot indices | first read after any content mutation |
| `OBJECT_CACHE` | object-entity embedding cache | process-local, capped, misses recompute |
| `PROJECTED_FACT_CACHE` | projected visible-embedding cache | invalidated on mutation generation change |
| query cache (`qcache`) | server-side response cache keyed by query shape | cleared on any mutating write receipt |

Recovery never restores derived state from a backup: it rebuilds it from
durable state and verifies parity.

## 2. Trust boundaries & least-authority matrix

Credential levels, weakest to strongest: *public* (no key), *registered key*
(project membership), *project member* (key listing the project), *owner*
(registered key flagged `owner: true`). Authentication precedence:
`X-Api-Key` header → `Authorization: Bearer` → legacy `X-Ganesh-Key` header →
`key` body field or `?key=` query parameter (backward compatibility only —
headers are the supported surface). **Zero secrets in SQLite — raw or
hashed**: API keys live exclusively in the `--policy` JSON file and never
enter the database at all. `audit_events`, `ranking_feedback` and
`fact_retractions` record only the non-secret `installation` label of the
acting key, so the database contains no credential material of any kind and a
database backup never leaks authentication secrets.

| Endpoint | Minimum authority | Oracle-freedom guarantee |
| --- | --- | --- |
| `POST /v1/search` | public (project visibility is credential-derived) | ineligible passages indistinguishable from absence |
| `POST /v1/facts/search` | public (credential-derived visibility, identical to `/v1/search` — unauthenticated callers see only `public` project data) | foreign unsupported facts indistinguishable from absence |
| `POST /v1/facts/profile` | public (credential-derived visibility) | foreign entities enter only through visibly grounded references |
| `POST /v1/explain` | public (credential-derived visibility) | uniform `not_found_or_ineligible`, zero metadata leak, `resolution` strictly absent |
| `POST /v1/facts` | project member (owned project — the write project must be credential-owned) | foreign projects rejected indistinguishably |
| `POST /v1/facts/edges` | **owner** of the edge project | unknown/cross-project endpoints are uniform 404 |
| `POST /v1/feedback` (`kind: ranking`) | registered key (project member) — registration, not resolution, is the boundary because `resolve` always adds `public` | ranking tie-break only — can never alter belief truth |
| `POST /v1/feedback` (`kind: belief`) | **owner** with grounded Tier-1 support | ungrounded confirm/dispute/correct rejected before mutation |
| `POST /v1/facts/archive-stale` | **owner**, constrained to owned projects | owner key with zero owned projects never means "all" |
| `POST /v1/revisions/:rev/revoke` | owner of the revision's project | reversible withdrawal, audit-logged |
| `DELETE /v1/revisions/:rev` | owner of the revision's project | irreversible purge, fail-closed residue rules |

## 3. Data lifecycle matrix

| Table / artifact | Revocation (reversible) | Purge (irreversible) | Notes |
| --- | --- | --- | --- |
| `revisions` | `revoke` withdraws eligibility; content retained | `DELETE` removes the revision row | audit continuity preserved either way |
| `passages` | retained under revocation | removed with revision purge | citation tokens derive from passage id — purged tokens unresolvable by design |
| `facts` | never revoked directly; truth degrades as evidence withdraws | purged when all evidence purged, fail-closed | status recomputed, never mutated in place by reads |
| `fact_assertions` | contributing revision revocation withdraws the assertion's influence | purged with evidence | projection replays assertion history deterministically |
| `fact_support_groups` | group fails closed as a unit when any member span dies | partial purge shrinks rows but write-time cardinality keeps groups honest | a shrunken group can never look complete |
| `fact_revision_tags` | tag visibility follows contributing-revision eligibility | purged with revisions | withdrawn tags vanish from lexical AND dense recall |
| `fact_edges` | establishing-revision revocation invalidates the edge | purged with revisions | truth evaluation treats revoked edges as absent |
| `facts_fts` | — | rebuilt, never purged row-wise | derived |
| `embeddings` | — | rebuilt / watermarked on model swap | derived; semantic watermark certifies model identity |
| in-memory caches | invalidated on content mutation generation | die with the process | never authoritative |
| `audit_events` | append-only forever | **never purged** — audit continuity is the operational invariant | rowid ordering is the continuity oracle |

## 4. Verified recovery runbook

Every step below is automated end-to-end in
`crates/mem-core/tests/operational_recovery.rs` — the runbook is tested, not
aspirational.

### 4.1 Backup

Two strictly distinct, SQLite-safe procedures. Never externally copy the
files of an open active WAL database — neither the `.db` nor the `-wal` is
a consistent snapshot while connections hold them.

**Offline file-copy backup** — automated end-to-end in
`crates/mem-core/tests/operational_recovery.rs`:

1. Stop all writers and background maintenance, and let in-flight
   transactions complete.
2. `PRAGMA wal_checkpoint(TRUNCATE);` — folds the WAL into the main database
   file; verify the `-wal` sidecar is 0 bytes afterwards.
3. Close ALL database connections.
4. Copy the single `.db` file to backup storage while the connections remain
   closed. No sidecar files are needed after the truncate checkpoint.
5. Verify the backup by opening a fresh restore of it before resuming
   service.

**Online backup** — live service without downtime (documented for operators;
NOT exercised by the offline recovery integration test):

1. Use SQLite's Online Backup API (`sqlite3_backup_*`) or
   `VACUUM INTO '<backup-path>'` — both produce a transactionally consistent
   copy of a live database without closing connections or stopping writers.
2. Never substitute external `cp`/`rsync` of an open active WAL database for
   either mechanism: the copy can interleave with a concurrent commit and
   capture a torn state.

### 4.2 Restore + reindex

1. Copy the backup file into a fresh empty directory as the store path.
2. Open the store normally — schema migrations are idempotent and atomic.
3. Run `rebuild_index` — reconstructs `facts_fts` and fills embedding gaps
   incrementally.
4. Verify parity: `search_facts`, `build_entity_profiles`, `explain_fact`
   (including `resolution`), historical `as_of` reads and `open_citation`
   must match the pre-backup baseline bit-for-bit, and the audit event count
   must be continuous.

### 4.3 ONNX model upgrade / watermark recertification

Models are certified by semantic watermark: the embedding tables record which
model produced them. Swapping model weights invalidates the watermark; the
next `rebuild_index` regenerates fact embeddings under the new model and
re-certifies. Mixed-watermark stores are never served as certified — the
startup validator flags and repairs missing semantic watermarks.

### 4.4 Pre-rename `ganesh-*` database compatibility

Databases written by pre-rename (`ganesh-*` binary lineage) stores open
without modification: schema and identity salts are byte-identical across the
rename, legacy `GANESH_*` environment spellings resolve through the fallback
chain, and no re-keying of any derived identity is needed.

### 4.5 Interrupted-write recovery

All multi-row writes (fact + supports + assertions + edges + audit) commit in
single SQLite transactions. An interrupted write — crash, kill, or injected
failure — leaves zero partial rows: the transaction either commits atomically
or rolls back completely. Recovery is: reopen, verify row counts, retry the
write — idempotency keys make the retry safe regardless of which side of the
commit the interruption hit.

### 4.6 Audit-log continuity

`audit_events` is append-only with rowid ordering. Continuity verification:
count and rowid sequence must be gapless across any recovery. Revocations
and purges never remove audit rows — the record of what happened survives
even when the data does not.
