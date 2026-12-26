//! Thin memory-verb client subcommands (M4-D): `recall`, `timeline` and
//! `diff` are pure HTTP forwards to the REST service — zero retrieval or
//! truth logic lives here. Exact REST JSON prints on stdout for HTTP 200;
//! non-200 and transport failures are exit 1; malformed invocation is exit 2.

use serde_json::{json, Value};

use crate::args::{self, Args};

fn base_url(parsed: &Args) -> String {
    parsed
        .get("url")
        .map(str::to_string)
        .or_else(|| mem_brand::env_var("REST_URL").ok())
        .unwrap_or_else(|| "http://127.0.0.1:4315".into())
}

fn fail(code: i32, msg: &str) -> i32 {
    eprintln!("error: {msg}");
    code
}

/// POST one JSON body and stream the exact wire bytes to stdout on HTTP 200.
/// The body is never re-serialized from a parsed response: what the service
/// said is what the caller sees, byte for byte.
fn post_and_print(url: &str, path: &str, body: Value) -> i32 {
    let mut req = ureq::post(&format!("{url}{path}"));
    if let Ok(key) = mem_brand::env_var("API_KEY") {
        if !key.is_empty() {
            req = req.set(mem_brand::AUTH_HEADER, &key);
        }
    }
    match req.send_json(body) {
        Ok(resp) => match resp.into_string() {
            Ok(raw) => {
                println!("{raw}");
                0
            }
            Err(e) => fail(1, &format!("response decode failed: {e}")),
        },
        Err(ureq::Error::Status(code, resp)) => {
            let detail = resp.into_string().unwrap_or_default();
            fail(1, &format!("http {code}: {detail}"))
        }
        Err(e) => fail(1, &format!("transport: {e}")),
    }
}

fn put_str(body: &mut Value, field: &str, parsed: &Args, flag: &str) {
    if let Some(v) = parsed.get(flag) {
        body[field] = json!(v);
    }
}

fn put_usize(body: &mut Value, field: &str, parsed: &Args, flag: &str) -> Result<(), String> {
    if let Some(v) = parsed.get(flag) {
        let n: usize = v.parse().map_err(|_| format!("--{flag} must be a non-negative integer, got {v:?}"))?;
        body[field] = json!(n);
    }
    Ok(())
}

pub(crate) fn recall_cmd(args: &[String]) -> i32 {
    let parsed = match args::parse(args, &["no-profile", "aggregations", "trace", "abstained"]) {
        Ok(p) => p,
        Err(e) => return fail(2, &e),
    };
    for key in parsed.map.keys() {
        if !["query", "as-of", "scope", "top-k", "adaptive", "max-tier", "no-profile", "aggregations", "trace", "abstained", "url"].contains(&key.as_str()) {
            return fail(2, &format!("unknown flag: --{key}"));
        }
    }
    let query = match parsed.need("query") {
        Ok(q) => q,
        Err(e) => return fail(2, &e),
    };
    let mut body = json!({ "query": query });
    put_str(&mut body, "as_of", &parsed, "as-of");
    put_str(&mut body, "scope", &parsed, "scope");
    put_str(&mut body, "max_tier", &parsed, "max-tier");
    if let Err(e) = put_usize(&mut body, "top_k", &parsed, "top-k") {
        return fail(2, &e);
    }
    if let Some(v) = parsed.get("adaptive") {
        match v {
            "true" => body["adaptive"] = json!(true),
            "false" => body["adaptive"] = json!(false),
            other => return fail(2, &format!("--adaptive must be true or false, got {other:?}")),
        }
    }
    if parsed.has("no-profile") {
        body["include_profile"] = json!(false);
    }
    if parsed.has("aggregations") {
        body["include_aggregations"] = json!(true);
    }
    if parsed.has("trace") {
        body["include_execution_trace"] = json!(true);
    }
    if parsed.has("abstained") {
        body["include_abstained_passages"] = json!(true);
    }
    post_and_print(&base_url(&parsed), "/v1/memory/recall", body)
}

pub(crate) fn timeline_cmd(args: &[String]) -> i32 {
    let parsed = match args::parse(args, &[]) {
        Ok(p) => p,
        Err(e) => return fail(2, &e),
    };
    for key in parsed.map.keys() {
        if !["subject", "predicate", "scope", "from", "to", "as-of", "limit", "url"].contains(&key.as_str()) {
            return fail(2, &format!("unknown flag: --{key}"));
        }
    }
    let subject = match parsed.need("subject") {
        Ok(s) => s,
        Err(e) => return fail(2, &e),
    };
    let mut body = json!({ "subject": subject });
    put_str(&mut body, "predicate", &parsed, "predicate");
    put_str(&mut body, "scope", &parsed, "scope");
    put_str(&mut body, "from", &parsed, "from");
    put_str(&mut body, "to", &parsed, "to");
    put_str(&mut body, "as_of", &parsed, "as-of");
    if let Err(e) = put_usize(&mut body, "limit", &parsed, "limit") {
        return fail(2, &e);
    }
    post_and_print(&base_url(&parsed), "/v1/memory/timeline", body)
}

pub(crate) fn diff_cmd(args: &[String]) -> i32 {
    let parsed = match args::parse(args, &[]) {
        Ok(p) => p,
        Err(e) => return fail(2, &e),
    };
    for key in parsed.map.keys() {
        if !["since", "until", "subject", "predicate", "scope", "limit", "url"].contains(&key.as_str()) {
            return fail(2, &format!("unknown flag: --{key}"));
        }
    }
    let since = match parsed.need("since") {
        Ok(s) => s,
        Err(e) => return fail(2, &e),
    };
    let mut body = json!({ "since": since });
    put_str(&mut body, "until", &parsed, "until");
    put_str(&mut body, "subject", &parsed, "subject");
    put_str(&mut body, "predicate", &parsed, "predicate");
    put_str(&mut body, "scope", &parsed, "scope");
    if let Err(e) = put_usize(&mut body, "limit", &parsed, "limit") {
        return fail(2, &e);
    }
    post_and_print(&base_url(&parsed), "/v1/memory/diff", body)
}
