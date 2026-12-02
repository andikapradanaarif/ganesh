# EVALUATION — M3 Phase 1: Tier-2 Grounded Memory, Startup Brief, Local Capture & Automatic Handoff

**Branch:** `feat/m3-phase1-handoff` · **Issue:** #220 · **PR:** #221
**Final commit:** head of `feat/m3-phase1-handoff` — see the round sections below for per-round verification commits.
**Base:** `main` @ `f4cfb3a` (M2 correctness-final)
**Verification:** synchronized `--release` binaries, `GANESH_REQUIRE_EMBEDDER=1 GANESH_REQUIRE_RERANKER=1 GANESH_REQUIRE_QA_VERIFIER=1` throughout, serial matrix.

## Scope delivered

All five workstreams of the M3 Phase 1 specification:

1. **WS0 — M2 hygiene:** owner-correction index status honesty (`rebuilt`/`degraded` surfaced in responses and `/v1/health`), multi-scope query ambiguity falls back to broad, exclusive month boundaries in temporal parsing, process-global env isolation in bench/QA, README metric wording clarified.
2. **WS1 — Tier-2 grounded memory:** `idempotency_events` + `tier2_meta` schema (additive migration), typed checkpoints, lessons with imperative triggers and 1,200-byte body caps, mandatory tier-1 grounding for `observed` writes and cross-project publications, authority immutability (agent tier-2 strictly below owner corrections), safe cross-project publication with automatic withdrawal when backing support is superseded/revoked/deleted. Write endpoints: `POST /v1/evidence`, `/v1/checkpoints`, `/v1/lessons` — idempotent receipts `{status, event_id, revision, citation, index_status}`.
3. **WS2 — compact startup brief:** `POST /v1/brief` / `ganesh_core::brief::build_brief` — active checkpoints (incompatible concurrent installations surfaced together, never silently merged), lesson trigger map, hard ≤2,048-byte invariant with UTF-8-safe progressive shedding, zero LLM (`provider_calls = 0`), delivery telemetry into `usage_events`.
4. **WS3 — MCP tools + durable capture:** `get_brief`, `save_checkpoint`, `publish_lesson`, `report_outcome` alongside `search_context`/`open_citation` (thin pure-HTTP forwarder); `ganesh-capture` CLI with durable local spool (`captured_locally` → `accepted_by_service` only after durable HTTP 200), multi-pass dependency-resilient flush, idempotent re-flush, status command; `docs/m3-client-setup.md` for Claude Code / Codex / generic MCP.
5. **WS4 — owner value view:** `POST /v1/events/use`, `GET /v1/value` (per-revision + aggregate `deliveries`, `citations_opened`, `reported_uses`, `outcomes_helpful/unhelpful/unknown` — unknown counted explicitly, never guessed), traceable delivery→actor→outcome examples, Value tab in the owner UI.

## Handoff demonstration — `ganesh-bench handoff` (release binary)

**44/44 checks passed.** The eight-step demonstration runs the real server, real MCP bridge and real capture spool:

1. Offline laptop capture lands `captured_locally`; flush marks `accepted_by_service`; re-flush is idempotent (`already_accepted`, zero duplicates).
2. Fresh server agent resumes project A via MCP: exact `last_verified_action`/`blocker`/`next_step`/`installation`, unknown fields absent, tier-1 citation resolves verbatim evidence, outcome reported.
3. Incompatible concurrent checkpoints from a second installation both surface in the brief.
4. Cross-project lesson A→B: recipient receives the published lesson and citation; project A's private evidence citation refuses project B (zero leakage of paths/titles/text).
5. Unattended supersession of backing evidence automatically withdraws the dependent lesson from project B briefs and search.
6. Re-linked lesson, owner correction (exact corrected revision id + corrected text verified in project-B reads), selective revocation surviving a full server restart across brief/search/historical `as_of`/citations; revoked corrected-lesson citation and private tier-1 citation both closed to the project-b-only credential; owner retains the corrected memory.
7. Value view counts checkpoint deliveries (3), observed helpful use (1), unknown outcomes counted explicitly (9), traceable examples linking delivery to actor.
8. Zero raw bearer keys in any captured surface — responses, recursive spool scan, revision authors, audit rows — installation labels present instead.

## Brief cost measurements (release binary, 20 samples)

| project | serialized bytes (budget ≤ 2,048) | latency min | p50 | max |
|---|---|---|---|---|
| project-a (checkpoint + lesson) | **734 B** | 1.901 ms | 2.479 ms | 38.306 ms |
| project-b (published lesson only) | **374 B** | 1.533 ms | 2.007 ms | 46.023 ms |

Latencies measured while the regression matrix ran concurrently on the same machine — conservative upper bounds. The budget requirement (< 50 ms) holds at p50 by 20×; brief generation is pure SQLite eligibility + metadata projection, zero inference, `provider_calls = 0`.

## Value view output (measurement fixture)

Two brief deliveries of `cp-m-cp1`, one helpful outcome reported, second delivery with no observed outcome:

```
revisions: [{ revision: "cp-m-cp1", deliveries: 2, citations_opened: 0,
              reported_uses: 1, outcomes_helpful: 1, outcomes_unhelpful: 0,
              outcomes_unknown: 1 }]
totals:    { deliveries: 2, outcomes_helpful: 1, outcomes_unknown: 1, ... }
examples:  [ { actor: "agent-a", revision: "cp-m-cp1", via: "brief",
               outcome: [{ event: "helpful", detail: "resumed exactly at the blocker" }] } ]
```

Unobserved deliveries count as `unknown` explicitly — never guessed.

## PR #221 review round — 10 findings, all fixed

1. **Cross-project supersession authorization** — `validate_supersedes` requires caller ownership of the target's project and same-project lineage; regression test proves a project-B writer cannot supersede project-A records and the victim stays eligible.
2. **Hard ≤2,048-byte brief invariant** — write-time field caps (400 B/field, 1,200 B/body), UTF-8-safe truncation, progressive shedding with guaranteed termination. The adversarial UTF-8 regression test exposed an infinite re-truncation loop in the first implementation (the ellipsis marker re-exceeded the threshold); fixed by budgeting the ellipsis inside the truncation length.
3. **Omitted `as_of` defaults to now** — matching `/v1/search`; regression test proves future-effective checkpoints invisible in current briefs, visible for future `as_of`.
4. **Atomic tier-2 owner correction** — metadata carry-over commits inside the correction transaction (`import_snapshot_with_event_hook`); text-only corrections surface `corrected_text` with `typed_fields_stale` instead of serving contradicted typed prose; `tier2_update` merges with present-key-replace / null-delete semantics; HTTP integration tests confirm briefs reflect corrections immediately.
5. **Canonical idempotency hash** — canonical JSON encoding with sorted arrays and complete inline-evidence payloads; `["a,b","c"]` vs `["a","b,c"]` hash distinctly; modified inline evidence yields 409 Conflict.
6. **Capture path traversal** — event ids validated (`[A-Za-z0-9._-]`, no `..`, bounded length) before any spool path construction; unit tests reject `../escape` and `a/b`.
7. **Handoff assertions tightened** — exact corrected revision id + corrected text (not substring), project-b-only credential for citation isolation, recursive spool scan, deterministic citation derivation.
8. **Honest replay index status** — idempotent replays report actual service index health instead of hardcoded `rebuilt`.
9. **`tier2_home_supported` isolated from `grounded`** — home-grounded private support no longer validates citations of unrelated non-tier-2 claims; citation validation keys on tier-2 membership. Regression test: revoked support kills the unrelated alpha citation for beta while the shared tier-2 lesson citation survives.
10. **This evaluation + cleanup** — scratch notes removed, PR finalized.

## Verification matrix

| check | result |
|---|---|
| `cargo build --release --workspace` | exit 0, **zero warnings** |
| `cargo test --release --workspace` | **150 passed / 0 failed** |
| `ganesh-bench handoff` | **44/44 checks, HANDOFF PASS** |
| gate exit fixtures (pass/fail/incomplete) | **exit 0 / 1 / 3 exact baseline** |

### M2 regression parity (exact-baseline requirement)

| suite | M2 correctness-final baseline | M3 Phase 1 (serial matrix) | verdict |
|---|---|---|---|
| v2 | 24/24+6/6, exit 0 | **24/24+6/6**, adapter 30/30, citations 144/144, exit 0 | exact ✅ |
| v4 | 24/24+5/6, exit 1 (frozen deviation) | **24/24+5/6**, adapter 30/30, citations 150/150, exit 1 | exact ✅ |
| v6-core | 20/24+6/6, exit 0 | **20/24+6/6**, adapter 30/30, citations 132/132, exit 0 | exact ✅ |
| v6-broad | 21/24+6/6, exit 0 | **21/24+6/6**, adapter 30/30, citations 126/126, exit 0 | exact ✅ |
| m2-xfer-v1 | 15/16+4/6 | **15/16+4/6**, adapter 22/22, citations 102/102 | exact ✅ |
| m2-xfer-v2 | 11/16+4/6 | **11/16+4/6**, adapter 22/22, citations 72/72 | exact ✅ |
| m2-lifecycle | 37/37, exit 0 | **37/37**, exit 0 | exact ✅ |
| web-acceptance | 21/21, exit 0 | **21 PASS / 0 FAIL**, exit 0 | exact ✅ |
| lifecheck xfer-v1 / xfer-v2 | 14/14 / 10/10 | **14/14 / 10/10**, exit 0 | exact ✅ |

Zero regressions: every suite matches the frozen M2 correctness-final baseline exactly, including the documented frozen deviations (v4 5/6 abstention, xfer coverage). The matrix ran serially on synchronized release binaries; the final owner-correction refinement (`bacb1c3`) touches only code paths unreachable without a `tier2_update` field — a field no M2 fixture sends — and handoff plus the full release test suite were re-verified on the final synchronized build afterwards.

## Review round 2 — 8 findings + 3 hygiene items, all fixed (d86ce22+)

