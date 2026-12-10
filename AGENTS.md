# AGENTS.md

Guidance for agents working in this repository.

## What this is

Ganesh: an offline, source-cited passage retrieval engine in Rust. Given a
question it returns up to `top_k` verbatim passages with stable citation
tokens, or an explicit `insufficient_context`, with zero model-provider calls
(no network at query time).

- **M1** (the README) is the frozen benchmark milestone: import a frozen
  Wikipedia corpus into SQLite, segment it, retrieve with FTS5/BM25, abstain,
  issue and resolve citations.
- **M2** (most of the current code, see `evaluations/EVALUATION-m2-phase1.md`) adds a
  bi-temporal revision lifecycle (effective windows, supersession, scoped
  visibility, revocation, multi-source support) and hybrid retrieval
  (BM25 + dense embeddings fused by RRF, cross-encoder reranking, QA
  verifier).

`docs/personal-second-memory-roadmap.md` is the requirements authority:
milestone acceptance criteria (§5), the benchmark and decision rules (§7), and
the implementation instruction (§8). The `evaluations/EVALUATION-*.md` files in `evaluations/` are the authoritative record of what actually passed. When README and
code disagree, trust the code plus the newest evaluation doc.

## Layout

| Path | Role |
| --- | --- |
| `crates/ganesh-core` | All retrieval logic. `store` (SQLite schema, import, eligibility, citations), `segment`, `search` (recall, fusion, rerank, selection, abstention), `accept` (typed acceptance checks), `embed` / `rerank` / `qa_verify` (ONNX models), `citation` (tokens, digests), `types` (request/response envelopes) |
| `crates/ganesh-server` | axum REST adapter: `POST /v1/search`, `GET /v1/citations/:token`, `GET /v1/health` |
| `crates/ganesh-mcp` | Sync stdio JSON-RPC bridge exposing `search_context` and `open_citation`; pure HTTP forwarder, no retrieval logic |
| `crates/ganesh-capture` | Local durable capture adapter: write-ahead spool for checkpoints, lessons and evidence, plus crash-safe idempotent flush to the service |
| `crates/ganesh-bench` | Offline harness: `run`, `probe`, `preflight`, `lifecycle`, `lifecheck` |
| `crates/ganesh-corpus-tool` | Fixture preparation only (`fetch` hits the Wikipedia API, `segment` writes passage enumerations) |
| `fixtures/` | Frozen corpora, question keys, scoring specs, ONNX models, lifecycle scenarios |
| `evidence/` | Frozen run outputs and acceptance/contract reports |
| `bin/` | Untracked prebuilt binaries, do not rely on them |
| `.local/` | Untracked scratch (worktrees, capture artifacts), ignore |

Both adapters call the same `ganesh-core` functions, so a behavior change in
core changes REST and MCP together. Adapter agreement is a gate, never
"fix" one adapter only.

## Commands

Run everything from the repository root: model directories, corpus defaults
and report paths are all resolved relative to the current working directory.

```bash
cargo build --release --workspace     # required before any harness command
cargo test --release --workspace
```

Benchmark (the executable gate; exit 0 PASS, 1 FAIL, 3 INCOMPLETE, 2 usage):

```bash
cargo run --release -p ganesh-bench -- run \
  --questions fixtures/questions/heldout.v1.json \
  --report out/heldout-report.md
```

Useful flags: `--corpus <dir>` (default `fixtures/corpus`), `--details <out.json>`,
`--scoring-spec <path>`, `--mode gate|dev`.

- `gate` (default) requires a `scoring-spec.json` next to the key file (or
  `--scoring-spec`) and enforces its denominators, so a wrong roster size makes
  the run `INCOMPLETE`, not FAIL. Partial or errored adapter calls also make a
  gate run `INCOMPLETE`, never PASS.
- `dev` skips the spec entirely, always reports verdict `DEVELOPMENT`, and
  exits 0 unless the run was incomplete (then 3).

Other subcommands:

```bash
# Per-question diagnostics without a server: candidate pool, selected IDs,
# rerank scores, coverage, and the acceptance trace with relied-on sentences.
cargo run --release -p ganesh-bench -- probe --questions <key.json> [--corpus <dir>]

# Fixture validation before freezing: digests, resolvable passage locators,
# span presence, family overlap with earlier manifests, duplicate facts.
cargo run --release -p ganesh-bench -- preflight --questions <key> --corpus <dir>

# Five hardcoded M2 lifecycle scenarios over REST and MCP, incl. restart.
cargo run --release -p ganesh-bench -- lifecycle [--corpus fixtures/m2-lifecycle]

# Data-driven lifecycle replay for transfer packets (any revision IDs).
cargo run --release -p ganesh-bench -- lifecheck --corpus <dir> --scenario <scenario.json>
```

Gate fixtures demonstrate all three exit paths offline (`fixtures/gate/{pass,fail,incomplete}.questions.json`;
pass also contains `d01` a cited lookup and `d12` an abstention):

```bash
for f in pass fail incomplete; do
  cargo run --release -p ganesh-bench -- run \
    --questions fixtures/gate/$f.questions.json --report out/gate-$f.md
  echo "$f exit=$?"
done
```

Manual service use:

```bash
target/release/ganesh-server --db /tmp/ganesh.db --bind 127.0.0.1:4315 [--policy policy.json]
curl -s -X POST localhost:4315/v1/search -H 'content-type: application/json' \
  -d '{"query": "Who created Node.js?", "key": "key-alpha", "as_of": "2026-06-15", "top_k": 3}'
GANESH_REST_URL=http://127.0.0.1:4315 GANESH_API_KEY=key-alpha target/release/ganesh-mcp
```

The server prints a machine-readable `listening <addr>` line on stdout once
bound; the harness parses that line, so keep it.

## Harness mechanics you must know

- `run`, `lifecycle` and `lifecheck` spawn `ganesh-server` and `ganesh-mcp` as
  **sibling binaries in the directory of the running bench executable** (with a
  fallback to the parent directory). They do not invoke `cargo`. Build the whole
  workspace in the same profile first, or the effective-time model wiring will
  silently exercise a stale server. A debug `cargo run -p ganesh-bench` needs
  debug `ganesh-server`/`ganesh-mcp`; a release run needs release ones.
- `run` creates a temp store, imports every manifest article with digest
  verification, rebuilds the index, reimports everything to prove idempotency
  (`AlreadyPresent`; an `Imported` result there is a panic), then executes every
  question through real REST and real MCP, opens every citation through both
  adapters, and scores the REST response against the key.
- Scoring is tiered: a fact is a hit when an acceptable passage ID is returned;
  span-level evidence inside the cited passage text is recorded separately as
  `evidence_correct` (whitespace/case normalized containment).
- Fixture validation: an answerable question with a fact that lists no
  acceptable evidence aborts with exit 2 before any query runs.
- `run` embeds the model status lines and measured costs in the report, and
  prints a final `bench-result.v1` JSON object on stdout. Keep both stable,
  they are consumed by the evaluation docs.

## Models

Three local INT8 ONNX models, all optional at runtime but mandatory for any
claim that the current pipeline was exercised:

| Purpose | Directory | Env override |
| --- | --- | --- |
| Dense bi-encoder, bge-small-en-v1.5, 384-dim | `fixtures/embedder-model` | `GANESH_EMBEDDER_MODEL_DIR` |
| Cross-encoder reranker, ms-marco MiniLM | `fixtures/reranker-model` | `GANESH_RERANKER_MODEL_DIR` |
| SQuAD 2.0 answerability verifier, MiniLM | `fixtures/qa-verifier-model` | `GANESH_QA_VERIFIER_MODEL_DIR` |

Each directory needs `model-int8.onnx` plus `tokenizer.json` (and
`config.json`; the QA model also has `vocab.txt`).

