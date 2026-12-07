# Architecture and auditable invariants

This document is the contributor-facing map of the workspace: what depends on
what, where each responsibility lives, and the invariants every change must
preserve. It describes the post-#224 module structure. When this document and
the code disagree, the code wins — file a correction.

## Crate dependency graph

```
                    ┌──────────────┐
                    │  ganesh-core │   all retrieval, storage, acceptance logic
                    └──────┬───────┘   the ONLY crate that links rusqlite/ort
           ┌───────────────┼───────────────────┐
           ▼               ▼                   ▼
   ┌──────────────┐ ┌─────────────┐   ┌──────────────────┐
   │ ganesh-server│ │ ganesh-bench│   │ganesh-corpus-tool│
   │  axum REST   │ │ harness     │   │ fixture prep only │
   └──────┬───────┘ └──────┬──────┘   └──────────────────┘
          │                │ spawns as sibling binaries
          ▼                ▼
   ┌──────────────┐ ┌─────────────┐
   │  ganesh-mcp  │ │ganesh-capture│  pure HTTP clients — zero SQLite,
   │ stdio JSONRPC│ │ local capture│  zero core linkage, no retrieval logic
   └──────────────┘ └─────────────┘
```

Rules that keep the graph honest:

- `rusqlite` appears in `ganesh-core/Cargo.toml` **only**. Server, bench, MCP
  and capture never link SQLite; they use typed core APIs or plain HTTP.
- `ganesh-mcp` and `ganesh-capture` are pure HTTP clients. Anything they need
  must be exposed as a REST endpoint — never by linking core.
- Both server-driven adapters call the same core functions, so a behavior
  change in core changes REST and MCP together. Adapter agreement is a gate;
  never "fix" one adapter only.

## Module map

### `ganesh-core`

| Module | Responsibility |
| --- | --- |
| `store/` | SQLite schema, import, eligibility, deletion, owner queries. Submodules are crate-private; `store/mod.rs` re-exports a curated public surface. |
| `store/schema.rs` | DDL, migrations, table creation on `Store::open` |
| `store/import.rs` | `import_snapshot` digest verification, idempotency, typed correction import (`import_snapshot_with_tier2_meta` + `Tier2MetaWrite`) |
| `store/eligibility.rs` | Visibility/effective-window/supersession/supports computation — assembled in Rust from indexed SQL metadata before retrieval |
| `store/delete.rs` | Retention purge: `delete_source`, `delete_revision`, `delete_revision_with_actor`, tombstone writes |
| `store/dense_cache.rs` | Generation-keyed flat dense matrix cache — zero per-row allocation in dense recall |
| `store/owner_queries.rs` | Read models for the owner API (lists, audit, timelines, usage rows) |
| `search/` | Retrieval pipeline: recall (BM25 + dense), RRF fusion, rerank, selection, coverage metrics |
| `accept/` | Evidence-sufficiency decision (`decide`) — see below |
| `accept/guards.rs` | Epistemic/temporal guard helpers and stem lexicons |
| `accept/binding.rs` | Quantity binding, unit windows, measured-property extraction |
| `accept/coverage.rs` | Quantity/unit/date-precision checks extracted from `decide` |
| `accept/evidence.rs` | QA-verifier pass, transition cues, epistemic guards, semantic override |
| `tier2/` | Grounded memory: checkpoints, lessons, evidence writes with validation + idempotent acceptance |
| `models.rs` | Neural backend traits (`Embedder`/`Reranker`/`QaVerifier`) + process-wide override registry |
| `embed.rs` / `rerank.rs` / `qa_verify.rs` | Local INT8 ONNX implementations; dispatchers consult registry overrides first |
| `citation.rs` | Token derivation (frozen salt), digests |
| `types.rs` | Request/response envelopes, hand-rolled ISO date helpers |

### `ganesh-server`

| Module | Responsibility |
| --- | --- |
| `main.rs` | Router, startup validation (fail-loud), embedding-integrity startup repair |
| `owner/` | Owner-authenticated mutation API: correct, withdraw, revoke, delete source/revision, value view, embedded UI (`ui.html`, zero external deps) |
| `tier2api.rs` | Thin forwarders for tier-2 writes — all logic in core |

### `ganesh-bench`

`main.rs` is only the CLI dispatcher. `run.rs` (benchmark execution + scoring +
report), `probe.rs` (diagnostics), `handoff.rs`, `lifecycle.rs`, `lifecheck.rs`,
`webaccept.rs`, `locomo.rs`, `longmemeval.rs`, `mcpx.rs` (MCP client plumbing).

## Auditable invariants

Every PR must preserve these. They are ordered roughly by blast radius.

