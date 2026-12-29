use std::sync::Arc;
use std::time::{Duration, Instant};

use futures_util::StreamExt;
use serde_json::{json, Value};

use crate::config::{Config, Shared, MIB};
use crate::error::{error_body, sanitize, upstream_error, Class, ErrCode, Res, ToolError};
use crate::media::read_capped_bytes;

const MAX_RETRIES: u32 = 2;
const MAX_RETRY_AFTER_MS: u64 = 30_000;
const MAX_SSE_LINE_CHARS: usize = 1024 * 1024;
const MAX_SSE_BYTES: u64 = 64 * MIB;

const NOT_SENT: &[&str] = &[
    "ECONNREFUSED",
    "ENOTFOUND",
    "EAI_AGAIN",
    "ConnectionRefused",
    "FailedToOpenSocket",
];

fn is_not_sent(e: &reqwest::Error) -> bool {
    let s = e.to_string();
    NOT_SENT.iter().any(|k| s.contains(k)) || e.is_connect()
}

fn retry_after_ms(headers: &reqwest::header::HeaderMap) -> Option<u64> {
    let raw = headers.get("retry-after")?.to_str().ok()?;
    let secs: u64 = raw.trim().parse().ok()?;
    Some(secs.saturating_mul(1000))
}

fn upstream_ok(body: &Value, allow_error_field: bool) -> Res<()> {
    if allow_error_field {
        return Ok(());
    }
    if let Some(err) = error_body(body) {
        let status = err
            .get("code")
            .and_then(|c| c.as_i64())
            .filter(|c| *c >= 400 && *c < 600)
            .map(|c| c as u16)
            .unwrap_or(502);
        return Err(upstream_error(
            status,
            &err,
            "request",
            None,
        ));
    }
    Ok(())
}

fn timeout_err(label: &str, path: &str) -> ToolError {
    ToolError::new(
        ErrCode::UpstreamTimeout,
        format!("{label}: no response after the upstream timeout."),
    )
    .with_meta(json!({
        "retryable": true,
        "upstream": { "path": path }
    }))
}

fn http_err(label: &str, status: u16, body: &Value, retry_after: Option<u64>) -> ToolError {
    let mut e = upstream_error(status, body, label, retry_after);
    if status >= 500 {
        if let Value::Object(m) = &mut e.meta {
            m.insert("retryable".into(), Value::Bool(true));
        }
    }
    e
}


pub struct Upstream {
    cfg: Arc<Config>,
    shared: Arc<Shared>,
    client: reqwest::Client,
    referer: &'static str,
    title: &'static str,
}