Important: every `model-int8.onnx` is gitignored (the reranker and QA
directories in full, the embedder weights individually), so a fresh clone has
no weights and there is no in-repo download script. Without them the pipeline
degrades silently: no dense recall (BM25 only), no reranking, no QA verifier.
Guard runs that must not degrade with `GANESH_REQUIRE_RERANKER=1`,
`GANESH_REQUIRE_QA_VERIFIER=1`, `GANESH_REQUIRE_EMBEDDER=1`; each makes a
missing model a fatal exit 2 at startup of `ganesh-server` and
`ganesh-bench` (`ganesh-mcp` loads no models). Evaluation reports certify weight sizes
and SHA-256 prefixes, so substituting a different quantization invalidates
comparability.

## Configuration

Retrieval is tuned with environment variables, read in
`RetrievalConfig::default()` and the model modules. Treat the defaults as the
current frozen configuration; the M1 experiment flags exist so evaluation
reports can reproduce a pinned arm by unsetting them.

| Variable | Default | Effect |
| --- | --- | --- |
| `GANESH_RERANK_POOL` | 32 | Candidates pulled from recall before reranking (`candidate_limit`) |
| `GANESH_ORT_THREADS` | 6 | ONNX Runtime intra-op threads for all three models |
| `GANESH_RERANK_WIDE_WORKERS` | 8 | Worker sessions used only by `top_k > 3` parallel wide reranking |
| `GANESH_WIDE_PRECISE_RERANK_N` | 12 | Fusion-ordered wide candidates precisely rescored before deterministic backfill |
| `GANESH_PREWARM_WIDE` | off | Initialize wide-rerank workers before the server readiness line (used for per-query benchmark latency) |
| soft wide reads | opt-in | `include_abstained_passages && top_k > 3` skips the SQuAD QA verifier for latency: `qa_margin` is `None`, `ok` confidence caps at `uncertain`, and the semantic coverage override is inert; strict and `top_k <= 3` reads keep verification |
| `GANESH_QUANTITY_BINDING` | on | Quantity answers must bind a digit/number word to a measured property in one sentence |
| `GANESH_TRANSITION_CHECK` | on | State/transition questions need cue-class, polarity and environment-compatible evidence |
| `GANESH_PROPOSITION_CHECK` | on | Explicit contradiction of the asked predicate settles yes/no questions |
| `GANESH_CONTEXT_CHAIN` | on | Section headings / single-subject antecedents augment continuation sentences |
| `GANESH_ACTION_CHECK` | on | Action-aware positive support (start vs finish, antonym outcomes) |

The five check flags are parsed as "anything except `0` enables", so
`GANESH_ACTION_CHECK=0` is how a pre-experiment reference arm is reproduced.
Evaluation docs run with `env A=1 B=1 ... cargo run ...`; keep that form.

## Data model

One SQLite file (WAL mode), schema created on `Store::open`:

`sources`, `revisions` (bi-temporal fields: `effective_from/until`,
`occurred_at`, `ingested_at`, `project`, `scope`, `authority`, `supersedes`,
`supersede_mode`, `claim_key`, `audience`), `passages`, `citations`,
`audit_events`, `revocations`, `supports`, `embeddings`, and the virtual
`passages_fts` table that `rebuild_index` drops and recreates.

- Passage ID: `<revision>#p<seq>`, `seq` from 1 in document order, `<lead>` for
  the pre-heading section. Revision IDs are opaque strings; M1 uses Wikipedia
  revision numbers.
- Citation token: first 12 bytes of
  `sha256("ganesh-m1-citation-v1|" + passage_id)` as hex (24 chars). Purely
  derived from passage identity, so it survives index rebuilds and reimports.
  Do not change the salt or the truncation: tokens appear inside frozen keys
  and reports.
- `import_snapshot` verifies SHA-256 and byte length against the manifest,
  rejects a reused revision ID with different bytes, and is idempotent.
  `rebuild_index` is derived state only and also fills missing embeddings
  incrementally.
- Eligibility (visibility by project/audience, effective window at `as_of`,
  supersession in scope, surviving supports) is computed in Rust **before**
  either retriever runs, so ineligible passages can never reach reranking.
  `claim_key` collisions across equally authoritative selected revisions produce
  `status: "conflicting_evidence"` instead of silently picking a winner.

## Retrieval pipeline (search/ and accept/ modules)

1. `query_terms`: lowercase tokenization, stopwords, stemming, identifier and
   symbol aliases, checkbox normalization.
