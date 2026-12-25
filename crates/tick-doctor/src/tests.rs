//! Ports of doctor_test.go, plus checks of the helpers.
use super::*;
use std::fs;
use std::os::unix::fs::PermissionsExt;

fn words(cmd: &str) -> String {
    command_words(cmd)
        .into_iter()
        .map(|w| w.text)
        .collect::<Vec<_>>()
        .join(" ")
}

#[test]
fn test_command_words() {
    let cases = [
        ("/usr/local/bin/backup.sh", "/usr/local/bin/backup.sh"),
        (
            "cd /srv/app && php artisan schedule:run >> /dev/null 2>&1",
            "php",
        ),
        (
            "FOO=1 timeout -s KILL 60 python3 x.py | gzip > /tmp/o.gz",
            "timeout python3 gzip",
        ),
        (
            "sudo -u www-data /usr/bin/php /var/www/cron.php",
            "sudo /usr/bin/php",
        ),
        ("if [ -f /x ]; then rsync -a /x /y; fi", "rsync"),
        (
            r#"echo "$(date +%F)" > "/tmp/a b"; node 'my app.js'"#,
            "node date",
        ),
        ("flock -n /tmp/l.lock /opt/job.sh", "flock /opt/job.sh"),
        (
            "pg_dump db 2>/tmp/err | aws s3 cp - s3://b/k &>/dev/null",
            "pg_dump aws",
        ),
        (
            "exec nice -n 10 ionice -c3 tar czf /b.tgz /data",
            "nice ionice tar",
        ),
        (
            "source venv/bin/activate && python manage.py clearsessions",
            "python",
        ),
        ("`which python3` -V; env -i PATH=/bin ls", "which env ls"),
        ("", ""),
        ("unterminated \"quote and `stuff", "unterminated stuff"),
    ];
    for (input, want) in cases {
        assert_eq!(words(input), want, "command_words({input:?})");
    }
}

#[test]
fn test_helpers() {
    assert_eq!(
        variables("echo $HOME ${API_TOKEN} $1 $$").join(","),
        "HOME,API_TOKEN"
    );
    let b = bashisms("source ~/.venv/bin/activate && [[ -f x ]] && cp a.{txt,bak}");
    assert_eq!(b.len(), 3, "{b:?}");
    let b = bashisms("/usr/bin/test -f x && . ./env.sh");
    assert!(b.is_empty(), "false positive bashisms {b:?}");
    assert!(unescaped_percent("tar czf /b/$(date +%F).tgz") && !unescaped_percent(r"date +\%F"));
    assert_eq!(words::escape_percent(r"date +%F \%x"), r"date +\%F \%x");
}

const FUZZ_SEEDS: &[&str] = &["a | b && c", "\"x", "2>&1 >", "$(a `b`)", "\\", "<(x) &>"];

#[test]
fn fuzz_seeds_do_not_panic() {
    for s in FUZZ_SEEDS {
        command_words(s);
        bashisms(s);
        unescaped_percent(s);
    }
}

proptest::proptest! {
    // Port of FuzzCommandWords.
    #[test]
    fn fuzz_command_words(s in proptest::prelude::any::<String>()) {
        command_words(&s);
        bashisms(&s);
        unescaped_percent(&s);
    }

    #[test]
    fn fuzz_command_words_shellish(s in r#"[a-z $(){}`'"\\|&;<>=%0-9\-\n\té]{0,40}"#) {
        command_words(&s);
        bashisms(&s);
        unescaped_percent(&s);
        words::escape_percent(&s);
        variables(&s);
    }
}

/// A "system" bin dir (on cron's PATH) and a "local" bin dir (only on the user's PATH).
struct Fixture {
    _root: tempfile::TempDir,
    sys_bin: String,
    local_bin: String,
    home: String,
    cwd: String,
}

