//! End-to-end tests of `tick crontab` against a spool in a temporary directory.
use super::*;
use crate::testsupport::TestApp;
use std::os::unix::fs::PermissionsExt;

const ME: &str = "alice";

struct Env {
    dir: tempfile::TempDir,
    t: TestApp,
    host: Host,
}

impl Env {
    fn new(uid: u32) -> Env {
        let dir = tempfile::tempdir().unwrap();
        let spool = dir.path().join("spool");
        std::fs::create_dir(&spool).unwrap();
        let tmp = dir.path().join("tmp");
        std::fs::create_dir(&tmp).unwrap();
        let t = TestApp::new();
        t.setenv("TMPDIR", &tmp.to_string_lossy());
        let me = getuid().as_raw();
        let host = Host {
            uid,
            user: ME.into(),
            spool,
            allow: dir.path().join("cron.allow"),
            deny: dir.path().join("cron.deny"),
            privs: Privs::Plain,
            // Every known user maps to the test process's own uid, so a real-root run in
            // Docker can chown to it.
            lookup_uid: Arc::new(move |n| matches!(n, "alice" | "bob").then_some(me)),
            crontab_gid: None,
            cluster_file: dir.path().join(".cron.hostname"),
            hostname: "web1".into(),
        };
        Env { dir, t, host }
    }

    fn user() -> Env {
        Env::new(getuid().as_raw().max(1000))
    }

    fn run(&self, args: &[&str]) -> i32 {
        let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
        crontab_main(&self.t.app, &self.host, &a)
    }

    fn stdin(&self, s: &str) {
        *self.t.stdin.lock().unwrap() = std::io::Cursor::new(s.as_bytes().to_vec());
    }

    fn file(&self, name: &str, text: &str) -> String {
        let p = self.dir.path().join(name);
        std::fs::write(&p, text).unwrap();
        p.to_string_lossy().into_owned()
    }

    fn installed(&self, user: &str) -> Option<String> {
        std::fs::read_to_string(self.host.spool.join(user)).ok()
    }

    fn spool_names(&self) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(&self.host.spool)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    fn tmp_names(&self) -> Vec<String> {
        std::fs::read_dir(self.dir.path().join("tmp"))
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect()
    }

    /// An editor script; `body` runs with the file to edit as `$1`.
    fn editor(&self, body: &str) {
        let p = self.dir.path().join("editor.sh");
        write_script(&p, &format!("#!/bin/sh\n{body}\n"));
        self.t.setenv("VISUAL", &p.to_string_lossy());
    }

    fn err(&self) -> String {
        self.t.err_text()
    }
}

const GOOD: &str = "# mine\nMAILTO=\"\"\n*/5 * * * * echo hi\n";
const BAD: &str = "61 * * * * echo bad\n";

#[test]
fn install_list_remove() {
    let e = Env::user();
    let f = e.file("ct", GOOD);
    assert_eq!(e.run(&[&f]), 0, "{}", e.err());
    let raw = e.installed(ME).unwrap();
    assert!(raw.starts_with(HEADER_FIRST), "{raw}");
    assert!(raw.ends_with(GOOD));
    let meta = std::fs::metadata(e.host.spool.join(ME)).unwrap();
    assert_eq!(meta.permissions().mode() & 0o777, 0o600);
    // Atomic write: only the crontab is left in the spool.
    assert_eq!(e.spool_names(), vec![ME.to_string()]);

    assert_eq!(e.run(&["-l"]), 0);
    assert_eq!(e.t.take_out(), GOOD, "-l strips the header");

    assert_eq!(e.run(&["-r"]), 0);
    assert!(e.installed(ME).is_none());
    assert_eq!(e.run(&["-l"]), 1);
    assert!(e.err().contains("no crontab for alice"), "{}", e.err());
    assert_eq!(e.run(&["-r"]), 1);
}

#[test]
fn install_from_stdin_and_missing_newline() {
    let e = Env::user();
    e.stdin("@daily /bin/true");
    assert_eq!(e.run(&["-"]), 0, "{}", e.err());
    assert!(e.installed(ME).unwrap().ends_with("@daily /bin/true\n"));
    assert!(e.installed(ME).unwrap().contains("(<stdin> installed on"));
}

