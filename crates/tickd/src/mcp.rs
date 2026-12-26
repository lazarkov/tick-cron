//! `tickd mcp`: a Model Context Protocol server on stdin/stdout, so an AI assistant (Claude
//! Code, Claude Desktop, Cursor, ...) can ask a running tickd about jobs, runs, alerts and the
//! audit log. Every tool only reads; the read-only token is enough.
//!
//! The transport is MCP's stdio one: one JSON-RPC 2.0 message per line. Logs go to stderr.
use crate::client::{Client, is_problem};
use serde_json::{Value, json};
use tick_api::{JobStatus, Run, RunStatus};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

/// Protocol versions this server speaks, newest first.
const VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Read-only access to tickd, the control plane of the Tick cron \
daemon: the cron jobs of every host that reports to it, their runs (exit code, duration, \
output), open and resolved alerts (failed, missed, late, too long) and the audit log of \
schedule changes. Jobs are named by ID or by name (add host when a name is on several hosts). \
Times are UTC (RFC 3339).";

/// Longest stdout or stderr tail returned per run.
const OUTPUT_MAX: usize = 4000;

fn tools() -> Value {
    let job = json!({"type": "string", "description": "Job name (e.g. nightly-db) or job ID"});
    let host = json!({"type": "string", "description": "Host name, to filter or to pick among jobs with the same name"});
    let ro = json!({"readOnlyHint": true, "destructiveHint": false, "idempotentHint": true, "openWorldHint": false});
    json!([
        {
            "name": "list_jobs",
            "title": "List cron jobs",
            "description": "Every cron job tickd knows, per host: schedule, command, user, last run (status, exit code, when), next expected run and open alerts. Use problems_only to see only jobs that are failing, missed, late or have open alerts.",
            "inputSchema": {"type": "object", "properties": {
                "host": host,
                "problems_only": {"type": "boolean", "description": "Only jobs with an open alert or a failed last run"}
            }, "additionalProperties": false},
            "annotations": ro
        },
        {
            "name": "get_job",
            "title": "Job details",
            "description": "One job in full: its crontab definition and # tick: settings (retries, timeout, checks), where its alerts go, its alerts and its most recent runs with their output.",
            "inputSchema": {"type": "object", "properties": {
                "job": job, "host": host,
                "runs": {"type": "integer", "minimum": 0, "maximum": 100, "description": "Recent runs to include (default 5)"}
            }, "required": ["job"], "additionalProperties": false},
            "annotations": ro
        },
        {
            "name": "list_runs",
            "title": "Job run history",
            "description": "A job's runs, newest first: start time, status, attempt, exit code, duration, reason, failed checks and the tail of stdout and stderr.",
            "inputSchema": {"type": "object", "properties": {
                "job": job, "host": host,
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "Runs to return (default 20)"},
                "failed_only": {"type": "boolean", "description": "Only failed and timed-out runs"}
            }, "required": ["job"], "additionalProperties": false},
            "annotations": ro
        },
        {
            "name": "list_alerts",
            "title": "List alerts",
            "description": "Alerts tickd raised: a run failed, a run was missed, started late or ran too long. Open ones by default.",
            "inputSchema": {"type": "object", "properties": {
                "include_resolved": {"type": "boolean", "description": "Also resolved alerts"},
                "job": job, "host": host
            }, "additionalProperties": false},
            "annotations": ro
        },
        {
            "name": "get_audit_log",
            "title": "Audit log",
            "description": "Changes tickd recorded, newest first: jobs added, removed or rescheduled on each host, and host token events.",
            "inputSchema": {"type": "object", "properties": {
                "host": host,
                "limit": {"type": "integer", "minimum": 1, "maximum": 1000, "description": "Entries to return (default 50)"}
            }, "additionalProperties": false},
            "annotations": ro
        }
    ])
}

fn cut(s: &str) -> String {
    if s.len() <= OUTPUT_MAX {
        return s.to_string();
    }
    let mut i = s.len() - OUTPUT_MAX;
    while !s.is_char_boundary(i) {
        i += 1;
    }
    format!("…{}", &s[i..])
}

fn run_json(r: &Run) -> Value {
    let mut v = serde_json::to_value(r).unwrap_or(Value::Null);
    if let Some(m) = v.as_object_mut() {
        for k in ["stdout_tail", "stderr_tail"] {
            if let Some(Value::String(s)) = m.get(k) {
                let c = cut(s);
                m.insert(k.into(), Value::String(c));
            }
        }
        if let Some(f) = r.finished {
            m.insert(
                "duration_ms".into(),
                json!((f.as_millisecond() - r.started.as_millisecond()).max(0)),
            );
        }
    }
    v
}

/// A job without its last run's output: lists stay short.
fn job_json(j: &JobStatus) -> Value {
    let mut v = serde_json::to_value(j).unwrap_or(Value::Null);
    if let Some(Value::Object(lr)) = v.get_mut("last_run") {
        lr.remove("stdout_tail");
        lr.remove("stderr_tail");
    }
    if let Some(m) = v.as_object_mut() {
        m.insert("needs_attention".into(), json!(is_problem(j)));
    }
    v
}

fn s_arg<'a>(a: &'a Value, k: &str) -> Option<&'a str> {
    a.get(k).and_then(Value::as_str).filter(|s| !s.is_empty())
}

fn n_arg(a: &Value, k: &str, default: u64, max: u64) -> usize {
    a.get(k).and_then(Value::as_u64).unwrap_or(default).min(max) as usize
}

