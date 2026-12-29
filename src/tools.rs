use std::sync::Arc;

use base64::Engine;
use serde_json::{json, Map, Value};

use crate::catalog::{self, Catalog};
use crate::config::{Config, Shared, MIB};
use crate::error::{error_result, Class, ErrCode, Res, ToolError};
use crate::jobs::{JobRegistry, JobState, TaskRegistry};
use crate::media::{self, Media};
use crate::schema;
use crate::upstream::{assemble_stream, Upstream};

#[derive(Clone)]
pub struct App {
    pub cfg: Arc<Config>,
    pub shared: Arc<Shared>,
    pub upstream: Arc<Upstream>,
    pub catalog: Arc<Catalog>,
    pub jobs: Arc<JobRegistry>,
    pub tasks: Arc<TaskRegistry>,
}

pub struct ToolDef {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
}

pub fn tool_defs() -> Vec<ToolDef> {
    let raw: Value = serde_json::from_str(include_str!("tools.json")).unwrap_or(Value::Array(vec![]));
    raw.as_array()
        .cloned()
        .unwrap_or_default()
        .iter()
        .map(|t| ToolDef {
            name: t.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
            description: t.get("description").and_then(|d| d.as_str()).unwrap_or("").to_string(),
            input_schema: t.get("inputSchema").cloned().unwrap_or(json!({"type":"object"})),
        })
        .collect()
}

pub fn server_info() -> Value {
    json!({
        "name": "openrouter-multimodal-server",
        "version": "6.1.1",
        "title": "OpenRouter MCP Multimodal",
        "websiteUrl": "https://github.com/stabgan/openrouter-mcp-multimodal",
    })
}

pub fn instructions() -> &'static str {
    include_str!("instructions.txt")
}

fn ok_result(data: Value, extra_meta: Option<Value>) -> Value {
    ok_result_blocks(data, extra_meta, Vec::new())
}

/// Build a tool result; `blocks` are extra MCP content entries (e.g. inline
/// image/audio payloads) appended after the JSON text block.
fn ok_result_blocks(data: Value, extra_meta: Option<Value>, blocks: Vec<Value>) -> Value {
    let text = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
    let mut content = vec![json!({ "type": "text", "text": text })];
    content.extend(blocks);
    let mut result = json!({
        "content": content,
        "structuredContent": data,
    });
    if let Some(meta) = extra_meta {
        result["_meta"] = meta;
    }
    result
}


fn call_err(e: ToolError) -> Value {
    error_result(&e)
}

pub async fn call_tool(app: &App, name: &str, arguments: Value) -> Value {
    let defs = tool_defs();
    let def = match defs.iter().find(|d| d.name == name) {
        Some(d) => d,
        None => {
            return json!({
                "content": [{ "type": "text", "text": format!("Unknown tool: {name}") }],
                "isError": true,
                "_meta": { "code": "INVALID_INPUT" },
            });
        }
    };
    let mut args = arguments;
    if let Err(e) = schema::validate_args(&def.input_schema, &mut args) {
        return call_err(e);
    }
    match dispatch(app, name, &args).await {
        Ok(v) => v,
        Err(e) => call_err(e),
    }
}

async fn dispatch(app: &App, name: &str, args: &Value) -> Res<Value> {
    match name {
        "chat_completion" => chat_completion(app, args, None).await,
        "start_chat_completion" => start_chat_completion(app, args).await,
        "get_chat_completion_status" => get_chat_completion_status(app, args).await,
        "analyze_image" => analyze_image(app, args).await,
        "generate_image" => generate_image(app, args).await,
        "analyze_audio" => analyze_audio(app, args).await,
        "generate_audio" => generate_audio(app, args).await,
        "speech_to_text" => speech_to_text(app, args).await,
        "analyze_video" => analyze_video(app, args).await,
        "generate_video" => generate_video(app, args).await,
        "get_video_status" => get_video_status(app, args).await,
        "embed_text" => embed_text(app, args).await,
        "rerank_documents" => rerank_documents(app, args).await,
        "decide" => decide(app, args).await,
        "search_models" => search_models(app, args).await,
        "get_model_info" => get_model_info(app, args).await,
        "validate_model" => validate_model(app, args).await,
        "get_generation" => get_generation(app, args).await,
        "health_check" => health_check(app, args).await,
        _ => Err(ToolError::new(ErrCode::InvalidInput, format!("Unknown tool: {name}"))),
    }
}

// ---------- helpers ----------

fn str_arg<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

fn num_arg(args: &Value, key: &str) -> Option<f64> {
    args.get(key).and_then(|v| v.as_f64())
}

fn bool_arg(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}

fn model_arg<'a>(args: &'a Value, cfg: &'a Config) -> &'a str {
    str_arg(args, "model").unwrap_or(&cfg.default_model)
}

fn merge_extra(body: &mut Value, extra: Map<String, Value>) {
    if let Some(obj) = body.as_object_mut() {
        for (k, v) in extra {
            obj.insert(k, v);
        }
    }
}

fn usage_of(resp: &Value) -> Option<Value> {
    media::usage_meta(resp.get("usage").unwrap_or(&Value::Null))
}

fn model_of(resp: &Value, fallback: &str) -> String {
    resp.get("model")
        .and_then(|m| m.as_str())
        .unwrap_or(fallback)
        .to_string()
}

fn id_of(resp: &Value) -> Option<String> {
    resp.get("id").and_then(|i| i.as_str()).map(String::from)
}

fn gen_id_of(resp: &Value) -> Option<String> {
    resp.pointer("/_meta/id")
        .or_else(|| resp.get("id"))
        .and_then(|i| i.as_str())
        .map(String::from)
}

fn cost_of(resp: &Value) -> Option<f64> {
    resp.pointer("/usage/cost")
        .or_else(|| resp.pointer("/usage/total_cost"))
        .and_then(|c| c.as_f64())
        .filter(|c| c.is_finite() && *c >= 0.0)
}

fn web_search_flag(args: &Value) -> Option<bool> {
    args.get("web_search")
        .and_then(|w| w.get("max_results"))
        .map(|_| true)
        .or_else(|| {
            args.get("tools")
                .and_then(|t| t.as_array())
                .map(|arr| {
                    arr.iter()
                        .any(|t| t.get("type").and_then(|x| x.as_str()) == Some("openrouter:web_search"))
                })
                .filter(|b| *b)
        })
}

fn meta_with(resp: &Value, args: &Value, fallback_model: &str) -> Value {
    let mut meta = Map::new();
    if let Some(u) = usage_of(resp) {
        meta.insert("usage".into(), u);
    }
    if let Some(id) = id_of(resp) {
        meta.insert("id".into(), Value::String(id));
    }
    if let Some(gid) = gen_id_of(resp) {
        meta.insert("generation_id".into(), Value::String(gid));
    }
    let model = model_of(resp, fallback_model);
    if !model.is_empty() {
        meta.insert("model".into(), Value::String(model));
    }
    if web_search_flag(args).unwrap_or(false) {
        meta.insert("web_search".into(), Value::Bool(true));
    }
    Value::Object(meta)
}

fn result_with_meta(data: Value, meta: Value) -> Value {
    result_with_meta_blocks(data, meta, Vec::new())
}

fn result_with_meta_blocks(data: Value, meta: Value, blocks: Vec<Value>) -> Value {
    let text = serde_json::to_string(&data).unwrap_or_else(|_| "{}".to_string());
    let mut content = vec![json!({ "type": "text", "text": text })];
    content.extend(blocks);
    json!({
        "content": content,
        "structuredContent": data,
        "_meta": meta,
    })
}

/// Chat responses render to (structured data, _meta); callers wrap with result_with_meta.
fn chat_result(resp: &Value, fallback_model: &str, args: &Value) -> Res<Value> {
    let (data, meta) = render_chat(resp, fallback_model, args);
    Ok(result_with_meta(data, meta))
}