#[test]
fn replace_keeps_old_on_errors_and_prints_warnings() {
    let e = Env::user();
    assert_eq!(e.run(&[&e.file("good", GOOD)]), 0);
    let bad = e.file("bad", BAD);
    assert_eq!(e.run(&[&bad]), 1);
    assert!(e.err().contains(&format!("{bad}:1: error:")), "{}", e.err());
    assert!(e.err().contains("errors in crontab file, can't install"));
    assert!(e.installed(ME).unwrap().ends_with(GOOD), "old crontab kept");
    assert_eq!(e.spool_names(), vec![ME.to_string()]);

    let warn = e.file("warn", "* * * * * echo a%b\n");
    assert_eq!(e.run(&[&warn]), 0);
    assert!(
        e.err().contains(&format!("{warn}:1: warning:")),
        "{}",
        e.err()
    );
    assert!(e.installed(ME).unwrap().ends_with("echo a%b\n"));
}

#[test]
fn test_mode_checks_without_installing() {
    let e = Env::user();
    assert_eq!(e.run(&["-T", &e.file("g", GOOD)]), 0);
    assert_eq!(e.run(&["-T", &e.file("b", BAD)]), 1);
    assert!(e.installed(ME).is_none());
}

#[test]
fn remove_interactive() {
    let e = Env::user();
    assert_eq!(e.run(&[&e.file("g", GOOD)]), 0);
    e.stdin("maybe\nn\n");
    assert_eq!(e.run(&["-ri"]), 0);
    assert!(e.err().contains("really delete alice's crontab? (y/n)"));
    assert!(e.err().contains("Enter Y or N"));
    assert!(e.installed(ME).is_some());
    e.stdin("");
    assert_eq!(e.run(&["-r", "-i"]), 0, "end of input means no");
    assert!(e.installed(ME).is_some());
    e.stdin("y\n");
    assert_eq!(e.run(&["-i", "-r"]), 0);
    assert!(e.installed(ME).is_none());
}

#[test]
fn edit_installs_what_the_editor_wrote() {
    let e = Env::user();
    let src = e.file("src", GOOD);
    e.editor(&format!("cat '{src}' > \"$1\""));
    assert_eq!(e.run(&["-e"]), 0, "{}", e.err());
    assert!(
        e.err()
            .contains("no crontab for alice - using an empty one")
    );
    assert!(e.err().contains("installing new crontab"));
    assert!(e.installed(ME).unwrap().ends_with(GOOD));
    assert!(e.tmp_names().is_empty(), "working copy removed");

    // The editor sees the crontab without the header; leaving it alone changes nothing.
    let seen = e.file("seen", "");
    e.editor(&format!("cat \"$1\" > '{seen}'"));
    let before = e.installed(ME).unwrap();
    assert_eq!(e.run(&["-e"]), 0);
    assert_eq!(std::fs::read_to_string(&seen).unwrap(), GOOD);
    assert!(e.err().contains("no changes made to crontab"));
    assert_eq!(e.installed(ME).unwrap(), before);
    assert!(e.tmp_names().is_empty());
}

/// An editor that writes an invalid crontab the first time and a valid one the second.
fn flaky_editor(e: &Env) {
    let count = e.dir.path().join("count");
    let (bad, good) = (e.file("bad", BAD), e.file("good", GOOD));
    e.editor(&format!(
        "if [ -f '{c}' ]; then cat '{good}' > \"$1\"; else touch '{c}'; cat '{bad}' > \"$1\"; fi",
        c = count.display()
    ));
}

#[test]
fn edit_retries_after_errors() {
    let e = Env::user();
    flaky_editor(&e);
    e.stdin("y\n");
    assert_eq!(e.run(&["-e"]), 0, "{}", e.err());
    let err = e.err();
    assert!(err.contains(":1: error:"), "{err}");
    assert!(err.contains("errors in crontab file, can't install."));
    assert!(err.contains("Do you want to retry the same edit? (y/n)"));
    assert!(e.installed(ME).unwrap().ends_with(GOOD));
    assert!(e.tmp_names().is_empty());
}

