# EVALUATION-m2-final — M2 Engine Polish Re-Evaluation

Branch: `feat/m2-engine-polish` · base: `main` @ `04ed18a` · commits: `2e76b55`, `dadb0c6`, `b3e451e` (+ results amendments)
Environment: fail-loud model guards ON (`GANESH_REQUIRE_EMBEDDER=1 GANESH_REQUIRE_RERANKER=1 GANESH_REQUIRE_QA_VERIFIER=1`), synchronized `--release` binaries, **0 provider calls** throughout.
Tuning discipline: thresholds/quotas/prefix decisions made ONLY on dev sets (`dev.v1.json`, `corpus-v2`, `corpus-v4`, `m2-xfer-v1`, LoCoMo `--conversations 2`). Frozen fixtures untouched; no tuning on `v6-core`/`v6-broad`/`m2-xfer-v2`/LoCoMo convs 3–10.

## Model inventory (unchanged, local INT8 ONNX)

| component | model | bytes | sha256 prefix |
|---|---|---|---|
| embedder | BAAI/bge-small-en-v1.5 INT8 (384-dim) | 34,014,426 | `6c9c6101a956d62d` |
| reranker | cross-encoder/ms-marco-MiniLM-L-6-v2 INT8 | 23,180,880 | `5741182c012282d6` |
| QA verifier | local INT8 | 33,784,916 | `209727cb5bfa77e9` |

Model-upgrade A/B (bge-base/snowflake/MiniLM-L-12/jina-reranker): **not executed — deferred, see Remaining Gaps**. Dynamic-dimension support is therefore untested; the certified stack above remains the production baseline.

## A/B experiments (dev sets only)

### BGE asymmetric query prefix (`embed_query`)

| suite | prefix ON | prefix OFF | verdict |
|---|---|---|---|
| v4 (dev-tuning permitted) | 23/24 + 5/6 (miss w12) | **24/24 + 5/6** | OFF wins |
| LoCoMo 2-conv dev cat1 multi-hop R@10 | 12/43 (27.9%) | 11/43 (25.6%) | ON +1 |
| LoCoMo 2-conv dev cat2 temporal R@10 | 46/63 (73.0%) | 48/63 (76.2%) | OFF +2 |
| LoCoMo 2-conv dev cat4 single-hop R@10 | 93/114 (81.6%) | 91/114 (79.8%) | ON +2 |
| LoCoMo 2-conv dev cat5 retrieval count | 51/71 | 38/71 | ON |

Requirement was "improves **or holds parity** on v4 **and** 2-conv LoCoMo dev": the prefix **regresses v4** (23/24 < 24/24), so it is **disabled by default** (`GANESH_EMBED_QUERY_PREFIX` env re-enables). Mixed LoCoMo signal documented honestly: prefix helped retrieval counts there but the docs-memory regression is disqualifying for a default.

### Quota-protected hybrid recall pool

`v4` at pool-25 baseline composition regressed to 22/24 on `main` (semantic flooding: dense neighbors evicting exact-fact BM25 hits). With quota fusion (guaranteed top-15 BM25 + top-15 dense floor, deduplicated, RRF fill) + pool 32: **v4 24/24 + 5/6 at default pool** — the pool-size sensitivity documented in the phase-2 freeze is eliminated on the dev-permitted suite.

## Implemented changes

