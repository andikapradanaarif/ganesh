# Candidate `mem_model.json` templates (PR 1C)

Validated manifests for the controlled offline model experiments in
`evaluations/EVALUATION-stage1-1c-models.md`. These are **templates**, not
production configuration: the certified baseline in `fixtures/` is unchanged,
and any promotion cutover happens only after review of the decision record.

Files are copied into the runtime model directory as `mem_model.json` — see
`scripts/export-candidate-models.py` for the full acquisition/export/parity
recipe. Calibration constants were tuned ONLY on `mem-bench model-probe` plus
`fixtures/questions/dev.v1.json` (`fixtures/corpus`), never on held-out or
transfer suites.

| Template | Role | Candidate |
| --- | --- | --- |
| `leaf-ir-768.mem_model.json` | embedder | MongoDB/mdbr-leaf-ir full 768d |
| `leaf-ir-384.mem_model.json` | embedder | same weights, `truncate_dim: 384` |
| `leaf-ir-256.mem_model.json` | embedder | same weights, `truncate_dim: 256` |
| `ettin-17m.mem_model.json` | reranker | cross-encoder/ettin-reranker-17m-v1 — **parity REJECT, archival only** |
| `ettin-32m.mem_model.json` | reranker | cross-encoder/ettin-reranker-32m-v1 — **parity REJECT, archival only** |
| `squad2-qa.mem_model.json` | QA verifier | manasrpandya/squad2-qa-onnx |

**Status note**: the ettin reranker templates are retained for archival
completeness but must NOT be used — no INT8 quantization method reached the
predeclared FP32-vs-INT8 spearman >= 0.99 parity gate (best 0.982/0.947);
see the evaluation record §5. The QA candidate template carries a marginal
parity caveat (spearman 0.9286) disclosed in §6.