/// Keys consumed by the server itself; never forwarded to the upstream body.
const CONTROL_KEYS: &[&str] = &["provider", "cache", "cache_ttl", "cache_clear", "session_id"];

/// Extra passthrough fields minus server-consumed keys. `allowed` lists keys
/// handled explicitly and excluded from extras.
fn passthrough(args: &Value, allowed: &[&str]) -> Map<String, Value> {
    let mut out = Map::new();
    if let Some(obj) = args.as_object() {
        for (k, v) in obj {
            if allowed.contains(&k.as_str()) || CONTROL_KEYS.contains(&k.as_str()) {
                continue;
            }
            out.insert(k.clone(), v.clone());
        }
    }
    out
}

/// Merge the `provider` routing object into the request body's provider field.
fn merge_provider_arg(body: &mut Value, args: &Value) {
    let Some(prov) = args.get("provider").and_then(|p| p.as_object()) else {
        return;
    };
    let Some(obj) = body.as_object_mut() else { return };
    let entry = obj
        .entry("provider".to_string())
        .or_insert_with(|| json!({}));
    if let (Some(dst), src) = (entry.as_object_mut(), prov) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
}

// ---------- chat ----------

const CHAT_KNOWN: &[&str] = &[
    "messages", "model", "models", "stream", "temperature", "top_p", "top_k",
    "max_tokens", "max_completion_tokens", "stop", "seed", "frequency_penalty",
    "presence_penalty", "logit_bias", "logprobs", "top_logprobs", "tools",
    "tool_choice", "parallel_tool_calls", "response_format", "reasoning",
    "provider", "user", "modalities", "audio", "prediction", "web_search",
    "usage", "transforms", "verbosity", "max_tokens_total",
];

async fn build_chat_body(app: &App, args: &Value, for_job: bool) -> Res<(Value, String, String)> {
    let cfg = &app.cfg;
    let mut body = json!({});
    let extra = passthrough(args, CHAT_KNOWN);
    merge_extra(&mut body, extra);

    let mut models: Vec<String> = Vec::new();
    if let Some(m) = str_arg(args, "model") {
        models.push(m.to_string());
    }
    if let Some(arr) = args.get("models").and_then(|m| m.as_array()) {
        for m in arr.iter().filter_map(|v| v.as_str()) {
            if !models.contains(&m.to_string()) {
                models.push(m.to_string());
            }
        }
    }
    if models.is_empty() {
        models.push(cfg.default_model.clone());
    }
    let primary = models[0].clone();
    if models.len() > 1 {
        body["models"] = json!(models);
    } else {
        body["model"] = json!(primary);
    }

    let mut messages = Vec::new();
    for (i, m) in args
        .get("messages")
        .and_then(|m| m.as_array())
        .unwrap_or(&vec![])
        .iter()
        .enumerate()
    {
        let role = m.get("role").and_then(|r| r.as_str()).unwrap_or("user");
        let mut content: Vec<Value> = Vec::new();
        if let Some(s) = m.get("content").and_then(|c| c.as_str()) {
            content.push(json!({ "type": "text", "text": s }));
        } else if let Some(parts) = m.get("content").and_then(|c| c.as_array()) {
            for p in parts {
                let t = p.get("type").and_then(|x| x.as_str()).unwrap_or("");
                match t {
                    "text" => {
                        if let Some(txt) = p.get("text").and_then(|x| x.as_str()) {
                            content.push(json!({ "type": "text", "text": txt }));
                        }
                    }
                    "image_url" => {
                        let url = p
                            .get("image_url")
                            .and_then(|u| u.get("url"))
                            .and_then(|u| u.as_str())
                            .or_else(|| p.get("url").and_then(|u| u.as_str()))
                            .unwrap_or("");
                        if !url.is_empty() {
                            content.push(json!({ "type": "image_url", "image_url": { "url": url } }));
                        }
                    }
                    "input_audio" => {
                        if let Some(ia) = p.get("input_audio") {
                            content.push(json!({ "type": "input_audio", "input_audio": ia }));
                        }
                    }
                    "video_url" => {
                        let url = p
                            .get("video_url")
                            .and_then(|u| u.get("url"))
                            .and_then(|u| u.as_str())
                            .or_else(|| p.get("url").and_then(|u| u.as_str()))
                            .unwrap_or("");
                        if !url.is_empty() {
                            content.push(json!({ "type": "video_url", "video_url": { "url": url } }));
                        }
                    }
                    "file" => content.push(p.clone()),
                    _ => {}
                }
            }
        } else if m.get("content").is_some() {
            // content: null for tool-call messages
        }
        if let Some(tcs) = m.get("tool_calls").and_then(|t| t.as_array()) {
            let mut out_tcs = Vec::new();
            for tc in tcs {
                if let Some(f) = tc.get("function") {
                    out_tcs.push(json!({
                        "id": tc.get("id").and_then(|i| i.as_str()).unwrap_or(""),
                        "type": "function",
                        "function": f,
                    }));
                }
            }
            if !out_tcs.is_empty() {
                let mut mm = json!({ "role": role, "content": content, "tool_calls": out_tcs });
                if m.get("name").is_some() {
                    mm["name"] = m["name"].clone();
                }
                messages.push(mm);
                continue;
            }
        }
        if let Some(name) = m.get("name") {
            messages.push(json!({ "role": role, "content": content, "name": name }));
        } else if role == "tool" {
            let mut mm = json!({ "role": role, "content": content });
            if let Some(tid) = m.get("tool_call_id") {
                mm["tool_call_id"] = tid.clone();
            }
            messages.push(mm);
        } else {
            messages.push(json!({ "role": role, "content": content }));
        }
        let _ = i;
    }
    body["messages"] = json!(messages);
    if let Some(mt) = cfg.max_tokens {
        if body.get("max_tokens").is_none() {
            body["max_tokens"] = json!(mt);
        }
    }
    if !cfg.provider_defaults.as_object().map(|o| o.is_empty()).unwrap_or(true) {
        catalog::merge_provider_defaults(&mut body, cfg);
    }
    let _ = for_job;
    Ok((body, primary, String::new()))
}

fn render_chat(resp: &Value, fallback_model: &str, args: &Value) -> (Value, Value) {
    let choice = resp.pointer("/choices/0").cloned().unwrap_or(Value::Null);
    let msg = choice.get("message").cloned().unwrap_or(json!({}));
    let finish = choice.get("finish_reason").and_then(|f| f.as_str()).unwrap_or("stop");
    let content = msg.get("content").cloned().unwrap_or(Value::Null);
    let reasoning = msg.get("reasoning").and_then(|r| r.as_str()).unwrap_or("");
    let mut lines: Vec<String> = Vec::new();
    let mut saw_content = false;
    match &content {
        Value::String(s) if !s.is_empty() => {
            saw_content = true;
            lines.push(s.clone());
        }
        Value::Array(arr) => {
            for part in arr {
                if part.get("type").and_then(|t| t.as_str()) == Some("text") {
                    if let Some(t) = part.get("text").and_then(|t| t.as_str()) {
                        if !t.is_empty() {
                            saw_content = true;
                            lines.push(t.to_string());
                        }
                    }
                }
            }
        }
        _ => {}
    }
    if lines.is_empty() && !reasoning.is_empty() {
        lines.push(reasoning.to_string());
    }
    if let Some(tcs) = msg.get("tool_calls").and_then(|t| t.as_array()) {
        for tc in tcs {
            let name = tc.pointer("/function/name").and_then(|n| n.as_str()).unwrap_or("");
            let args_s = tc.pointer("/function/arguments").and_then(|a| a.as_str()).unwrap_or("");
            lines.push(format!("[tool_call] {name} {args_s}"));
        }
    }
    if !saw_content && lines.is_empty() {
        lines.push(format!("(empty response, finish_reason={finish})"));
    }
    let mut out = Map::new();
    out.insert("content".into(), Value::Array(lines.into_iter().map(Value::String).collect()));
    out.insert("finish_reason".into(), Value::String(finish.to_string()));
    let mut meta = meta_with(resp, args, fallback_model);
    if let Some(id) = resp.pointer("/_meta/id").and_then(|i| i.as_str()) {
        if let Value::Object(m) = &mut meta {
            m.insert("generation_id".into(), Value::String(id.to_string()));
        }
    }
    (Value::Object(out), meta)
}

