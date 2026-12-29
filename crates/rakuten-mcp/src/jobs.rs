//! In-memory download job registry: `download` starts a job, `job_status` polls it.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde::Serialize;

/// How a download job fetches a transfer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    PerFile,
    Zip,
    ZipExtract,
}

impl Mode {
    /// Parse the tool argument; unknown values are an error, not a silent default.
    pub fn parse(s: &str) -> Result<Self, String> {
        match s {
            "per-file" => Ok(Self::PerFile),
            "zip" => Ok(Self::Zip),
            "zip-extract" => Ok(Self::ZipExtract),
            other => Err(format!(
                "unknown mode {other:?} (expected per-file | zip | zip-extract)"
            )),
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::PerFile => "per-file",
            Self::Zip => "zip",
            Self::ZipExtract => "zip-extract",
        }
    }
}

/// Serializable job state, as reported by `job_status`.
#[derive(Debug, Clone, Serialize)]
pub struct Job {
    pub job_id: String,
    pub link: String,
    pub mode: &'static str,
    /// `running` | `completed` | `failed`
    pub status: &'static str,
    /// Units of work: files (per-file) or entries/bytes (zip modes); 0 until known.
    pub total: usize,
    pub done: usize,
    pub failed: usize,
    /// Raw archive bytes received (zip modes).
    pub bytes_done: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub result: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

struct JobEntry {
    job: Job,
}

/// Shared registry of download jobs, keyed by id.
#[derive(Default)]
pub struct JobManager {
    next: AtomicU64,
    jobs: Mutex<HashMap<String, JobEntry>>,
}

impl JobManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a new running job; returns its id.
    pub fn create(&self, link: &str, mode: Mode) -> String {
        let id = format!("job-{}", self.next.fetch_add(1, Ordering::Relaxed) + 1);
        let job = Job {
            job_id: id.clone(),
            link: link.to_string(),
            mode: mode.as_str(),
            status: "running",
            total: 0,
            done: 0,
            failed: 0,
            bytes_done: 0,
            result: None,
            error: None,
        };
        self.jobs
            .lock()
            .expect("job map poisoned")
            .insert(id.clone(), JobEntry { job });
        id
    }

    /// Mutate a job in place (progress updates); a no-op for unknown ids.
    pub fn update(&self, id: &str, f: impl FnOnce(&mut Job)) {
        if let Some(entry) = self.jobs.lock().expect("job map poisoned").get_mut(id) {
            f(&mut entry.job);
        }
    }

    pub fn complete(&self, id: &str, result: serde_json::Value) {
        self.update(id, |j| {
            j.status = "completed";
            j.result = Some(result);
        });
    }

    pub fn fail(&self, id: &str, error: String) {
        self.update(id, |j| {
            j.status = "failed";
            j.error = Some(error);
        });
    }

    /// A point-in-time copy of a job; `None` for unknown ids.
    pub fn snapshot(&self, id: &str) -> Option<Job> {
        self.jobs
            .lock()
            .expect("job map poisoned")
            .get(id)
            .map(|e| e.job.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn mode_parse() {
        assert_eq!(Mode::parse("per-file").unwrap(), Mode::PerFile);
        assert_eq!(Mode::parse("zip").unwrap(), Mode::Zip);
        assert_eq!(Mode::parse("zip-extract").unwrap(), Mode::ZipExtract);
        assert!(Mode::parse("tar").is_err());
    }

    #[test]
    fn lifecycle() {
        let jm = JobManager::new();
        let a = jm.create("linkA", Mode::PerFile);
        let b = jm.create("linkB", Mode::Zip);
        assert_ne!(a, b);

        jm.update(&a, |j| {
            j.total = 3;
            j.done = 2;
        });
        let snap = jm.snapshot(&a).unwrap();
        assert_eq!(snap.status, "running");
        assert_eq!((snap.total, snap.done, snap.failed), (3, 2, 0));

        jm.complete(&a, json!({"succeeded": 3, "failed": 0}));
        let snap = jm.snapshot(&a).unwrap();
        assert_eq!(snap.status, "completed");
        assert_eq!(snap.result.unwrap()["succeeded"], 3);
        assert!(snap.error.is_none());

        jm.fail(&b, "boom".into());
        let snap = jm.snapshot(&b).unwrap();
        assert_eq!(snap.status, "failed");
        assert_eq!(snap.error.as_deref(), Some("boom"));

        assert!(jm.snapshot("job-999").is_none());
        // update on unknown id is a no-op, not a panic
        jm.update("job-999", |j| j.done += 1);
    }

    #[test]
    fn job_serializes_without_optional_fields() {
        let jm = JobManager::new();
        let id = jm.create("L", Mode::ZipExtract);
        let v = serde_json::to_value(jm.snapshot(&id).unwrap()).unwrap();
        assert_eq!(v["mode"], "zip-extract");
        assert_eq!(v["status"], "running");
        assert!(v.get("result").is_none());
        assert!(v.get("error").is_none());
    }
}
