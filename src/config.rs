use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::Value;

use crate::error::{ErrCode, Res, ToolError};

pub const MIB: u64 = 1024 * 1024;

#[derive(Clone)]
pub struct Config {
    pub api_key: String,
    pub base_url: String,
    pub default_model: String,
    pub output_root: PathBuf,
    pub input_root: PathBuf,
    pub state_dir: PathBuf,
    pub unsafe_paths: bool,
    pub catalog_ttl_ms: u64,
    pub max_input_image: u64,
    pub max_input_audio: u64,
    pub max_input_video: u64,
    pub max_inline_image: u64,
    pub max_inline_audio: u64,
    pub max_inline_video: u64,
    pub max_image_dimension: u32,
    pub jpeg_quality: u8,
    pub session_budget_usd: f64,
    pub generated_audio_max_bytes: u64,
    pub generated_video_max_bytes: u64,
    pub result_text_chars: usize,
    pub max_tokens: Option<u64>,
    pub video_poll_ms: u64,
    pub model_video_gen: String,
    pub provider_defaults: Value,
}

fn env_u64(env: &dyn Fn(&str) -> Option<String>, name: &str, fallback: u64, min: u64) -> u64 {
    match env(name).and_then(|v| v.parse::<u64>().ok()) {
        Some(n) if n >= min => n,
        _ => fallback,
    }
}

fn env_list(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<Vec<String>> {
    let raw = env(name)?;
    let t = raw.trim();
    if t.is_empty() {
        return None;
    }
    if t.starts_with('[') {
        if let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(t) {
            let out: Vec<String> = arr
                .iter()
                .filter_map(|v| v.as_str().map(String::from))
                .collect();
            if !out.is_empty() {
                return Some(out);
            }
        }
        return None;
    }
    let out: Vec<String> = t
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if out.is_empty() {
        None
    } else {
        Some(out)
    }
}

fn env_bool(env: &dyn Fn(&str) -> Option<String>, name: &str) -> Option<bool> {
    let raw = env(name)?;
    if raw.eq_ignore_ascii_case("1") || raw.eq_ignore_ascii_case("true") {
        return Some(true);
    }
    if raw.eq_ignore_ascii_case("0") || raw.eq_ignore_ascii_case("false") {
        return Some(false);
    }
    None
}

fn env_num(env: &dyn Fn(&str) -> Option<String>, name: &str, fallback: f64) -> f64 {
    match env(name).and_then(|v| v.parse::<f64>().ok()) {
        Some(n) if n >= 0.0 => n,
        _ => fallback,
    }
}

fn default_state_dir(env: &dyn Fn(&str) -> Option<String>) -> PathBuf {
    if let Some(dir) = env("OPENROUTER_STATE_DIR") {
        return PathBuf::from(dir);
    }
    let base = env("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| {
            env("LOCALAPPDATA").map(PathBuf::from)
        })
        .unwrap_or_else(|| {
            let home = env("HOME").unwrap_or_else(|| ".".to_string());
            PathBuf::from(home).join(".local").join("state")
        });
    base.join("openrouter-mcp")
}

fn provider_defaults(env: &dyn Fn(&str) -> Option<String>) -> Value {
    let mut m = serde_json::Map::new();
    if let Some(v) = env_list(env, "OPENROUTER_PROVIDER_ORDER") {
        m.insert("order".into(), serde_json::json!(v));
    }
    if let Some(v) = env_list(env, "OPENROUTER_PROVIDER_ONLY") {
        m.insert("only".into(), serde_json::json!(v));
    }
    if let Some(v) = env_list(env, "OPENROUTER_PROVIDER_IGNORE") {
        m.insert("ignore".into(), serde_json::json!(v));
    }
    if let Some(v) = env_list(env, "OPENROUTER_PROVIDER_QUANTIZATIONS") {
        m.insert("quantizations".into(), serde_json::json!(v));
    }
    if let Some(v) = env("OPENROUTER_PROVIDER_SORT") {
        if !v.is_empty() {
            m.insert("sort".into(), Value::String(v));
        }
    }
    if let Some(dc) = env("OPENROUTER_PROVIDER_DATA_COLLECTION") {
        if dc == "allow" || dc == "deny" {
            m.insert("data_collection".into(), Value::String(dc));
        }
    }
    if let Some(v) = env_bool(env, "OPENROUTER_PROVIDER_REQUIRE_PARAMETERS") {
        m.insert("require_parameters".into(), Value::Bool(v));
    }
    if let Some(v) = env_bool(env, "OPENROUTER_PROVIDER_ALLOW_FALLBACKS") {
        m.insert("allow_fallbacks".into(), Value::Bool(v));
    }
    Value::Object(m)
}

