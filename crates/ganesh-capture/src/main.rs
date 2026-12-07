//! Local durable capture adapter: write-ahead spool for checkpoints, lessons
//! and evidence at the source installation. Capture persists the event
//! locally BEFORE any delivery attempt (state captured_locally); flush
//! delivers to the service and marks accepted_by_service only after a durable
//! HTTP 200 receipt. Crash-safe and idempotent: re-running flush after an
//! offline period or mid-flush crash replays exactly what the service has not
//! yet confirmed, and the service's own event-id idempotency dedupes events
//! it already accepted.
//!
//! Spool layout: one JSON document per event under <spool>/events/<id>.json,
//! written atomically (temp file + rename).

mod args;
mod sha256;
mod capture;
mod consolidate;
mod fact_extract;
mod proposal;
mod schema;
mod flush;
mod setup;
mod spool;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(cmd) = args.first().map(String::as_str) else {
        usage(2);
    };
    let code = match cmd {
        "checkpoint" => capture::capture_cmd("checkpoint", &args[1..]),
        "lesson" => capture::capture_cmd("lesson", &args[1..]),
        "evidence" => capture::capture_cmd("evidence", &args[1..]),
        "flush" => flush::flush_cmd(&args[1..]),
        "status" => flush::status_cmd(&args[1..]),
        "init" => setup::init_cmd(&args[1..]),
        "hook" => setup::hook_cmd(&args[1..]),
        "consolidate" => consolidate::consolidate_cmd(&args[1..]),
        other => {
            eprintln!("unknown command: {other}");
            usage(2);
        }
    };
    std::process::exit(code);
}

pub(crate) fn usage(code: i32) -> ! {
    eprintln!(
        "usage:
  ganesh-capture checkpoint --spool <dir> --project <p> --objective <o> --verification-status <observed|proposed|unverified>
      [--scope s] [--completed-work w] [--last-verified-action a] [--blocker b] [--next-step n] [--workspace-rev r]
      [--supports id1,id2] [--supersedes rev] [--event-id id] [--url <rest>]
  ganesh-capture lesson --spool <dir> --project <p> --category <task|user|environment> --scope <s>
      --use-when <t> --check-locally <t> --what-was-tried <t> --outcome <t> --verification-status <s>
      [--audience p1,p2] [--supports id1,id2] [--supersedes rev] [--claim-key k] [--event-id id] [--url <rest>]
  ganesh-capture evidence --spool <dir> --project <p> --article-id <a> --title <t> --occurred-at <iso>
      (--text <t> | --text-file <path>) [--scope s] [--source-type st] [--supersedes rev] [--claim-key k] [--event-id id] [--url <rest>]
  ganesh-capture flush [--spool <dir>] [--url <rest>]   (env GANESH_SPOOL_DIR/GANESH_REST_URL/GANESH_API_KEY)
  ganesh-capture status [--spool <dir>]                 (or GANESH_SPOOL_DIR)
  ganesh-capture init [--dir <path>] [--project <p>] [--installation <label>] [--bind <addr>] [--force]
  ganesh-capture hook git-commit --project <p> [--spool <dir>]
  ganesh-capture consolidate --project <p> (--input <file> | --source-dir <dir>)
      (--processor-cmd <cmd> | --openai-compat-url <url> --model <name> [--api-key-env <var>])
      [--since <YYYY-MM-DD>] [--mode spool|direct] [--spool <dir>] [--apply] [--allow-cross-project]
      [--profile coding|facts] [--rpm-delay-ms <ms>] [--session-header <header>] [--session-id <id>]
      (--since uses transcript file mtime for coding inputs and session occurred_at for facts sessions)"
    );
    std::process::exit(code)
}

