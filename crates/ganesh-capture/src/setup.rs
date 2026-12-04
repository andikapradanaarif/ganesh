//! Personal daily-driver bootstrap (`init`) and workflow capture hooks
//! (`hook`). Local-only operations: key generation uses OS randomness, no
//! network calls happen here, and raw bearer keys never reach stdout.

use crate::args::{parse, parse_repeatable};
use crate::spool::{unix_to_rfc3339, valid_event_id, write_event_atomic};
use serde_json::json;
use std::path::{Path, PathBuf};

/// Cryptographically random bytes from the OS — zero crate dependencies:
/// /dev/urandom is the documented macOS/Linux entropy source and both are
/// the platforms personal setup targets.
fn os_random_hex(bytes: usize) -> Result<String, String> {
    use std::io::Read;
    let mut buf = vec![0u8; bytes];
    std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("open /dev/urandom: {e}"))?
        .read_exact(&mut buf)
        .map_err(|e| format!("read /dev/urandom: {e}"))?;
    Ok(buf.iter().map(|b| format!("{b:02x}")).collect())
}

fn fresh_key() -> Result<String, String> {
    // 24 bytes = 192 bits of entropy: non-predictable even if every other
    // key in the universe is known. Keys carry the gns_ prefix so scanners
    // and humans recognize bearer material on sight.
    Ok(format!("gns_{}", os_random_hex(24)?))
}

fn mask(key: &str) -> String {
    let tail = key.chars().rev().take(4).collect::<String>().chars().rev().collect::<String>();
    format!("gns_****{tail}")
}

#[cfg(unix)]
fn write_private(path: &Path, contents: &str) -> Result<(), String> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    // Bearer keys must be private from the first visible instant: create a
    // temp file with mode 0600 AT CREATION (chmod-after-write leaves a
    // umask-dependent window where key material is world-readable), then
    // atomically rename over the target — the destination never exists in
    // a permissive state, not even for a microsecond.
    let tmp = path.with_file_name(format!(
        ".{}.tmp-{}",
        path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "write".into()),
        std::process::id()
    ));
    let _ = std::fs::remove_file(&tmp); // clear a stale crash remnant
    {
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&tmp)
            .map_err(|e| format!("create {}: {e}", tmp.display()))?;
        if let Err(e) = f.write_all(contents.as_bytes()).and_then(|()| f.sync_all()) {
            let _ = std::fs::remove_file(&tmp);
            return Err(format!("write {}: {e}", tmp.display()));
        }
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename {}: {e}", tmp.display())
    })
}

#[cfg(not(unix))]
fn write_private(path: &Path, contents: &str) -> Result<(), String> {
    std::fs::write(path, contents).map_err(|e| format!("write {}: {e}", path.display()))
}

/// Single-quote shell escaping: agent.env is shell CODE, so interpolated
/// values are evaluatable attack/breakage surface. A path with spaces breaks
/// sourcing; metacharacters or command substitution in --dir/--bind would
/// execute when the file is sourced.
fn shq(v: &str) -> String {
    format!("'{}'", v.replace('\'', "'\\''"))
}

fn hostname() -> String {
    std::env::var("HOSTNAME").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "local-dev".to_string())
}