pub fn load_config() -> Res<Config> {
    let env = |name: &str| std::env::var(name).ok();
    let api_key = env("OPENROUTER_API_KEY")
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .ok_or_else(|| ToolError::new(ErrCode::InvalidCredentials, "OPENROUTER_API_KEY is required"))?;

    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let output_root = env("OPENROUTER_OUTPUT_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| cwd.clone());
    let output_root = if output_root.is_absolute() {
        output_root
    } else {
        cwd.join(output_root)
    };
    let input_root = env("OPENROUTER_INPUT_DIR")
        .map(PathBuf::from)
        .map(|p| if p.is_absolute() { p } else { cwd.join(p) })
        .unwrap_or_else(|| output_root.clone());

    let max_tokens = env_u64(&env, "OPENROUTER_MAX_TOKENS", 0, 1);
    let max_tokens = if max_tokens == 0 { None } else { Some(max_tokens) };

    Ok(Config {
        api_key,
        base_url: env("OPENROUTER_BASE_URL")
            .unwrap_or_else(|| "https://openrouter.ai/api/v1".to_string())
            .trim_end_matches('/')
            .to_string(),
        default_model: env("OPENROUTER_DEFAULT_MODEL")
            .or_else(|| env("DEFAULT_MODEL"))
            .unwrap_or_else(|| "openrouter/free".to_string()),
        output_root,
        input_root,
        state_dir: default_state_dir(&env),
        unsafe_paths: env_bool(&env, "OPENROUTER_ALLOW_UNSAFE_PATHS") == Some(true),
        catalog_ttl_ms: env_u64(&env, "OPENROUTER_MODEL_CACHE_TTL_MS", 3_600_000, 1),
        max_input_image: env_u64(&env, "OPENROUTER_MAX_IMAGE_BYTES", 20 * MIB, 1),
        max_input_audio: env_u64(&env, "OPENROUTER_MAX_AUDIO_BYTES", 25 * MIB, 1),
        max_input_video: env_u64(&env, "OPENROUTER_MAX_VIDEO_BYTES", 100 * MIB, 1),
        max_inline_image: env_u64(&env, "OPENROUTER_MAX_INLINE_IMAGE_BYTES", MIB, 0),
        max_inline_audio: env_u64(&env, "OPENROUTER_MAX_INLINE_AUDIO_BYTES", MIB, 0),
        max_inline_video: env_u64(&env, "OPENROUTER_MAX_INLINE_VIDEO_BYTES", 0, 0),
        max_image_dimension: env_u64(&env, "OPENROUTER_IMAGE_MAX_DIMENSION", 1568, 64) as u32,
        jpeg_quality: env_u64(&env, "OPENROUTER_IMAGE_JPEG_QUALITY", 80, 1).min(100) as u8,
        session_budget_usd: env_num(&env, "OPENROUTER_SESSION_BUDGET_USD", 0.0),
        generated_audio_max_bytes: env_u64(&env, "OPENROUTER_AUDIO_GEN_MAX_BYTES", 50 * MIB, 1),
        generated_video_max_bytes: env_u64(&env, "OPENROUTER_VIDEO_GEN_MAX_BYTES", 256 * MIB, 1),
        result_text_chars: env_u64(&env, "OPENROUTER_MAX_RESULT_TEXT_CHARS", 512_000, 1) as usize,
        max_tokens,
        video_poll_ms: env_u64(&env, "OPENROUTER_VIDEO_POLL_INTERVAL_MS", 5000, 0),
        model_video_gen: env("OPENROUTER_DEFAULT_VIDEO_GEN_MODEL")
            .unwrap_or_else(|| "google/veo-3.1".to_string()),
        provider_defaults: provider_defaults(&env),
    })
}

/// Shared mutable service state: spend tracking, pending submits, job registry.
pub struct Shared {
    pub spent: Mutex<f64>,
    pub pending_submits: Mutex<std::collections::HashSet<String>>,
}

impl Shared {
    pub fn new() -> Self {
        Shared {
            spent: Mutex::new(0.0),
            pending_submits: Mutex::new(std::collections::HashSet::new()),
        }
    }

    pub fn spent(&self) -> f64 {
        *self.spent.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn add_spend(&self, cost: f64) {
        if cost.is_finite() && cost > 0.0 {
            let mut s = self.spent.lock().unwrap_or_else(|e| e.into_inner());
            *s += cost;
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending_submits
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }
}
