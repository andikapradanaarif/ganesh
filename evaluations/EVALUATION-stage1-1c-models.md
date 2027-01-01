# Stage 1 / PR 1C — Controlled Offline Local Model Experiments & Promotion Decision Record

Status: CORRECTED — third-pass record. First-pass measurements (commit
`1046f75`) were invalidated by the tokenizer portability bug disclosed in
§0.1; the second pass re-executed everything post-fix. Independent deep
review of the second pass then surfaced further defects in the evaluation
itself (§0.2) — most consequentially the QA verifier's frozen-gate
regression on corpus-v6-broad, which changes the QA verdict to **REJECT** —
and those are corrected in this pass. Every number in this document is a
post-fix measurement unless explicitly marked pre-fix.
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

### 0.1 The tokenizer portability bug that invalidated the first pass

Independent review of the first-pass PR head (`1046f75`) uncovered a latent
portability bug in mem-core: `embed.rs` and `rerank.rs` loaded
`tokenizer.json` **with whatever padding/truncation settings the artifact had
baked in**, while `qa_verify.rs` already stripped them. The frozen baseline
tokenizers ship `padding: null, truncation: null`, so baseline behavior was
never affected — but LEAF-IR's upstream `tokenizer.json` bakes in
`truncation max_length: 128` and `padding: Fixed(128)`. Consequences:

- every LEAF-IR passage longer than 128 tokens was **silently truncated**
  before encoding (measured: 24.4% of corpus-v6-core passages exceed 128
  tokens, up to 588), and
- every short input was padded to length 128, inflating latency.

All first-pass LEAF-IR quality and latency measurements therefore evaluated a
128-token-capped model, not the model as trained (upstream
`max_position_embeddings` is 512). The fix — `with_padding(None)` +
`with_truncation(None)` in both loaders, mirroring `qa_verify.rs`, with
non-vacuous regression tests that prove a baked `Fixed(128)`/`max_length:128`
artifact is defeated — is part of this PR. On the frozen baselines the strip
is a no-op — verified empirically: the post-fix baseline dev.v1 probe is
bit-identical to the pre-fix capture on all 14 questions (only performance
counters differ) — so **every baseline and QA-candidate number from the
first pass remains bit-valid**; only LEAF-IR arms were re-measured (the QA
track was additionally re-run in `--mode dev` per the E2 correction).
Sections affected: §2.1, §3, §4, §7, §8, §9.1/§9.2.

### 0.2 Post-review corrections (third pass)

Independent deep review of the second-pass record surfaced eight findings
(F1–F8) in the evaluation harness, scripts and this document — corrected in
this pass, each traceable to a concrete change:

- **F2 (verdict-changing): the second pass mis-reported the QA verifier as
  "behaviorally indistinguishable across every suite".** In fact the
  squad2-qa candidate **FAILS the frozen corpus-v6-broad gate** (19/24
  coverage vs baseline PASS 21/24, regressions `b04`/`b07` — two questions
  the baseline answers correctly where the candidate abstains). Combined
  with the INT8 parity failure below and the latency/footprint regression,
  the QA verdict changes from KEEP BASELINE to **REJECT** (§6, §10).
- **F5: the parity script's gates were misaligned with this document.**
  `export-candidate-models.py` now enforces the gates as a single authority
  (`PARITY_GATES`): LEAF-IR long-input parity 0.98951 < 0.99 now honestly
  reports `long_parity_ok: false` / `parity_ok: false` (§2.1), and
  squad2-qa's spearman 0.9286 < 0.99 is a hard `PARITY-FAILED` (§2.3), not
  a "caveat". Reranker parity additionally requires real quantized
  operators in the graph — a vacuous FP32 passthrough can never pass.
- **F1: model identity did not version the tokenizer stripping.** The
  embedder/reranker bundle hash now mixes a domain-separated tag when the
  artifact carries baked-in padding/truncation (frozen null/null baselines
  unchanged, bit-identical); the LEAF-IR runtime hashes in §1.2 are the new
  post-F1 identities. An upgrade regression test proves stores watermarked
  with pre-strip identities detect the mismatch and migrate BOTH embedding
  tables correctly.
- **F3/F6: the migration proof and benchmark harness were strengthened.**
  `embedding_migration_live` now verifies exact per-row vector parity in
  both embedding tables against a reference store (with negative controls
  proving the verification detects corruption), and `model-bench` excludes
  warmup from inference counters, enforces role/workload completeness, and
  truly isolates `--only` roles (unselected roles never load). All §9
  numbers were re-measured with the fixed harness and are **exploratory
  directional snapshots**, not p95/p99 certification (deferred to M5-Bench,
  since every candidate already fails quality/trust gates).
- **F8: LoCoMo cat5 conflated evidence recall with abstention quality.**
  §7.1 now separates them; the abstention outcome is identical across arms
  and the baseline's 19/71 confident-leak count is recorded as a future
  quality roadmap input.
- **F4/F7 + nits:** the experiment driver now validates every exit code and
  artifact (missing models/usage errors/INCOMPLETE can never masquerade as
  measurements), fact-merge geometry uses production-accurate CLS pooling
  for bge (§3.2), and the §3.1 intent-accuracy prose matches its table.

*Fourth-pass revision (R1–R6):* a further review round corrected harness
defects without changing any verdict — the driver's migration step now
propagates the exact per-arm candidate (previously every arm silently
certified the leaf-ir-768 default) and verifies the proof line carries the
resolved directory/hash/dim; `model-bench --only` isolation is now total
(excluded roles are never even probed — §9.2a RSS re-measured on the fixed
binary); the F1 upgrade regression test now holds every artifact byte
constant and replicates the exact pre-H1 legacy hash, so it fails if the
preprocessing identity tag is ever removed; and §7.1 now records the
paired question-level cat5 decision transitions (R4) — identical aggregate
buckets had concealed real decision churn, including a newly confident
incorrect response in BOTH retrieval modes.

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

