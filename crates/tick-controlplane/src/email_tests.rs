use super::*;
use crate::notify::RandFn;
use crate::testutil::{FakeSmtp, TlsSmtp, recording_sleep, t0, test_pki};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use tick_api::{Alert, AlertKind, JobSpec};

fn note(event: Event) -> Notification {
    Notification {
        event,
        alert: Alert {
            id: "al_7".into(),
            job_id: "web1:backup".into(),
            kind: AlertKind::Failed,
            opened: t0(),
            resolved: (event == Event::Resolved).then(t0),
            message: "exit 2".into(),
        },
        job: JobSpec {
            id: "web1:backup".into(),
            host: "web1".into(),
            name: "backup".into(),
            schedule: "0 2 * * *".into(),
            timezone: "Europe/Berlin".into(),
            command: "/usr/local/bin/backup.sh".into(),
            source: "/etc/crontab:3".into(),
            ..Default::default()
        },
    }
}

fn cfg(port: u16) -> EmailConfig {
    EmailConfig {
        host: "127.0.0.1".into(),
        port,
        security: SmtpSecurity::Plain,
        from: "tickd <tickd@example.com>".into(),
        to: vec!["ops@example.com".into(), " oncall@example.com ".into()],
        public_url: "https://tickd.example.com/".into(),
        ..Default::default()
    }
}

fn fast(n: &mut EmailNotifier, attempts: usize) {
    let (sleep, _) = recording_sleep();
    let half: RandFn = Arc::new(|| 0.5);
    n.retry = Retry {
        attempts,
        sleep: Some(sleep),
        rand: Some(half),
        ..Default::default()
    };
}

#[tokio::test]
async fn sends_plain_text_alert_with_auth_and_link() {
    let srv = FakeSmtp::start(&[], true).await;
    let mut c = cfg(srv.port);
    c.username = "alice".into();
    c.password = "s3cret".into();
    let mut n = EmailNotifier::new(&c).unwrap();
    fast(&mut n, 1);
    n.notify(&note(Event::Opened)).await.unwrap();
    let mails = srv.mails();
    assert_eq!(mails.len(), 1);
    let m = &mails[0];
    assert_eq!(m.auth, "AUTH PLAIN AGFsaWNlAHMzY3JldA==");
    assert_eq!(m.from, "<tickd@example.com>");
    assert_eq!(m.rcpts, ["<ops@example.com>", "<oncall@example.com>"]);
    for want in [
        "Subject: [tickd] ALERT [failed] backup on web1: exit 2",
        "Content-Type: text/plain; charset=utf-8",
        "To: ops@example.com, oncall@example.com",
        "Event:    opened",
        "Kind:     failed",
        "Job:      backup (web1:backup)",
        "Schedule: 0 2 * * * (Europe/Berlin)",
        "Command:  /usr/local/bin/backup.sh",
        "Opened:   2026-03-01T03:00:00Z",
        "Message:  exit 2",
        "View in tickd: https://tickd.example.com/#job=web1%3Abackup",
    ] {
        assert!(m.data.contains(want), "missing {want:?} in:\n{}", m.data);
    }

    n.notify(&note(Event::Resolved)).await.unwrap();
    let m = srv.mails().pop().unwrap();
    assert!(
        m.data
            .contains("Subject: [tickd] RESOLVED [failed] backup on web1")
            && m.data.contains("Resolved: 2026-03-01T03:00:00Z"),
        "{}",
        m.data
    );
}

#[tokio::test]
async fn transient_reply_is_retried_permanent_is_not() {
    let srv = FakeSmtp::start(&[451, 451], false).await;
    let mut n = EmailNotifier::new(&cfg(srv.port)).unwrap();
    fast(&mut n, 3);
    n.notify(&note(Event::Opened)).await.unwrap();
    assert_eq!(srv.attempts.load(Ordering::SeqCst), 3);
    assert_eq!(srv.mails().len(), 1);

    let srv = FakeSmtp::start(&[550, 550, 550], false).await;
    let mut n = EmailNotifier::new(&cfg(srv.port)).unwrap();
    fast(&mut n, 3);
    let err = n.notify(&note(Event::Opened)).await.unwrap_err();
    assert_eq!(srv.attempts.load(Ordering::SeqCst), 1, "5xx retried: {err}");
    assert!(err.0.starts_with("smtp: "), "{err}");
}

