//! Regression: MCP stdio transport must answer per-message while stdin stays
//! open (previously responses only flushed after EOF — MCP clients timed out).
//! Also covers tools/call dispatch end-to-end: a tools/call must produce SOME
//! response within a timeout, and with OPENROUTER_BASE_URL pointed at a local
//! listener we assert a real HTTP request is attempted (zero-TCP deadlock).

use std::io::{BufRead, Write};
use std::net::TcpListener;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Server {
    fn spawn_with(extra_env: &[(&str, String)]) -> Self {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_openrouter-mcp"));
        cmd.env("OPENROUTER_API_KEY", "sk-dummy")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().expect("spawn openrouter-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            let mut reader = std::io::BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) | Err(_) => break,
                    Ok(_) => {
                        if tx.send(line.trim_end().to_string()).is_err() {
                            break;
                        }
                    }
                }
            }
        });
        Server { child, stdin, lines: rx }
    }

    fn spawn() -> Self {
        Self::spawn_with(&[])
    }

    fn send(&mut self, msg: &str) {
        writeln!(self.stdin, "{msg}").unwrap();
        self.stdin.flush().unwrap();
    }

    /// Next stdout line within `timeout`; panics on timeout.
    fn recv(&self, timeout: Duration) -> serde_json::Value {
        let line = self
            .lines
            .recv_timeout(timeout)
            .expect("timed out waiting for response (stdin still open)");
        serde_json::from_str(&line).expect("response is not JSON")
    }

    /// tools/call; returns the raw content[0].text (JSON for ok results,
    /// plain text for errors — either proves dispatch produced a response).
    fn call_tool_text(&mut self, id: u64, name: &str, arguments: &str) -> String {
        let msg = format!(
            r#"{{"jsonrpc":"2.0","id":{id},"method":"tools/call","params":{{"name":"{name}","arguments":{arguments}}}}}"#
        );
        self.send(&msg);
        let resp = self.recv(Duration::from_secs(15));
        assert_eq!(resp["id"], id);
        assert!(resp["result"].is_object() || resp["error"].is_object());
        resp["result"]["content"][0]["text"]
            .as_str()
            .unwrap_or("")
            .to_string()
    }

    /// tools/call and return the parsed JSON inside content[0].text.
    /// Panics if the tool returned an error/plain-text result.
    fn call_tool(&mut self, id: u64, name: &str, arguments: &str) -> serde_json::Value {
        let text = self.call_tool_text(id, name, arguments);
        serde_json::from_str(&text).expect("tool result text is JSON")
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn handshake(srv: &mut Server) {
    srv.send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#);
    let init = srv.recv(Duration::from_secs(5));
    assert_eq!(init["id"], 1);
    assert!(init["result"]["serverInfo"].is_object());
    srv.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
}

#[test]
fn responds_while_stdin_stays_open() {
    let mut srv = Server::spawn();
    let start = Instant::now();
    handshake(&mut srv);

    srv.send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    let list = srv.recv(Duration::from_secs(5));
    assert_eq!(list["id"], 2);
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 19);

    srv.send(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#);
    let pong = srv.recv(Duration::from_secs(5));
    assert_eq!(pong["id"], 3);

    assert!(start.elapsed() < Duration::from_secs(10));
    // stdin is still open here — drop closes it and the child exits.
}

/// Minimal HTTP/1.1 stub: answers every request with a fixed JSON body and
/// counts how many requests arrived.
struct StubHttp {
    url: String,
    hits: std::sync::Arc<std::sync::atomic::AtomicUsize>,
}

impl StubHttp {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let hits = std::sync::Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let hits2 = hits.clone();
        // listener moved into the accept thread; kept alive by 'static spawn.
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { break };
                hits2.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                // read request headers (and any body) — tools calls only need
                // the connection accepted; respond regardless.
                let mut buf = [0u8; 8192];
                let _ = std::io::Read::read(&mut s, &mut buf);
                let body = br#"{"data":[],"object":"list"}"#;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    body.len()
                );
                let _ = s.write_all(resp.as_bytes());
                let _ = s.write_all(body);
            }
        });
        StubHttp {
            url: format!("http://127.0.0.1:{port}"),
            hits,
        }
    }
}

#[test]
fn tools_call_dispatches_and_gets_response() {
    // search_models hits catalog.ensure() -> GET {base}/models. Point the
    // server at a local stub: a response proves dispatch + HTTP actually ran.
    let stub = StubHttp::start();
    let state = std::env::temp_dir().join(format!("ormcp-test-{}", std::process::id()));
    let mut srv = Server::spawn_with(&[
        ("OPENROUTER_BASE_URL", stub.url.clone()),
        ("OPENROUTER_STATE_DIR", state.to_string_lossy().to_string()),
    ]);
    handshake(&mut srv);

    let out = srv.call_tool(2, "search_models", r#"{"query":"whisper"}"#);
    // catalog fetch returned empty list -> search yields an object with models
    assert!(out.get("models").is_some(), "unexpected result: {out}");
    assert!(
        stub.hits.load(std::sync::atomic::Ordering::SeqCst) > 0,
        "expected at least one HTTP request to the stub upstream"
    );

    // validate_model goes through the same dispatch path
    let out2 = srv.call_tool(3, "validate_model", r#"{"model":"openai/whisper-1"}"#);
    assert!(out2.get("valid").is_some() || out2.get("model").is_some(), "unexpected: {out2}");

    let _ = std::fs::remove_dir_all(&state);
}

#[test]
fn tools_call_error_path_responds_fast() {
    // No listener: upstream connect fails fast (connection refused on a
    // closed port) — tools/call must still return a JSON-RPC response.
    // Reserve a port by binding then dropping it.
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let state = std::env::temp_dir().join(format!("ormcp-test-err-{}", std::process::id()));
    let mut srv = Server::spawn_with(&[
        ("OPENROUTER_BASE_URL", format!("http://127.0.0.1:{port}")),
        ("OPENROUTER_STATE_DIR", state.to_string_lossy().to_string()),
    ]);
    handshake(&mut srv);

    // validate_model with an invalid model arg errors before any network;
    // the tool error surfaces as a text content block — a response either way.
    let text = srv.call_tool_text(2, "validate_model", r#"{}"#);
    assert!(!text.is_empty());

    let _ = std::fs::remove_dir_all(&state);
}