/// Writes an executable test script. Through `cp`, so this process never holds the script
/// open for writing: a fork by another test thread would inherit that descriptor until its
/// exec, and running the script meanwhile fails with ETXTBSY ("text file busy").
fn script(path: &str, body: &str, mode: u32) {
    let src = format!("{path}.src");
    fs::write(&src, body).unwrap();
    let ok = std::process::Command::new("cp")
        .arg(&src)
        .arg(path)
        .status()
        .is_ok_and(|s| s.success());
    assert!(ok, "cp {src} {path}");
    fs::remove_file(&src).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
}

fn new_fixture() -> Fixture {
    let root = tempfile::tempdir().unwrap();
    let p = |s: &str| root.path().join(s).to_string_lossy().into_owned();
    let f = Fixture {
        sys_bin: p("usr/bin"),
        local_bin: p("usr/local/bin"),
        home: p("home"),
        cwd: p("proj"),
        _root: root,
    };
    for d in [&f.sys_bin, &f.local_bin, &f.home, &f.cwd] {
        fs::create_dir_all(d).unwrap();
    }
    let j = |d: &str, n: &str| format!("{d}/{n}");
    script(
        &j(&f.local_bin, "mytool"),
        "#!/bin/sh\necho mytool ok\n",
        0o755,
    );
    script(&j(&f.local_bin, "python3"), "#!/bin/sh\necho py\n", 0o755);
    script(&j(&f.sys_bin, "python3"), "#!/bin/sh\necho old py\n", 0o755);
    script(&j(&f.local_bin, "node"), "#!/bin/sh\n", 0o755);
    script(
        &j(&f.cwd, "job.py"),
        "#!/usr/bin/env node\nconsole.log(1)\n",
        0o755,
    );
    script(&j(&f.cwd, "noexec.sh"), "#!/bin/sh\n", 0o644);
    f
}

fn vars(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

impl Fixture {
    fn options(&self, cmd: &str) -> Options {
        let cron_path = format!("{}:/usr/bin:/bin", self.sys_bin);
        let shell_path = format!("{}:{}:/usr/bin:/bin", self.local_bin, self.sys_bin);
        Options {
            command: cmd.to_string(),
            raw: true,
            cron: Env {
                name: "cron".into(),
                shell: "/bin/sh".into(),
                dir: self.home.clone(),
                vars: vars(&[
                    ("PATH", &cron_path),
                    ("HOME", &self.home),
                    ("SHELL", "/bin/sh"),
                    ("LOGNAME", "u"),
                ]),
            },
            shell: Env {
                name: "shell".into(),
                shell: "/bin/sh".into(),
                dir: self.cwd.clone(),
                vars: vars(&[
                    ("PATH", &shell_path),
                    ("HOME", &self.home),
                    ("SHELL", "/bin/sh"),
                    ("API_TOKEN", "s3cr3t"),
                    ("DB_NAME", "prod"),
                ]),
            },
            ..Options::default()
        }
    }
}

fn findings(r: &Report) -> String {
    r.findings
        .iter()
        .map(|f| format!("{}: {} | {} | {}\n", f.severity, f.title, f.detail, f.fix))
        .collect()
}

fn output(r: &Report) -> String {
    let mut out = Vec::new();
    r.write(&mut out).unwrap();
    String::from_utf8(out).unwrap()
}

#[test]
fn test_diagnose_static() {
    let f = new_fixture();
    type Mutate = fn(&mut Options);
    type Case<'a> = (&'a str, String, Option<Mutate>, Vec<String>, Vec<String>);
    let lb = |n: &str| format!("{}/{n}", f.local_bin);
    let cases: Vec<Case> = vec![
        (
            "missing binary",
            "mytool --sync".into(),
            None,
            vec![
                "problem: mytool: not found in cron's PATH".into(),
                format!("use the absolute path {}", lb("mytool")),
                format!("PATH={}:{}:/usr/bin:/bin", f.local_bin, f.sys_bin),
            ],
            vec![],
        ),
        (
            "different binary",
            "python3 x.py".into(),
            None,
            vec![
                "warning: python3: a different binary under cron".into(),
                format!("cron runs {}/python3", f.sys_bin),
            ],
            vec![],
        ),
        (
            "env shebang",
            format!("{}/job.py", f.cwd),
            None,
            vec![
                r#"interpreter "node" not found under cron"#.into(),
                format!("#!{}", lb("node")),
            ],
            vec![],
        ),
        (
            "relative path",
            "./noexec.sh".into(),
            None,
            vec![format!(
                "relative path ./noexec.sh does not exist in {}",
                f.home
            )],
            vec![],
        ),
        (
            "not executable",
            format!("{}/noexec.sh", f.cwd),
            None,
            vec!["not executable".into(), "chmod +x".into()],
            vec![],
        ),
        (
            "percent",
            "tar czf /tmp/b-$(date +%F).tgz /data".into(),
            None,
            vec!["unescaped %".into(), r"date +\%F".into()],
            vec![],
        ),
        (
            "variables",
            "pg_dump $DB_NAME --token=$API_TOKEN $HOME".into(),
            None,
            vec![
                "$DB_NAME is empty under cron".into(),
                "add DB_NAME=prod".into(),
                "add API_TOKEN=<value>".into(),
            ],
            vec!["s3cr3t".into(), "$HOME is empty".into()],
        ),
        (
            "bashism",
            "source venv/bin/activate && echo ok".into(),
            Some(|o: &mut Options| o.shell.shell = "/bin/bash".into()),
            vec![
                "bash syntax, but cron runs /bin/sh".into(),
                "add SHELL=/bin/bash".into(),
            ],
            vec![],
        ),
        (
            "clean",
            "/bin/echo hi".into(),
            None,
            vec![],
            vec!["problem".into()],
        ),
        (
            "not found anywhere",
            "nosuchtool-xyz".into(),
            None,
            vec![
                "problem: nosuchtool-xyz: not found".into(),
                "fails in your shell too".into(),
            ],
            vec![],
        ),
    ];
    for (name, cmd, mutate, want, not_want) in cases {
        let mut o = f.options(&cmd);
        if let Some(m) = mutate {
            m(&mut o);
        }
        let r = diagnose(&Context::new(), o);
        let got = findings(&r);
        for w in &want {
            assert!(
                got.contains(w.as_str()),
                "{name}: findings missing {w:?}:\n{got}"
            );
        }
        for w in &not_want {
            assert!(
                !got.contains(w.as_str()),
                "{name}: findings contain {w:?}:\n{got}"
            );
        }
        let out = output(&r);
        assert!(
            out.contains(&format!("tick doctor: {cmd}")),
            "{name}: bad output:\n{out}"
        );
    }
}