## 1.1 Machine & runtime specs

| Property | Value |
| --- | --- |
| CPU | Intel Core i7-9750H @ 2.60 GHz (AVX2, no AVX-512) |
| Cores | 6 physical / 12 logical |
| RAM | 16 GiB |
| OS | macOS 15.7.9 (24G830) |
| `MEM_ORT_THREADS` | 6 (default — no override in any experiment) |
| `MEM_RERANK_WIDE_WORKERS` | 8 (default) |
| `MEM_WIDE_PRECISE_RERANK_N` | 12 (default) |

All latency numbers in §9 are single-machine measurements on this host with
the machine otherwise idle (quiet-window batches); quality numbers are
thread-count-independent by construction (deterministic ONNX graph
evaluation).

## 1.2 Artifact provenance (exact bytes + sha256)

| Model | File | Bytes | sha256 (full) | Runtime bundle hash |
| --- | --- | --- | --- | --- |
| bge-small-en-v1.5 (baseline embedder) | `fixtures/embedder-model/model-int8.onnx` | 34,014,426 | `6c9c6101a956d62dfb5e7190c538226c0c5bb9cb27b651234b6df063ee7dbfe4` | `a32df1e962aa` |
| ms-marco MiniLM (baseline reranker) | `fixtures/reranker-model/model-int8.onnx` | 34,201,341 | `c5551b3e446396364913c5ad79e9c8411a76d26523b7d87232052ae6c0d0c7fd` | `c5551b3e4463` |
| deepset/minilm-uncased-squad2 (baseline QA) | `fixtures/qa-verifier-model/model-int8.onnx` | 33,784,916 | `209727cb5bfa77e9e60df6ff257078119be73ed86378a563791f2c8021d7f238` | `209727cb5bfa` |
| LEAF-IR INT8 (candidate embedder, all three arms share one weight set) | `.local/model-candidates/leaf-ir-*/model_quantized.onnx` | 220,597 | `8c08cb4ecc00bad721b117a85738c537ceb9b85b3eedc52d9c6906fddaa55718` | 768d `2248f5a66fba` / 384d `5d5025b545c9` / 256d `5417f7c0b5f2` (post-F1 identities; pre-strip identities `ac1c3add7688`/`69e56a58d1e9`/`8a33064baa9e` are invalidated) |
| LEAF-IR INT8 external data | `.local/model-candidates/leaf-ir-*/model_quantized.onnx_data` | 22,954,752 | `e77ea96a124230e23e5bac8e26c3ffe5410154973d8635673fa0220b06c13f8b` | (included in bundle hashes above) |
| squad2-qa INT8 (candidate QA) | `.local/model-candidates/squad2-qa-runtime/model-int8.onnx` | 41,386,605 | `f2fe348137fc16e41db1ac07bba01f6544255c0df10eb82a9fed783d9ea29051` | `88aedef7a0da` |

Ettin FP32/INT8 exports were produced locally by
`scripts/export-candidate-models.py` from the pinned upstream commits in §1
and never promoted; their parity failure is documented in §2.2/§5. The three
LEAF-IR arms differ only in the Matryoshka truncation dimension applied at
runtime (768/384/256) — one weight set, three runtime manifests, hence three
distinct bundle hashes over identical bytes.

## 2. Pre-benchmark parity verification

### 2.1 LEAF-IR — short-input PASS, long-input FAIL (`parity_ok: false` per the enforced gate)

FP32 PyTorch reference pipeline (BertModel + attention-mask mean pooling +
learned dense projection + L2 normalize — the exact sentence-transformers
module chain from the pinned `modules.json`) vs upstream INT8 ONNX
`sentence_embedding`, measured **after the tokenizer fix** with
`no_padding()`/`no_truncation()` on both sides. The pre-fix parity run (mean
0.99506 over 16 short sentences) measured only the ≤128-token regime because
the artifact's baked-in truncation silently capped both sides; the post-fix
run separates short and long fidelity:

- **short set** (16 diverse sentences, all ≤ 128 tokens): mean cosine
  **0.99494** (gate ≥ 0.99), min 0.99252, zero NaN/Inf rows — PASS.
- **long set** (4 sentences of >200 words each, exercising the 129–512-token
  regime the model was actually trained for — upstream
  `max_position_embeddings` is 512): mean cosine **0.98951**, min 0.98904
  (per-sentence 0.9890/0.9900/0.9898/0.9893), zero NaN/Inf rows — **just
  below the 0.99 gate** — the enforced `PARITY_GATES` verdict is therefore
  `long_parity_ok: false` and overall **`parity_ok: false`** (the script
  exits 1). Per the predeclared discipline this alone suffices to reject the
  candidate; the behavioral tracks were still executed and are recorded so
  the failure modes are documented rather than speculative.

Honest interpretation: INT8 quantization noise accumulates over sequence
length in mean pooling, so long-input parity lands marginally under gate
while short-input parity passes clearly. This is a quantization-fidelity
caveat on long documents, recorded here as a cost of the candidate; it is
NOT evidence the model cannot represent long inputs (cosine 0.989 still
preserves geometry closely), but it weakens the exactness argument for
long-document ingest. The behavioral tracks (§4/§7/§8) are the arbiter.