#[test]
fn edit_declined_retry_installs_nothing() {
    let e = Env::user();
    flaky_editor(&e);
    e.stdin("n\n");
    assert_eq!(e.run(&["-e"]), 1);
    assert!(e.err().contains("edits left in"), "{}", e.err());
    assert!(
        e.installed(ME).is_none(),
        "a broken crontab is never installed"
    );
    let left = e.tmp_names();
    assert_eq!(left.len(), 1);
    assert_eq!(
        std::fs::read_to_string(e.dir.path().join("tmp").join(&left[0])).unwrap(),
        BAD
    );
}

#[test]
fn edit_editor_failure_installs_nothing() {
    let e = Env::user();
    e.editor("echo '* * * * * x' > \"$1\"; exit 3");
    assert_eq!(e.run(&["-e"]), 1);
    assert!(e.err().contains("exited with"), "{}", e.err());
    assert!(e.installed(ME).is_none());
}

#[test]
fn allow_deny_matrix() {
    // (cron.allow, cron.deny, allowed)
    let cases: &[(Option<&str>, Option<&str>, bool)] = &[
        (None, None, true),
        (Some("alice\n"), None, true),
        (Some("bob\n"), None, false),
        (Some(""), None, false),
        (Some("bob\n  alice  \n"), Some("alice\n"), true), // allow wins
        (Some("bob\n"), Some(""), false),
        (None, Some("alice\n"), false),
        (None, Some("bob\n"), true),
        (None, Some(""), true),
        (None, Some("# alice\n"), true),
    ];
    for (i, (allow, deny, ok)) in cases.iter().enumerate() {
        let e = Env::user();
        if let Some(a) = allow {
            std::fs::write(&e.host.allow, a).unwrap();
        }
        if let Some(d) = deny {
            std::fs::write(&e.host.deny, d).unwrap();
        }
        let code = e.run(&[&e.file("g", GOOD)]);
        assert_eq!(code == 0, *ok, "case {i}: {}", e.err());
        assert_eq!(e.installed(ME).is_some(), *ok, "case {i}");
        if !ok {
            assert!(
                e.err()
                    .contains("You (alice) are not allowed to use this program (crontab)"),
                "case {i}: {}",
                e.err()
            );
        }
        // Root is always allowed.
        let mut r = Env::new(0);
        r.host.allow = e.host.allow.clone();
        r.host.deny = e.host.deny.clone();
        assert_eq!(r.run(&[&r.file("g", GOOD)]), 0, "root, case {i}");
    }
}

#[test]
fn dash_u_needs_root() {
    let e = Env::user();
    assert_eq!(e.run(&["-u", "bob", "-l"]), 1);
    assert!(e.err().contains("must be privileged to use -u"));

    let r = Env::new(0);
    assert_eq!(r.run(&["-u", "bob", &r.file("g", GOOD)]), 0, "{}", r.err());
    assert!(r.installed("bob").is_some());
    assert!(r.installed(ME).is_none());
    assert_eq!(r.run(&["-ubob", "-l"]), 0);
    assert_eq!(r.t.take_out(), GOOD);
    assert_eq!(r.run(&["-u", "mallory", "-l"]), 1);
    assert!(r.err().contains("user `mallory' unknown"));
    assert_eq!(r.run(&["-u", "../etc", "-l"]), 1);
}

#[test]
fn usage_errors() {
    let e = Env::user();
    assert_eq!(e.run(&[]), 1);
    assert!(e.err().contains("usage error: file name must be specified"));
    assert_eq!(e.run(&["-l", "-r"]), 1);
    assert!(e.err().contains("only one operation permitted"));
}

#[test]
fn reads_a_debian_header() {
    let e = Env::user();
    std::fs::write(
        e.host.spool.join(ME),
        format!(
            "{HEADER_FIRST}\n# (/tmp/crontab.Ab12/crontab installed on Mon Dec 22 10:00:00 2026)\n# (Cron version -- $Id: crontab.c,v 2.13 1994/01/17 03:20:37 vixie Exp $)\n{GOOD}"
        ),
    )
    .unwrap();
    assert_eq!(e.run(&["-l"]), 0);
    assert_eq!(e.t.take_out(), GOOD);
}