#[test]
fn test_diagnose_execute() {
    let f = new_fixture();
    let mut o = f.options("mytool");
    o.execute = true;
    let r = diagnose(&Context::new(), o);
    let (c, s) = (r.cron_run.as_ref().unwrap(), r.shell_run.as_ref().unwrap());
    assert!(
        c.status == RunStatus::Failed && c.exit_code == 127 && s.status == RunStatus::Succeeded,
        "runs: cron {c:?} shell {s:?}"
    );
    let got = findings(&r);
    assert!(
        got.contains("fails under cron (exit 127), works in your shell"),
        "findings:\n{got}"
    );
    assert!(r.problems() >= 2, "problems = {}", r.problems());
    assert_eq!(
        r.findings[0].severity,
        Severity::Problem,
        "findings not sorted by severity"
    );
    let out = output(&r);
    for want in ["PROBLEM", "fix: use the absolute path", "runs:", "exit 127"] {
        assert!(out.contains(want), "output missing {want:?}:\n{out}");
    }

    let mut o = f.options("exit 3");
    o.execute = true;
    let r = diagnose(&Context::new(), o);
    let got = findings(&r);
    assert!(
        got.contains("fails in both environments"),
        "findings:\n{got}"
    );
}

#[test]
fn test_parse_env_output() {
    let out = "Welcome!\nPATH=/junk\n\n__B__\nPATH=/usr/local/bin:/usr/bin\nMULTI=a\nb\nHOME=/h\n__E__\ntrailing";
    let env = parse_env_output(out, "__B__", "__E__").unwrap();
    assert!(
        env["PATH"] == "/usr/local/bin:/usr/bin"
            && env["MULTI"] == "a\nb"
            && env["HOME"] == "/h"
            && env.len() == 3,
        "{env:?}"
    );
    assert!(parse_env_output("no markers", "__B__", "__E__").is_none());
    assert!(parse_env_output("\nB\n", "B", "B").is_none());
}

