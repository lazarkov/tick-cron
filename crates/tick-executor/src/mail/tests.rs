//! Mail composition rules, and end-to-end runs through [`Local`] into a fake sendmail.
use super::*;
use crate::{Account, Context, Executor, Local, Tail, cron_env};
use jiff::Timestamp;
use std::path::Path;

fn env(pairs: &[(&str, &str)]) -> Arc<BTreeMap<String, String>> {
    let entry: BTreeMap<String, String> = pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect();
    Arc::new(cron_env(
        &Account {
            name: "tester".into(),
            home: "/home/tester".into(),
        },
        &entry,
    ))
}

fn spec(pairs: &[(&str, &str)]) -> Spec {
    Spec {
        job_id: "backup".into(),
        command: "/usr/local/bin/backup --all".into(),
        env: Some(env(pairs)),
        ..Spec::default()
    }
}

fn run(status: RunStatus, out: &str, err: &str) -> Run {
    let mut r = crate::blank_run("backup", "web1.example.com");
    r.status = status;
    r.stdout_tail = out.into();
    r.stderr_tail = err.into();
    if status == RunStatus::Failed {
        r.exit_code = 1;
        r.reason = "exit status 1: disk full".into();
    }
    r
}

fn text(m: &Message) -> String {
    String::from_utf8(m.data.clone()).unwrap()
}

fn headers(m: &Message) -> Vec<String> {
    let t = text(m);
    let (h, _) = t.split_once("\n\n").expect("blank line after headers");
    h.lines().map(String::from).collect()
}

fn body_of(m: &Message) -> String {
    text(m).split_once("\n\n").unwrap().1.to_string()
}

#[test]
fn headers_match_debian_cron() {
    let s = spec(&[("MAILTO", "ops@example.com")]);
    let m = compose(
        &s,
        &run(RunStatus::Succeeded, "hello\n", ""),
        "web1.example.com",
        None,
    )
    .unwrap()
    .expect("output is mailed");
    assert_eq!(
        headers(&m),
        [
            "From: root (Cron Daemon)",
            "To: ops@example.com",
            "Subject: Cron <tester@web1> /usr/local/bin/backup --all",
            "MIME-Version: 1.0",
            "Content-Type: text/plain; charset=UTF-8",
            "Content-Transfer-Encoding: 8bit",
            "Precedence: bulk",
            "Auto-Submitted: auto-generated",
            "X-Cron-Env: <HOME=/home/tester>",
            "X-Cron-Env: <LOGNAME=tester>",
            "X-Cron-Env: <MAILTO=ops@example.com>",
            "X-Cron-Env: <PATH=/usr/bin:/bin>",
            "X-Cron-Env: <SHELL=/bin/sh>",
            "X-Cron-Env: <USER=tester>",
        ]
    );
    assert_eq!(body_of(&m), "hello\n");
    assert_eq!(
        m.sendmail_args(),
        [
            "-FCronDaemon",
            "-i",
            "-B8BITMIME",
            "-oem",
            "ops@example.com"
        ]
    );
}

#[test]
fn mailfrom_sets_from_header_and_envelope_sender() {
    let s = spec(&[
        ("MAILTO", "ops@example.com"),
        ("MAILFROM", "cron@web1.example.com"),
    ]);
    let m = compose(&s, &run(RunStatus::Succeeded, "x", ""), "web1", None)
        .unwrap()
        .unwrap();
    assert_eq!(
        headers(&m)[0],
        "From: \"(Cron Daemon)\" <cron@web1.example.com>"
    );
    assert_eq!(
        m.sendmail_args()[4..],
        ["-f", "cron@web1.example.com", "ops@example.com"]
    );
    let bad = spec(&[("MAILFROM", "-oQ/tmp")]);
    assert!(compose(&bad, &run(RunStatus::Succeeded, "x", ""), "h", None).is_err());
}