| # | Invariant | Where enforced |
| --- | --- | --- |
| 1 | **Eligibility is computed in Rust before retrieval.** Ineligible passages can never reach reranking or selection, so visibility cannot leak through ranking side channels. | `store/eligibility.rs`, `search/` corpus view |
| 2 | **Ownership ≠ visibility.** Mutation authority keys on the owning project of a revision (`revision_owner_project`), never on read visibility. Withdrawal hides a revision from listings but must not deadlock the owner's retention compliance. Oracle-free 404s hide existence from non-owners. | `owner/` mutation handlers, `store/delete.rs` |
| 3 | **Grounding fails closed.** Deleting backing evidence leaves incoming `supports` dangling; dependents become ineligible everywhere — never silently ungrounded. Deletion never cascades into other projects' material. | `store/delete.rs`, tier-2 validation |
| 4 | **Tombstones preserve chain linkage.** Purging an intermediate revision cannot resurrect retired content; mismatched reimport of a purged revision id is rejected forever, exact-byte reimport is the legitimate late-arrival path. | `revision_tombstones`, import digest check |
| 5 | **Actor labels are never credentials.** Audit trails record the policy identity (`installation`) plus owner reason — never raw bearer keys. Keys must not persist in cleartext anywhere in the database or responses. | `owner/` handlers, startup redaction migration |
| 6 | **Active-backend identity is what gets watermarked/certified.** Embedding validity, watermark identity, and certification lines describe the backend that actually produced inference — including registry overrides — never just the local artifact. | `embed.rs`, `models.rs`, `rerank.rs`, `qa_verify.rs` |
| 7 | **Zero raw SQL outside core; `rusqlite` types do not leak through the public API surface** (the narrowed `From<rusqlite::Error>` construction convenience is the documented exception, see PR #224). | `store/` encapsulation, `api_probe` test |
| 8 | **The crate-API surface is compile-pinned.** `tests/api_probe.rs` fails to build if any pre-refactor public item loses visibility. | `crates/ganesh-core/tests/api_probe.rs` |
| 9 | **Frozen artifacts are immutable.** Fixtures, `evidence/`, `evaluations/EVALUATION-*.md`, retrieval/acceptance thresholds (RRF k=60, Jaccard 0.7, QA tau 0.0, IDF 0.75) are never tuned in place. New material means new directories, manifests, and freeze commits. | AGENTS.md, conformance tests |
| 10 | **Certified models gate certified runs.** `GANESH_REQUIRE_EMBEDDER/RERANKER/QA_VERIFIER=1` turn silent degradation into fatal exit 2. Reports embed model identity lines; substituting weights invalidates comparability. | server/bench startup |
| 11 | **Derived caches are generation-keyed, never TTL-keyed.** The dense matrix cache and the server search-response cache key on `(mutation generation, PRAGMA data_version)`: same-connection content writes bump the generation at commit; external-connection commits advance the data version. Delivery telemetry (`usage_events`) and audit rows deliberately do not bump the generation — they are never read by retrieval, and counting them would invalidate on every search. A cache hit is bit-identical to recomputation by key construction. | `store/dense_cache.rs`, `store/mod.rs` (`note_content_mutation`), server `qcache.rs` |

## Contributor pre-PR self-adversarial checklist

Before opening or updating a PR, verify each item and be ready to show the
evidence in the PR description:

1. **Build + lint**: `cargo build --release --workspace` and
   `cargo clippy --workspace --all-targets -- -D warnings` — zero warnings.
2. **Tests**: `cargo test --release --workspace` green, including with the
   three `GANESH_REQUIRE_*` guards set. Also run once with nonexistent model
   dirs (the CI shape) — must pass with skips, not failures.
3. **Adapter agreement**: anything touching retrieval/acceptance is exercised
   through BOTH REST and MCP (the `run` harness does this; check `30/30` or
   the fixture-equivalent adapter parity line).
4. **Parity evidence**: behavior-preserving changes reproduce the frozen
   numbers exactly (handoff 46/46, lifecycle 37/37, web-acceptance 21/0,
   v6-core gate). If a number moves, the change is behavioral — say so
   explicitly and treat it as an experiment, not a refactor.
5. **Encapsulation**: no new raw SQL outside `ganesh-core`; no new
   `rusqlite` dependency edges; no expansion of the public crate surface
   without an explicit note (the `api_probe` compile pin will catch drift).
6. **Authority vs visibility**: new mutation endpoints key on ownership,
   return oracle-free 404/403 correctly, and never write key material to
   the database or responses.
7. **Frozen artifacts untouched**: `git diff` shows no changes under
   `fixtures/` (frozen sets), `evidence/`, `evaluations/EVALUATION-*.md`.
8. **File-size discipline**: no non-test `.rs` file over ~900 lines; new
   extraction work aims under 800.
9. **Secrets**: nothing under `.local/`, no databases, transcripts, or
   credentials staged. `git status` reviewed file-by-file — never `git add -A`.
10. **Comments carry the why**: new rules cite the measured failure and issue
    number they respond to, matching the existing load-bearing comment style.
