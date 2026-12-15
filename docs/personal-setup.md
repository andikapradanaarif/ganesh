# Personal daily-driver setup

Run mem as your own second memory: a local `mem-server` under
launchd/systemd, `mem-mcp` wired into your coding agents, and — strictly
opt-in — a nightly write-time consolidation pass. Everything on the read
path is local and deterministic; the server never calls an external model
provider. Consolidation is the only place an LLM may touch the system, it
is WRITE-side only, off by default, and every proposal passes through the
same hardened tier-2 validation as any other write.

## 1. Build and install

```
cargo build --release --workspace
install -m755 target/release/mem-server target/release/mem-capture target/release/mem-mcp ~/.local/bin/
```

Place the three certified INT8 ONNX model directories anywhere stable, e.g.
`~/.mem/models/embedder-model/`, `~/.mem/models/reranker-model/`,
`~/.mem/models/qa-verifier-model/` (each containing its `.onnx` weights,
tokenizer and config). Point the server at them through
`MEM_EMBEDDER_MODEL_DIR`, `MEM_RERANKER_MODEL_DIR`,
`MEM_QA_VERIFIER_MODEL_DIR`. (Every `MEM_*` variable also accepts its legacy
pre-rename `GANESH_*` spelling as a fallback, and the server accepts the
legacy `X-Ganesh-Key` header in addition to `X-Api-Key`.) Without models the server still runs —
retrieval degrades honestly and `/v1/health` says so — but dense recall,
reranking and verification are weaker. Never substitute other weights for
certified runs; substitution invalidates comparability.

## 2. Bootstrap with `mem-capture init`

```
mem-capture init --project personal
```

This writes, idempotently (never clobbering without `--force`):

- `~/.mem/policy.json` — fresh random bearer keys (owner + agent), mode 0600
- `~/.mem/agent.env` — `MEM_REST_URL` / `MEM_API_KEY` / `MEM_SPOOL_DIR`, mode 0600
- `~/.mem/spool/` — the durable capture spool

Raw keys are never printed — stdout shows masked prefixes only. The full
keys live exclusively in the two 0600 files. Use `--dir`, `--installation`,
`--bind`, and repeated/comma-separated `--project` flags to customize;
`--project laptopwork,serverside` enrolls multiple projects in one pass.

Laptop + server installations: run `init` once per machine with a distinct
`--installation` label, then merge the keys into ONE `policy.json` on the
machine that hosts `mem-server` (or run one server per machine — keys
never need to leave their host).

## 3. Run the server daily

### macOS (launchd)

```
sed -e "s|__HOME__|$HOME|g" examples/com.mem.server.plist > ~/Library/LaunchAgents/com.mem.server.plist
launchctl load ~/Library/LaunchAgents/com.mem.server.plist
```

### Linux (systemd --user)

```
cat > ~/.mem/server.env <<EOF
MEM_EMBEDDER_MODEL_DIR=$HOME/.mem/models/embedder
MEM_RERANKER_MODEL_DIR=$HOME/.mem/models/reranker
MEM_QA_VERIFIER_MODEL_DIR=$HOME/.mem/models/qa-verifier
EOF
chmod 600 ~/.mem/server.env
sed -e "s|__HOME__|$HOME|g" examples/mem-server.service > ~/.config/systemd/user/mem-server.service
systemctl --user daemon-reload
systemctl --user enable --now mem-server
```

The `server.env` step is not optional decoration: the unit sources it with
systemd's lenient `-` prefix, so if the file is missing the server starts
anyway — **degraded, with no retrieval models loaded**, and the only signal
is in the journal. Create it before enabling, adjust the paths to wherever
your models actually live, and confirm the models loaded in the journal
(`journalctl --user -u mem-server`) or via the health endpoint's model
status.

Both templates are placeholders — they reference `__HOME__` only and
contain no real paths or secrets. The **systemd** unit sources
`~/.mem/server.env` for the model directories; the **launchd** template
cannot read env files (a launchd limitation), so it carries the default
model paths in its `EnvironmentVariables` dict — adjust them in the plist
before loading if your models live elsewhere. Verify:

```
curl -s http://127.0.0.1:4315/v1/health
```

## 4. Wire the agents

### MCP client configuration

```json
{
  "mcpServers": {
    "mem": {
      "command": "/Users/you/.local/bin/mem-mcp",
      "env": {
        "MEM_REST_URL": "http://127.0.0.1:4315",
        "MEM_API_KEY": "your-agent-key-from-policy.json"
      }
    }
  }
}
```

The six tools: `search_context`, `open_citation`, `get_brief`,
`save_checkpoint`, `publish_lesson`, `report_outcome`. See
`docs/m3-client-setup.md` for Codex/generic-client variants.

