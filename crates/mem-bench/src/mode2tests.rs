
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
        let err = validate_config(&c, "").unwrap_err();
        assert!(err.contains("requires a judge"), "{err}");
    }
    #[test]
    fn eval_concurrency_cli_validation() {
        let mut c = cfg();
        c.reader_cmd = "cat".into();
        c.judge_cmd = "cat".into();

        c.eval_concurrency = "0".into();
        let err = validate_config(&c, "").unwrap_err();
        assert!(err.contains("--eval-concurrency"), "{err}");

        c.eval_concurrency = "abc".into();
        let err = validate_config(&c, "").unwrap_err();
        assert!(err.contains("--eval-concurrency"), "{err}");

        c.eval_concurrency = "17".into();
        let err = validate_config(&c, "").unwrap_err();
        assert!(err.contains("--eval-concurrency"), "{err}");

        c.eval_concurrency = "8".into();
        let rt = validate_config(&c, "").unwrap();
        assert_eq!(rt.eval_concurrency, 8);

        let mut c2 = cfg();
        c2.reader_cmd = "cat".into();
        c2.judge_cmd = "cat".into();
        let rt = validate_config(&c2, "").unwrap();
        assert_eq!(rt.eval_concurrency, 1, "default concurrency is sequential");
        assert!(!rt.resume_qa, "checkpointing is strictly opt-in");
    }

    #[test]
    fn resume_qa_requires_cache_dir() {
        let mut c = cfg();
        c.reader_cmd = "cat".into();
        c.judge_cmd = "cat".into();
        c.resume_qa = true;
        let err = validate_config(&c, "").unwrap_err();
        assert!(err.contains("--resume-qa requires --cache-dir"), "{err}");
        let rt = validate_config(&c, "some-cache").unwrap();
        assert!(rt.resume_qa);
    }

    #[test]
    fn eval_concurrency_and_resume_qa_parse_as_mode2_flags() {
        let mut c = cfg();
        let args = vec!["--eval-concurrency".to_string(), "4".to_string(), "--resume-qa".to_string()];
        assert_eq!(parse_flag(&mut c, &args, 0).unwrap(), Some(2));
        assert_eq!(parse_flag(&mut c, &args, 2).unwrap(), Some(1));
        assert_eq!(c.eval_concurrency, "4");
        assert!(c.resume_qa);
    }

    #[test]
    fn runtime_json_exposes_eval_concurrency_and_checkpoint_flag() {
        let mut c = cfg();
        c.reader_cmd = "cat".into();
        c.judge_cmd = "cat".into();
        c.eval_concurrency = "8".into();
        c.resume_qa = true;
        let rt = validate_config(&c, "cache").unwrap();
        let j = runtime_json(&rt);
        assert_eq!(j["eval_concurrency"], serde_json::json!(8));
        assert_eq!(j["qa_checkpoint_enabled"], serde_json::json!(true));
    }

    #[test]
    fn arm_stats_and_accounting_merge_is_additive() {
        let mut a = ArmStats::default();
        a.record("cat1", false, true);
        a.record("cat1", false, false);
        a.record("cat5", true, true);
        a.instrument_errors += 1;
        let mut b = ArmStats::default();
        b.record("cat1", false, true);
        b.record("cat2", false, false);
        b.instrument_errors += 2;
        a.merge(&b);
        assert_eq!(a.total, 5);
        assert_eq!(a.correct, 3);
        assert_eq!(a.instrument_errors, 3);
        assert_eq!(a.per_category.get("cat1"), Some(&(2, 3)));
        assert_eq!(a.per_category.get("cat2"), Some(&(0, 1)));
        assert_eq!(a.adversarial_total, 1);

        let mut x = ProviderAccounting::default();
        x.reader.calls = 3;
        x.reader.prompt_tokens = 10;
        x.judge.calls = 2;
        x.reused_identical_payload_outcomes = 1;
        let mut y = ProviderAccounting::default();
        y.reader.calls = 4;
        y.consolidator.calls = 1;
        y.reused_identical_payload_outcomes = 2;
        x.merge(&y);
        assert_eq!(x.reader.calls, 7);
        assert_eq!(x.judge.calls, 2);
        assert_eq!(x.consolidator.calls, 1);
        assert_eq!(x.reused_identical_payload_outcomes, 3);
        assert_eq!(x.reader.prompt_tokens, 10);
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
        let runtime = Mode2Runtime { reader: None, judge: Some(JudgeTransport::Command(script.to_string_lossy().to_string())), consolidator: None , ..Default::default() };
        let mut acct = ProviderAccounting::default();
        let verdict = invoke_judge(&runtime, &Mode2QuestionInput { question: "capital?", gold_answer: "Paris", is_adversarial: false, category: "cat4", as_of: "2024-01-01", session_id: None }, "Paris", &mut acct);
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
        assert_eq!(payload["retrieval_status"], json!("soft_evidence"));
        assert_eq!(payload["confidence"], json!("soft_evidence"));
        assert_eq!(payload["passages"].as_array().map(|p| p.len()), Some(1));
        assert_eq!(payload["passages"][0]["occurred_at"], json!("2023-05-08"));
        assert!(payload.get("abstention_reasons").is_none());
    }

    #[test]
    fn reader_system_and_transport_evaluate_soft_abstained_passages() {
        assert!(READER_SYSTEM.contains("even when retrieval_status is \"soft_evidence\""));
        assert!(READER_SYSTEM.contains("Resolve relative dates"));
        assert!(READER_SYSTEM.contains("grounded deductions"));
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("soft_reader.py");
        std::fs::write(&script, r#"#!/usr/bin/env python3
import json, sys
d = json.load(sys.stdin)
assert d["retrieval_status"] == "soft_evidence"
assert len(d["passages"]) == 1
assert "red" in d["passages"][0]["text"]
print(json.dumps({"answer": "red", "abstained": False}))
"#).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let runtime = Mode2Runtime { reader: Some(Transport::Command(script.to_string_lossy().to_string())), judge: None, consolidator: None , ..Default::default() };
        let mut acct = ProviderAccounting::default();
        let response = json!({
            "status": "insufficient_context",
            "confidence": "insufficient_context",
            "passages": [{"rank":1,"revision":"r","section":"","occurred_at":"2023-05-08","citation":"c","text":"The bicycle is red."}]
        });
        let payload = reader_payload("What color is the bicycle?", "2023-05-09", &response, &json!(null));
        let out = invoke_reader(&runtime, &payload, &mut acct, None);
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
        let runtime = Mode2Runtime { reader: Some(Transport::Command("/nonexistent-reader".into())), judge: Some(JudgeTransport::Exact), consolidator: None , ..Default::default() };
        let mut acct = ProviderAccounting::default();
        let out = evaluate_question(
            &runtime,
            Mode2QuestionInput { question: "q", gold_answer: "gold", is_adversarial: false, category: "cat4", as_of: "2024-01-01", session_id: None },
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
        c.reader_cmd = "cat".into(); c.judge_cmd = "cat".into(); c.judge_model = "ignored".into(); assert!(validate_config(&c, "").is_err());
    }    #[test]
    fn fenced_reader_and_judge_json_are_unwrapped() {
        let r=parse_reader_output("```json\n{\"answer\":\"Paris\",\"abstained\":false}\n```").unwrap();assert_eq!(r.answer,"Paris");
        assert!(abstention_text("I cannot answer because there is no information about that."));
    }

    #[test]
    fn new_mode2_control_flags_parse_and_validate() {
        let mut c = cfg();
        let args = vec![
            "--consolidate-profile".to_string(), "facts".to_string(),
            "--rpm-delay-ms".to_string(), "250".to_string(),
            "--strict-control".to_string(),
            "--full-context-control".to_string(),
        ];
        assert_eq!(parse_flag(&mut c, &args, 0).unwrap(), Some(2));
        assert_eq!(parse_flag(&mut c, &args, 2).unwrap(), Some(2));
        assert_eq!(parse_flag(&mut c, &args, 4).unwrap(), Some(1));
        assert_eq!(parse_flag(&mut c, &args, 5).unwrap(), Some(1));
        assert_eq!(c.consolidate_profile, "facts");
        assert_eq!(c.rpm_delay_ms, 250);
        assert!(c.strict_control);
        assert!(c.full_context_control);
        let mut bad = cfg();
        let args = vec!["--rpm-delay-ms".to_string(), "fast".to_string()];
        assert!(parse_flag(&mut bad, &args, 0).is_err());
    }


#[cfg(test)]
mod header_tests {
    use super::*;
    use std::io::{Read, Write};

    fn read_http_request(stream: &mut std::net::TcpStream) -> String {
        let mut data = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            let n = stream.read(&mut buf).expect("read request");
            if n == 0 { break; }
            data.extend_from_slice(&buf[..n]);
            let text = String::from_utf8_lossy(&data).to_string();
            if let Some(pos) = text.find("\r\n\r\n") {
                let headers = &text[..pos];
                let content_length = headers.lines()
                    .find_map(|l| l.split_once(':').filter(|(k, _)| k.trim().eq_ignore_ascii_case("content-length")).and_then(|(_, v)| v.trim().parse::<usize>().ok()))
                    .unwrap_or(0);
                if data.len() >= pos + 4 + content_length { break; }
            }
        }
        String::from_utf8_lossy(&data).to_string()
    }

    fn capture_chat_request() -> (String, std::thread::JoinHandle<String>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1/chat/completions", listener.local_addr().expect("addr"));
        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let request = read_http_request(&mut stream);
            let body = r#"{"choices":[{"message":{"content":"CORRECT"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;
            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            stream.write_all(response.as_bytes()).expect("write response");
            stream.flush().expect("flush response");
            request
        });
        (url, handle)
    }

    #[test]
    fn openai_chat_sends_user_agent_and_validated_session_route() {
        let (url, handle) = capture_chat_request();
        let (content, prompt, completion) = openai_chat_with_delay(
            &url,
            "deepseek-v4.1-flash",
            None,
            "system",
            "user",
            0,
            Some(("x-opencode-session", "mem-locomo-conv-26")),
        ).expect("chat request");
        assert_eq!(content, "CORRECT");
        assert_eq!((prompt, completion), (1, 1));
        let request = handle.join().expect("request thread").to_ascii_lowercase();
        assert!(request.contains("user-agent: mem-bench/0.1"), "{request}");
        assert!(request.contains("x-opencode-session: mem-locomo-conv-26"), "{request}");
        assert!(!request.contains("authorization:"), "{request}");
    }


    #[test]
    fn openai_chat_reasoning_effort_falls_back_after_http_400() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1/chat/completions", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || {
            let mut bodies = Vec::new();
            for i in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let request = read_http_request(&mut stream);
                let body = request.split("\r\n\r\n").nth(1).unwrap_or("").to_string();
                bodies.push(body);
                let payload = if i == 0 {
                    r#"{"error":{"message":"unsupported parameter reasoning_effort"}}"#
                } else {
                    r#"{"choices":[{"message":{"content":"ok"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}}"#
                };
                let status = if i == 0 { "400 Bad Request" } else { "200 OK" };
                let response = format!("HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", payload.len(), payload);
                stream.write_all(response.as_bytes()).expect("write response");
                stream.flush().expect("flush response");
            }
            bodies
        });
        let (content, prompt, completion) = openai_chat_with_delay_effort(&url, "m", None, "system", "user", 0, None, Some("low")).expect("400 reasoning_effort fallback");
        assert_eq!((content.as_str(), prompt, completion), ("ok", 2, 1));
        let bodies = server.join().expect("server");
        assert!(bodies[0].contains("reasoning_effort"), "first request must include effort: {}", bodies[0]);
        assert!(!bodies[1].contains("reasoning_effort"), "fallback request must omit effort: {}", bodies[1]);
    }

    #[test]
    fn openai_chat_retries_non_json_gateway_response_then_succeeds() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1/chat/completions", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || {
            let mut count = 0usize;
            for i in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_http_request(&mut stream);
                count += 1;
                // First attempt: a truncated gateway error page with HTTP 200 —
                // well-formed transport, unparseable body. Must be retried.
                let payload = if i == 0 {
                    "<html><body>upstream gateway truncated".to_string()
                } else {
                    r#"{"choices":[{"message":{"content":"ok-after-retry"},"finish_reason":"stop"}],"usage":{"prompt_tokens":2,"completion_tokens":1}}"#.to_string()
                };
                let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", payload.len(), payload);
                stream.write_all(response.as_bytes()).expect("write response");
                stream.flush().expect("flush response");
            }
            count
        });
        let (content, _, _) = openai_chat_with_delay_effort(&url, "m", None, "system", "user", 0, None, None).expect("non-JSON gateway body must retry, not fail");
        assert_eq!(content, "ok-after-retry");
        assert_eq!(server.join().expect("server"), 2, "exactly one retry");
    }

    #[test]
    fn openai_chat_retries_truncated_body_read_then_succeeds() {
        use std::io::Write;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1/chat/completions", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || {
            let mut count = 0usize;
            for i in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_http_request(&mut stream);
                count += 1;
                if i == 0 {
                    // Declare a long body then close early: the body READ
                    // itself fails, before any JSON parsing happens.
                    let response = "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: 9999\r\nconnection: close\r\n\r\n{\"choices\":[";
                    stream.write_all(response.as_bytes()).expect("write response");
                    stream.flush().expect("flush response");
                } else {
                    let payload = r#"{"choices":[{"message":{"content":"recovered"},"finish_reason":"stop"}],"usage":{"prompt_tokens":1,"completion_tokens":1}}"#;
                    let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", payload.len(), payload);
                    stream.write_all(response.as_bytes()).expect("write response");
                    stream.flush().expect("flush response");
                }
            }
            count
        });
        let (content, _, _) = openai_chat_with_delay_effort(&url, "m", None, "system", "user", 0, None, None).expect("truncated body must retry, not fail");
        assert_eq!(content, "recovered");
        assert_eq!(server.join().expect("server"), 2, "exactly one retry");
    }

    #[test]
    fn session_header_validation_rejects_auth_and_reserved_names() {
        assert!(validate_header_name("x-opencode-session", "--session-header").is_ok());
        for bad in ["", "bad header", "authorization", "proxy-authorization", "x-api-key", "api_key", "cookie", "user-agent", "content-type"] {
            assert!(validate_header_name(bad, "--session-header").is_err(), "{bad}");
        }
        let mut c = cfg();
        c.reader_url = "http://127.0.0.1/v1/chat/completions".into();
        c.reader_model = "m".into();
        c.judge_url = "http://127.0.0.1/v1/chat/completions".into();
        c.judge_model = "m".into();
        c.session_header = "x-api-key".into();
        assert!(validate_config(&c, "").is_err());
        let mut c = cfg();
        let args = vec!["--session-header".to_string(), "x-opencode-session".to_string()];
        assert_eq!(parse_flag(&mut c, &args, 0).unwrap(), Some(2));
        assert_eq!(c.session_header, "x-opencode-session");
    }

    #[test]
    fn reader_and_judge_forward_the_same_session_route() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/v1/chat/completions", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || {
            let mut requests = Vec::new();
            for i in 0..2 {
                let (mut stream, _) = listener.accept().expect("accept");
                requests.push(read_http_request(&mut stream));
                let content = if i == 0 { "Paris" } else { "CORRECT" };
                let body = format!(r#"{{"choices":[{{"message":{{"content":"{content}"}},"finish_reason":"stop"}}],"usage":{{"prompt_tokens":1,"completion_tokens":1}}}}"#);
                let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
                stream.write_all(response.as_bytes()).expect("write response");
                stream.flush().expect("flush response");
            }
            requests
        });
        let runtime = Mode2Runtime {
            reader: Some(Transport::OpenAi { url: url.clone(), model: "m".into(), api_key_env: None }),
            judge: Some(JudgeTransport::OpenAi { url, model: "m".into(), api_key_env: None }),
            consolidator: None,
            session_header: Some("x-opencode-session".into()),
            ..Default::default()
        };
        let mut acct = ProviderAccounting::default();
        let out = evaluate_question(
            &runtime,
            Mode2QuestionInput { question: "capital?", gold_answer: "Paris", is_adversarial: false, category: "cat4", as_of: "2024-01-01", session_id: Some("mem-locomo-conv-26") },
            &json!({"status":"ok","passages":[]}),
            &json!({}),
            &mut acct,
        );
        assert!(out.correct, "{:?}", out.judge_reason);
        let requests = server.join().expect("server thread").into_iter().map(|r| r.to_ascii_lowercase()).collect::<Vec<_>>();
        assert_eq!(requests.len(), 2);
        for request in requests {
            assert!(request.contains("user-agent: mem-bench/0.1"), "{request}");
            assert!(request.contains("x-opencode-session: mem-locomo-conv-26"), "{request}");
        }
    }

    #[test]
    fn systemone_request_and_threshold_parsing() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/systemone", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let request = read_http_request(&mut stream);
            let body = r#"{"answers":{"is_correct":{"noul":0.73}},"usage":{"input_tokens":11,"output_tokens":0}}"#;
            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            stream.write_all(response.as_bytes()).expect("write response");
            stream.flush().expect("flush response");
            request
        });
        let runtime = Mode2Runtime {
            reader: None,
            judge: Some(JudgeTransport::OpenAi { url, model: "gemini-decision-1".into(), api_key_env: None }),
            judge_api: "systemone".into(),
            ..Default::default()
        };
        let mut acct = ProviderAccounting::default();
        let out = invoke_judge(
            &runtime,
            &Mode2QuestionInput { question: "capital?", gold_answer: "Paris", is_adversarial: false, category: "cat4", as_of: "2024-01-01", session_id: Some("conv") },
            "Paris",
            &mut acct,
        );
        assert!(out.correct, "{:?}", out);
        assert_eq!(out.reason, "noul=0.730");
        assert_eq!((acct.judge.prompt_tokens, acct.judge.completion_tokens), (11, 0));
        let request = server.join().expect("server").to_ascii_lowercase();
        assert!(request.contains("user-agent: mem-bench/0.1"), "{request}");
        assert!(!request.contains("x-opencode-session"), "{request}");
        assert!(request.contains(r#""type":"noul""#), "{request}");
        assert!(request.contains("question: capital?"), "{request}");
        assert!(!request.contains("reply with exactly one word"), "{request}");
    }

    #[test]
    fn systemone_url_autodetects_and_noul_below_half_is_wrong() {
        assert!(is_systemone_judge("https://example/systemone", "openai"));
        assert!(!is_systemone_judge("https://example/v1/chat/completions", "openai"));
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/systemone", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().expect("accept");
            let _ = read_http_request(&mut stream);
            let body = r#"{"answers":{"is_correct":{"noul":0.49}},"usage":{"input_tokens":3,"output_tokens":0}}"#;
            let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
            stream.write_all(response.as_bytes()).expect("write response");
        });
        let runtime = Mode2Runtime { reader: None, judge: Some(JudgeTransport::OpenAi { url, model: "m".into(), api_key_env: None }), ..Default::default() };
        let mut acct = ProviderAccounting::default();
        let out = invoke_judge(&runtime, &Mode2QuestionInput { question: "q", gold_answer: "g", is_adversarial: false, category: "cat4", as_of: "", session_id: None }, "p", &mut acct);
        assert!(!out.correct);
        assert_eq!(out.verdict, "WRONG");
        server.join().expect("server");
    }

    #[test]
    fn systemone_malformed_response_is_instrumentation_error() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let url = format!("http://{}/systemone", listener.local_addr().expect("addr"));
        let server = std::thread::spawn(move || {
            // Four attempts: a structurally valid but semantically malformed
            // response is retried like any other transient gateway shape.
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().expect("accept");
                let _ = read_http_request(&mut stream);
                let body = r#"{"answers":{}}"#;
                let response = format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{}", body.len(), body);
                stream.write_all(response.as_bytes()).expect("write response");
            }
        });
        let runtime = Mode2Runtime { reader: None, judge: Some(JudgeTransport::OpenAi { url, model: "m".into(), api_key_env: None }), ..Default::default() };
        let mut acct = ProviderAccounting::default();
        let out = invoke_judge(&runtime, &Mode2QuestionInput { question: "q", gold_answer: "g", is_adversarial: false, category: "cat4", as_of: "", session_id: None }, "p", &mut acct);
        assert_eq!(out.verdict, "ERROR");
        assert!(out.error.unwrap().contains("answers.is_correct.noul"));
        server.join().expect("server");
    }

    #[test]
    fn facts_payload_suppresses_empty_fact_abstention_when_passages_exist() {
        let response = serde_json::json!({
            "status":"ok",
            "confidence":"supported",
            "passages":[{"rank":1,"revision":"r1","section":"s","occurred_at":"2023-01-01","citation":"c","text":"evidence"}],
            "abstention_reasons":[]
        });
        let facts = serde_json::json!({
            "status":"insufficient_context",
            "facts":[{"subject":"Melanie","predicate":"count","object":"five","valid_from":"2023-10-30","valid_until":"","status":"active","citations":["c"]}]
        });
        let payload = reader_payload_with_facts("q", "2023-11-01", &response, &serde_json::Value::Null, Some(&facts), None);
        assert!(payload.get("facts_status").is_none(), "raw fact-query insufficiency must not prime reader abstention: {payload}");
        assert!(payload.get("entity_profiles").is_none(), "duplicate grouped facts are omitted");
        assert_eq!(payload["facts"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn facts_payload_preserves_insufficient_status_when_no_passages_exist() {
        let response = serde_json::json!({"status":"insufficient_context","confidence":"","passages":[],"abstention_reasons":["none"]});
        let facts = serde_json::json!({"status":"insufficient_context","facts":[]});
        let payload = reader_payload_with_facts("q", "2023-11-01", &response, &serde_json::Value::Null, Some(&facts), None);
        assert_eq!(payload["facts_status"], "insufficient_context");
    }

    #[test]
    fn full_context_max_words_flag_is_shared_mode2_config() {
        let mut c = cfg();
        let consumed = parse_flag(&mut c, &["--full-context-max-words".into(), "150000".into()], 0).unwrap();
        assert_eq!(consumed, Some(2));
        assert_eq!(c.full_context_max_words, 150000);
        assert!(parse_flag(&mut c, &["--full-context-max-words".into(), "nan".into()], 0).is_err());
    }

}

    // ---- M4-A: profile packing CLI validation + provenance sensitivity ----

    #[test]
    fn profile_token_budget_cli_validation() {
        let mut c = cfg();
        // Range enforcement: above 4096 is a usage error.
        c.profile_token_budget = Some(4097);
        let err = validate_config(&c, "").unwrap_err();
        assert!(err.contains("--profile-token-budget"), "{err}");
        // Boundary values are valid; zero is a meaningful ablation arm.
        c.profile_token_budget = Some(4096);
        assert_eq!(validate_config(&c, "").unwrap().profile_token_budget, 4096);
        c.profile_token_budget = Some(0);
        assert_eq!(validate_config(&c, "").unwrap().profile_token_budget, 0);
        // Unset defaults to 600.
        c.profile_token_budget = None;
        assert_eq!(validate_config(&c, "").unwrap().profile_token_budget, 600);
    }

    #[test]
    fn profile_packing_cli_validation() {
        let mut c = cfg();
        c.profile_packing = "garbage".into();
        let err = validate_config(&c, "").unwrap_err();
        assert!(err.contains("--profile-packing"), "{err}");
        c.profile_packing = "legacy".into();
        assert_eq!(validate_config(&c, "").unwrap().profile_packing, "legacy");
        c.profile_packing = String::new();
        assert_eq!(validate_config(&c, "").unwrap().profile_packing, "core", "default packing is core");
    }

    #[test]
    fn profile_flags_parse_as_mode2_flags() {
        let mut c = cfg();
        let args = vec!["--profile-token-budget".to_string(), "300".to_string(), "--profile-packing".to_string(), "legacy".to_string()];
        assert_eq!(parse_flag(&mut c, &args, 0).unwrap(), Some(2));
        assert_eq!(c.profile_token_budget, Some(300));
        assert_eq!(parse_flag(&mut c, &args, 2).unwrap(), Some(2));
        assert_eq!(c.profile_packing, "legacy");
        // Malformed numeric input fails cleanly.
        let bad = vec!["--profile-token-budget".to_string(), "abc".to_string()];
        assert!(parse_flag(&mut c, &bad, 0).is_err());
    }

    #[test]
    fn search_mode_flags_parse_validate_and_key_provenance() {
        // Parsing: both flags are Mode-2 flags.
        let mut c = cfg();
        let args = vec!["--search-mode".to_string(), "adaptive".to_string(), "--max-tier".to_string(), "L3".to_string()];
        assert_eq!(parse_flag(&mut c, &args, 0).unwrap(), Some(2));
        assert_eq!(parse_flag(&mut c, &args, 2).unwrap(), Some(2));
        assert_eq!(c.search_mode, "adaptive");
        assert_eq!(c.max_tier, "L3");
        let rt = validate_config(&c, "").unwrap();
        assert!(rt.search_adaptive);
        assert_eq!(rt.max_tier.as_deref(), Some("L3"));

        // Validation: max-tier without adaptive is a usage error, bad values fail closed.
        let mut bad = cfg();
        bad.max_tier = "L0".into();
        let err = validate_config(&bad, "").unwrap_err();
        assert!(err.contains("--max-tier requires"), "{err}");
        let mut bad2 = cfg();
        bad2.search_mode = "adaptive".into();
        bad2.max_tier = "L99".into();
        assert!(validate_config(&bad2, "").is_err());
        let mut bad3 = cfg();
        bad3.search_mode = "turbo".into();
        assert!(validate_config(&bad3, "").is_err());
        // Legacy default: no adaptive, no tier.
        let legacy = validate_config(&cfg(), "").unwrap();
        assert!(!legacy.search_adaptive);
        assert_eq!(legacy.max_tier, None);
    }

    #[test]
    fn provenance_fingerprint_reacts_to_search_mode_and_max_tier() {
        let base_rt = validate_config(&cfg(), "some-cache").unwrap();
        let base = crate::checkpoint::fingerprint("locomo", 3, &base_rt, "data");
        // Adaptive mode: disjoint checkpoint namespace.
        let mut ca = cfg();
        ca.search_mode = "adaptive".into();
        let rta = validate_config(&ca, "some-cache").unwrap();
        assert_ne!(base, crate::checkpoint::fingerprint("locomo", 3, &rta, "data"), "checkpoints must never alias across retrieval modes");
        // Tier cap change inside adaptive: disjoint again.
        let mut cb = cfg();
        cb.search_mode = "adaptive".into();
        cb.max_tier = "L2".into();
        let rtb = validate_config(&cb, "some-cache").unwrap();
        assert_ne!(crate::checkpoint::fingerprint("locomo", 3, &rta, "data"), crate::checkpoint::fingerprint("locomo", 3, &rtb, "data"), "checkpoints must never alias across tier caps");
        // Stability: identical config, identical fingerprint.
        let rta2 = validate_config(&ca, "some-cache").unwrap();
        assert_eq!(crate::checkpoint::fingerprint("locomo", 3, &rta, "data"), crate::checkpoint::fingerprint("locomo", 3, &rta2, "data"));
    }

    #[test]
    fn provenance_fingerprint_reacts_to_budget_and_packing_mode() {
        let rt = validate_config(&cfg(), "some-cache").unwrap();
        let base = crate::checkpoint::fingerprint("locomo", 3, &rt, "data");
        // Budget change 600 -> 300: disjoint checkpoint namespace.
        let mut c300 = cfg();
        c300.profile_token_budget = Some(300);
        let rt300 = validate_config(&c300, "some-cache").unwrap();
        let fp300 = crate::checkpoint::fingerprint("locomo", 3, &rt300, "data");
        assert_ne!(base, fp300, "--resume-qa must never silently reuse checkpoints across budgets");
        // Packing mode change core -> legacy: disjoint namespace.
        let mut clegacy = cfg();
        clegacy.profile_packing = "legacy".into();
        let rtlegacy = validate_config(&clegacy, "some-cache").unwrap();
        let fplegacy = crate::checkpoint::fingerprint("locomo", 3, &rtlegacy, "data");
        assert_ne!(base, fplegacy, "--resume-qa must never silently reuse checkpoints across packing modes");
        // Same config twice: stable fingerprint.
        let rt2 = validate_config(&cfg(), "some-cache").unwrap();
        assert_eq!(base, crate::checkpoint::fingerprint("locomo", 3, &rt2, "data"));
    }
