use serde_json::Value;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Class {
    Read,
    Paid,
    Download,
}

impl Class {
    pub fn timeout_ms(self, override_ms: Option<u64>) -> u64 {
        if let Some(ms) = override_ms {
            return ms;
        }
        match self {
            Class::Read => 20_000,
            Class::Download => 120_000,
            Class::Paid => 300_000,
        }
    }
    pub fn idempotent(self) -> bool {
        matches!(self, Class::Read | Class::Download)
    }
}

/// Stable error codes surfaced to MCP clients via `_meta.code`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrCode {
    InvalidInput,
    InvalidCredentials,
    UnsafePath,
    UnsupportedFormat,
    ResourceTooLarge,
    ModelNotFound,
    NotFound,
    RateLimited,
    CreditsExhausted,
    UpstreamHttp,
    UpstreamTimeout,
    UpstreamRefused,
    OutcomeUnknown,
    JobFailed,
    JobStillRunning,
    Internal,
}

impl ErrCode {
    pub fn as_str(self) -> &'static str {
        match self {
            ErrCode::InvalidInput => "INVALID_INPUT",
            ErrCode::InvalidCredentials => "INVALID_CREDENTIALS",
            ErrCode::UnsafePath => "UNSAFE_PATH",
            ErrCode::UnsupportedFormat => "UNSUPPORTED_FORMAT",
            ErrCode::ResourceTooLarge => "RESOURCE_TOO_LARGE",
            ErrCode::ModelNotFound => "MODEL_NOT_FOUND",
            ErrCode::NotFound => "NOT_FOUND",
            ErrCode::RateLimited => "RATE_LIMITED",
            ErrCode::CreditsExhausted => "CREDITS_EXHAUSTED",
            ErrCode::UpstreamHttp => "UPSTREAM_HTTP",
            ErrCode::UpstreamTimeout => "UPSTREAM_TIMEOUT",
            ErrCode::UpstreamRefused => "UPSTREAM_REFUSED",
            ErrCode::OutcomeUnknown => "OUTCOME_UNKNOWN",
            ErrCode::JobFailed => "JOB_FAILED",
            ErrCode::JobStillRunning => "JOB_STILL_RUNNING",
            ErrCode::Internal => "INTERNAL",
        }
    }
}

#[derive(Debug)]
pub struct ToolError {
    pub code: ErrCode,
    pub message: String,
    pub meta: Value,
}

impl ToolError {
    pub fn new(code: ErrCode, message: impl Into<String>) -> Self {
        ToolError {
            code,
            message: message.into(),
            meta: Value::Null,
        }
    }
    pub fn with_meta(mut self, meta: Value) -> Self {
        self.meta = meta;
        self
    }
}

impl std::fmt::Display for ToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code.as_str(), self.message)
    }
}
impl std::error::Error for ToolError {}

pub type Res<T> = Result<T, ToolError>;

const MAX_MESSAGE: usize = 2048;
const MAX_MESSAGE_RAW: usize = MAX_MESSAGE * 4;

/// Redact secrets and long base64 blobs from upstream error text.
pub fn sanitize(message: &str) -> String {
    let mut out = message.chars().take(MAX_MESSAGE_RAW).collect::<String>();
    // Bearer tokens
    let re_bearer = regex_lite_bearer(&mut out);
    let _ = re_bearer;
    // Apply replacements manually (no regex dep): Bearer ..., sk-or-..., sk-..., long base64 runs
    out = replace_bearer(&out);
    out = replace_pattern(&out, "sk-or-v", |s| s.starts_with("sk-or-v"));
    out = replace_long_token(&out);
    out = replace_long_base64(&out);
    if out.chars().count() > MAX_MESSAGE {
        let truncated: String = out.chars().take(MAX_MESSAGE).collect();
        format!("{truncated}…")
    } else {
        out
    }
}

fn replace_bearer(s: &str) -> String {
    // Replace "Bearer <nonspace>" case-insensitively.
    let lower = s.to_lowercase();
    let mut result = String::with_capacity(s.len());
    let mut i = 0;
    let bytes = s.as_bytes();
    while i < bytes.len() {
        if lower[i..].starts_with("bearer ") || lower[i..].starts_with("bearer\t") {
            result.push_str("Bearer [REDACTED]");
            i += 7; // skip "bearer "
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
        } else {
            // copy one char
            let ch_len = s[i..].chars().next().map(|c| c.len_utf8()).unwrap_or(1);
            result.push_str(&s[i..i + ch_len]);
            i += ch_len;
        }
    }
    result
}

fn replace_pattern(s: &str, prefix: &str, _pred: impl Fn(&str) -> bool) -> String {
    // Replace tokens starting with prefix (sk-or-v...) up to whitespace.
    let mut result = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find(prefix) {
        result.push_str(&rest[..pos]);
        let after = &rest[pos..];
        let end = after
            .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ')' || c == ']' || c == '}')
            .unwrap_or(after.len());
        result.push_str("[REDACTED]");
        rest = &after[end..];
    }
    result.push_str(rest);
    result
}

fn replace_long_token(s: &str) -> String {
    // sk- followed by >=20 word/hyphen chars
    let mut result = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(pos) = rest.find("sk-") {
        let after = &rest[pos + 3..];
        let token_len = after
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .count();
        if token_len >= 20 {
            result.push_str(&rest[..pos]);
            result.push_str("[REDACTED]");
            rest = &after[token_len..];
        } else {
            result.push_str(&rest[..pos + 3]);
            rest = after;
        }
    }
    result.push_str(rest);
    result
}