async fn chat_completion(app: &App, args: &Value, job_id: Option<String>) -> Res<Value> {
    let (body, model, _) = build_chat_body(app, args, job_id.is_some()).await?;
    let resp = app
        .upstream
        .post("/chat/completions", &body, Class::Paid, "chat_completion")
        .await?;
    // record spend if usage.cost present
    if let Some(cost) = cost_of(&resp) {
        app.shared.add_spend(cost);
    }
    chat_result(&resp, &model, args)
}

async fn start_chat_completion(app: &App, args: &Value) -> Res<Value> {
    let (body, model, _) = build_chat_body(app, args, true).await?;
    // validate model cheaply? original doesn't pre-validate.
    let job = app
        .jobs
        .create("chat_completion", &model, args.clone())
        .await?;
    let job_id = job.id.clone();
    let cancel_rx = app.tasks.register(&job_id);
    let app2 = app.clone();
    let body2 = body.clone();
    let jid = job_id.clone();
    let job_args = job.args.clone();
    let model2 = model.clone();
    smol::spawn(async move {
        let run = async {
            let resp = app2
                .upstream
                .post("/chat/completions", &body2, Class::Paid, "chat_completion")
                .await;
            match resp {
                Ok(r) => {
                    if let Some(cost) = cost_of(&r) {
                        app2.shared.add_spend(cost);
                    }
                    match chat_result(&r, &model2, &job_args) {
                        Ok(rendered) => {
                            let _ = app2
                                .jobs
                                .finish(&jid, JobState::Completed, Some(rendered), None)
                                .await;
                        }
                        Err(e) => {
                            let _ = app2.jobs.finish(&jid, JobState::Failed, None, Some(&e)).await;
                        }
                    }
                }
                Err(e) => {
                    // timeout/refusal after submit may still bill: outcome unknown
                    let st = if matches!(
                        e.code,
                        ErrCode::UpstreamTimeout | ErrCode::UpstreamRefused | ErrCode::UpstreamHttp
                    ) {
                        JobState::OutcomeUnknown
                    } else {
                        JobState::Failed
                    };
                    let _ = app2.jobs.finish(&jid, st, None, Some(&e)).await;
                }
            }
        };
        smol::future::or(run, async {
            let _ = cancel_rx.recv().await;
            // mark cancelled; upstream request may still be billed
            let _ = app2.jobs.finish(&jid, JobState::Cancelled, None, None).await;
        })
        .await;
        app2.tasks.unregister(&jid);
    })
    .detach();
    Ok(json!({
        "job_id": job_id,
        "state": "running",
        "model": model,
        "message": "Job started. Poll get_chat_completion_status with this job_id.",
    }))
}

async fn get_chat_completion_status(app: &App, args: &Value) -> Res<Value> {
    let job_id = str_arg(args, "job_id").ok_or_else(|| {
        ToolError::new(ErrCode::InvalidInput, "job_id is required")
    })?;
    let cancel = bool_arg(args, "cancel").unwrap_or(false);
    if cancel {
        if app.tasks.cancel(job_id) {
            app.jobs.finish(job_id, JobState::Cancelled, None, None).await?;
            return Ok(json!({
                "job_id": job_id,
                "state": "cancelled",
                "message": "Cancellation requested; the upstream request may still complete and be billed.",
            }));
        }
        // not running locally; still mark cancelled if exists
        if let Some(job) = app.jobs.load(job_id).await? {
            if job.state == JobState::Running {
                app.jobs.finish(job_id, JobState::Cancelled, None, None).await?;
                return Ok(json!({
                    "job_id": job_id,
                    "state": "cancelled",
                }));
            }
        }
        return Err(ToolError::new(
            ErrCode::NotFound,
            format!("No running job with id {job_id}"),
        ));
    }
    let job = app.jobs.load(job_id).await?.ok_or_else(|| {
        ToolError::new(ErrCode::NotFound, format!("Job not found: {job_id}"))
    })?;
    match job.state {
        JobState::Running => Ok(json!({
            "job_id": job_id,
            "state": "running",
            "elapsed_ms": crate::jobs::now_ms().saturating_sub(job.started_ms),
        })),
        JobState::Completed => {
            let mut out = job.result.clone().unwrap_or(json!({}));
            // ensure MCP content wrapper
            if out.get("content").is_none() {
                let text = serde_json::to_string(&out).unwrap_or_default();
                out = json!({
                    "content": [{"type":"text","text":text}],
                    "structuredContent": out,
                });
            }
            Ok(out)
        }
        JobState::Failed => {
            let e = job.error.clone().unwrap_or(ToolErrorLite::from(&ToolError::new(ErrCode::JobFailed, "job failed")));
            Err(ToolError::from(e))
        }
        JobState::Cancelled => Ok(json!({
            "job_id": job_id,
            "state": "cancelled",
        })),
        JobState::OutcomeUnknown => Err(ToolError::new(
            ErrCode::OutcomeUnknown,
            format!("Job {job_id} outcome is unknown; check recent generations before retrying."),
        )),
    }
}

use crate::jobs::ToolErrorLite;

// ---------- media analysis ----------

async fn analyze_image(app: &App, args: &Value) -> Res<Value> {
    let media_in = media::load_media(
        str_arg(args, "image").unwrap_or(""),
        "image",
        &app.cfg,
    )
    .await?;
    let media = media::optimize_image(&media_in, &app.cfg).await?;
    media::validate_image(&media).await?;

    let mut content: Vec<Value> = vec![json!({
        "type": "text",
        "text": str_arg(args, "question").unwrap_or("Describe this image in detail.")
    })];
    if let Some(images) = args.get("images").and_then(|i| i.as_array()) {
        for img in images {
            let src = img.as_str().unwrap_or("");
            if src.is_empty() {
                continue;
            }
            let m = media::load_media(src, "image", &app.cfg).await?;
            let m = media::optimize_image(&m, &app.cfg).await?;
            media::validate_image(&m).await?;
            content.push(media::image_part(&m));
        }
    }
    content.push(media::image_part(&media));

    let mut body = json!({
        "model": model_arg(args, &app.cfg),
        "messages": [{ "role": "user", "content": content }],
        "modalities": ["image","text"],
    });
    merge_extra(&mut body, passthrough(args, &["image","images","question","model","max_tokens"]));
    merge_provider_arg(&mut body, args);
    catalog::merge_provider_defaults(&mut body, &app.cfg);

    let resp = app
        .upstream
        .post("/chat/completions", &body, Class::Paid, "analyze_image")
        .await?;
    let model = model_arg(args, &app.cfg);
    chat_result(&resp, model, args)
}

async fn analyze_audio(app: &App, args: &Value) -> Res<Value> {
    let media = media::load_media(
        str_arg(args, "audio").unwrap_or(""),
        "audio",
        &app.cfg,
    )
    .await?;
    let model = str_arg(args, "model")
        .map(|s| s.to_string())
        .unwrap_or_else(|| app.cfg.default_model.clone());
    let prompt = str_arg(args, "question").unwrap_or("Transcribe and describe this audio.");
    let mut content = vec![json!({ "type": "text", "text": prompt })];
    content.push(media::audio_part(&media));
    let mut body = json!({
        "model": model,
        "messages": [{ "role": "user", "content": content }],
        "modalities": ["audio","text"],
    });
    merge_extra(&mut body, passthrough(args, &["audio","question","model","max_tokens"]));
    merge_provider_arg(&mut body, args);
    catalog::merge_provider_defaults(&mut body, &app.cfg);
    let resp = app
        .upstream
        .post("/chat/completions", &body, Class::Paid, "analyze_audio")
        .await?;
    chat_result(&resp, &model, args)
}

