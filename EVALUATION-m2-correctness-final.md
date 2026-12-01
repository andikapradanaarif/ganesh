# M2 Correctness-Final Evaluation — 2026-12-01

**Status: PR-state document** — written against branch `fix/m2-correctness-final` (issue #218), unmerged at time of writing. This document is the current operational-status companion in the evaluation series: `EVALUATION-m2-final.md` remains the frozen measurement-round record (byte-identical to its round), `EVALUATION-m2-security-final.md` records the security round merged at `6636dc9`, and this document records the correctness round that followed the post-merge review. Residual risks and interpretation caveats from that review were explicitly excluded from scope by the owner and are not relisted here.

## Current verification state (PR head, synchronized release binaries, all three model guards on)

| check | result |
|---|---|
| `cargo test --release --workspace` | **114 passed / 0 failed**, zero warnings |
| m2-lifecycle | **37/37**, exit 0 |
| web-acceptance | **21/21**, exit 0 |
| lifecheck xfer-v1 / xfer-v2 | **14/14 / 10/10**, exit 0 |
| v2 | 24/24 + 6/6, exit 0 |
| v4 | 24/24 + 5/6, exit 1 — pre-existing frozen deviation, unchanged across all rounds |
| v6-core | 20/24 + 6/6, exit 0 |
| v6-broad | 21/24 + 6/6, exit 0 |
| xfer-v1 | 15/16 + 4/6 |
| xfer-v2 | 11/16 + 4/6 |

Every gate is exact-baseline — notable because this round restructures the retrieval pipeline itself (authority resolution before acceptance, cross-encoder order preservation), affecting hit ranks, acceptance inputs, and citation order on every query. The invariance of the frozen gates under that restructure is itself evidence: the benchmark suite is largely insensitive to within-selection ordering, exactly as the review observed, and the ordering fix is semantics-level rather than gate-gaming.

## Correctness-final round decision notes

**Revision identity is immutable across deletion.** Tombstones now carry the deleted revision's digest and byte length, making reimport exactness decidable after content is purged: exact byte-for-byte reimport is the legitimate late-arrival path; anything else is identity substitution and rejected forever, because deterministic citation tokens would otherwise resurrect to different bytes. Legacy pre-hardening tombstones carry no identity — exactness is unverifiable, so those ids stay burned (fail-closed). Deployments that never deleted before this round are unaffected either way.

**Authority resolution happens before acceptance — iterated to a fixed point** (refined in review). The pipeline computes authority losers from a preliminary selection, removes them from the pool, and reselects — but reselection can admit passages whose claim keys no prior selection seeded, and those claims carry losers of their own, so a single pass still let acceptance evaluate evidence a later pass would retire. The resolution loop now iterates until no newly selected claim introduces additional losers; termination is guaranteed because every continuing iteration retires at least one new revision from a finite pool. No post-acceptance loser-removal pass remains at all. `ok` with an empty passage list is structurally impossible (explicit invariant guard). Rerank scores are positional over the candidate array, so reselection reuses them: no second cross-encoder pass however many iterations run.

**Corrections preserve the evidence contract.** Owner corrections inherit the predecessor's multi-source support links by default — silently dropping them converted supported claims into self-grounded ones that evidence revocation could no longer invalidate. An explicit `supports` array in the correction request is the informed owner decision to replace or deliberately clear links. Lifecycle metadata (scope, audience, authority, claim key, source type) is copied from the chain head, so correcting through an older revision no longer undoes narrowings later corrections established.

**Branched correction histories are explicit.** `chain_heads` resolves every terminal head — cycle-protected, traversing the same live-plus-tombstone linkage as conflict-detection ancestry, because a purged intermediate must not make a chain look terminal and invite corrections that branch against a live downstream head (refined in review). Only live terminal revisions are correction targets; tombstone-dead-ended lineages yield no head. Correcting a revision whose history has branched is a 409 with `ambiguous: true` and the full `current_heads` list — the owner chooses by posting against the chosen branch head. The owner UI surfaces the branch list instead of auto-navigating to a nonexistent single head. Branch-safe display semantics: supersession status keys on direct-successor existence, and owner listings show every terminal head rather than hiding branches.

**Cross-encoder order is the ranking.** The reranker branch no longer re-sorts selected indices numerically — that sort silently restored fused/BM25 order and discarded the very ranking the cross-encoder produced. Top-passage designation, top-coverage acceptance inputs, hit ranks, and citation order now follow the cross-encoder in the reranker branch; the fallback branch keeps original BM25 order intentionally.

**Audit trails carry who and why.** Withdrawal and source deletion record the non-secret installation actor and the owner's reason, matching corrections and selective revocations — multi-operator audit trails can now distinguish installations and motivations across all mutation classes.

**Lifecycle dates are real calendar dates.** `2026-02-31` passed the old shape-plus-broad-range check yet never occurs; since windows compare lexicographically, malformed dates silently corrupt visibility ordering. One shared leap-aware validator is enforced identically at the owner API, the import boundary, and historical-read `as_of` (refined in review — the import path is the system boundary, so capture-pipeline writes cannot bypass it). `occurred_at` is a full ISO-8601 datetime rather than a date and carries ordering-only semantics (never visibility-window arithmetic); its grammar is documented here as the decision record rather than enforced: `YYYY-MM-DD` optionally followed by `T` time and zone, producers confined to UTC.

## Test-count delta

114 vs the security round's 104: ten new end-to-end regression tests (revision-id reuse rejection + exact reimport, support-link inheritance with evidence-invalidation proof, head-metadata preservation, branched-history ambiguity contract, audit actor/reason coverage, calendar-date rejection at both boundaries, authority-loser pipeline envelope) — each reproducing its review finding's exact shape.