#[test]
fn setgid_with_same_gid_round_trips() {
    // Privs::Setgid whose groups are both the process's own: setegid is a no-op that
    // succeeds, so the privilege juggling path runs for real.
    let mut e = Env::user();
    let g = getgid().as_raw();
    e.host.privs = Privs::Setgid {
        real: g,
        privileged: g,
    };
    let src = e.file("src", GOOD);
    e.editor(&format!("cat '{src}' > \"$1\""));
    assert_eq!(e.run(&["-e"]), 0, "{}", e.err());
    assert_eq!(e.run(&["-l"]), 0);
    assert_eq!(e.t.take_out(), GOOD);
    assert_eq!(getegid().as_raw(), g);
}

// ---- the multi-call entry ----

fn entry(t: &TestApp, argv0: &str, args: &[&str], privs: Privs) -> i32 {
    let a: Vec<String> = args.iter().map(|s| s.to_string()).collect();
    crate::run_entry(&t.app, argv0, &a, privs)
}

#[test]
fn argv0_dispatch() {
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("ct");
    std::fs::write(&f, GOOD).unwrap();
    let f = f.to_string_lossy();
    for argv0 in ["/usr/bin/crontab", "tick-crontab", "crontab"] {
        let t = TestApp::new();
        assert_eq!(entry(&t, argv0, &["-T", &f], Privs::Plain), 0, "{argv0}");
        let t = TestApp::new();
        assert_eq!(entry(&t, argv0, &["-x"], Privs::Plain), 1);
        assert!(t.err_text().starts_with("crontab: usage error"), "{argv0}");
    }
    // As tick, `-T` is not a command.
    let t = TestApp::new();
    assert_eq!(entry(&t, "/usr/bin/tick", &["-T", &f], Privs::Plain), 2);
    let t = TestApp::new();
    assert_eq!(
        entry(&t, "/usr/bin/tick", &["crontab", "-T", &f], Privs::Plain),
        0
    );
}

#[test]
fn setgid_refuses_other_commands() {
    let g = getgid().as_raw();
    let sg = Privs::Setgid {
        real: g,
        privileged: g,
    };
    for args in [
        &["validate", "/dev/null"][..],
        &["run"],
        &["exec", "true"],
        &["help"],
        &[],
    ] {
        let t = TestApp::new();
        assert_eq!(entry(&t, "/usr/bin/tick", args, sg), 1, "{args:?}");
        assert!(
            t.err_text().contains("only the crontab command is allowed"),
            "{args:?}"
        );
    }
    let dir = tempfile::tempdir().unwrap();
    let f = dir.path().join("ct");
    std::fs::write(&f, GOOD).unwrap();
    let t = TestApp::new();
    assert_eq!(
        entry(
            &t,
            "/usr/bin/tick",
            &["crontab", "-T", &f.to_string_lossy()],
            sg
        ),
        0,
        "{}",
        t.err_text()
    );
    let t = TestApp::new();
    assert_eq!(
        entry(
            &t,
            "/usr/bin/tick-crontab",
            &["-T", &f.to_string_lossy()],
            sg
        ),
        0
    );
    // Setuid is refused outright, crontab included.
    let t = TestApp::new();
    assert_eq!(entry(&t, "/usr/bin/crontab", &["-l"], Privs::Setuid), 1);
    assert!(t.err_text().contains("refusing to run setuid"));
    let t = TestApp::new();
    assert_eq!(entry(&t, "tick", &["status"], Privs::Setuid), 1);
}