#[test]
fn test_login_shell_env() {
    let home = tempfile::tempdir().unwrap(); // keep the user's profile out of the test
    let h = home.path().to_string_lossy().into_owned();
    match login_shell_env_with(&Context::new(), "/bin/sh", &[("HOME", &h), ("ENV", "")]) {
        Err(e) => eprintln!("no usable login shell here: {e}"),
        Ok(env) => assert!(
            !env.get("PATH").is_none_or(String::is_empty),
            "no PATH in {env:?}"
        ),
    }
}

// ---- Rust-only branch checks ----

#[test]
fn login_shell_errors() {
    let e = login_shell_env(&Context::new(), "/nonexistent/shell-xyz").unwrap_err();
    assert!(e.contains("/nonexistent/shell-xyz -l -i"), "{e}");
    // A "shell" that prints nothing and fails.
    let dir = tempfile::tempdir().unwrap();
    let fake = dir.path().join("fakesh").to_string_lossy().into_owned();
    script(&fake, "#!/bin/sh\nexit 3\n", 0o755);
    let e = login_shell_env(&Context::new(), &fake).unwrap_err();
    assert!(e.contains("exit status 3"), "{e}");
    // One that prints noise without markers.
    let noisy = dir.path().join("noisy").to_string_lossy().into_owned();
    script(&noisy, "#!/bin/sh\necho hello\n", 0o755);
    let e = login_shell_env(&Context::new(), &noisy).unwrap_err();
    assert!(e.contains("could not read the environment"), "{e}");
    // A canceled context kills a slow shell.
    let slow = dir.path().join("slow").to_string_lossy().into_owned();
    script(&slow, "#!/bin/sh\nexec sleep 30\n", 0o755);
    let e = login_shell_env(&Context::canceled(), &slow).unwrap_err();
    assert!(e.contains("context canceled"), "{e}");
}

#[test]
fn expand_matches_go() {
    let m = |k: &str| match k {
        "A" => "x".to_string(),
        "1" => "one".to_string(),
        _ => String::new(),
    };
    for (input, want) in [
        ("plain", "plain"),
        ("$A/bin", "x/bin"),
        ("${A}b", "xb"),
        ("${1}$1", "oneone"),
        ("${}z", "z"),
        ("${A", "A"),
        ("$ trail $", "$ trail $"),
        ("$-é", "é"),
        ("$UNSET.", "."),
    ] {
        assert_eq!(expand(input, m), want, "{input}");
    }
}

#[test]
fn path_helpers() {
    assert_eq!(clean(""), ".");
    assert_eq!(clean("a/../.."), "..");
    assert_eq!(clean("/a/./b/../c/"), "/a/c");
    assert_eq!(clean("/.."), "/");
    assert_eq!(clean("a/.."), ".");
    assert_eq!(join("", ""), "");
    assert_eq!(join("", "x/./y"), "x/y");
    assert_eq!(join("a", ""), "a");
    assert_eq!(dir("noslash"), ".");
    assert_eq!(dir("/usr/bin/env"), "/usr/bin");
    assert_eq!(base("/usr/bin/env"), "env");
    assert_eq!(base("///"), "/");
    assert_eq!(base(""), ".");
    assert_eq!(tail_lines("a\nb\nc\nd\n", 2), "c\nd");
    assert_eq!(first_non_empty(&["", ""]), "");
    assert_eq!(fix_for("x", "weird"), "");
    assert!(fix_for("x", "relative path y").contains("cd /the/dir && x"));
    assert_eq!(Severity::Problem.to_string(), "problem");
    assert!(Severity::Problem > Severity::Warning && Severity::Warning > Severity::Info);
}

