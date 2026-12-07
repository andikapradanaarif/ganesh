# Evaluation M3 Final — Mode-2 Live-LLM Benchmark

**Commit:** `643904bb1b036ed7dd76bac37162da896210192d`  
**Live model:** `gemini-3.5-flash-lite` through Gemini's OpenAI-compatible endpoint, temperature 0  
**Certified local models:** embedder `6c9c6101a956d62dfb5e7190c538226c0c5bb9cb27b651234b6df063ee7dbfe4` (34,014,426 B); reranker `c5551b3e446396364913c5ad79e9c8411a76d26523b7d87232052ae6c0d0c7fd` (34,201,341 B); QA verifier `209727cb5bfa77e9e60df6ff257078119be73ed86378a563791f2c8021d7f238` (33,784,916 B)  
**Datasets:** LoCoMo-10 `79fa87e90f04081343b8c8debecb80a9a6842b76a7aa537dc9fdf651ea698ff4`; LongMemEval-S `d6f21ea9d60a0d56f34a05b609c79c88a451d2ae03597821ea3d5a9678c3a442`  
**Secret hygiene:** PASS: exact key absent from checked artifacts. Keys were supplied only through `GEMINI_API_KEY`; no raw key appears in command lines or committed artifacts.

## 1. Certified zero-LLM gates

| gate | result |
|---|---|
| handoff | 46/46 PASS |
| lifecycle | 37/37 PASS |
| web acceptance | 21 PASS, 0 FAIL |
| v6 core | PASS: coverage 20/24, insufficient-context 6/6, REST/MCP agreement 30/30, citations 132/132, incomplete=false, provider_calls=0 |
| frozen agent handoff, mock transport | baseline 2/8, Ganesh 8/8, leaks 0, brief max 599/2048 B, citations 6/6 |
| workspace tests | 305 passed, 0 failed with all three certified models required; clippy zero warnings |

## 2. Blinded agent handoff evaluation

| transport | baseline pass | Ganesh pass | stale/revoked leaks | private leaks | brief max | citations | agent calls | tokens |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| deterministic mock | 2/8 | 8/8 | 0 | 0 | 599/2048 B | 6/6 | 0 | 0 |
| Gemini live | 2/8 | 4/8 | 0 | 0 | 599/2048 B | 6/6 | 23 | 8,015 |

The live run doubled the baseline pass rate but reached only 4/8 with Ganesh memory. All four misses were incomplete-answer misses, not leakage or citation corruption. In each case Gemini answered from the compact brief without consistently using `open_citation` to recover the verbatim outcome atom:

- `task-lesson`: missing required "regenerating the client fixed the compile cleanly"; answer: 'Check locally that the schema package version matches the wire format.'
- `environment-lesson`: missing required "the harness failed fast until the weights were mounted"; answer: 'Check locally whether the runner has the fixture ONNX weights mounted.'
- `user-lesson`: missing required "the owner rejected it and asked for exact denominators"; answer: 'Check locally that denominators and provider-call counts are explicit.'
- `cross-project-published-lesson`: missing required "regenerating from the schema package fixed the client without manual patches"; answer: 'Check locally that the generated client version matches the schema package.'

This is a real negative result against `gemini-3.5-flash-lite`: memory visibility alone did not make the model retrieve cited detail reliably. It is not evidence of stale, revoked, or cross-project disclosure.

## 3. LoCoMo-10 — 1,986 questions

**Comparability warning:** the M2 Mode-1 column is retrieval-locality Recall@10 from the zero-LLM pipeline. The Mode-2 columns are end-to-end reader answer accuracy judged by the same live Gemini model. They are complementary measurements, not identical metrics.

| category | M2 Mode-1 baseline | M3 Mode-2A verbatim-only | M3 Mode-2B consolidated+verbatim |
|---|---:|---:|---:|
| cat1 | 96/282 (34.0%) R@10 | 152/282 (53.9%) | 134/282 (47.5%) |
| cat2 | 234/321 (72.9%) R@10 | 192/321 (59.8%) | 146/321 (45.5%) |
| cat3 | 36/96 (37.5%) R@10 | 22/96 (22.9%) | 26/96 (27.1%) |
| cat4 | 666/841 (79.2%) R@10 | 616/841 (73.2%) | 555/841 (66.0%) |
| cat5 adversarial caught/abstained | 393/446 (88.1%) (zero-LLM status rule) | 426/446 (95.5%) | 427/446 (95.7%) |

