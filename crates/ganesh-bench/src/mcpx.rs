//! Shared stdio JSON-RPC client for the ganesh-mcp bridge, used by both the
//! lifecycle gate and the generic lifecheck scenario runner so REST/MCP
//! parity is asserted against the real adapter.

use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Write};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::Duration;

fn sibling_binary(name: &str) -> std::path::PathBuf {
    let exe = std::env::current_exe().unwrap();
    exe.parent().unwrap().join(name)
}

pub struct Mcp {
    child: Child,
    stdin: std::process::ChildStdin,
    rx: mpsc::Receiver<String>,
    id: u64,
}

impl Mcp {
    pub fn spawn(rest: &str, key: &str) -> Mcp {
        let mut child = Command::new(sibling_binary("ganesh-mcp"))
            .env("GANESH_REST_URL", rest)
            .env("GANESH_API_KEY", key)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn ganesh-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                match line {
                    Ok(l) => {
                        if tx.send(l).is_err() {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
        });
        let mut m = Mcp { child, stdin, rx, id: 0 };
        m.call("initialize", json!({"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"lifecycle","version":"0"}}));
        m.notify("notifications/initialized");
        m
    }
    fn notify(&mut self, method: &str) {
        let msg = json!({"jsonrpc":"2.0","method":method});
        let _ = writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap());
        let _ = self.stdin.flush();
    }
    fn call(&mut self, method: &str, params: Value) -> Option<Value> {
        self.id += 1;
        let id = self.id;
        let msg = json!({"jsonrpc":"2.0","id":id,"method":method,"params":params});
        writeln!(self.stdin, "{}", serde_json::to_string(&msg).unwrap()).ok()?;
        self.stdin.flush().ok()?;
        loop {
            let line = self.rx.recv_timeout(Duration::from_secs(30)).ok()?;
            let v: Value = serde_json::from_str(&line).ok()?;
            if v.get("id").and_then(Value::as_u64) == Some(id) {
                return v.get("result").cloned();
            }
        }
    }
    pub fn search(&mut self, query: &str, as_of: Option<&str>) -> Value {
        let mut args = json!({"query": query});
        if let Some(d) = as_of {
            args["as_of"] = json!(d);
        }
        let res = self.call("tools/call", json!({"name":"search_context","arguments":args}));
        match res {
            Some(r) => {
                let text = r.pointer("/content/0/text").and_then(Value::as_str).unwrap_or("");
                serde_json::from_str(text).unwrap_or(json!({"status":"mcp_decode_error","raw":text}))
            }
            None => json!({"status":"mcp_error"}),
        }
    }
    /// Generic tool invocation — used by the handoff gate for the M3 tool set.
    /// Returns the decoded JSON payload, or an error-shaped value.
    pub fn tool(&mut self, name: &str, args: Value) -> Value {
        let res = self.call("tools/call", json!({"name":name,"arguments":args}));
        match res {
            Some(r) => {
                let text = r.pointer("/content/0/text").and_then(Value::as_str).unwrap_or("").to_string();
                let err = r.get("isError").and_then(Value::as_bool).unwrap_or(false);
                if err {
                    json!({"status":"error","raw":text})
                } else {
                    serde_json::from_str(&text).unwrap_or(json!({"status":"mcp_decode_error","raw":text}))
                }
            }
            None => json!({"status":"mcp_error"}),
        }
    }
    pub fn open(&mut self, token: &str) -> Value {
        let res = self.call("tools/call", json!({"name":"open_citation","arguments":{"citation":token}}));
        match res {
            Some(r) => {
                let text = r.pointer("/content/0/text").and_then(Value::as_str).unwrap_or("").to_string();
                let err = r.get("isError").and_then(Value::as_bool).unwrap_or(false);
                if err {
                    json!({"status":"error","raw":text})
                } else {
                    serde_json::from_str(&text).unwrap_or(json!({"status":"mcp_decode_error","raw":text}))
                }
            }
            None => json!({"status":"mcp_error"}),
        }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        let _ = self.child.kill();
    }
}