#[test]
fn edit_refuses_a_swapped_working_copy() {
    // Someone controlling $TMPDIR replaces the copy while the editor runs: nothing installs.
    let e = Env::user();
    let evil = e.file("evil", "* * * * * evil\n");
    e.editor(&format!("rm -f \"$1\"; cp '{evil}' \"$1\""));
    assert_eq!(e.run(&["-e"]), 1);
    assert!(e.err().contains("must be edited in place"), "{}", e.err());
    assert_eq!(e.installed(ME), None);
    // A symlink in its place is refused too.
    e.editor(&format!("rm -f \"$1\"; ln -s '{evil}' \"$1\""));
    assert_eq!(e.run(&["-e"]), 1);
    assert_eq!(e.installed(ME), None);
}

#[test]
fn huge_crontabs_are_refused() {
    let e = Env::user();
    let big = "# filler\n".repeat((MAX_CRONTAB as usize) / 9 + 1);
    let f = e.file("big", &big);
    assert_eq!(e.run(&[&f]), 1);
    assert!(e.err().contains("larger than"), "{}", e.err());
    assert_eq!(e.installed(ME), None);
    e.stdin(&big);
    assert_eq!(e.run(&["-"]), 1);
    assert_eq!(e.installed(ME), None);
}

#[test]
fn file_names_cannot_inject_header_lines() {
    let e = Env::user();
    let f = e.file("x\n* * * * * injected", GOOD);
    assert_eq!(e.run(&[&f]), 0, "{}", e.err());
    let text = e.installed(ME).unwrap();
    assert!(
        !text.lines().any(|l| l.starts_with("* * * * * injected")),
        "{text}"
    );
}

// ---- cluster host (-n, -c), -x ----

#[test]
fn cluster_host_set_and_get() {
    let r = Env::new(0);
    assert_eq!(r.run(&["-c"]), 1);
    assert!(r.err().contains("no cluster host set"), "{}", r.err());
    // -n without a name: this host.
    assert_eq!(r.run(&["-n"]), 0, "{}", r.err());
    assert_eq!(
        std::fs::read_to_string(&r.host.cluster_file).unwrap(),
        "web1\n"
    );
    let mode = std::fs::metadata(&r.host.cluster_file)
        .unwrap()
        .permissions()
        .mode();
    assert_eq!(mode & 0o777, 0o644);
    assert_eq!(r.run(&["-n", "web2"]), 0);
    assert_eq!(r.run(&["-c"]), 0);
    assert_eq!(r.t.take_out(), "web2\n");
    // An empty name: no host runs the user crontabs.
    assert_eq!(r.run(&["-n", ""]), 0);
    assert_eq!(std::fs::read_to_string(&r.host.cluster_file).unwrap(), "\n");
    assert_eq!(r.run(&["-n", "a\nb"]), 1);
    assert!(r.err().contains("control characters"));
    // Only the file itself is left: the temp copy was renamed over it.
    let left: Vec<_> = std::fs::read_dir(r.dir.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.starts_with(".cron"))
        .collect();
    assert_eq!(left, [".cron.hostname"]);

    // Users may read it, not set it.
    let mut u = Env::user();
    u.host.cluster_file = r.host.cluster_file.clone();
    assert_eq!(u.run(&["-n", "evil"]), 1);
    assert!(u.err().contains("must be privileged to set host with -n"));
    assert_eq!(std::fs::read_to_string(&r.host.cluster_file).unwrap(), "\n");
    assert_eq!(u.run(&["-c"]), 0);
    assert_eq!(u.t.take_out(), "\n");
    // ... and a denied user cannot even read it.
    std::fs::write(&u.host.allow, "bob\n").unwrap();
    assert_eq!(u.run(&["-c"]), 1);
}

#[test]
fn cluster_file_written_by_crontab_steers_the_daemon_scan() {
    // The file `-n` writes is the one `tick run`'s scan reads.
    let r = Env::new(0);
    std::fs::write(r.host.spool.join(ME), GOOD).unwrap();
    let dirs = vec![(r.host.spool.clone(), crate::crontab::Kind::User)];
    let s = crate::jobs::Spool::new(
        r.host.cluster_file.clone(),
        Arc::new(|| "web1".into()),
        false,
    );
    assert_eq!(r.run(&["-n", "web2"]), 0);
    assert!(s.sources(&dirs, &|_| {}).is_empty());
    assert_eq!(r.run(&["-n"]), 0);
    assert_eq!(s.sources(&dirs, &|_| {}).len(), 1);
}

