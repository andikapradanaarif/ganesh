# Ganesh — local, source-cited memory retrieval and answering

Rust implementation of the M1–M3 milestones of the
[personal second memory roadmap](docs/personal-second-memory-roadmap.md):
given a frozen corpus and a question, return the passages that support the
answer — with citations the caller can open to the exact source revision — or
an explicit `insufficient_context`/uncertain verdict when the corpus lacks the
evidence. **Fully offline, zero read-time LLM calls in core, 100% local CPU** —
all neural components are local INT8 ONNX models running in-process.

Architectural invariants: a single Rust workspace over a single ACID SQLite
store; 100% verbatim byte-span citations; bi-temporal belief revision with
fail-closed ACLs and revocation; and an optional write-time consolidation
path (`ganesh-capture`) — the only place an external LLM is ever permitted.

M2 extended the M1 factual-retrieval core to conversational and longitudinal
memory: multi-turn dialogue ingestion, hybrid retrieval with cross-encoder
reranking, extractive QA verification with speaker binding, adversarial
abstention, a deterministic temporal engine, conflict resolution, and
lifecycle management (corrections, revocations, tombstones) — evaluated on
frozen adversarial gates plus the full LoCoMo and LongMemEval-S benchmarks.

M3 adds the memory layer on top: a local durable capture spool, a compact
startup brief (`POST /v1/brief`), automatic handoff, the Mode-2 conversational
evaluation harness (LoCoMo / LongMemEval with pinned reader and judge models),
and a bi-temporal structured fact store (`POST /v1/facts`,
`POST /v1/facts/search`) with fact-citation grounding — all sharing the same
SQLite file and the same permission decision.

## Layout

- `crates/ganesh-core` — shared library: snapshot importer (SQLite), passage
  segmentation, hybrid retrieval (SQLite FTS5/BM25 + dense embeddings),
  cross-encoder reranking, extractive QA verification, speaker binding,
  temporal engine, conflict resolution, abstention, citation issuance, the
  Tier-2 structured fact store (`entities` / `facts` / `fact_supports`) and
  deterministic query planning.
- `crates/ganesh-server` — REST adapter: search, citations, startup brief
  (`/v1/brief`), structured-fact endpoints (`/v1/facts`, `/v1/facts/search`),
  lifecycle and owner endpoints, plus the owner web interface.
- `crates/ganesh-mcp` — thin local MCP bridge (stdio JSON-RPC) exposing
  `search_context` and `open_citation`, forwarding to the REST service.
- `crates/ganesh-capture` — local durable capture adapter: write-ahead spool
  for checkpoints, lessons and evidence, with crash-safe idempotent flush to
  the service and the opt-in write-time consolidation path.
- `crates/ganesh-bench` — offline benchmark harness: frozen gates, lifecycle
  and memory-lifecycle checks, handoff, LoCoMo and LongMemEval-S Mode-1/Mode-2
  runners, retrieval profiling (`profile-retrieval`), dev probes.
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
cargo test --release --workspace    # 410 passed / 0 failed in the current verification run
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
Lifecycle, handoff and structured-memory gates:

```
target/release/ganesh-bench lifecycle          # 37/37 PASS on main (m2-lifecycle)
target/release/ganesh-bench handoff            # 46/46 PASS on main
target/release/ganesh-bench memory-lifecycle   # 100%/100%/100% at 10/50/200 sessions; REST=MCP 65/65
```

`profile-retrieval` measures per-stage retrieval latency over a cached
benchmark store with zero provider calls:

```
target/release/ganesh-bench profile-retrieval \
  --mode locomo --data <locomo.json> --cache-dir <cache-dir> \
  --out .local/retrieval-profile.json
```