#[test]
fn recipients_follow_mailto() {
    // Unset: the crontab owner.
    assert_eq!(recipients(None, "alice").unwrap(), ["alice"]);
    assert!(recipients(None, "").unwrap().is_empty());
    // Empty: no mail.
    assert!(recipients(Some(""), "alice").unwrap().is_empty());
    assert!(recipients(Some(" , "), "alice").unwrap().is_empty());
    // Several, comma-separated.
    assert_eq!(
        recipients(Some("a@example.com, b@example.org,c"), "alice").unwrap(),
        ["a@example.com", "b@example.org", "c"]
    );
    // cron's safe_p: no options, spaces, quotes or header breaks.
    for bad in [
        "-oQ/tmp",
        "a b@example.com",
        "a@x\nBcc: evil",
        "\"x\"@y",
        "<a@b>",
    ] {
        assert!(recipients(Some(bad), "alice").is_err(), "{bad:?}");
    }
}

#[test]
fn mailto_unset_mails_owner_and_names_user_from_spec() {
    let mut s = spec(&[]);
    s.user = "deploy".into();
    let m = compose(&s, &run(RunStatus::Succeeded, "x", ""), "h", None)
        .unwrap()
        .unwrap();
    assert_eq!(m.recipients, ["deploy"]);
    assert!(headers(&m).contains(&"Subject: Cron <deploy@h> /usr/local/bin/backup --all".into()));
    // Without Spec::user, LOGNAME names the owner.
    let m = compose(&spec(&[]), &run(RunStatus::Succeeded, "x", ""), "h", None)
        .unwrap()
        .unwrap();
    assert_eq!(m.recipients, ["tester"]);
    assert!(headers(&m).contains(&"To: tester".into()));
}

#[test]
fn mailto_empty_disables_mail() {
    let s = spec(&[("MAILTO", "")]);
    assert_eq!(
        compose(&s, &run(RunStatus::Failed, "lots", "of output"), "h", None),
        Ok(None)
    );
}

#[test]
fn silent_runs_are_not_mailed() {
    let s = spec(&[]);
    for st in [RunStatus::Succeeded, RunStatus::Failed, RunStatus::Skipped] {
        assert_eq!(compose(&s, &run(st, "", ""), "h", None), Ok(None), "{st:?}");
    }
    // Stderr alone counts as output.
    assert!(
        compose(&s, &run(RunStatus::Succeeded, "", "warn\n"), "h", None)
            .unwrap()
            .is_some()
    );
}

#[test]
fn stdout_then_stderr_then_failure_note() {
    let m = compose(
        &spec(&[]),
        &run(RunStatus::Failed, "out", "err\n"),
        "h",
        None,
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        body_of(&m),
        "out\nerr\n[tick: failed: exit status 1: disk full]\n"
    );
    let mut r = run(RunStatus::TimedOut, "slow\n", "");
    r.reason = "timed out after 1s; process group killed (killed by signal terminated)".into();
    assert_eq!(
        body(&r, 10, None),
        "slow\n[tick: timed out: timed out after 1s; process group killed (killed by signal terminated)]\n"
    );
}

#[test]
fn truncated_streams_say_so() {
    let out = Tail::new(8);
    out.write(b"0123456789abcdefghij"); // 20 bytes, keeps 8
    let err = Tail::new(8);
    err.write(b"short\n");
    let r = run(RunStatus::Succeeded, &out.to_string(), &err.to_string());
    let mut s = spec(&[]);
    s.max_output = 8;
    let m = compose(&s, &r, "h", None).unwrap().unwrap();
    assert_eq!(
        body_of(&m),
        "[tick: stdout truncated: the first 12 bytes were dropped; the last 8 bytes follow]\n\
         cdefghij\nshort\n"
    );
}