1. **Deletion fails closed** — incoming support rows survive the deletion of their target as dangling references: a lesson whose last backing evidence is deleted withdraws everywhere, citation included (regression-tested). Previously the cascade deleted the links themselves, silently dropping the grounding requirement.
2. **Content purge on deletion** — `tier2_meta` rows die with their revision in the same transaction; usage-ledger notes scrub to `[purged]` while row shape survives for honest value auditing (documented tombstone-consistent choice: linkage survives, content does not).
3. **tier2_update consistency** — merged payloads validated against write-time caps, serving columns synced from merged state (never blindly carried), passage text re-rendered with the canonical formatter when `new_text` is omitted; brief, search and citations project one typed state (HTTP regression covers all three surfaces plus verification_status sync). Hollowing-out curations are rejected — after a text-only correction cleared typed state, restoration must be complete.
4. **Honest chronology** — `occurred_at` (validated RFC3339/date) on checkpoint/lesson specs; ganesh-capture stamps capture time so offline replays keep original ordering; brief orders by `(occurred_at DESC, rowid DESC)` — regression tests cover same-day insertion order and offline-replay chronology.
5. **Standing sharing policy** — `publish_targets` on policy keys; audience targets outside owned ∪ publish_targets rejected; handoff policy updated; HTTP regression proves public/unapproved rejection.
6. **Oracle-free validation** — nonexistent/invisible/unowned support and supersedes targets collapse into one uniform opaque error template; HTTP test verifies identical status + template for nonexistent vs private-cross-project targets.
7. **Superseded citations resolve** — `tier2_home_supported` computed over all visible+temporal tier-2 revisions including superseded ones; v1's citation opens for the recipient with `superseded: true` while backing evidence remains valid (regression-tested).
8. **Crash-durable spool** — sync errors propagated, directory fsync after rename, payload-byte-keyed idempotent rewrite, conflict without clobbering on differing payloads. Note: the first implementation compared whole-doc bytes and broke flush state transitions — caught by the handoff harness itself, fixed to key on canonical payload bytes per the review's letter.
9. **Hygiene** — per-field caps on lesson fields, `idempotency_check` fails closed on unexpected SQLite errors, value-view visibility contract documented (historical/superseded revisions auditable, deleted/non-permitted cleanly excluded).

### Round-2 verification (synchronized release binaries)

| check | result |
|---|---|
| cargo build/test --release --workspace | zero warnings, **161/161 passed** |
| ganesh-bench handoff | **44/44 PASS** (final binaries incl. capture fix) |
| m2-lifecycle | **37/37** exact |
| web-acceptance | **21/21** exact |
| lifecheck xfer-v1 / xfer-v2 | **14/14 / 10/10** exact |
| v6-core | **20/24+6/6**, adapter 30/30, citations 132/132 exact |
| v6-broad | **21/24+6/6**, adapter 30/30, citations 126/126 exact |

## Final polish — 6 residual items closed

1. `occurred_at` is part of the canonical idempotency identity for checkpoints and lessons (evidence already carried it): same event id at 08:00 vs 09:00 conflicts 409 (unit-tested).
2. Replay-after-deletion is terminal: the ledger match whose revision no longer exists returns **410 Gone** (`{"status":"deleted_by_retention", ...}`) — never `already_accepted`, never silent resurrection; `ganesh-capture flush` records the distinct terminal state `rejected_deleted` and surfaces it in `status` (unit-tested write → delete → replay → Gone).
3. Text-only corrections drop typed serving columns entirely and stamp `verification_status = "unverified"` — rewritten freeform prose never inherits an `"observed"` it did not earn (HTTP-tested through `/v1/brief`).
4. `occurred_at` more than one calendar day in the future is rejected 400 (24h clock-skew tolerance), so nothing can pin itself to the top of briefs forever (unit-tested).
5. Owner corrections carry the chain head's `occurred_at` — a typo fix on last week's checkpoint keeps its original chronology behind today's active work (HTTP-tested through brief ordering).
6. `new_text` + `tier2_update` together are now invalid input (400 — pick one correction dimension); `tier2_update` keys validate against the curatable field set per record kind (unknown dead keys 400), and `category` curations sync to their serving column (HTTP-tested).

**Retention note:** deleting a project Tier-2 lesson stream (the exposed granularity — see the eleventh-round open decision) purges its `tier2_meta` and scrubs its usage detail, but the separate immutable Tier-1 `inline-<event>` evidence source — when the lesson carried inline evidence — is an independent revision and survives until explicitly deleted itself. This is deliberate: other claims may cite the same evidence, and retention deletion must never cascade-destroy Tier-1 sources the owner did not name. Deleting the source requires its own `DELETE /v1/sources/<article>` call, after which dependent claims fail closed per item 1.

### Final-polish verification (synchronized release binaries, b02cf85+)

| check | result |
|---|---|
| cargo build/test --release --workspace | zero warnings, **167/167 passed** |
| ganesh-bench handoff | **44/44 PASS** |
| m2-lifecycle | **37/37** exact |
| web-acceptance | **21/21** exact |
| lifecheck xfer-v1 / xfer-v2 | **14/14 / 10/10** exact |
| v6-core | **20/24+6/6**, adapter 30/30, citations 132/132 exact |