async fn analyze_video(app: &App, args: &Value) -> Res<Value> {
    let media = media::load_media(
        str_arg(args, "video").unwrap_or(""),
        "video",
        &app.cfg,
    )
    .await?;
    let model = str_arg(args, "model")
        .map(|s| s.to_string())
        .unwrap_or_else(|| app.cfg.default_model.clone());
    let prompt = str_arg(args, "question").unwrap_or("Describe this video in detail.");
    let mut content = vec![json!({ "type": "text", "text": prompt })];
    content.push(media::video_part(&media));
    let mut body = json!({
        "model": model,
        "messages": [{ "role": "user", "content": content }],
        "modalities": ["video","text"],
    });
    merge_extra(&mut body, passthrough(args, &["video","question","model","max_tokens"]));
    merge_provider_arg(&mut body, args);
    catalog::merge_provider_defaults(&mut body, &app.cfg);
    let resp = app
        .upstream
        .post("/chat/completions", &body, Class::Paid, "analyze_video")
        .await?;
    chat_result(&resp, &model, args)
}

// ---------- generation ----------

async fn generate_image(app: &App, args: &Value) -> Res<Value> {
    let prompt = str_arg(args, "prompt").ok_or_else(|| {
        ToolError::new(ErrCode::InvalidInput, "prompt is required")
    })?;
    let cfg = &app.cfg;
    let endpoint = str_arg(args, "endpoint").unwrap_or("auto");
    let model = str_arg(args, "model")
        .map(|s| s.to_string())
        .unwrap_or_else(|| "google/gemini-2.5-flash-image".to_string());
    let save = str_arg(args, "save_path");

    // input_images -> reference images
    let mut input_images: Vec<Media> = Vec::new();
    if let Some(arr) = args.get("input_images").and_then(|i| i.as_array()) {
        for src in arr.iter().filter_map(|v| v.as_str()) {
            if src.is_empty() {
                continue;
            }
            let m = media::load_media(src, "image", cfg).await?;
            let m = media::optimize_image(&m, cfg).await?;
            media::validate_image(&m).await?;
            input_images.push(m);
        }
    }
    // endpoint: "chat" | "images" | "auto" (auto picks the dedicated images
    // endpoint when the model advertises image output, else chat).
    let mut dedicated = endpoint == "images";
    if endpoint == "auto" {
        let _ = app.catalog.ensure().await;
        if let Some(m) = app.catalog.find(&model) {
            let outs: Vec<String> = m
                .pointer("/architecture/output_modalities")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            dedicated = outs.iter().any(|o| o == "image")
                || catalog::modality_set(&m).iter().any(|o| o == "image");
        } else {
            dedicated = model.contains("image") || model.contains("dall-e") || model.contains("flux");
        }
    }
    if dedicated {
        return generate_image_dedicated(app, args, prompt, &model, save, &input_images).await;
    }

    // chat path
    let mut content = vec![json!({ "type": "text", "text": prompt })];
    for m in &input_images {
        content.push(media::image_part(m));
    }
    let mut body = json!({
        "model": model,
        "messages": [{ "role": "user", "content": content }],
        "modalities": ["image","text"],
    });
    for k in ["aspect_ratio", "image_size", "n"] {
        if let Some(v) = args.get(k) {
            body[k] = v.clone();
        }
    }
    // generation knobs ride inside image_config on the chat endpoint
    let mut image_config = Map::new();
    for k in ["aspect_ratio", "quality", "output_format", "resolution", "image_size"] {
        if let Some(v) = args.get(k) {
            image_config.insert(k.to_string(), v.clone());
        }
    }
    if let Some(ic) = args.get("image_config").and_then(|v| v.as_object()) {
        for (k, v) in ic {
            image_config.insert(k.clone(), v.clone());
        }
    }
    if !image_config.is_empty() {
        body["image_config"] = Value::Object(image_config);
    }
    merge_extra(&mut body, passthrough(args, &["prompt","model","endpoint","input_images","save_path","aspect_ratio","quality","output_format","resolution","n","image_config","image_size"]));
    merge_provider_arg(&mut body, args);
    catalog::merge_provider_defaults(&mut body, cfg);

    let resp = app
        .upstream
        .post("/chat/completions", &body, Class::Paid, "generate_image")
        .await?;
    // extract image from choices[0].message.images[].image_url.url
    let images = resp
        .pointer("/choices/0/message/images")
        .and_then(|i| i.as_array())
        .cloned()
        .unwrap_or_default();
    let mut delivered = Vec::new();
    let mut blocks = Vec::new();
    let mut notes = Vec::new();
    for (i, img) in images.iter().enumerate() {
        let url = img
            .get("image_url")
            .and_then(|u| u.get("url"))
            .and_then(|u| u.as_str())
            .unwrap_or("");
        if url.is_empty() {
            continue;
        }
        let (mime, b64) = if let Some((m, b)) = media::parse_data_url(url) {
            (m, b)
        } else {
            // remote URL: fetch
            let bytes = media::fetch_remote(url, 120_000, cfg.max_inline_image.max(8 * MIB)).await?;
            let mime = media::sniff(&bytes[..bytes.len().min(12)]).unwrap_or("image/png").to_string();
            let b64 = base64_encode(&bytes);
            (mime, b64)
        };
        let bytes = base64_decode(&b64).map_err(|_| {
            ToolError::new(ErrCode::InvalidInput, "invalid image data")
        })?;
        let target = media::target_for(save, i, images.len());
        let target = target.map(|t| media::match_extension(&t, &mime, "image"));
        let d = media::deliver(bytes, &mime, "image", cfg, target.as_deref()).await?;
        if let Some(b) = d.block {
            blocks.push(b);
        }
        delivered.push(json!({
            "path": d.path,
            "bytes": d.bytes,
            "mime": d.mime,
        }));
    }
    if delivered.is_empty() {
        // fall back to text response (model may describe instead)
        let text = resp
            .pointer("/choices/0/message/content")
            .and_then(|c| c.as_str())
            .unwrap_or("")
            .to_string();
        notes.push("No image data in response; model returned text.".to_string());
        return Ok(result_with_meta(
            json!({
                "content": [{"type":"text","text": media::cap_text(&text, cfg.result_text_chars)}],
                "finish_reason": resp.pointer("/choices/0/finish_reason").and_then(|f| f.as_str()).unwrap_or("stop"),
                "notes": notes,
            }),
            meta_with(&resp, args, &model),
        ));
    }
    let out = json!({
        "images": delivered,
        "count": delivered.len(),
        "notes": notes,
    });
    // attach inline blocks if any
    Ok(result_with_meta_blocks(out, meta_with(&resp, args, &model), blocks))
}

