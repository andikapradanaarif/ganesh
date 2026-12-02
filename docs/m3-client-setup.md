# M3 client setup — MCP tools and local capture

This document is the copy-paste setup for connecting a coding assistant to a
running Ganesh service (M3 Phase 1). Everything on the read path is local and
deterministic; the service never calls an external model provider.

## 1. The service

```
target/release/ganesh-server --db /path/to/ganesh.db --bind 127.0.0.1:4315 --policy /path/to/policy.json
```

The policy maps bearer keys to installations and projects:

```json
{
  "keys": {
    "key-laptop":  { "installation": "laptop-a",  "projects": ["project-a"] },
    "key-server":  { "installation": "server-a",  "projects": ["project-a", "project-b"] },
    "key-owner":   { "installation": "owner",     "projects": ["project-a", "project-b"], "owner": true }
  }
}
```

Keys are secrets. They travel only in the `X-Ganesh-Key` header (or
`Authorization: Bearer`), never in URLs, and the service
never persists them — audit and authorship record the non-secret installation
label.

## 2. MCP configuration

Six tools are exposed: `search_context`, `open_citation`, `get_brief`,
`save_checkpoint`, `publish_lesson`, `report_outcome`.

### Claude Code

```json
{
  "mcpServers": {
    "ganesh": {
      "command": "/path/to/target/release/ganesh-mcp",
      "env": {
        "GANESH_REST_URL": "http://127.0.0.1:4315",
        "GANESH_API_KEY": "key-server"
      }
    }
  }
}
```

### Codex

```toml
[mcp_servers.ganesh]
command = "/path/to/target/release/ganesh-mcp"
env = { GANESH_REST_URL = "http://127.0.0.1:4315", GANESH_API_KEY = "key-server" }
```

### Generic MCP clients

Spawn `ganesh-mcp` on stdio with the two environment variables above. The
bridge is a thin pure-HTTP forwarder — all retrieval, access and validation
logic lives in the service.

## 3. Session-start and session-end snippets

The handoff contract: read the brief at session start, write a checkpoint at
every meaningful boundary.

**Session start** — the agent calls `get_brief` with its active project:

```
get_brief({ "project": "project-a" })
```

The brief is bounded (≤ 2 KB) and carries the active checkpoint(s) — with the
last verified action, blocker and next step exactly as recorded — plus the
permitted lesson trigger map. Unknown fields are absent, never invented.

**Session end / work boundary** — capture locally first; the spool is durable
even when the laptop is offline:

```
ganesh-capture checkpoint \
  --spool ~/.ganesh/spool \
  --project project-a \
  --objective "implement the retry handler" \
  --completed-work "handler written, unit tests pass" \
  --last-verified-action "cargo test -p ganesh-core: 94/94 passed" \
  --blocker "integration test times out on CI" \
  --next-step "reproduce locally with --nocapture" \
  --workspace-rev "ca6bc53" \
  --verification-status observed \
  --supports ev-9-project-a-evt-deploy-log-1 \
  --url http://127.0.0.1:4315
```

Support references use the project-namespaced revision shape
`<kind>-<len>-<project>-<event-id>`, where `<len>` is the project's byte
length — the length prefix keeps the composition injective for hyphenated
segments (project `service` + event `api-deploy` can never collide with
project `service-api` + event `deploy`). An evidence write with `--event-id
evt-deploy-log-1` in `project-a` is cited as `ev-9-project-a-evt-deploy-log-1`.

`--url` attempts an immediate flush; without it (or when offline) the event
stays `captured_locally` until the next flush. Exit codes are honest about
the state of the event just captured — never aggregate spool work: 0 means
captured and the service accepted THIS event, **3 means durably captured but
THIS event's delivery is pending** — never a memory-loss signal, simply a
later flush's work — **4 means durably captured but permanently rejected**
(dead-lettered: the bytes can never be accepted, operator attention
required), 1 means the capture itself was not durable, 2 usage errors.
Unrelated spool events pending or dead-lettering in the same flush never
produce false failure or false success for the capture at hand. `ganesh-capture flush` mirrors this:
0 fully converged, 1 deliveries pending, 2 events newly dead-lettered.
Re-capturing an already-accepted event id with the same payload is a no-op
that never regresses the accepted state. Automation keying retries on exit
code should treat 3 as success-with-pending-delivery; retries of 1 must
pass a stable `--event-id` to remain idempotent. Capture is safe to script into
shell hooks because every event carries a stable idempotent identity.

