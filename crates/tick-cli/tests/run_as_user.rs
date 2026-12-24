//! Jobs that run as another user, through the built `tick` binary: `expect.file` is checked
//! with that user's rights. Needs root on Linux (skipped otherwise) and the `nobody` account.

use std::os::unix::fs::PermissionsExt;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

fn root_on_linux() -> bool {
    cfg!(target_os = "linux")
        && Command::new("id")
            .arg("-u")
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "0")
}

#[test]
fn expect_file_is_checked_with_the_job_users_rights() {
    if !root_on_linux() {
        eprintln!("skipped: needs root on Linux");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    let base = d.path();
    std::fs::set_permissions(base, std::fs::Permissions::from_mode(0o755)).unwrap();
    let (secret, public, state) = (base.join("secret"), base.join("public"), base.join("state"));
    for (dir, mode) in [(&secret, 0o700), (&public, 0o755), (&state, 0o700)] {
        std::fs::create_dir(dir).unwrap();
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    }
    std::fs::write(secret.join("a.txt"), "s").unwrap();
    std::fs::write(public.join("a.txt"), "p").unwrap();
    let crontab = base.join("crontab");
    std::fs::write(
        &crontab,
        format!(
            "HOME=/\n# tick: name=hidden expect.file={s}/*.txt\n@reboot nobody true\n\
             # tick: name=visible expect.file={p}/*.txt\n@reboot nobody true\n\
             # tick: name=root expect.file={s}/*.txt\n@reboot root true\n",
            s = secret.display(),
            p = public.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&crontab, std::fs::Permissions::from_mode(0o644)).unwrap();
    let journal = state.join("journal.db");
    let tick = env!("CARGO_BIN_EXE_tick");
    let mut agent = Command::new(tick)
        .arg("run")
        .arg("--system")
        .arg(&crontab)
        .arg("--journal")
        .arg(&journal)
        .arg("--lock-dir")
        .arg(state.join("locks"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(30);
    let logs = loop {
        let out = Command::new(tick)
            .args(["logs", "--json", "--limit", "0", "--journal"])
            .arg(&journal)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let done = text
            .lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .filter(|v| v["status"] != "started")
            .count();
        if done >= 3 || Instant::now() > deadline {
            break text;
        }
        std::thread::sleep(Duration::from_millis(200));
    };
    let _ = agent.kill();
    let _ = agent.wait();
    let run = |name: &str| -> serde_json::Value {
        logs.lines()
            .filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok())
            .find(|v| v["job_id"].as_str().is_some_and(|j| j.ends_with(name)))
            .unwrap_or_else(|| panic!("no run of {name} in {logs}"))
    };
    let hidden = run("hidden");
    assert_eq!(hidden["status"], "failed", "{hidden}");
    let reason = hidden["reason"].as_str().unwrap();
    assert!(
        reason
            .starts_with("assertion failed: expect.file: checking as \"nobody\": no file matches"),
        "{reason}"
    );
    assert_eq!(run("visible")["status"], "succeeded", "{}", run("visible"));
    assert_eq!(run("root")["status"], "succeeded", "{}", run("root"));
}

/// Installed setgid (as `crontab`), the binary never serves the agent's helper modes, whatever
/// argv0 claims: `exec -a tick tick-crontab __tick-helper file-check` must not glob with the
/// borrowed group.
#[test]
fn a_set_id_binary_serves_no_helper_modes() {
    use std::io::Write;
    use std::os::unix::process::CommandExt;
    if !root_on_linux() {
        eprintln!("skipped: needs root on Linux");
        return;
    }
    let d = tempfile::tempdir().unwrap();
    std::fs::set_permissions(d.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    let bin = d.path().join("tick-crontab");
    std::fs::copy(env!("CARGO_BIN_EXE_tick"), &bin).unwrap();
    // Group 1 (daemon on Debian), not nobody's own.
    std::os::unix::fs::chown(&bin, Some(0), Some(1)).unwrap();
    std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o2755)).unwrap();
    for argv0 in ["tick", "/usr/bin/tick", "tick-crontab"] {
        let mut child = Command::new(&bin)
            .arg0(argv0)
            .args(["__tick-helper", "file-check"])
            .uid(65534)
            .gid(65534)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(b"/etc/*");
        let out = child.wait_with_output().unwrap();
        let (stdout, stderr) = (
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr),
        );
        assert_ne!(out.status.code(), Some(0), "{argv0}: {stdout} {stderr}");
        assert!(!stdout.starts_with("ok "), "{argv0}: served: {stdout}");
        if argv0.ends_with("tick") {
            assert!(stderr.contains("set-id privileges"), "{argv0}: {stderr}");
        }
    }
}
