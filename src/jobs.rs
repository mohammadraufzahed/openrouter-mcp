use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::{json, Value};

use crate::error::{ErrCode, Res, ToolError};
use crate::media::{uuid_suffix, write_atomic};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum JobState {
    Running,
    Completed,
    Failed,
    Cancelled,
    OutcomeUnknown,
}

impl JobState {
    pub fn as_str(self) -> &'static str {
        match self {
            JobState::Running => "running",
            JobState::Completed => "completed",
            JobState::Failed => "failed",
            JobState::Cancelled => "cancelled",
            JobState::OutcomeUnknown => "outcome_unknown",
        }
    }
    fn parse(s: &str) -> JobState {
        match s {
            "completed" => JobState::Completed,
            "failed" => JobState::Failed,
            "cancelled" => JobState::Cancelled,
            "outcome_unknown" => JobState::OutcomeUnknown,
            _ => JobState::Running,
        }
    }
}

#[derive(Clone)]
pub struct Job {
    pub id: String,
    pub tool: String,
    pub model: String,
    pub args: Value,
    pub started_ms: u64,
    pub state: JobState,
    pub result: Option<Value>,
    pub error: Option<ToolErrorLite>,
}

#[derive(Clone)]
pub struct ToolErrorLite {
    pub code: String,
    pub message: String,
    pub meta: Value,
    pub retryable: bool,
    pub retry_after_ms: Option<u64>,
}

impl From<&ToolError> for ToolErrorLite {
    fn from(e: &ToolError) -> Self {
        ToolErrorLite {
            code: e.code.as_str().to_string(),
            message: e.message.clone(),
            meta: e.meta.clone(),
            retryable: e
                .meta
                .get("retryable")
                .and_then(|r| r.as_bool())
                .unwrap_or(false),
            retry_after_ms: e
                .meta
                .get("retry_after_seconds")
                .and_then(|s| s.as_u64())
                .map(|s| s.saturating_mul(1000)),
        }
    }
}

impl From<ToolErrorLite> for ToolError {
    fn from(e: ToolErrorLite) -> Self {
        let mut meta = e.meta;
        if e.retryable {
            if let Value::Object(m) = &mut meta {
                m.insert("retryable".into(), Value::Bool(true));
            }
        }
        if let Some(ms) = e.retry_after_ms {
            if let Value::Object(m) = &mut meta {
                m.insert(
                    "retry_after_seconds".into(),
                    Value::from((ms.saturating_add(999)) / 1000),
                );
            }
        }
        ToolError {
            code: match e.code.as_str() {
                "INVALID_INPUT" => ErrCode::InvalidInput,
                "INVALID_CREDENTIALS" => ErrCode::InvalidCredentials,
                "UNSAFE_PATH" => ErrCode::UnsafePath,
                "UNSUPPORTED_FORMAT" => ErrCode::UnsupportedFormat,
                "RESOURCE_TOO_LARGE" => ErrCode::ResourceTooLarge,
                "MODEL_NOT_FOUND" => ErrCode::ModelNotFound,
                "NOT_FOUND" => ErrCode::NotFound,
                "RATE_LIMITED" => ErrCode::RateLimited,
                "CREDITS_EXHAUSTED" => ErrCode::CreditsExhausted,
                "UPSTREAM_TIMEOUT" => ErrCode::UpstreamTimeout,
                "UPSTREAM_REFUSED" => ErrCode::UpstreamRefused,
                "OUTCOME_UNKNOWN" => ErrCode::OutcomeUnknown,
                "JOB_FAILED" => ErrCode::JobFailed,
                "JOB_STILL_RUNNING" => ErrCode::JobStillRunning,
                _ => ErrCode::UpstreamHttp,
            },
            message: e.message,
            meta,
        }
    }
}

pub struct JobRegistry {
    dir: PathBuf,
    jobs: Mutex<HashMap<String, Job>>,
}

impl JobRegistry {
    pub fn new(dir: PathBuf) -> Self {
        JobRegistry {
            dir,
            jobs: Mutex::new(HashMap::new()),
        }
    }