**Git hook example** (`.git/hooks/post-commit`):

```sh
#!/bin/sh
rev=$(git rev-parse --short HEAD)
ganesh-capture checkpoint --spool ~/.ganesh/spool --project project-a \
  --objective "$(git log -1 --pretty=%s)" \
  --last-verified-action "committed $rev" \
  --workspace-rev "$rev" \
  --verification-status proposed 2>/dev/null || true
```

The hook ignores the exit status deliberately: capture is durable whether or
not the delivery succeeds, and exit 3 (captured, delivery pending) is normal
whenever the laptop is offline.

**Flush after offline periods** (cron, systemd timer, or manual):

```
export GANESH_API_KEY=key-server
ganesh-capture flush --spool ~/.ganesh/spool --url http://127.0.0.1:4315
ganesh-capture status --spool ~/.ganesh/spool
```

Flush is idempotent: safe to re-run after crashes or overlapping schedules.
The service dedupes by event identity, so a retried delivery reports
`already_accepted` rather than duplicating memory.

## 4. Lessons across projects

```
ganesh-capture lesson \
  --spool ~/.ganesh/spool \
  --project project-a --audience project-b \
  --category task --scope generated-clients \
  --use-when "Use when a generated API client fails to compile after a schema change" \
  --check-locally "confirm the client is generated from the same schema package" \
  --what-was-tried "regenerated the client instead of patching types by hand" \
  --outcome "compile and tests green in one pass" \
  --verification-status observed \
  --supports ev-9-project-a-evt-schema-break-1
```

The recipient in `project-b` sees the lesson text and its citation — never
the private backing evidence. When the backing evidence is corrected,
revoked or deleted, the lesson disappears from project B automatically until
it is re-linked.

## 5. Owner value review

Open `http://127.0.0.1:4315/ui` with the owner key and use the **Value** tab:
deliveries, citation opens, reported uses and observed outcomes per revision,
with unknown outcomes labelled unknown rather than guessed. Feedback is
optional — `report_outcome` exists so agents can record use, but a memory
delivered and ignored still counts as delivered.

## Chronology note

The MCP write tools deliberately do not expose `occurred_at`: MCP-written records carry server-now chronology, which is correct for real-time agents. Honest historical chronology flows through `ganesh-capture` (offline capture stamps) or the REST write endpoints directly — use those when replaying offline batches where original ordering matters.

## Telemetry attribution for multi-project keys

Delivery and citation telemetry attribute to the project the agent is acting for. Single-project credentials are unambiguous and need nothing. A credential holding **multiple projects** should pass `active_project` on `search_context` and `open_citation` — without it, deliveries record an honest `"unknown"` recipient rather than a guessed project, and the owner's per-project value view cannot count the handoff. `active_project` is telemetry-only: it never widens or narrows what the caller can read, and it must be a project the credential owns (400 otherwise).

## Sharing and authority notes for operators

Cross-project lesson publication requires the writing key's policy entry to declare the target in `publish_targets` — a per-project key without it gets a 403/400 by design. Example policy entry:

```json
"keys": {
  "gk-agent-a": { "installation": "laptop-a", "projects": ["project-a"], "publish_targets": ["project-b"] }
}
```

Unattended supersession is deliberately open to agent keys for authority-0 evidence — that is what lets agents retire stale machine-generated claims without owner round-trips. Owner-seeded curated documents (runbooks, imported references) should be seed-imported at authority ≥ 1 so agent writes cannot supersede them; owner corrections automatically carry authority 1.
