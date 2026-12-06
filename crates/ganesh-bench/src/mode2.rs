//! Shared Mode-2 benchmark machinery: pluggable reader and judge transports,
//! deterministic offline judging, write-time consolidation through the real
//! `ganesh-capture consolidate` binary, provider accounting and citation-safe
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
    pub judge_cmd: String,
    pub judge_url: String,
    pub judge_model: String,
    pub judge_api_key_env: String,
    pub judge_exact: bool,
    pub consolidate_cmd: String,
    pub consolidate_url: String,
    pub consolidate_model: String,
    pub consolidate_api_key_env: String,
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
        "--judge-cmd" => return string_flag(&mut cfg.judge_cmd, flag).map(Some),
        "--judge-url" => return string_flag(&mut cfg.judge_url, flag).map(Some),
        "--judge-model" => return string_flag(&mut cfg.judge_model, flag).map(Some),
        "--judge-api-key-env" => return string_flag(&mut cfg.judge_api_key_env, flag).map(Some),
        "--judge-exact" => {
            cfg.judge_exact = true;
            return Ok(Some(1));
        }
        "--consolidate-cmd" => return string_flag(&mut cfg.consolidate_cmd, flag).map(Some),
        "--consolidate-url" => return string_flag(&mut cfg.consolidate_url, flag).map(Some),
        "--consolidate-model" => return string_flag(&mut cfg.consolidate_model, flag).map(Some),
        "--consolidate-api-key-env" => return string_flag(&mut cfg.consolidate_api_key_env, flag).map(Some),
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
    pub judge: Option<JudgeTransport>,
    pub consolidator: Option<Transport>,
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

pub(crate) fn validate_config(cfg: &Mode2Config) -> Result<Mode2Runtime, String> {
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
    Ok(Mode2Runtime { reader, judge, consolidator })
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
    })
}

#[derive(Debug, Default, Clone, Copy)]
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
}

#[derive(Debug, Default)]
pub(crate) struct ProviderAccounting {
    pub reader: ComponentUsage,
    pub judge: ComponentUsage,
    pub consolidator: ComponentUsage,
    pub agent: ComponentUsage,
}

