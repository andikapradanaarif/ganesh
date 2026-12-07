# Ganesh — local, source-cited memory retrieval and answering

Rust implementation of the M1/M2 milestones of the
[personal second memory roadmap](docs/personal-second-memory-roadmap.md):
given a frozen corpus and a question, return the passages that support the
answer — with citations the caller can open to the exact source revision — or
an explicit `insufficient_context`/uncertain verdict when the corpus lacks the
evidence. **Fully offline, zero model-provider calls, 100% local CPU** — all
neural components are local INT8 ONNX models running in-process.

M2 extends the M1 factual-retrieval core to conversational and longitudinal
memory: multi-turn dialogue ingestion, hybrid retrieval with cross-encoder
reranking, extractive QA verification with speaker binding, adversarial
abstention, a deterministic temporal engine, conflict resolution, and
lifecycle management (corrections, revocations, tombstones) — evaluated on
frozen adversarial gates plus the full LoCoMo and LongMemEval-S benchmarks.

## Layout

- `crates/ganesh-core` — shared library: snapshot importer (SQLite), passage
  segmentation, hybrid retrieval (SQLite FTS5/BM25 + dense embeddings),
  cross-encoder reranking, extractive QA verification, speaker binding,
  temporal engine, conflict resolution, abstention, citation issuance.
- `crates/ganesh-server` — REST adapter: search, citations, lifecycle and
  owner endpoints, plus the owner web interface; `ganesh-capture` provides local conversational capture/consolidation utilities.
- `crates/ganesh-mcp` — thin local MCP bridge (stdio JSON-RPC) exposing
  `search_context` and `open_citation`, forwarding to the REST service.
- `crates/ganesh-bench` — offline benchmark harness: frozen gates, lifecycle
  checks, LoCoMo and LongMemEval-S runners, dev probes.
- `crates/ganesh-corpus-tool` — corpus preparation utilities.
- `fixtures/` — frozen public corpora (Wikipedia snapshots, CC BY-SA 4.0, see
  per-corpus NOTICE files), frozen question keys and scoring specs, gate
  fixtures, lifecycle fixtures, and the local model weights (gitignored —
  see the model inventory below).

## Model inventory (local INT8 ONNX, sha256 first-16)

| component | HuggingFace repo | sha256:16 | status |
|---|---|---|---|
| embedder | `BAAI/bge-small-en-v1.5` (384-dim) | `6c9c6101a956d62d` | active |
| reranker | `cross-encoder/ms-marco-MiniLM-L-12-v2` | `c5551b3e44639636` | active |
| QA verifier | `deepset/minilm-uncased-squad2` | `209727cb5bfa77e9` | active |

Alternative rerankers (MiniLM-L-6, jina-reranker-turbo) are env-selectable via
`GANESH_RERANKER_MODEL_DIR`; the trade-off measurements are documented in
`evaluations/EVALUATION-m2-final.md`. Model weights are gitignored and must be placed in
`fixtures/embedder-model/`, `fixtures/reranker-model/` and
`fixtures/qa-verifier-model/`; with the fail-loud guards on (recommended),
the system refuses to silently degrade when weights are absent:

```
export GANESH_REQUIRE_EMBEDDER=1 GANESH_REQUIRE_RERANKER=1 GANESH_REQUIRE_QA_VERIFIER=1
```

## Building and testing

```
cargo build --release --workspace
cargo test --release --workspace    # 316 passed / 0 failed in the current verification run
```

## Running the benchmarks (offline, frozen inputs)

Frozen gate suites — each invocation creates a fresh temporary store, imports
the pinned corpus with digest verification, executes every question through
the real REST endpoint and the real MCP stdio bridge, and scores against the
frozen key:

```
target/release/ganesh-bench run \
  --questions fixtures/corpus-v6-core/key.v6-core.json \
  --corpus fixtures/corpus-v6-core \
  --report out/v6c.md
```

Exit codes are machine-readable: `0` PASS, `1` FAIL, `3` INCOMPLETE (an
incomplete or malformed run can never produce PASS), `2` usage error.
Lifecycle and web-acceptance harnesses:

```
target/release/ganesh-bench lifecycle     # 37/37 PASS on main
```

The full evaluation protocol, per-question evidence, model A/B measurements
and honest remaining gaps are documented in
[`evaluations/EVALUATION-m2-final.md`](evaluations/EVALUATION-m2-final.md) (frozen measurement record);
current operational status is in
[`evaluations/EVALUATION-m2-correctness-final.md`](evaluations/EVALUATION-m2-correctness-final.md).
The latest conversational-memory consolidation evidence is in
[`evaluations/EVALUATION-m3-final.md`](evaluations/EVALUATION-m3-final.md).

## Verified results (M2 final, zero provider calls)

Measured on synchronized `--release` binaries with all fail-loud model guards
on; serial execution; full methodology and per-question rows in
`evaluations/EVALUATION-m2-final.md`.

### Frozen gates (hits + insufficient-correct, confident leaks)

| suite | result | leaks |
|---|---|---|
| v2 | 24/24 + 6/6 | 0 |
| v4 | 24/24 + 5/6 | 0 |
| v6-core | 20/24 + 6/6 | 0 |
| v6-broad | 21/24 + 6/6 | 0 |
| m2-lifecycle (incl. revocation) | 37/37 | — |
| lifecheck REST+MCP parity | 14/14 · 10/10 | — |
| web-acceptance | 21/21 | — |

### LoCoMo — full 10-conversation corpus (1,986 QA, top_k=10, zero-LLM Mode-1)

| category | evidence-turn / session-locality recall (R@10) |
|---|---|
| cat1 multi-hop | 34.0% |
| cat2 temporal | 72.9% |
| cat3 | 37.5% |
| cat4 single-hop | 79.2% |
| **cat5 adversarial caught** | **88.1%** (strict 33.9% / uncertain 54.3% / confident leaks 11.9%) |

### LongMemEval-S — 128-question deterministic strata (top_k=10, zero-LLM Mode-1)

| question type | evidence-turn / session-locality recall (R@10) |
|---|---|
| knowledge-update | 16/17 (94%) |
| single-session-user | 16/18 (89%) |
| single-session-preference | 5/8 (63%) |
| single-session-assistant | 7/14 (50%) |
| multi-session | 20/34 (59%) |
| temporal-reasoning | 20/32 (63%) |
| **overall answerable** | **84/123 (68.3%)** |

`_abs` abstention 4/5; citations 88/88; peak RSS 551 MB (budget 1.5 GB);
latency mean 2.46 s/question on local CPU.

## Manual use

The service reads a pre-built SQLite store:

```
target/release/ganesh-server --db /path/to/ganesh.db --bind 127.0.0.1:4315
curl -s -X POST localhost:4315/v1/search -H 'content-type: application/json' \
  -d '{"query": "Who created Node.js?"}'
```

The MCP bridge attaches to the running service:

```
GANESH_REST_URL=http://127.0.0.1:4315 target/release/ganesh-mcp   # stdio JSON-RPC
```

## Documentation

- `docs/personal-second-memory-roadmap.md` — approved product direction and
  stage gates.
- `evaluations/EVALUATION-m2-final.md` — authoritative model inventory, full
  before/after scorecards, benchmark evidence, root-cause analyses and the
  honest remaining-gaps list (frozen measurement record).
- `evaluations/EVALUATION-m2-security-final.md` — security-round record: verification
  matrix, decision notes, upgrade remediation behavior.
- `evaluations/EVALUATION-m2-correctness-final.md` — current operational status:
  verification matrix, correctness-round decision notes, pipeline invariants.

## Verification properties under test

The segmenter reproduces frozen reference passage enumerations
byte-for-byte; importer idempotency (reimport of same revision/bytes is a
no-op, reused revision ID with different bytes is an error); binding-collapse
markers survive QA-span writes; negative QA margins graduate to uncertainty
instead of suppressing evidence; diversity capping preserves exact top-3
gate behavior. `cargo test` covers these plus the retrieval, temporal,
conflict-resolution and lifecycle units — 316 tests, all passing in the current verification run.
