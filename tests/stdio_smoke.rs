//! Regression: MCP stdio transport must answer per-message while stdin stays
//! open (previously responses only flushed after EOF — MCP clients timed out).

use std::io::Write;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::time::{Duration, Instant};

struct Server {
    child: Child,
    stdin: ChildStdin,
    lines: std::sync::mpsc::Receiver<String>,
}

impl Server {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_openrouter-mcp"))
            .env("OPENROUTER_API_KEY", "sk-dummy")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn openrouter-mcp");
        let stdin = child.stdin.take().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            use std::io::BufRead;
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
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn responds_while_stdin_stays_open() {
    let mut srv = Server::spawn();
    let start = Instant::now();

    srv.send(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"0"}}}"#);
    let init = srv.recv(Duration::from_secs(5));
    assert_eq!(init["id"], 1);
    assert!(init["result"]["serverInfo"].is_object());

    srv.send(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#);
    srv.send(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#);
    let list = srv.recv(Duration::from_secs(5));
    assert_eq!(list["id"], 2);
    let tools = list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 19);

    // ping also answers without EOF
    srv.send(r#"{"jsonrpc":"2.0","id":3,"method":"ping"}"#);
    let pong = srv.recv(Duration::from_secs(5));
    assert_eq!(pong["id"], 3);

    assert!(start.elapsed() < Duration::from_secs(10));
    // stdin is still open here — drop closes it and the child exits.
}