#[test]
fn resolve_edge_cases() {
    let f = new_fixture();
    let o = f.options("x");
    // A directory, a missing absolute path, an absolute shebang interpreter that exists or not,
    // and env -S.
    let r = resolve(&f.cwd, &o.cron);
    assert_eq!(r.problem, "is a directory");
    assert_eq!(resolve("/nonexistent/tool", &o.cron).problem, "not found");
    let p = |n: &str| format!("{}/{n}", f.cwd);
    script(&p("abs.sh"), "#!/bin/sh -e\n", 0o755);
    script(&p("gone.sh"), "#!/nonexistent/interp\n", 0o755);
    script(&p("envs.sh"), "#!/usr/bin/env -S node --flag\n", 0o755);
    let r = resolve(&p("abs.sh"), &o.cron);
    assert!(r.interp_ok && r.interp == "/bin/sh", "{r:?}");
    let r = resolve(&p("gone.sh"), &o.cron);
    assert!(!r.interp_ok, "{r:?}");
    let r = resolve(&p("envs.sh"), &o.shell);
    assert!(r.interp_ok && r.interp.ends_with("/node"), "{r:?}");
    // $VAR in the word expands with the environment's variables.
    let mut e = o.cron.clone();
    e.vars.insert("BIN".into(), f.cwd.clone());
    assert_eq!(resolve("$BIN/abs.sh", &e).path, p("abs.sh"));
    assert_eq!(shebang("/nonexistent/x"), "");
    assert_eq!(look_path("nope", ":"), "");
}

#[test]
fn diagnose_more_branches() {
    let f = new_fixture();
    // Defaults: empty shells/dirs fall back; HOME and dirs differ; shells differ without bashisms.
    let mut o = f.options("/bin/echo hi");
    o.cron.shell.clear();
    o.cron.dir.clear();
    o.shell.shell = "/bin/zsh".into();
    o.shell.dir.clear();
    o.shell.vars.insert("HOME".into(), "/elsewhere".into());
    let r = diagnose(&Context::new(), o);
    let got = findings(&r);
    for want in [
        "HOME differs",
        "different shell",
        "working directory differs",
        "PATH differs",
    ] {
        assert!(got.contains(want), "missing {want}:\n{got}");
    }
    assert_eq!(r.cron.shell, "/bin/sh");
    assert_eq!(r.cron.dir, f.home);
    let out = output(&r);
    assert!(out.contains("No blocking problems found."), "{out}");

    // Relative path found in the shell's directory; bashism with the shell itself bash.
    script(&format!("{}/run.sh", f.cwd), "#!/bin/sh\n", 0o755);
    let mut o = f.options("./run.sh && [[ -f x ]]");
    o.shell.shell = "/usr/local/bin/bash".into();
    let got = findings(&diagnose(&Context::new(), o));
    assert!(
        got.contains(&format!("use the absolute path {}/run.sh (or cd", f.cwd)),
        "{got}"
    );
    assert!(got.contains("add SHELL=/usr/local/bin/bash"), "{got}");

    // Relative path missing everywhere: "cd first" fix; not executable only under cron.
    let o = f.options("./nowhere.sh");
    let got = findings(&diagnose(&Context::new(), o));
    assert!(
        got.contains("use an absolute path, or cd first: cd "),
        "{got}"
    );
    let mut o = f.options(&format!("{}/noexec.sh", f.cwd));
    o.shell.vars.insert("X".into(), "y".into());
    let r = diagnose(&Context::new(), o);
    assert!(output(&r).contains("(not executable (Permission denied))"));

    // A word that is fine in cron but broken in the shell: different-binary branch is skipped.
    let o = f.options("ls");
    let r = diagnose(&Context::new(), o);
    assert!(output(&r).contains("commands:"));

    // A long variable value is cut; a cron variable is not reported.
    let mut o = f.options("echo $LONG $LOGNAME");
    o.shell.vars.insert("LONG".into(), "é".repeat(60));
    let got = findings(&diagnose(&Context::new(), o));
    assert!(
        got.contains(&format!("add LONG={}…", "é".repeat(40))),
        "{got}"
    );
    assert!(!got.contains("$LOGNAME"), "{got}");

    // No findings at all.
    let mut o = f.options("/bin/echo ok");
    o.shell = o.cron.clone();
    let r = diagnose(&Context::new(), o);
    assert!(r.findings.is_empty(), "{:?}", r.findings);
    assert!(output(&r).contains("No differences found"));
}