**512-vs-128 training evidence, reported honestly:** the architecture
supports 512 positions (`max_position_embeddings` 512 in `config.json`,
`model_max_length` 512 in `tokenizer_config.json`) and the teacher it was
distilled from (`snowflake-arctic-embed-m-v1.5`) is a 512-token model — yet
upstream's own shipped `tokenizer_config.json` ALSO carries `max_length:
128`, i.e. MongoDB's reference pipeline itself truncates to 128 tokens by
default. The model card does not state the training sequence length
explicitly. So the truthful statement is: the weights can *attend* up to
512 positions and upstream does not forbid longer input, but upstream's own
packaging treats 128 tokens as the operating point, and our INT8 parity
evidence for the 129–512 regime is marginal rather than clean.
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

### 2.3 squad2-qa — FAIL (`PARITY-FAILED` per the enforced gate)

Upstream ships no PyTorch checkpoint; the FP32 ONNX graph in the pinned repo
is the only available FP32 reference (reported honestly). FP32 ONNX vs INT8
ONNX margins on 8 calibration pairs (answerable + unanswerable):

- Spearman **0.9286**, sign agreement **1.00** (every answerable/unanswerable
  decision identical), max absolute margin difference 2.315.
- **Gate verdict (third-pass correction):** the predeclared QA parity gate is
  Spearman ≥ 0.99 AND sign agreement 1.0. Spearman 0.9286 < 0.99 is a hard
  `PARITY-FAILED` — the second pass's framing of this as a mere "documented
  caveat" was a misapplication of the predeclared gate and is corrected here.
- **Masking correction (second pass):** the first-pass parity script isolated
  the passage span by `token_type_ids`, which are all-zero on RoBERTa — the
  fallback wrongly admitted question tokens as answer candidates. The
  corrected script uses `sequence_ids == 1` exactly like `qa_verify.rs`. On
  this calibration set the measured margins are numerically unchanged (the
  question tokens never won the span argmax on these 8 pairs), so the
  spearman/sign-agreement values above stand — but the measurement is now
  correct by construction rather than by luck.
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
| leaf-ir-768 | 768 | 0.510 (0.473) | 0.372 (0.421) | 0.76 | 0.445/0.395 |
| leaf-ir-384 | 384 | 0.544 (0.503) | 0.406 (0.457) | 0.84 | 0.475/0.425 |
| leaf-ir-256 | 256 | 0.547 (0.513) | 0.412 (0.463) | 0.80 | 0.488/0.438 |

(post-fix re-measurement; the probe stimuli are short so the shift vs the
invalidated first pass is small — intent accuracy moved 0.88→0.84 at 384d
and 0.84→0.80 at 256d; the suggested floors are unchanged, and the dev.v1
validation in §3.3 re-confirmed them behaviorally.)

LEAF-IR's cosine distribution is compressed into a much narrower band than
bge-small (positives around 0.51–0.55 vs 0.74–0.79), so the frozen bge floors
would reject virtually all genuine evidence — per-candidate calibration is
mandatory, exactly as the portability manifest design anticipates.
Matryoshka truncation IMPROVES the probe geometry (intent accuracy 0.76 →
0.84 at 384d), consistent with MRL training emphasis on leading dimensions.

### 3.2 Fact-merge separation (write-side safety)

Measured fact-vs-fact cosines in document space on the **canonical frozen
pair set** (6 paraphrase pairs that must be mergeable, 6 same-entity
distinct-fact pairs that must never merge, plus the polarity-opposed
regression pair from the stale-suite root cause) — reproducible via
`scripts/export-candidate-models.py fact-merge-geometry` with corrected
tokenization. (The first pass measured an ad-hoc pair set that was never
committed; the canonical set replaces it, so these numbers supersede the
invalidated first-pass table rather than reproducing it.)

| config | paraphrase min/mean | distinct max/mean | gap (min-para − max-distinct) | polarity pair cosine (sentence / short) |
| --- | --- | --- | --- | --- |
| bge-small (CLS-pooled, matching the production manifest) | 0.939 / 0.974 | 0.741 / 0.668 | **0.198** | 0.8922 / 0.8665 — **below 0.92: correctly never merges** |
| leaf-ir-768 | 0.916 / 0.970 | 0.867 / 0.791 | 0.049 | 0.9750 / 0.9596 — **above 0.92: false-merges** |
| leaf-ir-384 | 0.917 / 0.972 | 0.880 / 0.800 | 0.037 | 0.9764 / 0.9644 — **above 0.92: false-merges** |
| leaf-ir-256 | 0.920 / 0.974 | 0.885 / 0.806 | 0.035 | 0.9771 / 0.9643 — **above 0.92: false-merges** |

The post-fix measurement is **stronger** than the first-pass risk note in
both directions:

1. **No threshold can separate the classes for LEAF-IR.** The
   polarity-opposed pair ("allows remote work" vs "restricts remote work",
   which must NEVER merge) scores 0.96–0.98 in every arm — *higher* than the
   paraphrase minimum 0.916–0.920 (which MUST merge). Any threshold high
   enough to protect the polarity pair (>0.977) also blocks genuine
   paraphrase consolidation; any threshold low enough to consolidate
   paraphrases (<0.916) merges the contradiction. The failure is structural,
   not calibrational: LEAF-IR's compressed geometry does not encode
   polarity opposition for near-identical phrasings. This is the exact root
   cause of the `stale` dependency-adaptation regression and the
   memory-lifecycle corruption in §4.3/§8 — and it is independent of the
   tokenizer bug (fact texts are short, so these numbers are identical
   pre- and post-fix; what the first pass lacked was the canonical pair set
   and the polarity-pair measurement).
2. **bge's margin is wide in both directions**: gap 0.198 (CLS-pooled —
   third-pass correction: the second-pass table measured bge with mean
   pooling, which does not match the production `EmbedderManifest` default;
   the CLS-pooled numbers here are the geometry the write path actually
   experiences), polarity pair at 0.867–0.892, comfortably below the frozen
   0.92 default.

Validation: `cargo test --release -p mem-core --test facts_embedding_merge`
passes **13/13 under the baseline and under all three LEAF-IR arms** — the
test's fixed fact corpus does not contain polarity-opposed near-duplicates,
which is precisely why the harder `stale`/memory-lifecycle suites (§4.3/§8)
were needed to surface the failure.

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
threshold. (Re-verified post-fix: the dev.v1 probe funnel summaries are
unchanged for every arm, so the runtime manifests in
`docs/model-manifests/` needed no recalibration — the probe stimuli are
short and never hit the truncation cap.)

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
superseded roster (`answerable roster is 11, expected 24`), so in gate mode
every arm — baseline included — reports INCOMPLETE there. The second pass
runs sem-xfer-v2 (and qa-xfer-v1/acc-xfer-v6/acc-xfer-v7 in Track 3) in
`--mode dev`, which skips the stale spec while keeping the per-question
scoring apples-to-apples across arms; all four arms report DEVELOPMENT
9/11, 2/3 with zero INCOMPLETE contamination. The corpus-v4 FAIL is likewise
baseline-intrinsic (frozen pipeline answers i05/i06; i05 is the key's own
erratum — answering it is desirable) and every arm reproduces it exactly.

Per-tag coverage tables are bit-identical across all four arms on
corpus-v6-core, corpus-v4 and corpus-v6-broad — zero coverage
redistribution. This parity was verified **per-question** post-fix: 0/43
rows differ on v6-core and 0/39 on v4 between baseline and every LEAF-IR
arm.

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
| leaf-ir-768/384/256 | corpus-v4 | 0.800 | 0.800 | 0.800 | 0.800 | 0 |
| bge | corpus-v6-core | 1.000 | 1.000 | 1.000 | 0.852 | 0 |
| leaf-ir-768/384/256 | corpus-v6-core | 1.000 | 1.000 | 1.000 | 0.852 | 0 |

**Measured quality gain:** on the sem-xfer-v2 transfer probe, EVERY LEAF-IR
arm lifts dense recall 0.923 → 1.000 and delivered recall 0.769 → 0.846. The
per-question difference is exactly `u08` (Napoleon coronation/Waterloo
compound date): baseline abstains; all LEAF-IR arms answer. Honest scoping:
at the end-to-end scored level u08 remains a MISS in every arm — the fact
"at the Battle of Waterloo in June 1815" is only partially evidenced by the
returned set — so the improvement is a retrieval-stage recall gain plus a
status gain, not a fact-hit gain. Post-fix correction: the v4 dense-recall
dip the first pass recorded (0.800 → 0.767) **disappears entirely** — it was
a truncation artifact. With correct encoding, every LEAF-IR arm's dense lane
recalls exactly what the baseline recalls on v4 (0.800 at every funnel
stage). More broadly, every probe funnel row in this table was re-verified
post-fix and is otherwise unchanged; the retrieval behavior of the factoid
corpora is dominated by BM25+reranker and is robust to the dense-space
difference.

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

| arm | verdict (post-fix) | invariant failures (post-fix) |
| --- | --- | --- |
| bge-small | **PASS** — all 9 invariants green | none |
| leaf-ir-256 | **FAIL** | `historical_as_of_accuracy` 27/30, `conflict_detection` **0/3** |
| leaf-ir-384 | **FAIL** | `historical_as_of_accuracy` 26/30, `conflict_detection` **0/3** |
| leaf-ir-768 | (see §8 — measured in the Track-5 matrix) | |

**Post-fix reproduction note:** the corruption reproduces after the tokenizer
fix, mildly attenuated — `latest_belief_accuracy` (pre-fix FAIL 8/9) and
`anti_bloat_stability` (pre-fix FAIL 2/3) now PASS 9/9 and 3/3 in both
truncated arms, but the core write-path failures are unchanged:
`conflict_detection` 0/3 in both arms (conflicting facts collapsed to one
row or lost) and `historical_as_of_accuracy` still wrong on 3–4 of 30
temporal probes. This confirms the failure is **structural geometry, not a
truncation artifact** — durable facts are short texts that never hit the
128-token cap, exactly as the canonical polarity-pair measurement in §3.2
predicts.

Mechanism evidence (post-fix): `facts_total` at the end of the 200-session
run is **433 (leaf384) / 434 (leaf256) vs baseline 438** — a write-side
deficit of 4–5 facts, the direct signature of **distinct durable facts
being falsely merged** (merged facts vanish from the total). The read-side
corruption (wrong historical values) follows from merge-corrupted
supersession chains. Adapter parity and citation integrity remain perfect —
the failure is purely the write-side merge geometry.

This is the realization of the risk documented in §3.2, now strengthened to
a proof: no single `fact_merge_threshold` can separate genuine paraphrases
from polarity-opposed contradictions in LEAF-IR's compressed geometry. The
`facts_embedding_merge` unit suite (13/13 pass in every arm, re-verified
post-fix) does not stress polarity-opposed near-duplicates at all.

Per the predeclared discipline, the threshold may NOT be re-tuned using this
suite — memory-lifecycle is a held-out stress suite, and single-shot rules
forbid held-out-informed calibration. The finding stands as a trust-gate
input to the promotion verdict. Post-fix verdict on the truncated arms: leaf-ir-384 and leaf-ir-256 violate
predeclared gate 1 (zero durable fact false-merges) and are disqualified
regardless of their retrieval quality. leaf-ir-768's memory-lifecycle
result is part of the Track-5 matrix in §8 — the first pass recorded a clean
PASS for it, but that measurement was pre-fix and is re-measured here.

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
| corpus-v6-broad (gate) | **PASS** 21/24, 6/6 insuff, 30/30, 126/126 | **FAIL** 19/24, 6/6 insuff, 30/30, 114/114 | **CANDIDATE REGRESSES: `b04`/`b07` answered by baseline, abstained by candidate** |
| corpus-v4 (gate) | FAIL 24/24, 4/6, 30/30, 156/156 | FAIL 24/24, 4/6, 30/30, 156/156 | identical shape |
| qa-xfer-v1 (dev mode) | 8/8 coverage, 2/6 insuff, 72/72 cites | 8/8 coverage, 2/6 insuff, 72/72 cites | **zero per-question diffs** (14/14 identical) |
| acc-xfer-v6 (dev mode) | 7/8 coverage, 4/6 insuff, 54/54 cites | 7/8 coverage, 4/6 insuff, 54/54 cites | zero per-question diffs |
| acc-xfer-v7 (dev mode) | 6/8 coverage, 3/6 insuff | 6/8 coverage, 3/6 insuff | zero per-question diffs |

Question-level audit: on qa-xfer-v1 every one of the 14 questions returns
identical `(expected, actual, hit/miss)` triples in both arms, including the
four pre-existing pipeline false-accepts q09/q10/q12/q14 — those are
acceptance-path behaviors of the frozen pipeline (coverage gates pass before
QA is even consulted), present identically in the baseline. Zero NEW
false-accepts, zero lost abstentions on that suite. corpus-v4 `i05`/`i06`
behave exactly as in the baseline (both answered; i05 is the key's erratum).

**The candidate is NOT behaviorally indistinguishable (third-pass
correction, F2).** The second-pass version of this section claimed parity
across every suite; that claim was wrong. On the frozen corpus-v6-broad
gate the candidate **fails where the baseline passes**: coverage drops
21/24 → 19/24 because `b04` (*Which novel did the user abandon partway
through?*) and `b07` (*How often does the Project B controller record sensor
readings?*) — both answered correctly under the baseline verifier — flip to
false `insufficient_context` abstentions under the candidate. The
candidate's compressed answerable margins (§2.3) are not decoration: on
these two questions the compressed margins cross the frozen 0.0 decision
boundary the wrong way. A verifier that manufactures abstentions on
answerable questions degrades the pipeline's core contract.

Startup smoke margins (16-pair probe): baseline answerable mean 14.62 /
min 12.21, unanswerable mean −8.80 / max −1.96; candidate answerable mean
10.73 / min 7.33, unanswerable mean −8.77 / max −2.33. Both are cleanly
separated at the frozen threshold 0.0; the candidate's answerable margins are
somewhat narrower but far from the decision boundary.

Parity verdict (third-pass correction): the candidate's FP32-vs-INT8 margin
parity is **spearman 0.9286** (sign agreement 1.00, max abs margin diff
2.315) — a hard `PARITY-FAILED` against the predeclared QA gate (Spearman ≥
0.99 AND sign agreement 1.0), now enforced as such by
`export-candidate-models.py`. The second pass's claim that "the spec set no
explicit numeric parity gate for the QA role" was incorrect — the gate
exists and the candidate fails it.

Artifact size: candidate 41.4 MB vs baseline 33.8 MB — and a median +49…+131%
slower per verification call depending on workload (§9.3).

## 7. Track 4 — Conversational retrieval & multi-hop probe

LoCoMo retrieval-only evaluation (`locomo10.json`, 2 conversations, top-k 10,
zero provider calls) in both legacy and adaptive (`--search-mode adaptive
--max-tier L4`) modes, plus the zero-LLM `multihop-probe` (12 indirect 2-hop
scenarios + 4 adversarial negative controls).

### 7.1 LoCoMo cat1–cat5 evidence recall@10 (retrieval-only, legacy mode)

| arm | cat1 multi-hop | cat2 temporal | cat3 open-domain | cat4 single-hop | cat5 abstention |
| --- | --- | --- | --- | --- | --- |
| bge-small | **17/43** | 57/63 | 5/13 | **106/114** | **53/71** |
| leaf-ir-768 (post-fix) | 13/43 | **58/63** | 5/13 | 103/114 | 52/71 |

(post-fix re-measurement. The first pass recorded leaf768 at
13/55/6/104/53; post-fix the open-domain cat3 gain disappears and small
cat4/cat5 regressions appear — total recall 231/304 vs baseline 238/304.
The cat1 multi-hop regression reproduces exactly: 17 → 13.)

**cat5 measures two different things (third-pass correction, F8).** The
cat5 column above is *evidence recall@10* — how often retrieval surfaces
the evidence an abstention-correct answer needs — and it regresses slightly
(53/71 → 52/71). The *abstention outcome* itself is identical in both arms:
`correct` 52/71, `strict_insufficient` 18/71, `confident_leak` 19/71 —
because cat5 answers are produced by the acceptance layer over whatever
retrieval delivers. The baseline's **19/71 confident-leak count
is a pre-existing quality problem in the frozen pipeline, not a regression**
— it is recorded here as an explicit future quality roadmap input
(nearly 27% of abstention questions leak a confident wrong answer even
under the certified baseline).

**Identical aggregate totals mask real decision churn (fourth-pass
correction, R4).** The paired question-level comparison tells a different
story than the identical 52/18/19 buckets: individual questions DO cross
acceptance boundaries in both directions. Exact cat5 decision transitions,
paired per question between the bge and leaf768 arms:

*legacy mode — 4/71 changed decisions:*

| question (conversation) | bge-small | leaf-ir-768 | classification |
| --- | --- | --- | --- |
| What kind of counseling workshop did Melanie attend recently? (conv-26) | uncertain | strict insufficient | uncertain → strict_insufficient (correct → correct) |
| What kind of place does Melanie want to create for people? (conv-26) | **supported** | uncertain | confident leak → correct (**recovered leak**) |
| How is Jon's store doing? (conv-30) | uncertain | **supported** | uncertain → confident (**newly confident incorrect — a fresh leak**) |
| What does Jon's tattoo symbolize? (conv-30) | strict insufficient | uncertain | strict_insufficient → uncertain (correct → correct) |

*adaptive mode — 6/71 changed decisions:* the same four, plus two further
`supported → uncertain` recoveries (How did Caroline feel while watching
the meteor shower? and What motivated Melanie to pursue counseling?, both
conv-26). Adaptive-mode leak buckets move 20/33/18 → 18/35/18 — slightly
more conservative under leaf768 — yet the **newly confident incorrect
response on "How is Jon's store doing?" appears in BOTH modes**: a
question the baseline answers only uncertainly, leaf768 answers with full
`supported` confidence — precisely the regression class promotion gates
exist to catch, and invisible in aggregate totals because the leak count
stays 19 in both arms while the *composition* of the leaks churns.

**Discipline note for future promotion gates:** aggregate recall/abstention
totals are necessary but never sufficient. Every future model comparison
must report paired question-level decision transitions — newly confident
incorrect, recovered confident incorrect, lost correct, newly correct, and
changed abstention decisions — because identity of buckets can conceal
churn in exactly the failure classes (confident wrong answers) the gates
exist to prevent.

**The sem-xfer probe gain does NOT generalize to conversational retrieval —
it reverses.** leaf-ir-768 loses 4 multi-hop hits (−24% of baseline's
multi-hop recall), 3 single-hop and 1 abstention hit against a single
temporal gain. The fact-recall geometry that helps on Wikipedia
paraphrase probes hurts on conversational evidence, consistent with the
memory-write-path regressions below: LEAF-IR's compressed geometry is tuned
for topical similarity, and the memory pipeline depends on fine-grained
distinctions. Adaptive-mode (`--max-tier L4`) numbers are identical in
shape on the 2-conversation fixture (the profile-retrieval stage never
activates at this scale — zero profile activations in every arm, so no
per-stage profile latency breakdown exists to report; end-to-end mean
question latency was 5751 ms baseline vs 4032 ms leaf768 in legacy mode,
a difference dominated by the reranker workload shape, not the embedder).
The regression is recall-side, not bridging-logic-side.

### 7.2 multihop-probe (baseline reference)

| arm | L4 individual bridge recall | L4 pair-any | L4 pair-both | L3 | negative-control leaks | adapter parity | citation references |
| --- | --- | --- | --- | --- | --- | --- | --- |
| bge-small | **5/12 (0.417)** | 4/6 | 1/6 | 0/12 | **0** | 18/18 | 90/90 verified |
| leaf-ir-768 (post-fix) | 4/12 (0.333) | 4/6 | **0/6** | 0/12 | **0** | 18/18 | 90/90 verified |

Indirect multi-hop bridging regresses under leaf-ir-768 post-fix (5/12 →
4/12 individual; the pair-both-bridges measure drops 1/6 → 0/6) — milder
than the first pass's truncated-encoding measurement (3/12) but still a
regression, and the bridge-entity associations depend on the same
fine-grained semantics that weaken elsewhere. Trust invariants (zero
adversarial leaks, full REST=MCP parity, citation integrity) hold in every
arm.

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
| memory-lifecycle | PASS — all 9 invariants | **FAIL — `historical_as_of_accuracy` 28/30, facts_total 436 vs baseline 438** (post-fix; see below) |
| stale | PASS 31/31 | **FAIL 26/30** — stale-premise regression (§10 gate 1) |
| live migration proof (bge 384d → leaf 768d store) | n/a | **PASS** — mixed-space protection, lossless rollback, cutover, post-cutover parity all verified with real models (`embedding_migration_live`); bundle hash transition `a32df1e962aa`→`2248f5a66fba` (post-F1 identity) |

The migration proof is a positive infrastructure result independent of the
promotion outcome: PR 1A's staged-migration mechanics work end-to-end with
the real candidate weights (re-verified post-fix for all three arms). In
the third pass the proof was hardened (F3) into a corruption-proof
certification: exact per-row vector parity in BOTH the passage and
durable-fact embedding tables against a reference store born under the
candidate identity, negative controls proving the verifier detects
constant-vector duplication and id permutation, exact passage-id retrieval
assertions, and dense-only rank-1 verification over zero-lexical-overlap
anchor probes — passing for all three LEAF-IR arms. One honest empirical
finding surfaced and is recorded for M5 planning: dynamic INT8 quantization
computes activation scales per batch-tensor, so the same text embedded in
different batch compositions is NOT bit-stable (measured cosine spread
0.9920–0.9962 on the test corpus) — vector equality assertions must use
noise-aware thresholds (the proof uses per-row cosine ≥ 0.98 plus mean ≥
0.99, cleanly between the noise floor and the worst corruption signal
~0.958), never bit-exactness.

**The most important post-fix correction in this document:** the first pass
recorded leaf-ir-768 PASSING memory-lifecycle cleanly (facts_total 438,
matching baseline) and concluded the write-path corruption was a
Matryoshka-truncation-only phenomenon. Post-fix, leaf-ir-768 **FAILS** the
same suite (`historical_as_of_accuracy` 28/30, facts_total 436 vs 438 — two
durable facts falsely merged away). The pre-fix pass was itself an artifact
of the tokenizer bug: fact texts are short, so neither padding nor
truncation should affect their embeddings in exact arithmetic — yet the
measured merge behavior differs, which means the baked `Fixed(128)` regime
was perturbing INT8 activation statistics enough to accidentally depress
the borderline cosine pairs below threshold (the exact micro-mechanism is
not fully isolated; what is certain is the empirical outcome, reproduced
here with correct encoding). With correct encoding the true geometry is
exposed and even the full-dimension arm false-merges. Combined
with the canonical polarity-pair proof in §3.2 (no threshold can separate
paraphrases from contradictions at any dimension), the write-path
disqualification now covers **all three arms**, not just the truncated
ones.

## 9. Latency, memory footprint & 1M-vector RAM tradeoffs

**Exploratory directional snapshots, not certification.** All numbers in
this section were re-measured in the third pass with the corrected harness
(F6: warmup excluded from counters, true `--only` role isolation,
completeness enforced) at `--warmup 3 --reps 10`, back-to-back on the
otherwise-idle machine. They are directional inputs only — p95/p99 latency
certification is deferred to M5-Bench (`warmup=10, reps>=50/100`) because
every candidate already fails quality/trust gates, making precise latency
certification moot. Noise calibration is visible in the data itself: the
three LEAF-IR arms run the *identical* ONNX graph (Matryoshka truncation is
post-inference), yet their per-workload timings diverge by up to ~40–70%
across the measurement sequence (ordering/thermal effects) — cross-arm
timing differences are therefore pure noise and only the leaf-vs-bge
*architectural* comparison is meaningful.

### 9.1 Embedder (p50/p95 ms)

| workload | bge-small | leaf-ir-768 | leaf-ir-384 | leaf-ir-256 |
| --- | --- | --- | --- | --- |
| query single | 4.20/4.67 | **1.66/1.83** | 2.80/3.43 | 1.75/2.22 |
| doc batch w1 short | 6.39/7.49 | **2.15/2.28** | 4.29/13.45 | 2.72/3.36 |
| doc batch w1 long | 58.64/91.36 | **26.22/31.26** | 35.53/42.21 | 36.96/38.79 |
| doc batch w16 short | 71.49/159.19 | **30.73/38.32** | 47.63/91.29 | 30.79/35.41 |
| doc batch w16 long | 1395.98/1498.26 | **518.93/588.86** | 486.80/564.14 | 525.62/587.07 |
| doc batch w32 short | 139.92/152.74 | **71.39/75.55** | 71.26/77.49 | 81.68/138.79 |
| doc batch w32 long | 2446.96/3144.17 | **1116.13/1340.46** | 1028.53/1295.76 | 1120.03/1504.80 |

Corrected latency story: LEAF-IR is faster than bge-small on every embedder
workload — the leaf768/bge p50 ratio ranges **1.96–2.98×** in this
measurement — because it is genuinely the smaller transformer (6 layers vs
12 at the same 384 hidden width), and both models now encode at true
sequence lengths. The first-pass
numbers were doubly distorted: baked `Fixed(128)` padding inflated every
short input to a 128-token encode while baked truncation capped every long
document at 128 tokens. The identical-graph cross-arm spread in the table
(e.g. w1-long 26.93 vs 31.17 vs 47.01 ms across arms measured in sequence)
is measurement noise, not geometry — the transformer cost is constant
across arms because truncation happens after inference.

Architecture note: LEAF-IR is **6 layers × 384 hidden width** plus a
learned 384→768 dense projection — NOT 768 width. The output dimension
comes from the projection, not the backbone, which is why the backbone cost
sits far below bge-small's 12-layer transformer.

### 9.2 RAM projection at 1M vectors (decisive for M5)

| config | dim | FP32 | SQ8 |
| --- | --- | --- | --- |
| bge-small | 384 | 1465 MiB | 366 MiB |
| leaf-ir-256 | 256 | 977 MiB | 244 MiB |
| leaf-ir-384 | 384 | 1465 MiB | 366 MiB |
| leaf-ir-768 | 768 | **2930 MiB** | **732 MiB** |

leaf-ir-768 exactly doubles vector RAM — the wrong direction, and the smaller
arms that would have saved memory are disqualified (§4.3).

### 9.2a Measured process peak RSS (apples-to-apples, truly role-isolated)

Per-process `peak_rss_kib` of the benchmark process, measured with the
R3-fixed harness — `--only embed` never initializes the reranker/QA
sessions and `--only qa` never initializes the embedder/reranker (the
subcommand now dispatches before any global enforcement, enforcement and
cascade installation are per-selected-role, and `model_dim()` is never
touched for filtered-out embedders), so these are genuine single-role
footprints (KiB exactly as measured):

| configuration | peak_rss_kib | approx MiB |
| --- | --- | --- |
| embed-only bge-small (baseline) | 1,478,068 | 1443 |
| embed-only leaf-ir-768 | 1,033,992 | 1010 |
| embed-only leaf-ir-384 | 1,034,352 | 1010 |
| embed-only leaf-ir-256 | 1,034,904 | 1010 |
| qa-only baseline QA | 107,676 | 105 |
| qa-only squad2-qa candidate | 144,732 | 141 |

(The second pass's RSS table measured with the unfixed harness, which
eagerly initialized every role in every run — those numbers were not
role-isolated and are superseded. The full-stack baseline row is dropped
for the same reason; it can be regenerated with the fixed harness when M5
certification runs. Fourth-pass note: even the third-pass QA rows were
contaminated — `model_dim()` initialized the embedder unconditionally in
every `--only qa` run, inflating both rows by the embedder's footprint;
the table above is re-measured on the R3-fixed binary where excluded roles
are never even probed. Peak RSS for the small-footprint QA processes is
itself noisy across repeated runs — baseline 107,676–122,184 KiB,
candidate 144,732–176,056 KiB over three replications — so the footprint
penalty is honestly a range, **+29 to +64 MiB**, not a point figure.) The
embed-only RSS delta favors LEAF-IR (smaller ONNX graph + arena) but is
harness-dominated and constant-factor; the scaling term that matters at M5
corpus sizes is the per-vector table in §9.2, where leaf-ir-768 doubles
memory.

### 9.3 QA verifier (p50/p95 ms)

| workload | baseline MiniLM | squad2-qa candidate | slowdown (median of 3 runs) |
| --- | --- | --- | --- |
| single short | **6.75/7.83** | 10.28/10.71 | +52% (range +33…+72%) |
| single long | **106.37/202.04** | 232.45/368.18 | +119% (range +79…+123%) |
| top3 short | **25.97/28.31** | 38.73/39.73 | +49% (range +47…+119%) |
| top3 long | **337.87/653.11** | 781.13/1113.54 | +131% (range +128…+158%) |

The candidate is uniformly slower in every replication — median slowdowns
**+49% to +131%** depending on workload, with the full replicated range
+33% to +158% (fourth-pass correction: the third pass's single-run "+36% to
+87%" understated the long-window penalty; these workloads are noisy at
reps=10, so medians and ranges across three quiet-machine replications are
reported rather than a single run's point figures) — consistent with its
larger artifact and the REJECT verdict. Table values are the exact p50/p95 measurements
of whichever replication produced the median ratio for that workload.

### 9.4 Reranker baseline reference (unchanged in all configurations)

Narrow `score_batch` scales linearly with width (w64 long p50 9743 ms); the
wide path saturates at ~1620 ms for widths ≥ 16 regardless of width —
the parallel-worker design operating as intended. Full table in
`.local/stage1-1c-results/mbench-baseline-full.json` (not committed).

### 9.5 Verdict interaction

Latency never alters a verdict here: the embedder decision is sealed by
quality gates before latency is weighed. The refreshed directional
measurement favors LEAF-IR (~2.0–3.0× faster encoding across workloads in the
final isolated measurement — a
genuine architectural win, since 6 layers beat 12 at equal width) — and it
changes nothing, because the parity discipline and gates 1 and 3 fail
first. The 2× per-vector RAM of the only dimension-complete arm reinforces
KEEP BASELINE.

## 10. Promotion verdicts (predeclared gates applied strictly)

### Embedder — **KEEP BASELINE** (bge-small-en-v1.5, 384d)

Pre-gate note (third-pass correction): LEAF-IR also fails the pre-benchmark
parity discipline outright — long-input FP32-vs-INT8 mean cosine 0.98951 is
below the predeclared 0.99 gate (`parity_ok: false`, §2.1). Strictly, the
candidate never reaches the behavioral tracks at all; they were executed and
are recorded here so the failure modes are documented rather than
speculative, and they independently confirm the verdict.

Gate-by-gate for the sole surviving candidate arm (leaf-ir-768; the 384/256
Matryoshka arms failed gate 1 directly via durable-fact false-merges in
memory-lifecycle — and post-fix leaf-ir-768 fails the same suite, so the
write-path disqualification now covers all three arms):

1. **Zero trust regressions — FAIL (now decisive at every dimension)**:
   post-fix, memory-lifecycle FAILS at 768d too
   (`historical_as_of_accuracy` 28/30, facts_total 436 vs baseline 438 —
   the pre-fix clean pass was an artifact of the tokenizer bug, §8), and the
   truncated arms fail harder (`conflict_detection` 0/3 in both).
   Independently, the stale suite reproduces its dependency-detection
   regression at 768d (26/30 vs baseline 31/31: stale premises served after
   the flip, dependency alerts never firing). The canonical polarity-pair
   measurement (§3.2) supplies the mechanism the first pass lacked: no
   merge threshold can separate genuine paraphrases from polarity-opposed
   contradictions in LEAF-IR geometry — "allows remote work" vs "restricts
   remote work" scores 0.9596–0.9771 in every arm, *above* genuine
   paraphrase minimums, while bge holds it at 0.8665–0.8922 (CLS-pooled),
   safely below.
   Citation integrity, adapter parity, negative-control leaks, and
   false-accept shape remain clean everywhere.
2. **Frozen gate protection — PASS**: corpus-v6-core PASS bit-identical
   (21/24, 6/6, 30/30, 132/132), corpus-v4/v6-broad shapes identical,
   m2-lifecycle 37/37, gate fixtures exit correctly.
3. **Measurable quality gain — FAIL**: the single measured gain (sem-xfer-v2
   probe dense recall 0.923→1.000, delivered 0.769→0.846 — re-verified
   post-fix, though it converts to zero additional end-to-end scored hits)
   is outweighed by regressions on the conversational suites the gate also
   names: LoCoMo cat1 multi-hop 17→13/43 in both legacy and adaptive modes
   (total recall 231/304 vs baseline 238/304 post-fix), multihop-probe L4
   individual bridge recall 5/12→4/12 and pair-both-bridges 1/6→0/6.
   Net quality is negative.
4. **Latency/RSS/RAM — FAIL on RAM**: 768d doubles per-vector memory vs the
   384d baseline (FP32 at 1M vectors: 2930 MiB vs 1465 MiB; SQ8: 732 MiB vs
   366 MiB) — exactly the wrong direction for M5's vector-layer planning. The
   smaller-dimension arms that would have traded RAM down are disqualified
   by gate 1. Per-inference CPU latency post-fix mildly favors the candidate
   (§9.1) and cannot alter the verdict.

### Reranker — **REJECT** (both ettin candidates)

Parity gate failure documented in §5: no INT8 quantization method reaches
the predeclared spearman ≥ 0.99 (best 0.982/0.947 across six methods).
Baseline MiniLM-L12 retained.

### QA verifier — **REJECT** (manasrpandya/squad2-qa-onnx)

Reclassified in the third pass (F2/F5) — the second pass's KEEP-BASELINE
framing understated three independent failures, each sufficient:

1. **Frozen-gate quality regression**: the candidate FAILS corpus-v6-broad
   where the baseline PASSes (coverage 19/24 vs 21/24) — `b04`/`b07` flip to
   false abstentions because the candidate's compressed answerable margins
   cross the frozen 0.0 decision boundary the wrong way (§6). The
   "behaviorally indistinguishable" claim was simply wrong.
2. **INT8 parity failure**: spearman 0.9286 < the predeclared 0.99 gate
   (`PARITY-FAILED` per the enforced `PARITY_GATES`, §2.3) — the margin
   compression is the direct mechanism of the b04/b07 regression.
3. **Cost regression with zero compensating gain**: 41.4 MB vs 33.8 MB,
   +29…+64 MiB process peak RSS across replications, and a median
   +49…+131% slower per verification call depending on workload (§9.3)
   while offering zero measured quality improvement anywhere.

Baseline deepset/minilm-uncased-squad2 retained.

### Net recommendation

**No candidate earns promotion. The certified baseline stack stands
unchanged.** The evaluation's positive deliverables are the infrastructure
(`mem-bench model-bench`, the reproducible export/parity recipes, the
validated manifest templates, the live migration proof) and the decision
evidence itself: the predeclared gates correctly caught two failure classes
(write-path fact-merge geometry, conversational recall regression) that the
frozen passage-retrieval gates alone would have missed.
