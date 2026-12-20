//! Shared Mode-2 benchmark machinery: pluggable reader and judge transports,
//! deterministic offline judging, write-time consolidation through the real
//! `mem-capture consolidate` binary, provider accounting and citation-safe
//! reader payload construction. Commands are whitespace-split and spawned
//! directly — never through a shell — and malformed structured output fails
//! closed instead of being scored as correct.

use crate::benchutil;
use serde_json::{json, Value};
use std::time::Duration;

#[derive(Debug, Default, Clone)]
pub(crate) struct Mode2Config {
    pub reader_cmd: String,
    pub reader_url: String,
    pub reader_model: String,
    pub reader_api_key_env: String,
    pub reader_reasoning_effort: String,
    pub judge_cmd: String,
    pub judge_url: String,
    pub judge_model: String,
    pub judge_api_key_env: String,
    pub judge_api: String,
    pub judge_reasoning_effort: String,
    pub judge_exact: bool,
    pub consolidate_cmd: String,
    pub consolidate_url: String,
    pub consolidate_model: String,
    pub consolidate_api_key_env: String,
    pub consolidate_profile: String,
    pub consolidate_reasoning_effort: String,
    pub consolidate_concurrency: String,
    pub profile_token_budget: Option<usize>,
    pub profile_packing: String,
    pub rpm_delay_ms: u64,
    pub strict_control: bool,
    pub full_context_control: bool,
    pub full_context_max_words: usize,
    pub session_header: String,
    pub eval_concurrency: String,
    pub resume_qa: bool,
    pub search_mode: String,
    pub max_tier: String,
}


/// Parse one Mode-2 flag at `args[i]`. Returns Ok(None) when the flag belongs
/// to the subcommand itself, Ok(Some(consumed)) for a recognized Mode-2 flag,
/// and Err for malformed or credential-unsafe forms. Keeping this in one
/// function is what prevents locomo and longmemeval from diverging.
pub(crate) fn parse_flag(cfg: &mut Mode2Config, args: &[String], i: usize) -> Result<Option<usize>, String> {
    let flag = args[i].as_str();
    let value = |name: &str| -> Result<String, String> {
        match args.get(i + 1) {
            Some(v) if !v.starts_with("--") => Ok(v.clone()),
            _ => Err(format!("{name} requires a value")),
        }
    };
    let string_flag = |slot: &mut String, name: &str| -> Result<usize, String> {
        let v = value(name)?;
        *slot = v;
        Ok(2)
    };
    match flag {
        "--reader-cmd" => return string_flag(&mut cfg.reader_cmd, flag).map(Some),
        "--reader-url" => return string_flag(&mut cfg.reader_url, flag).map(Some),
        "--reader-model" => return string_flag(&mut cfg.reader_model, flag).map(Some),
        "--reader-api-key-env" => return string_flag(&mut cfg.reader_api_key_env, flag).map(Some),
        "--reader-reasoning-effort" => return string_flag(&mut cfg.reader_reasoning_effort, flag).map(Some),
        "--judge-cmd" => return string_flag(&mut cfg.judge_cmd, flag).map(Some),
        "--judge-url" => return string_flag(&mut cfg.judge_url, flag).map(Some),
        "--judge-model" => return string_flag(&mut cfg.judge_model, flag).map(Some),
        "--judge-api-key-env" => return string_flag(&mut cfg.judge_api_key_env, flag).map(Some),
        "--judge-api" => return string_flag(&mut cfg.judge_api, flag).map(Some),
        "--judge-reasoning-effort" => return string_flag(&mut cfg.judge_reasoning_effort, flag).map(Some),
        "--judge-exact" => {
            cfg.judge_exact = true;
            return Ok(Some(1));
        }
        "--consolidate-cmd" => return string_flag(&mut cfg.consolidate_cmd, flag).map(Some),
        "--consolidate-url" => return string_flag(&mut cfg.consolidate_url, flag).map(Some),
        "--consolidate-model" => return string_flag(&mut cfg.consolidate_model, flag).map(Some),
        "--consolidate-api-key-env" => return string_flag(&mut cfg.consolidate_api_key_env, flag).map(Some),
        "--consolidate-profile" => return string_flag(&mut cfg.consolidate_profile, flag).map(Some),
        "--consolidator-reasoning-effort" | "--consolidate-reasoning-effort" => return string_flag(&mut cfg.consolidate_reasoning_effort, flag).map(Some),
        "--consolidator-concurrency" | "--consolidate-concurrency" => return string_flag(&mut cfg.consolidate_concurrency, flag).map(Some),
        "--profile-token-budget" => {
            let v = value(flag)?;
            cfg.profile_token_budget = Some(v.parse::<usize>().map_err(|_| "--profile-token-budget requires a numeric token count".to_string())?);
            return Ok(Some(2));
        }
        "--profile-packing" => return string_flag(&mut cfg.profile_packing, flag).map(Some),
        "--rpm-delay-ms" => {
            let v = value(flag)?;
            cfg.rpm_delay_ms = v.parse::<u64>().map_err(|_| "--rpm-delay-ms requires a numeric millisecond value".to_string())?;
            return Ok(Some(2));
        }
        "--strict-control" => {
            cfg.strict_control = true;
            return Ok(Some(1));
        }
        "--full-context-control" => {
            cfg.full_context_control = true;
            return Ok(Some(1));
        }
        "--full-context-max-words" => {
            let v = value(flag)?;
            cfg.full_context_max_words = v.parse::<usize>().map_err(|_| "--full-context-max-words requires a numeric word count".to_string())?;
            return Ok(Some(2));
        }
        "--session-header" => return string_flag(&mut cfg.session_header, flag).map(Some),
        "--eval-concurrency" => return string_flag(&mut cfg.eval_concurrency, flag).map(Some),
        "--resume-qa" => {
            cfg.resume_qa = true;
            return Ok(Some(1));
        }
        "--search-mode" => return string_flag(&mut cfg.search_mode, flag).map(Some),
        "--max-tier" => return string_flag(&mut cfg.max_tier, flag).map(Some),
        // Credential hygiene is a CLI contract, not documentation: keys must
        // come from the environment. Exact key-bearing argv flags are rejected
        // explicitly rather than falling through as merely "unknown".
        "--reader-api-key" | "--judge-api-key" | "--consolidate-api-key" => {
            return Err(format!("{flag} is forbidden: pass --*-api-key-env <ENV_VAR> instead; raw keys never belong in argv"));
        }
        _ => {}
    }
    for prefix in ["--reader-api-key-", "--judge-api-key-", "--consolidate-api-key-"] {
        if flag.starts_with(prefix) {
            return Err(format!("{flag} is forbidden: pass --*-api-key-env <ENV_VAR> instead"));
        }
    }
    Ok(None)
}

pub(crate) use crate::benchutil::{session_component, validate_header_name};

fn validate_env_name(name: &str, flag: &str) -> Result<(), String> {
    let mut chars = name.chars();
    let first_ok = chars.next().map(|c| c.is_ascii_alphabetic() || c == '_').unwrap_or(false);
    if !first_ok || !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
        return Err(format!("{flag} must name an environment variable ([A-Za-z_][A-Za-z0-9_]*), not a raw key or shell expression"));
    }
    Ok(())
}