### Agent instruction snippet (CLAUDE.md / AGENTS.md / system prompt)

```
You have a persistent second memory through the mem MCP tools.
- At session start call get_brief for the active project and continue from
  the recorded next_step exactly as written.
- Call search_context before re-deriving anything a past session may have
  learned; open_citation to read any cited evidence in full.
- At every meaningful boundary call save_checkpoint with the last VERIFIED
  action, the current blocker (or empty) and the next step.
- When you discover a durable non-obvious fact about the task, the user or
  the environment, call publish_lesson with an imperative "Use when…"
  trigger and honest verification_status.
- After completing something a lesson or checkpoint predicted, call
  report_outcome so memory quality is measured, not assumed.
```

## 5. Automatic capture hooks

`mem-capture hook git-commit --project personal` spools a grounded
evidence event for the latest commit — hash, subject, file stats and names
only, never diff contents (diffs are where secrets live). The event id is
the deterministic `git-<project>-<full-sha>` (project names outside the
`[A-Za-z0-9._-]` alphabet are replaced by a digest — `git-proj-<hash>-<sha>`),
so repeated runs are safe no-ops and the same commit can be captured
independently into different projects.
Wire it into a git `post-commit` hook:

```
cat > .git/hooks/post-commit <<'EOF'
#!/bin/sh
. ~/.mem/agent.env
"$HOME/.local/bin/mem-capture" hook git-commit --project personal
EOF
chmod +x .git/hooks/post-commit
```

Capture failures are deliberately NOT suppressed: post-commit hook exit
codes never affect the commit itself (git ignores them), so there is no
reason to hide the error — a failing capture prints its diagnostic into
your commit output where you can see it, instead of silently never
capturing again.

The spool is durable offline-first capture: events persist locally before
any delivery, and `mem-capture flush` replays exactly what the service
has not confirmed. Add a periodic flush (cron/launchd) or flush on demand.

## 6. Optional write-time consolidation ("sleep-time")

OFF by default. When you want it, distill session transcripts into
grounded memory explicitly:

```
# Source credentials first — both --apply and flush need MEM_SPOOL_DIR.
. ~/.mem/agent.env

# Always dry-run first — nothing is written without --apply.
mem-capture consolidate --project personal \
  --input ~/.mem/transcripts/2026-01-15.md \
  --processor-cmd /path/to/your/distill-script

# Then apply through the durable spool:
mem-capture consolidate --project personal \
  --input ~/.mem/transcripts/2026-01-15.md \
  --processor-cmd /path/to/your/distill-script \
  --apply
mem-capture flush
```

- `--processor-cmd` is any local stdin→stdout JSON script — ideal for
  offline deterministic distillation.
- `--openai-compat-url http://127.0.0.1:11434/v1/chat/completions --model
  qwen2.5` uses a local Ollama (or LM Studio) endpoint; `--api-key-env
  VAR` reads any required secret from the environment — never put keys on
  the command line where `ps` exposes them.
- The processor receives `{"task", "project", "transcript"}` on stdin and
  must emit proposal JSON on stdout:

  `evidence.text` MUST be a contiguous verbatim span copied exactly from
  the transcript (preserving punctuation and whitespace) — never a
  paraphrase. Tier-1 evidence is verbatim source by definition; the
  consolidator rejects anything else locally before any write.

  Scope compatibility is enforced: a lesson declaring `scope` S can only
  cite evidence whose scope is empty or case-insensitively equal to S —
  the server evaluates whether the support is eligible in the dependent's
  own scope, and a mismatch is a permanent rejection. **Prefer empty scope
  on evidence**: empty scope is universal and citable from any dependent.
  Reserve scoped evidence for material that genuinely must not surface
  outside one scope, and scope your lessons to match when you use it.

  ```json
  {
    "evidence": [{"title": "...", "text": "<verbatim span of transcript>", "scope": "...", "occurred_at": "YYYY-MM-DD"}],
    "checkpoints": [{"objective": "...", "completed_work": "...", "last_verified_action": "...",
                     "blocker": "...", "next_step": "...", "verification_status": "proposed|observed|unverified",
                     "occurred_at": "YYYY-MM-DD  ← REQUIRED: checkpoints are handoff chronology",
                     "supports_evidence_indices": [0]}],
    "lessons": [{"category": "task|user|environment", "scope": "...", "use_when": "Use when ...",
                 "check_locally": "...", "what_was_tried": "...", "outcome": "...",
                 "verification_status": "proposed|observed|unverified", "audience": [],
                 "occurred_at": "YYYY-MM-DD  ← optional",
                 "supports_evidence_indices": [0]}]
  }
  ```