#[tokio::test]
async fn connection_refused_is_transient_and_auth_needs_server_support() {
    let ln = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = ln.local_addr().unwrap().port();
    drop(ln);
    let mut n = EmailNotifier::new(&cfg(port)).unwrap();
    fast(&mut n, 2);
    let err = n.notify(&note(Event::Opened)).await.unwrap_err();
    assert!(err.0.starts_with("after 2 attempts: smtp:"), "{err}");

    // Credentials but no AUTH offered: a client error, not retried.
    let srv = FakeSmtp::start(&[], false).await;
    let mut c = cfg(srv.port);
    c.username = "alice".into();
    c.password = "pw".into();
    let mut n = EmailNotifier::new(&c).unwrap();
    fast(&mut n, 3);
    let err = n.notify(&note(Event::Opened)).await.unwrap_err();
    assert!(
        !err.0.starts_with("after") && srv.mails().is_empty(),
        "{err}"
    );
}

#[tokio::test]
async fn starttls_is_required_when_configured() {
    // The fake server does not offer STARTTLS: tickd must refuse to send in the clear.
    let srv = FakeSmtp::start(&[], false).await;
    let mut c = cfg(srv.port);
    c.security = SmtpSecurity::StartTls;
    let mut n = EmailNotifier::new(&c).unwrap();
    fast(&mut n, 3);
    let err = n.notify(&note(Event::Opened)).await.unwrap_err();
    assert!(err.0.contains("STARTTLS"), "{err}");
    assert!(srv.mails().is_empty() && srv.attempts.load(Ordering::SeqCst) == 0);

    // Implicit TLS against a plain server fails during the handshake.
    let srv = FakeSmtp::start(&[], false).await;
    c.security = SmtpSecurity::Tls;
    c.timeout = Duration::from_secs(2);
    let mut n = EmailNotifier::new(&c).unwrap();
    fast(&mut n, 1);
    assert!(n.notify(&note(Event::Opened)).await.is_err());
    assert!(srv.mails().is_empty());
}

#[test]
fn config_validation() {
    let ok = cfg(25);
    assert!(EmailNotifier::new(&ok).is_ok());
    type Edit = fn(&mut EmailConfig);
    let cases: [(&str, Edit); 6] = [
        ("host is required", |c| c.host.clear()),
        ("invalid from", |c| c.from = "not an address".into()),
        ("invalid to", |c| c.to = vec!["a@b".into(), "@@".into()]),
        ("at least one recipient", |c| c.to = vec![" ".into()]),
        ("set together", |c| c.username = "u".into()),
        ("set together", |c| c.password = "p".into()),
    ];
    for (want, f) in cases {
        let mut c = ok.clone();
        f(&mut c);
        let err = EmailNotifier::new(&c).unwrap_err();
        assert!(err.0.contains(want), "{want}: {err}");
    }
    let mut c = ok.clone();
    c.password = "hunter2".into();
    assert!(!format!("{c:?}").contains("hunter2"));
    let n = EmailNotifier::new(&ok).unwrap();
    assert!(format!("{n:?}").contains("ops@example.com"));
    for (s, want) in [
        ("STARTTLS", Some(SmtpSecurity::StartTls)),
        ("", Some(SmtpSecurity::StartTls)),
        ("tls", Some(SmtpSecurity::Tls)),
        ("smtps", Some(SmtpSecurity::Tls)),
        ("ssl", Some(SmtpSecurity::Tls)),
        ("plain", Some(SmtpSecurity::Plain)),
        ("none", Some(SmtpSecurity::Plain)),
        ("maybe", None),
    ] {
        assert_eq!(SmtpSecurity::parse(s), want, "{s}");
    }
    assert_eq!(
        [
            SmtpSecurity::StartTls.default_port(),
            SmtpSecurity::Tls.default_port(),
            SmtpSecurity::Plain.default_port()
        ],
        [587, 465, 25]
    );
}

#[test]
fn subject_and_link_helpers() {
    let mut n = note(Event::Opened);
    n.alert.message = "line one\r\nBcc: evil@example.com\n".into();
    let s = subject(&n);
    assert!(!s.contains('\n') && !s.contains('\r'), "{s:?}");
    n.alert.message = "x".repeat(500);
    assert_eq!(subject(&n).chars().count(), 200);
    assert_eq!(job_link("", "a"), "");
    assert_eq!(
        job_link("http://h:8080/", "web 1/a:b~c"),
        "http://h:8080/#job=web%201%2Fa%3Ab~c"
    );
    let mut j = note(Event::Opened);
    j.job.name.clear();
    j.job.timezone.clear();
    let b = body(&j, "");
    assert!(
        b.contains("Job:      web1:backup (web1:backup)")
            && b.contains("Schedule: 0 2 * * *\n")
            && !b.contains("View in tickd"),
        "{b}"
    );
    j.job.schedule.clear();
    assert!(!body(&j, "").contains("Schedule:"));
}