#[test]
fn debug_flags_are_ignored_with_a_note() {
    let e = Env::user();
    assert_eq!(
        e.run(&["-x", "ext,load", &e.file("g", GOOD)]),
        0,
        "{}",
        e.err()
    );
    assert!(
        e.err().contains("compiled without debugging enabled"),
        "{}",
        e.err()
    );
    assert!(e.installed(ME).is_some());
    assert_eq!(e.run(&["-x"]), 1);
    assert!(e.err().contains("option requires an argument -- 'x'"));
}

// ---- stale install temp files ----

fn aged(p: &std::path::Path, secs: u64) {
    let f = std::fs::File::create(p).unwrap();
    f.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(secs))
        .unwrap();
}

#[test]
fn install_removes_own_stale_temps() {
    let e = Env::user();
    let sp = &e.host.spool;
    aged(&sp.join(".tick-crontab.alice.1.0.ff"), 7200); // stale, mine: removed
    aged(&sp.join(".tick-crontab.alice.2.0.ff"), 60); // fresh (a concurrent crontab): kept
    aged(&sp.join(".tick-crontab.bob.3.0.ff"), 7200); // someone else's: kept
    assert_eq!(e.run(&[&e.file("g", GOOD)]), 0);
    let err = e.err();
    assert!(err.contains("removed stale temporary file"), "{err}");
    assert!(err.contains(".tick-crontab.alice.1.0.ff"), "{err}");
    assert_eq!(
        e.spool_names(),
        [".tick-crontab.alice.2.0.ff", ".tick-crontab.bob.3.0.ff", ME]
    );
    // Root installing for bob cleans bob's.
    let mut r = Env::new(0);
    r.host.spool = e.host.spool.clone();
    assert_eq!(r.run(&["-u", "bob", &r.file("g", GOOD)]), 0, "{}", r.err());
    assert_eq!(e.spool_names(), [".tick-crontab.alice.2.0.ff", ME, "bob"]);
}

#[test]
fn removal_needs_the_right_owner() {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join(".tick-crontab.alice.1.0.ff");
    aged(&p, 7200);
    let now = std::time::SystemTime::now();
    let me = getuid().as_raw();
    let other = me.wrapping_add(1);
    let r = remove_stale_temps(dir.path(), Some(ME), Some(other), now, STALE_TEMP_AGE);
    assert!(
        r.is_empty() && p.exists(),
        "a file another uid owns is kept"
    );
    let r = remove_stale_temps(dir.path(), Some("bob"), None, now, STALE_TEMP_AGE);
    assert!(r.is_empty() && p.exists());
    let r = remove_stale_temps(dir.path(), Some(ME), Some(me), now, STALE_TEMP_AGE);
    assert_eq!(r.len(), 1);
    assert!(!p.exists());
    assert!(
        remove_stale_temps(&dir.path().join("missing"), None, None, now, STALE_TEMP_AGE).is_empty()
    );
}

#[test]
fn spool_temp_is_written_complete_and_private() {
    let dir = tempfile::tempdir().unwrap();
    let tmp = dir.path().join(".tick-crontab.alice.1.0.ff");
    write_spool_temp(dir.path(), &tmp, b"* * * * * true\n", None).unwrap();
    assert_eq!(std::fs::read(&tmp).unwrap(), b"* * * * * true\n");
    let m = std::fs::symlink_metadata(&tmp).unwrap();
    assert_eq!(m.permissions().mode() & 0o777, 0o600);
    // The name is new: an existing file (or a planted link) there is an error.
    assert!(write_spool_temp(dir.path(), &tmp, b"x", None).is_err());
    let link = dir.path().join(".tick-crontab.alice.2.0.ff");
    std::os::unix::fs::symlink(dir.path().join("elsewhere"), &link).unwrap();
    assert!(write_spool_temp(dir.path(), &link, b"x", None).is_err());
    assert!(!dir.path().join("elsewhere").exists());
}