#[test]
fn execute_other_outcomes() {
    let f = new_fixture();
    // Succeeds in both.
    let mut o = f.options("true");
    o.execute = true;
    o.timeout = Duration::from_secs(10);
    let r = diagnose(&Context::new(), o);
    assert!(findings(&r).contains("runs in both environments"));
    assert!(output(&r).contains("succeeded"));
    // Works under cron, fails in the shell ($LOGNAME only in cron's environment).
    let mut o = f.options("test -n \"$LOGNAME\"");
    o.execute = true;
    o.exec = Some(Arc::new(Local::default()));
    let got = findings(&diagnose(&Context::new(), o));
    assert!(
        got.contains("works under cron, fails in your shell (exit 1)"),
        "{got}"
    );
    // Fails in both with different codes; empty shell vars use the default environment.
    let mut o = f.options("[ \"$LOGNAME\" = u ] && exit 4 || exit 5");
    o.execute = true;
    o.shell.vars.clear();
    let got = findings(&diagnose(&Context::new(), o));
    assert!(got.contains("fails in both environments"), "{got}");
    assert!(got.contains("cron exit 4, shell exit 5"), "{got}");
    assert_eq!(format::status_name(RunStatus::TimedOut), "timed_out");
    for s in [
        RunStatus::Started,
        RunStatus::Skipped,
        RunStatus::Observed,
        RunStatus::Failed,
    ] {
        assert!(!format::status_name(s).is_empty());
    }
}

/// Another user's login shell, run by root for `tick doctor --job`, leads its own process
/// group (its own session when doctor has a terminal, so it cannot open root's /dev/tty), and
/// whatever it left running in the background is killed with it.
#[cfg(target_os = "linux")]
#[test]
fn another_users_shell_cannot_keep_roots_terminal_or_linger() {
    let root = fs::read_to_string("/proc/self/status")
        .is_ok_and(|s| s.lines().any(|l| l.starts_with("Uid:\t0\t")));
    if !root
        || tick_executor::proc::credential_for("nobody")
            .ok()
            .flatten()
            .is_none()
    {
        return;
    }
    let d = tempfile::tempdir().unwrap();
    fs::set_permissions(d.path(), fs::Permissions::from_mode(0o777)).unwrap();
    let report = d.path().join("report");
    let shell = d.path().join("shell");
    script(
        &shell.to_string_lossy(),
        &format!(
            "#!/bin/sh\n\
             set -- $(cut -d')' -f2 /proc/$$/stat)\n\
             sleep 300 &\n\
             echo \"pid=$$ pgid=$3 sid=$4 bg=$!\" > {}\n\
             if sh -c ': </dev/tty' 2>/dev/null; then echo tty >> {0}; fi\n\
             printf '\\n__TICK_ENV_BEGIN__\\nA=1\\n__TICK_ENV_END__\\n'\n",
            report.display()
        ),
        0o755,
    );
    let acct = tick_executor::Account {
        name: "nobody".into(),
        home: "/".into(),
    };
    let env = login_shell_env_as(&Context::new(), &acct, &shell.to_string_lossy()).unwrap();
    assert_eq!(env.get("A").map(String::as_str), Some("1"));
    let got = fs::read_to_string(&report).unwrap();
    let field = |k: &str| {
        got.split_whitespace()
            .find_map(|w| w.strip_prefix(&format!("{k}=")))
            .unwrap()
            .to_string()
    };
    assert_eq!(field("pid"), field("pgid"), "{got}");
    assert!(
        !got.contains("tty"),
        "the shell could open a terminal: {got}"
    );
    let bg = field("bg");
    std::thread::sleep(Duration::from_millis(200));
    let alive = fs::read_to_string(format!("/proc/{bg}/stat"))
        .is_ok_and(|s| !s.split(") ").nth(1).unwrap_or("").starts_with('Z'));
    assert!(!alive, "background process {bg} outlived the shell: {got}");
}