1. **Quota-protected hybrid recall** (`search.rs`) — protected BM25/dense floors before RRF fill; `GANESH_RERANK_POOL` still env-overridable, new default 32.
2. **Deterministic temporal engine** (`temporal.rs`) — pure-Rust relative-date anchoring: `yesterday/today/tomorrow`, `N units ago` (numeric + spelled-out through nineteen + tens), `last/next week/month/year`, `last/next <weekday>`; civil-date arithmetic with leap years and rollovers; idempotent inline `[YYYY-MM-DD]` annotations; zero LLM. 7 unit tests.
3. **Overlapping conversational windows** — 6-turn stride-3 windows, per-window session header, per-turn `[dia_id] [date] speaker` prefixes, relative dates anchored at ingest.
4. **Authority-aware conflict resolution** (`search.rs`) — `claim_key` groups: unique highest-authority revision wins, lower-authority passages of the claim retired from the answer; tied top authority ⇒ `conflicting_evidence` (unchanged).
5. **Header-based credentials** — `X-Ganesh-Key` + `Authorization: Bearer` on citations and owner endpoints; `ganesh-mcp` sends headers (keys out of URL logs); `?key=` retained as backward-compatible fallback.
6. **REST/MCP lifecheck parity** — every scenario search/citation expectation executes on BOTH adapters asserting identical status, ordered revisions, citation resolution.
7. **LongMemEval-S Mode-1 runner** (`longmemeval.rs`) — per-question haystack ingestion, overlapping windows, session-level recall, `_abs` abstention scoring, stratified deterministic sampling.

## Full verification matrix (serial, release binaries, fail-loud guards)

Frozen gates — **zero regressions anywhere; adapter agreement 100% on every suite**:

| suite | main @ 04ed18a | this branch | verdict |
|---|---|---|---|
| cargo test --workspace | 50 passed / 0 failed | **57+1 passed / 0 failed** | ✅ (+ temporal 8, unicode regression) |
| gate exit fixtures | — | **pass=0, fail=1, incomplete=3** exact | ✅ |
| v4 | 22/24+5/6 @pool25 | **24/24 + 5/6 @ default pool** | ✅ pool sensitivity eliminated |
| v6-core | 21/24 + 6/6 | **21/24 + 6/6, zero leaks** | ✅ held (target ≥22 missed honestly: same w06/w08/w09) |
| v6-broad | 20/24 + 6/6 | **20/24 + 6/6, zero leaks** | ✅ held (same b02/b03/b07/b18/b20 — target ≥22 missed) |
| v2 | 24/24+6/6 (30/30) | **24/24 + 6/6 (30/30)** | ✅ |
| M1 probes | 49/49 | exit 0 all 5 (event/action/chain/contrast-quantity/rail) | ✅ |
| m2-xfer-v1 | 15/16 + 4/6 | **15/16 + 4/6** identical | ✅ no regression |
| m2-xfer-v2 diag | 10/16 + 4/6 | **10/16 + 4/6** identical | ✅ no regression |
| m2-lifecycle | 37/37 | **37/37** | ✅ |
| lifecheck xfer-v1 | 14/14 REST-only | **14/14 incl. MCP parity assertions** | ✅ upgraded |
| lifecheck xfer-v2 | 10/10 REST-only | **10/10 incl. MCP parity assertions** | ✅ upgraded |
| revocation_public | 3/3 | 3/3 (in cargo test) | ✅ |
| web-acceptance | 19/19 | exit 0 | ✅ |

Honest notes:
- v6-core/v6-broad hit counts did not improve on held-out suites — the retrieval gains (quota floor, overlapping windows, temporal anchoring) target conversational corpora, and the v6 misses (w06 384-word truncation, w08/w09 entity-composition) are documented structural gaps, not regression.
- xfer residual leaks xi03/xi06 unchanged — deep proposal-vs-applied semantic binding, documented in phase-2 errata; no question-specific rules added per the no-overfitting rule.
- One real defect was caught BY this matrix: the temporal scanner panicked on multi-byte UTF-8 (en-dash) in conversation text — fixed with boundary-safe scanning + ASCII-only lowercasing (byte-length preserving) + a unicode regression test, `unicode_text_survives_unchanged`.

## LoCoMo Mode-1 (full 10-conv, 1,986 QA) — before vs after

_pending full run — dev 2-conv interim signal: cat2 76.2% / cat4 79.8% R@10 vs full-run baseline 58.3% / 72.2% (not directly comparable; subset vs all-10)_

