//! `tick logs`: show recorded runs from the local journal.
use crate::flags::FlagSet;
use crate::{App, journal_flag, local_time, parse_since, status_str};
use std::path::PathBuf;
use tick_api::Run;
use tick_assert::go;
use tick_journal::{Query, Store};

pub fn cmd_logs(app: &App, args: &[String]) -> i32 {
    let mut fs = FlagSet::new("logs");
    fs.usage =
        "usage: tick logs [job] [--failed] [--since 24h] [--limit N] [--output] [--json]".into();
    journal_flag(&mut fs, app);
    fs.bool("failed", false, "only failed and timed-out runs");
    fs.string(
        "since",
        "",
        "only runs started after this: a duration (24h, 7d) or a date (2026-12-01)",
    );
    fs.int("limit", 20, "maximum runs to show (0 = all)");
    fs.bool("json", false, "print runs as JSON lines");
    fs.bool("output", false, "include captured stdout/stderr");
    let Ok(pos) = app.parse_flags(&mut fs, args) else {
        return 2;
    };
    if pos.len() > 1 {
        app.usage(&fs);
        return 2;
    }
    let mut q = Query {
        only_failed: fs.get_bool("failed"),
        limit: usize::try_from(fs.get_int("limit")).unwrap_or(0),
        ..Query::default()
    };
    if let Some(job) = pos.first() {
        q.job_id = job.clone();
    }
    match parse_since(
        &fs.get_str("since"),
        jiff::Timestamp::now(),
        &tick_cronexpr::local(),
    ) {
        Ok(s) => q.since = s,
        Err(e) => return app.errorf(&e),
    }
    let jpath = PathBuf::from(fs.get_str("journal"));
    if !jpath.exists() {
        return app.errorf(&format!(
            "no journal at {} yet (runs are recorded by tick exec and tick run)",
            jpath.display()
        ));
    }
    let store = match tick_journal::Sqlite::open(&jpath) {
        Ok(s) => s,
        Err(e) => return app.errorf(&e.to_string()),
    };
    let runs = store.runs(&q);
    let _ = store.close();
    let runs = match runs {
        Ok(r) => r,
        Err(e) => return app.errorf(&e.to_string()),
    };
    if fs.get_bool("json") {
        let mut s = String::new();
        for r in &runs {
            s.push_str(&serde_json::to_string(r).unwrap_or_default());
            s.push('\n');
        }
        app.out(&s);
        return 0;
    }
    if runs.is_empty() {
        app.out("no runs match\n");
        return 0;
    }
    // Oldest first reads naturally in a terminal; the query returned newest first.
    let mut s = String::new();
    for r in runs.iter().rev() {
        s.push_str(&format_run(r, fs.get_bool("output")));
    }
    app.out(&s);
    0
}

/// `s` safe to print on a terminal: control characters (escape sequences, carriage returns,
/// backspaces, newlines in a one-line field) are shown escaped, as `\x1b` or `\u{9b}`. Job
/// names, reasons and output come from the jobs' owners and are read by root.
pub fn printable(s: &str) -> std::borrow::Cow<'_, str> {
    if !s.chars().any(|c| c.is_control() && c != '\t') {
        return s.into();
    }
    let mut out = String::with_capacity(s.len() + 8);
    for c in s.chars() {
        match c {
            '\t' => out.push(c),
            c if (c as u32) < 0x80 && c.is_control() => {
                out.push_str(&format!("\\x{:02x}", c as u32));
            }
            c if c.is_control() => out.push_str(&format!("\\u{{{:x}}}", c as u32)),
            c => out.push(c),
        }
    }
    out.into()
}

/// One run as `tick logs` prints it.
pub fn format_run(r: &Run, output: bool) -> String {
    let dur = match r.finished {
        Some(f) if r.started != jiff::Timestamp::UNIX_EPOCH => go::format_nanos(go::round_nanos(
            go::nanos_between(r.started, f),
            go::MILLISECOND,
        )),
        _ => "-".to_string(),
    };
    let att = if r.attempt > 1 {
        format!(" attempt {}", r.attempt)
    } else {
        String::new()
    };
    let mut s = format!(
        "{}  {:<24} {:<10} exit {:<4} {:>8}{att}\n",
        local_time(r.started, "%Y-%m-%d %H:%M:%S"),
        printable(&r.job_id),
        status_str(r.status),
        r.exit_code,
        dur
    );
    if !r.reason.is_empty() {
        s.push_str(&format!("    {}\n", printable(&r.reason)));
    }
    for a in &r.assertions {
        let mark = if a.ok { "ok  " } else { "FAIL" };
        s.push_str(&format!(
            "    {mark} {}: {}\n",
            printable(&a.key),
            printable(&a.detail)
        ));
    }
    if output {
        for (name, text) in [("stdout", &r.stdout_tail), ("stderr", &r.stderr_tail)] {
            if text.is_empty() {
                continue;
            }
            s.push_str(&format!("    --- {name}\n"));
            for line in text.trim_end_matches('\n').split('\n') {
                s.push_str(&format!("    {}\n", printable(line)));
            }
        }
    }
    s
}