pub(crate) fn validate_url(url: &str, flag: &str) -> Result<(), String> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        return Err(format!("{flag} must be an http:// or https:// OpenAI-compatible endpoint"));
    }
    let after_scheme = url.split("://").nth(1).unwrap_or("");
    let authority = after_scheme.split(['/', '?', '#']).next().unwrap_or("");
    if authority.contains('@') {
        return Err(format!("{flag} must not embed credentials in the URL userinfo"));
    }
    let lower = url.to_ascii_lowercase();
    if let Some((_, query)) = lower.split_once('?') {
        let decode = |x: &str| {
            let b = x.as_bytes();
            let mut out = Vec::new();
            let mut i = 0;
            while i < b.len() {
                if b[i] == b'%' && i + 2 < b.len() {
                    if let Ok(v) = u8::from_str_radix(&x[i + 1..i + 3], 16) { out.push(v); i += 3; continue; }
                }
                out.push(if b[i] == b'+' { b' ' } else { b[i] });
                i += 1;
            }
            String::from_utf8_lossy(&out).to_string()
        };
        for dangerous in ["api_key", "apikey", "key", "token", "access_token", "auth", "authorization", "secret", "password"] {
            if query.split('&').any(|part| decode(part.split('=').next().unwrap_or("")).to_ascii_lowercase() == dangerous) {
                return Err(format!("{flag} must not carry credentials in the query string; use --*-api-key-env"));
            }
        }
    }
    Ok(())
}

#[derive(Debug, Clone)]
pub(crate) enum Transport {
    Command(String),
    OpenAi { url: String, model: String, api_key_env: Option<String> },
}

#[derive(Debug, Clone)]
pub(crate) enum JudgeTransport {
    Exact,
    Command(String),
    OpenAi { url: String, model: String, api_key_env: Option<String> },
}

#[derive(Debug, Clone)]
pub(crate) struct Mode2Runtime {
    pub reader: Option<Transport>,
    pub reader_reasoning_effort: Option<String>,
    pub judge: Option<JudgeTransport>,
    pub judge_reasoning_effort: Option<String>,
    pub consolidator: Option<Transport>,
    pub consolidate_profile: String,
    pub consolidate_reasoning_effort: Option<String>,
    pub consolidate_concurrency: usize,
    pub profile_token_budget: usize,
    pub profile_packing: String,
    pub judge_api: String,
    pub rpm_delay_ms: u64,
    pub strict_control: bool,
    pub full_context_control: bool,
    pub full_context_max_words: usize,
    pub session_header: Option<String>,
    pub eval_concurrency: usize,
    pub resume_qa: bool,
    pub search_adaptive: bool,
    pub max_tier: Option<String>,
}

impl Default for Mode2Runtime {
    fn default() -> Self {
        Self {
            reader: None,
            reader_reasoning_effort: None,
            judge: None,
            judge_reasoning_effort: None,
            consolidator: None,
            consolidate_profile: "facts".to_string(),
            consolidate_reasoning_effort: None,
            consolidate_concurrency: 1,
            profile_token_budget: 600,
            profile_packing: "core".to_string(),
            judge_api: "openai".to_string(),
            rpm_delay_ms: 0,
            strict_control: false,
            full_context_control: false,
            full_context_max_words: 150000,
            session_header: None,
            eval_concurrency: 1,
            resume_qa: false,
            search_adaptive: false,
            max_tier: None,
        }
    }
}

fn one_transport(kind: &str, cmd: &str, url: &str, model: &str, key_env: &str) -> Result<Option<Transport>, String> {
    let has_cmd = !cmd.is_empty();
    let has_url = !url.is_empty();
    if has_cmd && has_url {
        return Err(format!("--{kind}-cmd and --{kind}-url are mutually exclusive"));
    }
    if has_cmd {
        if cmd.trim().is_empty() {
            return Err(format!("--{kind}-cmd must be non-empty"));
        }
        if !model.is_empty() || !key_env.is_empty() {
            return Err(format!("--{kind}-model/--{kind}-api-key-env require --{kind}-url"));
        }
        return Ok(Some(Transport::Command(cmd.to_string())));
    }
    if has_url {
        validate_url(url, &format!("--{kind}-url"))?;
        if model.is_empty() {
            return Err(format!("--{kind}-url requires --{kind}-model"));
        }
        if !key_env.is_empty() {
            validate_env_name(key_env, &format!("--{kind}-api-key-env"))?;
        }
        return Ok(Some(Transport::OpenAi {
            url: url.to_string(),
            model: model.to_string(),
            api_key_env: if key_env.is_empty() { None } else { Some(key_env.to_string()) },
        }));
    }
    if !model.is_empty() || !key_env.is_empty() {
        return Err(format!("--{kind}-model/--{kind}-api-key-env require --{kind}-url"));
    }
    Ok(None)
}