async fn generate_image_dedicated(
    app: &App,
    args: &Value,
    prompt: &str,
    model: &str,
    save: Option<&str>,
    input_images: &[Media],
) -> Res<Value> {
    let cfg = &app.cfg;
    let mut body = json!({
        "model": model,
        "prompt": prompt,
    });
    for k in ["aspect_ratio", "image_size", "n", "quality", "background", "output_format", "output_compression", "seed", "resolution", "input_fidelity"] {
        if let Some(v) = args.get(k) {
            body[k] = v.clone();
        }
    }
    if !input_images.is_empty() {
        body["input_references"] = json!(input_images.iter().map(|m| json!({
            "type": "image_url",
            "image_url": { "url": m.data_url() },
        })).collect::<Vec<_>>());
    }
    if let Some(ic) = args.get("image_config").and_then(|v| v.as_object()) {
        let mut merged = ic.clone();
        // image_config keys also accepted at top level; top-level wins
        for k in ["aspect_ratio", "quality", "output_format", "resolution"] {
            if let Some(v) = args.get(k) {
                merged.insert(k.to_string(), v.clone());
            }
        }
        body["image_config"] = Value::Object(merged);
    }
    merge_extra(&mut body, passthrough(args, &["prompt","model","endpoint","input_images","save_path","aspect_ratio","quality","output_format","resolution","n","image_config","image_size","background","output_compression","seed","input_fidelity"]));
    merge_provider_arg(&mut body, args);
    catalog::merge_provider_defaults(&mut body, cfg);

    let resp = app
        .upstream
        .post("/images", &body, Class::Paid, "generate_image")
        .await?;
    let data = resp.get("data").and_then(|d| d.as_array()).cloned().unwrap_or_default();
    let mut delivered = Vec::new();
    let mut blocks = Vec::new();
    let mut notes = Vec::new();
    for (i, item) in data.iter().enumerate() {
        let b64 = item.get("b64_json").and_then(|b| b.as_str()).unwrap_or("");
        if b64.is_empty() {
            continue;
        }
        let bytes = base64_decode(b64).map_err(|_| {
            ToolError::new(ErrCode::Internal, "invalid b64_json in images response")
        })?;
        let mime = item.get("media_type").and_then(|m| m.as_str()).unwrap_or("image/png").to_string();
        let target = media::target_for(save, i, data.len());
        let target = target.map(|t| media::match_extension(&t, &mime, "image"));
        let d = media::deliver(bytes, &mime, "image", cfg, target.as_deref()).await?;
        if let Some(b) = d.block {
            blocks.push(b);
        }
        delivered.push(json!({ "path": d.path, "bytes": d.bytes, "mime": d.mime }));
    }
    if delivered.is_empty() {
        notes.push("Images endpoint returned no usable images.".to_string());
    }
    Ok(result_with_meta_blocks(
        json!({ "images": delivered, "count": delivered.len(), "notes": notes }),
        meta_with(&resp, args, model),
        blocks,
    ))
}

fn base64_encode(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn base64_decode(s: &str) -> Result<Vec<u8>, base64::DecodeError> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.decode(s)
}

// ---------- audio ----------

async fn generate_audio(app: &App, args: &Value) -> Res<Value> {
    let text = str_arg(args, "text").ok_or_else(|| {
        ToolError::new(ErrCode::InvalidInput, "text is required")
    })?;
    let cfg = &app.cfg;
    let save = str_arg(args, "save_path");
    let endpoint = str_arg(args, "endpoint").unwrap_or("auto");
    let model = str_arg(args, "model")
        .map(|s| s.to_string())
        .unwrap_or_else(|| "hexgrad/kokoro-82m".to_string());
    let voice = str_arg(args, "voice").unwrap_or("af_alloy");
    // response_format enum: mp3|wav|opus|flac|aac|pcm. "pcm" means raw PCM
    // wrapped as WAV for chat models and sent as "wav" on the speech endpoint.
    let format = str_arg(args, "response_format").unwrap_or("pcm");
    let instructions = str_arg(args, "instructions");
    let speed = num_arg(args, "speed");
    let streaming = bool_arg(args, "stream").unwrap_or(false);

    // dedicated /audio/speech path for TTS models; chat path for chat models.
    let mut speech_model = false;
    if endpoint == "chat" {
        speech_model = false;
    } else if endpoint == "speech" {
        speech_model = true;
    } else if endpoint == "auto" {
        let _ = app.catalog.ensure().await;
        if let Some(m) = app.catalog.find(&model) {
            let outs: Vec<String> = m
                .pointer("/architecture/output_modalities")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
                .unwrap_or_default();
            let mods = catalog::modality_set(&m);
            speech_model = outs.iter().any(|o| o == "speech" || o == "audio")
                || mods.iter().any(|o| o == "speech" || o == "audio");
        } else {
            speech_model = !model.contains("gpt-audio") && !model.contains("chat");
        }
    }
    if speech_model {
        let mut body = json!({
            "model": model,
            "input": text,
            "voice": voice,
            "response_format": if format == "pcm" { "wav" } else { format },
        });
        if let Some(sp) = speed {
            body["speed"] = json!(sp);
        }
        if let Some(inst) = instructions {
            body["instructions"] = json!(inst);
        }
        merge_extra(&mut body, passthrough(args, &["text","model","endpoint","voice","response_format","instructions","speed","stream","save_path"]));
        merge_provider_arg(&mut body, args);
        catalog::merge_provider_defaults(&mut body, cfg);
        let (bytes, mime) = app
            .upstream
            .call_bytes("/audio/speech", Some(&body), Class::Paid, None, cfg.generated_audio_max_bytes, "generate_audio")
            .await?;
        // speech endpoint already returns a container (wav for pcm); deliver as-is.
        let mime = if mime.is_empty() || mime == "application/octet-stream" {
            format_to_mime(if format == "pcm" { "wav" } else { format })
        } else {
            mime
        };
        let d = media::deliver(bytes, &mime, "audio", cfg, save).await?;
        let block = d.block;
        return Ok(ok_result_blocks(
            json!({
                "path": d.path,
                "bytes": d.bytes,
                "mime": d.mime,
                "model": model,
                "voice": voice,
            }),
            None,
            block.into_iter().collect(),
        ));
    }

    // chat path (gpt-audio etc.)
    let chat_model = if model.is_empty() { "openai/gpt-audio".to_string() } else { model.clone() };
    let mut audio_cfg = json!({ "voice": voice, "format": format });
    if let Some(sp) = speed {
        audio_cfg["speed"] = json!(sp);
    }
    if let Some(inst) = instructions {
        audio_cfg["instructions"] = json!(inst);
    }
    let mut body = json!({
        "model": chat_model,
        "messages": [{ "role": "user", "content": [{ "type": "text", "text": text }] }],
        "modalities": ["text","audio"],
        "audio": audio_cfg,
        "stream": streaming,
    });
    if streaming {
        body["stream_options"] = json!({ "include_usage": true });
    }
    merge_extra(&mut body, passthrough(args, &["text","model","endpoint","voice","response_format","instructions","speed","stream","save_path","audio"]));
    merge_provider_arg(&mut body, args);
    catalog::merge_provider_defaults(&mut body, cfg);

    if streaming {
        let result = app
            .upstream
            .stream_chat("/chat/completions", &body, Class::Paid.timeout_ms(None))
            .await?;
        let assembled = assemble_stream(&result.chunks);
        // extract audio delta
        let mut audio_b64 = String::new();
        let mut transcript = String::new();
        for chunk in &result.chunks {
            if let Some(delta) = chunk.pointer("/choices/0/delta") {
                if let Some(a) = delta.pointer("/audio/data").and_then(|d| d.as_str()) {
                    audio_b64.push_str(a);
                }
                if let Some(t) = delta.pointer("/audio/transcript").and_then(|d| d.as_str()) {
                    transcript.push_str(t);
                }
            }
        }
        let _ = assembled;
        if audio_b64.is_empty() {
            return Err(ToolError::new(
                ErrCode::UpstreamHttp,
                "stream ended without audio data",
            ));
        }
        let bytes = base64_decode(&audio_b64).map_err(|_| {
            ToolError::new(ErrCode::Internal, "invalid audio base64")
        })?;
        let (bytes, mime) = if format == "pcm" {
            (wrap_wav(&bytes), "audio/wav".to_string())
        } else {
            (bytes, format_to_mime(format))
        };
        let d = media::deliver(bytes, &mime, "audio", cfg, save).await?;
        let block = d.block;
        return Ok(ok_result_blocks(
            json!({
                "path": d.path,
                "bytes": d.bytes,
                "mime": d.mime,
                "transcript": transcript,
                "model": chat_model,
            }),
            None,
            block.into_iter().collect(),
        ));
    }

    let resp = app
        .upstream
        .post("/chat/completions", &body, Class::Paid, "generate_audio")
        .await?;
    let delta = resp.pointer("/choices/0/message").cloned().unwrap_or(json!({}));
    let audio = delta.get("audio").cloned().unwrap_or(json!({}));
    let data_b64 = audio.get("data").and_then(|d| d.as_str()).unwrap_or("");
    if data_b64.is_empty() {
        // maybe content has text
        let text_out = delta.get("content").and_then(|c| c.as_str()).unwrap_or("");
        return Ok(result_with_meta(
            json!({
                "content": [{"type":"text","text": media::cap_text(text_out, cfg.result_text_chars)}],
                "notes": ["Model did not return audio data."],
            }),
            meta_with(&resp, args, &chat_model),
        ));
    }
    let bytes = base64_decode(data_b64).map_err(|_| {
        ToolError::new(ErrCode::Internal, "invalid audio base64")
    })?;
    let (bytes, mime) = if format == "pcm" {
        (wrap_wav(&bytes), "audio/wav".to_string())
    } else {
        (bytes, format_to_mime(format))
    };
    let d = media::deliver(bytes, &mime, "audio", cfg, save).await?;
    let transcript = audio.get("transcript").and_then(|t| t.as_str()).unwrap_or("");
    Ok(result_with_meta_blocks(
        json!({
            "path": d.path,
            "bytes": d.bytes,
            "mime": d.mime,
            "transcript": transcript,
            "model": chat_model,
        }),
        meta_with(&resp, args, &chat_model),
        d.block.into_iter().collect(),
    ))
}