#[test]
fn mail_failure_and_never() {
    let mut s = spec(&[]);
    s.mail = MailWhen::Failure;
    assert_eq!(
        compose(&s, &run(RunStatus::Succeeded, "chatty\n", ""), "h", None),
        Ok(None)
    );
    assert_eq!(
        compose(&s, &run(RunStatus::Skipped, "", ""), "h", None),
        Ok(None)
    );
    // A failure is mailed even when it printed nothing.
    let m = compose(&s, &run(RunStatus::Failed, "", ""), "h", None)
        .unwrap()
        .unwrap();
    assert_eq!(body_of(&m), "[tick: failed: exit status 1: disk full]\n");
    assert!(
        compose(&s, &run(RunStatus::TimedOut, "", ""), "h", None)
            .unwrap()
            .is_some()
    );

    s.mail = MailWhen::Never;
    assert_eq!(
        compose(&s, &run(RunStatus::Failed, "x", "y"), "h", None),
        Ok(None)
    );

    for w in [MailWhen::Output, MailWhen::Failure, MailWhen::Never] {
        assert_eq!(MailWhen::parse(w.as_str()), Some(w));
    }
    assert_eq!(MailWhen::parse("always"), None);
}

#[test]
fn headers_cannot_be_injected() {
    let mut s = spec(&[("NOTE", "a\nBcc: evil@example.com")]);
    s.command = "echo hi\nBcc: evil@example.com".into();
    let m = compose(&s, &run(RunStatus::Succeeded, "x", ""), "h", None)
        .unwrap()
        .unwrap();
    assert!(
        headers(&m).iter().all(|h| !h.starts_with("Bcc:")),
        "{:?}",
        headers(&m)
    );
}

// End to end: a real job through Local, into a fake sendmail that records what it got.

struct Fake {
    dir: tempfile::TempDir,
}

impl Fake {
    /// A sendmail script that records its argv, stdin and environment, then runs `then`.
    fn new(then: &str) -> Fake {
        let dir = tempfile::tempdir().unwrap();
        let d = dir.path().display();
        let script = format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > {d}/argv\ncat > {d}/msg\nenv > {d}/env\n{then}\n"
        );
        let path = dir.path().join("sendmail");
        write_script(&path, &script);
        Fake { dir }
    }

    fn path(&self) -> PathBuf {
        self.dir.path().join("sendmail")
    }

    fn read(&self, f: &str) -> Option<String> {
        std::fs::read_to_string(self.dir.path().join(f)).ok()
    }
}

type Logs = Arc<Mutex<Vec<String>>>;

/// Runs a job, then waits for its mail to leave the mailer's queue (mail is sent in the
/// background).
trait RunMailed {
    fn run_mailed(&self, s: &Spec) -> Run;
}

impl RunMailed for Local {
    fn run_mailed(&self, s: &Spec) -> Run {
        let r = self.run(&Context::new(), s, Timestamp::now());
        if let Some(m) = &self.mailer {
            assert!(m.flush(Duration::from_secs(20)), "mail queue did not drain");
        }
        r
    }
}

fn local(sendmail: &Path, logs: &Logs) -> Local {
    let logs = logs.clone();
    Local {
        host: "web1.example.com".into(),
        mailer: Some(Arc::new(Mailer::new(
            sendmail,
            Some(Arc::new(move |m: &str| {
                logs.lock().unwrap().push(m.to_string())
            })),
        ))),
        ..Local::default()
    }
}

fn job(cmd: &str, pairs: &[(&str, &str)]) -> (Spec, tempfile::TempDir) {
    let home = tempfile::tempdir().unwrap();
    let mut s = spec(pairs);
    s.command = cmd.into();
    s.dir = home.path().display().to_string();
    s.lock_dir = Some(home.path().join("locks").into());
    (s, home)
}