impl Upstream {
    pub fn new(cfg: Arc<Config>, shared: Arc<Shared>) -> Res<Self> {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(600))
            .redirect(reqwest::redirect::Policy::limited(5))
            .build()
            .map_err(|e| ToolError::new(ErrCode::Internal, e.to_string()))?;
        Ok(Upstream {
            cfg,
            shared,
            client,
            referer: "https://github.com/stabgan/openrouter-mcp-multimodal",
            title: "openrouter-mcp-multimodal",
        })
    }


    fn url(&self, path: &str) -> String {
        format!("{}{}", self.cfg.base_url.trim_end_matches('/'), path)
    }

    fn headers(&self) -> reqwest::header::HeaderMap {
        let mut h = reqwest::header::HeaderMap::new();
        h.insert(
            reqwest::header::AUTHORIZATION,
            format!("Bearer {}", self.cfg.api_key).parse().unwrap_or_else(|_| {
                reqwest::header::HeaderValue::from_static("Bearer ")
            }),
        );
        if let Ok(v) = self.referer.parse() {
            h.insert("HTTP-Referer", v);
        }
        if let Ok(v) = self.title.parse() {
            h.insert("X-OpenRouter-Title", v);
        }
        if let Ok(v) = format!("openrouter-mcp-multimodal/{}", crate::VERSION).parse() {
            h.insert(reqwest::header::USER_AGENT, v);
        }
        h
    }

    /// Generic JSON call with retries. `path` is like "/chat/completions".
    pub async fn call_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        class: Class,
        timeout_ms: Option<u64>,
        label: &str,
    ) -> Res<Value> {
        let timeout = class.timeout_ms(timeout_ms);
        let attempts = if class.idempotent() { MAX_RETRIES + 1 } else { 1 };
        let mut last_err: Option<ToolError> = None;
        for attempt in 0..attempts {
            if attempt > 0 {
                let backoff = retry_backoff(attempt - 1, last_err.as_ref());
                smol::Timer::after(Duration::from_millis(backoff)).await;
            }
            match self
                .once_json(method, path, body, timeout, class, label)
                .await
            {
                Ok(v) => return Ok(v),
                Err(e) => {
                    let retryable = match &e.meta {
                        Value::Object(m) => m.get("retryable").and_then(|v| v.as_bool()).unwrap_or(false),
                        _ => false,
                    };
                    let may_retry = attempt + 1 < attempts
                        && (retryable
                            || matches!(e.code, ErrCode::UpstreamRefused) && false);
                    if may_retry {
                        last_err = Some(e);
                        continue;
                    }
                    return Err(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| ToolError::new(ErrCode::Internal, "request failed")))
    }

    async fn once_json(
        &self,
        method: &str,
        path: &str,
        body: Option<&Value>,
        timeout: u64,
        class: Class,
        label: &str,
    ) -> Res<Value> {
        let url = self.url(path);
        let req = match method {
            "GET" => self.client.get(&url),
            _ => self.client.post(&url).json(body.unwrap_or(&Value::Null)),
        };
        let req = req.headers(self.headers());
        let started = Instant::now();
        let res = match req.timeout(Duration::from_millis(timeout)).send().await {
            Ok(r) => r,
            Err(e) => {
                let meta_path = path.to_string();
                if e.is_timeout() {
                    return Err(timeout_err(label, &meta_path));
                }
                let code = if is_not_sent(&e) {
                    ErrCode::UpstreamRefused
                } else {
                    ErrCode::UpstreamHttp
                };
                let mut err = ToolError::new(code, format!("{label}: {}", sanitize(&e.to_string())));
                if let Value::Object(m) = &mut err.meta {
                    m.insert("retryable".into(), Value::Bool(class.idempotent()));
                    m.insert("upstream".into(), json!({ "path": meta_path }));
                }
                return Err(err);
            }
        };
        let status = res.status().as_u16();
        let headers = res.headers().clone();
        let raw = read_capped_bytes(res, 16 * MIB).await.map_err(|e| {
            ToolError::new(e.code, format!("{label}: {}", e.message))
        })?;
        let parsed: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
        if !(200..300).contains(&status) {
            let body = if parsed.is_null() {
                json!({ "message": String::from_utf8_lossy(&raw[..raw.len().min(500)]) })
            } else {
                parsed.clone()
            };
            let ra = retry_after_ms(&headers);
            let mut e = http_err(label, status, &body, ra);
            if let Value::Object(m) = &mut e.meta {
                if let Some(Value::Object(uo)) = m.get_mut("upstream") {
                    uo.insert("path".into(), Value::String(path.to_string()));
                }
            }
            return Err(e);
        }
        if parsed.is_null() {
            return Err(ToolError::new(
                ErrCode::UpstreamHttp,
                format!("{label}: response was not valid JSON."),
            ));
        }
        if let Err(e) = upstream_ok(&parsed, false) {
            let mut e2 = e;
            if let Value::Object(m) = &mut e2.meta {
                m.insert("retryable".into(), Value::Bool(false));
            }
            return Err(e2);
        }
        // record spend from usage.cost when present
        if let Some(cost) = parsed.pointer("/usage/cost").and_then(|c| c.as_f64()) {
            self.shared.add_spend(cost);
            let _ = cost;
        }
        let _ = started;
        Ok(parsed)
    }

    /// Raw bytes call (binary responses like /audio/speech, /videos/{id}/content).
    pub async fn call_bytes(
        &self,
        path: &str,
        body: Option<&Value>,
        class: Class,
        timeout_ms: Option<u64>,
        max_bytes: u64,
        label: &str,
    ) -> Res<(Vec<u8>, String)> {
        let timeout = class.timeout_ms(timeout_ms);
        let url = self.url(path);
        let req = match body {
            Some(b) => self.client.post(&url).json(b),
            None => self.client.get(&url),
        };
        let res = req
            .headers(self.headers())
            .timeout(Duration::from_millis(timeout))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    timeout_err(label, path)
                } else {
                    ToolError::new(
                        ErrCode::UpstreamHttp,
                        format!("{label}: {}", sanitize(&e.to_string())),
                    )
                }
            })?;
        let status = res.status().as_u16();
        let mime = res
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("application/octet-stream")
            .to_string();
        let bytes = read_capped_bytes(res, max_bytes).await.map_err(|e| {
            ToolError::new(e.code, format!("{label}: {}", e.message))
        })?;
        if !(200..300).contains(&status) {
            let body: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                json!({ "message": String::from_utf8_lossy(&bytes[..bytes.len().min(500)]) })
            });
            return Err(http_err(label, status, &body, None));
        }
        Ok((bytes, mime))
    }

    /// SSE streaming call for chat completions. Returns accumulated chunks.
    pub async fn stream_chat(
        &self,
        path: &str,
        body: &Value,
        timeout_ms: u64,
    ) -> Res<StreamResult> {
        let url = self.url(path);
        let res = self
            .client
            .post(&url)
            .headers(self.headers())
            .header("Accept", "text/event-stream")
            .json(body)
            .timeout(Duration::from_millis(timeout_ms))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    timeout_err("stream", path)
                } else {
                    ToolError::new(
                        ErrCode::UpstreamHttp,
                        format!("stream failed: {}", sanitize(&e.to_string())),
                    )
                }
            })?;
        let status = res.status().as_u16();
        if !(200..300).contains(&status) {
            let bytes = read_capped_bytes(res, 1024 * 1024).await.unwrap_or_default();
            let body: Value = serde_json::from_slice(&bytes).unwrap_or_else(|_| {
                json!({ "message": String::from_utf8_lossy(&bytes[..bytes.len().min(500)]) })
            });
            return Err(http_err("stream", status, &body, None));
        }
        let mut stream = res.bytes_stream();
        let mut buf: Vec<u8> = Vec::new();
        let mut total = 0u64;
        let mut event_data: Vec<String> = Vec::new();
        let mut chunks: Vec<Value> = Vec::new();

        let dispatch = |data: &mut Vec<String>, chunks: &mut Vec<Value>| {
            if data.is_empty() {
                return;
            }
            let joined = data.join("\n");
            data.clear();
            let joined = joined.trim();
            if joined == "[DONE]" || joined.is_empty() {
                return;
            }
            if let Ok(v) = serde_json::from_str::<Value>(joined) {
                chunks.push(v);
            }
        };

        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| {
                ToolError::new(ErrCode::UpstreamHttp, format!("stream read: {e}"))
            })?;
            total += chunk.len() as u64;
            if total > MAX_SSE_BYTES {
                return Err(ToolError::new(
                    ErrCode::ResourceTooLarge,
                    "SSE stream exceeded 64 MiB.",
                ));
            }
            buf.extend_from_slice(&chunk);
            while let Some(pos) = buf.iter().position(|&b| b == b'\n' || b == b'\r') {
                let line_bytes: Vec<u8> = buf.drain(..=pos).collect();
                // consume a following \n after \r for CRLF
                if line_bytes[line_bytes.len() - 1] == b'\r'
                    && buf.first() == Some(&b'\n')
                {
                    buf.remove(0);
                }
                let text = String::from_utf8_lossy(&line_bytes[..line_bytes.len() - 1]).to_string();
                let text = text.trim_end_matches('\r').to_string();
                if text.is_empty() {
                    dispatch(&mut event_data, &mut chunks);
                    continue;
                }
                if text.starts_with(':') {
                    continue; // comment
                }
                if let Some(rest) = text.strip_prefix("data:") {
                    // keep the raw payload; SSE joins multiple data: lines with \n
                    event_data.push(rest.strip_prefix(' ').unwrap_or(rest).to_string());
                }
                if event_data.iter().map(|d| d.len()).sum::<usize>() > MAX_SSE_LINE_CHARS {
                    return Err(ToolError::new(
                        ErrCode::ResourceTooLarge,
                        "SSE data exceeded 1 MiB.",
                    ));
                }
            }
        }
        dispatch(&mut event_data, &mut chunks);
        Ok(StreamResult { chunks })
    }

    /// Multipart form POST returning parsed JSON (used by /audio/transcriptions).
    pub async fn post_multipart(
        &self,
        path: &str,
        body: Vec<u8>,
        content_type: &str,
        class: Class,
        max_bytes: u64,
        label: &str,
    ) -> Res<Value> {
        let timeout = class.timeout_ms(None);
        let url = self.url(path);
        let res = self
            .client
            .post(&url)
            .headers(self.headers())
            .header(reqwest::header::CONTENT_TYPE, content_type)
            .body(body)
            .timeout(Duration::from_millis(timeout))
            .send()
            .await
            .map_err(|e| {
                if e.is_timeout() {
                    timeout_err(label, path)
                } else {
                    ToolError::new(
                        ErrCode::UpstreamHttp,
                        format!("{label}: {}", sanitize(&e.to_string())),
                    )
                }
            })?;
        let status = res.status().as_u16();
        let raw = read_capped_bytes(res, max_bytes).await?;
        let parsed: Value = serde_json::from_slice(&raw).unwrap_or_else(|_| {
            json!({ "message": String::from_utf8_lossy(&raw[..raw.len().min(500)]) })
        });
        if !(200..300).contains(&status) {
            return Err(http_err(label, status, &parsed, None));
        }
        Ok(parsed)
    }

    pub async fn get(&self, path: &str, label: &str) -> Res<Value> {
        self.call_json("GET", path, None, Class::Read, None, label).await
    }

    pub async fn post(&self, path: &str, body: &Value, class: Class, label: &str) -> Res<Value> {
        self.call_json("POST", path, Some(body), class, None, label).await
    }
}

