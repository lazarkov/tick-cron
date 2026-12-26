//! JSON wire types shared by the tick agent (`tick`) and the control plane (`tickd`).
//! Port of the Go package `tick/api`; field names and JSON shapes are unchanged.
#![forbid(unsafe_code)]
use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One scheduled job as an agent sees it (pushed as inventory). Missing JSON fields are empty,
/// as in Go.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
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
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub job_id: String,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub scheduled: Option<Timestamp>,
    #[serde(default)]
    pub started: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finished: Option<Timestamp>,
    pub status: RunStatus,
    #[serde(default)]
    pub exit_code: i32,
    #[serde(default)]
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
    #[serde(default)]
    pub key: String,
    #[serde(default)]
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
pub enum HeartbeatKind {
    Success,
    Start,
    Fail,
}

/// A ping for a job that runs elsewhere (GitHub Actions, Kubernetes, cloud schedulers).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Heartbeat {
    #[serde(default)]
    pub token: String,
    pub kind: HeartbeatKind,
    #[serde(default)]
    pub at: Timestamp,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub body: String,
}

/// Why the control plane is alerting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AlertKind {
    Failed,
    Missed,
    Late,
    TooLong,
}

/// An open or resolved problem with a job.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Alert {
    #[serde(default)]
    pub id: String,
    #[serde(default)]
    pub job_id: String,
    pub kind: AlertKind,
    #[serde(default)]
    pub opened: Timestamp,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<Timestamp>,
    #[serde(default)]
    pub message: String,
}

/// A JobSpec enriched with control-plane state (`GET /v1/jobs`). JobSpec fields stay top-level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobStatus {
    #[serde(flatten)]
    pub spec: JobSpec,
    #[serde(default)]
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
    #[serde(default)]
    pub id: i64,
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub at: Timestamp,
    /// `host:<name>` or `admin`.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub actor: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub job_id: String,
    /// `added` | `removed` | `changed` | free-form.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub action: String,
    #[serde(default)]
    pub message: String,
}

/// Returned once when the control plane mints a per-host bearer token.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct HostToken {
    pub host: String,
    pub token: String,
}

/// Annotation keys a `# tick:` crontab comment may carry. `expect.*` keys live in tick-assert.
/// Every key must have a consumer; tick-crontab has a drift test.
/// The line protocol between the agent and its `tick-uplink` helper process: one JSON value per
/// line, [`HelperConfig`] then [`Request`]s on the helper's stdin, [`Reply`]s on its stdout.
/// The agent itself links no HTTP or TLS code; only the helper talks to tickd.
pub mod helper {
    use super::{JobSpec, RunEvent};
    use serde::{Deserialize, Serialize};

    /// The first line: the client settings (the token travels here, never in argv or env).
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct HelperConfig {
        pub url: String,
        pub host: String,
        pub token: String,
        pub spool_dir: String,
        /// Zero: the client's defaults.
        pub attempts: u32,
        pub base_backoff_ms: u64,
        pub max_backoff_ms: u64,
    }

    /// What the agent asks. Every request but `Enqueue` and `Cancel` gets one [`Reply`] with its
    /// `id`; the config line gets the reply with id 0.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(rename_all = "snake_case")]
    pub enum Request {
        /// Buffer a run event (no reply).
        Enqueue(Box<RunEvent>),
        /// Replace this host's job inventory.
        Inventory { id: u64, jobs: Vec<JobSpec> },
        /// Deliver buffered and spooled events now.
        Flush { id: u64 },
        /// Events waiting in the buffer and the spool.
        Pending { id: u64 },
        /// Deliver every `every_ms` until canceled; replies when the loop ends.
        Run { id: u64, every_ms: u64 },
        /// Cancel request `id` (no reply of its own).
        Cancel { id: u64 },
    }

    /// The outcome of a request.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
    pub struct Reply {
        pub id: u64,
        /// Empty: success.
        #[serde(default, skip_serializing_if = "String::is_empty")]
        pub err: String,
        /// The failure left the data in the spool for a later attempt.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        pub spooled: bool,
        /// For `Pending`.
        #[serde(default)]
        pub pending: usize,
    }
}

