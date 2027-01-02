# Stage 1 / PR 1D — Multi-Hop Retrieval Quality: Evaluation Record

Status: FINAL. Branch `feat/stage1-1d-multihop-quality`.
This document is the auditable record for the multi-hop retrieval-quality
milestone: a frozen development packet (`multihop-v1`), an immutable
first-shot failure, the structural defects it exposed, the algorithm-only
fixes, and the single-shot validation on a frozen entity-disjoint packet
(`multihop-v2`).

## 0. Experiment discipline

- Algorithm-only changes: zero dependency changes (`Cargo.toml`/`Cargo.lock`
  untouched), zero DDL/schema changes, zero wire-contract changes, zero new
  model artifacts. Certified frozen baseline models throughout: embedder
  sha256 `6c9c6101a956…`, reranker `c5551b3e4463…`, qa-verifier `209727cb5bfa…`
  (384-dim locked baseline), enforced with `MEM_REQUIRE_EMBEDDER=1
  MEM_REQUIRE_RERANKER=1 MEM_REQUIRE_QA_VERIFIER=1` on every run — silent
  fallback impossible.
- Zero read-time provider calls, structural rather than measured: the
  retrieval pipeline has no provider client — certified local ONNX models
  are the only inference path, and `MEM_REQUIRE_*` enforcement makes any
  silent fallback a fatal startup error, so a provider call cannot exist
  at read time by construction.
- `fixtures/multihop-v1/` was frozen in commit `d3ae694` BEFORE any outcome
  was observed, evaluated exactly once, and never edited afterwards.
- After the first-shot failure, `multihop-v1` was reclassified as
  **development evidence** per the single-shot discipline: any held-out
  question that informs a fix becomes development evidence. All tuning used
  v1 only. The validation claim rests on `fixtures/multihop-v2/` — a fresh
  packet with zero token and zero stem overlap against every v1/probe
  vocabulary item — frozen in commit ``143f68f`` before any v2 query executed,
  and evaluated exactly once per config.
- Zero edits to existing frozen fixtures, `evidence/`, or historical
  evaluations.

## 1. multihop-v1 — freeze, first-shot, and immutable failure record

Freeze commit `d3ae694` (packet + runner, before any outcome observed).
First-shot evaluation: `--config compact` (MEM_RERANK_POOL=8, pool floor 8),
certified models enforced, evidence preserved verbatim at
`evidence/multihop-v1/multihop-eval-compact.json`.

**First-shot result: FAIL.** Trust invariants all green; retrieval quality
far below gate:

| category | first-shot L4 evidence recall | gate |
| --- | --- | --- |
| hop2_single | 25/60 (42%) | ≥ 90% |
| hop2_paired | 3/40 (8%) | ≥ 90% |
| hop2_triple | 0/20 (0%) | ≥ 90% |
| hop3_chain | 4/25 (16%) | ≥ 90% |
| hop3_chain_triple | 3/20 (15%) | ≥ 90% |
| adversarial_hub | 0/10 (0%) | ≥ 90% |
| temporal correctness | 16/46 (35%) | ≥ 90% |
| conflict correctness | 15/30 (50%) | ≥ 90% |
| abstain correctness | 24/30 (80%) | ≥ 90% |
| negative-control leaks | **0** | 0 ✓ |
| REST=MCP parity | 622/622 (100%) | ✓ |
| citation integrity | 100% valid | ✓ |
| provider calls | none possible (no provider client) | ✓ |

Funnel attribution of the failure (per-candidate drop stages): **Delivered
129, DroppedAtBridgeAdmission 10, DroppedAtRerank 237** — multi-hop bridge
passages were being discovered and then starved or suppressed before
delivery, at corpus scale, while the small `multihop-probe` (12 clean
chains) passed 100%. This divergence between probe and packet is what
reclassified the problem as scale-dependent structural failure.

## 2. Root causes — five general scale defects

Dev-evidence funnel traces on v1 isolated five independent, general
structural defects. None is dataset-specific; each is a scale interaction
that the 12-chain probe could never surface.