The full evaluation protocol, per-question evidence, model A/B measurements
and honest remaining gaps are documented in
[`evaluations/EVALUATION-m2-final.md`](evaluations/EVALUATION-m2-final.md) (frozen measurement record);
current operational status is in
[`evaluations/EVALUATION-m2-correctness-final.md`](evaluations/EVALUATION-m2-correctness-final.md).
The latest conversational-memory consolidation evidence is in
[`evaluations/EVALUATION-m3-final.md`](evaluations/EVALUATION-m3-final.md).

## Verified results

All certified numbers below come from frozen runs on synchronized `--release`
binaries with the fail-loud model guards on; serial execution; full
methodology and per-question rows live in the linked evaluation records.

### Certified zero-LLM gates (current `main`)

| suite | result | notes |
|---|---|---|
| corpus-v6-core | PASS — 21/24 coverage + 6/6 insufficient | REST=MCP 30/30 · citations 132/132 |
| corpus-v4 | 24/24 coverage + 4/6 insufficient | `i05` documented fixture erratum; `i06` regression tracked as [#235](https://github.com/andikapradanaarif/ganesh/issues/235) — see `evaluations/EVALUATION-m3-errata.md` |
| m2-lifecycle (incl. revocation) | 37/37 PASS | |
| handoff | 46/46 PASS | |
| web-acceptance | 21/21 PASS | |
| memory-lifecycle | 100%/100%/100% at 10/50/200 sessions | REST=MCP 65/65 · 100% citation integrity |

The wider historical gate matrix (v2, v6-broad, lifecheck parity) is recorded
in `evaluations/EVALUATION-m2-final.md`.

### Certified baselines — LoCoMo-10 (1,986 QA, top_k=10)

**Comparability note:** Mode-1 columns are retrieval-locality Recall@10 from
the zero-LLM pipeline
([`evaluations/EVALUATION-m2-final.md`](evaluations/EVALUATION-m2-final.md));
Mode-2 columns are end-to-end reader answer accuracy judged by a pinned live
model
([`evaluations/EVALUATION-m3-final.md`](evaluations/EVALUATION-m3-final.md)).
Complementary measurements, not identical metrics.

Mode-1 zero-LLM retrieval locality:

| category | evidence-turn / session-locality recall (R@10) |
|---|---|
| cat1 multi-hop | 34.0% |
| cat2 temporal | 72.9% |
| cat3 | 37.5% |
| cat4 single-hop | 79.2% |
| **cat5 adversarial caught** | **88.1%** (strict 33.9% / uncertain 54.3% / confident leaks 11.9%) |

Mode-2 judged accuracy (reader `gemini-3.5-flash-lite`, temperature 0):

| arm | 4-cat non-adversarial | 5-cat full | cat5 accuracy | cat5 hallucination |
|---|---|---|---|---|
| Mode-2A verbatim-only | 63.8% | 70.9% | 95.5% | 4.5% |
| Mode-2B consolidated+verbatim | 55.9% | 64.9% | 95.7% | 4.3% |

### Certified baselines — LongMemEval-S (128-question deterministic strata, top_k=10)

Mode-1 zero-LLM retrieval locality:

| question type | evidence-turn / session-locality recall (R@10) |
|---|---|
| knowledge-update | 16/17 (94%) |
| single-session-user | 16/18 (89%) |
| single-session-preference | 5/8 (63%) |
| single-session-assistant | 7/14 (50%) |
| multi-session | 20/34 (59%) |
| temporal-reasoning | 20/32 (63%) |
| **overall answerable** | **84/123 (68.3%)** |

Mode-1 `_abs` abstention 4/5; citations 88/88; peak RSS 551 MB (budget 1.5 GB);
latency mean 2.46 s/question on local CPU.

Mode-2 judged accuracy (`evaluations/EVALUATION-m3-final.md`): Mode-2A
verbatim-only 59/124 (47.6%) answerable, `_abs` 4/4, 0 instrument errors;
Mode-2B consolidated+verbatim 32/89 (36.0%) answerable over 93 completed
verifications, `_abs` 4/4, 35 consolidator errors.

### M3.5 development status

*Development slices — NOT a certified full held-out run.* The numbers below
are reproducible on the cached dev slices with zero read-time LLM calls in
core (the merged M3.5-E polish, PR #242); reader/judge calls in those pilots
are harness-side only. Full untuned held-out certification is planned in
M3.6-D (see the roadmap §5 quality-track subsection).

- Sub-second CPU retrieval: `profile-retrieval` p50 < 1 s (soft wide reads)
  on both the LoCoMo-2 and LongMemEval-20 cached stores.
- LoCoMo-2 dev slice (304 QA, four arms): `consolidated+verbatim` 195/233
  4-cat (83.7%) and 258/304 5-cat (84.9%), ahead of `verbatim-only` 81.5%
  4-cat; retrieval r10 238/304; 2/2 consolidated-cache hits, 0 consolidator
  calls, 0 instrument errors.
- LongMemEval-20 dev slice (four arms, 20/20 consolidated-cache hits,
  0 consolidator calls): `consolidated+verbatim` and `verbatim-only` both
  17/20 (85.0%), ahead of the untruncated `full-context-control` 15/20
  (75.0%).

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
  stage gates through M3, including the M3.5–M3.6 quality track.
- `docs/architecture.md` — crate dependency graph, module map and the
  auditable invariants every PR must preserve.
- `docs/personal-setup.md` — run Ganesh as a personal daily driver
  (launchd/systemd, MCP wiring, opt-in nightly consolidation).
- `docs/m3-client-setup.md` — copy-paste setup for connecting a coding
  assistant to a running service (MCP tools and local capture).
- `docs/mode2-benchmark.md` — Mode-1 vs Mode-2 benchmark guide (reader,
  judge and consolidator flags, credential rules).
- `evaluations/EVALUATION-m2-final.md` — authoritative model inventory, full
  before/after scorecards, benchmark evidence, root-cause analyses and the
  honest remaining-gaps list (frozen measurement record).
- `evaluations/EVALUATION-m2-security-final.md` — security-round record: verification
  matrix, decision notes, upgrade remediation behavior.
- `evaluations/EVALUATION-m2-correctness-final.md` — current operational status:
  verification matrix, correctness-round decision notes, pipeline invariants.
- `evaluations/EVALUATION-m3-final.md` — M3 Mode-2 live-LLM benchmark:
  LoCoMo-10 and LongMemEval-S reader/judge results, blinded handoff
  evaluation, consolidation verification.
- `evaluations/EVALUATION-m3-errata.md` — M3-era corrections, including the
  v4 `i06` insufficiency regression tracked as issue #235.

## Verification properties under test

The segmenter reproduces frozen reference passage enumerations
byte-for-byte; importer idempotency (reimport of same revision/bytes is a
no-op, reused revision ID with different bytes is an error); binding-collapse
markers survive QA-span writes; negative QA margins graduate to uncertainty
instead of suppressing evidence; diversity capping preserves exact top-3
gate behavior. `cargo test` covers these plus the retrieval, temporal,
conflict-resolution and lifecycle units — 410 tests, all passing in the current verification run.

## License

Source code is licensed under the **Elastic License 2.0 (ELv2)** — see
[`LICENSE`](LICENSE) for the authoritative terms.

**Non-binding summary:** ELv2 allows royalty-free personal use, research, and
internal company use, subject to the terms in [`LICENSE`](LICENSE). You may
not offer Ganesh to third parties as a hosted or managed service that gives
them access to a substantial set of its features or functionality. You may
not tamper with license-key functionality, remove or obscure features
protected by a license key, or alter, remove, or obscure the licensor's
notices. Contact the repository owner if you need a separate license,
including for a hosted offering not permitted by ELv2.

Frozen public Wikipedia snapshots under `fixtures/` remain licensed under
**CC BY-SA 4.0** (see the per-corpus `NOTICE` files). Gitignored local ONNX
model weights are governed by their respective upstream HuggingFace model
licenses.