2. `CorpusView::fetch`: eligible revisions, then BM25 over `passages_fts`
   (overfetch 4x) union dense cosine over `embeddings`, fused by reciprocal
   rank fusion (k=60), truncated to `candidate_limit`.
3. Optional graded date promotion when the query activates a date precision.
4. Cross-encoder rerank of the whole eligible pool, batched; NaN/missing
   scores fall back to `f32::MIN`.
5. Selection: cross-encoder order, skip near-duplicates (token Jaccard >= 0.7),
   last slot prefers a candidate adding an uncovered query term; without a
   reranker, complementary marginal-coverage selection keeps BM25 order.
6. Coverage metrics: unweighted and IDF-weighted union/top coverage.
7. `accept::decide`: coverage gates plus typed checks (quantity binding,
   requested-unit verification, exact-date tiering, QA verifier on
   wh-extractive questions with threshold 0.0, transition/proposition/context
   chain/action checks, planned-future and negation guards). Any non-`ok`
   decision returns `insufficient_context` with no passages.
8. `confidence`: `supported` when IDF union coverage >= 0.9 and QA margin
   >= 0.5, else `uncertain`; `effective_time` echoes the `as_of` used.

Every rule records a human-readable reason in `AcceptanceTrace`; `probe` prints
them. Add new rules the same way, with the relied-on sentence span, because
that trace is what the evaluation reports quote.

## Frozen fixtures and evaluation discipline

This repository is run as a research benchmark. The rules below are enforced
socially and by tests, and breaking them invalidates results.

- **Never modify frozen fixtures.** That includes `fixtures/corpus` (v1),
  `corpus-v2`..`corpus-v6-{core,broad}`, every `*-probe`, `acc-xfer-v*`,
  `qa-xfer-v1`, `sem-xfer-v2`, `date-xfer-v3`, `m2-xfer-v1`, `m2-lifecycle`,
  `questions`, `questions-v2`, `gate`, and the `passages/` enumerations.
  `fixtures/corpus/README.md` states this explicitly and also warns that
  `fetch.py`, `sample.py`, `segment.py` are provenance-only Python, not part of
  the workspace, and must not be used to repair or regenerate fixtures. New
  material means a new directory plus a new manifest, not an edit in place.
- **Freeze before you run.** A packet is a manifest, a key, and a
  `scoring-spec.json` committed in one clean commit before any outcome is
  observed; record the freeze commit SHA. `segmentation` rules live in
  `fixtures/questions/FREEZE.md` §2 and are the spec, not an implementation
  detail.
- **Single-shot held-out.** Tune only on `dev.v1.json`. A held-out question
  that informed a fix becomes development evidence, and any improvement claim
  then needs a freshly frozen set. Evaluation docs therefore record pinned
  candidate and reference commits plus the environment flags for each arm.
- **Never rewrite history in `evidence/` or `evaluations/EVALUATION-*.md`.** They are
  evidence. Supersede with a new document and say what changed.
- Keys are scorer input only: never import them into the index or feed them to
  the retrieval path. `probe` joins the key on the evaluator side only.
- Segmenter conformance is a hard contract: `crates/ganesh-core/tests/conformance.rs`
  requires `segment()` to reproduce `fixtures/corpus/passages/*.json`
  byte-for-byte, and also asserts FTS5 availability. Changing `segment.rs`
  almost certainly breaks a frozen key, so treat the exclusion list and heading
  grammar as read-only unless the milestone deliberately re-freezes.

## Testing

- `cargo test --release --workspace` is the documented verification command.
  Tests are in-module `#[cfg(test)]` modules at the bottom of each source file,
  plus `crates/ganesh-core/tests/conformance.rs`. Tests resolve fixtures via
  `CARGO_MANIFEST_DIR`, so they work from any CWD.
- Unit tests assert the specific published failure that motivated a rule
  (e.g. "pronominal one and code literals do not satisfy operator count",
  "versions stay excluded decimals with units pass"). When you add or change an
  acceptance rule, add the defeating example and the control that must still
  pass.
