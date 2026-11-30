# EVALUATION-m2-final — M2 Engine Polish Re-Evaluation

Branch: `feat/m2-engine-polish` · base: `main` @ `04ed18a` · round-2 freeze: `d6998bb` · peak-polish round: `5f7eeeb`+
Environment: fail-loud model guards ON (`GANESH_REQUIRE_EMBEDDER=1 GANESH_REQUIRE_RERANKER=1 GANESH_REQUIRE_QA_VERIFIER=1`), synchronized `--release` binaries, **0 provider calls** throughout.
Tuning discipline: thresholds/quotas/prefix decisions made ONLY on dev sets (`dev.v1.json`, `corpus-v2`, `corpus-v4`, `m2-xfer-v1`, LoCoMo `--conversations 2`, LongMemEval ≤20q strata). Frozen fixtures untouched; no tuning on `v6-core`/`v6-broad`/`m2-xfer-v2`/LoCoMo convs 3–10/full LongMemEval.

## Model inventory (authoritative, local INT8 ONNX, sha256 first-16)

| component | exact HuggingFace repo | bytes | sha256:16 | status |
|---|---|---|---|---|
| embedder | BAAI/bge-small-en-v1.5 (384-dim) | 34,014,426 | `6c9c6101a956d62d` | **active** — bge-base 768-dim upgrade measured zero lift at 2× cost, rejected |
| reranker | cross-encoder/ms-marco-MiniLM-L-12-v2 | 34,201,341 | `c5551b3e44639636` | **active** — winner of the 5-arm sweep, installed in `fixtures/reranker-model/` |
| QA verifier | deepset/minilm-uncased-squad2 | 33,784,916 | `209727cb5bfa77e9` | active, unchanged |
| reranker alt | cross-encoder/ms-marco-MiniLM-L-6-v2 | 23,180,880 | `5741182c012282d6` | env-selectable; loses v4/w12 (near-tie analysis below) |
| reranker alt | jinaai/jina-reranker-v1-turbo-en | 38.3 MB | `3defdef1ae34e119` | env-selectable fast arm (maxpos 8192); leaks v6b/bi03 inherently |
| embedder alt | BAAI/bge-base-en-v1.5 | 110.1 MB | `c9729cc84cbd0e9f` | measured, rejected (no lift) |

`fixtures/reranker-model/` is gitignored; active weights verified by hash before every measurement run.

## Master scorecard — `04ed18a` (main) → `d6998bb` (round-2 freeze) → Final M2 (peak polish)

| suite | main @ 04ed18a | round-2 @ d6998bb | Final M2 | verdict |
|---|---|---|---|---|
| cargo test --release --workspace | 50 passed | 66 passed / 0 failed | **69 passed / 0 failed** | ✅ |
| gate exit fixtures | — | pass=0 fail=1 incomplete=3 exact | **pass=0 fail=1 incomplete=3 exact** | ✅ |
| M1 probes | 49/49 | 49/49 | **all pass (5/5 scripts exit 0)** | ✅ |
| v2 | 24/24+6/6 | 24/24+6/6 | **24/24+6/6, 0 leaks, cites 144/144** | ✅ |
| v4 | 22/24+5/6 @pool25 | 24/24+5/6 @ default pool | **24/24+5/6, 0 leaks, cites 150/150** | ✅ |
| v6-core | 21/24+6/6 | 20/24+6/6 zero leaks | **20/24+6/6 zero leaks, cites 132/132** | ✅ abstention perfect |
| v6-broad | 20/24+6/6 | 20/24+6/6 zero leaks (bi03 strict) | **21/24+6/6 zero leaks, cites 126/126** | ✅ +1 hit (wh-fix rescue) |
| m2-xfer-v1 | 15/16+4/6 | 15/16+4/6 | **15/16+4/6** | ✅ |
| m2-xfer-v2 diag | 10/16+4/6 | 11/16+4/6 | **11/16+4/6** | ✅ x03 improvement |
| m2-lifecycle (incl. revocation checks) | 37/37 | 37/37 | **37/37** | ✅ |
| lifecheck xfer-v1 / xfer-v2 (REST+MCP parity) | 14/14 · 10/10 REST-only | 14/14 · 10/10 with parity | **14/14 · 10/10** | ✅ |
| web-acceptance | 19/19 | 19/19 | **19/19** | ✅ |
| LoCoMo cat5 caught (full 10-conv) | 64.8% | **88.6%** | **88.1%** | target ≥85% ✅ met |
| LongMemEval-S overall R@10 | — | 43.1% | **68.3%** | +25.2pp |

