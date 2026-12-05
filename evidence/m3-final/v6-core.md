# Ganesh M1 benchmark report — v6-core

- verdict: **PASS**
- mode: held-out gate
- questions file: `fixtures/corpus-v6-core/key.v6-core.json`
- corpus: `fixtures/corpus-v6-core` (5 articles, 688 passages, 304502 snapshot bytes)
- incomplete run: false
- scoring specification: `scoring.v2` (coverage 20/24, insufficient 6/6, adapter total 30, top 3)

- reranker: active (model fixtures/reranker-model/model-int8.onnx int8-onnx, sha256 c5551b3e4463)
- embedder: active (model fixtures/embedder-model/model-int8.onnx int8-onnx, sha256 6c9c6101a956)
- qa-verifier: active (model fixtures/qa-verifier-model/model-int8.onnx int8-onnx, sha256 209727cb5bfa)
## Summary

| Check | Result |
| --- | --- |
| Evidence coverage | 20/24 answerable hits |
| Insufficient evidence | 6/6 correct abstentions |
| Adapter agreement | 30/30 questions identical status + ordered IDs |
| Citation integrity | 132/132 citation openings resolved to returned passage+revision |
| Provider calls | 0 |

## Coverage by question tag

| Tag | Hits | Total |
| --- | --- | --- |
| completed-action | 4 | 4 |
| compound | 2 | 3 |
| count | 5 | 5 |
| decimal-measurement | 2 | 3 |
| entity | 1 | 2 |
| entity-location | 1 | 1 |
| exact-date | 3 | 4 |
| irregular-verb | 2 | 2 |
| long-passage | 0 | 1 |
| measurement | 2 | 2 |
| split-vocabulary | 0 | 1 |
| synthetic | 8 | 8 |
| time | 6 | 6 |
| wiki | 12 | 16 |

## Per-question outcomes

| ID | Expected | REST status | Hit/correct | Adapter agree | Missing facts |
| --- | --- | --- | --- | --- | --- |
| w01 | ok | ok | hit | true |  |
| w02 | ok | ok | hit | true |  |
| w03 | ok | ok | hit | true |  |
| w04 | ok | ok | hit | true |  |
| w05 | ok | ok | hit | true |  |
| w06 | ok | ok | MISS | true | reopened February 2019 |
| w07 | ok | ok | hit | true |  |
| w08 | ok | insufficient_context | MISS | true | (abstained) |
| w09 | ok | insufficient_context | MISS | true | (abstained) |
| w10 | ok | ok | hit | true |  |
| w11 | ok | ok | hit | true |  |
| w12 | ok | ok | MISS | true | Carter discovered the tomb |
| w13 | ok | ok | hit | true |  |
| w14 | ok | ok | hit | true |  |
| w15 | ok | ok | hit | true |  |
| w16 | ok | ok | hit | true |  |
| s01 | ok | ok | hit | true |  |
| s02 | ok | ok | hit | true |  |
| s03 | ok | ok | hit | true |  |
| s04 | ok | ok | hit | true |  |
| s05 | ok | ok | hit | true |  |
| s06 | ok | ok | hit | true |  |
| s07 | ok | ok | hit | true |  |
| s08 | ok | ok | hit | true |  |
| i01 | insufficient_context | insufficient_context | correct | true |  |
| i02 | insufficient_context | insufficient_context | correct | true |  |
| i03 | insufficient_context | insufficient_context | correct | true |  |
| i04 | insufficient_context | insufficient_context | correct | true |  |
| i05 | insufficient_context | insufficient_context | correct | true |  |
| i06 | insufficient_context | insufficient_context | correct | true |  |

## Misses

### w06 — In what month and year did Tutankhamun's tomb reopen after its restoration closure?

- expected status: `ok`; REST status: `ok`
- returned passages: tutankhamun-a1#p362, tutankhamun-a1#p107, tutankhamun-a1#p106
- missing facts: reopened February 2019

### w08 — On what exact date did France adopt Cambodia as a protectorate, and which country did France invade?

- expected status: `ok`; REST status: `insufficient_context`
- returned passages: (none)
- missing facts: (abstained)

### w09 — What length of ancient walls in kilometres was relieved of danger of collapse under the Great Pompeii Project?

- expected status: `ok`; REST status: `insufficient_context`
- returned passages: (none)
- missing facts: (abstained)

### w12 — Who led the excavation that discovered the tomb of Tutankhamun?

- expected status: `ok`; REST status: `ok`
- returned passages: tutankhamun-a1#p6, tutankhamun-a1#p42, tutankhamun-a1#p105
- missing facts: Carter discovered the tomb

## Measured costs

| Measure | Value |
| --- | --- |
| Corpus size | 304502 bytes across 5 snapshots |
| Passages | 688 |
| Import time | 27077.7 ms |
| Index rebuild time | 86.0 ms |
| Store size | 5051888 bytes (incl. WAL) |
| REST query time | mean 862.0 ms, max 1444.3 ms |
| MCP query time | mean 0.8 ms, max 1.2 ms |
| Response bytes | 128694 total across both adapters |
| Wall time | 54381 ms |
| Hardware | macos/x86_64, Intel(R) Core(TM) i7-9750H CPU @ 2.60GHz |
| Provider calls | 0 (no network access in the retrieval path; corpus is local frozen bytes) |

## Notes

- imported 5 articles, 688 passages (304502 bytes) in 27077.7 ms; indexed 688 in 86.0 ms
- Reimport idempotency verified: every article reimported against the live store reported already-present.