fn replace_long_base64(s: &str) -> String {
    // Long runs of base64-ish chars: first replace data: URLs, then generic runs.
    let mut result = String::with_capacity(s.len());
    let mut rest = s;
    // data URLs
    while let Some(pos) = rest.find("data:") {
        let after = &rest[pos..];
        // find end of the base64 payload: run of [A-Za-z0-9+/=_-] >=64 after a comma
        if let Some(comma) = after.find(',') {
            let payload_start = comma + 1;
            let payload_len = after[payload_start..]
                .chars()
                .take_while(|c| c.is_ascii_alphanumeric() || *c == '+' || *c == '/' || *c == '=' || *c == '_' || *c == '-')
                .count();
            if payload_len >= 64 {
                result.push_str(&rest[..pos]);
                result.push_str("[REDACTED data-url]");
                rest = &after[payload_start + payload_len..];
                continue;
            }
        }
        result.push_str(&rest[..pos + 5]);
        rest = &after[5..];
    }
    result.push_str(rest);
    // generic long base64 runs
    let mut out = String::with_capacity(result.len());
    let mut run = String::new();
    for ch in result.chars() {
        if ch.is_ascii_alphanumeric() || ch == '+' || ch == '/' || ch == '=' || ch == '_' || ch == '-' {
            run.push(ch);
        } else {
            if run.len() >= 256 {
                out.push_str(&format!("[REDACTED {} chars]", run.len()));
            } else {
                out.push_str(&run);
            }
            run.clear();
            out.push(ch);
        }
    }
    if run.len() >= 256 {
        out.push_str(&format!("[REDACTED {} chars]", run.len()));
    } else {
        out.push_str(&run);
    }
    out
}

fn regex_lite_bearer(_s: &mut String) -> bool {
    false
}

/// Build the MCP tool-result error payload.
pub fn error_result(err: &ToolError) -> Value {
    let mut meta = err.meta.clone();
    if let Value::Object(ref mut m) = meta {
        m.insert("code".into(), Value::String(err.code.as_str().into()));
    } else {
        meta = serde_json::json!({ "code": err.code.as_str() });
    }
    serde_json::json!({
        "content": [{ "type": "text", "text": sanitize(&err.message) }],
        "isError": true,
        "_meta": meta,
    })
}

/// Map an upstream HTTP status + parsed error body to a ToolError.
pub fn upstream_error(status: u16, body: &Value, label: &str, retry_after: Option<u64>) -> ToolError {
    let detail = body
        .get("message")
        .and_then(|m| m.as_str())
        .map(sanitize)
        .unwrap_or_else(|| format!("HTTP {status}"));

    let mut meta = serde_json::json!({
        "upstream": {
            "status": status,
            "error_type": body.pointer("/metadata/error_type"),
            "limit_source": body.pointer("/metadata/limit_source"),
        }
    });
    // strip nulls inside upstream
    if let Value::Object(m) = &mut meta {
        if let Some(Value::Object(u)) = m.get_mut("upstream") {
            u.retain(|_, v| !v.is_null());
        }
    }
    if let Some(ms) = retry_after {
        if let Value::Object(m) = &mut meta {
            m.insert(
                "retry_after_seconds".into(),
                Value::from(ms.div_ceil(1000)),
            );
        }
    }

    let mut err = match status {
        401 => {
            let mut e = ToolError::new(ErrCode::InvalidCredentials, format!("{label}: {detail}"));
            if let Value::Object(m) = &mut e.meta {
                m.insert(
                    "suggestions".into(),
                    serde_json::json!(["Check OPENROUTER_API_KEY"]),
                );
            }
            e
        }
        402 => ToolError::new(ErrCode::CreditsExhausted, format!("{label}: {detail}")),
        403 => ToolError::new(ErrCode::UpstreamRefused, format!("{label}: {detail}")),
        404 => {
            let modelish = detail.to_lowercase().contains("model")
                || detail.to_lowercase().contains("endpoint");
            if modelish {
                ToolError::new(
                    ErrCode::ModelNotFound,
                    format!("{label}: {detail}"),
                )
                .with_meta(serde_json::json!({
                    "suggestions": ["Use search_models to find a valid id"]
                }))
            } else {
                ToolError::new(ErrCode::NotFound, format!("{label}: {detail}"))
            }
        }
        413 => ToolError::new(ErrCode::ResourceTooLarge, format!("{label}: {detail}")),
        429 => ToolError::new(ErrCode::RateLimited, format!("{label}: {detail}")),
        408 | 504 | 524 => ToolError::new(ErrCode::UpstreamTimeout, format!("{label}: {detail}")),
        _ => ToolError::new(ErrCode::UpstreamHttp, format!("{label}: {detail}")),
    };
    // merge upstream meta
    if let (Value::Object(a), Value::Object(b)) = (&mut err.meta, &meta) {
        for (k, v) in b {
            a.insert(k.clone(), v.clone());
        }
    } else {
        err.meta = meta;
    }
    if status == 429 || status == 402 {
        if let Value::Object(m) = &mut err.meta {
            m.insert("retryable".into(), Value::Bool(true));
        }
    }
    err
}

/// Pull `error` out of a JSON body: string or object with message/code.
pub fn error_body(json: &Value) -> Option<Value> {
    let err = json.get("error")?;
    if let Some(s) = err.as_str() {
        if s.is_empty() {
            return None;
        }
        return Some(serde_json::json!({ "message": s }));
    }
    if err.is_object() {
        return Some(err.clone());
    }
    None
}