pub(crate) fn init_cmd(args: &[String]) -> i32 {
    let parsed = match parse_repeatable(args, &["force"], &["project"]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let known = ["dir", "project", "installation", "bind", "force"];
    for flag in parsed.map.keys() {
        if !known.contains(&flag.as_str()) {
            eprintln!("error: unknown flag --{flag} for init");
            return 2;
        }
    }
    let dir = parsed
        .get("dir")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
            PathBuf::from(home).join(".ganesh")
        });
    let projects = {
        let csv = parsed.csv("project");
        if csv.is_empty() { vec!["personal".to_string()] } else { csv }
    };
    let installation = parsed
        .get("installation")
        .map(str::to_string)
        .unwrap_or_else(hostname);
    let bind = parsed.get("bind").map(str::to_string).unwrap_or_else(|| "127.0.0.1:4315".into());
    let force = parsed.has("force");

    if let Err(e) = std::fs::create_dir_all(&dir) {
        eprintln!("error: create {}: {e}", dir.display());
        return 1;
    }
    // Harden the layout BEFORE any secret is written: the chmod failure
    // message claims we refuse to leave the layout permissive, so the
    // ordering must make that claim true — failing here means no key
    // material ever lands in a permissive directory. (Key files themselves
    // are atomically 0600 from creation regardless, but the memory layout
    // privacy invariant covers the directories too.)
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)) {
            eprintln!("error: chmod {}: {e} — refusing to write secrets into a permissive layout", dir.display());
            return 1;
        }
    }
    let policy_path = dir.join("policy.json");
    let env_path = dir.join("agent.env");
    let spool_dir = dir.join("spool");

    // Idempotent bootstrap: existing files are never clobbered without
    // --force. Regenerating policy keys for an already-configured
    // installation would silently invalidate every agent.env in the field.
    let policy_exists = policy_path.exists();
    let env_exists = env_path.exists();
    if policy_exists && env_exists && !force {
        println!("kept existing {} (use --force to regenerate)", policy_path.display());
        println!("kept existing {} (use --force to regenerate)", env_path.display());
        print_next_steps(&dir, &bind, &policy_path, &env_path);
        return 0;
    }
    // Half-state fails closed: exactly one file present means any fresh
    // keypair would desynchronize policy and env — the agent key in a new
    // agent.env would be unauthorized under the kept policy, a working-
    // looking but broken credential pair. Repair is an explicit operator
    // decision (--force regenerates both atomically).
    if policy_exists != env_exists && !force {
        let (present, missing) = if policy_exists {
            (policy_path.display().to_string(), env_path.display().to_string())
        } else {
            (env_path.display().to_string(), policy_path.display().to_string())
        };
        eprintln!("error: half-configured installation: {present} exists but {missing} is missing");
        eprintln!("refusing to generate desynchronized credentials — restore the missing file, remove both, or re-run with --force to regenerate the pair atomically");
        return 1;
    }

    let owner_key = match fresh_key() {
        Ok(k) => k,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let agent_key = match fresh_key() {
        Ok(k) => k,
        Err(e) => {
            eprintln!("error: {e}");
            return 1;
        }
    };
    let policy = json!({
        "keys": {
            owner_key.clone(): {
                "installation": format!("{installation}-owner"),
                "projects": projects,
                "owner": true,
                "publish_targets": [],
            },
            agent_key.clone(): {
                "installation": installation,
                "projects": projects,
                "owner": false,
                "publish_targets": [],
            }
        }
    });
    // Paired-write with rollback: policy and env are one logical credential
    // pair, so a failure between the two writes must restore the prior pair —
    // otherwise the crash leaves exactly the desynchronized half-state the
    // guard above refuses to create. True atomicity across two files needs
    // a transaction the filesystem does not offer; backup/restore is the
    // honest approximation.
    let policy_backup = std::fs::read_to_string(&policy_path).ok();
    let env_backup = std::fs::read_to_string(&env_path).ok();
    if !policy_path.exists() || force {
        if let Err(e) = write_private(&policy_path, &serde_json::to_string_pretty(&policy).unwrap()) {
            eprintln!("error: {e}");
            return 1;
        }
    }
    let env = format!(
        "# Ganesh agent credentials — source this file in the agent shell.\nexport GANESH_REST_URL={}\nexport GANESH_API_KEY={}\nexport GANESH_SPOOL_DIR={}\n",
        shq(&format!("http://{bind}")),
        shq(&agent_key),
        shq(&spool_dir.display().to_string())
    );
    if !env_path.exists() || force {
        if let Err(e) = write_private(&env_path, &env) {
            eprintln!("error: {e}");
            // Roll back policy to the pre-write state so the pair stays
            // synchronized even in failure.
            match &policy_backup {
                Some(orig) => {
                    let _ = write_private(&policy_path, orig);
                }
                None => {
                    let _ = std::fs::remove_file(&policy_path);
                }
            }
            if let Some(orig) = &env_backup {
                let _ = write_private(&env_path, orig);
            }
            eprintln!("rolled back to the prior credential pair — no desynchronized state left behind");
            return 1;
        }
    }
    if let Err(e) = std::fs::create_dir_all(&spool_dir) {
        eprintln!("error: create spool dir: {e}");
        return 1;
    }
    // The memory layout is private: keys at 0600 mean little if the memory
    // contents themselves are world-readable through the default umask.
    // Fail-closed, same standard as the spool write path: a privacy
    // invariant that is merely best-effort is not an invariant.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Err(e) = std::fs::set_permissions(&spool_dir, std::fs::Permissions::from_mode(0o700)) {
            eprintln!("error: chmod {}: {e} — refusing to leave the private memory layout permissive", spool_dir.display());
            return 1;
        }
    }
    // Security invariant: raw bearer keys never reach stdout — the masked
    // form is enough to distinguish keys in operator notes, and the full
    // secrets live only in 0600-protected files.
    println!("owner key:  {}", mask(&owner_key));
    println!("agent key:  {}", mask(&agent_key));
    println!("full keys live only in 0600-protected {} and {}", policy_path.display(), env_path.display());
    print_next_steps(&dir, &bind, &policy_path, &env_path);
    0
}

fn print_next_steps(dir: &Path, bind: &str, policy_path: &Path, env_path: &Path) {
    println!("\nnext steps:");
    println!("  1. place the certified models: embedder-model/ reranker-model/ qa-verifier-model/ (see docs/personal-setup.md)");
    println!("  2. start the server:");
    println!("       ganesh-server --db {}/ganesh.db --policy {} --bind {}", dir.display(), policy_path.display(), bind);
    println!("  3. in the agent shell:  . {}", env_path.display());
    println!("  4. verify:              curl -s http://{}/v1/health", bind);
    println!("  5. owner UI:            http://{}/ui (enter the owner key from policy.json)", bind);
}