fn format_to_mime(format: &str) -> String {
    match format {
        "mp3" => "audio/mpeg".into(),
        "wav" => "audio/wav".into(),
        "flac" => "audio/flac".into(),
        "opus" => "audio/ogg".into(),
        "pcm" => "audio/wav".into(),
        "aac" => "audio/aac".into(),
        _ => "application/octet-stream".into(),
    }
}

fn wrap_wav(pcm: &[u8]) -> Vec<u8> {
    // 24kHz mono 16-bit PCM
    let sample_rate = 24000u32;
    let channels = 1u16;
    let bits = 16u16;
    let byte_rate = sample_rate * channels as u32 * (bits as u32 / 8);
    let block_align = channels * (bits / 8);
    let data_len = pcm.len() as u32;
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&byte_rate.to_le_bytes());
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&bits.to_le_bytes());
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    out.extend_from_slice(pcm);
    out
}

async fn speech_to_text(app: &App, args: &Value) -> Res<Value> {
    let media = media::load_media(
        str_arg(args, "audio").unwrap_or(""),
        "audio",
        &app.cfg,
    )
    .await?;
    let model = str_arg(args, "model")
        .map(|s| s.to_string())
        .unwrap_or_else(|| "openai/whisper-1".to_string());
    // multipart upload
    let boundary = format!("----openrouter-mcp-{}", media::uuid_suffix());
    let filename = format!("audio.{}", media::extension_for(&media.mime));
    let mut body: Vec<u8> = Vec::new();
    macro_rules! push_str {
        ($s:expr) => {
            body.extend_from_slice($s.as_bytes())
        };
    }
    push_str!(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"model\"\r\n\r\n{model}\r\n"));
    push_str!(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"{filename}\"\r\nContent-Type: {}\r\n\r\n", media.mime));
    body.extend_from_slice(&media.bytes);
    push_str!("\r\n");
    if let Some(lang) = str_arg(args, "language") {
        push_str!(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\n{lang}\r\n"));
    }
    if let Some(prompt) = str_arg(args, "prompt") {
        push_str!(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"prompt\"\r\n\r\n{prompt}\r\n"));
    }
    if let Some(fmt) = str_arg(args, "response_format") {
        push_str!(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"response_format\"\r\n\r\n{fmt}\r\n"));
    }
    if let Some(t) = num_arg(args, "temperature") {
        push_str!(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"temperature\"\r\n\r\n{t}\r\n"));
    }
    if let Some(arr) = args.get("timestamp_granularities").and_then(|v| v.as_array()) {
        for g in arr.iter().filter_map(|v| v.as_str()) {
            push_str!(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"timestamp_granularities[]\"\r\n\r\n{g}\r\n"));
        }
    }
    if let Some(d) = bool_arg(args, "diarize") {
        push_str!(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"diarize\"\r\n\r\n{d}\r\n"));
    }
    if let Some(arr) = args.get("keyterms").and_then(|v| v.as_array()) {
        for k in arr.iter().filter_map(|v| v.as_str()) {
            push_str!(format!("--{boundary}\r\nContent-Disposition: form-data; name=\"keyterms\"\r\n\r\n{k}\r\n"));
        }
    }
    push_str!(format!("--{boundary}--\r\n"));

    let parsed = app
        .upstream
        .post_multipart(
            "/audio/transcriptions",
            body,
            &format!("multipart/form-data; boundary={boundary}"),
            Class::Paid,
            16 * 1024 * 1024,
            "speech_to_text",
        )
        .await?;
    let text = parsed.get("text").and_then(|t| t.as_str()).unwrap_or("").to_string();
    Ok(result_with_meta(
        json!({ "text": text, "model": model }),
        meta_with(&parsed, args, &model),
    ))
}

// ---------- video ----------