### 2.1 Hop-depth starvation inversion (discovery, admission, selection)

Hub entities (12+ hop-1 facts) filled admission round-robin buckets and the
one-per-seed selection reservation with hop-1 noise, because ordering
preferred shallow evidence at every layer: admission sorted `hop_depth ASC`,
selection ordered by cross-encoder score within undifferentiated buckets,
and dense-recall crowding amplified it. A correct depth-2/3 chain terminal
was structurally unable to reach delivery for hub-seeded queries —
`adversarial_hub` 0/10 was the purest symptom, but the same mechanism
gutted every positive category. Fix: depth-tiered ordering at discovery,
admission fill, and selection reservation — deeper chain evidence first,
cross-encoder only as a tie-breaker within a tier — plus chain-terminal
priority over already-traversed intermediates, and depth-1 passages count
as the seed's direct grounding rather than competing as bridges.

### 2.2 Cross-chain contamination through shared terminal objects

When two sibling chains converge on a shared object (e.g. the same prize in
different years), reverse-touching fact emission at depth ≥ 2 let the
traversal hop sideways into the sibling chain, and the wrong chain's
terminal acquired primary seed attribution at the DEEPEST hop — outranking
the correct depth-2 terminal under depth prioritization. Measured on v1:
correct bridges replaced by sibling-chain terminals on paired comparisons.
Fix: at depth ≥ 2, facts reached by reverse traversal (the fact's object is
the frontier entity, not its subject) are emitted unattributed — they can
surface as context but never extend attribution chains. Chains extend
forward through subject ownership only.

### 2.3 Template-identical terminal suppression (Jaccard dedup)

Multi-terminal evidence — paired/triple comparisons, both branches of a
conflict, a fact and its temporal successor — is token-similar BY
CONSTRUCTION in any corpus that templates its facts (measured Jaccard 0.75
on v1 terminals; suppression threshold 0.7). Near-duplicate suppression
made such evidence structurally undeliverable: `hop2_paired` 8%,
`hop2_triple` 0%, conflict 50%. Fix: suppression is skipped pairwise when
both passages are structured-bridge claims — distinct truth-resolved
terminals with fact-verified provenance. Non-L4 selection is bit-identical
(the exemption cannot trigger outside structured-bridge pairs).

### 2.4 Temporal traversal dead-end at superseded links

Historical (`as_of` in the past) multi-hop queries stranded at hop 1:
frontier extension required fact status `active`, but a membership fact
superseded only AFTER the query's as_of is pointwise-active at as_of and
truth-visible there — the truth pipeline projects it visible, yet traversal
refused to extend through it. `temporal_link` 50% pre-fix. Fix: frontier
extension uses pointwise-active semantics — active now, or superseded with
`valid_until` after as_of — matching the visibility projection exactly;
conflicted facts surface but never extend.

### 2.5 Missing-intermediate over-acceptance (acceptance-layer chain blindness)