Harness note: the redelivery check now replays the exact captured payload
(including capture-stamped `occurred_at`) — re-posting without it is a
genuinely different write under the completed idempotency identity and
correctly conflicts, which the harness briefly demonstrated before being
corrected to honest replay semantics.

## Fourth review round — 5 probed defects fixed, minors triaged

1. **`tier2_update.scope` dead state** — removed `scope` from the curatable sets entirely: applicability scope lives in the revision column and is corrected through `narrow_scope` (the deliberate scope-correction dimension), never through typed curation. HTTP-tested: scope curation → 400.
2. **`tier2_update` on non-tier-2 revisions** — now 400 (`not a tier-2 record`) instead of a byte-identical superseding revision with vanished intent. HTTP-tested against tier-1 evidence.
3. **Curation write-parity** — merged payloads now enforce the category vocabulary and the imperative-trigger form exactly as write time does; probed nonsense category and passive trigger both rejected (HTTP-tested).
4. **Non-string typed values** — constrained to string-or-null; arrays/objects can no longer split the brief's verbatim projection from the re-rendered passage text. HTTP-tested.
5. **Evidence chronology validation** — `write_evidence` and inline evidence now pass the same `valid_occurred_at` format check and 24h future-skew bound as tier-2 writes; garbage and far-future dates rejected (unit-tested).

### Minor observations triage

- **Fixed**: capture flush dead-letters deterministic 400s as terminal `rejected_invalid` instead of retrying forever; KEY_B added to the step-8 secret scan; the tautological `|| true` assertion removed; `docs/m3-client-setup.md` body-key overclaim corrected (header-only claim dropped, matching the M2 body-key seam).
- **Documented, deliberate**: year-precision `"before 2023"` boundary — single-day edge, unfrozen either way, not worth churning query parsing. Value-view `outcomes_unknown` counts bare `used` events as observed-use evidence — all raw counts are displayed so the owner reads through any understatement; tightening the semantic is a product decision, not a defect fix. `capture --url` exit 1 on undelivered immediate flush is deliberate scripting semantics (capture is durable; delivery is best-effort) — the git-hook example documents `|| true`. Value-view example chains include pre-delivery same-actor events — the chain is an audit view, not a causal proof. Keyless outcome reporting for `public`-project revisions is telemetry-only within the localhost threat model. Full FTS rebuild per tier-2 write is O(corpus) but correct at personal-memory scale; embeddings are incremental, and the rebuild cost curve is a documented scaling consideration for a later milestone.

### Fourth-round verification (synchronized release binaries)

Zero warnings · **169/169 release tests** · handoff **44/44 PASS** — the dead-letter design itself was corrected mid-round: 400s are only permanent after multi-pass convergence, because dependency-ordering failures are 400-shaped and transient within passes.

## Fifth review round — 3 defects fixed

1. **Flush dead-letter overreach** — grounding failures are world-state, not byte-state: a dependent captured before its evidence is *early*, never invalid, and intervening flushes must not kill it. The server now emits contractual `error_kind: grounding|validation` on 400s; capture dead-letters only validation failures while grounding failures retry forever (correct pre-fix semantics for early memory). The live-proven loss scenario — flush intervening before the dependency is even captured — is structurally closed.
2. **Non-object `tier2_update`** — array/string shapes are 400 instead of a byte-identical correction with a success receipt; the silent-drop class is closed at every shape (HTTP-tested).
3. **409 conflicts** — provably permanent (the ledger never changes), now dead-letter as `rejected_conflict` at convergence instead of retrying forever.

Minors: stale eval header corrected; MCP occurred_at limitation documented in client setup; occurred_at storage trimmed. QA-env parallel-test race is pre-existing M2 and out of scope.

Verification: zero warnings, **170/170 tests**, handoff **44/44 PASS** on synchronized release binaries.

## Sixth review round — 5 cross-project/budget defects + 7 hygiene items, all fixed

1. **Article-ID squatting closed (high)** — evidence writes whose `article_id` collides with a source owned by another project's revisions are rejected with an opaque `article_id "<id>" is not usable` error, and the service-composed `cp-<project>`/`ls-<project>` source namespaces are reserved against evidence squatting. The retention-deletion deadlock (one cross-project write permanently blocking owner deletion) and the cross-project source-metadata leak (private titles/publishers surfacing in foreign citations) are structurally closed. Regression-tested: cross-project squatting rejected, same-project re-attachment still works.
2. **Write/read support-visibility parity (medium)** — `validate_support` now validates in the home-project context, exactly matching read-time home-grounding. A multi-project caller can no longer write a record that can never surface in any brief, search or citation; the audience-share path remains the explicit cross-project mechanism. Regression-tested: home-invisible support rejected at write time, audience-shared support accepted.
3. **Brief budget measured on serialized bytes, truncation strictly before dropping (medium)** — `assemble_bounded` now truncates against the true JSON-serialized budget (escape-heavy content amplifies 2–6×: NUL at 6×, quotes at 2×), sheds the longest field first, and only drops entries after truncation is exhausted. Live-proven before/after: one NUL-heavy checkpoint blanked the entire brief; now it truncates in place and both checkpoints and lessons survive. Two meaty concurrent checkpoints no longer starve the lesson layer. Unit-tested.
4. **Owner corrections enforce the body cap (medium)** — tier-2 correction `new_text` over the 1,200-byte body cap is 400, closing the bypass where oversized corrected memory silently vanished from briefs while fully serving in search. HTTP-tested.
5. **Project-namespaced revision ids and idempotency ledger (medium)** — revision ids are `cp-<project>-<event>` / `ls-<project>-<event>` / `ev-<project>-<event>-<n>` and the idempotency ledger keys on `(project, event_id)`. Cross-project event-id squatting is structurally impossible, the 409-vs-2xx existence oracle across projects is closed, and identical event ids in different projects are independent writes. Regression-tested: `event_id_namespace_scoped_per_project`.