pub mod annotations {
    pub const NAME: &str = "name";
    pub const RETRIES: &str = "retries";
    pub const BACKOFF: &str = "backoff";
    pub const TIMEOUT: &str = "timeout";
    pub const LOCK: &str = "lock";
    /// When to mail a run's output: output (cron's rule), failure or never.
    pub const MAIL: &str = "mail";
    pub const CATCHUP: &str = "catchup";
    pub const ALERT: &str = "alert";
    pub const LATE: &str = "late";
    pub const PING: &str = "ping";
    /// Keys the agent acts on.
    pub const AGENT: &[&str] = &[NAME, RETRIES, BACKOFF, TIMEOUT, LOCK, CATCHUP, MAIL];
    /// Keys the control plane acts on.
    pub const CONTROL_PLANE: &[&str] = &[ALERT, LATE, PING, TIMEOUT];
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn run_round_trips_and_omits_empty_fields() {
        let r = Run {
            id: "r1".into(),
            job_id: "h:j".into(),
            host: "h".into(),
            scheduled: None,
            started: "2026-12-04T09:00:00Z".parse().unwrap(),
            finished: None,
            status: RunStatus::TimedOut,
            exit_code: 124,
            attempt: 1,
            reason: String::new(),
            stdout_tail: String::new(),
            stderr_tail: String::new(),
            assertions: vec![],
        };
        let j = serde_json::to_string(&r).unwrap();
        assert!(j.contains("\"status\":\"timed_out\""));
        assert!(!j.contains("finished") && !j.contains("reason"));
        assert_eq!(serde_json::from_str::<Run>(&j).unwrap(), r);
    }

    #[test]
    fn job_status_flattens_spec() {
        let s = JobStatus {
            spec: JobSpec {
                id: "h:j".into(),
                ..Default::default()
            },
            first_seen: Timestamp::UNIX_EPOCH,
            last_run: None,
            next_expected: None,
            schedule_error: String::new(),
            open_alerts: vec![AlertKind::TooLong],
        };
        let v: serde_json::Value = serde_json::to_value(&s).unwrap();
        assert_eq!(v["id"], "h:j");
        assert_eq!(v["open_alerts"][0], "too_long");
    }

    // Go's encoding/json leaves missing fields at their zero value; so do we, except for the
    // status/kind enums, which have no zero value (Go rejects "" for them as well).
    #[test]
    fn partial_json_takes_zero_values() {
        let j: JobSpec = serde_json::from_str(r#"{"id":"h:j","schedule":"@daily"}"#).unwrap();
        assert_eq!(
            (j.id.as_str(), j.schedule.as_str(), j.host.as_str()),
            ("h:j", "@daily", "")
        );
        let ev: RunEvent =
            serde_json::from_str(r#"{"run":{"id":"r1","status":"started"}}"#).unwrap();
        assert_eq!(
            (ev.run.id.as_str(), ev.run.attempt, ev.run.scheduled),
            ("r1", 0, None)
        );
        assert_eq!(ev.run.started, Timestamp::UNIX_EPOCH);
        assert!(serde_json::from_str::<Run>(r#"{"id":"r1"}"#).is_err());
        let a: AssertionResult = serde_json::from_str("{}").unwrap();
        assert!(!a.ok && a.key.is_empty());
        let h: Heartbeat = serde_json::from_str(r#"{"kind":"fail"}"#).unwrap();
        assert_eq!(h.kind, HeartbeatKind::Fail);
        let al: Alert = serde_json::from_str(r#"{"kind":"missed"}"#).unwrap();
        assert_eq!(al.kind, AlertKind::Missed);
        let e: AuditEntry = serde_json::from_str(r#"{"action":"added"}"#).unwrap();
        assert_eq!(e.action, "added");
        let t: HostToken = serde_json::from_str(r#"{"host":"web1"}"#).unwrap();
        assert!(t.token.is_empty());
        let s: JobStatus = serde_json::from_str(r#"{"id":"h:j"}"#).unwrap();
        assert_eq!(s.spec.id, "h:j");
    }
}

/// File-system checks shared by the root daemon's state, lock and journal code.
pub mod fsutil {
    use std::path::Path;

    /// Every existing component of `dir` must be owned by `uid` or root and not writable by
    /// group or others (a sticky ancestor such as /tmp is fine; the directory itself must not
    /// be a symlink). Root uses this with uid 0 before writing state into `dir`, so no other
    /// user can have planted the directory or swap a component for a symlink.
    pub fn check_dir_owned_by(dir: &Path, uid: u32) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt;
        let dir = if dir.is_absolute() {
            dir.to_path_buf()
        } else {
            std::env::current_dir()
                .map_err(|e| e.to_string())?
                .join(dir)
        };
        let mut first = true;
        for c in dir.ancestors() {
            let Ok(m) = std::fs::symlink_metadata(c) else {
                continue; // not created yet
            };
            let what = c.display();
            if m.file_type().is_symlink() && first {
                return Err(format!("{what} is a symlink"));
            }
            if m.uid() != uid && m.uid() != 0 {
                return Err(format!("{what} is owned by uid {}, not root", m.uid()));
            }
            let sticky = m.mode() & 0o1000 != 0;
            if m.mode() & 0o022 != 0 && (first || !sticky) {
                return Err(format!(
                    "{what} is writable by group or others (mode {:o})",
                    m.mode() & 0o7777
                ));
            }
            first = false;
        }
        Ok(())
    }
}