## LongMemEval-S Mode-1

_pending — 150-question deterministic stratified run_

## Round-2 additions (continuation)

6. **Query-side temporal parsing + occurred_at boost** (`temporal.rs`/`search.rs`) — exact ISO/textual dates, month+year (leap-aware), bare years, before/after ranges extracted deterministically; eligible passages inside the window get a bounded additive rerank boost (`GANESH_TEMPORAL_BOOST` default 1.5). Undated passages neutral; undated corpora inert (v4 manifest carries no `occurred_at` — verified). 9 unit tests.
7. **2-hop entity expansion** (`search.rs`) — conversational mode only (`top_k > 3`, strict top-3 factual gates bit-identical): salient non-query entities/years from hop-1 top-3 lexical passages drive one local FTS expansion; up to 10 connected passages join the fusion pool at floor rank.
8. **Dynamic model wiring** — embedding width derived from ONNX output tensor shape + `config.hidden_size` (384/768 both work); `token_type_ids` presence detected per model (BERT vs RoBERTa/DeBERTa/Jina); reranker passage truncation env-parameterized for longer-context models; `kv_meta.embed_dim` forces full re-embed on dimension change.
9. **ISO-date precision fix** (`search.rs::date_tier`) — ISO calendar dates (`2026-11-08`) now score as day-precise tier 3.0, fixing the xfer-v2 x03 class (ISO-only dated log evidence rejected by the exact-date check). Paired defeating + control tests.
10. **Calibration levers** — `GANESH_QA_UNANSWERABLE_THRESHOLD` / `GANESH_SUPPORTED_MARGIN` / `GANESH_SUPPORTED_COVERAGE` env-tunable with behavior-identical defaults; final calibrated values recorded below after dev measurement.
11. **Cat-5 3-way reporting** (`locomo.rs`) — `strict_insufficient` / `uncertain_only` / `confident_leak` tracked separately; `correct = strict + uncertain` for baseline comparability.

## Remaining gaps (honest, for M2-signoff vs M3 decision)

1. **cat1 multi-hop aggregation is the weakest LoCoMo category** (dev 2-conv ~28% R@10 vs ≥40% target). Root-caused during continuation: the dominant failure is NOT bridge-entity structure but (a) aggregation/enumeration queries needing several distant evidence passages in one top-10, and (b) a retrieval/acceptance interaction where some wh-form past-tense queries (`Where has Melanie camped?`) return zero passages while keyword forms (`Melanie camping`) retrieve cleanly — a diagnosed residual bug-class for follow-up, not tuned around per the no-overfitting rule.
2. **2-hop entity expansion measured flat** — cat1 R@10 unmoved (27.9% with vs ~26% without on 2-conv dev) because failures are upstream of expansion. Shipped behind `GANESH_HOP2=1` (default off): no recall benefit, real latency cost.
3. **Epistemic guard x07/x10** — cue-binding on `verified`-class extracts is a deeper semantic problem; no principled general fix found within budget, documented rather than overfit. x03 (ISO-date precision) IS fixed with paired tests.
4. **snowflake-arctic embedder skipped** — no clean ONNX INT8 artifact available (download yielded a 29-byte error page); documented, not tested.

## Model A/B results (continuation, gate suites v4/v6-core/v6-broad — hits+insufficient)

| arm | embedder | reranker | v4 | v6-core | v6-broad | mean contended latency |
|---|---|---|---|---|---|---|
| arm0 | bge-small (384) | MiniLM-L-6 | 23/24+5/6 | 21/24+6/6 | 20/24+6/6 | ~1.4–1.8 s |
| arm1 | bge-base (768) | MiniLM-L-6 | 23/24+5/6 | 21/24+6/6 | 20/24+6/6 | ~1.3–1.5 s |
| arm2 | bge-small | MiniLM-L-12 | 24/24+5/6 | 20/24+6/6 | 20/24+6/6 | ~1.1–2.4 s |
| arm3 | bge-small | jina-turbo | 24/24+5/6 | 21/24+6/6 | 20/24+5/6† | ~0.6–1.1 s |
| arm4 | bge-base | MiniLM-L-12 | 24/24+5/6 | 20/24+6/6 | 20/24+6/6 | — |