### Hygiene items

6. **Capture rejects unknown flags** — strict per-kind whitelisting with exit 2; a typo'd `--nextstep` can no longer silently drop intended memory. The first whitelist version itself missed checkpoint-required `--objective`/`--verification-status` — caught by the handoff harness failing end-to-end, fixed, and pinned by a regression test asserting every required flag is whitelisted.
7. **Leading-dot event ids rejected** — `read_events` skips dot-prefixed names as temp-file hygiene, so `.hidden` ids captured successfully and stranded forever; `valid_event_id` now rejects them at capture time. Tested.
8. **Capture consumes the structured `error_kind`** — substring matching on human error text was spoofable through user-controlled input echoed into validation messages (an `occurred_at` value containing "not usable" misclassified world-state as permanent). The server's contractual field is now authoritative; substring matching survives only as a fallback for pre-contract servers. The eval holes where shell heredocs ate backtick-quoted terms in the fifth-round section are repaired.
9. **Harness server leaks closed** — `Drop` impls on the lifecycle and web-acceptance server wrappers kill+wait post-restart children. 14 orphaned `ganesh-server` processes (PPID 1) from pre-fix runs were found on the verification machine and killed; the harnesses now leave zero.
10. **Handoff assertions de-vacuumsed** — the historical `as_of` check queried a horizon where the correction is temporally invisible regardless of revocation; it now queries a far-future horizon where the revision is effective, so the check can genuinely fail. The private-citation refusal additionally asserts content absence so MCP decode garbage cannot pass. Revocation semantics documented: per-revision and non-retroactive by design.
11. **`since`/`until` month inclusivity** — `since May 2023` now starts May 1 and `until May 2023` ends May 31 (inclusive of the named period), while `before`/`after` remain exclusive of it; exact-date legacy semantics frozen. Leap-year boundary tested. 9/9 temporal tests.
12. **Honest test naming** — `future_dated_checkpoint_excluded_at_now_visible_in_future` renamed to `effective_from_window_excludes_future_revision_until_horizon`: it manipulates `effective_from` in SQL, a field no tier-2 write path sets, and what it proves is the effective-window machinery.

### Design questions answered in documentation

- `docs/m3-client-setup.md` now documents `publish_targets` with a policy example, and instructs operators to seed curated documents at authority ≥ 1 so agent writes cannot supersede them.
- Concurrent-flush envelope races documented as self-healing under server idempotency (lock file deferred as low priority).

### Sixth-round verification (synchronized release binaries)

Zero warnings · **176/176 release tests** · handoff **44/44 PASS** · m2-lifecycle **37/37** exact · web-acceptance **21/21** exact · lifecheck xfer-v1 **14/14** / xfer-v2 **10/10** exact · v6-core **20/24+6/6**, adapter 30/30, citations 132/132 exact, zero provider calls.

## Residual round — R1/R2 closed, nitpicks triaged

1. **R1 — `inline-` composed namespace reserved AND project-namespaced** — the reservation now covers the third service-composed article shape, and the composition itself is `inline-<project>-<event_id>`: the reserved prefix alone could not close the collision, because identical event ids in two projects (legitimate since round 6) would still have composed one global article id through the service path itself. Regression-tested: cross-project squatting of either inline shape rejected, same event id with inline evidence succeeds independently in two projects. On the `error_kind` question: cross-project article conflicts remain classified `grounding` deliberately — the failure is world-state (retention deletion of the conflicting revisions resolves it), capture keeps the memory durable rather than dead-lettering valid content, and the operator can intervene; post-reservation the class is reachable only through genuine accidental non-service article collisions, not adversarial squatting.
2. **R2 — identity fields never truncate** — `revision`/`citation`/`installation`/`occurred_at`/`verification_status`/`category`/`scope`/`provenance` are excluded from brief truncation candidates; content fields alone shrink, and an entry whose identity cannot fit drops whole (honest) rather than shipping a mangled revision that uselessly breaks corrections/outcome reporting AND silently unmatches the surfaced-telemetry kept-set. Regression-tested with a 190-char event id under budget pressure.