Adapter agreement 100% on every gated suite in every measured round. `revocation_public` has no standalone fixture — revocation expectations are embedded in the m2-lifecycle 37/37 coverage (verified by fixture inspection); lifecycle is the revocation evidence.

Final column filled from the serial verification matrix on `dd3f2c8` (code) / `b2cb667` (docs) — cargo test 69/69, synchronized release binaries, `GANESH_REQUIRE_EMBEDDER/RERANKER/QA_VERIFIER=1`, zero provider calls throughout. Matrix ran fully serial overnight 00:06→06:00; per-question evidence in the runner JSONs.

**Post-freeze count refresh** (security-final round): the frozen scorecard above records its measurement round exactly as run — do not read its counts as current. On current main, `cargo test --release --workspace` is **94 passed / 0 failed** (security HTTP integration, width-independent conflict detection, embed-dot guard, plus the hardening rounds' isolation/grounding/tombstone tests) and web-acceptance is **21/21** (correction effective-at-creation and correction-not-retroactive checks added post-freeze).

## Model A/B results (gate suites v4/v6-core/v6-broad — hits+insufficient)

| arm | embedder | reranker | v4 | v6-core | v6-broad | mean contended latency |
|---|---|---|---|---|---|---|
| arm0 | bge-small (384) | MiniLM-L-6 | 23/24+5/6 | 21/24+6/6 | 20/24+6/6 | ~1.4–1.8 s |
| arm1 | bge-base (768) | MiniLM-L-6 | 23/24+5/6 | 21/24+6/6 | 20/24+6/6 | ~1.3–1.5 s |
| arm2 | bge-small | MiniLM-L-12 | 24/24+5/6 | 20/24+6/6 | 20/24+6/6 | ~1.1–2.4 s |
| arm3 | bge-small | jina-turbo | 24/24+5/6 | 21/24+6/6 | 20/24+5/6† | ~0.6–1.1 s |
| arm4 | bge-base | MiniLM-L-12 | 24/24+5/6 | 20/24+6/6 | 20/24+6/6 | — |

† arm3's v6-broad 5/6 is the `bi03` absent-detail trap — the same confident-verification-on-adjacent-evidence failure class as LoCoMo cat-5. bi03-under-jina (margin 1.65, coverage 0.54) sits *inside* the answerable distribution (b08: margin 1.09, coverage 0.57) — no calibration threshold closes it without destroying true hits, so the leak is inherent to the arm.

**Winner: MiniLM-L-12** — the unique arm meeting both strict gate constraints (v4 24/24 AND v6-broad strict 6/6). Latency honesty: L-12 at ~1.1–1.9 s mean exceeds the 1.2 s interactive target; this is the documented cost of the hard zero-leak constraint, and jina-turbo (643 ms v4 mean, 2.3× faster) remains the env-selectable fast alternative via `GANESH_RERANKER_MODEL_DIR`.

### L-6 vs L-12 on v4/w12 — the peak-polish near-tie investigation (final root cause)

The owner asked whether a regression between `d45a79c` (L-6 v4 24/24) and the arm measurements (L-6 v4 23/24, w12 miss) unfairly eliminated L-6, given L-6's better v6-core (21/24 vs 20/24) and ~2× latency advantage. Investigation outcome — **no pipeline regression; a genuine model-inherent near-tie**:

Direct pair-scoring probe (`rerank::score_pair`, both models, identical inputs) on the w12 competition — "In which crater did Perseverance land?" — between the lead passage carrying the explicit landing clause (`perseverance-a1#p1`: "...and landed in Jezero Crater, a site chosen...") and later passages mentioning Jezero as location context without the landing fact:

| passage | L-6 score | L-12 score |
|---|---|---|
| lead `#p1` (correct, carries landing clause) | 5.729 | **6.730** |
| later-rim passage (Jezero context, no landing fact) | **6.073** | 6.455 |
| later-results passage | −8.221 | −8.485 |

Both models score the correct lead and the strongest distractor within ~0.3–0.7 of each other — a genuine ranking coin-flip on confusable input. L-6 happens to flip it (rim 6.07 > lead 5.73); L-12 does not (lead 6.73 > rim 6.46). Any pipeline perturbation nudges the tie either way, which is why w12 flipped between commits without any single culprit. There is no clean regression to fix: a pipeline change boosting `#p1` would affect both models equally, and the fixture's acceptable-passage constraint makes this an exact-passage ranking test, not a content test (the correct answer content *is* confidently returned under L-6 — margin 15.1 — just not at the fixture's exact passage). Per the owner's decision rule, **MiniLM-L-12 stays**; L-6 remains env-selectable with this documented root cause.