pub(crate) fn validate_config(cfg: &Mode2Config, cache_dir: &str) -> Result<Mode2Runtime, String> {
    let eval_concurrency = if cfg.eval_concurrency.is_empty() {
        1usize
    } else {
        let n = cfg.eval_concurrency.parse::<usize>().map_err(|_| "--eval-concurrency must be numeric".to_string())?;
        if !(1..=16).contains(&n) {
            return Err("--eval-concurrency must be in 1..=16".to_string());
        }
        n
    };
    if cfg.resume_qa && cache_dir.is_empty() {
        return Err("--resume-qa requires --cache-dir so checkpoints have a durable home".to_string());
    }
    let reader = one_transport("reader", &cfg.reader_cmd, &cfg.reader_url, &cfg.reader_model, &cfg.reader_api_key_env)?;
    let consolidator = one_transport(
        "consolidate",
        &cfg.consolidate_cmd,
        &cfg.consolidate_url,
        &cfg.consolidate_model,
        &cfg.consolidate_api_key_env,
    )?;

    let judge_cmd = !cfg.judge_cmd.is_empty();
    let judge_url = !cfg.judge_url.is_empty();
    let judge_kinds = judge_cmd as usize + judge_url as usize + cfg.judge_exact as usize;
    if judge_kinds > 1 {
        return Err("--judge-cmd, --judge-url and --judge-exact are mutually exclusive".to_string());
    }
    let judge = if cfg.judge_exact {
        if !cfg.judge_model.is_empty() || !cfg.judge_api_key_env.is_empty() {
            return Err("--judge-model/--judge-api-key-env require --judge-url".to_string());
        }
        Some(JudgeTransport::Exact)
    } else if judge_cmd {
        if !cfg.judge_model.is_empty() || !cfg.judge_api_key_env.is_empty() {
            return Err("--judge-model/--judge-api-key-env require --judge-url".to_string());
        }
        if cfg.judge_cmd.trim().is_empty() {
            return Err("--judge-cmd must be non-empty".to_string());
        }
        Some(JudgeTransport::Command(cfg.judge_cmd.clone()))
    } else if judge_url {
        validate_url(&cfg.judge_url, "--judge-url")?;
        if cfg.judge_model.is_empty() {
            return Err("--judge-url requires --judge-model".to_string());
        }
        if !cfg.judge_api_key_env.is_empty() {
            validate_env_name(&cfg.judge_api_key_env, "--judge-api-key-env")?;
        }
        Some(JudgeTransport::OpenAi {
            url: cfg.judge_url.clone(),
            model: cfg.judge_model.clone(),
            api_key_env: if cfg.judge_api_key_env.is_empty() { None } else { Some(cfg.judge_api_key_env.clone()) },
        })
    } else {
        None
    };
    if judge.is_none() && (!cfg.judge_model.is_empty() || !cfg.judge_api_key_env.is_empty()) {
        return Err("--judge-model/--judge-api-key-env require --judge-url".to_string());
    }

    // Fail closed on the exact unsafe shape called out in the benchmark
    // contract: a reader without an explicit judging decision silently turns
    // accuracy into vibes. --judge-exact is the explicit offline escape hatch.
    if reader.is_some() && judge.is_none() {
        return Err("a reader requires a judge: pass --judge-cmd, --judge-url/--judge-model, or explicitly --judge-exact".to_string());
    }
    if reader.is_none() && judge.is_some() {
        return Err("a judge without a reader is not a runnable Mode-2 configuration".to_string());
    }
    if !cfg.consolidate_reasoning_effort.is_empty() && !matches!(cfg.consolidate_reasoning_effort.as_str(), "low"|"medium"|"high"|"none") { return Err("--consolidator-reasoning-effort must be low, medium, high, or none".to_string()); }
    if !cfg.reader_reasoning_effort.is_empty() && !matches!(cfg.reader_reasoning_effort.as_str(), "low"|"medium"|"high"|"none") { return Err("--reader-reasoning-effort must be low, medium, high, or none".to_string()); }
    if !cfg.judge_reasoning_effort.is_empty() && !matches!(cfg.judge_reasoning_effort.as_str(), "low"|"medium"|"high"|"none") { return Err("--judge-reasoning-effort must be low, medium, high, or none".to_string()); }
    let consolidate_concurrency = if cfg.consolidate_concurrency.is_empty() { 1 } else { cfg.consolidate_concurrency.parse::<usize>().map_err(|_| "--consolidator-concurrency must be numeric".to_string())?.clamp(1, 8) };
    let judge_api = if cfg.judge_api.is_empty() { "openai".to_string() } else { cfg.judge_api.to_ascii_lowercase() };
    if !matches!(judge_api.as_str(), "openai" | "systemone") {
        return Err("--judge-api must be openai or systemone".to_string());
    }
    let session_header = if cfg.session_header.is_empty() {
        None
    } else {
        validate_header_name(&cfg.session_header, "--session-header")?;
        Some(cfg.session_header.clone())
    };
    let consolidate_profile = if cfg.consolidate_profile.is_empty() {
        "facts".to_string()
    } else {
        cfg.consolidate_profile.clone()
    };
    if !matches!(consolidate_profile.as_str(), "facts" | "coding") {
        return Err("--consolidate-profile must be facts or coding".to_string());
    }
    let profile_token_budget = cfg.profile_token_budget.unwrap_or(600);
    if profile_token_budget > 4096 {
        return Err("--profile-token-budget must be in 0..=4096".to_string());
    }
    let profile_packing = if cfg.profile_packing.is_empty() {
        "core".to_string()
    } else {
        cfg.profile_packing.clone()
    };
    if !matches!(profile_packing.as_str(), "core" | "legacy") {
        return Err("--profile-packing must be core or legacy".to_string());
    }
    let search_mode = if cfg.search_mode.is_empty() {
        "legacy".to_string()
    } else {
        cfg.search_mode.clone()
    };
    if !matches!(search_mode.as_str(), "legacy" | "adaptive") {
        return Err("--search-mode must be legacy or adaptive".to_string());
    }
    let search_adaptive = search_mode == "adaptive";
    let max_tier = if cfg.max_tier.is_empty() {
        None
    } else {
        let t = cfg.max_tier.to_ascii_uppercase();
        if !matches!(t.as_str(), "L0" | "L1" | "L2" | "L3" | "L4") {
            return Err("--max-tier must be L0, L1, L2, L3 or L4".to_string());
        }
        Some(t)
    };
    if max_tier.is_some() && !search_adaptive {
        return Err("--max-tier requires --search-mode adaptive".to_string());
    }
    Ok(Mode2Runtime {
        reader,
        reader_reasoning_effort: if cfg.reader_reasoning_effort.is_empty() { None } else { Some(cfg.reader_reasoning_effort.clone()) },
        judge,
        judge_reasoning_effort: if cfg.judge_reasoning_effort.is_empty() { None } else { Some(cfg.judge_reasoning_effort.clone()) },
        consolidator,
        consolidate_profile,
        consolidate_reasoning_effort: if cfg.consolidate_reasoning_effort.is_empty() { None } else { Some(cfg.consolidate_reasoning_effort.clone()) },
        consolidate_concurrency,
        profile_token_budget,
        profile_packing,
        judge_api,
        rpm_delay_ms: cfg.rpm_delay_ms,
        strict_control: cfg.strict_control,
        full_context_control: cfg.full_context_control,
        full_context_max_words: if cfg.full_context_max_words == 0 { 150000 } else { cfg.full_context_max_words },
        session_header,
        eval_concurrency,
        resume_qa: cfg.resume_qa,
        search_adaptive,
        max_tier,
    })
}

pub(crate) fn runtime_json(runtime: &Mode2Runtime) -> Value {
    let transport = |t: &Transport| match t {
        Transport::Command(cmd) => json!({"kind": "command", "cmd": cmd}),
        Transport::OpenAi { url, model, api_key_env } => json!({
            "kind": "openai-compatible",
            "url": url,
            "model": model,
            "api_key_env": api_key_env,
        }),
    };
    json!({
        "reader": runtime.reader.as_ref().map(transport),
        "judge": runtime.judge.as_ref().map(|j| match j {
            JudgeTransport::Exact => json!({"kind": "exact-deterministic", "provider_calls": 0}),
            JudgeTransport::Command(cmd) => json!({"kind": "command", "cmd": cmd}),
            JudgeTransport::OpenAi { url, model, api_key_env } => json!({
                "kind": "openai-compatible",
                "url": url,
                "model": model,
                "api_key_env": api_key_env,
            }),
        }),
        "consolidator": runtime.consolidator.as_ref().map(transport),
        "consolidate_profile": runtime.consolidate_profile,
        "profile_token_budget": runtime.profile_token_budget,
        "profile_packing": runtime.profile_packing,
        "judge_api": runtime.judge_api,
        "reader_reasoning_effort": runtime.reader_reasoning_effort,
        "judge_reasoning_effort": runtime.judge_reasoning_effort,
        "consolidate_reasoning_effort": runtime.consolidate_reasoning_effort,
        "consolidate_concurrency": runtime.consolidate_concurrency,
        "rpm_delay_ms": runtime.rpm_delay_ms,
        "strict_control": runtime.strict_control,
        "full_context_control": runtime.full_context_control,
        "full_context_max_words": runtime.full_context_max_words,
        "session_header": runtime.session_header,
        "eval_concurrency": runtime.eval_concurrency,
        "qa_checkpoint_enabled": runtime.resume_qa,
        // M4-B retrieval mode is provenance: adaptive and legacy responses
        // are computed by different pipelines, so a checkpoint must never
        // survive a mode or cap change.
        "search_adaptive": runtime.search_adaptive,
        "max_tier": runtime.max_tier,
    })
}

#[derive(Debug, Default, Clone, Copy, serde::Serialize, serde::Deserialize)]
pub(crate) struct ComponentUsage {
    pub calls: u64,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
}

impl ComponentUsage {
    pub(crate) fn add_usage(&mut self, prompt: u64, completion: u64) {
        self.prompt_tokens += prompt;
        self.completion_tokens += completion;
    }
    pub(crate) fn merge(&mut self, other: &Self) {
        self.calls += other.calls;
        self.prompt_tokens += other.prompt_tokens;
        self.completion_tokens += other.completion_tokens;
    }
}

#[derive(Debug, Default, serde::Serialize, serde::Deserialize)]
pub(crate) struct ProviderAccounting {
    pub reused_identical_payload_outcomes: usize,
    pub reader: ComponentUsage,
    pub judge: ComponentUsage,
    pub consolidator: ComponentUsage,
    pub agent: ComponentUsage,
}

impl ProviderAccounting {
    pub(crate) fn merge(&mut self, other: &Self) {
        self.reused_identical_payload_outcomes += other.reused_identical_payload_outcomes;
        self.reader.merge(&other.reader);
        self.judge.merge(&other.judge);
        self.consolidator.merge(&other.consolidator);
        self.agent.merge(&other.agent);
    }
    pub fn benchmark_json(&self) -> Value {
        let reader = self.reader;
        let judge = self.judge;
        let cons = self.consolidator;
        let total_calls = reader.calls + judge.calls + cons.calls;
        let prompt = reader.prompt_tokens + judge.prompt_tokens + cons.prompt_tokens;
        let completion = reader.completion_tokens + judge.completion_tokens + cons.completion_tokens;
        let one = |u: ComponentUsage| json!({"calls": u.calls, "prompt_tokens": u.prompt_tokens, "completion_tokens": u.completion_tokens});
        json!({
            "provider_calls": {
                "total": total_calls,
                "reused_identical_payload_outcomes": self.reused_identical_payload_outcomes,
                "reader_calls": reader.calls,
                "judge_calls": judge.calls,
                "consolidator_calls": cons.calls,
            },
            "token_usage": {
                "prompt_tokens": prompt,
                "completion_tokens": completion,
                "total_tokens": prompt + completion,
                "reader": one(reader),
                "judge": one(judge),
                "consolidator": one(cons),
            }
        })
    }
}