#[test]
fn install_leaves_no_temp_file() {
    let e = Env::user();
    assert_eq!(e.run(&[&e.file("g", GOOD)]), 0, "{}", e.err());
    assert_eq!(e.spool_names(), [ME]);
}

#[test]
fn stale_age_spares_a_running_install_only() {
    // Five minutes: far longer than an install holds its spool temp, far shorter than the hour
    // a killed crontab's file used to sit in the spool.
    assert_eq!(STALE_TEMP_AGE, std::time::Duration::from_secs(300));
    let dir = tempfile::tempdir().unwrap();
    aged(&dir.path().join(".tick-crontab.alice.1.0.ff"), 600);
    aged(&dir.path().join(".tick-crontab.alice.2.0.ff"), 30);
    let now = std::time::SystemTime::now();
    let r = remove_stale_temps(dir.path(), Some(ME), None, now, STALE_TEMP_AGE);
    assert_eq!(r.len(), 1, "{r:?}");
    assert!(dir.path().join(".tick-crontab.alice.2.0.ff").exists());
}

/// What a `crontab` killed while writing leaves: on Linux the file has no name until it is
/// complete, so nothing.
#[cfg(target_os = "linux")]
#[test]
fn unnamed_temp_has_no_name_until_linked() {
    use std::os::unix::fs::MetadataExt;
    let dir = tempfile::tempdir().unwrap();
    let names = || {
        let mut v: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        v.sort();
        v
    };
    let body = vec![b'#'; 1 << 20];
    let f = unnamed_temp(dir.path(), &body, None)
        .unwrap()
        .expect("O_TMPFILE on the test filesystem");
    assert!(names().is_empty(), "{:?}", names());
    drop(f); // killed before the link
    assert!(names().is_empty(), "{:?}", names());

    let f = unnamed_temp(dir.path(), &body, None).unwrap().unwrap();
    let tmp = dir.path().join(".tick-crontab.alice.1.0.ff");
    link_unnamed(&f, &tmp).unwrap();
    drop(f);
    assert_eq!(names(), [".tick-crontab.alice.1.0.ff"]);
    assert_eq!(std::fs::read(&tmp).unwrap(), body);
    let m = std::fs::symlink_metadata(&tmp).unwrap();
    assert_eq!((m.permissions().mode() & 0o777, m.nlink()), (0o600, 1));
    // The link never replaces a file.
    let f = unnamed_temp(dir.path(), b"y", None).unwrap().unwrap();
    assert!(link_unnamed(&f, &tmp).is_err());
    assert_eq!(std::fs::read(&tmp).unwrap(), body);
}

/// Without O_TMPFILE (here: a directory that is not one), the named fallback is used and
/// reports the real error.
#[cfg(target_os = "linux")]
#[test]
fn unnamed_temp_falls_back_when_unsupported() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("plain");
    std::fs::write(&file, "").unwrap();
    assert!(unnamed_temp(&file, b"x", None).unwrap().is_none());
    let tmp = dir.path().join(".tick-crontab.alice.1.0.ff");
    write_spool_temp(&file, &tmp, b"x", None).unwrap();
    assert_eq!(std::fs::read(&tmp).unwrap(), b"x");
}

// ---- signals while the editor runs ----

#[test]
fn sigint_and_sigquit_are_ignored_while_the_editor_runs() {
    // The editor sends this very test process SIGINT and SIGQUIT: with their default action
    // the whole test binary would die. Instead crontab goes on and installs the edit.
    let e = Env::user();
    let src = e.file("src", GOOD);
    let pid = std::process::id();
    e.editor(&format!(
        "kill -INT {pid}; kill -QUIT {pid}; sleep 0.2; cat '{src}' > \"$1\""
    ));
    assert_eq!(e.run(&["-e"]), 0, "{}", e.err());
    assert!(e.installed(ME).unwrap().ends_with(GOOD));
    // While a guard lives the signals are off (other tests' editors may hold one too, so
    // that the default action is back afterwards is only checked when none can be running:
    // the guard count is what decides it).
    let g = EditorSignals::ignore();
    assert!(!EditorSignals::armed());
    drop(g);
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