#[test]
fn e2e_job_output_reaches_sendmail() {
    let fake = Fake::new("exit 0");
    let logs = Logs::default();
    let (s, _home) = job(
        "echo hello; echo oops >&2; exit 3",
        &[("MAILTO", "ops@example.com,dev@example.com")],
    );
    let r = local(&fake.path(), &logs).run_mailed(&s);
    assert_eq!((r.status, r.exit_code), (RunStatus::Failed, 3));
    assert_eq!(
        fake.read("argv").unwrap(),
        "-FCronDaemon\n-i\n-B8BITMIME\n-oem\nops@example.com\ndev@example.com\n"
    );
    let msg = fake.read("msg").unwrap();
    assert!(
        msg.starts_with(
            "From: root (Cron Daemon)\nTo: ops@example.com, dev@example.com\n\
             Subject: Cron <tester@web1> echo hello; echo oops >&2; exit 3\n"
        ),
        "{msg}"
    );
    assert!(
        msg.ends_with("\n\nhello\noops\n[tick: failed: exit status 3: oops]\n"),
        "{msg}"
    );
    // sendmail ran with the job's environment, not the agent's.
    let env = fake.read("env").unwrap();
    assert!(
        env.contains("MAILTO=ops@example.com,dev@example.com") && env.contains("LOGNAME=tester"),
        "{env}"
    );
    assert!(
        logs.lock().unwrap().is_empty(),
        "{:?}",
        logs.lock().unwrap()
    );
}

#[test]
fn e2e_silent_job_and_mailto_empty_send_nothing() {
    let fake = Fake::new("exit 0");
    let logs = Logs::default();
    let l = local(&fake.path(), &logs);
    let (s, _h1) = job("true", &[]);
    assert_eq!(l.run_mailed(&s).status, RunStatus::Succeeded);
    let (s, _h2) = job("echo hi", &[("MAILTO", "")]);
    assert_eq!(l.run_mailed(&s).status, RunStatus::Succeeded);
    assert_eq!(fake.read("msg"), None);
}

#[test]
fn e2e_missing_sendmail_is_logged_once_and_never_fails_the_job() {
    let dir = tempfile::tempdir().unwrap();
    let logs = Logs::default();
    let l = local(&dir.path().join("no-sendmail"), &logs);
    for _ in 0..3 {
        let (s, _h) = job("echo hi", &[]);
        let r = l.run_mailed(&s);
        assert_eq!(r.status, RunStatus::Succeeded, "{}", r.reason);
    }
    let logs = logs.lock().unwrap();
    assert_eq!(logs.len(), 1, "{logs:?}");
    // As cron's "No MTA installed, discarding output".
    assert!(
        logs[0].starts_with("backup: ") && logs[0].contains("no MTA installed"),
        "{logs:?}"
    );
}

/// With no sendmail installed the output is not kept for a mail that cannot go out.
#[test]
fn no_mta_keeps_no_output_for_mail() {
    let dir = tempfile::tempdir().unwrap();
    let (s, _h) = job("echo x", &[]);
    assert!(!Mailer::new(dir.path().join("no-sendmail"), None).wants(&s));
    // A bare name is looked up on PATH when it runs, so it counts as present.
    assert!(Mailer::new("sendmail", None).wants(&s));
}

#[test]
fn e2e_failing_sendmail_reports_its_stderr() {
    let fake = Fake::new("echo 'queue is full' >&2; exit 75");
    let logs = Logs::default();
    let (s, _h) = job("echo hi", &[]);
    let r = local(&fake.path(), &logs).run_mailed(&s);
    assert_eq!(r.status, RunStatus::Succeeded);
    let logs = logs.lock().unwrap();
    assert!(
        logs.len() == 1 && logs[0].contains("exit status 75: queue is full"),
        "{logs:?}"
    );
}

#[test]
fn e2e_hung_sendmail_is_killed() {
    let fake = Fake::new("sleep 30");
    let logs = Logs::default();
    let mut l = local(&fake.path(), &logs);
    let mut m = Mailer::new(fake.path(), l.mailer.as_ref().unwrap().log.clone());
    m.timeout = Duration::from_millis(200);
    l.mailer = Some(Arc::new(m));
    let (s, _h) = job("echo hi", &[]);
    let t = Instant::now();
    let r = l.run_mailed(&s);
    assert_eq!(r.status, RunStatus::Succeeded);
    assert!(t.elapsed() < Duration::from_secs(10), "{:?}", t.elapsed());
    let logs = logs.lock().unwrap();
    assert!(
        logs.len() == 1 && logs[0].contains("did not finish within 200ms; killed"),
        "{logs:?}"
    );
}