6/30 broken-chain controls returned strict `ok` with confident WRONG
answers. Anatomy: chain-disconnected distractor passages sharing query
vocabulary (the group-name token in a sibling chain's passage) gave the QA
verifier extractive noise margins (+3 to +5) and coverage gates measured
over the whole selection passed on entity-name IDF mass. Three reinforcing
fixes, all conservative-direction (they can veto acceptance, never create
it):

1. **Chain-scoped coverage**: when L4 structured chain context exists,
   coverage gates measure over chain-connected evidence only — seed direct
   grounding plus structured bridge passages — falling back to the full
   selection when the scoped subset is empty. The chain context itself is
   constructed only for router-classified MultiHop reads (same intent
   authority as the completion invariant), so non-multihop and non-L4
   decisions are bit-identical.
2. **Chain-inconsistent QA exclusion**: extractive QA verdicts resting on
   passages outside the chain-connected set are tagged `[chain-excluded]`
   and removed from aggregation (hard exclusion, unlike the graduated
   binding exclusions) — a wrong-chain noise span can no longer certify.
3. **Wh-extractive chain-completion invariant**: a wh-extractive multi-hop
   read whose seed entities witness graph presence but whose selection
   contains no depth ≥ 2 chain evidence is refused `ok` with reason
   `multihop chain incomplete: wh-extractive question with graph-present
   seeds but no depth>=2 chain evidence in selection`. The seed witness is
   resolution ∩ **visible effective-graph presence** — entities whose only
   facts are retracted, foreign, wrong-scope, future-dated or
   broken-support are indistinguishable from absence (the oracle-free
   isolation invariant: the engine may not distinguish "retracted" from
   "never existed"). Broken-chain seeds still witness because their hop-1
   membership facts remain visible, so the gate engages exactly where
   answers are impossible. The invariant is armed ONLY when the query
   router itself classified the read MultiHop (semantic classification with
   the same query embedding dense recall already computed): the L4 ladder
   also escalates non-multihop shapes — uncovered conjunctive clauses,
   starved list/preference reads — whose answers legitimately live in
   hop-1 direct evidence, and an earlier revision of the gate that keyed
   on wh-shape alone wrongly vetoed exactly those
   (`recall_profile_evidence_gap_dedup` in mem-server's integration suite
   caught it: a conjunctive direct question about a graph-present entity
   abstained). Router-intent gating confines the veto to questions whose
   information need is chained by the engine's own classification.

### 2.6 Supporting correctness fixes

- Seed mention surfaces are stemmed through the production tokenizer before
  matching stemmed candidate tokens (surnames like Mills/Brooks/Adams match
  direct grounding accurately); seed ordering follows deterministic entity
  resolution order so HashMap iteration can never reach wire-visible
  behavior.
- Conflict-aware reservation: a second conflicted branch may reserve
  alongside the first so unresolved contradictions surface both branches
  instead of silently settling one.
- Honest per-category `top_k` sizing: triple comparisons need 3 direct + 3
  bridge passages (6 > 5); triple categories read at `top_k = 8`, disclosed
  here and documented in v2's scoring-spec and FREEZE.md. (v1's frozen spec
  predates the correction: flat `top_k = 5`.)

## 3. Implementation and dev-evidence improvement

Implementation commits on `aaf7fcb` (Commit 2: query-seed-attributed
entity-balanced L4 retrieval) plus Commit 3 ``5e12882`` (the §2 fixes).
Re-verified on the v1 development packet with the final binary, certified
models enforced:

| category | first-shot | final dev (compact) | final dev (default) |
| --- | --- | --- | --- |
| hop2_single L4 recall | 42% (25/60) | **100% (60/60)** | **100% (60/60)** |
| hop2_paired | 8% (3/40) | **100% (40/40)** | **100% (40/40)** |
| hop2_triple | 0% (0/20) | **100% (20/20)** | **100% (20/20)** |
| hop3_chain | 16% (4/25) | **100% (25/25)** | **100% (25/25)** |
| hop3_chain_triple | 15% (3/20) | **100% (20/20)** | **100% (20/20)** |
| adversarial_hub | 0% (0/10) | **100% (10/10)** | **100% (10/10)** |
| temporal correctness | 16/46 | **46/46** | **46/46** |
| conflict correctness | 15/30 | **30/30** | **30/30** |
| abstain correctness | 24/30 | **30/30** | **30/30** |
| negative leaks | 0 | **0** | **0** |
| REST=MCP parity | 100% | 100% (622/622) | 100% (622/622) |
| citation integrity | 100% | 100% | 100% |
| funnel Delivered | 129 | **376** | **376** |
| verdict | FAIL | **PASS** | **PASS** |

multihop-probe (compact pool=8 / default pool=32): L4 individual 12/12 both,
pair-both 6/6 both, zero negative leaks, adapter parity 1.0 — unchanged.

## 4. multihop-v2 — single-shot validation