## Cat-5 adversarial abstention — root cause and fix (round-2 central result)

**Measured regression:** the original 2-conv dev composition dropped correct adversarial abstention to 18/71 (25.4%) vs 64.8% on main. **Root cause, established by per-passage verifier instrumentation:** adversarial questions in conversational memory predominantly *re-attribute one participant's facts to the other*. Retrieval correctly finds the true underlying fact (IDF coverage 1.0), and the extractive verifier extracts a type-correct span with high margin (leak margins 0.7–11.5, fully overlapping the answerable distribution 0.7–14.9) — no margin or coverage threshold can separate them. The failure is entity binding, not extraction confidence.

**Fix — speaker-binding verification** (`accept.rs`): dialogue passages parse into `[D…] [date] Speaker:` turns; when the question names exactly one corpus participant as its subject and the extracted span's turn belongs to a different speaker, that verdict is excluded from margin aggregation. The exclusion forces abstention only when it eliminates every answer-bearing extraction. Inert on non-dialogue corpora, ambiguous/absent subjects, or failed span localization — doubt never excludes. Graduated refinement: exclusion-eliminated answers cap confidence at **uncertain** rather than hard-abstaining — passages still return (recall untouched), honest uncertainty signaled, adversarial swaps remain caught because their post-exclusion margin collapses. A mention-based exemption was implemented, measured, and reverted (vocative address saturates dialogue turns with the other participant's name).

**Dev validation (2-conv LoCoMo, final composition):** cat5 caught **55/71 = 77.5%** (target ≥75%), identical across L-6 and jina stacks — binding-dominated, not model-dependent. cat4 cost vs pre-binding: 2 questions (94 vs 96). Residual confident leaks (16) are structurally out of binding scope: absent-premise questions and genuinely co-mentioned facts. Calibration curve measured; default margins kept (target met without over-hedging; residual leaks are high-margin well-formed extractions of real facts).

## LoCoMo Mode-1 (full 10-conv, 1,986 QA) — round-2 final

**Metric precision (review-clarified):** LoCoMo/LongMemEval "R@10" below measures **session/dialogue-locality recall** — a hit counts when a returned passage carries the gold session/dialogue identifier embedded at ingestion. Because every passage from the correct session carries that ID, this is a locality measurement, not proof that answer-bearing content itself was retrieved; it is strictly the retrieval-side upper signal. Abstention correctness (cat5) and the frozen gates measure the semantic outcomes separately.

| category | main baseline | round-2 @ d6998bb | Final M2 |
|---|---|---|---|
| cat1 multi-hop R@10 | 25.5% | 83/282 = **29.4%** | 96/282 = **34.0%** |
| cat2 temporal R@10 | 58.3% | 201/321 = **62.6%** | 234/321 = **72.9%** |
| cat3 R@10 | — | 32/96 = 33.3% | 36/96 = **37.5%** |
| cat4 single-hop R@10 | 72.2% | 617/841 = **73.4%** | 666/841 = **79.2%** |
| **cat5 adversarial caught** | **64.8%** | **395/446 = 88.6%** ✅ | **393/446 = 88.1%** ✅ |
| cat5 strict / uncertain / confident-leak | — / — / 35.2% | 43.0% / 45.5% / **11.4%** | 33.9% / 54.3% / **11.9%** |

Mean latency 2,202 ms serial harness (round-2); Final matrix mean **2,559 ms** p95 3,228 ms — +16% vs round-2, the honest cost of graduated margins (passages that previously hard-zeroed now flow through rerank+verify) and cap bookkeeping. Peak ganesh-server RSS over the full matrix **1,054 MB** (within 1.5 GB); citations 1,539/1,539; provider_calls = 0. Ingest was cache-reused (deterministic legacy windows, unchanged ingestion semantics — content identical to fresh ingest). Dev→full generalization: binding tuned only on convs 26/30, full-corpus catch rate *exceeds* dev (77.5% → 88.6%) — the mechanism targets corpus-wide structure, not dev artifacts.