#[test]
fn e2e_mail_failure_skips_successful_chatter() {
    let fake = Fake::new("exit 0");
    let logs = Logs::default();
    let (mut s, _h) = job("echo chatter", &[]);
    s.mail = MailWhen::Failure;
    let r = local(&fake.path(), &logs).run_mailed(&s);
    assert_eq!(r.status, RunStatus::Succeeded);
    assert_eq!(fake.read("msg"), None);
}

#[test]
fn interleaved_output_is_mailed_in_order_with_its_own_truncation_note() {
    let r = run(RunStatus::Succeeded, "a\nc\n", "b\n");
    let m = compose(&spec(&[]), &r, "h", Some("a\nb\nc\n"))
        .unwrap()
        .unwrap();
    assert_eq!(body_of(&m), "a\nb\nc\n");
    // Without the interleaved tail, the streams follow each other.
    let m = compose(&spec(&[]), &r, "h", None).unwrap().unwrap();
    assert_eq!(body_of(&m), "a\nc\nb\n");
    let t = Tail::new(4);
    t.write(b"0123456789");
    assert_eq!(
        body(&r, 4, Some(&t.to_string())),
        "[tick: output truncated: the first 6 bytes were dropped; the last 4 bytes follow]\n6789"
    );
}

#[test]
fn e2e_mail_interleaves_stdout_and_stderr_like_cron() {
    let fake = Fake::new("exit 0");
    let logs = Logs::default();
    let (s, _h) = job(
        "echo one; sleep 0.2; echo two >&2; sleep 0.2; echo three; sleep 0.2; echo four >&2",
        &[],
    );
    let r = local(&fake.path(), &logs).run_mailed(&s);
    // The journal keeps the streams apart.
    assert_eq!(
        (r.stdout_tail.as_str(), r.stderr_tail.as_str()),
        ("one\nthree\n", "two\nfour\n")
    );
    let msg = fake.read("msg").unwrap();
    assert!(msg.ends_with("\n\none\ntwo\nthree\nfour\n"), "{msg}");
}

#[test]
fn interleaved_output_is_kept_only_for_runs_that_mail() {
    let m = Mailer::new("/bin/sh", None); // any program that exists
    let (mut s, _h) = job("echo x", &[]);
    assert!(m.wants(&s));
    s.mail = MailWhen::Failure;
    assert!(m.wants(&s), "a failure is only known at the end");
    s.mail = MailWhen::Never;
    assert!(!m.wants(&s));
    let (s, _h) = job("echo x", &[("MAILTO", "")]);
    assert!(!m.wants(&s));
    let (s, _h) = job("echo x", &[("MAILTO", "-oQ/tmp")]);
    assert!(!m.wants(&s));
    // Through a run: with mail off, no third tail is filled.
    let l = Local::default();
    let (s, _h) = job("echo x", &[]);
    take_output();
    let _ = l.run(&Context::new(), &s, Timestamp::now());
    assert_eq!(take_output(), None);
}

#[test]
fn e2e_slow_sendmail_does_not_delay_the_run() {
    let fake = Fake::new("sleep 2");
    let logs = Logs::default();
    let l = local(&fake.path(), &logs);
    let (s, _h) = job("echo hi", &[]);
    let t = Instant::now();
    let r = l.run(&Context::new(), &s, Timestamp::now());
    assert_eq!(r.status, RunStatus::Succeeded);
    assert!(
        t.elapsed() < Duration::from_millis(1500),
        "{:?}",
        t.elapsed()
    );
    assert!(l.mailer.as_ref().unwrap().flush(Duration::from_secs(20)));
    assert!(t.elapsed() >= Duration::from_secs(2));
    assert!(fake.read("msg").unwrap().ends_with("\n\nhi\n"));
    assert!(logs.lock().unwrap().is_empty());
}

/// A fake sendmail that appends each message to `count` and waits for `go` to exist first, so
/// a test controls when it finishes.
fn gated(fake: &Fake) -> String {
    let d = fake.dir.path().display();
    format!("echo x >> {d}/count; while [ ! -e {d}/go ]; do sleep 0.02; done")
}