async fn generate_video(app: &App, args: &Value) -> Res<Value> {
    let prompt = str_arg(args, "prompt").ok_or_else(|| {
        ToolError::new(ErrCode::InvalidInput, "prompt is required")
    })?;
    let cfg = &app.cfg;
    let save = str_arg(args, "save_path");
    let model = str_arg(args, "model")
        .map(|s| s.to_string())
        .unwrap_or_else(|| cfg.model_video_gen.clone());
    let wait = bool_arg(args, "wait").unwrap_or(true);
    let max_wait = num_arg(args, "max_wait_seconds").unwrap_or(600.0).clamp(1.0, 1800.0) as u64;

    // image -> first frame, last_image -> last frame (reference images)
    let mut input_images: Vec<Media> = Vec::new();
    for key in ["image", "last_image"] {
        if let Some(src) = str_arg(args, key) {
            if src.is_empty() {
                continue;
            }
            let m = media::load_media(src, "image", cfg).await?;
            let m = media::optimize_image(&m, cfg).await?;
            media::validate_image(&m).await?;
            input_images.push(m);
        }
    }

    // First frame as image_url content part (chat path)
    let mut content: Vec<Value> = vec![json!({ "type": "text", "text": prompt })];
    for m in &input_images {
        content.push(media::image_part(m));
    }
    let mut body = json!({
        "model": model,
        "messages": [{ "role": "user", "content": content }],
        "modalities": ["video","text"],
    });
    // duration maps to seconds on the video endpoints
    if let Some(d) = num_arg(args, "duration") {
        body["seconds"] = json!(d);
    }
    for k in ["resolution", "aspect_ratio", "seed"] {
        if let Some(v) = args.get(k) {
            body[k] = v.clone();
        }
    }
    merge_extra(&mut body, passthrough(args, &["prompt","model","image","last_image","duration","save_path","wait","max_wait_seconds","resolution","aspect_ratio","seed"]));
    merge_provider_arg(&mut body, args);
    catalog::merge_provider_defaults(&mut body, cfg);

    let resp = app
        .upstream
        .post("/chat/completions", &body, Class::Paid, "generate_video")
        .await?;
    // video_url may appear in message content parts or images
    let mut video_url: Option<String> = None;
    if let Some(parts) = resp.pointer("/choices/0/message/content").and_then(|c| c.as_array()) {
        for p in parts {
            if p.get("type").and_then(|t| t.as_str()) == Some("video_url") {
                video_url = p.pointer("/video_url/url").and_then(|u| u.as_str()).map(String::from);
                break;
            }
        }
    }
    if video_url.is_none() {
        if let Some(parts) = resp.pointer("/choices/0/message/images").and_then(|i| i.as_array()) {
            for p in parts {
                if let Some(u) = p.pointer("/image_url/url").and_then(|u| u.as_str()) {
                    video_url = Some(u.to_string());
                    break;
                }
            }
        }
    }
    let video_id = resp.pointer("/_meta/id").and_then(|i| i.as_str()).map(String::from)
        .or_else(|| id_of(&resp));

    if let Some(url) = video_url {
        // URL result: download or pass through
        if save.is_some() {
            let bytes = media::fetch_remote(&url, 120_000, cfg.generated_video_max_bytes).await?;
            let d = media::deliver(bytes, "video/mp4", "video", cfg, save).await?;
            return Ok(result_with_meta(
                json!({ "path": d.path, "bytes": d.bytes, "mime": d.mime, "video_id": video_id }),
                meta_with(&resp, args, &model),
            ));
        }
        return Ok(result_with_meta(
            json!({ "video_url": url, "video_id": video_id }),
            meta_with(&resp, args, &model),
        ));
    }

    // No immediate video: return video_id for polling
    let Some(vid) = video_id else {
        return Err(ToolError::new(
            ErrCode::UpstreamHttp,
            "generate_video returned neither video_url nor a generation id",
        ));
    };
    if !wait {
        return Ok(result_with_meta(
            json!({
                "video_id": vid,
                "state": "pending",
                "message": "Video generation started. Poll get_video_status with this video_id.",
            }),
            meta_with(&resp, args, &model),
        ));
    }
    // wait loop
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(max_wait);
    loop {
        smol::Timer::after(std::time::Duration::from_millis(cfg.video_poll_ms)).await;
        let status = app
            .upstream
            .get(&format!("/videos/{vid}"), "get_video_status")
            .await;
        match status {
            Ok(v) => {
                let state = v.get("status").and_then(|s| s.as_str()).unwrap_or("");
                if state == "completed" || state == "succeeded" {
                    // download content
                    let (bytes, mime) = app
                        .upstream
                        .call_bytes(
                            &format!("/videos/{vid}/content?index=0"),
                            None,
                            Class::Download,
                            None,
                            cfg.generated_video_max_bytes,
                            "get_video_status",
                        )
                        .await?;
                    let d = media::deliver(bytes, &mime, "video", cfg, save).await?;
                    return Ok(result_with_meta(
                        json!({
                            "video_id": vid,
                            "state": "completed",
                            "path": d.path,
                            "bytes": d.bytes,
                            "mime": d.mime,
                        }),
                        meta_with(&resp, args, &model),
                    ));
                }
                if state == "failed" || state == "error" {
                    let msg = v.get("error").and_then(|e| e.as_str()).unwrap_or("video generation failed");
                    return Err(ToolError::new(ErrCode::JobFailed, msg));
                }
            }
            Err(e) => {
                // transient poll errors: keep waiting unless deadline
                if std::time::Instant::now() >= deadline {
                    return Err(e);
                }
            }
        }
        if std::time::Instant::now() >= deadline {
            return Ok(result_with_meta(
                json!({
                    "video_id": vid,
                    "state": "timeout",
                    "message": "Still generating after max_wait_seconds; poll get_video_status later.",
                }),
                meta_with(&resp, args, &model),
            ));
        }
    }
}

async fn get_video_status(app: &App, args: &Value) -> Res<Value> {
    let video_id = str_arg(args, "video_id").ok_or_else(|| {
        ToolError::new(ErrCode::InvalidInput, "video_id is required")
    })?;
    let download = bool_arg(args, "download").unwrap_or(true);
    let save = str_arg(args, "save_path");
    let resp = app
        .upstream
        .get(&format!("/videos/{video_id}"), "get_video_status")
        .await?;
    let state = resp.get("status").and_then(|s| s.as_str()).unwrap_or("unknown");
    if download && (state == "completed" || state == "succeeded") {
        let (bytes, mime) = app
            .upstream
            .call_bytes(
                &format!("/videos/{video_id}/content?index=0"),
                None,
                Class::Download,
                None,
                app.cfg.generated_video_max_bytes,
                "get_video_status",
            )
            .await?;
        let d = media::deliver(bytes, &mime, "video", &app.cfg, save).await?;
        let mut out = resp.clone();
        out["path"] = json!(d.path);
        out["bytes"] = json!(d.bytes);
        out["mime"] = json!(d.mime);
        return Ok(result_with_meta(out, meta_with(&resp, args, "")));
    }
    Ok(result_with_meta(resp.clone(), meta_with(&resp, args, "")))
}

// ---------- embeddings / rerank / decide ----------

async fn embed_text(app: &App, args: &Value) -> Res<Value> {
    let input = args.get("input").cloned().unwrap_or(Value::Null);
    let model = str_arg(args, "model")
        .map(|s| s.to_string())
        .unwrap_or_else(|| "openai/text-embedding-3-small".to_string());
    let mut body = json!({ "model": model, "input": input });
    for k in ["encoding_format", "dimensions", "user", "input_type"] {
        if let Some(v) = args.get(k) {
            body[k] = v.clone();
        }
    }
    merge_extra(&mut body, passthrough(args, &["input","model","encoding_format","dimensions","user","input_type"]));
    merge_provider_arg(&mut body, args);
    catalog::merge_provider_defaults(&mut body, &app.cfg);
    let resp = app
        .upstream
        .post("/embeddings", &body, Class::Paid, "embed_text")
        .await?;
    Ok(result_with_meta(resp.clone(), meta_with(&resp, args, &model)))
}

async fn rerank_documents(app: &App, args: &Value) -> Res<Value> {
    let query = str_arg(args, "query").ok_or_else(|| {
        ToolError::new(ErrCode::InvalidInput, "query is required")
    })?;
    let documents = args.get("documents").cloned().unwrap_or(Value::Null);
    let model = str_arg(args, "model")
        .map(|s| s.to_string())
        .unwrap_or_else(|| "cohere/rerank-v3.5".to_string());
    let top_n = num_arg(args, "top_n").map(|n| n as u64);
    let mut body = json!({
        "model": model,
        "query": query,
        "documents": documents,
    });
    if let Some(t) = top_n {
        body["top_n"] = json!(t);
    }
    merge_extra(&mut body, passthrough(args, &["query","documents","model","top_n"]));
    merge_provider_arg(&mut body, args);
    catalog::merge_provider_defaults(&mut body, &app.cfg);
    let resp = app
        .upstream
        .post("/rerank", &body, Class::Paid, "rerank_documents")
        .await?;
    Ok(result_with_meta(resp.clone(), meta_with(&resp, args, &model)))
}

async fn decide(app: &App, args: &Value) -> Res<Value> {
    let questions = args.get("questions").cloned().unwrap_or(Value::Null);
    let model = str_arg(args, "model")
        .map(|s| s.to_string())
        .unwrap_or_else(|| "typesafe/jev-1.13".to_string());
    let state = args.get("state").cloned().unwrap_or(Value::Null);
    let mut body = json!({
        "model": model,
        "questions": questions,
    });
    if !state.is_null() {
        body["state"] = state;
    }
    merge_extra(&mut body, passthrough(args, &["questions","model","state"]));
    merge_provider_arg(&mut body, args);
    catalog::merge_provider_defaults(&mut body, &app.cfg);
    let resp = app
        .upstream
        .post("/decisions", &body, Class::Paid, "decide")
        .await?;
    // format summary lines
    let mut lines: Vec<String> = Vec::new();
    if let Some(answers) = resp.get("answers").and_then(|a| a.as_object()) {
        for (qid, ans) in answers {
            if let Some(choice) = ans.get("choice").and_then(|c| c.as_str()) {
                let conf = ans.get("confidence").and_then(|c| c.as_f64()).unwrap_or(0.0);
                lines.push(format!("{qid}: {choice} ({:.0}%)", conf * 100.0));
            } else if let Some(score) = ans.get("score").and_then(|s| s.as_f64()) {
                lines.push(format!("{qid}: score {:.2}", score));
            }
        }
    }
    let mut out = resp.clone();
    out["summary"] = json!(lines);
    Ok(result_with_meta(out, meta_with(&resp, args, &model)))
}

// ---------- models ----------