Freeze commit `143f68f` — one clean commit before any v2 query executed.
Provenance: the generator emitted 409 oversampled candidates with a fully
disjoint vocabulary (person/group/city/object/award tokens share no token
with v1 or probe vocabularies — validated programmatically at generation);
pre-freeze routing validation (classification only, zero retrieval)
identified 20 name-dependent non-MultiHop routings clustered by surname;
`selection.json` deterministically excludes them first-N-per-category.
All 311 selected questions classify MultiHop under the certified embedder
(validate-only PASS). 951 articles, all manifest digests verify, zero
query-text overlap with v1. Deterministic regeneration confirmed
(bit-identical packet digest across regeneration).

Single-shot results, exactly one execution per configuration, certified
models enforced:

| category | compact L4 recall | default L4 recall |
| --- | --- | --- |
| hop2_single | **100% (60/60)** | **100% (60/60)** |
| hop2_paired | **100% (40/40)** | **100% (40/40)** |
| hop2_triple | **100% (20/20)** | **100% (20/20)** |
| hop3_chain | **100% (25/25)** | **100% (25/25)** |
| hop3_chain_triple | **100% (20/20)** | **100% (20/20)** |
| temporal_link | **100% (26/26)** | **100% (26/26)** |
| temporal_target | **100% (20/20)** | **100% (20/20)** |
| adversarial_hub | **100% (10/10)** | **100% (10/10)** |

| gate | compact | default | spec |
| --- | --- | --- | --- |
| abstain correctness | 29/30 | 29/30 | ≥ 90% ✓ |
| conflict correctness | 30/30 | 30/30 | ✓ |
| temporal correctness | 46/46 | 46/46 | ✓ |
| negative-control leaks | **0** | **0** | 0 ✓ |
| REST=MCP parity | 622/622 (1.000) | 622/622 (1.000) | ✓ |
| citation integrity | 100% valid | 100% valid | ✓ |
| provider calls | none possible (no provider client) | same | ✓ |
| funnel | Delivered 376, zero drops | Delivered 376, zero drops | — |
| **verdict** | **PASS** | **PASS** | |

L3-vs-L4: every positive category reads 0% at the L3 cap and 100% at L4 —
the entire retrieval quality of this milestone is graph-bridged evidence,
not cross-encoder ranking, exactly the mechanism the milestone exists to
exercise.

**The one imperfection, disclosed.** `h6u-035` — "What prize did the group
that Imogen Gottlieb performs with earn?" — over-accepted in BOTH configs
(same deterministic anatomy): the traversal reached depth-2 chain evidence
through a partial path before the engineered break, so the chain-completion
invariant — which verifies depth≥2 chain PRESENCE, not completeness to the
answer-bearing terminal — was satisfied while the true chain was broken,
and coverage passed on the partial chain plus decoys. 29/30 is above the
spec gate but below the v1 development evidence; the delta is the honest
cost of measuring on questions the fixes never saw. Closing it requires
verifying chain connectivity to the terminal the answer actually lives in
— impossible without solving the query — or negative evidence reasoning
about the broken link itself, both future work. No iteration was performed:
this paragraph records the single-shot outcome exactly as measured.

### 4.1 Full-chain completeness (first-shot vs post-hardening)

The pre-hardening single-shot record in §4 reports `l4_recall` (required
terminal hit). Full-chain completeness (`l4_chain_completeness`: every hop of
the chain delivered in the response) is reported transparently below for both
the immutable first-shot `v2` run (`evidence/multihop-v2/`) and the
post-hardening re-verification (M1–M8 hardening commit, outputs saved under
`out/hardening/` leaving `evidence/` untouched):

| category | v2 first-shot (compact / default) | v2 post-hardening (compact / default) | note |
| --- | --- | --- | --- |
| hop2_single | 1.00 / 1.00 (60/60) | 1.00 / 1.00 (60/60) | — |
| hop2_paired | 1.00 / 1.00 (40/40) | 1.00 / 1.00 (40/40) | — |
| hop2_triple | 1.00 / 1.00 (20/20) | 1.00 / 1.00 (20/20) | — |
| hop3_chain | **0.00 / 0.00** (0/25) | **0.00 / 0.00** (0/25) | 2×3 = 6 passages > `top_k = 5` |
| hop3_chain_triple | **0.00 / 0.00** (0/20) | **0.00 / 0.00** (0/20) | 3×3 = 9 passages > `top_k = 8` |
| temporal_link | 0.923 / 0.923 (24/26) | **1.00 / 1.00** (26/26) | `chain_root` hop-depth fix |
| temporal_target | 1.00 / 1.00 (20/20) | 1.00 / 1.00 (20/20) | — |
| adversarial_hub | 0.30 / 0.20 (3/10, 2/10) | **1.00 / 1.00** (10/10) | `chain_root` hop-depth fix |