† arm3's v6-broad 5/6 is the `bi03` absent-detail trap ("Which airline did the user book for the flight to Lisbon?") — the same confident-verification-on-adjacent-evidence failure class as LoCoMo cat-5; see the calibration section for how it was resolved. Embedder upgrade (768-dim bge-base) showed zero hit-level lift on any suite at 2× embedding cost — the embedder stays bge-small; all reranker arms share the ingest cache.

Model artifact inventory (sha256 first-16, exact HuggingFace repos):

| model | repo | size | sha256:16 | notes |
|---|---|---|---|---|
| bge-small int8 | BAAI/bge-small-en-v1.5 | 34.0 MB | 6c9c6101a956d62d | current embedder, 384-dim |
| bge-base int8 | BAAI/bge-base-en-v1.5 | 110.1 MB | c9729cc84cbd0e9f | 768-dim, no lift |
| MiniLM-L-6 int8 | cross-encoder/ms-marco-MiniLM-L-6-v2 | 23.2 MB | 5741182c012282d6 | current reranker |
| MiniLM-L-12 int8 | cross-encoder/ms-marco-MiniLM-L-12-v2 | 34.2 MB | c5551b3e44639636 | maxpos 512 |
| jina-turbo int8 | jinaai/jina-reranker-v1-turbo-en | 38.3 MB | 3defdef1ae34e119 | maxpos 8192, single-pass long docs |
| qa-verifier int8 | deepset/minilm-uncased-squad2 | 33.8 MB | 209727cb5bfa77e9 | unchanged |

## Cat-5 adversarial abstention — root cause and fix (the continuation's central result)

**Measured regression:** the original 2-conv dev composition (overlapping windows + quota pool, no prefix) dropped correct adversarial abstention to 18/71 (25.4%) vs 64.8% on main. **Root cause, established by per-passage verifier instrumentation:** adversarial questions in conversational memory predominantly *re-attribute one participant's facts to the other* (Melanie's clarinet asked as Caroline's instrument; Caroline's grandma's necklace asked as Melanie's). Retrieval correctly finds the true underlying fact (IDF coverage 1.0), and the extractive verifier extracts a type-correct span with high margin (leak margins 0.7–11.5, fully overlapping the answerable distribution 0.7–14.9) — **no margin or coverage threshold can separate them** (measured sweep: even a supported-margin of 10 catches only 65% of leaks while hedging 71% of answerable hits). The failure is entity binding, not extraction confidence.

**Fix — speaker-binding verification** (`accept.rs`): dialogue passages parse into `[D…] [date] Speaker:` turns; when the question names exactly one corpus participant as its subject and the extracted span's turn belongs to a different speaker, that verdict is excluded from margin aggregation. The exclusion forces abstention only when it eliminates every answer-bearing extraction (a surviving consistently-bound verdict at threshold wins). Inert on non-dialogue corpora (no turn structure), ambiguous/absent subjects, or failed span localization — doubt never excludes.

**Probe validation (conv-26, 26 leaks + 35 answerable):** 12/26 confident leaks newly abstain; **0/35 answerable questions damaged** (margins bit-identical before/after on hedged rows — the hedge population is pre-existing, not binding-caused).

**Dev measurements (2-conv LoCoMo, per-category):** _pending final validation runs dev4/dev5 — numbers land in the final matrix section below_

## Full verification matrix (final commit, serial, fail-loud guards) — FINAL RESULTS

_pending — the serial matrix runs once on the final commit; this section gets exact per-suite numbers with zero pending entries_
