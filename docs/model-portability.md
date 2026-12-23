# Local Model Portability — `mem_model.json`

Every ONNX model directory may carry an optional `mem_model.json` manifest
that declares the model's pooling convention, retrieval prefixes, sequence
budget, output layout, and retrieval calibration. When the file is **absent**
every behavior is bit-for-bit identical to the frozen
`bge-small-en-v1.5` / `ms-marco-MiniLM` baseline — same weights filename
(`model-int8.onnx`), same 384-word pre-clip and 512-token cap, CLS pooling,
L2 normalization, legacy bundle hash, and frozen thresholds (`4.2`/`3.9`
dense floors, `0.05`/`0.01` intent routing constants).

## Fail-loud validation

A manifest that exists but is broken **fails model loading** (with a stderr
explanation), never silently degrades: malformed JSON, unknown fields, or any
range/safety violation means the model is treated as unavailable — a hard
exit 2 under `MEM_REQUIRE_EMBEDDER=1` / `MEM_REQUIRE_RERANKER=1`.

- `weights_file` must be a single filename inside the model directory —
  empty strings, path separators (`/` or `\`), and `..` are rejected.
- `max_seq_len`, `max_words`, `passage_tokens`, `truncate_dim` reject `0`.
- `truncate_dim` must not exceed `config.json`'s `hidden_size`.
- `max_seq_len` is capped by `config.json`'s `max_position_embeddings`.
- `profile_dense_floor_strict`/`broad` must be finite cosines in `0.0..=1.0`,
  with `broad <= strict`.
- `intent_margin_scale` must be finite and `> 0`; `intent_min_separation`
  finite and `>= 0`.

## Embedder schema

```json
{
  "weights_file": "model-int8.onnx",
  "pooling": "cls",
  "normalize": true,
  "query_prefix": "",
  "doc_prefix": "",
  "max_seq_len": 512,
  "max_words": 384,
  "truncate_dim": null,
  "output_name": null,
  "calibration": {
    "profile_dense_floor_strict": 0.70,
    "profile_dense_floor_broad": 0.65,
    "intent_margin_scale": 0.05,
    "intent_min_separation": 0.01
  }
}
```

| field | default | notes |
| --- | --- | --- |
| `weights_file` | `model-int8.onnx` | single filename only |
| `pooling` | `cls` | `cls` \| `mean` \| `last_token` \| `pooled` |
| `normalize` | `true` | L2 after pooling/truncation. **`false` asserts the ONNX graph itself already emits L2-normalized vectors** — this is verified at load time by a 2-row inference smoke test (and at every pooling call), so setting it on a raw unnormalized model (e.g. stock BGE token states, norm ~8) fails model loading loudly instead of silently corrupting dense geometry |
| `query_prefix` | `""` | overridden by `MEM_EMBED_QUERY_PREFIX` when explicitly set |
| `doc_prefix` | `""` | applied to passages/facts |
| `max_seq_len` | `512` | capped by `max_position_embeddings`; setting it without `max_words` drops the 384-word pre-clip |
| `max_words` | `384` | whitespace-word pre-clip; omit for long-context models |
| `truncate_dim` | none | Matryoshka MRL width, applied **before** L2 normalization |
| `output_name` | output 0 | explicit ONNX output tensor name |
| `calibration` | frozen defaults | raw cosines; floors scale x6.0 at the pack comparison |

Dense vector dimensionality reported to the store is the post-truncation
width, so MRL models watermark and rebuild correctly. When a manifest is
present, `mem_model.json` (plus `MEM_EMBED_QUERY_PREFIX` if set) joins the
bundle identity hash — editing pooling/prefixes/truncation invalidates stored
embeddings, dense matrices, intent centroids, and query caches automatically.

## Reranker schema

```json
{
  "weights_file": "model-int8.onnx",
  "max_seq_len": null,
  "passage_tokens": 384,
  "output_name": null,
  "score_index": null
}
```

`passage_tokens` is overridden by `MEM_RERANK_PASSAGE_TOKENS` when set.
`score_index` selects the positive logit of multi-logit cross-encoders
(`[neg, pos]`); the default is the legacy single-logit extraction or the
last column for wider outputs.

## Example manifests

**bge-small-en-v1.5** — no manifest needed; the defaults ARE this model.

**snowflake-arctic-embed-m-v2.0** (CLS, query instruction prefix):

```json
{
  "pooling": "cls",
  "query_prefix": "Represent this sentence for searching relevant passages: "
}
```

**nomic-embed-text-v1.5** (mean pooling, asymmetric prefixes):

```json
{
  "pooling": "mean",
  "query_prefix": "search_query: ",
  "doc_prefix": "search_document: "
}
```

**EmbeddingGemma-300M** (mean pooling, asymmetric prompts, MRL 256):

```json
{
  "pooling": "mean",
  "query_prefix": "task: search result | query: ",
  "doc_prefix": "title: none | text: ",
  "truncate_dim": 256
}
```

**Qwen3-Embedding-0.6B** (last-token pooling, left-padded causal LM, MRL):

```json
{
  "pooling": "last_token",
  "query_prefix": "Instruct: Given a question, retrieve passages that answer the question\nQuery: ",
  "truncate_dim": 512,
  "max_seq_len": 2048
}
```

**bge-reranker-v2-m3** (reranker manifest, long-context):

```json
{
  "max_seq_len": 1024,
  "passage_tokens": 900
}
```

## Offline A/B workflow for a new model

1. Drop the model files plus a candidate `mem_model.json` into a directory.
2. `MEM_EMBEDDER_MODEL_DIR=<dir> cargo run --release -p mem-bench -- model-probe`
   — inspect measured positive/trivia cosine separation, intent margins,
   latency, and the suggested calibration values.
3. Iterate on floors/prefixes using the probe output.
4. Validate retrieval end-to-end, in order: `fixtures/corpus-v6-core` gate,
   the v4 question set, then the LoCoMo-2 dev slice — all offline, all
   zero-provider-call. Compare against the baseline arm with the manifest
   absent; never tune on held-out sets.