| headline metric | Mode-2A verbatim-only | Mode-2B consolidated+verbatim |
|---|---:|---:|
| overall 4-cat non-adversarial | 982/1540 (63.8%) | 861/1540 (55.9%) |
| overall 5-cat full | 1408/1986 (70.9%) | 1288/1986 (64.9%) |
| cat5 adversarial accuracy | 95.5% | 95.7% |
| cat5 hallucination rate | 4.5% | 4.3% |
| instrument errors | 0 | 0 |

Operational telemetry: calls reader 3972, judge 3972, consolidator 10; tokens prompt 14,690,766, completion 129,057, total 14,819,823. Citations 28653/28653; mean retrieval latency 2156.9 ms, p95 2989.2 ms; peak server RSS 1107.0 MB. Judge kind: `openai-compatible`.

### Consolidation verification

| project | proposed | locally valid | locally rejected | accepted | generated | project isolation | chronology |
|---|---:|---:|---:|---:|---:|---|---|
| conv-26 | 3 | 3 | 0 | 3 | 3 | True | True |
| conv-30 | 6 | 6 | 0 | 6 | 6 | True | True |
| conv-41 | 5 | 3 | 2 | 3 | 3 | True | True |
| conv-42 | 5 | 5 | 0 | 5 | 5 | True | True |
| conv-43 | 10 | 7 | 3 | 7 | 7 | True | True |
| conv-44 | 3 | 3 | 0 | 3 | 3 | True | True |
| conv-47 | 3 | 3 | 0 | 3 | 3 | True | True |
| conv-48 | 3 | 3 | 0 | 3 | 3 | True | True |
| conv-49 | 10 | 10 | 0 | 10 | 10 | True | True |
| conv-50 | 6 | 6 | 0 | 6 | 6 | True | True |

## 4. LongMemEval-S — deterministic 128-question strata

The same metric-comparability warning applies: M2 Mode-1 is retrieval-locality R@10; M3 Mode-2 is judged end-to-end answer accuracy.

| question type | M2 Mode-1 baseline | M3 Mode-2A verbatim-only | M3 Mode-2B consolidated+verbatim |
|---|---:|---:|---:|
| knowledge-update | 16/17 (94.1%) R@10 | 14/18 (77.8%) | 6/11 (54.5%) |
| single-session-user | 16/18 (88.9%) R@10 | 16/18 (88.9%) | 12/14 (85.7%) |
| single-session-preference | 5/8 (62.5%) R@10 | 4/8 (50.0%) | 1/8 (12.5%) |
| single-session-assistant | 7/14 (50.0%) R@10 | 9/14 (64.3%) | 7/12 (58.3%) |
| multi-session | 20/34 (58.8%) R@10 | 6/34 (17.6%) | 2/22 (9.1%) |
| temporal-reasoning | 20/32 (62.5%) R@10 | 10/32 (31.2%) | 4/22 (18.2%) |

| headline metric | Mode-2A verbatim-only | Mode-2B consolidated+verbatim |
|---|---:|---:|
| overall answerable | 59/124 (47.6%) | 32/89 (36.0%) |
| overall including `_abs` | 63/128 (49.2%) | 36/93 (38.7%) |
| `_abs` abstention | 4/4 (100.0%) | 4/4 (100.0%) |
| instrument errors | 0 | 35 |

LongMemEval consolidation: 128 attempts; 35 consolidation errors; 93 completed verifications; proposed 2787, locally rejected 705, landed 2082, project isolation 93/93, chronology 93/93.

Operational telemetry: calls reader 221, judge 221, consolidator 128; tokens prompt 15,702,351, completion 424,893, total 16,127,244. Citations 1767/1767; mean latency 3246.5 ms, p50 3084.4 ms, p95 4474.4 ms; peak server RSS 770.5 MB. Judge kind: `openai-compatible`.

## 5. Honest failure analysis

### LoCoMo scored misses