Nitpicks: doc sweep completed — `docs/m3-client-setup.md` examples updated to the namespaced `ev-<project>-<event-id>` shape with an explanatory note, and the MCP tool schema descriptions carry the shape hint. **Schema-migration caveat, documented not fixed**: the round-6 `(project, event_id)` idempotency ledger and `inline-<project>-` article composition have no migration for stores created by round 1–5 builds — such stores fail writes with a 500. Irrelevant post-merge because M3 never shipped to any durable installation, recorded here for completeness.

Verification: zero warnings, **180/180 workspace tests** (incl. the R1/R2 regressions), handoff **44/44 PASS** on synchronized release binaries.

## Seventh review round — findings 3/4/5 fixed, findings 1/2 already closed at review time

**Findings 1 and 2 were reproduced against a stale checkout** (`pr221-deep` at pre-`13e9813`): the inline-evidence project namespacing and identity-field truncation protections were already merged in the residual round, with the exact regression tests the findings recommend (two-project same-event-id inline writes both succeed; maximum-size checkpoints with 180-char shared-prefix event ids never collapse). The documentation-examples nitpick was likewise already fixed. What genuinely remained from those findings, now closed:

1. **Article-namespace failures reclassified as validation** — grounding is now exactly the ordering-transient templates (bare `support … is not usable` / `supersedes target … is not usable`: the target may arrive on a later flush). Cross-project article conflicts are never ordering-transient — the conflicting revisions belong to other projects' writers, whoever writes second fails regardless of flush order — so they dead-letter explicitly instead of retrying forever on false hope. HTTP-pinned classification test plus capture-side `permanent_failure` unit tests, including the spoof-resistance case.
2. **Multi-checkpoint collapse regression added** — the strengthened test uses the reviewer's exact scenario (four legal maximum-size checkpoints, 180-char shared-prefix event ids) asserting exact surviving identities, no collapse, and surfaced-telemetry parity.

New findings fixed:

3. **Cross-project delivery attribution (medium-high)** — `active_project` is an explicit telemetry-only field on `/v1/search` and `/v1/citations/{token}`, validated against the credential's owned projects with a loud 400 (it never affects read visibility), forwarded by the MCP `search_context`/`open_citation` tools with percent-encoded query construction. Recipient resolution: explicit attestation, then single-project-credential inference (a one-project credential IS that project's agent), then the legacy home fallback for multi-project callers. The handoff now proves the cross-project lesson delivery counts under project-b and never under project-a. Regression-tested including the unowned-attestation 400.
4. **Correction-time grounding validation (medium)** — owner corrections re-prove the write-time invariant: every final support link must exist, be tier-1 and home-visible (arbitrary strings rejected), and a correction leaving an observed or cross-project-published record ungrounded fails closed with the explicit remediation path (downgrade verification_status or withdraw the audience first). Regression-tested: strip → 400, dangling replacement → 400, honest correction → 200.
5. **Outcome reporting authenticated (medium)** — `/v1/events/use` now requires a recognized credential (401 otherwise) and validates the recorded project against `owned_projects` rather than read visibility (403 otherwise) — keyless callers can no longer fabricate unlimited outcome rows against public revisions. Revision visibility remains a separate anti-oracle 404. Recipients keep the legitimate path: they report their OWN project's outcome for shared memory, which is exactly what the telemetry means. Regression-tested across all four cases.

Specification inconsistencies resolved: the value-view eligibility language is narrowed to what the implementation honestly does (current-eligibility enforcement for content, historical audit visibility for telemetry); test counts below are measured, not carried over.

### Seventh-round verification (synchronized release binaries)

Zero warnings · **186/186 release tests** · handoff **46/46 PASS** (the two new cross-project attribution assertions included) · lifecycle **37/37** exact · web-acceptance **21/21** exact · lifecheck xfer-v1 **14/14** / xfer-v2 **10/10** exact · v6-core **20/24+6/6**, adapter 30/30, citations 132/132, zero provider calls.

## Eighth review round — injective ids, honest unknowns, upfront validation

**Owner signoff recorded:** the owner explicitly sanctions `GET /v1/value` showing historical/superseded deliveries within the caller's authorized projects for auditability, while project isolation remains strictly enforced — current-eligibility rules govern content surfacing, and historical audit visibility governs telemetry that was legitimately delivered while eligible. (Recorded here per the owner's instruction; mirrored on PR #221.)

1. **HIGH — mathematically injective revision and inline-article ids** — service-composed ids now length-prefix the project component: `ev-9-project-a-evt-x`, `cp-…`, `ls-…`, `inline-…`. Bare concatenation was silently lossy for hyphenated segments: project `service` + event `api-deploy-2026` and project `service-api` + event `deploy-2026` composed the SAME revision id, so two genuinely different writes collided and the second permanently conflicted. Digit-run-plus-dash segmentation is exact for any hyphenated strings at +2–3 bytes. Regression-proven across evidence, checkpoints, lessons and inline evidence: both halves of the ambiguity pair succeed independently and produce distinct existing revisions. The per-project source article singletons (`cp-<project>`) are single-component and already injective — unchanged. Docs updated.
2. **MED — no fabricated home attribution** — multi-project credentials omitting `active_project` now record telemetry under the honest `"unknown"` recipient rather than the memory's home project, which was a guess the telemetry could not know. Single-project credentials still infer their sole owned project cleanly. Handoff MCP search calls corrected to pass `active_project` (the silently-ignored `project` argument was doing nothing), MCP forwarding is unit-tested including query-injection resistance, and `docs/m3-client-setup.md` documents the field for multi-project keys.
3. **LOW — upfront active_project validation** — attestation validation now precedes search execution and citation resolution entirely, so an invalid `active_project` always 400s — even when the query would have returned `insufficient_context` or the citation a 404. Covered by the HTTP regression's zero-hit case.

