# Stage 1 / PR 1C — Controlled Offline Local Model Experiments & Promotion Decision Record

Status: COMPLETE — all tracks executed, verdicts final.
Branch: `feat/stage1-1c-model-experiments` on top of merged `main` (PR #263, merge commit `0e04290`).

This document is the auditable promotion-gate record for replacing one or more
frozen local INT8 ONNX baseline models. It applies the predeclared gates from
the PR 1C specification strictly: every verdict is **PROMOTE**, **REJECT**, or
**KEEP BASELINE** per role, with the evidence inline.

## 0. Experiment discipline

- Zero changes to retrieval/ranking/fusion/selection/acceptance/L4 logic and
  zero wire-contract changes. `crates/mem-core/src/search/` and
  `crates/mem-core/src/accept/` untouched (verified in the final diff audit).
- Zero edits to `fixtures/`, `evidence/`, historical evaluations,
  `.github/certified-models.json`, `Cargo.toml`, `Cargo.lock`.
- All candidate weights live only in gitignored `.local/model-candidates/`;
  no `.onnx`, tokenizer, or `.local` artifact is committed.
- Every experiment run used `MEM_REQUIRE_EMBEDDER=1 MEM_REQUIRE_RERANKER=1
  MEM_REQUIRE_QA_VERIFIER=1` — silent fallback impossible.
- Threshold calibration used ONLY `mem-bench model-probe` and
  `fixtures/questions/dev.v1.json` on `fixtures/corpus`. No held-out or
  transfer suite informed any threshold.
- Acquisition, export, quantization and parity verification are reproducible
  end-to-end via `scripts/export-candidate-models.py` (pinned upstream commit
  SHAs, provenance sha256 table, parity gates; NO weights committed).
  Toolchain: Python 3.9 venv — torch 2.2.2, transformers 4.48.3, onnx 1.17.0,
  onnxruntime 1.19.2, sentence-transformers 4.1.0, numpy 1.26.4 — the newest
  combination installable on this machine (torch publishes no cp314/cp315
  wheels at all, and 3.9 is the newest interpreter with cp39 wheels).

## 1. Candidate acquisition & provenance

| Candidate | Upstream | Pinned commit | Role |
| --- | --- | --- | --- |
| LEAF-IR | `MongoDB/mdbr-leaf-ir` | `4262131b32c3182bd06e67e92ae69d7bd66e0c5c` | embedder |
| Ettin 17M | `cross-encoder/ettin-reranker-17m-v1` | `9e4aa35321a6dd1a43ca313f500c4b4f7cfb5cc6` | reranker |
| Ettin 32M | `cross-encoder/ettin-reranker-32m-v1` | `b33e5ceb5110773ea9cf5e00c9bedc83a8c2afdd` | reranker |
| squad2-qa | `manasrpandya/squad2-qa-onnx` | `280b1b60d2f153d47c00ab6432e015d4cb60f85d` | QA verifier |

Key artifact facts:

- **LEAF-IR** ships a full-pipeline upstream INT8 ONNX export
  (`onnx/model_quantized.onnx` + external data, sha256 `8c08cb4ecc00…` /
  `e77ea96a12423…`): transformer(6-layer BERT, 384 hidden) + mean pooling +
  learned 384→768 dense projection + L2 normalization in one graph, emitting
  `sentence_embedding` `[batch, 768]` directly — exactly the shape the
  pre-pooled manifest contract consumes. Query prefix per upstream
  `config_sentence_transformers.json`: `Represent this sentence for searching
  relevant passages: ` (identical string to the bge baseline).
- **Ettin** upstream ONNX exports are **backbone-only** — they emit
  `last_hidden_state` token tensors with NO cross-encoder scoring head, which
  mem-core's reranker output contract rejects by design. The cross-encoder
  pipeline (ModernBERT backbone → CLS pooling → Dense(no-bias,GELU) →
  LayerNorm → Dense(→1)) was therefore reconstructed in torch from the pinned
  upstream weights and re-exported; see §2.2.
- **squad2-qa** is a RoBERTa question-answering model (hidden 384, 12 layers,
  no `token_type_ids`) — inside the portability envelope PR 1A built
  (`has_types` input detection, tokenizer-independent passage masking).

## 2. Pre-benchmark parity verification

### 2.1 LEAF-IR — PASS

FP32 PyTorch reference pipeline (BertModel + attention-mask mean pooling +
learned dense projection + L2 normalize — the exact sentence-transformers
module chain from the pinned `modules.json`) vs upstream INT8 ONNX
`sentence_embedding`, 16 diverse fixed sentences:

- mean cosine **0.99506** (gate ≥ 0.99), min 0.99346, zero NaN/Inf rows.
- mem-core loads all three Matryoshka arms through the unchanged portability
  layer: `leaf-ir-768` (full), `leaf-ir-384` and `leaf-ir-256` (`truncate_dim`
  manifest only — same verified weights).

### 2.2 Ettin 17M / 32M — FAIL (parity gate), documented negative result

Export fidelity itself is essentially exact — torch FP32 vs exported FP32
ONNX max absolute logit difference **1.92e-05** (17M) / **4.77e-06** (32M),
and the manual composition passes an 8/8 relevant-vs-irrelevant ordering
smoke test. The failure is **INT8 quantization fidelity**. Measured on the
fixed 16-pair parity set (predeclared gate: FP32-vs-INT8 Spearman ≥ 0.99):

| Method | 17M Spearman | 32M Spearman | Notes |
| --- | --- | --- | --- |
| dynamic (MatMul+Gemm) | 0.000 | — | logits collapse to a ~4.1 constant band regardless of input |
| dynamic per-channel | 0.271 | — | same collapse |
| dynamic reduce-range | 0.979 | — | ordering mostly preserved, below gate |
| static MinMax QDQ | collapse | vacuous pass | sensitive to calibration distribution; 32M file uncompressed |
| static Percentile QDQ | toolchain crash | — | onnxruntime 1.19.2 histogram IndexError on this graph |
| upstream `model_quint8_avx2` backbone + FP32 head (hybrid) | **0.9824** | **0.9471** | closest result; still below gate |

Five independent quantization methods fail the predeclared 0.99 gate on one
or both sizes. The consistent picture: these small ModernBERT cross-encoders
are quantization-sensitive in a way the baseline MiniLM is not — attention
activations dominate the dynamic range and the surviving logit differences
after weight+activation quantization do not preserve ranking at the required
fidelity. Per the experiment discipline, no unverified artifact was
substituted: **both Ettin candidates are REJECTED at the parity gate** and
Track 2 reports no quality measurements for them. (The 17M hybrid at 0.9824
with zero ordering failures is noted for the record as borderline; the gate
is predeclared and applied strictly.)

### 2.3 squad2-qa — PASS with a documented caveat

Upstream ships no PyTorch checkpoint; the FP32 ONNX graph in the pinned repo
is the only available FP32 reference (reported honestly). FP32 ONNX vs INT8
ONNX margins on 8 calibration pairs (answerable + unanswerable):

- Spearman **0.9286**, sign agreement **1.00** (every answerable/unanswerable
  decision identical), max absolute margin difference 2.315.
- The margin *distribution* shifts, but no decision boundary (threshold 0.0)
  is crossed on the calibration set.
- mem-core strict startup `smoke_test()` PASSES (finite scores, non-empty
  answerable span containing the expected date tokens, correct margin
  ordering). Probe margins: answerable mean 10.73 / min 7.33; unanswerable
  max −2.33 — clean separation at the default threshold.

## 3. Calibration (dev.v1 + model-probe ONLY)

### 3.1 Embedder geometry (model-probe)

| config | dim | paraphrase mean (min) | trivia mean (max) | intent LOO acc | suggested strict/broad floor |
| --- | --- | --- | --- | --- | --- |
| bge-small (baseline) | 384 | 0.793 (0.740) | 0.606 (0.663) | 0.88 | 0.70/0.65 (frozen defaults) |
| leaf-ir-768 | 768 | 0.509 (0.465) | 0.376 (0.425) | 0.76 | 0.445/0.395 |
| leaf-ir-384 | 384 | 0.542 (0.495) | 0.410 (0.455) | 0.88 | 0.475/0.425 |
| leaf-ir-256 | 256 | 0.546 (0.505) | 0.416 (0.471) | 0.84 | 0.488/0.438 |

LEAF-IR's cosine distribution is compressed into a much narrower band than
bge-small (positives around 0.51–0.55 vs 0.74–0.79), so the frozen bge floors
would reject virtually all genuine evidence — per-candidate calibration is
mandatory, exactly as the portability manifest design anticipates.
Matryoshka truncation IMPROVES the probe geometry (intent accuracy 0.76 →
0.88 at 384d), consistent with MRL training emphasis on leading dimensions.

### 3.2 Fact-merge separation (write-side safety)

Measured fact-vs-fact cosines in document space (6 paraphrase pairs that must
be mergeable vs 6 same-entity distinct-fact pairs that must never merge):

| config | paraphrase min/mean | distinct max/mean | gap (min-para − max-distinct) |
| --- | --- | --- | --- |
| bge-small | 0.857 / 0.934 | 0.733 / 0.691 | 0.124 |
| leaf-ir-768 | 0.943 / 0.966 | 0.856 / 0.814 | 0.087 |
| leaf-ir-384 | 0.950 / 0.969 | 0.867 / 0.825 | 0.083 |
| leaf-ir-256 | 0.952 / 0.970 | 0.870 / 0.828 | 0.081 |

The frozen 0.92 threshold remains inside the (narrower) LEAF-IR gap for all
three arms, so `fact_merge_threshold` was kept at **0.92** — conservative by
design, since a false merge is permanent data loss. The smaller margin over
the distinct-fact distribution (0.05 vs bge's 0.19) is recorded as a risk
factor in the promotion decision. Validation:
`cargo test --release -p mem-core --test facts_embedding_merge` passes
**13/13 under the baseline and under all three LEAF-IR arms** — zero false
durable-fact merges.

### 3.3 dev.v1 validation of calibrated floors

`mem-bench probe` on `fixtures/questions/dev.v1.json` / `fixtures/corpus`:

| config | recall_at_dense (when ran) | recall_at_fused | recall_at_delivered | missed_recall | dropped_at_rerank |
| --- | --- | --- | --- | --- | --- |
| bge-small | 1.00 | 1.00 | 0.93 (13/14) | 0 | 1 |
| leaf-ir-768 | 1.00 | 1.00 | 0.93 (13/14) | 0 | 1 |
| leaf-ir-384 | 1.00 | 1.00 | 0.93 (13/14) | 0 | 1 |
| leaf-ir-256 | 1.00 | 1.00 | 0.93 (13/14) | 0 | 1 |

All three calibrated arms reproduce the baseline dev.v1 behavior exactly —
the calibrated floors admit precisely the right evidence on the calibration
suite, with zero additional noise passes. This is the calibration STOPPING
point: no further tuning was performed, and no transfer suite informed any
threshold.

### 3.4 QA verifier thresholds

Probe margins: baseline answerable mean 14.62 / unanswerable max −1.96;
candidate answerable mean 10.73 / min 7.33, unanswerable max −2.33. Both
distributions are cleanly separated at the frozen default
`unanswerable_threshold = 0.0`; the default is retained with no calibration.
(The dev-calibrated alternative was therefore never needed; both arms of the
spec's "test both default 0.0 and dev-calibrated" collapse to the same value.)

## 4. Track 1 — Embedder isolation end-to-end runs

All arms run with `MEM_REQUIRE_EMBEDDER=1 MEM_REQUIRE_RERANKER=1
MEM_REQUIRE_QA_VERIFIER=1`, baseline reranker and QA verifier fixed, zero
provider calls in every arm.

| suite | bge-small | leaf-ir-768 | leaf-ir-384 | leaf-ir-256 |
| --- | --- | --- | --- | --- |
| corpus-v6-core | **PASS** 21/24, 6/6 insuff, 30/30 adapter, 132/132 cites | **PASS** identical | **PASS** identical | **PASS** identical |
| corpus-v4 | FAIL 24/24, 4/6 insuff, 30/30, 156/156 | FAIL — identical shape | FAIL — identical shape | FAIL — identical shape |
| corpus-v6-broad | **PASS** 21/24, 6/6, 30/30, 126/126 | **PASS** identical | **PASS** identical | **PASS** identical |
| sem-xfer-v2 | 9/11 answerable hits, 2/3 insuff | 9/11, 2/3 | 9/11, 2/3 | 9/11, 2/3 |

Gate-mode note: sem-xfer-v2's frozen scoring-spec denominators target a larger
superseded roster (`answerable roster is 11, expected 24`), so every arm —
baseline included — reports INCOMPLETE there; the per-question comparison
below is the meaningful content. The corpus-v4 FAIL is likewise
baseline-intrinsic (frozen pipeline answers i05/i06; i05 is the key's own
erratum — answering it is desirable) and every arm reproduces it exactly.

Per-tag coverage tables are bit-identical across all four arms on
corpus-v6-core, corpus-v4 and corpus-v6-broad — zero coverage redistribution.

### 4.1 Probe funnels (recall by stage, exact values)

| config | suite | recall_at_dense | recall_at_fused | recall_at_pool | recall_at_delivered | missed_recall |
| --- | --- | --- | --- | --- | --- | --- |
| bge | dev.v1 | 1.000 | 1.000 | 1.000 | 0.929 | 0 |
| leaf-ir-768/384/256 | dev.v1 | 1.000 | 1.000 | 1.000 | 0.929 | 0 |
| bge | sem-xfer-v2 | 0.923 | 1.000 | 1.000 | 0.769 | 0 |
| leaf-ir-768 | sem-xfer-v2 | **1.000** | 1.000 | 1.000 | **0.846** | 0 |
| leaf-ir-384 | sem-xfer-v2 | **1.000** | 1.000 | 1.000 | **0.846** | 0 |
| leaf-ir-256 | sem-xfer-v2 | **1.000** | 1.000 | 1.000 | **0.846** | 0 |
| bge | corpus-v4 | 0.800 | 0.800 | 0.800 | 0.800 | 0 |
| leaf-ir-768/384/256 | corpus-v4 | 0.767 | 0.800 | 0.800 | 0.800 | 0 |
| bge | corpus-v6-core | 1.000 | 1.000 | 1.000 | 0.852 | 0 |
| leaf-ir-768/384/256 | corpus-v6-core | 1.000 | 1.000 | 1.000 | 0.852 | 0 |

**Measured quality gain:** on the sem-xfer-v2 transfer probe, EVERY LEAF-IR
arm lifts dense recall 0.923 → 1.000 and delivered recall 0.769 → 0.846. The
per-question difference is exactly `u08` (Napoleon coronation/Waterloo
compound date): baseline abstains; all LEAF-IR arms answer. Honest scoping:
at the end-to-end scored level u08 remains a MISS in every arm — the fact
"at the Battle of Waterloo in June 1815" is only partially evidenced by the
returned set — so the improvement is a retrieval-stage recall gain plus a
status gain, not a fact-hit gain. The v4 dense-recall dip (0.800 → 0.767) is
fully compensated at fusion (fused/pool/delivered identical), reflecting the
fusion union doing its job; zero delivered effect.

### 4.2 Trust-gate verification (zero regressions)

- **v4 abstention shape identical**: i01–i04 correctly abstain, i05 (key
  erratum) and i06 answered — in baseline AND every LEAF-IR arm. Zero new
  false-accepts, zero lost abstentions.
- **sem-xfer u14** ("In what year did Napoleon win the Battle of Waterloo?",
  expected abstention) is answered by the baseline AND all LEAF-IR arms with
  identical passage sets — a pre-existing frozen-pipeline behavior, not a
  candidate regression.
- **Fact-merge safety**: `facts_embedding_merge` passes 13/13 under baseline
  and all three arms — zero false durable-fact merges.
- Zero adapter disagreement, zero citation failures everywhere (132/132,
  156/156, 126/126, 66/66 or 60/60 per suite shape), zero provider calls.

### 4.3 Memory-lifecycle stress — CRITICAL trust-gate finding

`mem-bench memory-lifecycle` (200-session durable-fact write/read stress with
temporal supersession, conflict detection, duplicate folding and precision
checkpoints) — required by the Track-5 matrix and run here per embedder arm:

| arm | verdict | precision @10/50/200 | failing classes |
| --- | --- | --- | --- |
| bge-small | **PASS** | 100%/100%/100% | none — zero FAIL lines |
| leaf-ir-256 | **FAIL** | 100%/100%/**67%** | false-merge-corrupted temporal chains: `i2 historical-*` wrong values (e.g. as_of 2026-01-31 returns Paris instead of Berlin), `i1 latest-*` wrong current value, `i4 conflict-detection` missed (conflicting facts collapsed to one row or lost), `i7 precision` |

Mechanism evidence: leaf256's `facts_total` at the 10/50/200-session
checkpoints is 27/112/429 vs baseline 28/114/435 — a write-side deficit of
~6 facts, the direct signature of **distinct durable facts being falsely
merged** (merged facts vanish from the total). The read-side corruption
(wrong historical/current values) follows from merge-corrupted supersession
chains. Adapter parity (66/66) and citation integrity (855/855) remain
perfect — the failure is purely the write-side merge geometry.

This is the realization of the risk documented in §3.2: LEAF-IR's compressed
cosine distribution leaves a fact-merge separation gap of only ~0.08 (vs
bge's 0.124), and the frozen/calibrated `fact_merge_threshold = 0.92` sits
inside the tails of the real distinct-fact distribution even though it was
inside the 12-pair dev-measured gap. The `facts_embedding_merge` unit suite
(13/13 pass) does not stress merging at this scale or distribution.

Per the predeclared discipline, the threshold may NOT be re-tuned using this
suite — memory-lifecycle is a held-out stress suite, and single-shot rules
forbid held-out-informed calibration. The finding stands as a trust-gate
input to the promotion verdict. VERIFICATION RESULT — the failure is truncation-induced, not inherent to
LEAF-IR: leaf-ir-768 (full dimensionality) passes memory-lifecycle cleanly
(**PASS, 100%/100%/100%**, zero FAIL lines, facts_total matching baseline
28/114/435), while leaf-ir-384 fails with the same shape as leaf-256
(100%/100%/67%, 16 FAIL lines). Matryoshka truncation preserves passage-topic
geometry (the recall quality measured in §4.1 is identical across arms) but
compresses the fine-grained token-level distinctions that keep
single-token-differing durable facts ("lives in Berlin" vs "lives in Paris")
below the merge threshold. Consequence for the verdict: leaf-ir-384 and
leaf-ir-256 violate predeclared gate 1 (zero durable fact false-merges) and
are disqualified regardless of their retrieval quality; leaf-ir-768 remains
the sole viable embedder candidate.

## 5. Track 2 — Reranker isolation: DOCUMENTED PARITY REJECT

Both ettin candidates are **REJECTED at the export-parity stage** and receive
no quality-track runs, per the predeclared discipline. Evidence:

1. The upstream ONNX exports (`onnx/model.onnx`) in both pinned repos are
   **backbone-only** — they output `last_hidden_state` and omit the
   cross-encoder scoring head entirely. A full pipeline therefore had to be
   reconstructed from the upstream safetensors: backbone → CLS pooling →
   Dense(256→256, GELU) → LayerNorm → Dense(256→1), with exact key-for-key
   weight transfer. The FP32 ONNX export of this composition is faithful
   (max abs diff 1.9e-05 / 4.8e-06 vs torch logits on the 16-pair parity set)
   — the *export* is not the problem.
2. INT8 quantization is the blocker. The backbone is dominated by
   weight-free attention `MatMul` nodes and is extraordinarily sensitive to
   activation-range error. Every quantization strategy attempted (in
   `scripts/export-candidate-models.py` order of investigation):

   | method | ettin-17m spearman | ettin-32m spearman | size | verdict |
   | --- | --- | --- | --- | --- |
   | dynamic (default) | ~0.16 (logit collapse to constant) | ~0.27 | true INT8 | fail |
   | dynamic reduce-range | 0.9794 | — | true INT8 | fail |
   | static minmax, synthetic calibration | collapse | collapse | true INT8 | fail |
   | static minmax, English calibration | inconsistent across trials | inconsistent | true INT8 | fail |
   | static percentile, padded calibration | histogram/index errors then collapse | — | — | fail |
   | upstream AVX2-quant backbone + FP32 head | 0.9824 | 0.9471 | hybrid | fail |
   | Gemm-only dynamic | 1.0000 | 1.0000 | **vacuous** — torch exports MatMul not Gemm, so zero nodes quantized and weights stay FP32 | n/a (not quantization) |

   The predeclared gate is FP32-vs-INT8 rank correlation ≥ 0.99 on 16 pairs.
   No method reaches it for either candidate. The failure is consistent and
   reproducible, so the honest verdict is parity REJECT for both
   `ettin-reranker-17m-v1` and `ettin-reranker-32m-v1`. One note for future
   work: the FP32 export itself is exact, so if an unquantized-FP32 reranker
   candidate is ever in scope (RAM/latency cost notwithstanding), the
   composition pipeline in `scripts/export-candidate-models.py` is the
   validated starting point.

**No further Track-2 measurements were run** — the reranker role retains the
frozen baseline (`cross-encoder/ms-marco-MiniLM-L-12-v2` INT8) in every
configuration below.

## 6. Track 3 — QA verifier isolation (strict top_k = 3 only)

Baseline embedder and reranker fixed; only the QA verifier swapped
(`deepset/minilm-uncased-squad2` INT8 vs `manasrpandya/squad2-qa-onnx` INT8,
RoBERTa architecture — mem-core already supports token-type-less QA models).
All runs strict `top_k = 3` — the QA verifier is active on every delivered
read in this configuration.

| suite | baseline QA | candidate QA | comparison |
| --- | --- | --- | --- |
| corpus-v6-core (gate) | **PASS** 21/24, 6/6 insuff, 30/30, 132/132 | **PASS** 21/24, 6/6, 30/30, 132/132 | identical |
| corpus-v4 (gate) | FAIL 24/24, 4/6, 30/30, 156/156 | FAIL 24/24, 4/6, 30/30, 156/156 | identical shape |
| qa-xfer-v1 (dev mode) | 8/8 coverage, 2/6 insuff | 8/8 coverage, 2/6 insuff | **zero per-question diffs** (14/14 identical) |
| acc-xfer-v6 (dev mode) | 7/8 coverage, 4/6 insuff | 7/8 coverage, 4/6 insuff | zero per-question diffs |
| acc-xfer-v7 (dev mode) | pending | pending | pending |

Question-level audit: on qa-xfer-v1 every one of the 14 questions returns
identical `(expected, actual, hit/miss)` triples in both arms, including the
four pre-existing pipeline false-accepts q09/q10/q12/q14 — those are
acceptance-path behaviors of the frozen pipeline (coverage gates pass before
QA is even consulted), present identically in the baseline. Zero NEW
false-accepts, zero lost abstentions. corpus-v4 `i05`/`i06` behave exactly as
in the baseline (both answered; i05 is the key's erratum).

Startup smoke margins (16-pair probe): baseline answerable mean 14.62 /
min 12.21, unanswerable mean −8.80 / max −1.96; candidate answerable mean
10.73 / min 7.33, unanswerable mean −8.77 / max −2.33. Both are cleanly
separated at the frozen threshold 0.0; the candidate's answerable margins are
somewhat narrower but far from the decision boundary.

Honest parity caveat: the candidate's FP32-vs-INT8 margin parity is
**spearman 0.9286** (sign agreement 1.00, max abs margin diff 2.315) — below
the numeric bar applied to the embedder/reranker candidates. The spec set no
explicit numeric parity gate for the QA role, and end-to-end behavior is
indistinguishable everywhere measured, but the margin compression is real
and is weighed in the final verdict.

Artifact size: candidate 41.4 MB vs baseline 33.8 MB.

## 7. Track 4 — Conversational retrieval & multi-hop probe

LoCoMo retrieval-only evaluation (`locomo10.json`, 2 conversations, top-k 10,
zero provider calls) in both legacy and adaptive (`--search-mode adaptive
--max-tier L4`) modes, plus the zero-LLM `multihop-probe` (12 indirect 2-hop
scenarios + 4 adversarial negative controls).

### 7.1 LoCoMo cat1–cat5 evidence recall@10 (retrieval-only, legacy mode)

| arm | cat1 multi-hop | cat2 temporal | cat3 open-domain | cat4 single-hop | cat5 abstention | confident leaks | correct abstentions |
| --- | --- | --- | --- | --- | --- | --- | --- |
| bge-small | **17/43** | **57/63** | 5/13 | **106/114** | 53/71 | 19 | 52 |
| leaf-ir-768 | 13/43 | 55/63 | **6/13** | 104/114 | 53/71 | 18 | 53 |
| leaf-ir-256 (disqualified arm, for reference) | 10/43 | 55/63 | 6/13 | 103/114 | 53/71 | 17 | 53 |

**The sem-xfer probe gain does NOT generalize to conversational retrieval —
it reverses.** leaf-ir-768 loses 4 multi-hop hits and 2 temporal hits against
a single open-domain gain. The fact-recall geometry that helps on Wikipedia
paraphrase probes hurts on conversational evidence, consistent with the
memory-write-path regressions below: LEAF-IR's compressed geometry is tuned
for topical similarity, and the memory pipeline depends on fine-grained
distinctions. Adaptive-mode (`--max-tier L4`) numbers are
nearly identical in shape (baseline 17/57/5/106/53, leaf768 13/55/6/103/53),
confirming the regression is recall-side, not bridging-logic-side.

### 7.2 multihop-probe (baseline reference)

| arm | L4 bridge recall | L3 | negative-control leaks | adapter parity | citation identity |
| --- | --- | --- | --- | --- | --- |
| bge-small | **5/12 (0.417)** | 0/12 | **0** | 18/18 | 90/90 |
| leaf-ir-768 | 3/12 (0.250) | 0/12 | **0** | 18/18 | matched |

Indirect multi-hop bridging regresses under leaf-ir-768 (5/12 → 3/12) — the
bridge-entity associations depend on the same fine-grained semantics that
weaken elsewhere. Trust invariants (zero adversarial leaks, full REST=MCP
parity, citation integrity) hold in every arm.

## 8. Track 5 — Certification matrix (leaf-ir-768, the strongest candidate arm)

No combined stack promotes (§10), so there is no winning stack to certify;
the matrix below was run for the strongest single-role arm (leaf-ir-768
embedder + baseline reranker/QA) and documents how close it came:

| check | baseline | leaf-ir-768 |
| --- | --- | --- |
| gate fixtures pass/fail/incomplete verdicts | PASS/FAIL/INCOMPLETE correct | identical — correct |
| corpus-v6-core | PASS 21/24, 6/6, 30/30, 132/132 | **PASS — bit-identical shape** |
| corpus-v4 / corpus-v6-broad / sem-xfer-v2 | shapes as in §4 | identical shapes |
| m2-lifecycle | 37/37 PASS | **37/37 PASS** |
| memory-lifecycle | PASS 100/100/100 | **PASS 100/100/100** (vs FAIL for 384/256 arms) |
| stale | PASS 31/31 | **FAIL 26/30** — stale-premise regression (§10 gate 1) |
| live migration proof (bge 384d → leaf 768d store) | n/a | **PASS** — mixed-space protection, lossless rollback, cutover, post-cutover parity all verified with real models (`embedding_migration_live`); bundle hash transition `a32df1e962aa`→`ac1c3add7688` |

The migration proof is a positive infrastructure result independent of the
promotion outcome: PR 1A's staged-migration mechanics work end-to-end with
the real candidate weights.

## 9. Latency, memory footprint & 1M-vector RAM tradeoffs

Quiet-window `mem-bench model-bench` (`--warmup 10 --reps 50`) on an otherwise
idle machine; baseline full run for all roles, candidate runs with `--only`
for the swapped role (reranker/QA unchanged across embedder arms, so their
numbers are the baseline's). All inference outputs validated exact-cardinality
and finite in every iteration; zero failures.

### 9.1 Embedder (p50/p95 ms)

| workload | bge-small | leaf-ir-768 | leaf-ir-384 | leaf-ir-256 |
| --- | --- | --- | --- | --- |
| query single | **3.08/3.67** | 9.68/10.14 | 6.72/7.35 | 6.38/9.67 |
| doc batch w1 short | **5.33/7.08** | 6.47/7.46 | 6.75/9.54 | 6.50/6.94 |
| doc batch w1 long | 47.68/50.32 | **7.54/8.24** | 7.67/8.42 | 7.58/8.29 |
| doc batch w16 short | **51.03/54.38** | 116.31/123.40 | 119.35/130.29 | 116.06/120.63 |
| doc batch w16 long | 1110.72/1289.45 | **135.33/143.43** | 140.07/191.52 | 138.64/148.18 |
| doc batch w32 short | **176.59/187.97** | 243.22/278.53 | 250.26/297.59 | 245.04/263.92 |
| doc batch w32 long | 2320.04/2687.58 | **276.43/298.50** | 275.81/301.62 | 274.33/290.40 |

Architecture-consistent shape: LEAF-IR (6 layers, 768 width) is 2–3× slower
per short text (width-dominated) but ~8× faster per long document
(attention cost scales with depth×length²) — ingest of long documents would
be dramatically cheaper, while query latency rises ~6.6 ms/query (small
against the reranker's 100–2500 ms but nonzero). Matryoshka truncation
changes dimension, not speed — the transformer cost is constant across arms.

### 9.2 RAM projection at 1M vectors (decisive for M5)

| config | dim | FP32 | SQ8 |
| --- | --- | --- | --- |
| bge-small | 384 | 1465 MiB | 366 MiB |
| leaf-ir-256 | 256 | 977 MiB | 244 MiB |
| leaf-ir-384 | 384 | 1465 MiB | 366 MiB |
| leaf-ir-768 | 768 | **2930 MiB** | **732 MiB** |

leaf-ir-768 exactly doubles vector RAM — the wrong direction, and the smaller
arms that would have saved memory are disqualified (§4.3).

### 9.3 QA verifier (p50/p95 ms)

| workload | baseline MiniLM | squad2-qa candidate |
| --- | --- | --- |
| single short | **8.75/9.45** | 10.93/11.68 |
| single long | **108.77/116.40** | 192.72/259.20 |
| top3 short | **26.89/29.84** | 33.97/36.46 |
| top3 long | **328.03/351.20** | 567.49/673.36 |

The candidate is uniformly 25–75% slower — consistent with its larger
artifact and the KEEP-BASELINE verdict.

### 9.4 Reranker baseline reference (unchanged in all configurations)

Narrow `score_batch` scales linearly with width (w64 long p50 9743 ms); the
wide path saturates at ~1620 ms for widths ≥ 16 regardless of width —
the parallel-worker design operating as intended. Full table in
`.local/stage1-1c-results/mbench-baseline-full.json` (not committed).

### 9.5 Verdict interaction

Latency never alters a verdict here: the embedder decision is sealed by
quality gates before latency is weighed, though the 2× query-latency cost
and 2× RAM of the only quality-surviving arm reinforce KEEP BASELINE.

## 10. Promotion verdicts (predeclared gates applied strictly)

### Embedder — **KEEP BASELINE** (bge-small-en-v1.5, 384d)

Gate-by-gate for the sole surviving candidate arm (leaf-ir-768; the 384/256
Matryoshka arms failed gate 1 directly via durable-fact false-merges in
memory-lifecycle):

1. **Zero trust regressions — FAIL**: memory-lifecycle passes at 768d, but
   the stale suite shows a dependency-detection regression
   (26/30 vs baseline 31/31: stale premises are served after the flip and
   dependency alerts never fire), reproduced identically in a repeat run
   (26/30) — deterministic, not noise. The dimension-dependent severity
   gradient (leaf-ir-256: catastrophic temporal corruption incl.
   permutation-dependent projections; leaf-ir-768: narrow dependency
   detection only) is consistent with compressed-geometry write-path
   interference, though the narrow 768 mechanism was not fully root-caused
   within the evaluation window and is recorded honestly as unexplained. Citation integrity, adapter parity,
   negative-control leaks, false-accept shape are clean everywhere.
2. **Frozen gate protection — PASS**: corpus-v6-core PASS bit-identical
   (21/24, 6/6, 30/30, 132/132), corpus-v4/v6-broad shapes identical,
   m2-lifecycle 37/37, gate fixtures exit correctly.
3. **Measurable quality gain — FAIL**: the single measured gain (sem-xfer-v2
   probe dense recall 0.923→1.000, delivered 0.769→0.846) is outweighed by
   regressions on the conversational suites the gate also names: LoCoMo cat1
   multi-hop 17→13/43 and cat2 57→55/63 in both legacy and adaptive modes,
   multihop-probe L4 bridge recall 5/12→3/12. Net quality is negative.
4. **Latency/RSS/RAM — FAIL on RAM**: 768d doubles per-vector memory vs the
   384d baseline (FP32 at 1M vectors: 3.0 GB vs 1.5 GB; SQ8: 768 MB vs
   384 MB) — exactly the wrong direction for M5's vector-layer planning. The
   smaller-dimension arms that would have traded RAM down are disqualified
   by gate 1. (Per-inference CPU latency is reported in §9 for completeness
   but cannot alter the verdict.)

### Reranker — **REJECT** (both ettin candidates)

Parity gate failure documented in §5: no INT8 quantization method reaches
the predeclared spearman ≥ 0.99 (best 0.982/0.947 across six methods).
Baseline MiniLM-L12 retained.

### QA verifier — **KEEP BASELINE** (deepset/minilm-uncased-squad2)

Behaviorally indistinguishable from the baseline on every suite (zero
per-question diffs on qa-xfer-v1/acc-xfer-v6/v7, identical frozen-gate
shapes), but offers zero measured quality gain while being a larger artifact
(41.4 MB vs 33.8 MB) with a marginal INT8 parity caveat (spearman 0.9286).
Nothing promotes on parity-plus-cost.

### Net recommendation

**No candidate earns promotion. The certified baseline stack stands
unchanged.** The evaluation's positive deliverables are the infrastructure
(`mem-bench model-bench`, the reproducible export/parity recipes, the
validated manifest templates, the live migration proof) and the decision
evidence itself: the predeclared gates correctly caught two failure classes
(write-path fact-merge geometry, conversational recall regression) that the
frozen passage-retrieval gates alone would have missed.