    fn file(&self, id: &str) -> PathBuf {
        let safe: String = id
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '_' })
            .collect();
        self.dir.join(format!("{safe}.json"))
    }

    pub async fn create(&self, tool: &str, model: &str, args: Value) -> Res<Job> {
        smol::fs::create_dir_all(&self.dir).await.map_err(|e| {
            ToolError::new(ErrCode::Internal, format!("Could not create job dir: {e}"))
        })?;
        let id = format!("chat_{}", uuid_suffix());
        let job = Job {
            id: id.clone(),
            tool: tool.to_string(),
            model: model.to_string(),
            args,
            started_ms: now_ms(),
            state: JobState::Running,
            result: None,
            error: None,
        };
        self.persist(&job).await?;
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.clone(), job.clone());
        Ok(job)
    }

    pub fn get(&self, id: &str) -> Option<Job> {
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(id)
            .cloned()
    }

    pub async fn load(&self, id: &str) -> Res<Option<Job>> {
        if let Some(j) = self.get(id) {
            return Ok(Some(j));
        }
        let f = self.file(id);
        let raw = match smol::fs::read(&f).await {
            Ok(b) => b,
            Err(_) => return Ok(None),
        };
        let v: Value = serde_json::from_slice(&raw).map_err(|e| {
            ToolError::new(ErrCode::Internal, format!("corrupt job file: {e}"))
        })?;
        let job = Job {
            id: v.get("id").and_then(|s| s.as_str()).unwrap_or(id).to_string(),
            tool: v.get("tool").and_then(|s| s.as_str()).unwrap_or("").to_string(),
            model: v.get("model").and_then(|s| s.as_str()).unwrap_or("").to_string(),
            args: v.get("args").cloned().unwrap_or(Value::Null),
            started_ms: v.get("started_ms").and_then(|n| n.as_u64()).unwrap_or(0),
            state: JobState::parse(v.get("state").and_then(|s| s.as_str()).unwrap_or("running")),
            result: v.get("result").cloned(),
            error: v.get("error").map(|e| ToolErrorLite {
                    code: e.get("code").and_then(|c| c.as_str()).unwrap_or("INTERNAL").to_string(),
                    message: e.get("message").and_then(|m| m.as_str()).unwrap_or("").to_string(),
                    meta: e.get("meta").cloned().unwrap_or(Value::Null),
                    retryable: e.get("retryable").and_then(|r| r.as_bool()).unwrap_or(false),
                    retry_after_ms: e.get("retry_after_ms").and_then(|r| r.as_u64()),
                }),
        };
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), job.clone());
        Ok(Some(job))
    }

    async fn persist(&self, job: &Job) -> Res<()> {
        let f = self.file(&job.id);
        let v = json!({
            "id": job.id,
            "tool": job.tool,
            "model": job.model,
            "args": job.args,
            "started_ms": job.started_ms,
            "state": job.state.as_str(),
            "result": job.result,
            "error": job.error.as_ref().map(|e| json!({
                "code": e.code,
                "message": e.message,
                "meta": e.meta,
                "retryable": e.retryable,
                "retry_after_ms": e.retry_after_ms,
            })),
        });
        let bytes = serde_json::to_vec_pretty(&v).unwrap_or_default();
        write_atomic(&f, &bytes).await
    }

    pub async fn finish(
        &self,
        id: &str,
        state: JobState,
        result: Option<Value>,
        error: Option<&ToolError>,
    ) -> Res<()> {
        let job = match self.load(id).await? {
            Some(j) => j,
            None => return Ok(()),
        };
        let snapshot = Job {
            state,
            result,
            error: error.map(ToolErrorLite::from),
            ..job
        };
        self.persist(&snapshot).await?;
        self.jobs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), snapshot);
        Ok(())
    }
}

pub fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Registry of live cancellable tasks keyed by job id.
pub struct TaskRegistry {
    tasks: Mutex<HashMap<String, smol::channel::Sender<()>>>,
}

impl TaskRegistry {
    pub fn new() -> Self {
        TaskRegistry {
            tasks: Mutex::new(HashMap::new()),
        }
    }

    pub fn register(&self, id: &str) -> smol::channel::Receiver<()> {
        let (tx, rx) = smol::channel::bounded::<()>(1);
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(id.to_string(), tx);
        rx
    }

    pub fn unregister(&self, id: &str) {
        self.tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id);
    }

    pub fn cancel(&self, id: &str) -> bool {
        if let Some(tx) = self
            .tasks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(id)
        {
            let _ = tx.try_send(());
            true
        } else {
            false
        }
    }
}