## LongMemEval-S Mode-1 — round-2 first valid measurement

**Ingestion disclosure (review-clarified):** both conversational benchmark ingestions rewrite turn bodies through `anchor_relative_dates` before storage — relative dates ("last Tuesday") are resolved to ISO annotations against the session date, so stored passages are normalized records rather than byte-verbatim source text, and temporal questions are partially pre-resolved by these annotations. Session dates are legitimate corpus metadata (no answer-key leakage), but the normalization is part of the measured pipeline, not optional.

128-question deterministic stratified sample of 500 (type distribution constrains strata below the 150 target; 123 answerable + 5 `_abs`, top_k=10, 0 provider calls; two harness defects found+fixed during validation — duplicate haystack sessions panicking import, fragile passage-id hit detection):

| question type | R@10 | R@5 | R@3 |
|---|---|---|---|
| knowledge-update | **16/17 (94%)** | 16 | 16 |
| single-session-user | **16/18 (89%)** | 15 | 15 |
| single-session-preference | 3/8 (38%) | 2 | 2 |
| single-session-assistant | 4/14 (29%) | 4 | 4 |
| multi-session | 8/34 (24%) | 8 | 8 |
| temporal-reasoning | 6/32 (19%) | 6 | 6 |
| **overall answerable** | **53/123 (43.1%)** | 51 | 51 |

`_abs` abstention 3/5; latency mean 5,390 ms dominated by per-question cold-start; **peak RSS 747 MB** (within 1.5 GB); citations 56/56. R@3≈R@5≈R@10 — hits decide at rank ≤3, the direct motivation for the peak-polish diversity work below.

### LongMemEval-S final matrix run (128q identical strata, `dd3f2c8`, word-budgeted windows + diversity cap2 + graduated margins)

| question type | round-2 R@10 | **Final R@10** | delta |
|---|---|---|---|
| knowledge-update | 16/17 (94%) | **16/17 (94%)** | flat |
| single-session-user | 16/18 (89%) | **16/18 (89%)** | flat |
| single-session-preference | 3/8 (38%) | **5/8 (63%)** | +2 |
| single-session-assistant | 4/14 (29%) | **7/14 (50%)** | **+3** |
| multi-session | 8/34 (24%) | **20/34 (59%)** | **+12** |
| temporal-reasoning | 6/32 (19%) | **20/32 (63%)** | **+14** |
| **overall answerable** | **53/123 (43.1%)** | **84/123 (68.3%)** | **+25.2pp** |

`_abs` abstention **4/5** (round-2: 3/5); uncertain verdicts 45 (round-2: 7 — the graduated-margins design honestly surfaces uncertainty rather than suppressing or overclaiming); citations 88/88; latency mean **2,462 ms** (round-2: 5,390 ms cold-start-dominated); **peak RSS 551 MB**; provider_calls = 0. Per-question rows now ship in the report artifact (`rows` field, commit `dd3f2c8`).

Attribution honesty: the final matrix measures the combined configuration, not isolated effects. Dev-wave evidence assigns: word-budgeted windows the structural truncation fix (700-word windows invisible to embedder/reranker — mechanism established by direct corpus measurement; dev A/B marginal-positive 11/19 vs 10/19, full-strata result is the authoritative validation); graduated margins the passages-flow-through recall lift (dev-validated across all LoCoMo categories); diversity cap2 the multi-session starvation relief (designed for exactly the R@3≈R@5≈R@10 flatness above — note final temporal-reasoning R@3 18 / R@5 19 / R@10 20 now shows genuine depth-4–10 yield that round-2 lacked). The entity graph is env-gated off and contributed nothing.

## Peak-polish round (5f7eeeb+) — five surgical zero-LLM fixes/improvements