- `occurred_at` on checkpoints is REQUIRED — checkpoints are precisely
  handoff chronology: the brief orders them newest-first by it, so omitting
  it would mean the service stamps the eventual flush time, and a sleep-time
  pass over an older transcript then jumps the handoff ordering ahead of
  newer correct work purely because it ran later. Derive it deterministically
  from the transcript (its date or content) — the byte-determinism contract
  already requires deterministic output, so correct chronology costs no
  idempotency. If the transcript has no trustworthy date, decline to emit
  the checkpoint rather than guess. `occurred_at` on lessons is optional —
  lessons may be genuinely timeless — but validated when present.
- The schema is fixed and fail-closed, exactly like unknown CLI flags:
  all three top-level arrays are required even when empty, and unknown or
  misspelled keys — `evidense`, `completedWork` — are schema errors, never
  silent omissions.
- Safety is fail-closed: `observed` records without evidence references
  are rejected locally; lessons without an imperative trigger are rejected
  locally; cross-project audience is stripped unless you explicitly pass
  `--allow-cross-project` — an LLM hallucination can never publish private
  memory on its own.
- **Trust boundary:** Local validation enforces *verbatim provenance*
  (evidence spans exist unchanged in the input transcript) and *structural
  grounding* (every `observed` or cross-project record cites one), **not**
  *semantic entailment* — a zero-model client cannot prove that a processor's
  summarized claim faithfully matches the quoted span (a confused processor
  could quote a real span and write a contradicting `observed` lesson citing
  it). Always dry-run first, prefer `verification_status: "proposed"` for
  untrusted processors, and inspect/correct consolidated entries in the
  owner UI.
- Re-running on the same input is idempotent **when the processor is
  byte-deterministic** (temperature 0, pinned model and prompt — which the
  bundled contract requests but cannot enforce): event ids derive from
  sha256(project + input digest + kind + index) and both spool and service
  dedupe by event id, so identical output dedupes to zero new memories.
  If the processor diverges for identical input, the second run fails
  closed with a payload conflict — never a silent overwrite, never silent
  accretion of contradicting memory. Treat that conflict as a signal to
  pin or fix your processor.

Nightly consolidation example (cron):

```
15 3 * * * . "$HOME/.mem/agent.env" && { "$HOME/.local/bin/mem-capture" consolidate --project personal --source-dir "$HOME/.mem/transcripts" --since $(date -v-1d +\%F 2>/dev/null || date -d yesterday +\%F) --processor-cmd "$HOME/bin/distill" --apply; rc=$?; "$HOME/.local/bin/mem-capture" flush; frc=$?; [ $rc -eq 0 ] && [ $frc -eq 0 ]; }
```

Flush must run **independently of consolidation success**, never chained
behind `&&`: a partially rejected batch still writes its valid records to
the spool and then exits nonzero by design — chaining `&&` would strand
those valid records forever. A processor that reproducibly emits one bad
record is a common systematic failure, and with `&&` even the valid memory
would never reach the service. The snippet above saves the consolidation
status, always flushes, and finishes nonzero if EITHER failed — automation
keyed on exit status must see delivery failure too, not just consolidation
failure.

**Known design limitation — rolling-input duplication.** Event identity
derives from the digest of the *entire concatenated batch* (including its
invocation-path headers), so the "same input is idempotent" contract is
exact — but appending to a long-lived transcript, renaming it, or shifting
the overlapping `--source-dir` window changes the batch digest and therefore
the event ids even when the extracted records are identical. Nightly
overlapping consolidation can thus accumulate duplicate evidence and lessons
across runs. The `--since` window above is deliberately non-overlapping
(yesterday only), which sidesteps the issue for the documented flow; if you
consolidate overlapping windows, expect duplicates. A per-record
stable-content identity or explicit supersession strategy is future work —
it requires a service-level decision about what "the same memory stated
twice" means, and is deliberately out of this PR's write-side-only scope.

Cron commonly runs with a minimal `PATH` (often only `/usr/bin:/bin`), so
every binary above is referenced by absolute path — a bare `mem-capture`
in crontab silently never runs. `--source-dir` ingests files ending in
`.md`, `.txt`, `.jsonl` or `.log` **only**; any other regular file in the
directory is a hard error rather than a silent skip, so a stray `.json`
export can never produce an incomplete consolidation that reports success.
Hidden files and subdirectories are the explicit exclusions.

Review what consolidation wrote in the owner UI at
`http://127.0.0.1:4315/ui` (enter the owner key from `policy.json`).
Anything wrong can be corrected or withdrawn there — consolidation
proposals are ordinary tier-2 writes with full provenance, never a bypass.