async fn call(c: &Client, name: &str, a: &Value) -> Result<Value, String> {
    let host = s_arg(a, "host");
    match name {
        "list_jobs" => {
            let mut jobs = c.jobs().await?;
            jobs.retain(|j| host.is_none_or(|h| j.spec.host == h));
            if a.get("problems_only").and_then(Value::as_bool) == Some(true) {
                jobs.retain(is_problem);
            }
            Ok(json!({"jobs": jobs.iter().map(job_json).collect::<Vec<_>>(), "count": jobs.len()}))
        }
        "get_job" => {
            let job = c
                .resolve(s_arg(a, "job").ok_or("job is required")?, host)
                .await?;
            let n = n_arg(a, "runs", 5, 100);
            let runs = if n > 0 {
                c.runs(&job.spec.id, n).await?
            } else {
                vec![]
            };
            let alerts = c.alerts(true, Some(&job.spec.id)).await?;
            let routes = c.routes(&job.spec.id).await.unwrap_or(Value::Null);
            Ok(json!({
                "job": job_json(&job),
                "alert_routes": routes,
                "alerts": alerts,
                "recent_runs": runs.iter().map(run_json).collect::<Vec<_>>(),
            }))
        }
        "list_runs" => {
            let job = c
                .resolve(s_arg(a, "job").ok_or("job is required")?, host)
                .await?;
            let mut runs = c
                .runs(&job.spec.id, n_arg(a, "limit", 20, 1000).max(1))
                .await?;
            if a.get("failed_only").and_then(Value::as_bool) == Some(true) {
                runs.retain(|r| matches!(r.status, RunStatus::Failed | RunStatus::TimedOut));
            }
            Ok(
                json!({"job_id": job.spec.id, "runs": runs.iter().map(run_json).collect::<Vec<_>>()}),
            )
        }
        "list_alerts" => {
            let job = match s_arg(a, "job") {
                Some(j) => Some(c.resolve(j, host).await?.spec.id),
                None => None,
            };
            let all = a.get("include_resolved").and_then(Value::as_bool) == Some(true);
            let mut alerts = c.alerts(all, job.as_deref()).await?;
            if let (Some(h), None) = (host, &job) {
                let prefix = format!("{h}:");
                alerts.retain(|al| al.job_id.starts_with(&prefix));
            }
            Ok(json!({"alerts": alerts, "count": alerts.len()}))
        }
        "get_audit_log" => {
            let entries = c.audit(host, n_arg(a, "limit", 50, 1000).max(1)).await?;
            Ok(json!({"entries": entries}))
        }
        _ => Err(format!("unknown tool {name:?}")),
    }
}

fn reply(id: &Value, result: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "result": result})
}

fn error(id: &Value, code: i64, msg: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": msg}})
}

/// Answers one message; None for notifications (no `id`).
pub async fn handle(c: &Client, msg: &Value) -> Option<Value> {
    let id = msg.get("id")?.clone();
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let params = msg.get("params").cloned().unwrap_or(json!({}));
    Some(match method {
        "initialize" => {
            let asked = params
                .get("protocolVersion")
                .and_then(Value::as_str)
                .unwrap_or("");
            let v = VERSIONS
                .iter()
                .find(|v| **v == asked)
                .unwrap_or(&VERSIONS[0]);
            reply(
                &id,
                json!({
                    "protocolVersion": v,
                    "capabilities": {"tools": {"listChanged": false}},
                    "serverInfo": {"name": "tickd", "title": "tickd (Tick control plane)", "version": env!("CARGO_PKG_VERSION")},
                    "instructions": INSTRUCTIONS,
                }),
            )
        }
        "ping" => reply(&id, json!({})),
        "tools/list" => reply(&id, json!({"tools": tools()})),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            if !tools()
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t["name"] == name))
            {
                return Some(error(&id, -32602, &format!("unknown tool {name:?}")));
            }
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            match call(c, name, &args).await {
                Ok(v) => reply(
                    &id,
                    json!({
                        "content": [{"type": "text", "text": serde_json::to_string_pretty(&v).unwrap_or_default()}],
                        "isError": false
                    }),
                ),
                Err(e) => reply(
                    &id,
                    json!({"content": [{"type": "text", "text": e}], "isError": true}),
                ),
            }
        }
        _ => error(&id, -32601, &format!("method not found: {method}")),
    })
}

/// Serves MCP until the input ends.
pub async fn serve(
    c: &Client,
    input: impl AsyncRead + Unpin,
    mut output: impl AsyncWrite + Unpin,
) -> Result<(), String> {
    let mut lines = BufReader::new(input).lines();
    while let Some(line) = lines.next_line().await.map_err(|e| format!("stdin: {e}"))? {
        if line.trim().is_empty() {
            continue;
        }
        let answer = match serde_json::from_str::<Value>(&line) {
            Ok(msg) if msg.is_object() => handle(c, &msg).await,
            Ok(_) => Some(error(
                &Value::Null,
                -32600,
                "expected one JSON-RPC message per line",
            )),
            Err(e) => Some(error(&Value::Null, -32700, &format!("parse error: {e}"))),
        };
        if let Some(a) = answer {
            let mut s = serde_json::to_string(&a).map_err(|e| e.to_string())?;
            s.push('\n');
            output
                .write_all(s.as_bytes())
                .await
                .map_err(|e| format!("stdout: {e}"))?;
            output.flush().await.map_err(|e| format!("stdout: {e}"))?;
        }
    }
    Ok(())
}
