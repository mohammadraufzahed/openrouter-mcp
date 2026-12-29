//! MCP stdio transport: newline-delimited JSON-RPC 2.0.

use std::io::{BufRead, BufReader, Write};

use serde_json::{json, Value};

use crate::tools::{self, App};

const LATEST_PROTOCOL: &str = "2025-11-25";
const SUPPORTED_PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

fn result(id: Value, value: Value) -> String {
    let msg = json!({ "jsonrpc": "2.0", "id": id, "result": value });
    serde_json::to_string(&msg).unwrap_or_else(|_| "{}".to_string())
}

fn error(id: Value, code: i64, message: impl Into<String>) -> String {
    let msg = json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": { "code": code, "message": message.into() },
    });
    serde_json::to_string(&msg).unwrap_or_else(|_| "{}".to_string())
}

fn parse_error() -> String {
    error(Value::Null, -32700, "Parse error")
}

fn invalid_request(msg: &str) -> String {
    error(Value::Null, -32600, msg)
}

fn method_not_found(id: Value) -> String {
    error(id, -32601, "Method not found")
}

/// Serve MCP over stdin/stdout until EOF.
pub async fn run(app: &App) {
    let stdin = std::io::stdin();
    let mut reader = BufReader::new(stdin.lock());
    let stdout = std::io::stdout();
    let mut writer = stdout.lock();
    let (tx, rx) = smol::channel::unbounded::<String>();

    let mut line = String::new();
    loop {
        line.clear();
        match reader.read_line(&mut line) {
            Ok(0) | Err(_) => break,
            Ok(_) => {}
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(_) => {
                let _ = writeln!(writer, "{}", parse_error());
                let _ = writer.flush();
                continue;
            }
        };
        handle_message(app, msg, &tx);
    }

    // stdin EOF: wait for in-flight tool calls to finish writing responses,
    // then exit. The channel closes once every spawned task drops its sender.
    drop(tx);
    while let Ok(s) = rx.recv().await {
        let _ = writeln!(writer, "{s}");
        let _ = writer.flush();
    }
}

fn handle_message(app: &App, msg: Value, tx: &smol::channel::Sender<String>) {
    let method = msg.get("method").and_then(|m| m.as_str()).unwrap_or("");
    let id = msg.get("id").cloned();
    let is_notification = id.is_none();

    // notifications
    if is_notification {
        if method == "notifications/cancelled" {
            if let Some(rid) = msg.pointer("/params/requestId") {
                let key = rid.as_str().map(String::from).unwrap_or_else(|| rid.to_string());
                app.tasks.cancel(&key);
            }
        }
        // notifications/initialized and unknown notifications: ignore
        return;
    }
    let id = id.unwrap();

    let resp = match method {
        "initialize" => {
            let params = msg.get("params").cloned().unwrap_or(json!({}));
            let requested = params
                .get("protocolVersion")
                .and_then(|v| v.as_str())
                .unwrap_or(LATEST_PROTOCOL);
            let version = if SUPPORTED_PROTOCOLS.contains(&requested) {
                requested
            } else {
                LATEST_PROTOCOL
            };
            result(
                id,
                json!({
                    "protocolVersion": version,
                    "capabilities": {
                        "tools": { "listChanged": false }
                    },
                    "serverInfo": tools::server_info(),
                    "instructions": tools::instructions(),
                }),
            )
        }
        "ping" => result(id, json!({})),
        "tools/list" => {
            let tools: Vec<Value> = tools::tool_defs()
                .iter()
                .map(|t| {
                    json!({
                        "name": t.name,
                        "description": t.description,
                        "inputSchema": t.input_schema,
                    })
                })
                .collect();
            result(id, json!({ "tools": tools }))
        }
        "tools/call" => {
            let params = msg.get("params").cloned().unwrap_or(json!({}));
            let name = params
                .get("name")
                .and_then(|n| n.as_str())
                .unwrap_or("")
                .to_string();
            let arguments = params.get("arguments").cloned().unwrap_or(json!({}));
            if name.is_empty() {
                let _ = tx.try_send(invalid_request("tools/call requires params.name"));
                return;
            }
            let app2 = app.clone();
            let tx2 = tx.clone();
            let id2 = id.clone();
            smol::spawn(async move {
                let out = tools::call_tool(&app2, &name, arguments).await;
                let _ = tx2.try_send(result(id2, out));
            })
            .detach();
            return;
        }
        _ => {
            if msg.get("id").is_none() {
                return; // unreachable
            }
            method_not_found(id)
        }
    };
    let _ = tx.try_send(resp);
}