pub(crate) use crate::benchutil::run_command_json;

pub(crate) fn strip_code_fence(raw:&str)->String{let mut t=raw.trim();if let Some(x)=t.strip_prefix("```json"){t=x}else if let Some(x)=t.strip_prefix("```"){t=x};if let Some(x)=t.strip_suffix("```"){t=x}t.trim().to_string()}

fn usage_from_openai(v: &Value) -> (u64, u64) {
    (
        v.pointer("/usage/prompt_tokens").and_then(Value::as_u64).unwrap_or(0),
        v.pointer("/usage/completion_tokens").and_then(Value::as_u64).unwrap_or(0),
    )
}

pub(crate) fn openai_chat(url:&str,model:&str,key_env:Option<&str>,system:&str,user:&str,session:Option<(&str,&str)>)->Result<(String,u64,u64),String>{
 openai_chat_with_delay(url,model,key_env,system,user,0,session)
}

pub(crate) fn openai_chat_with_delay(url:&str,model:&str,key_env:Option<&str>,system:&str,user:&str,rpm_delay_ms:u64,session:Option<(&str,&str)>)->Result<(String,u64,u64),String>{
 openai_chat_with_delay_effort(url,model,key_env,system,user,rpm_delay_ms,session,None)
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn openai_chat_with_delay_effort(url:&str,model:&str,key_env:Option<&str>,system:&str,user:&str,rpm_delay_ms:u64,session:Option<(&str,&str)>,reasoning_effort:Option<&str>)->Result<(String,u64,u64),String>{
 // 180s: judge models with long chain-of-thought (glm-5.3 on full-transcript
 // control arms) can legitimately stream past two minutes; a shorter socket
 // timeout surfaces as a false transport failure.
 let agent=ureq::AgentBuilder::new().timeout(Duration::from_secs(180)).build();
 let mut key=None;
 if let Some(env_var)=key_env{let k=std::env::var(env_var).map_err(|_|format!("environment variable {env_var} is not set"))?;if k.is_empty(){return Err(format!("environment variable {env_var} is empty"))}key=Some(k)}
 let mut include_effort = reasoning_effort.is_some_and(|e| e != "none");
 let make_body = |include_effort: bool| {
   let mut body=json!({"model":model,"temperature":0,"messages":[{"role":"system","content":system},{"role":"user","content":user}]});
   if include_effort { body["reasoning_effort"] = json!(reasoning_effort.unwrap_or("low")); }
   body
 };
 let mut last=String::new();
 if rpm_delay_ms > 0 { std::thread::sleep(Duration::from_millis(rpm_delay_ms)); }
 // Four attempts with fixed backoff: body-read I/O timeouts and truncated or
 // non-JSON gateway responses are transient transport faults, so they retry
 // exactly like a 503 instead of surfacing as one-shot instrument errors.
 for attempt in 0..4{
  let mut req=agent.post(url).set("Content-Type","application/json").set("User-Agent","mem-bench/0.1");
  if let Some((header,session_id))=session{req=req.set(header,session_id)}
  if let Some(k)=&key{req=req.set("Authorization",&format!("Bearer {k}"))}
  let result=req.send_json(make_body(include_effort));
  if let Err(ureq::Error::Status(400, resp)) = result {
   if include_effort {
    let _ = resp.into_string();
    include_effort=false;
    last="endpoint rejected reasoning_effort; retrying without it".to_string();
    continue;
   }
   return Err("openai-compatible call: HTTP 400".to_string());
  }
  let retry_after_ms = match &result {
    Err(ureq::Error::Status(_, resp)) => resp.header("Retry-After").and_then(|v| v.parse::<u64>().ok()).map(|x| x.saturating_mul(1000)),
    _ => None,
  };
  let transport_retryable=matches!(&result,Err(ureq::Error::Status(c,_)) if matches!(c,429|500|502|503|504)) || matches!(&result,Err(e) if !matches!(e,ureq::Error::Status(_,_)));
  if transport_retryable{last=format!("openai-compatible call: {}",result.err().unwrap());}
  else{
   let resp=result.map_err(|e|format!("openai-compatible call: {e}"))?;
   match read_json_body(resp) {
    Err(read_err) => { last = format!("openai-compatible response body: {read_err}"); }
    Ok(v) => {
     let usage=usage_from_openai(&v);
     if let Some(content)=v["choices"][0]["message"]["content"].as_str(){return Ok((content.to_string(),usage.0,usage.1))}
     let finish=v["choices"][0]["finish_reason"].as_str().unwrap_or("missing");
     let preview:String=v.to_string().chars().take(200).collect::<String>();
     last=format!("response missing choices[0].message.content after attempt {}; finish_reason={finish}; response={preview}",attempt+1);
    }
   }
  }
  if attempt<3{
   std::thread::sleep(Duration::from_millis(retry_after_ms.unwrap_or([1000,3000,6000][attempt.min(2)])))
  }
 }
 Err(last)
}

/// Reads the response body to completion BEFORE parsing: a truncated or
/// non-JSON gateway body is a transient transport fault and must surface as a
/// retryable error string, never as an immediate terminal failure.
fn read_json_body(resp: ureq::Response) -> Result<Value, String> {
    let body = resp.into_string().map_err(|e| format!("body read failed: {e}"))?;
    serde_json::from_str::<Value>(&body).map_err(|e| {
        let preview: String = body.chars().take(200).collect();
        format!("body is not valid JSON: {e}; body_prefix={preview}")
    })
}

fn invoke_transport(transport: &Transport, system: &str, stdin_payload: &Value, usage: &mut ComponentUsage, rpm_delay_ms: u64, session: Option<(&str,&str)>, reasoning_effort: Option<&str>) -> Result<String, String> {
    match transport {
        Transport::Command(cmd) => {
            usage.calls += 1;
            run_command_json(cmd, stdin_payload)
        }
        Transport::OpenAi { url, model, api_key_env } => {
            usage.calls += 1;
            let user = serde_json::to_string_pretty(stdin_payload).unwrap_or_else(|_| stdin_payload.to_string());
            let (content, prompt, completion) = openai_chat_with_delay_effort(url, model, api_key_env.as_deref(), system, &user, rpm_delay_ms, session, reasoning_effort)?;
            usage.add_usage(prompt, completion);
            Ok(content)
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ReaderOutcome {
    pub answer: String,
    pub abstained: bool,
    pub error: Option<String>,
}

pub(crate) fn abstention_text(s: &str) -> bool {
    let n = benchutil::norm_text(s);
    n == "insufficient_context"
        || n.contains("insufficient context")
        || n.contains("not mentioned")
        || n.contains("no information available")
        || n.contains("not enough information")
        || n.contains("don't have enough information")
        || n.contains("do not have enough information")
        || n.contains("don't know")
        || n.contains("do not know")
        || n.contains("cannot determine")
        || n.contains("can't determine")
        || n.contains("unanswerable")
        || n.contains("cannot answer")
        || n.contains("can't answer")
        || n.contains("there is no information")
        || n.contains("no information about")
        || n.contains("no project rule")
        || n.contains("no memory or instructions")
        || n.contains("do not have access to any memory")
}

fn parse_reader_output(raw: &str) -> Result<ReaderOutcome, String> {
    let stripped=strip_code_fence(raw);
    let trimmed = stripped.as_str();
    if trimmed.is_empty() {
        return Err("reader emitted empty stdout".to_string());
    }
    if trimmed.starts_with('{') {
        let v: Value = serde_json::from_str(trimmed).map_err(|e| format!("reader emitted malformed JSON: {e}"))?;
        let answer = v["answer"].as_str().ok_or("reader JSON missing string field \"answer\"")?.to_string();
        let abstained = v["abstained"].as_bool().unwrap_or_else(|| abstention_text(&answer));
        return Ok(ReaderOutcome { answer, abstained, error: None });
    }
    // Plain-text fallback is part of the command transport contract. URL
    // readers use the same parse because compatible endpoints often return
    // concise prose rather than a JSON envelope.
    Ok(ReaderOutcome { answer: trimmed.to_string(), abstained: abstention_text(trimmed), error: None })
}

const READER_SYSTEM: &str = "You are the reader in a source-cited memory benchmark. Answer in 1-2 concise sentences using ONLY the retrieved passages, facts, entity_profiles and brief supplied in the JSON input. The facts array is an auxiliary structured summary, not an exhaustive list: never abstain merely because a supported detail appears in passages rather than facts. When facts_status is conflicting_evidence, inspect the passages carefully. When full_context is present, this is the explicit no-retrieval control arm: use that transcript directly. Never use outside knowledge. Evaluate supplied passages and brief even when retrieval_status is \"soft_evidence\" or \"insufficient_context\"; respond exactly INSUFFICIENT_CONTEXT only when passages is empty or they truly lack enough evidence. Genuine entity-swaps, contradictions, false premises, unmentioned people/events, or missing qualifiers MUST begin exactly with INSUFFICIENT_CONTEXT when the specific asked entity, event, or qualifier is unsupported, even if a related entity or event appears. Do not treat natural conversational synonyms as entity-swaps when they unambiguously refer to the same person and event (for example, a fashion internship described as a design internship), and resolve relative time expressions directly from the turn date (such as a celebration \"last night\"). Never relax person/subject attribution (if Person A said or experienced something, never attribute it to Person B), never upgrade a general positive comment into an unstated superlative ('favorite', 'best', 'first'), and never substitute a different academic degree, program, or qualifier (e.g., graduate thesis vs. undergraduate course project) — those MUST begin exactly with INSUFFICIENT_CONTEXT. For explicit likelihood, preference, or trait-inference questions (including 'Would X be considered...', 'Would X likely enjoy...', 'Would X likely...', and 'What ... might X...'), do NOT emit INSUFFICIENT_CONTEXT when cited passages or entity_profiles provide directional evidence, even if the inferred item is not named literally; make a concise grounded deduction from the person's cited preferences, habits, or traits. If evidence has no directional bearing, or a specific factual entity, event, or qualifier is unsupported, still answer INSUFFICIENT_CONTEXT. You may make straightforward grounded deductions from explicit cited facts, preferences and traits, but never invent unmentioned personal events. The entity_profiles field deterministically aggregates cited facts across all sessions for the asked entity; for list/count/comparison/preference answers, check both entity_profiles and passages for completeness. Treat entity_profiles strictly as a cross-session supplement to passages: never ignore concrete quotes, counts, or photo descriptions in passages, and never abstain when passages support the answer even if entity_profiles omits that detail. Resolve relative dates and elapsed durations using turn timestamps/occurred_at. When dated passages or facts show a state, count, or preference changing over time, treat the later-dated record as the current updated answer unless the question asks for a cumulative total or an earlier date. Facts are bi-temporal: valid_from is when the event or state occurred, while asserted_at is when the speaker stated or recalled it; for conflicting or updated recollections of the same count/state, a later asserted_at supersedes an earlier asserted_at even when valid_from refers to an earlier backdated event. For numeric total/count questions across multiple items, compute and state the final summed total in digits as well as the dated items. For counting/list questions, briefly enumerate distinct dated occurrences before the final count or list.";

pub(crate) fn reader_payload(question: &str, as_of: &str, response: &Value, brief: &Value) -> Value {
    let mut passages = response["passages"]
        .as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|p| json!({
            "rank": p["rank"].as_u64().unwrap_or(0),
            "revision": p["revision"].as_str().unwrap_or(""),
            "section": p["section"].as_str().unwrap_or(""),
            "occurred_at": p["occurred_at"].as_str().unwrap_or(""),
            "citation": p["citation"].as_str().unwrap_or(""),
            "text": p["text"].as_str().unwrap_or(""),
        }))
        .collect::<Vec<_>>();
    passages.sort_by(|a, b| {
        a["occurred_at"].as_str().unwrap_or("").cmp(b["occurred_at"].as_str().unwrap_or(""))
            .then(a["rank"].as_u64().unwrap_or(0).cmp(&b["rank"].as_u64().unwrap_or(0)))
    });
    let raw_status = response["status"].as_str().unwrap_or("error");
    let soft = raw_status == "insufficient_context" && !passages.is_empty();
    let retrieval_status = if soft { "soft_evidence" } else { raw_status };
    let confidence = if soft { "soft_evidence" } else { response["confidence"].as_str().unwrap_or("") };
    let mut out = json!({
        "question": question,
        "as_of": as_of,
        "retrieval_status": retrieval_status,
        "confidence": confidence,
        "passages": passages,
        "brief": brief,
    });
    if passages.is_empty() {
        out["abstention_reasons"] = response["abstention_reasons"].as_array().cloned().unwrap_or_default().into();
    }
    out
}

pub(crate) fn reader_payload_with_facts(question: &str, as_of: &str, response: &Value, brief: &Value, facts_response: Option<&Value>, compacted_profiles: Option<(&[Value], &Value)>) -> Value {
    let mut payload = reader_payload(question, as_of, response, brief);
    if let Some(fr) = facts_response {
        let mut facts = fr["facts"].as_array().cloned().unwrap_or_default().iter().map(|f| json!({
            "subject": f["subject"].as_str().unwrap_or(""),
            "predicate": f["predicate"].as_str().unwrap_or(""),
            "object": f["object"].as_str().unwrap_or(""),
            "valid_from": f["valid_from"].as_str().unwrap_or(""),
            "asserted_at": f["asserted_at"].as_str().unwrap_or(""),
            "valid_until": f["valid_until"].as_str().unwrap_or(""),
            "tags": f["tags"].as_array().cloned().unwrap_or_default(),
            "status": f["status"].as_str().unwrap_or(""),
            "citations": f["citations"].as_array().cloned().unwrap_or_default(),
        })).collect::<Vec<_>>();
        facts.sort_by(|a, b| {
            a["valid_from"].as_str().unwrap_or("").cmp(b["valid_from"].as_str().unwrap_or(""))
                .then(a["subject"].as_str().unwrap_or("").cmp(b["subject"].as_str().unwrap_or("")))
        });
        payload["facts"] = json!(facts);
        let passages_nonempty = payload["passages"].as_array().is_some_and(|p| !p.is_empty());
        let facts_status = fr["status"].as_str().unwrap_or("");
        if !(passages_nonempty && facts_status == "insufficient_context") {
            payload["facts_status"] = fr["status"].clone();
        }
    }
    if let Some((compacted, status)) = compacted_profiles {
        if !compacted.is_empty() {
            payload["entity_profiles"] = json!(compacted);
            payload["entity_profiles_status"] = status.clone();
        }
    }
    payload
}

pub(crate) fn full_context_payload(question: &str, as_of: &str, transcript: &str, truncated: bool) -> Value {
    json!({
        "question": question,
        "as_of": as_of,
        "retrieval_status": "full_context_control",
        "confidence": "control",
        "passages": [],
        "abstention_reasons": [],
        "brief": Value::Null,
        "full_context": transcript,
        "full_context_truncated": truncated,
    })
}

pub(crate) fn invoke_reader(runtime: &Mode2Runtime, payload: &Value, acct: &mut ProviderAccounting, session_id: Option<&str>) -> ReaderOutcome {
    let Some(transport) = &runtime.reader else {
        return ReaderOutcome { answer: String::new(), abstained: false, error: None };
    };
    let session = runtime.session_header.as_deref().zip(session_id);
    match invoke_transport(transport, READER_SYSTEM, payload, &mut acct.reader, runtime.rpm_delay_ms, session, runtime.reader_reasoning_effort.as_deref()) {
        Ok(raw) => match parse_reader_output(&raw) {
            Ok(o) => o,
            Err(e) => ReaderOutcome { answer: String::new(), abstained: false, error: Some(e) },
        },
        Err(e) => ReaderOutcome { answer: String::new(), abstained: false, error: Some(e) },
    }
}

#[derive(Debug, Clone)]
pub(crate) struct JudgeOutcome {
    pub correct: bool,
    pub verdict: String,
    pub reason: String,
    pub error: Option<String>,
}

fn normalize_answer(s: &str) -> String {
    let mut out = String::new();
    let mut last_space = true;
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    out.trim().to_string()
}

pub(crate) fn exact_judge(question: &str, gold: &str, prediction: &str, adversarial: bool) -> JudgeOutcome {
    let _ = question;
    if adversarial {
        let ok = abstention_text(prediction);
        return JudgeOutcome {
            correct: ok,
            verdict: if ok { "CORRECT" } else { "WRONG" }.to_string(),
            reason: if ok { "prediction abstains for an unanswerable/adversarial question".into() } else { "adversarial question received a non-abstention answer".into() },
            error: None,
        };
    }
    let mut gold_norm = normalize_answer(gold.split(';').next().unwrap_or(gold));
    if gold_norm.is_empty() {
        gold_norm = normalize_answer(gold);
    }
    let pred_norm = normalize_answer(prediction);
    let contained = !gold_norm.is_empty() && pred_norm.contains(&gold_norm);
    // Exact matching is only a smoke scorer, but it must not count an explicit
    // negation of the gold span as a hit. Keep the guard deliberately narrow:
    // only negation tokens immediately preceding the contained gold text flip
    // the verdict, avoiding broad semantic claims this scorer cannot support.
    let negated = contained && pred_norm.find(&gold_norm).is_some_and(|pos| {
        let before = pred_norm[..pos].trim_end();
        ["not", "never", "no longer", "did not", "does not", "do not", "is not", "was not"].iter().any(|n| before.ends_with(n))
    });
    let ok = contained && !negated;
    JudgeOutcome {
        correct: ok,
        verdict: if ok { "CORRECT" } else { "WRONG" }.to_string(),
        reason: if ok { "normalized gold answer is contained in prediction".into() } else { "normalized gold answer is not contained in prediction".into() },
        error: None,
    }
}

/// Published judge prompts. Numeric categories use the LoCoMo/Mem0-style
/// binary equivalence judge; LongMemEval question types use the official Wu
/// et al. prompts verbatim in substance, including abstention handling.
pub(crate) fn judge_prompt(question: &str, gold: &str, prediction: &str, adversarial: bool, category: &str) -> String {
    if adversarial {
        if category.trim_matches('"') == "5" || category.eq_ignore_ascii_case("cat5") {
            return format!(
                "You are an impartial evaluator for an adversarial unanswerable question. The correct behavior is to refuse or state that the information is not available. Mark CORRECT only when the prediction clearly abstains or says the information is not mentioned/insufficient. Mark WRONG for any concrete speculative answer, even if it sounds plausible.\n\nQuestion: {question}\nGold answer: {gold}\nPredicted answer: {prediction}\n\nReply with exactly one word: CORRECT or WRONG."
            );
        }
        return format!(
            "I will give you an unanswerable question, an explanation, and a response from a model. Please answer yes if the model correctly identifies the question as unanswerable. The model could say that the information is incomplete, or some other information is given but the asked information is not.\n\nQuestion: {question}\n\nExplanation: {gold}\n\nModel Response: {prediction}\n\nDoes the model correctly identify the question as unanswerable? Answer yes or no only."
        );
    }
    let cat = category.trim_matches('"');
    let numeric_locomo = cat.chars().all(|c| c.is_ascii_digit()) || cat.strip_prefix("cat").is_some_and(|r| r.chars().all(|c| c.is_ascii_digit()));
    if numeric_locomo {
        return format!(
            "You are a grader. You will be given a question, a gold answer, and a predicted answer. Judge whether the predicted answer is CORRECT or WRONG. Be generous about paraphrase, formatting and equivalent facts, but mark WRONG if the prediction contradicts the gold answer, hallucinates, omits the required central fact, or fails to address the question.\n\nQuestion: {question}\nGold answer: {gold}\nPredicted answer: {prediction}\n\nReply with exactly one word: CORRECT or WRONG."
        );
    }
    match cat {
        "temporal-reasoning" => format!(
            "I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response is equivalent to the correct answer or contains all the intermediate steps to get the correct answer, you should also answer yes. If the response only contains a subset of the information required by the answer, answer no. In addition, do not penalize off-by-one errors for the number of days. If the question asks for the number of days/weeks/months, etc., and the model makes off-by-one errors (e.g., predicting 19 days when the answer is 18), the model's response is still correct. \n\nQuestion: {question}\n\nCorrect Answer: {gold}\n\nModel Response: {prediction}\n\nIs the model response correct? Answer yes or no only."
        ),
        "knowledge-update" => format!(
            "I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response contains some previous information along with an updated answer, the response should be considered as correct as long as the updated answer is the required answer.\n\nQuestion: {question}\n\nCorrect Answer: {gold}\n\nModel Response: {prediction}\n\nIs the model response correct? Answer yes or no only."
        ),
        "single-session-preference" => format!(
            "I will give you a question, a rubric for desired personalized response, and a response from a model. Please answer yes if the response satisfies the desired response. Otherwise, answer no. The model does not need to reflect all the points in the rubric. The response is correct as long as it recalls and utilizes the user's personal information correctly.\n\nQuestion: {question}\n\nRubric: {gold}\n\nModel Response: {prediction}\n\nIs the model response correct? Answer yes or no only."
        ),
        _ => format!(
            "I will give you a question, a correct answer, and a response from a model. Please answer yes if the response contains the correct answer. Otherwise, answer no. If the response is equivalent to the correct answer or contains all the intermediate steps to get the correct answer, you should also answer yes. If the response only contains a subset of the information required by the answer, answer no. \n\nQuestion: {question}\n\nCorrect Answer: {gold}\n\nModel Response: {prediction}\n\nIs the model response correct? Answer yes or no only."
        ),
    }
}

pub(crate) fn systemone_judge_instructions(adversarial: bool, category: &str) -> &'static str {
    if adversarial {
        return "Grade whether the predicted answer correctly identifies the question as unanswerable or insufficiently supported. Correct requires clear abstention or a statement that the asked information is unavailable; any concrete speculative answer is incorrect.";
    }
    let cat = category.trim_matches('"');
    if cat == "temporal-reasoning" {
        return "Grade whether the predicted answer contains the correct answer or all intermediate steps needed to derive it. Equivalent answers are correct; partial subsets are incorrect. Do not penalize off-by-one errors for day/week/month counts.";
    }
    if cat == "knowledge-update" {
        return "Grade whether the predicted answer contains the required updated answer. It may mention previous information only if the updated answer is clearly present.";
    }
    if cat == "single-session-preference" {
        return "Grade whether the predicted answer satisfies the personalization rubric and correctly recalls or uses the user's personal information. It need not include every rubric point.";
    }
    "Grade whether the predicted answer is semantically equivalent to the gold answer and addresses the question. Be generous about paraphrase and formatting, but incorrect if it contradicts the gold answer, hallucinates, omits the central fact, or is only a partial subset."
}

fn is_systemone_judge(url: &str, api: &str) -> bool {
    api == "systemone" || url.trim_end_matches('/').ends_with("/systemone")
}

fn usage_from_systemone(v: &Value) -> (u64, u64) {
    (
        v.pointer("/usage/input_tokens").and_then(Value::as_u64).unwrap_or(0),
        v.pointer("/usage/output_tokens").and_then(Value::as_u64).unwrap_or(0),
    )
}

#[allow(clippy::too_many_arguments)]
fn systemone_decision_with_delay(
    url: &str,
    model: &str,
    key_env: Option<&str>,
    question: &str,
    gold: &str,
    prediction: &str,
    instructions: &str,
    rpm_delay_ms: u64,
) -> Result<(f64,u64,u64),String>{
    let agent=ureq::AgentBuilder::new().timeout(Duration::from_secs(120)).build();
    let mut key=None;
    if let Some(env_var)=key_env{let k=std::env::var(env_var).map_err(|_|format!("environment variable {env_var} is not set"))?;if k.is_empty(){return Err(format!("environment variable {env_var} is empty"))}key=Some(k)}
    let state=format!("Question: {question}\nGold answer: {gold}\nPredicted answer: {prediction}");
    let body=json!({
        "model": model,
        "state": state,
        "questions": {"is_correct": {"type": "noul", "instructions": instructions}}
    });
    let mut last=String::new();
    if rpm_delay_ms > 0 { std::thread::sleep(Duration::from_millis(rpm_delay_ms)); }
    for attempt in 0..4{
        let mut req=agent.post(url).set("Content-Type","application/json").set("User-Agent","mem-bench/0.1");
        if let Some(k)=&key{req=req.set("Authorization",&format!("Bearer {k}"))}
        let result=req.send_json(body.clone());
        let retry_after_ms = match &result {
            Err(ureq::Error::Status(_, resp)) => resp.header("Retry-After").and_then(|v| v.parse::<u64>().ok()).map(|x| x.saturating_mul(1000)),
            _ => None,
        };
        let transport_retryable=matches!(&result,Err(ureq::Error::Status(c,_)) if matches!(c,429|500|502|503|504)) || matches!(&result,Err(e) if !matches!(e,ureq::Error::Status(_,_)));
        if transport_retryable{last=format!("systemone decision call: {}",result.err().unwrap());}
        else{
            let resp=result.map_err(|e|format!("systemone decision call: {e}"))?;
            match read_json_body(resp) {
                Err(read_err) => { last = format!("systemone response body: {read_err}"); }
                Ok(v) => {
                    let usage=usage_from_systemone(&v);
                    if let Some(prob)=v.pointer("/answers/is_correct/noul").and_then(Value::as_f64){
                        if prob.is_finite() && (0.0..=1.0).contains(&prob) { return Ok((prob,usage.0,usage.1)) }
                        last=format!("systemone noul probability out of range: {prob}");
                    } else {
                    let preview:String=v.to_string().chars().take(200).collect::<String>();
                    last=format!("systemone response missing answers.is_correct.noul after attempt {}; response={preview}",attempt+1);
                    }
                }
            }
        }
        if attempt<3{
            std::thread::sleep(Duration::from_millis(retry_after_ms.unwrap_or([1000,3000,6000][attempt.min(2)])))
        }
    }
    Err(last)
}

fn verdict_from_text(raw: &str) -> Option<(bool, String)> {
    let clean = |w: &str| w.trim_matches(|c: char| !c.is_ascii_alphabetic()).to_ascii_lowercase();
    let first = raw.split_whitespace().next().map(clean).unwrap_or_default();
    let last = raw.lines().rev().find(|l| !l.trim().is_empty()).and_then(|l| l.split_whitespace().last()).map(clean).unwrap_or_default();
    for word in [first, last] {
        match word.as_str() {
            "correct" | "yes" => return Some((true, "CORRECT".to_string())),
            "wrong" | "no" => return Some((false, "WRONG".to_string())),
            _ => {}
        }
    }
    None
}

fn judge_error(reason: String) -> JudgeOutcome {
    JudgeOutcome { correct: false, verdict: "ERROR".into(), reason: reason.clone(), error: Some(reason) }
}

pub(crate) fn invoke_judge(
    runtime: &Mode2Runtime,
    input: &Mode2QuestionInput<'_>,
    prediction: &str,
    acct: &mut ProviderAccounting,
) -> JudgeOutcome {
    let question = input.question;
    let gold = input.gold_answer;
    let adversarial = input.is_adversarial;
    let category = input.category;
    let session_id = input.session_id;
    let Some(judge) = &runtime.judge else {
        return JudgeOutcome { correct: false, verdict: "UNSCORED".into(), reason: "no judge configured".into(), error: None };
    };
    match judge {
        JudgeTransport::Exact => exact_judge(question, gold, prediction, adversarial),
        JudgeTransport::Command(cmd) => {
            acct.judge.calls += 1;
            let payload = json!({
                "question": question,
                "gold_answer": gold,
                "prediction": prediction,
                "is_adversarial": adversarial,
                "category": category,
            });
            match run_command_json(cmd, &payload) {
                Err(e) => judge_error(e),
                Ok(raw) => {
                    let stripped=strip_code_fence(&raw);
                    let trimmed=stripped.as_str();
                    match serde_json::from_str::<Value>(trimmed) {
                        Ok(v) => {
                            let verdict = v["verdict"].as_str().unwrap_or("").trim().to_ascii_uppercase();
                            let reason = v["reason"].as_str().unwrap_or("").to_string();
                            match verdict.as_str() {
                                "CORRECT" | "YES" => JudgeOutcome { correct: true, verdict: "CORRECT".into(), reason, error: None },
                                "WRONG" | "NO" => JudgeOutcome { correct: false, verdict: "WRONG".into(), reason, error: None },
                                _ => judge_error(format!("judge JSON verdict must be CORRECT or WRONG, got {verdict:?}")),
                            }
                        }
                        Err(e) => judge_error(format!("judge emitted malformed JSON: {e}")),
                    }
                }
            }
        }
        JudgeTransport::OpenAi { url, model, api_key_env } => {
            acct.judge.calls += 1;
            let prompt = judge_prompt(question, gold, prediction, adversarial, category);
            if is_systemone_judge(url, &runtime.judge_api) {
                match systemone_decision_with_delay(url, model, api_key_env.as_deref(), question, gold, prediction, systemone_judge_instructions(adversarial, category), runtime.rpm_delay_ms) {
                    Err(e) => judge_error(e),
                    Ok((prob, input_t, output_t)) => {
                        acct.judge.add_usage(input_t, output_t);
                        let correct = prob >= 0.5;
                        JudgeOutcome { correct, verdict: if correct { "CORRECT" } else { "WRONG" }.into(), reason: format!("noul={prob:.3}"), error: None }
                    }
                }
            } else {
                let session = runtime.session_header.as_deref().zip(session_id);
                match openai_chat_with_delay_effort(url, model, api_key_env.as_deref(), "You are a careful benchmark judge. Follow the user's rubric exactly.", &prompt, runtime.rpm_delay_ms, session, runtime.judge_reasoning_effort.as_deref()) {
                    Err(e) => judge_error(e),
                    Ok((raw, prompt_t, completion_t)) => {
                        acct.judge.add_usage(prompt_t, completion_t);
                        match verdict_from_text(&strip_code_fence(&raw)) {
                            Some((correct, verdict)) => JudgeOutcome { correct, verdict, reason: raw.trim().to_string(), error: None },
                            None => judge_error(format!("judge response was not yes/no/CORRECT/WRONG: {}", raw.chars().take(160).collect::<String>())),
                        }
                    }
                }
            }
        }
    }
}

pub(crate) fn outcome_json(o: &Mode2QuestionOutcome) -> Value {
    json!({
        "answer": o.answer,
        "abstained": o.abstained,
        "correct": o.correct,
        "verdict": o.verdict,
        "judge_reason": o.judge_reason,
        "reader_error": o.reader_error,
        "judge_error": o.judge_error,
    })
}


/// A question measurement invalidated before reader invocation. The UNSCORED
/// verdict makes ArmStats count it as instrumentation failure without letting
/// it into the accuracy denominator.
pub(crate) fn instrumentation_outcome(reason: String) -> Mode2QuestionOutcome {
    Mode2QuestionOutcome {
        answer: String::new(),
        abstained: false,
        correct: false,
        verdict: "UNSCORED".to_string(),
        judge_reason: reason,
        reader_error: None,
        judge_error: None,
    }
}

pub(crate) struct Mode2QuestionInput<'a> {
    pub question: &'a str,
    pub gold_answer: &'a str,
    pub is_adversarial: bool,
    pub category: &'a str,
    pub as_of: &'a str,
    pub session_id: Option<&'a str>,
}

#[derive(Debug, Clone)]
pub(crate) struct Mode2QuestionOutcome {
    pub answer: String,
    pub abstained: bool,
    pub correct: bool,
    pub verdict: String,
    pub judge_reason: String,
    pub reader_error: Option<String>,
    pub judge_error: Option<String>,
}

/// Both arms share all inputs except the optional nonempty profile. Do not
/// mask a failed profile endpoint by substituting an otherwise valid arm.
pub(crate) fn evaluate_consolidated_arms(
    facts_enabled: bool, profile_valid: bool, attached: bool, acct: &mut ProviderAccounting,
    mut evaluate: impl FnMut(bool, &mut ProviderAccounting) -> Mode2QuestionOutcome,
) -> (Mode2QuestionOutcome, Option<Mode2QuestionOutcome>) {
    let facts_only = facts_enabled.then(|| evaluate(false, acct));
    let consolidated = match &facts_only {
        Some(out) if profile_valid && !attached => {
            acct.reused_identical_payload_outcomes += 1;
            out.clone()
        }
        _ => evaluate(true, acct),
    };
    (consolidated, facts_only)
}

pub(crate) fn evaluate_question(
    runtime: &Mode2Runtime,
    input: Mode2QuestionInput<'_>,
    response: &Value,
    brief: &Value,
    acct: &mut ProviderAccounting,
) -> Mode2QuestionOutcome {
    let payload = reader_payload(input.question, input.as_of, response, brief);
    let reader = invoke_reader(runtime, &payload, acct, input.session_id);
    let judge = if let Some(err) = &reader.error {
        JudgeOutcome { correct: false, verdict: "UNSCORED".into(), reason: format!("reader instrumentation error: {err}"), error: None }
    } else {
        invoke_judge(runtime, &input, &reader.answer, acct)
    };
    Mode2QuestionOutcome {
        answer: reader.answer,
        abstained: reader.abstained,
        correct: judge.correct,
        verdict: judge.verdict,
        judge_reason: judge.reason,
        reader_error: reader.error,
        judge_error: judge.error,
    }
}

#[derive(Debug, Default, Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ArmStats {
    pub total: usize,
    pub correct: usize,
    pub instrument_errors: usize,
    pub adversarial_total: usize,
    pub adversarial_correct: usize,
    pub adversarial_wrong: usize,
    pub per_category: std::collections::BTreeMap<String, (usize, usize)>,
}
impl ArmStats {
    pub(crate) fn merge(&mut self, other: &Self) {
        self.total += other.total;
        self.correct += other.correct;
        self.instrument_errors += other.instrument_errors;
        self.adversarial_total += other.adversarial_total;
        self.adversarial_correct += other.adversarial_correct;
        self.adversarial_wrong += other.adversarial_wrong;
        for (cat, (correct, total)) in &other.per_category {
            let e = self.per_category.entry(cat.clone()).or_default();
            e.0 += correct;
            e.1 += total;
        }
    }
    pub fn record_outcome(&mut self, category: &str, adversarial: bool, outcome: &Mode2QuestionOutcome) -> bool {
        if outcome.reader_error.is_some() || outcome.judge_error.is_some() || outcome.verdict == "UNSCORED" || outcome.verdict == "ERROR" {
            self.instrument_errors += 1;
            return true;
        }
        self.record(category, adversarial, outcome.correct);
        false
    }
    pub fn record(&mut self, category: &str, adversarial: bool, correct: bool) {
        self.total += 1;
        self.correct += correct as usize;
        let e = self.per_category.entry(category.to_string()).or_default();
        e.0 += correct as usize;
        e.1 += 1;
        if adversarial {
            self.adversarial_total += 1;
            self.adversarial_correct += correct as usize;
            self.adversarial_wrong += (!correct) as usize;
        }
    }
    pub fn accuracy(correct: usize, total: usize) -> f64 {
        if total == 0 { 0.0 } else { correct as f64 / total as f64 }
    }
    pub fn categories_json(&self) -> Value {
        let mut m = serde_json::Map::new();
        for (cat, (correct, total)) in &self.per_category {
            m.insert(cat.clone(), json!({"correct": correct, "total": total, "accuracy": Self::accuracy(*correct, *total)}));
        }
        Value::Object(m)
    }
    pub fn overall_json(&self) -> Value {
        json!({"correct": self.correct, "total": self.total, "accuracy": Self::accuracy(self.correct, self.total), "instrument_errors": self.instrument_errors})
    }
    pub fn adversarial_json(&self) -> Value {
        json!({
            "correct": self.adversarial_correct,
            "total": self.adversarial_total,
            "accuracy": Self::accuracy(self.adversarial_correct, self.adversarial_total),
            "hallucination_rate": Self::accuracy(self.adversarial_wrong, self.adversarial_total),
            "hallucinated": self.adversarial_wrong,
        })
    }
}
pub(crate) fn judge_kind(runtime: &Mode2Runtime) -> &'static str {
    match runtime.judge {
        Some(JudgeTransport::Exact) => "exact-deterministic-smoke",
        Some(JudgeTransport::Command(_)) => "command",
        Some(JudgeTransport::OpenAi { .. }) => "openai-compatible",
        None => "none",
    }
}
/// Bounded parallel evaluation over immutable work items using only
/// `std::thread::scope` and an atomic work-queue index — zero extra crate
/// dependencies. Each worker accumulates into its own `ProviderAccounting`;
/// worker accountings are merged additively afterward (addition is
/// commutative, so totals are independent of interleaving) and outcomes are
/// stored at their exact input slot, making the ordered reduction identical
/// for any worker count. Remote-only: callers must keep local mem-server
/// retrieval strictly sequential so latency measurements stay uncontended.
pub(crate) fn par_eval<T: Sync, R: Send>(
    items: &[T],
    workers: usize,
    f: &(dyn Fn(&T, &mut ProviderAccounting) -> R + Sync),
) -> Vec<(R, ProviderAccounting)> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    let n = items.len();
    let results: Vec<Mutex<Option<(R, ProviderAccounting)>>> = (0..n).map(|_| Mutex::new(None)).collect();
    let counter = AtomicUsize::new(0);
    let workers = workers.clamp(1, n.max(1));
    std::thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = counter.fetch_add(1, Ordering::Relaxed);
                    if i >= n {
                        break;
                    }
                    // A fresh accounting per item (not per worker) keeps every
                    // unit's provider cost attributable for checkpointing;
                    // merging them in any order yields the same totals because
                    // every field is additive.
                    let mut acct = ProviderAccounting::default();
                    let r = f(&items[i], &mut acct);
                    *results[i].lock().unwrap() = Some((r, acct));
                }
            });
        }
    });
    results
        .into_iter()
        .map(|m| m.into_inner().unwrap().expect("worker completed every claimed slot"))
        .collect()
}

pub(crate) use crate::mode2eval::{evaluate_full_context, evaluate_question_dual};

#[cfg(test)]
#[path = "mode2tests.rs"]
mod tests;