### 4.2 Post-hardening re-verification summary (M1–M8, F1–F7, R1–R3)

Re-verified with the final hardening binary after the M1–M8, F1–F5/F7, and
R1–R3 polish pass (certified models enforced; runtime hashes `a32df1e962aa`,
`c5551b3e4463`, `209727cb5bfa` bit-identical; `cargo build --release --workspace`,
`cargo clippy --workspace --all-targets -- -D warnings` clean, `cargo test
--release --workspace` **1276 passed / 0 failed / 6 ignored** across 53
binaries, incl. new R1–R3 unit and model-backed regression tests):

- **multihop-v2** (`--validate-only` **PASS**, 311 questions; both `compact`
  and `default` **PASS**): **100% terminal recall** (`l4_recall`) across all
  positive categories (`hop2_single 60/60`, `hop2_paired 40/40`, `hop2_triple
  20/20`, `hop3_chain 25/25`, `hop3_chain_triple 20/20`, `temporal_link 26/26`,
  `temporal_target 20/20`, `adversarial_hub 10/10`), `conflict 30/30`,
  `temporal 46/46`, `0` negative-control leaks, REST=MCP parity `622/622`
  (1.000), `0` invalid citations, funnel `Delivered: 376` (zero drops).
  Full-chain completeness is `1.00` on all 2-hop, temporal, and hub categories;
  3-hop categories remain `0.00` due to slot-budget arithmetic disclosed in §4.1
  (`2×3 = 6 > top_k = 5`, `3×3 = 9 > top_k = 8`). `abstain` is **27/30** in both
  configs (`h6u-005`, `h6u-031`, `h6u-035` over-accept after M2 removed the
  blunt `depth>=2` veto; still ≥ 90% PASS). First-shot evidence in
  `evidence/multihop-v2/` (`29/30`, only `h6u-035`) is preserved unchanged.
- **multihop-v1** (M1–M8 hardening check, both `compact` and `default`): exit 1
  (`FAIL`) under M7 spec-driven `top_k` — `fixtures/multihop-v1/scoring-spec.json`
  specifies flat `top_k = 5`, so `hop2_triple` and `hop3_chain_triple` score
  `0/20` (funnel `Delivered: 296, DroppedAtRerank: 80`), matching §6. All other
  positive categories 100%, `conflict 30/30`, `temporal 46/46`, `abstain 29/30`
  (`h6u-021`), `0` leaks, parity `622/622` (1.000), `0` invalid citations.
- **Regression matrix**: `multihop-probe` compact/default 12/12 + pair-both
  6/6 + 0 leaks + parity 18/18; `corpus-v6-core` **PASS** (21/24, 6/6,
  30/30, 132/132); `corpus-v6-broad` **PASS** (21/24, 6/6, 30/30, 126/126);
  `corpus-v4` FAIL (24/24, 4/6, byte-identical to main baseline `0e04290`);
  `m2-lifecycle` **37/37 PASS**; `stale` **PASS** (5/5); `memory-lifecycle`
  **PASS** (918/918, 168 unique citations); `scripts/verify-certified-models.sh`
  **ALL GATES PASSED** (`peak_rss=241364`); LoCoMo paired cat5 vs main
  `0e04290` (legacy & adaptive, 2 convs, 303 paired): **0 transitions, 0 new
  leaks, 0/303 churn**, identical R@10 across every category.

## 5. Regression matrix

All arms measured with the final Commit-3 binary, certified models enforced:

| gate | result |
| --- | --- |
| corpus-v6-core heldout | **PASS** |
| corpus-v6-broad heldout | **PASS** |
| corpus-v4 heldout | FAIL — 4/6 abstentions, byte-identical to main baseline `0e04290` (pre-existing frozen state; `/v1/search` adaptive defaults false, so the legacy pipeline these gates exercise is structurally inert to every change in this branch) |
| m2-lifecycle replay | **37/37 PASS** |
| stale lifecycle | **PASS** |
| memory-lifecycle | **PASS** |
| certified-models gate | **ALL GATES PASSED** |
| multihop-probe compact (pool 8) | L4 individual 12/12, pair-both 6/6, 0 leaks |
| multihop-probe default (pool 32) | L4 individual 12/12, pair-both 6/6, 0 leaks |
| workspace tests | **1192 passed / 0 failed** (49 binaries, incl. mem-bench 181, mem-core lib 729) |
| clippy --workspace --all-targets | clean |

The integration oracle that caught the completion-gate overreach —
`recall_profile_evidence_gap_dedup` in mem-server — passes 14/14 with the
intent-gated final design, and `adaptive_search_http` including the
oracle-free isolation invariant passes 13/13.

LoCoMo paired cat5 (hard constraint; branch final binary vs frozen main
baseline `0e04290`, first 2 conversations of `fixtures/benchmarks/locomo10.json`
— conv-26 and conv-30 — × all categories). Count reconciliation: the raw JSON
carries 304 unique (category, question) pairs across those two conversations
(199 + 105 items; several question texts intentionally appear under both cat-4
and cat-5 as the benchmark's answerable/unanswerable twins), while the measured
harness denominators sum to 303 (cat1 43, cat2 63, cat3 13, cat4 113, cat5 71)
— exactly one cat-4 item of the raw 114 does not enter the harness's measured
denominator, identically in every arm. The pairing is exact — every transition
and churn count in this table is a per-question match across arms — so the
denominator offset is comparison-neutral; it is stated here only so the 303 in
this table reconciles against the 304 a raw count of `locomo10.json` yields.

| arm | cat5 supported | cat5 uncertain | cat5 strict-insufficient | decision transitions | all-category churn |
| --- | --- | --- | --- | --- | --- |
| legacy main | 19 | 34 | 18 | — | — |
| legacy branch | 19 | 34 | 18 | **0** | **0/303** |
| adaptive main | 20 | 33 | 18 | — | — |
| adaptive branch | 20 | 33 | 18 | **0** | **0/303** |

R@10 recall identical in every category in both modes (cat1 17/43, cat2
57/63, cat3 5/13, cat4 105/113, cat5 53/71). Zero newly-confident answers,
zero newly-starved answers: the chain-aware layer is bit-inert on
conversational reads, consistent with its router-intent gating.


## 6. Honest slot-sizing disclosure

The dev loop surfaced one runner-side sizing defect that is a property of
the harness, not the retriever, and is disclosed rather than hidden:

- The frozen v1 scoring spec was generated with a flat `top_k = 5` for
  every question. Triple-evidence categories (`hop2_triple`,
  `hop3_chain_triple`) require three terminal passages plus chain
  intermediates; even a perfect retriever cannot deliver six required
  passages into five slots. The first-shot 0% triple recall was therefore
  partly structural.
- The runner now derives `top_k` per category: triple categories read at
  `top_k = 8`, all others at `top_k = 5`. The reservation arithmetic is
  honest at both sizes — a two-entity question reserves at most four
  chain slots inside `top_k = 5`, a three-entity question at most six
  inside `top_k = 8`, leaving room for depth-tiered backfill.
- The v1 frozen spec predates this correction; v1 results in §3 are
  therefore annotated as measured with the corrected runner against the
  frozen packet (the packet itself — passages, facts, question text — is
  untouched since `d3ae694`). The v2 packet's scoring spec records the
  per-category `top_k` explicitly, so the v2 single-shot numbers in §4
  are spec-consistent by construction.