impl ProviderAccounting {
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

pub(crate) fn openai_chat(url:&str,model:&str,key_env:Option<&str>,system:&str,user:&str)->Result<(String,u64,u64),String>{
 let agent=ureq::AgentBuilder::new().timeout(Duration::from_secs(90)).build();
 let mut key=None;
 if let Some(env_var)=key_env{let k=std::env::var(env_var).map_err(|_|format!("environment variable {env_var} is not set"))?;if k.is_empty(){return Err(format!("environment variable {env_var} is empty"))}key=Some(k)}
 let body=json!({"model":model,"temperature":0,"messages":[{"role":"system","content":system},{"role":"user","content":user}]});
 let mut last=String::new();
 for attempt in 0..3{
  let mut req=agent.post(url).set("Content-Type","application/json");
  if let Some(k)=&key{req=req.set("Authorization",&format!("Bearer {k}"))}
  let result=req.send_json(body.clone());
  let retryable=match &result{Err(ureq::Error::Status(c,_))=>matches!(c,429|500|502|503|504),Err(_)=>true,_=>false};
  if retryable{last=format!("openai-compatible call: {}",result.err().unwrap());}
  else{
   let resp=result.map_err(|e|format!("openai-compatible call: {e}"))?;
   let v:Value=resp.into_json().map_err(|e|format!("parse openai-compatible response: {e}"))?;
   let usage=usage_from_openai(&v);
   if let Some(content)=v["choices"][0]["message"]["content"].as_str(){return Ok((content.to_string(),usage.0,usage.1))}
   let finish=v["choices"][0]["finish_reason"].as_str().unwrap_or("missing");
   let preview:String=v.to_string().chars().take(200).collect::<String>();
   last=format!("response missing choices[0].message.content after attempt {}; finish_reason={finish}; response={preview}",attempt+1);
  }
  if attempt<2{std::thread::sleep(Duration::from_secs([1,3,6][attempt]))}
 }
 Err(last)
}

fn invoke_transport(transport: &Transport, system: &str, stdin_payload: &Value, usage: &mut ComponentUsage) -> Result<String, String> {
    match transport {
        Transport::Command(cmd) => {
            usage.calls += 1;
            run_command_json(cmd, stdin_payload)
        }
        Transport::OpenAi { url, model, api_key_env } => {
            usage.calls += 1;
            let user = serde_json::to_string_pretty(stdin_payload).unwrap_or_else(|_| stdin_payload.to_string());
            let (content, prompt, completion) = openai_chat(url, model, api_key_env.as_deref(), system, &user)?;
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

const READER_SYSTEM: &str = "You are the reader in a source-cited memory benchmark. Answer concisely using ONLY the retrieved passages and brief supplied in the JSON input. Never use outside knowledge. Evaluate supplied passages and brief even when retrieval_status is \"insufficient_context\"; respond exactly INSUFFICIENT_CONTEXT only when passages is empty or they truly lack enough evidence. Resolve relative dates and elapsed durations using turn timestamps/occurred_at. You may make straightforward grounded deductions from explicit passage facts, but never invent unmentioned personal events or facts.";

pub(crate) fn reader_payload(question: &str, as_of: &str, response: &Value, brief: &Value) -> Value {
    let passages = response["passages"]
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
    json!({
        "question": question,
        "as_of": as_of,
        "retrieval_status": response["status"].as_str().unwrap_or("error"),
        "confidence": response["confidence"].as_str().unwrap_or(""),
        "passages": passages,
        "abstention_reasons": response["abstention_reasons"].as_array().cloned().unwrap_or_default(),
        "brief": brief,
    })
}

pub(crate) fn invoke_reader(runtime: &Mode2Runtime, payload: &Value, acct: &mut ProviderAccounting) -> ReaderOutcome {
    let Some(transport) = &runtime.reader else {
        return ReaderOutcome { answer: String::new(), abstained: false, error: None };
    };
    match invoke_transport(transport, READER_SYSTEM, payload, &mut acct.reader) {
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
    question: &str,
    gold: &str,
    prediction: &str,
    adversarial: bool,
    category: &str,
    acct: &mut ProviderAccounting,
) -> JudgeOutcome {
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
            match openai_chat(url, model, api_key_env.as_deref(), "You are a careful benchmark judge. Follow the user's rubric exactly.", &prompt) {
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

pub(crate) fn evaluate_question(
    runtime: &Mode2Runtime,
    input: Mode2QuestionInput<'_>,
    response: &Value,
    brief: &Value,
    acct: &mut ProviderAccounting,
) -> Mode2QuestionOutcome {
    let payload = reader_payload(input.question, input.as_of, response, brief);
    let reader = invoke_reader(runtime, &payload, acct);
    let judge = if let Some(err) = &reader.error {
        JudgeOutcome { correct: false, verdict: "UNSCORED".into(), reason: format!("reader instrumentation error: {err}"), error: None }
    } else {
        invoke_judge(
            runtime,
            input.question,
            input.gold_answer,
            &reader.answer,
            input.is_adversarial,
            input.category,
            acct,
        )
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

#[derive(Debug, Default)]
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
#[cfg(test)]
mod tests {
    use super::*;
        #[test]
    fn verbose_judge_final_verdict_accepted() {
        assert_eq!(verdict_from_text("reasoning first\nWRONG"), Some((false, "WRONG".to_string())));
    }
fn cfg() -> Mode2Config {
        Mode2Config::default()
    }
    #[test]
    fn reader_without_judge_fails_closed() {
        let mut c = cfg();
        c.reader_cmd = "cat".into();
        let err = validate_config(&c).unwrap_err();
        assert!(err.contains("requires a judge"), "{err}");
    }
    #[test]
    fn raw_api_key_flags_are_explicitly_rejected() {
        let mut c = cfg();
        let err = parse_flag(&mut c, &["--reader-api-key".into(), "sk-live".into()], 0).unwrap_err();
        assert!(err.contains("raw keys"), "{err}");
    }
    #[test]
    fn env_key_names_must_be_env_names_not_keys() {
        assert!(validate_env_name("OPENAI_API_KEY", "--reader-api-key-env").is_ok());
        assert!(validate_env_name("sk-test-key", "--reader-api-key-env").is_err());
    }
    #[test]
    fn credential_embedded_urls_are_rejected() {
        assert!(validate_url("http://127.0.0.1:11434/v1/chat/completions", "--reader-url").is_ok());
        assert!(validate_url("http://key@127.0.0.1/v1/chat/completions", "--reader-url").is_err());
        assert!(validate_url("https://api.example/v1/chat/completions?api_key=abc", "--reader-url").is_err());
    }
    #[test]
    fn reader_and_judge_commands_execute_without_a_shell() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("mock.sh");
        std::fs::write(&script, r#"#!/usr/bin/env python3
import json, sys
d = json.load(sys.stdin)
if "gold_answer" in d:
    print("```json\n"+json.dumps({"verdict": "CORRECT", "reason": "mock judge"})+"\n```")
else:
    print(json.dumps({"answer": "Paris", "abstained": False}))
"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let raw = run_command_json(script.to_str().unwrap(), &json!({"question":"capital?"})).unwrap();
        let out = parse_reader_output(&raw).unwrap();
        assert_eq!(out.answer, "Paris");
        let runtime = Mode2Runtime { reader: None, judge: Some(JudgeTransport::Command(script.to_string_lossy().to_string())), consolidator: None };
        let mut acct = ProviderAccounting::default();
        let verdict = invoke_judge(&runtime, "capital?", "Paris", "Paris", false, "cat4", &mut acct);
        assert!(verdict.correct);
        assert_eq!(acct.judge.calls, 1);
    }
    #[test]
    fn malformed_reader_json_fails_closed_but_plain_text_fallback_works() {
        assert!(parse_reader_output("{\"answer\":").is_err());
        let plain = parse_reader_output("INSUFFICIENT_CONTEXT").unwrap();
        assert!(plain.abstained);
        let json = parse_reader_output(r#"{"answer":"Paris","abstained":false}"#).unwrap();
        assert_eq!(json.answer, "Paris");
    }
    #[test]
    fn soft_abstained_reader_payload_preserves_evidence_and_reasons() {
        let response = json!({
            "status": "insufficient_context",
            "confidence": "insufficient_context",
            "abstention_reasons": ["idf-coverage 0.40 < 0.75"],
            "passages": [{
                "rank": 1,
                "revision": "r1",
                "section": "session",
                "occurred_at": "2023-05-08",
                "citation": "cit",
                "text": "[D1] [2023-05-08] Alice: The bicycle is red."
            }]
        });
        let payload = reader_payload("What color is the bicycle?", "2023-05-09", &response, &json!({"entries": []}));
        assert_eq!(payload["retrieval_status"], json!("insufficient_context"));
        assert_eq!(payload["confidence"], json!("insufficient_context"));
        assert_eq!(payload["passages"].as_array().map(|p| p.len()), Some(1));
        assert_eq!(payload["passages"][0]["occurred_at"], json!("2023-05-08"));
        assert_eq!(payload["abstention_reasons"][0], json!("idf-coverage 0.40 < 0.75"));
    }

    #[test]
    fn reader_system_and_transport_evaluate_soft_abstained_passages() {
        assert!(READER_SYSTEM.contains("even when retrieval_status is \"insufficient_context\""));
        assert!(READER_SYSTEM.contains("Resolve relative dates"));
        assert!(READER_SYSTEM.contains("grounded deductions"));
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("soft_reader.py");
        std::fs::write(&script, r#"#!/usr/bin/env python3
import json, sys
d = json.load(sys.stdin)
assert d["retrieval_status"] == "insufficient_context"
assert len(d["passages"]) == 1
assert "red" in d["passages"][0]["text"]
print(json.dumps({"answer": "red", "abstained": False}))
"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runtime = Mode2Runtime { reader: Some(Transport::Command(script.to_string_lossy().to_string())), judge: None, consolidator: None };
        let mut acct = ProviderAccounting::default();
        let response = json!({
            "status": "insufficient_context",
            "confidence": "insufficient_context",
            "passages": [{"rank":1,"revision":"r","section":"","occurred_at":"2023-05-08","citation":"c","text":"The bicycle is red."}]
        });
        let payload = reader_payload("What color is the bicycle?", "2023-05-09", &response, &json!(null));
        let out = invoke_reader(&runtime, &payload, &mut acct);
        assert_eq!(out.answer, "red");
        assert!(!out.abstained);
        assert!(out.error.is_none(), "{:?}", out.error);
    }

    #[test]
    fn exact_judge_handles_containment_and_abstention() {
        assert!(exact_judge("q", "15 days", "I spent 15 days there", false).correct);
        assert!(!exact_judge("q", "15 days", "about two weeks", false).correct);
        assert!(exact_judge("q", "missing", "INSUFFICIENT_CONTEXT", true).correct);
        assert!(!exact_judge("q", "missing", "probably yes", true).correct);
    }
    #[test]
    fn arm_stats_records_category_and_adversarial_rates() {
        let mut s = ArmStats::default();
        s.record("cat4", false, true);
        s.record("cat5", true, false);
        assert_eq!(s.total, 2);
        assert_eq!(s.per_category["cat4"], (1, 1));
        assert_eq!(s.adversarial_wrong, 1);
    }
    #[test]
    fn instrumentation_errors_are_not_scored_as_subject_failures() {
        let runtime = Mode2Runtime { reader: Some(Transport::Command("/nonexistent-reader".into())), judge: Some(JudgeTransport::Exact), consolidator: None };
        let mut acct = ProviderAccounting::default();
        let out = evaluate_question(
            &runtime,
            Mode2QuestionInput { question: "q", gold_answer: "gold", is_adversarial: false, category: "cat4", as_of: "2024-01-01" },
            &json!({"status":"ok","passages":[]}),
            &json!({}),
            &mut acct,
        );
        assert!(out.reader_error.is_some());
        assert_eq!(out.verdict, "UNSCORED");
        assert_eq!(acct.judge.calls, 0);
        let mut arm = ArmStats::default();
        arm.record_outcome("cat4", false, &out);
        assert_eq!(arm.total, 0);
        assert_eq!(arm.correct, 0);
        assert_eq!(arm.instrument_errors, 1);
    }

    #[test]
    fn instrumentation_outcome_is_counted_but_never_scored() {
        let out = instrumentation_outcome("brief instrumentation error: test".to_string());
        assert_eq!(out.verdict, "UNSCORED");
        let mut arm = ArmStats::default();
        assert!(arm.record_outcome("cat4", false, &out));
        assert_eq!(arm.total, 0);
        assert_eq!(arm.correct, 0);
        assert_eq!(arm.instrument_errors, 1);
    }

    #[test]
    fn exact_smoke_judge_rejects_immediately_negated_gold() {
        assert!(!exact_judge("q", "Paris", "not Paris", false).correct);
        assert!(exact_judge("q", "Paris", "the answer is Paris", false).correct);
    }
    #[test]
    fn command_transport_drains_verbose_output_while_writing_input() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("verbose.py");
        std::fs::write(&script, r#"#!/usr/bin/env python3
import json,sys
json.load(sys.stdin)
print('x'*200000)
print(json.dumps({'answer':'ok','abstained':False}))
"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let raw = run_command_json(script.to_str().unwrap(), &json!({"large":"y".repeat(100000)})).unwrap();
        assert!(raw.contains(r#"{"answer": "ok", "abstained": false}"#) || raw.contains("ok"));
    }
    #[test]
    fn encoded_credential_query_names_are_rejected() {
        assert!(validate_url("https://api.example/x?access_token=abc", "--reader-url").is_err()); assert!(validate_url("https://api.example/x?api%5fkey=abc", "--reader-url").is_err());
    }
    #[test]
    fn judge_command_rejects_model_and_key_env() {
        let mut c = cfg();
        c.reader_cmd = "cat".into(); c.judge_cmd = "cat".into(); c.judge_model = "ignored".into(); assert!(validate_config(&c).is_err());
    }    #[test]
    fn fenced_reader_and_judge_json_are_unwrapped() {
        let r=parse_reader_output("```json\n{\"answer\":\"Paris\",\"abstained\":false}\n```").unwrap();assert_eq!(r.answer,"Paris");
        assert!(abstention_text("I cannot answer because there is no information about that."));
    }
}