### Eighth-round verification (synchronized release binaries)

Zero warnings · **189/189 release tests** · handoff **46/46 PASS** · lifecycle **37/37** exact · web-acceptance **21/21** exact · lifecheck xfer-v1 **14/14** / xfer-v2 **10/10** exact · v6-core **20/24+6/6**, adapter 30/30, citations 132/132, zero provider calls.

## Ninth review round — eligibility-aware grounding, value-view isolation, brief authority resolution

1. **HIGH — write-time support validation now requires eligibility, not merely visibility** — `validate_support` computes the read context's full eligibility analysis (supersession cascade, temporal activity, revocation, scope) and rejects support that cannot ground the dependent in any read. Previously an observed/cross-project write against already-superseded backing was accepted with a success receipt while being dead on arrival in every brief, search and citation — and capture marked it `accepted_by_service`, closing off even operator-visible failure. Owner corrections re-prove grounding through the same function, so both paths close together. Regression-tested: superseded support → 400, live superseding support → 200.
2. **HIGH — value-view activity-project authorization is unconditional** — every non-`unknown` usage event is now filtered by the caller's authorization for its ACTIVITY project, not only when an explicit project filter is present. A project-a-only owner no longer sees project-b recipient identity, installation actor, timing or outcome-chain metadata in the unfiltered rollup. `"unknown"` recipient events carry no project attribution by construction — they cannot identify unauthorized recipient activity because they identify no recipient at all — so they appear in unfiltered rollups but never project-filtered ones; documented in code. Regression-tested with a home-only owner plus authorized-owner control.
3. **MED — brief claim-key/authority resolution** — `build_brief` now applies the same semantics search has always had: lessons sharing a claim key resolve to the unique highest-authority position, strictly-lower independent positions retire from the push surface (never surfaced, never delivered), and independent positions tied at the authority ceiling stay visible but carry an explicit `authority_conflict` marker plus their `claim_key` — the consuming agent sees the dispute rather than a silently flattened trigger map. Complementary write-path hardening: agent supersession of non-terminal ancestors is rejected (`not the chain head`), closing the branch-around-the-owner-correction vector; unlinked contradictions remain possible by design and are exactly what the brief resolution governs. Regression-tested end-to-end: owner correction retires the contradictory agent position; tied positions surface conflicted.
4. **LOW — honest capture exit codes** — `--url` capture now returns **3 for captured-but-not-flushed**, distinct from full success (0), capture-durability failure (1) and usage errors (2). Previously the conflation meant hooks retrying on nonzero exit duplicated logical memory under fresh generated event ids. Documented in `docs/m3-client-setup.md` including retry guidance.

### Ninth-round verification (synchronized release binaries)

Zero warnings · **194/194 tests** (release) · handoff **46/46** · lifecycle **37/37** · web-acceptance **21/21** · lifecheck **14/14 + 10/10** · v6-core verdict PASS: evidence coverage **20/24** answerable, insufficient-evidence abstention **6/6**, adapter agreement **30/30**, citation integrity **132/132**, zero provider calls — every value exact against the frozen fixtures. Zero orphaned server processes after all runs.

## Tenth review round — value-view unknowns, kind-continuity, capture durability honesty

1. **HIGH #1 — main claim STALE, residual nuance fixed** — the reviewer's quoted value-view code predates the ninth round (`068296c` already enforces activity-project authorization unconditionally, with regression test). The parenthetical nuance was however real: `"unknown"`-attributed rows bypassed project authorization while still carrying actor installation names, free-text detail and timing of activity in a project the viewer may not own. Unknown rows now roll up only for viewers whose authorized projects cover EVERY project of the acting installation's keys — unattributable activity can never cross an owner boundary in either direction.
2. **MED — supersession kind continuity** — `validate_supersedes` now rejects cross-kind targets: a checkpoint can never retire a lesson nor a lesson a checkpoint. Beyond lineage coherence, this closes a cross-project corruption vector — checkpoints have no audience, so a checkpoint retiring a shared lesson would retire it at home while it stayed live in every recipient brief. Regression-tested both directions plus same-kind control.
3. **MED — citation token percent-encoded** — the MCP citation URL builder encoded `active_project` but interpolated the caller-supplied token raw, permitting query-smuggling/path-traversal on authenticated requests. Encoding is a no-op for valid hex tokens; unit-tested.
4. **MED — capture durability honesty** — three fixes: (a) re-capturing an already-accepted/dead-lettered event id with identical payload is now a no-op that never regresses the terminal envelope (previously hook retries rewound `accepted_by_service` to `captured_locally`, dropping the receipt); (b) flushes that dead-letter events now exit nonzero — 2 for flush, 4 for capture `--url` — because permanent rejection is memory loss, strictly worse than pending, and automation must never read it as success; (c) per-state labels corrected (`rejected_invalid` vs `rejected_conflict` printed accurately; status no longer mislabels the combined rejected count as `rejected_deleted`).
5. **LOW — value-chain attribution exactness** — example chains now match same revision + actor + ACTIVITY project at-or-after the specific delivery, so outcomes from earlier deliveries or other projects no longer attach to newer rows; citation-only chains render as `unknown` consistent with `outcomes_unknown` semantics (citations stay in the chain when real outcomes exist); ui.html renders error bodies for non-200 value responses instead of silent zeros.
6. **LOW — correction curation parity** — whitespace-only optional fields trim to absent (write-time parity — previously stored verbatim, splitting renderer and brief projections); explicit null on non-nullable columns (`verification_status`, `category`) now 400s instead of silently falling back to predecessor values.
7. **LOW — document hygiene** — eval header commit reference and parenthesis fixed; PR metadata refreshed.