async fn search_models(app: &App, args: &Value) -> Res<Value> {
    app.catalog.ensure().await?;
    let query = str_arg(args, "query").unwrap_or("").to_lowercase();
    // provider is a "vendor/" id prefix (e.g. "openai")
    let provider = str_arg(args, "provider").unwrap_or("");
    // input/output are arrays of required modalities
    let input_mods: Vec<String> = args
        .get("input")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let output_mods: Vec<String> = args
        .get("output")
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
        .unwrap_or_default();
    let free_only = bool_arg(args, "free").unwrap_or(false);
    let limit = num_arg(args, "limit").unwrap_or(20.0).clamp(1.0, 100.0) as usize;
    let offset = num_arg(args, "offset").unwrap_or(0.0).max(0.0) as usize;

    let models = app.catalog.all();
    // score with the first requested modality as the ranking hint
    let filter = input_mods.first().cloned().unwrap_or_default();
    let mut scored: Vec<(i64, &Value)> = models
        .iter()
        .map(|m| (catalog::search_score(m, &query, &filter), m))
        .filter(|(s, _)| *s > 0 || query.is_empty())
        .collect();
    scored.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| {
        let ai = a.1.get("id").and_then(|i| i.as_str()).unwrap_or("");
        let bi = b.1.get("id").and_then(|i| i.as_str()).unwrap_or("");
        ai.cmp(bi)
    }));

    let mut results: Vec<Value> = Vec::new();
    for (_, m) in scored {
        let id = m.get("id").and_then(|i| i.as_str()).unwrap_or("");
        // provider filter: "openai/*" prefix
        if !provider.is_empty() {
            let prefix = provider.trim_end_matches('/');
            if !id.starts_with(&format!("{prefix}/")) && id != prefix {
                continue;
            }
        }
        // every requested input modality must be supported
        if !input_mods.iter().all(|modality| catalog::supports(m, modality)) {
            continue;
        }
        // output modalities: model must advertise each requested output
        if !output_mods.is_empty() {
            let outs = catalog::modality_set(m);
            if !output_mods.iter().all(|o| outs.iter().any(|x| x == o)) {
                continue;
            }
        }
        if free_only {
            let (pin, pout) = catalog::pricing(m);
            if !(pin == 0.0 && pout == 0.0) {
                continue;
            }
        }
        let mut item = json!({
            "id": id,
            "name": m.get("name"),
            "context_length": m.get("context_length"),
            "pricing": m.get("pricing"),
            "architecture": m.get("architecture"),
        });
        if let Some(exp) = catalog::expiration_days(m) {
            item["expires_in_days"] = json!(exp);
        }
        results.push(item);
        if results.len() >= limit + offset {
            break;
        }
    }
    let page: Vec<Value> = results.into_iter().skip(offset).take(limit).collect();
    Ok(ok_result(
        json!({
            "models": page,
            "count": page.len(),
            "total": results_len_hint(&app.catalog),
        }),
        None,
    ))
}

fn results_len_hint(cat: &Catalog) -> usize {
    cat.all().len()
}

async fn get_model_info(app: &App, args: &Value) -> Res<Value> {
    app.catalog.ensure().await?;
    let requested = str_arg(args, "model").ok_or_else(|| {
        ToolError::new(ErrCode::InvalidInput, "model is required")
    })?;
    let m = app.catalog.find(requested).ok_or_else(|| {
        ToolError::new(
            ErrCode::ModelNotFound,
            format!("Model not found: {requested}"),
        )
        .with_meta(json!({ "suggestions": ["Use search_models to find a valid id"] }))
    })?;
    let mut out = m;
    // normalize: drop huge fields
    if let Some(obj) = out.as_object_mut() {
        obj.remove("description");
    }
    if let Some(exp) = catalog::expiration_days(&out) {
        out["expires_in_days"] = json!(exp);
    }
    Ok(ok_result(out, None))
}

async fn validate_model(app: &App, args: &Value) -> Res<Value> {
    let requested = str_arg(args, "model").ok_or_else(|| {
        ToolError::new(ErrCode::InvalidInput, "model is required")
    })?;
    app.catalog.ensure().await?;
    let exists = app.catalog.has(requested);
    Ok(ok_result(
        json!({
            "model": requested,
            "valid": exists,
            "message": if exists {
                format!("{requested} exists in the OpenRouter catalog.")
            } else {
                format!("{requested} was not found in the OpenRouter catalog.")
            },
        }),
        None,
    ))
}

// ---------- misc ----------

async fn get_generation(app: &App, args: &Value) -> Res<Value> {
    let id = str_arg(args, "id").ok_or_else(|| {
        ToolError::new(ErrCode::InvalidInput, "id is required")
    })?;
    let resp = app
        .upstream
        .get(&format!("/generation?id={}", urlencoding(id)), "get_generation")
        .await?;
    Ok(ok_result(resp.clone(), Some(meta_with(&resp, args, ""))))
}

fn urlencoding(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b == b'-' || b == b'_' || b == b'.' || b == b'~' {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

async fn health_check(app: &App, _args: &Value) -> Res<Value> {
    let mut checks = json!({});
    // key info
    let key_info = app.upstream.get("/key", "health_check").await;
    match &key_info {
        Ok(v) => {
            checks["key"] = json!({
                "ok": true,
                "data": v.get("data").cloned().unwrap_or(Value::Null),
            });
        }
        Err(e) => {
            checks["key"] = json!({ "ok": false, "error": e.message });
        }
    }
    // catalog
    let catalog_ok = app.catalog.ensure().await.is_ok();
    checks["catalog"] = json!({
        "ok": catalog_ok,
        "models": app.catalog.all().len(),
    });
    // session spend
    checks["session"] = json!({
        "spent_usd": app.shared.spent(),
        "budget_usd": app.cfg.session_budget_usd,
        "pending_submits": app.shared.pending_count(),
    });
    Ok(ok_result(
        json!({
            "status": "ok",
            "version": crate::VERSION,
            "checks": checks,
        }),
        None,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn passthrough_strips_control_keys() {
        let args = json!({
            "model": "m",
            "provider": {"order": ["x"]},
            "session_id": "s",
            "temperature": 0.5,
            "custom_field": 1
        });
        let extra = passthrough(&args, &["model"]);
        assert_eq!(extra.get("temperature"), Some(&json!(0.5)));
        assert_eq!(extra.get("custom_field"), Some(&json!(1)));
        assert!(!extra.contains_key("provider"));
        assert!(!extra.contains_key("session_id"));
        assert!(!extra.contains_key("model"));
    }

    #[test]
    fn merge_provider_arg_merges() {
        let mut body = json!({ "model": "m" });
        let args = json!({ "provider": { "only": ["anthropic"], "zdr": true } });
        merge_provider_arg(&mut body, &args);
        assert_eq!(body["provider"]["only"], json!(["anthropic"]));
        assert_eq!(body["provider"]["zdr"], json!(true));
        assert_eq!(body["model"], "m");
    }

    #[test]
    fn wrap_wav_header() {
        let pcm = vec![0u8; 480];
        let wav = wrap_wav(&pcm);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(&wav[8..12], b"WAVE");
        assert_eq!(wav.len(), 44 + 480);
        // sample rate 24000 at offset 24
        assert_eq!(&wav[24..28], 24000u32.to_le_bytes().as_slice());
    }

    #[test]
    fn render_chat_extracts_content() {
        let resp = json!({
            "id": "gen-1",
            "model": "m1",
            "choices": [{ "message": { "role": "assistant", "content": "hello" }, "finish_reason": "stop" }],
            "usage": { "prompt_tokens": 1, "completion_tokens": 2, "total_tokens": 3 }
        });
        let (data, meta) = render_chat(&resp, "fallback", &json!({}));
        assert_eq!(data["content"], json!(["hello"]));
        assert_eq!(meta["id"], json!("gen-1"));
        assert_eq!(meta["model"], json!("m1"));
    }
}