pub struct StreamResult {
    pub chunks: Vec<Value>,
}

fn retry_backoff(attempt: u32, last: Option<&ToolError>) -> u64 {
    if let Some(e) = last {
        if let Value::Object(m) = &e.meta {
            if let Some(ra) = m.get("retry_after_seconds").and_then(|v| v.as_u64()) {
                return (ra * 1000).min(MAX_RETRY_AFTER_MS);
            }
        }
    }
    500 * (attempt as u64 + 1)
}

/// Accumulate SSE chat chunks into a chat-completion-like object.
pub fn assemble_stream(chunks: &[Value]) -> Value {
    let mut content = String::new();
    let mut reasoning = String::new();
    let mut tool_calls: Vec<Value> = Vec::new();
    let mut finish_reason: Option<String> = None;
    let mut usage = Value::Null;
    let mut model: Option<String> = None;
    let mut id: Option<String> = None;
    for chunk in chunks {
        if let Some(c) = chunk.get("choices").and_then(|c| c.get(0)) {
            if let Some(delta) = c.get("delta") {
                if let Some(t) = delta.get("content").and_then(|t| t.as_str()) {
                    content.push_str(t);
                }
                if let Some(t) = delta.get("reasoning").and_then(|t| t.as_str()) {
                    reasoning.push_str(t);
                }
                if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                    for tc in tcs {
                        // merge by index
                        let idx = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                        while tool_calls.len() <= idx {
                            tool_calls.push(json!({ "id": "", "type": "function", "function": {"name":"","arguments":""} }));
                        }
                        let slot = &mut tool_calls[idx];
                        if let Some(i) = tc.get("id").and_then(|v| v.as_str()) {
                            if !i.is_empty() {
                                slot["id"] = json!(i);
                            }
                        }
                        if let Some(f) = tc.get("function") {
                            if let Some(n) = f.get("name").and_then(|v| v.as_str()) {
                                slot["function"]["name"] = json!(n);
                            }
                            if let Some(a) = f.get("arguments").and_then(|v| v.as_str()) {
                                let cur = slot["function"]["arguments"].as_str().unwrap_or("").to_string();
                                slot["function"]["arguments"] = json!(format!("{cur}{a}"));
                            }
                        }
                    }
                }
            }
            if let Some(fr) = c.get("finish_reason").and_then(|f| f.as_str()) {
                finish_reason = Some(fr.to_string());
            }
        }
        if let Some(u) = chunk.get("usage") {
            if !u.is_null() {
                usage = u.clone();
            }
        }
        if let Some(m) = chunk.get("model").and_then(|m| m.as_str()) {
            model = Some(m.to_string());
        }
        if let Some(i) = chunk.get("id").and_then(|i| i.as_str()) {
            id = Some(i.to_string());
        }
    }
    let mut message = json!({ "role": "assistant" });
    if !content.is_empty() {
        message["content"] = json!(content);
    }
    if !reasoning.is_empty() {
        message["reasoning"] = json!(reasoning);
    }
    if !tool_calls.is_empty() {
        message["tool_calls"] = Value::Array(tool_calls);
    }
    json!({
        "id": id.unwrap_or_else(|| format!("chatcmpl-{}", crate::media::uuid_suffix())),
        "object": "chat.completion",
        "created": chrono_now(),
        "model": model.unwrap_or_default(),
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": finish_reason.unwrap_or_else(|| "stop".to_string()),
        }],
        "usage": usage,
    })
}

fn chrono_now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