fn wait_for_file(fake: &Fake, f: &str) {
    let t = Instant::now();
    while fake.read(f).is_none() {
        assert!(t.elapsed() < Duration::from_secs(20), "{f} never appeared");
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[test]
fn e2e_full_queue_drops_and_logs() {
    let fake = Fake::new("");
    let script = std::fs::read_to_string(fake.path()).unwrap() + &gated(&fake) + "\n";
    std::fs::write(fake.path(), script).unwrap();
    let logs = Logs::default();
    let mut l = local(&fake.path(), &logs);
    let mut m = Mailer::new(fake.path(), l.mailer.as_ref().unwrap().log.clone());
    m.queue = 1;
    let m = Arc::new(m);
    l.mailer = Some(m.clone());
    let (s, _h) = job("echo hi", &[]);
    let _ = l.run(&Context::new(), &s, Timestamp::now());
    wait_for_file(&fake, "count"); // the first is with sendmail
    let _ = l.run(&Context::new(), &s, Timestamp::now()); // waits in the queue
    let _ = l.run(&Context::new(), &s, Timestamp::now()); // finds it full
    {
        let logs = logs.lock().unwrap();
        assert!(
            logs.len() == 1
                && logs[0].contains("1 message(s) already wait for sendmail; message dropped"),
            "{logs:?}"
        );
    }
    std::fs::write(fake.dir.path().join("go"), "").unwrap();
    assert!(m.flush(Duration::from_secs(20)));
    assert_eq!(fake.read("count").unwrap(), "x\nx\n");
}

#[test]
fn e2e_shutdown_drains_the_queue_within_its_grace() {
    let fake = Fake::new("echo x >> $(dirname $0)/count; sleep 0.2");
    let logs = Logs::default();
    let l = local(&fake.path(), &logs);
    let (s, _h) = job("echo hi", &[]);
    for _ in 0..3 {
        let _ = l.run(&Context::new(), &s, Timestamp::now());
    }
    let m = l.mailer.as_ref().unwrap();
    assert!(m.shutdown(Duration::from_secs(20)));
    assert_eq!(fake.read("count").unwrap(), "x\nx\nx\n");
    // Stopped: later mail is dropped and logged, not sent.
    let _ = l.run(&Context::new(), &s, Timestamp::now());
    assert_eq!(fake.read("count").unwrap(), "x\nx\nx\n");
    let logs = logs.lock().unwrap();
    assert!(
        logs.len() == 1 && logs[0].contains("tick is stopping; message dropped"),
        "{logs:?}"
    );
}

#[test]
fn e2e_shutdown_gives_up_after_its_grace() {
    let fake = Fake::new("");
    let script = std::fs::read_to_string(fake.path()).unwrap() + &gated(&fake) + "\n";
    std::fs::write(fake.path(), script).unwrap();
    let logs = Logs::default();
    let l = local(&fake.path(), &logs);
    let (s, _h) = job("echo hi", &[]);
    let _ = l.run(&Context::new(), &s, Timestamp::now());
    let m = l.mailer.as_ref().unwrap();
    let t = Instant::now();
    assert!(!m.shutdown(Duration::from_millis(200)));
    assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    assert!(
        logs.lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("1 message(s) not sent within 200ms")),
        "{:?}",
        logs.lock().unwrap()
    );
    // Let the fake finish so nothing is left running.
    std::fs::write(fake.dir.path().join("go"), "").unwrap();
    assert!(m.flush(Duration::from_secs(20)));
}

/// Writes an executable test file through `cp`, so this process never holds it open for
/// writing: another test thread's fork would inherit that descriptor until its exec, and
/// running the file meanwhile fails with ETXTBSY ("text file busy").
#[allow(dead_code)]
fn write_script(path: &std::path::Path, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let src = path.with_extension("src");
    std::fs::write(&src, body).unwrap();
    let ok = std::process::Command::new("cp")
        .arg(&src)
        .arg(path)
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "cp {} {}", src.display(), path.display());
    std::fs::remove_file(&src).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}
