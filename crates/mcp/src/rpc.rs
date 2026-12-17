//! A small MCP server over stdio: newline-delimited JSON-RPC 2.0 with `initialize`, `ping`, `tools/list`
//! and `tools/call`. stdout carries only protocol messages; log to stderr.

use serde_json::{json, Value};
use std::io::{BufRead, Write};
use std::panic::{catch_unwind, AssertUnwindSafe};

const SUPPORTED: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];
const MAX_LINE: usize = 4 << 20;

pub trait Handler {
    fn tools(&self) -> Vec<Value>;
    /// `Ok(text)` or `Err(text)`; both go back to the model (an error with `isError: true`).
    fn call(&mut self, name: &str, args: &Value) -> Result<String, String>;
    fn instructions(&self) -> String;
}

fn ok(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}
fn fail(id: &Value, code: i64, msg: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": msg } })
}

/// Handles one message. `None` for notifications (nothing to answer).
pub fn handle(h: &mut dyn Handler, msg: &Value) -> Option<Value> {
    let Some(method) = msg.get("method").and_then(Value::as_str) else {
        // A response from the client: nothing to do (we never send requests). Anything else is not a request.
        return if msg.get("result").is_some() || msg.get("error").is_some() { None } else { Some(fail(msg.get("id").unwrap_or(&Value::Null), -32600, "invalid request")) };
    };
    let Some(id) = msg.get("id").filter(|i| !i.is_null()) else { return None }; // notification
    let params = msg.get("params").cloned().unwrap_or(Value::Null);
    Some(match method {
        "initialize" => {
            let asked = params.get("protocolVersion").and_then(Value::as_str).unwrap_or("");
            let version = if SUPPORTED.contains(&asked) { asked } else { SUPPORTED[0] };
            ok(id, json!({
                "protocolVersion": version,
                "capabilities": { "tools": { "listChanged": false } },
                "serverInfo": { "name": "evolve-drive", "version": env!("CARGO_PKG_VERSION") },
                "instructions": h.instructions(),
            }))
        }
        "ping" => ok(id, json!({})),
        "tools/list" => ok(id, json!({ "tools": h.tools() })),
        "tools/call" => {
            let Some(name) = params.get("name").and_then(Value::as_str) else { return Some(fail(id, -32602, "missing tool name")) };
            let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
            if !args.is_object() {
                return Some(fail(id, -32602, "arguments must be an object"));
            }
            // A tool that is not listed does not exist, whatever the client sends.
            if !h.tools().iter().any(|t| t["name"] == name) {
                return Some(fail(id, -32602, &format!("unknown tool '{name}'")));
            }
            // A bug or a hostile reply must not end the session: a panic becomes an error for this call only.
            let (text, is_error) = match catch_unwind(AssertUnwindSafe(|| h.call(name, &args))) {
                Ok(Ok(t)) => (t, false),
                Ok(Err(t)) => (t, true),
                Err(_) => ("internal error: this tool call failed unexpectedly (details are in the server's log). The server is still running; nothing from this call was kept. Try again, or try something smaller.".to_string(), true),
            };
            ok(id, json!({ "content": [{ "type": "text", "text": text }], "isError": is_error }))
        }
        _ => fail(id, -32601, &format!("method not found: {method}")),
    })
}

/// One input line, at most `cap` bytes kept. A longer line is read to its end without being stored (`.1` is true).
/// `None` at end of input.
fn read_capped(r: &mut impl BufRead, cap: usize) -> std::io::Result<Option<(Vec<u8>, bool)>> {
    let (mut buf, mut over, mut any) = (Vec::new(), false, false);
    loop {
        let chunk = r.fill_buf()?;
        if chunk.is_empty() {
            return Ok(if any { Some((buf, over)) } else { None });
        }
        any = true;
        let nl = chunk.iter().position(|b| *b == b'\n');
        let (used, body) = match nl {
            Some(i) => (i + 1, &chunk[..i]),
            None => (chunk.len(), chunk),
        };
        if !over {
            if buf.len() + body.len() > cap {
                over = true;
                buf = Vec::new();
            } else {
                buf.extend_from_slice(body);
            }
        }
        r.consume(used);
        if nl.is_some() {
            return Ok(Some((buf, over)));
        }
    }
}

/// Reads messages until end of input. A bad line (not JSON, not UTF-8, too long, not a request) is answered with
/// an error with id null and the server keeps going. Returns when stdin closes.
pub fn serve(h: &mut dyn Handler, input: impl BufRead, mut out: impl Write) -> std::io::Result<()> {
    let mut input = input;
    while let Some((line, over)) = read_capped(&mut input, MAX_LINE)? {
        if over {
            send(&mut out, &fail(&Value::Null, -32600, "message too large (over 4 MB); it was skipped"))?;
            continue;
        }
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        let reply = match serde_json::from_slice::<Value>(&line) {
            Err(_) => Some(fail(&Value::Null, -32700, "parse error")),
            Ok(Value::Array(_)) => Some(fail(&Value::Null, -32600, "batches are not supported")),
            Ok(v @ Value::Object(_)) => handle(h, &v),
            Ok(_) => Some(fail(&Value::Null, -32600, "invalid request")),
        };
        if let Some(r) = reply {
            send(&mut out, &r)?;
        }
    }
    Ok(())
}