#[tokio::test]
async fn header_injection_stays_in_the_subject() {
    let srv = FakeSmtp::start(&[], false).await;
    let mut n = EmailNotifier::new(&cfg(srv.port)).unwrap();
    fast(&mut n, 1);
    let mut msg = note(Event::Opened);
    msg.alert.message = "boom\r\nBcc: evil@example.com".into();
    n.notify(&msg).await.unwrap();
    let m = srv.mails().pop().unwrap();
    assert_eq!(m.rcpts.len(), 2);
    let headers = m.data.split("\r\n\r\n").next().unwrap();
    assert!(!headers.lines().any(|l| l.starts_with("Bcc:")), "{headers}");
}

fn tls_cfg(port: u16, security: SmtpSecurity, ca_pem: &str) -> EmailConfig {
    EmailConfig {
        security,
        ca_pem: ca_pem.as_bytes().to_vec(),
        timeout: Duration::from_secs(5),
        ..cfg(port)
    }
}

#[tokio::test]
async fn implicit_tls_and_starttls_verify_against_the_extra_ca() {
    let pki = test_pki(&["127.0.0.1", "localhost"]);
    for (implicit, security) in [(true, SmtpSecurity::Tls), (false, SmtpSecurity::StartTls)] {
        let srv = TlsSmtp::start(&pki, implicit).await;
        let mut c = tls_cfg(srv.port, security, &pki.ca_pem);
        c.username = "alice".into();
        c.password = "s3cret".into();
        let mut n = EmailNotifier::new(&c).unwrap();
        fast(&mut n, 1);
        n.notify(&note(Event::Opened)).await.unwrap();
        let mails = srv.mails();
        assert_eq!(mails.len(), 1, "{security:?}");
        let m = &mails[0];
        assert!(m.tls, "{security:?}: message sent before TLS");
        assert_eq!(m.auth, "AUTH PLAIN AGFsaWNlAHMzY3JldA==");
        assert_eq!(m.rcpts, ["<ops@example.com>", "<oncall@example.com>"]);
        assert!(
            m.data
                .contains("Subject: [tickd] ALERT [failed] backup on web1")
        );
        assert_eq!(srv.failed_handshakes(), 0);
    }
}

#[tokio::test]
async fn tls_rejects_unknown_ca_and_hostname_mismatch() {
    let pki = test_pki(&["localhost"]);
    for (implicit, security) in [(true, SmtpSecurity::Tls), (false, SmtpSecurity::StartTls)] {
        // Trusted CA, but the certificate is for localhost and we dial 127.0.0.1.
        let srv = TlsSmtp::start(&pki, implicit).await;
        let mut n = EmailNotifier::new(&tls_cfg(srv.port, security, &pki.ca_pem)).unwrap();
        fast(&mut n, 3);
        let err = n.notify(&note(Event::Opened)).await.unwrap_err();
        assert!(
            err.0
                .contains("certificate not valid for name \"127.0.0.1\""),
            "{security:?}: {err}"
        );
        assert!(
            !err.0.starts_with("after"),
            "TLS errors are permanent: {err}"
        );
        assert!(srv.mails().is_empty());

        // Right name, but only the public roots: the test CA is unknown.
        let srv = TlsSmtp::start(&pki, implicit).await;
        let mut c = tls_cfg(srv.port, security, "");
        c.host = "localhost".into();
        let mut n = EmailNotifier::new(&c).unwrap();
        fast(&mut n, 1);
        let err = n.notify(&note(Event::Opened)).await.unwrap_err();
        assert!(err.0.contains("UnknownIssuer"), "{security:?}: {err}");
        assert!(srv.mails().is_empty());
    }

    // With the CA and the certificate's name, the same server works.
    let srv = TlsSmtp::start(&pki, true).await;
    let mut c = tls_cfg(srv.port, SmtpSecurity::Tls, &pki.ca_pem);
    c.host = "localhost".into();
    let mut n = EmailNotifier::new(&c).unwrap();
    fast(&mut n, 1);
    n.notify(&note(Event::Opened)).await.unwrap();
    assert_eq!(srv.mails().len(), 1);
}

#[test]
fn bad_ca_pem_is_a_config_error() {
    for pem in [
        "not a certificate",
        "-----BEGIN CERTIFICATE-----\n!!\n-----END CERTIFICATE-----\n",
    ] {
        let err = EmailNotifier::new(&tls_cfg(25, SmtpSecurity::StartTls, pem)).unwrap_err();
        assert!(err.0.starts_with("smtp: CA certificates: "), "{err}");
    }
    // Plain never uses TLS, so the CA is not even parsed.
    assert!(EmailNotifier::new(&tls_cfg(25, SmtpSecurity::Plain, "junk")).is_ok());
    let c = tls_cfg(25, SmtpSecurity::Tls, "abc");
    assert!(format!("{c:?}").contains("ca_pem: 3 bytes"));
}