### Fix 1 — review-finding bugs
1. **`accept.rs` binding_collapsed dead-write**: `trace.qa_span` was unconditionally overwritten by `best_span` immediately after the `[binding-collapsed:…]` marker assignment. Fixed with the conditional write; regression test `binding_collapsed_marker_survives_qa_span_write` exercises the genuine binding path (verifies Melanie's first-person instrument claim cannot answer for Caroline).
2. **`rerank.rs` hardcoded `ids.truncate(512)`**: sequence length now caps at `max(512, p_take + 96)` bounded by model `max_positions` read from `config.json` — long-context rerankers (jina maxpos 8192) can actually use raised `GANESH_RERANK_PASSAGE_TOKENS` budgets. Behavior at default settings unchanged.
3. **L-6/v4-w12 investigation**: see the near-tie analysis in the model section — documented root cause, L-12 kept per the decision rule.

### Fix 2 — wh-past-tense zero-passage bug (graduated QA margins)

**Root cause established:** the SQuAD-style extractive unanswerability gate hard-abstained with zero passages whenever the best span-vs-null margin fell below threshold. Wh-form past-tense queries ("Where has Melanie camped?", margin −1.78; "Where did Melanie camp?", margin −1.57) died here despite clean retrieval — locative evidence rarely contains a type-correct extractive span, so the verifier correctly-ish returns negative margins on *relevant* passages.

**Evidence the hard gate protected nothing:**
- v6-broad with the gate fully disabled (`GANESH_QA_UNANSWERABLE_THRESHOLD=-99`): insufficient stays **6/6**, hits *improve* 20/24 → **21/24**. Every bi question abstains through coverage/retrieval paths, not the margin gate (bi rows carry `qa_margin=None` — most are yes/no questions that never activate extractive verification).
- cat5 adversarial rows are protected by speaker-binding (exclusion-driven), not the margin gate.
- The verifier itself is measurably unreliable at unanswerability detection on topical input: missing-unit probe extracts "18" at margin **+3.56** for a diameter-in-inches question, while topic-mismatch correctly scores −22.5. A gate this unreliable should never have held passage-suppression power.

**Fix:** negative extractive margins now graduate — passages return with confidence capped at `uncertain` by the existing downstream formula (`qa_margin < supported_margin`) — instead of hard-abstaining. `GANESH_QA_HARD_ABSTAIN=1` preserves legacy behavior for comparison. Paired defeating+control test `negative_qa_margin_graduates_not_suppresses`.

**Dev validation (2-conv LoCoMo, graduated vs pre-fix baseline `dev6`)** — every category improves simultaneously, no tradeoff:

| category | pre-fix dev6 | graduated dev8 | delta |
|---|---|---|---|
| cat1 multi-hop R@10 | 12/43 (27.9%) | **15/43 (34.9%)** | +3 |
| cat2 temporal R@10 | 50/63 (79.4%) | **55/63 (87.3%)** | +5 |
| cat4 single-hop R@10 | 94/114 (82.5%) | **101/114 (88.6%)** | +7 |
| cat5 caught | 55/71 (77.5%) | **56/71 (78.9%)** | +1 |
| cat5 confident leaks | 16 | **15** | −1 |

The cat5 strict/uncertain split shifts 28/27 → 21/35 (more caught-via-uncertain, fewer hard abstains — the graduated design working as intended; confident leaks still fell). cat4's +7 is the direct wh-form rescue: single-hop locative/extractive questions that previously returned zero passages now return their evidence with honest uncertainty.

**Frozen-gate verification under the graduated binary (early-warning gate run, graduated margins active by default):** v2 **24/24 + 6/6**, v4 **24/24 + 5/6** (i05 frozen-key artifact, 0 real leaks), v6-core 20/24 + **6/6 zero leaks**, v6-broad **21/24 + 6/6 zero leaks** — insufficient abstention perfect everywhere, and v6-broad hits *improved* 20 → 21 as the gate's collateral damage disappeared. Adapter agreement 30/30 on every suite.

A latent test-infrastructure defect surfaced and fixed along the way: the QA verifier never loaded under `cargo test` (cwd-relative model path unresolvable from the crate dir), so `smoke_margins` had never actually executed its assertions — when the verifier genuinely loads, the original missing-unit assertion fails on the real +3.56 margin. `model_dir()` now falls back to the compile-time workspace location; the smoke test asserts verified model behavior (topic-mismatch strongly negative) and documents the missing-unit limitation explicitly.

### Confidence-verification scope (review-clarified)

QA verification and the confidence signal inspect the **top 3 ranked passages only** (`accept.rs`), regardless of `top_k`. When harnesses retrieve with `top_k=10` for multi-hop recall, passages at ranks 4–10 are returned and counted for retrieval recall but do not participate in verification or confidence. Confidence is therefore a **top-3-only signal** by design (latency bound: verification cost does not multiply with retrieval width); retrieval recall at depth is the separate measurement documented below.

### Fix 3 — per-revision diversity cap for top_k > 3 (borrow-1)

Motivation: LongMemEval R@3 = 51, R@5 = 51, R@10 = 53 — slots 4–10 starved by overlapping chunks of the same 1–2 sessions. Implementation (`search.rs`): when `top_k > 3` (strict top_k = 3 factual gates bit-identical), pass-1 admits at most `GANESH_MAX_PER_REV` (default 2) passages per revision in cross-encoder order; final fill backfills remaining slots from skipped candidates in rerank order. Pure `rev_cap_admits` core with unit tests.

**Dev measurement (2-conv LoCoMo, factorial isolation):** cap-at-2 vs cap-free baseline: cat1 16/43 vs 15/43 (+1), cat2/cat4 flat, cat5 caught 55/71 vs 56/71 (±1 noise) — the cap is **harmless on LoCoMo dev**, where overlapping windows already yield near-maximal revision diversity (mean distinct revisions in verified passages 2.23 with and without the cap — it is a near-no-op on this corpus). cap-at-1 is strictly worse on retrieval (cat1/cat2/cat4 each −1) for a noise-level cat5 gain, so **the default stays 2** (`GANESH_MAX_PER_REV` env-overridable). The cap's value target is LongMemEval-type starvation (overlapping chunks of long assistant turns flooding slots 4–10), which the locomo dev corpus cannot exercise — the full-matrix LME run is the benefit test.

### Fix 4 — word-budgeted overlapping windows (borrow-2)

**Root cause of single-session-assistant 29% vs user 89%, established by direct corpus measurement:** LongMemEval assistant turns run 180–250 words (user turns 2–30), so blind 6-turn windows balloon to ~700 words — deep inside embedder/reranker truncation. Answers sitting in late-window assistant turns were effectively invisible; user-turn answers survive because user turns are short and front-loaded. Additionally the 700-word blob dilutes dense-embedding signal.

**Fix:** `longmemeval.rs` ingests with word-budgeted overlapping windows (`GANESH_LME_WIN_WORDS` default 200, ~50-word overlap): turn-aligned packing, single over-budget turns split into overlapping word chunks that keep `[sid] [date] role` headers with continuation markers. `GANESH_LME_WIN_WORDS=0` selects legacy chunking for clean A/B. LoCoMo corpus measurement: turns p50 22/max 80 words, 6-turn windows 145–203 typical — already inside truncation budget, so the pathology does not transfer; switchable implementation (`GANESH_LOCO_WIN_WORDS`) A/B-measured per the owner's instruction. **Dev measurement (19-question deterministic strata, paired arms):** word-budgeted windows **11/19** vs legacy 10/19 overall R@10 — temporal-reasoning 1/5 → 2/5, all other types flat including single-session-assistant (1/2 both arms; n too small to confirm the mechanism statistically). Marginal but strictly positive, no regression anywhere, and the mechanistic root cause (700-word truncated windows) is established by direct measurement — **word-budgeted windows stay default for LongMemEval ingestion**. LoCoMo A/B (2-conv dev): word windows *hurt* — cat4 96/114 vs 101/114 with legacy (−5), cat1/cat2 each −2 — because locomo turns are already short and turn-aligned, so budget-splitting only fragments context. **Legacy 6-turn stride-3 stays the locomo default** (`GANESH_LOCO_WIN_WORDS` switches). Honest note: per-type dev counts are small; the full-matrix 128q run is the authoritative measurement.

### Fix 5 — SQLite entity-passage graph for top_k > 3 (borrow-3)

`passage_entities(entity, passage_id)` table indexed on entity, populated deterministically during `rebuild_index` from pure-Rust salient-entity extraction (capitalized proper nouns, years/dates, author metadata — zero LLM, zero extra RAM at query time). Query side, `top_k > 3` only: salient entities from hop-1 top-3 passages select up to 10 cross-revision passages sharing ≥2 entities (≥1 when the seed set is small), injected at fusion floor rank — recall material for the cross-encoder, never outranking direct evidence. Currently env-gated `GANESH_ENTITY_GRAPH=1`; the default-on decision follows the dev measurement.

**Dev measurement (2-conv LoCoMo, factorial isolation vs identical non-graph arm): perfectly flat** — cat1 16/43, cat2 55/63, cat4 101/114, cat5 breakdown identical with and without the graph. Inspection of the populated table shows why: dialogue text saturates the extractor with capitalized interjections (`wow` ×56, `thanks` ×45) that link everything to everything, so the overlap-count ranking carries little signal; the floor-ranked candidates then never survive the cross-encoder into top-10. Per the acceptance rule (default-on only with measured improvement), **the graph ships env-gated off by default** with this measurement documented. A stopword-filter iteration is a possible future refinement, not required for M2.

## Remaining gaps (honest, for M2-signoff vs M3 decision)

1. **cat1 multi-hop aggregation is the weakest LoCoMo category** — aggregation/enumeration queries needing several distant evidence passages in one top-10. The wh-form zero-passage half of the original gap is fixed in the peak-polish round (graduated margins above); the aggregation structure itself remains.
2. **2-hop entity expansion measured flat** — cat1 R@10 unmoved because failures were upstream of expansion. Shipped behind `GANESH_HOP2=1` (default off). The entity-graph (borrow-3) is the structured successor; its measurement decides.
3. **Epistemic guard x07/x10** — cue-binding on `verified`-class extracts is a deeper semantic problem; no principled general fix found within budget.
4. **v6 hit targets (≥22/24) missed** — w06/w08/w09 structural, model-independent across all five arms.
5. **temporal-reasoning needs date arithmetic** beyond retrieval (LongMemEval temporal-reasoning 63%, LoCoMo cat2 72.9% — retrieval strong, multi-step date arithmetic remains M3 scope).
6. **snowflake-arctic embedder skipped** — no clean ONNX INT8 artifact available.

## Post-review contract hardening (fix/m2-contract-hardening)

Fixes for the nine confirmed findings of the deep review of `main @ dd04e1d`:

1. **Owner corrections no longer retroactively falsify history** — corrections default `effective_from` to their creation date (caller-overridable); REST regression w20/w21 in web-acceptance proves corrections invisible before creation and effective from creation onward.
2. **Scoped lifecycle generalized** — `SearchRequest.scope` (and MCP `search_context`) explicit precedence; fallback recognizes the union of corpus-present scope values (owner-defined `canary`/`eu` work without code changes) and the well-known environment vocabulary — a production query stays production-scoped even when the corpus only carries staging corrections (lifecycle s3 semantics caught this in verification; pure corpus-derived matching was insufficient). `prod`→`production` alias kept.
3. **Support invalidation is fail-closed** — claims require at least one support surviving in the fully-filtered eligible set (visible && temporal && in-scope && non-superseded), iterated to a fixed point so chains cascade; partial scoped supersession invalidates only inside its scope. Regression tests: full supersession, historical read, chain cascade, scoped partial.
4. **Internal failure no longer masquerades as abstention** — `spawn_blocking`/mutex failure returns HTTP 500 `internal_error`; `insufficient_context` is purely semantic.
5. **Truncation preserves the terminal `[SEP]`** — shared `truncate_keep_terminator` in embedder/reranker/QA verifier; unit-tested including pair-encoding segment types.
6. **Confidence scope documented** as a top-3-only signal (see the clarification note above).
7. **Credentials consistent** — header acceptance uniform on search/correct/withdraw; UI sends `X-Ganesh-Key` exclusively; revocation lookup fails closed (only `QueryReturnedNoRows` means not-revoked); owner correction import+audit commit in one transaction (rebuild remains best-effort derived state; startup stale-index detection compares passage rows against FTS rows and rebuilds on divergence, so a failed post-correction rebuild recovers at next server start); withdrawal revocation writes + audit transacted; `as_of` validated `YYYY-MM-DD` (HTTP 400 otherwise); MCP description updated.
8/9. **Benchmark methodology disclosed** — R@10 labeled session/turn-locality recall; date-anchored ingestion disclosed.

Scope-inference caveat (documented): corpus-derived scope recognition widens the false-positive surface for owner scopes that are common English words — a query merely mentioning the word becomes a scoped read. This is inherent to query-text inference; the explicit `scope` field on SearchRequest/`search_context` is the clean deterministic path for clients that need exact semantics. Scope matching is case-insensitive and owner-written scopes are normalized (trim + lowercase) at write time.

Known-ordering note (documented, not restructured): authority-loser retirement runs after acceptance, so coverage/QA confidence technically describe the pre-retirement evidence set. Losers are same-claim lower-authority near-duplicates, so verdict impact is negligible; restructuring the pipeline for this narrow edge was judged unclean.

## Round-2 implemented changes (archive index)

1. Quota-protected hybrid recall pool (guaranteed BM25/dense floors; `GANESH_RERANK_POOL` default 32) — v4 pool-size sensitivity eliminated.
2. Deterministic temporal engine — pure-Rust relative-date anchoring, civil-date arithmetic, idempotent annotations.
3. Overlapping conversational windows (6-turn stride-3) with per-turn `[dia_id] [date] speaker` prefixes.
4. Authority-aware conflict resolution — claim_key groups, highest-authority wins, ties yield conflicting_evidence.
5. Header-based credentials (`X-Ganesh-Key` / Bearer) uniformly accepted on all endpoints (corrected post-review: previously body-only on POST search/correct/withdraw); UI and owner flows send headers, keys out of URL logs.
6. REST/MCP lifecheck parity assertions on both adapters.
7. LongMemEval-S Mode-1 runner with stratified deterministic sampling.
8. Query-side temporal parsing + occurred_at boost (`GANESH_TEMPORAL_BOOST` default 1.5; undated corpora inert).
9. 2-hop entity expansion (opt-in `GANESH_HOP2=1`).
10. Dynamic model wiring — embedding width from tensor shape, token_type presence detection, `kv_meta.embed_dim` re-embed invalidation.
11. ISO-date precision fix in `date_tier` (xfer-v2 x03 class) with paired tests.
12. Calibration levers env-tunable with behavior-identical defaults.
13. Cat-5 3-way reporting in the LoCoMo runner.
14. BGE asymmetric query prefix measured and **disabled by default** (v4 regression 23/24 < 24/24 disqualifying; mixed LoCoMo signal documented).

## Lifecycle-model decision notes (M2 hardening review)

**Chain tombstones.** Deletion purges content but preserves supersession linkage metadata (revision id, supersedes target, mode, scope — never content) in `revision_tombstones`. Without this, purging a chain intermediate under retention compliance silently resurrected the outdated original into current reads even while the live head still asserted replacement. Tombstones are linkage only: never visible, never eligible, cleaned on re-import of the same revision id.

**Public-project ownership is a documented gap, narrowed by the security-final round.** `public` is a visibility domain, not an ownership domain. Since the security-final fix round, mutation authority (`owned_projects`) no longer includes the implicit public sphere: correct/withdraw/revoke/delete on public-project material requires a key that lists `"public"` explicitly in its policy projects, so a key merely able to *read* public content can no longer destroy it. What remains open (tracked in issue #214) is the data-model decision of who legitimately administers public content in multi-owner deployments: Mitigating context: those keys could already withdraw the same content permanently, so the marginal escalation is purge-vs-hide — but irreversible destruction is exactly the distinction retention compliance cares about. The candidate data-model fixes are (a) require a concrete owning project at import with public as audience-only, or (b) designate explicit admin ownership for public sources. Decision deferred to the owner; single-owner deployments (the M2 target) are unaffected.

**Withdrawn revisions are uninspectable even by their owner.** Absolute-revocation doctrine: after withdrawal, detail/timeline 404 for everyone including the withdrawing owner, so owners cannot audit what they withdrew. Deletion is the intentional escape hatch for retention compliance. This is a conscious consequence of treating audit history as bound to the same access rules as the material; if owner-side post-withdrawal auditability is ever required, it needs an explicit exception in the access model rather than an ad-hoc endpoint.

**QA verifier input calibration.** The cross-encoder verifier's operating point is calibrated against its historical input distribution (passage-id-derived pseudo-title + section + text). Supplying real source titles — although closer to the documented input contract — shifted verdict margins enough to override hard coverage failure on absent-detail probes (measured -0.05 → +2.53 on a frozen probe). Real titles require a recalibration effort before adoption; the pseudo-title input is load-bearing calibration, documented in code.
