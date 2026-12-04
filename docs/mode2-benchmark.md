# Mode-2 benchmark guide

Ganesh has two benchmark modes:

- **Mode-1**: retrieval-only, offline, zero provider calls. This is the default whenever no `--reader-*` flag is present.
- **Mode-2**: retrieval plus an optional reader LLM and a mandatory judge. Mode-2A uses verbatim Tier-1 retrieval only. Mode-2B additionally runs write-time consolidation through the real `ganesh-capture consolidate --apply --mode direct` path, then reruns the same questions with consolidated memory plus verbatim retrieval.

Credentials are never accepted as raw CLI arguments. Use `--reader-api-key-env`, `--judge-api-key-env`, `--consolidate-api-key-env`, or `--agent-api-key-env` to name an environment variable.

## Build

```bash
cargo build --release --workspace
```

Run commands from the repository root. For certified model-backed runs, export:

```bash
export GANESH_REQUIRE_EMBEDDER=1 GANESH_REQUIRE_RERANKER=1 GANESH_REQUIRE_QA_VERIFIER=1
```

## Mode-1 zero-provider baselines

```bash
target/release/ganesh-bench locomo \
  --data fixtures/benchmarks/locomo10.json \
  --top-k 10 --out /tmp/locomo-mode1.json

target/release/ganesh-bench longmemeval \
  --data fixtures/benchmarks/longmemeval_s_cleaned.json \
  --top-k 10 --out /tmp/longmemeval-mode1.json
```


## Mode-2A: verbatim retrieval + reader/judge

With a local Ollama OpenAI-compatible endpoint:

```bash
target/release/ganesh-bench locomo \
  --data fixtures/benchmarks/locomo10.json --top-k 10 \
  --reader-url http://127.0.0.1:11434/v1/chat/completions \
  --reader-model qwen2.5:7b-instruct \
  --judge-url http://127.0.0.1:11434/v1/chat/completions \
  --judge-model qwen2.5:7b-instruct \
  --out /tmp/locomo-mode2a.json

target/release/ganesh-bench longmemeval \
  --data fixtures/benchmarks/longmemeval_s_cleaned.json --top-k 10 \
  --reader-url http://127.0.0.1:11434/v1/chat/completions \
  --reader-model qwen2.5:7b-instruct \
  --judge-url http://127.0.0.1:11434/v1/chat/completions \
  --judge-model qwen2.5:7b-instruct \
  --out /tmp/longmemeval-mode2a.json
```

With an authorized OpenAI-compatible API:

```bash
export OPENAI_API_KEY=...   # export only; never put the key in argv
target/release/ganesh-bench locomo \
  --data fixtures/benchmarks/locomo10.json --top-k 10 \
  --reader-url https://api.example.com/v1/chat/completions \
  --reader-model my-reader --reader-api-key-env OPENAI_API_KEY \
  --judge-url https://api.example.com/v1/chat/completions \
  --judge-model my-judge --judge-api-key-env OPENAI_API_KEY \
  --out /tmp/locomo-mode2a.json
```

Local command transports are whitespace-split and executed directly, never through a shell (`--reader-cmd /path/to/reader --judge-cmd /path/to/judge`). For deterministic offline smoke tests only, use `--judge-exact`; it performs normalized containment/abstention scoring and records zero judge provider calls.

## Mode-2B: consolidation + verbatim + reader/judge

Add exactly one consolidator transport. The benchmark invokes the sibling `ganesh-capture` binary in direct mode; it does not write SQLite itself and does not bypass `ganesh-server`.

```bash
target/release/ganesh-bench locomo \
  --data fixtures/benchmarks/locomo10.json --top-k 10 \
  --consolidate-url http://127.0.0.1:11434/v1/chat/completions \
  --consolidate-model qwen2.5:7b-instruct \
  --reader-url http://127.0.0.1:11434/v1/chat/completions \
  --reader-model qwen2.5:7b-instruct \
  --judge-url http://127.0.0.1:11434/v1/chat/completions \
  --judge-model qwen2.5:7b-instruct \
  --out /tmp/locomo-mode2b.json
```

The report separates the `verbatim-only` arm measured before consolidation from the `consolidated+verbatim` arm measured after it. Consolidation verification reports project isolation, chronology violations, and write-stamped timeless lessons explicitly. Local-LLM consolidation can use `GANESH_CONSOLIDATE_TIMEOUT_SECS` (default 900) and `GANESH_CAPTURE_TIMEOUT_SECS` (default 1200).

## Agent handoff evaluation

Deterministic offline CI run (zero network provider calls, real REST + MCP inside the harness):

```bash
target/release/ganesh-bench agent-eval \
  --mock-agent --out /tmp/agent-eval-mock.json
```

Real-agent run:

```bash
target/release/ganesh-bench agent-eval \
  --agent-url http://127.0.0.1:11434/v1/chat/completions \
  --agent-model qwen2.5:7b-instruct \
  --out /tmp/agent-eval-llm.json
```

Or use `--agent-cmd /path/to/agent`. The summary reports baseline and Ganesh pass rates, stale/revoked and private-project leaks, maximum brief bytes against the 2,048-byte budget, citation integrity, average tool steps, and token usage.

## Honest reporting rules

Always publish:

1. LoCoMo `overall_4cat_non_adversarial` **and** `overall_5cat_full`; never silently blend Cat-5 adversarial questions into a headline 4-category comparison.
2. `cat5_adversarial_accuracy` and `cat5_hallucination_rate` for LoCoMo, and `_abs` abstention accuracy for LongMemEval.
3. Exact reader, judge and consolidator model names or command paths, `top_k`, provider-call counts and token usage.
4. Whether numbers are Mode-1, Mode-2A or Mode-2B. Mode-2B must state that consolidated memory was produced through the hardened tier-2 REST write path.
5. Citation counts (`citations_checked`, `citations_ok` or `citations_verified`) rather than only retrieval/answer accuracy.
