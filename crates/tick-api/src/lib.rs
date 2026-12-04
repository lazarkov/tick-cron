//! JSON wire types shared by the Tick agent (`tick`) and the control plane (`tickd`).
//! Port of the Go package `tick/api`; field names and JSON shapes are unchanged.
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One scheduled job as an agent sees it (pushed as inventory).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct JobSpec {
    /// Stable: host + source file + name (or line hash).
    pub id: String,
    pub host: String,
    /// From `# tick: name=` or derived from the command.
    pub name: String,
    /// Raw schedule expression, e.g. `*/5 * * * *` or `@daily`.
    pub schedule: String,
    /// IANA name; empty = host local.
    pub timezone: String,
    pub command: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub user: String,
    /// File path + line.
    pub source: String,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub annotations: BTreeMap<String, String>,
}

/// Outcome of a run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Started,
    Succeeded,
    /// Non-zero exit, signal, or assertion failure.
    Failed,
    TimedOut,
    /// E.g. overlap lock held.
    Skipped,
    /// Shadow mode: seen in syslog, exit code unknown.
    Observed,
}

/// One execution of a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub job_id: String,
    pub host: String,
    pub scheduled: Option<Timestamp>,
    pub started: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<Timestamp>,
    pub status: RunStatus,
    pub exit_code: i32,
    pub attempt: u32,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub reason: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stdout_tail: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub stderr_tail: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub assertions: Vec<AssertionResult>,
}

/// Outcome of one `# tick: expect.*` check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssertionResult {
    pub key: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub detail: String,
}

/// What agents send to `POST /v1/runs` (batched as a JSON array).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunEvent {
    pub run: Run,
}

/// Kind of heartbeat ping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HeartbeatKind { Success, Start, Fail }

/// A ping for a job that runs elsewhere (GitHub Actions, Kubernetes, cloud schedulers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    pub token: String,
    pub kind: HeartbeatKind,
    pub at: Timestamp,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
}

/// Why the control plane is alerting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind { Failed, Missed, Late, TooLong }

/// An open or resolved problem with a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    pub id: String,
    pub job_id: String,
    pub kind: AlertKind,
    pub opened: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Timestamp>,
    pub message: String,
}

/// A JobSpec enriched with control-plane state (`GET /v1/jobs`). JobSpec fields stay top-level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStatus {
    #[serde(flatten)]
    pub spec: JobSpec,
    pub first_seen: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_run: Option<Run>,
    /// None if the schedule has no periodic fire time.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_expected: Option<Timestamp>,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub schedule_error: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub open_alerts: Vec<AlertKind>,
}

/// One record in the control plane's audit log (schedule changes per inventory push).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub id: i64,
    pub host: String,
    pub at: Timestamp,
    /// `host:<name>` or `admin`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub actor: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub job_id: String,
    /// `added` | `removed` | `changed` | free-form.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
    pub message: String,
}

/// Returned once when the control plane mints a per-host bearer token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostToken { pub host: String, pub token: String }

/// Annotation keys a `# tick:` crontab comment may carry. `expect.*` keys live in tick-assert.
/// Every key must have a consumer; tick-crontab has a drift test.
pub mod annotations {
    pub const NAME: &str = "name";
    pub const RETRIES: &str = "retries";
    pub const BACKOFF: &str = "backoff";
    pub const TIMEOUT: &str = "timeout";
    pub const LOCK: &str = "lock";
    pub const CATCHUP: &str = "catchup";
    pub const ALERT: &str = "alert";
    pub const LATE: &str = "late";
    pub const PING: &str = "ping";
    /// Keys the agent acts on.
    pub const AGENT: &[&str] = &[NAME, RETRIES, BACKOFF, TIMEOUT, LOCK, CATCHUP];
    /// Keys the control plane acts on.
    pub const CONTROL_PLANE: &[&str] = &[ALERT, LATE, PING, TIMEOUT];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_round_trips_and_omits_empty_fields() {
        let r = Run {
            id: "r1".into(), job_id: "h:j".into(), host: "h".into(), scheduled: None,
            started: "2026-12-04T09:00:00Z".parse().unwrap(), finished: None,
            status: RunStatus::TimedOut, exit_code: 124, attempt: 1, reason: String::new(),
            stdout_tail: String::new(), stderr_tail: String::new(), assertions: vec![],
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains("\"status\":\"timed_out\""));
        assert!(!j.contains("finished") && !j.contains("reason"));
        assert_eq!(serde_json::from_str::<Run>(&j).unwrap(), r);
    }

    #[test]
    fn job_status_flattens_spec() {
        let s = JobStatus { spec: JobSpec { id: "h:j".into(), ..Default::default() }, first_seen: Timestamp::UNIX_EPOCH,
            last_run: None, next_expected: None, schedule_error: String::new(), open_alerts: vec![AlertKind::TooLong] };
        let v: serde_json::Value = serde_json::to_value(&s).unwrap();
        assert_eq!(v["id"], "h:j");
        assert_eq!(v["open_alerts"][0], "too_long");
    }
}