- Mode-2A: 578 scored misses (WRONG 578); ganesh_abstained 277, retrieval_missed_r10 135, reader miss despite R@10 hit 166.
- Mode-2B: 698 scored misses (WRONG 698); ganesh_abstained 254, retrieval_missed_r10 135, reader miss despite R@10 hit 309.

Representative Mode-2B misses:

- `2` WRONG: 'When did Melanie run a charity race?' → answer 'Melanie ran a charity race on Saturday, May 20, 2023.'; judge: 'WRONG'
- `1` WRONG: "What is Caroline's relationship status?" → answer 'INSUFFICIENT_CONTEXT'; judge: 'WRONG'
- `1` WRONG: 'Where did Caroline move from 4 years ago?' → answer 'INSUFFICIENT_CONTEXT'; judge: 'WRONG'
- `1` WRONG: 'What activities does Melanie partake in?' → answer 'Based on the retrieved passages, Melanie partakes in the following activities for self-care and leisure:\n* Running\n* Reading\n* Playing the violin\n* Doing pottery\n* Painting\n* Going'; judge: "To judge this response, let's compare the predicted answer to the gold answer:\n\n- **Gold answer:** pottery, camping, painting, swimming\n- **Predicted answer:** Running, Reading, Pl"
- `1` WRONG: 'Where has Melanie camped?' → answer 'Based on the provided passages, Melanie has gone camping with her family in the forest and mountains.'; judge: "To determine if the predicted answer is correct, let's compare it with the gold answer:\n\n- Gold answer: beach, mountains, forest\n- Predicted answer: forest and mountains\n\nThe predi"

### LongMemEval scored misses

- Mode-2A: 65 scored misses (WRONG 65); ganesh_abstained 35, retrieval_missed_r10 3, reader miss despite R@10 hit 27.
- Mode-2B: 57 scored misses (WRONG 57); ganesh_abstained 28, retrieval_missed_r10 3, reader miss despite R@10 hit 26.

Representative Mode-2B misses:

- `single-session-user` WRONG: 'What speed is my new internet plan?' → answer 'INSUFFICIENT_CONTEXT'; judge: 'no'
- `single-session-user` WRONG: 'How much RAM did I upgrade my laptop to?' → answer 'INSUFFICIENT_CONTEXT'; judge: 'no'
- `multi-session` WRONG: 'How many babies were born to friends and family members in the last few months?' → answer 'INSUFFICIENT_CONTEXT'; judge: 'no'
- `multi-session` WRONG: 'How many different types of food delivery services have I used recently?' → answer 'INSUFFICIENT_CONTEXT'; judge: 'No'
- `multi-session` WRONG: 'How many hours of jogging and yoga did I do last week?' → answer 'INSUFFICIENT_CONTEXT'; judge: 'no'

### Interpretation

1. The zero-LLM retrieval/acceptance gates remained unchanged and passed under the certified models; all LLM cost is confined to the explicit Mode-2 reader/judge/consolidator harness.
2. Cat-5 and `_abs` questions are included above, never dropped. Their separate rates are reported beside the non-adversarial totals so a headline average cannot hide hallucination or abstention failure.
3. Live Gemini agent handoff shows a real behavioral limitation: it often stops at the brief and does not open citations for missing outcome detail. Improving the brief or tool-use policy is future work; this report does not convert those incomplete answers into passes.
4. The LoCoMo Mode-2B regression is consistent with a domain mismatch in the coding-oriented consolidator: its prompt distills agent work into sparse checkpoints/lessons rather than comprehensive conversational facts. Across ten long chats it produced only 49 accepted records, so consolidated rows are sparse and often lack exact dates/details; when they rank into top-k they can displace richer verbatim evidence or encourage incomplete answers. This mechanism is supported by the prompt design and record counts, but it remains an evidence-backed interpretation rather than a proven causal isolation experiment.
5. Consolidation validation outcomes are reported per conversation. Locally rejected processor proposals are not counted as accepted memory; verification checks project isolation and source chronology independently.

## 6. Reproduction

Artifacts live in `evidence/m3-final/`. The benchmark was run sequentially on one machine with the certified INT8 models required. Provider cost fields are the exact usage returned by the endpoint aggregated by logical reader/judge/consolidator operation; command transports report zero token usage by design.
