# M2 Security-Final Evaluation — 2026-11-30

**Status: PR-state document** — written against branch `fix/m2-security-final` (issue #216), unmerged at time of writing. This document supersedes nothing in `EVALUATION-m2-final.md`; it is the current operational-status companion to that frozen measurement record. The frozen document remains byte-identical to its measurement round per the repository's evidence discipline — read it for what was measured then, read this for what is true now.

## Current verification state (PR head, synchronized release binaries, all three model guards on)

| check | result |
|---|---|
| `cargo test --release --workspace` | **104 passed / 0 failed**, zero warnings |
| m2-lifecycle | **37/37**, exit 0 |
| web-acceptance | **21/21**, exit 0 |
| lifecheck xfer-v1 / xfer-v2 | **14/14 / 10/10**, exit 0 |
| v2 | 24/24 + 6/6, exit 0 |
| v4 | 24/24 + 5/6, exit 1 — pre-existing frozen deviation, verified byte-identical on pre-PR main |
| v6-core | 20/24 + 6/6, exit 0 |
| v6-broad | 21/24 + 6/6, exit 0 |
| xfer-v1 | 15/16 + 4/6 |
| xfer-v2 | 11/16 + 4/6 |

Test-count delta vs the frozen scorecard's 69: security HTTP integration tests (11 — key non-exposure, ownership gates, selective revocation, mandatory concurrency, credential-migration redaction, token-exact redaction boundaries, the mixed full/partial-chain false-conflict probe, the branching-corrections conflict probe, absent-watermark/partial-embedding/malformed-blob startup rebuilds), width-independent conflict-detection units, chain-lineage and branching-ancestry units, embed-dot guard, plus the hardening rounds' isolation/grounding/tombstone tests. Web-acceptance 19/19 → 21/21 reflects the post-freeze correction effective-at-creation and correction-not-retroactive checks.

## Security-final round decision notes

**Credential hygiene.** Bearer keys are never persisted or exposed: owner mutations record the non-secret `installation` label as actor. A startup migration redacts exact configured-key matches in `revisions.author` and `audit_events.detail` of pre-fix databases to their installation labels — upgrade remediation is automatic rather than operator-manual. Audit-detail redaction is token-exact (second review round): only key occurrences delimited by non-token characters count, so a key appearing inside a longer token (`key-alpha` inside `key-alphabet`) is left untouched rather than mangling unrelated audit text. Keys configured but never used as actors are untouched.

**Ownership-keyed mutation authority.** Mutation (correct/withdraw/revoke/delete) requires the target's project in the key's *owned* projects — the raw policy list without the implicit public sphere. Owner-sanctioned interim fail-closed behavior: public-project content is administrable only by keys listing `"public"` explicitly. This narrows but does not close the ownership-model question — **issue #214 remains the open decision** of who legitimately administers public content in multi-owner deployments (concrete owning project at import vs. explicit admin role). Single-owner deployments unaffected.

**Width-independent conflict detection, refined.** Detection seeds claim keys from selected hits but scans the full eligible candidate pool, so `top_k` truncation cannot silence an unresolved equal-authority tie. Two guards keep pool-scanning honest, both regression-tested: (a) competitors must genuinely lexically match the query — dense-floor/hop-2 pool noise is not answer-competing evidence (explicit `lexically_matched` provenance, not a floating-point-score proxy); (b) chain relatives never conflict — lineage is computed from full revision metadata including deletion tombstones, because the truncated pool often lacks the intermediate links needed to prove ancestry (mixed full/partial chains are the realistic failure shape). Lineage is **true lineal ancestry, not root-only grouping** (second review round): correction histories can branch — two independent corrections of one revision share an ancestor yet neither descends from the other — and root-collapse would suppress exactly the unresolved equal-authority dispute this detection exists to expose. Pairwise ancestry keeps branches conflicting while linear chains never false-conflict, even through ineligible or purged intermediates. Independent positions still conflict with chain heads.

**Embedding validity is identity AND completeness.** Startup treats an absent or unparsable watermark as invalid — the uncertain state, never a valid one — and rebuilds. Dimension alone cannot detect a same-dimension model swap, so `kv_meta` persists the embedder model hash alongside the width; either mismatch forces re-embedding. The hash covers the input-affecting bundle (weights + tokenizer + config), since tokenizer/config changes alter embedding inputs without touching weights. The watermark is written only after all embedding rows are present — never before the batch — and startup additionally validates completeness directly (second review round): every passage must carry an embedding row and every row must be exactly `dim × 4` bytes, because correct watermarks over partial embeddings is exactly what a crash mid-batch leaves behind and watermark comparison alone can never see it. Rebuild treats malformed rows as missing so they regenerate rather than silently persist. `embed::dot` returns 0.0 on mismatched widths as defense-in-depth only; startup validation is the real guarantee.

**Conditional residual documented.** Pre-fix databases written by the vulnerable version may carry bearer keys in `author`/audit rows — addressed by the startup migration above. The migration matches only keys present in the current policy configuration; a key rotated out of config before upgrade cannot be matched and any rows carrying it stay exposed. Because any key ever written to a pre-fix store is compromised by that fact alone, **operators upgrading a pre-fix deployment should rotate all owner keys as a matter of course** — redaction protects read surfaces, rotation closes the credential itself. Deployments that never ran a pre-fix server against real content have no exposure.
