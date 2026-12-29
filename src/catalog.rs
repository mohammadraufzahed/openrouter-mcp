use std::sync::{Arc, Mutex};
use std::time::Instant;

use serde_json::Value;

use crate::config::Config;
use crate::error::{Res, ToolError};
use crate::media::write_atomic;
use crate::upstream::Upstream;

/// In-memory model catalog with TTL refresh and disk cache.
pub struct Catalog {
    cfg: Arc<Config>,
    upstream: Arc<Upstream>,
    state: Mutex<CatalogState>,
}

struct CatalogState {
    models: Vec<Value>,
    fetched_at: Option<Instant>,
    cache_path: std::path::PathBuf,
}

const ROUTING_SUFFIXES: &[&str] = &[":nitro", ":floor", ":exacto", ":online"];

fn base_id(id: &str) -> &str {
    let mut s = id;
    loop {
        let mut stripped = false;
        for suf in ROUTING_SUFFIXES {
            if let Some(rest) = s.strip_suffix(suf) {
                s = rest;
                stripped = true;
                break;
            }
        }
        if !stripped {
            return s;
        }
    }
}

fn find_model(models: &[Value], requested: &str) -> Option<Value> {
    let base = base_id(requested);
    let exact = models
        .iter()
        .find(|m| m.get("id").and_then(|i| i.as_str()) == Some(requested));
    if let Some(m) = exact {
        return Some(m.clone());
    }
    models
        .iter()
        .find(|m| {
            m.get("id")
                .and_then(|i| i.as_str())
                .map(base_id)
                .map(|b| b == base)
                .unwrap_or(false)
        })
        .cloned()
}

impl Catalog {
    pub fn new(cfg: Arc<Config>, upstream: Arc<Upstream>) -> Self {
        let cache_path = cfg.state_dir.join("catalog.json");
        Catalog {
            cfg,
            upstream,
            state: Mutex::new(CatalogState {
                models: Vec::new(),
                fetched_at: None,
                cache_path,
            }),
        }
    }


    pub async fn ensure(&self) -> Res<()> {
        let fresh = {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.fetched_at
                .map(|t| t.elapsed().as_millis() as u64 <= self.cfg.catalog_ttl_ms)
                .unwrap_or(false)
        };
        if fresh {
            return Ok(());
        }
        self.refresh().await
    }

    pub async fn refresh(&self) -> Res<()> {
        let mut models: Vec<Value> = Vec::new();
        let mut url = "/models?output_modalities=all".to_string();
        let mut guard = 0;
        loop {
            guard += 1;
            if guard > 100 {
                break;
            }
            let page = self
                .upstream
                .call_json("GET", &url, None, crate::error::Class::Read, None, "models")
                .await
                .map_err(|e| {
                    // fall back to cache if we have any
                    ToolError::new(e.code, format!("models: {}", e.message))
                })?;
            if let Some(arr) = page.get("data").and_then(|d| d.as_array()) {
                models.extend(arr.iter().cloned());
            }
            // follow links.next
            let next = page
                .pointer("/links/next")
                .and_then(|l| l.as_str())
                .unwrap_or("");
            if next.is_empty() {
                break;
            }
            url = if next.starts_with("http") {
                // strip base
                let base = self.cfg.base_url.trim_end_matches('/');
                if let Some(rest) = next.strip_prefix(base) {
                    rest.to_string()
                } else {
                    break;
                }
            } else if next.starts_with('/') {
                next.to_string()
            } else {
                format!("/{next}")
            };
        }
        let (cache_path, snapshot) = {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            st.models = models;
            st.fetched_at = Some(Instant::now());
            let snapshot = serde_json::json!({
                "fetched_at": crate::jobs::now_ms(),
                "models": st.models,
            });
            (st.cache_path.clone(), snapshot)
        };
        let _ = write_atomic(&cache_path, snapshot.to_string().as_bytes()).await;
        Ok(())
    }

    pub fn all(&self) -> Vec<Value> {
        self.state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .models
            .clone()
    }

    pub fn find(&self, requested: &str) -> Option<Value> {
        let models = self.all();
        find_model(&models, requested)
    }

    pub fn has(&self, requested: &str) -> bool {
        self.find(requested).is_some()
    }
}

pub fn modalities(m: &Value) -> Vec<String> {
    m.get("architecture")
        .and_then(|a| a.get("modality"))
        .and_then(|m| m.as_str())
        .map(|s| s.split("->").map(|x| x.trim().to_string()).collect())
        .unwrap_or_default()
}