- The repo carries a GitHub Actions CI workflow (`.github/workflows/ci.yml`,
  added under issue #223) running build, test and clippy on push/PR to `main`;
  keep `cargo clippy --workspace --all-targets -- -D warnings` clean. There is
  no formatter config; do not add toolchains the project does not use. Verify
  with `cargo build` and `cargo test`.
- `bench run` is the end-to-end test. A change to ranking or acceptance should
  be checked against the smallest relevant fixture (`probe` first, then a `dev`
  gate run), and against frozen M1 suites for regressions. `fixtures/corpus-v6-core`
  is the formal gate; also run `fixtures/corpus-v4` for retrieval/acceptance PRs
  because its marginal insufficiency controls catch regressions v6-core can miss.
  If v4 deviates from the historical record, run a clean-`main` control before
  attributing the deviation to the current PR.

## Conventions and gotchas

- Dependencies are deliberately minimal and mostly pinned: no `clap`, no
  `chrono`, no `anyhow`. CLI parsing is hand-rolled `std::env::args` loops with
  `--flag value` pairs, so every subcommand has its own match block; add new
  flags in each block and keep unknown arguments a hard exit 2. Dates use the
  hand-rolled `types::now_iso` / `iso_from_unix`; keep ISO `YYYY-MM-DD` strings.
- `ort` is pinned exactly (`=2.0.0-rc.10`) because the API churns. Do not bump
  it casually; the model I/O names and tensor shapes are fixed to it.
- Server startup uses `expect` on missing `--db`, unreadable policy, or bind
  failure. That is intentional fail-loud behavior, not an oversight.
- Identity comes only from the credential store (`--policy` resolves `key` to a
  project set, always including `public`). `caller` in `SearchRequest` is an
  informational label and `SearchDebug`-style plumbing must never let a request
  widen its own access. Citation opening re-checks permission at open time.
- Status strings are lowercase snake case and are part of the contract:
  `ok`, `insufficient_context`, `conflicting_evidence`, confidence
  `supported` / `uncertain` / `insufficient_context`.
- `include_abstained_passages` is an explicit opt-in soft-evidence delivery
  flag on search requests. Default/strict retrieval remains hard-abstained:
  `insufficient_context` returns no passages. Soft responses may return
  caller-eligible selected passages, but both `status` and `confidence`
  remain `insufficient_context`; `confidence: "uncertain"` is reserved for
  `status: "ok"` responses. Soft responses never widen project visibility,
  and strict/soft responses are isolated in the query cache.
- Comments are load-bearing here. Module and function docs explain the design
  decision, the measured failure it fixed, and the issue number (`#163`,
  `#165`, `#167`, `#169`, `#173`). Match that style: explain *why* and cite the
  evidence; never restate the code.
- Segment exclusion list and heading grammar, the RRF constant (60), the
  Jaccard 0.7 diversity threshold, the QA threshold 0.0, and the IDF coverage
  threshold 0.75 are frozen behaviors referenced by documents. Do not tune them
  in place; make it a predeclared experiment with a new evaluation.
- If a run reports `INCOMPLETE`, do not treat it as a near-pass: roster size,
  transport failure or a missing/inconsistent `scoring-spec.json` produced it.

## Where to look first

| Question | File |
| --- | --- |
| Search/abstain behavior | `crates/ganesh-core/src/search/`, `crates/ganesh-core/src/accept/` |
| Schema, import, eligibility, citations | `crates/ganesh-core/src/store/` |
| Segmentation spec | `crates/ganesh-core/src/segment.rs`, `fixtures/questions/FREEZE.md` §2 |
| Scoring and exit codes | `crates/ganesh-bench/src/main.rs` |
| Lifecycle scenarios | `crates/ganesh-bench/src/lifecycle.rs`, `lifecheck.rs`, `fixtures/m2-lifecycle/` |
| Model wiring and guards | `crates/ganesh-core/src/{embed,rerank,qa_verify}.rs` |
| Milestone requirements | `docs/personal-second-memory-roadmap.md` §5, §7, §8 |
| What passed and why | `evaluations/EVALUATION-m2-phase1.md`, `evaluations/EVALUATION-v6.md`, `evidence/` |