pub(crate) fn hook_cmd(args: &[String]) -> i32 {
    let Some(sub) = args.first().map(String::as_str) else {
        eprintln!("usage: ganesh-capture hook git-commit --project <p> [--spool <dir>]");
        return 2;
    };
    match sub {
        "git-commit" => hook_git_commit(&args[1..]),
        other => {
            eprintln!("unknown hook: {other}");
            2
        }
    }
}

fn hook_git_commit(args: &[String]) -> i32 {
    let parsed = match parse(args, &[]) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let known = ["project", "spool"];
    for flag in parsed.map.keys() {
        if !known.contains(&flag.as_str()) {
            eprintln!("error: unknown flag --{flag} for hook git-commit");
            return 2;
        }
    }
    let project = match parsed.need("project") {
        Ok(p) => p,
        Err(e) => {
            eprintln!("error: {e}");
            return 2;
        }
    };
    let spool = match parsed.get("spool").map(PathBuf::from).or_else(|| std::env::var("GANESH_SPOOL_DIR").ok().map(PathBuf::from)) {
        Some(s) => s,
        None => {
            eprintln!("error: --spool or GANESH_SPOOL_DIR is required");
            return 2;
        }
    };
    // Commit identity and metadata only: hash, subject, author date, and the
    // shortstat summary. Diff CONTENTS are never read — diffs are where
    // secrets live, and a capture hook must not become a leak path.
    let log = std::process::Command::new("git")
        .args(["log", "-1", "--format=%H%x00%h%x00%s%x00%at"])
        .output();
    let log = match log {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => {
            eprintln!("error: git log failed — not inside a git repository with commits?");
            return 1;
        }
    };
    let parts: Vec<&str> = log.split('\0').collect();
    if parts.len() < 4 {
        eprintln!("error: could not parse git log output");
        return 1;
    }
    let (full_sha, short_sha, subject, author_unix) = (parts[0], parts[1], parts[2], parts[3]);
    // Server contract: occurred_at must be strict RFC3339 UTC or YYYY-MM-DD.
    // git's %aI would emit the author's local offset (+07:00), which the
    // service rejects — so the hook converts the unix author timestamp.
    let author_date = author_unix
        .parse::<u64>()
        .map(unix_to_rfc3339)
        .unwrap_or_else(|_| crate::spool::now_iso());
    let stats = std::process::Command::new("git")
        .args(["show", "--format=", "--shortstat", full_sha])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let files = std::process::Command::new("git")
        .args(["show", "--format=", "--name-status", full_sha])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    // Identity must be unique across projects AND repositories: the bare
    // short-sha form silently dropped the second project capturing the same
    // commit (and forks share commit hashes wholesale). The full hash keeps
    // collisions cryptographically negligible within a project; the project
    // prefix keeps cross-project captures independent.
    // Project names are NOT constrained to the event-id alphabet anywhere
    // in the policy or init flow — a project like "client work" is
    // legitimate. Interpolating it raw would make every hook capture fail
    // on id validation. Backward-compatible encoding: names already inside
    // the alphabet stay raw (preserving idempotency for existing spools);
    // anything else is replaced by a deterministic digest of the project.
    let project_component = if !project.is_empty()
        && project.len() <= 100
        && !project.starts_with('.')
        && !project.contains("..")
        && project.chars().all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
    {
        project.to_string()
    } else {
        let digest = crate::sha256::sha256_hex(project.as_bytes());
        format!("proj-{}", &digest[..16])
    };
    let event_id = format!("git-{project_component}-{full_sha}");
    if !valid_event_id(&event_id) {
        eprintln!("error: derived event id {event_id:?} is invalid");
        return 1;
    }
    let doc = json!({
        "event_id": event_id,
        "kind": "evidence",
        "payload": {
            "project": project,
            "article_id": format!("gitlog-{project}"),
            "title": format!("commit {short_sha}: {}", subject.chars().take(80).collect::<String>()),
            "occurred_at": author_date,
            "source_type": "git",
            "text": format!("git commit {full_sha}\nsubject: {subject}\n{stats}\nfiles:\n{files}"),
        },
        "state": "captured_locally",
        "captured_at": crate::spool::now_iso(),
        "attempts": 0,
    });
    // Idempotency keys on the canonical payload, never mere file existence:
    // a same-named event with DIFFERENT content is a conflict the operator
    // must see, not a silent skip.
    let existed = crate::spool::events_dir(&spool).join(format!("{event_id}.json")).exists();
    if let Err(e) = write_event_atomic(&spool, &event_id, &doc) {
        eprintln!("error: capture not durable: {e}");
        return 1;
    }
    if existed {
        println!("already_captured {event_id}");
    } else {
        println!("captured_locally {event_id}");
    }
    0
}