pub fn modality_set(m: &Value) -> Vec<String> {
    let mut out: Vec<String> = modalities(m)
        .into_iter()
        .flat_map(|s| s.split('+').map(|x| x.trim().to_string()).collect::<Vec<_>>())
        .collect();
    out.sort();
    out.dedup();
    out
}

pub fn supports(m: &Value, kind: &str) -> bool {
    modality_set(m).iter().any(|x| x == kind)
}

pub fn pricing(m: &Value) -> (f64, f64) {
    let p = m.get("pricing").cloned().unwrap_or(Value::Null);
    let prompt = p
        .get("prompt")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    let completion = p
        .get("completion")
        .and_then(|v| v.as_str())
        .and_then(|s| s.parse::<f64>().ok())
        .unwrap_or(0.0);
    (prompt, completion)
}

pub fn expiration_days(m: &Value) -> Option<i64> {
    let exp = m.get("expiration_date")?.as_i64()?;
    let now = crate::jobs::now_ms() / 1000;
    let days = (exp - now as i64) / 86400;
    if days >= 0 {
        Some(days)
    } else {
        Some(0)
    }
}

pub fn provider_defaults_value(cfg: &Config) -> Value {
    cfg.provider_defaults.clone()
}

pub fn merge_provider_defaults(body: &mut Value, cfg: &Config) {
    let defaults = provider_defaults_value(cfg);
    if defaults.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        return;
    }
    let obj = match body.as_object_mut() {
        Some(o) => o,
        None => return,
    };
    // caller-provided provider wins; we only fill missing keys
    let prov = obj.entry("provider").or_insert_with(|| Value::Object(Default::default()));
    if let (Some(dst), Some(src)) = (prov.as_object_mut(), defaults.as_object()) {
        for (k, v) in src {
            dst.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }
}


/// Score a model for search_models ranking.
pub fn search_score(m: &Value, query_lower: &str, filter: &str) -> i64 {
    let id = m.get("id").and_then(|i| i.as_str()).unwrap_or("").to_lowercase();
    let mut score = 0i64;
    if id == query_lower {
        score += 1000;
    } else if id.starts_with(query_lower) {
        score += 500;
    } else if id.contains(query_lower) {
        score += 200;
    }
    if !query_lower.is_empty() {
        if let Some(name) = m.get("name").and_then(|n| n.as_str()) {
            if name.to_lowercase().contains(query_lower) {
                score += 50;
            }
        }
        if let Some(desc) = m.get("description").and_then(|d| d.as_str()) {
            if desc.to_lowercase().contains(query_lower) {
                score += 20;
            }
        }
    }
    // modality bonus
    let mods = modality_set(m);
    match filter {
        "image" => {
            if mods.iter().any(|x| x == "image") {
                score += 30;
            }
        }
        "audio" => {
            if mods.iter().any(|x| x == "audio") {
                score += 30;
            }
        }
        "video" => {
            if mods.iter().any(|x| x == "video") {
                score += 30;
            }
        }
        "embeddings"
            if id.contains("embed") => {
                score += 30;
            }
        _ => {}
    }
    // prefer non-expired, free-ish
    if expiration_days(m).map(|d| d > 7).unwrap_or(true) {
        score += 5;
    }
    let (pin, pout) = pricing(m);
    if pin == 0.0 && pout == 0.0 {
        score += 10;
    }
    score
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn exact_id_scores_highest() {
        let exact = json!({ "id": "openai/gpt-4o", "name": "GPT-4o" });
        let other = json!({ "id": "openai/gpt-4o-mini", "name": "Mini" });
        assert!(search_score(&exact, "openai/gpt-4o", "") > search_score(&other, "openai/gpt-4o", ""));
    }

    #[test]
    fn modality_filter() {
        let m = json!({
            "id": "x/img",
            "architecture": { "modality": "text->image" }
        });
        assert!(search_score(&m, "img", "image") > search_score(&m, "img", "audio"));
    }

    #[test]
    fn pricing_and_expiry() {
        let free = json!({ "id": "a/free", "pricing": { "prompt": "0", "completion": "0" } });
        let paid = json!({ "id": "a/paid", "pricing": { "prompt": "0.001", "completion": "0.002" } });
        assert!(search_score(&free, "a/", "") > search_score(&paid, "a/", ""));
    }
}