### Tenth-round verification (synchronized release binaries)

Zero warnings · **195/195 tests** (release) · handoff **46/46** · lifecycle **37/37** · web-acceptance **21/21** · lifecheck **14/14 + 10/10** · v6-core verdict PASS (coverage 20/24, insufficient 6/6, adapter 30/30, citations 132/132, zero provider calls) — all values exact against frozen fixtures.

## Eleventh review round — scope-aware grounding, per-target capture honesty, telemetry precision

1. **MED — grounding validation is now scope-aware** — `validate_support_in_scope` requires eligibility in every read where the dependent can surface: the broad read plus its declared scope. Broad-only validation missed partial scoped supersession, which applies only in matching-scope reads — a staging-scoped lesson grounded on staging-superseded evidence was accepted yet dead in its declared scope. Regression-tested with the exact repro plus the unscoped control. The ninth-round claim that validation "includes scope" is now true.
2. **MED — retention granularity is an OPEN OWNER DECISION, documented honestly** — every checkpoint/lesson attaches to per-project singleton source articles, and owner deletion is source-scoped, so the only purge operation deletes the project's entire checkpoint or lesson stream. Selective per-memory deletion requires either lineage-scoped articles or a new revision-lineage deletion endpoint with derived-copy purging — an architectural change affecting article composition, existing data and the retention contract, which this evaluation declines to make unilaterally. The misleading "deleting a Tier-2 lesson revision" language is corrected: the exposed operation is whole-stream deletion.
3. **MED — capture exit codes report the target event, not the spool** — capture now re-reads the just-captured envelope after the flush: accepted → 0, rejected → 4, pending → 3. Both reproduced failure shapes close: re-capturing an already-dead-lettered event no longer exits 0 on the aggregate-empty flush, and an accepted capture no longer exits 4 because an unrelated spool event dead-lettered in the same flush.
4. **MED — usage telemetry timestamps are RFC3339** — date-only timestamps made every same-day event simultaneously-ordered, defeating the at-or-after-delivery chain attribution: pre-delivery outcomes attached to later deliveries. Full-precision timestamps restore the ordering protection; date filtering (first 10 characters) is unaffected.
5. **LOW — blank strings on non-nullable columns rejected** — the whitespace trim-to-absent rule no longer applies to `verification_status`/`category`: blank explicit values 400 exactly like null, instead of silently inheriting the predecessor value.
6. **LOW — dead MCP test revived** — `citation_url_encodes_active_project` regained its `#[test]` attribute; the zero-warnings claim is accurate again.

### Eleventh-round verification (synchronized release binaries)

Zero warnings · release workspace tests green including security_http 21/21 · handoff **46/46** · regression tests: scoped-supersession rejection + unscoped control, cross-kind supersession, capture terminal-state honesty. Note: full matrix (lifecycle/webaccept/lifecheck/v6) not re-run this round — unchanged read-path fixtures; handoff and full workspace suite cover the changed surfaces.

## Invariants held

- Read path 100% local, deterministic, zero-LLM; `provider_calls = 0` across brief, search, citations and value view.
- Restricted-content enforcement shares one eligibility/revocation/bi-temporal/ownership computation across brief, search and citations (regression-pinned by the fix-9 test). The value view deliberately deviates in one dimension: it uses visibility directly and keeps historical/superseded revisions auditable, because telemetry legitimately delivered while a revision was eligible must remain inspectable after supersession — current-eligibility enforcement for content, historical audit visibility for telemetry.
- Restricted material never leaks existence, titles, paths, text or metadata — verified post-restart in the handoff.
- Bearer keys never in URLs, bodies, authors, provenance, audit rows or spool receipts — recursive scan verified.
- Mutation authority restricted to owned projects; `public` never implicitly owned; cross-project supersession rejected (fix 1).
- Frozen M1/M2 fixtures and historical evaluations untouched; no `.onnx` or dataset files committed.