fn send(out: &mut impl Write, v: &Value) -> std::io::Result<()> {
    out.write_all(v.to_string().as_bytes())?;
    out.write_all(b"\n")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Echo;
    impl Handler for Echo {
        fn tools(&self) -> Vec<Value> {
            vec![json!({ "name": "echo" })]
        }
        fn call(&mut self, _: &str, a: &Value) -> Result<String, String> {
            a["x"].as_str().map(str::to_string).ok_or_else(|| "need x".to_string())
        }
        fn instructions(&self) -> String {
            "hi".into()
        }
    }

    fn run(lines: &str) -> Vec<Value> {
        let mut out = Vec::new();
        serve(&mut Echo, lines.as_bytes(), &mut out).unwrap();
        String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    #[test]
    fn protocol_basics() {
        let r = run(concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#, "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#, "\n",
            r#"{"jsonrpc":"2.0","id":"a","method":"ping"}"#, "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/list"}"#, "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"echo","arguments":{"x":"yo"}}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"echo","arguments":{}}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"nope","arguments":{}}}"#, "\n",
            r#"{"jsonrpc":"2.0","id":7,"method":"resources/list"}"#, "\n",
            "not json\n",
        ));
        assert_eq!(r.len(), 8, "the notification gets no answer");
        assert_eq!(r[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(r[1]["id"], "a");
        assert_eq!(r[2]["result"]["tools"][0]["name"], "echo");
        assert_eq!(r[3]["result"]["content"][0]["text"], "yo");
        assert_eq!(r[3]["result"]["isError"], false);
        assert_eq!(r[4]["result"]["isError"], true);
        assert_eq!(r[5]["error"]["code"], -32602);
        assert_eq!(r[6]["error"]["code"], -32601);
        assert_eq!(r[7]["error"]["code"], -32700);
    }

    fn run_bytes(input: &[u8]) -> Vec<Value> {
        let mut out = Vec::new();
        serve(&mut Echo, input, &mut out).unwrap();
        String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    #[test]
    fn bad_lines_do_not_end_the_server() {
        let ping = br#"{"jsonrpc":"2.0","id":9,"method":"ping"}"#;
        let mut input: Vec<u8> = Vec::new();
        input.extend_from_slice(b"\xff\xfe not utf-8\n"); // invalid UTF-8
        input.extend_from_slice(b"{\"jsonrpc\":\"2.0\",\"id\":1,\n"); // cut off
        input.extend_from_slice(b"42\n[1]\n\"x\"\n{}\n"); // valid JSON that is not a request
        input.extend_from_slice(&vec![b'a'; MAX_LINE + 10]); // far too long, never stored whole
        input.extend_from_slice(b"\n");
        input.extend_from_slice(ping);
        input.extend_from_slice(b"\n");
        let r = run_bytes(&input);
        let codes: Vec<i64> = r.iter().map(|v| v["error"]["code"].as_i64().unwrap_or(0)).collect();
        assert_eq!(codes, [-32700, -32700, -32600, -32600, -32600, -32600, -32600, 0], "{r:?}");
        assert!(r.iter().take(7).all(|v| v["id"].is_null()));
        assert_eq!(r[7]["id"], 9, "the next valid request is still answered");
        assert!(r[7]["result"].is_object());
    }

    #[test]
    fn a_panic_in_a_tool_is_an_error_for_that_call_only() {
        struct Boom;
        impl Handler for Boom {
            fn tools(&self) -> Vec<Value> {
                vec![json!({ "name": "boom" })]
            }
            fn call(&mut self, _: &str, _: &Value) -> Result<String, String> {
                panic!("hostile data")
            }
            fn instructions(&self) -> String {
                String::new()
            }
        }
        let mut out = Vec::new();
        let input = concat!(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"boom","arguments":{}}}"#, "\n", r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#, "\n");
        serve(&mut Boom, input.as_bytes(), &mut out).unwrap();
        let r: Vec<Value> = String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["result"]["isError"], true);
        assert!(r[0]["result"]["content"][0]["text"].as_str().unwrap().contains("internal error"));
        assert!(r[1]["result"].is_object());
    }

    #[test]
    fn unknown_protocol_version_gets_ours() {
        let r = run("{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"1999-01-01\"}}\n");
        assert_eq!(r[0]["result"]["protocolVersion"], "2025-06-18");
    }
}
