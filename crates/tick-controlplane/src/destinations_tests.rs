use super::*;

fn env(k: &str) -> Option<String> {
    match k {
        "PD_KEY" => Some(" pd-from-env \n".into()),
        "HOOK" => Some("https://hooks.example.com/t/secret?x=1".into()),
        "SLACK_URL" => Some("https://hooks.slack.com/services/T/B/secret".into()),
        "BLANK" => Some("  ".into()),
        _ => None,
    }
}

#[test]
fn parses_every_kind_with_file_and_env_references() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pd.key"), "pd-from-file\n").unwrap();
    std::fs::write(dir.path().join("slack.url"), "https://hooks.slack.com/x\n").unwrap();
    let text = r##"
[email.ops]
to = ["ops@example.com", " Oncall <oncall@example.com> ", ""]
from = " tickd <t@example.com> "

[email.dev]
to = ["dev@example.com"]

[pagerduty.db-oncall]
routing_key_file = "pd.key"

[pagerduty.web]
routing_key_env = "PD_KEY"
url = "https://events.eu.pagerduty.com/v2/enqueue"

[webhook.audit]
url = "https://audit.example.com/hook"

[webhook.env]
url_env = "HOOK"

[slack.dba]
channel = " #dba "
webhook_url_file = "slack.url"

[slack.plain]
"##;
    let d = parse(text, dir.path(), &env).unwrap();
    assert_eq!(
        d.email["ops"],
        EmailDestination {
            to: vec![
                "ops@example.com".into(),
                "Oncall <oncall@example.com>".into()
            ],
            from: "tickd <t@example.com>".into(),
        }
    );
    assert_eq!(d.email["dev"].from, "");
    let pd = &d.pagerduty["db-oncall"];
    assert_eq!(pd.routing_key, "pd-from-file");
    assert!(pd.key_source.starts_with("file ") && pd.key_source.ends_with("pd.key"));
    assert_eq!(d.pagerduty["web"].routing_key, "pd-from-env");
    assert_eq!(d.pagerduty["web"].key_source, "$PD_KEY");
    assert_eq!(d.webhook["audit"].url, "https://audit.example.com/hook");
    assert_eq!(
        d.webhook["env"].url,
        "https://hooks.example.com/t/secret?x=1"
    );
    assert_eq!(d.slack["dba"].channel, "#dba");
    assert_eq!(d.slack["dba"].webhook_url, "https://hooks.slack.com/x");
    assert_eq!(d.slack["plain"], SlackDestination::default());
    assert_eq!(
        d.routes(),
        [
            "email:dev",
            "email:ops",
            "pagerduty:db-oncall",
            "pagerduty:web",
            "webhook:audit",
            "webhook:env",
            "slack:dba",
            "slack:plain"
        ]
    );
    // Debug never prints secrets.
    let dbg = format!("{d:?}");
    for secret in ["pd-from-file", "pd-from-env", "secret", "hooks.slack.com/x"] {
        assert!(!dbg.contains(secret), "{secret} in {dbg}");
    }
    assert!(dbg.contains("https://hooks.example.com") && dbg.contains("<redacted>"));
    assert_eq!(
        parse("", dir.path(), &env).unwrap(),
        Destinations::default()
    );
}

#[test]
fn rejects_inline_secrets_and_bad_entries() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("empty"), "\n").unwrap();
    for (text, want) in [
        (
            "[email.ops]\nto = []",
            "[email.ops]: to needs at least one address",
        ),
        ("[email.ops]\nto = \"a@b\"", "invalid type"),
        (
            "[email.ops]\nto = [\"a@b\"]\ncc = [\"x\"]",
            "unknown field `cc`",
        ),
        ("[sms.ops]\nto = 1", "unknown field `sms`"),
        (
            "[email.\"o ps\"]\nto = [\"a@b\"]",
            "[email.\"o ps\"]: names are 1-64",
        ),
        (
            "[pagerduty.\"\"]\nrouting_key_env = \"PD_KEY\"",
            "names are 1-64",
        ),
        (
            "[pagerduty.db]\nrouting_key = \"R0UT1NG\"",
            "[pagerduty.db]: inline routing_key is not allowed",
        ),
        (
            "[pagerduty.db]\nurl = \"https://x\"",
            "routing_key_file or routing_key_env is required",
        ),
        (
            "[pagerduty.db]\nrouting_key_env = \"PD_KEY\"\nrouting_key_file = \"k\"",
            "set only one of routing_key_file and routing_key_env",
        ),
        (
            "[pagerduty.db]\nrouting_key_env = \"NOPE\"",
            "routing_key_env: $NOPE is not set",
        ),
        (
            "[pagerduty.db]\nrouting_key_env = \"BLANK\"",
            "routing_key_env: $BLANK is not set",
        ),
        (
            "[pagerduty.db]\nrouting_key_file = \"missing\"",
            "routing_key_file",
        ),
        (
            "[pagerduty.db]\nrouting_key_file = \"empty\"",
            "routing_key from file",
        ),
        (
            "[pagerduty.db]\nrouting_key_env = \"PD_KEY\"\nurl = \"events.pagerduty.com\"",
            "url \"events.pagerduty.com\" must start with http:// or https://",
        ),
        (
            "[webhook.a]",
            "[webhook.a]: url, url_file or url_env is required",
        ),
        (
            "[webhook.a]\nurl = \"https://a\"\nurl_env = \"HOOK\"",
            "set only one of url, url_file and url_env",
        ),
        (
            "[webhook.a]\nurl = \"ftp://user:pw@host/x\"",
            "url \"ftp://host\" must start with",
        ),
        (
            "[slack.a]\nwebhook_url = \"https://hooks.slack.com/services/SECRET\"",
            "[slack.a]: inline webhook_url is not allowed",
        ),
        (
            "[slack.a]\nwebhook_url_env = \"HOOK\"\nwebhook_url_file = \"x\"",
            "set only one of webhook_url_file and webhook_url_env",
        ),
        (
            "[slack.a]\nwebhook_url_file = \"empty\"",
            "webhook_url from file",
        ),
        ("this is not toml", "expected"),
    ] {
        let err = parse(text, dir.path(), &env).unwrap_err();
        assert!(err.contains(want), "{text:?}: {err}");
        assert!(!err.contains("R0UT1NG") && !err.contains("SECRET"), "{err}");
    }
    let dir2 = tempfile::tempdir().unwrap();
    std::fs::write(dir2.path().join("url"), "hooks.slack.com/x").unwrap();
    let err = parse("[slack.a]\nwebhook_url_file = \"url\"", dir2.path(), &env).unwrap_err();
    assert!(
        err.contains("webhook_url \"hooks.slack.com\" must start"),
        "{err}"
    );
}

#[test]
fn load_reads_relative_to_the_file() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("k"), "key").unwrap();
    let p = dir.path().join("destinations.toml");
    std::fs::write(&p, "[pagerduty.x]\nrouting_key_file = \"k\"\n").unwrap();
    let d = load(p.to_str().unwrap(), &env).unwrap();
    assert_eq!(d.pagerduty["x"].routing_key, "key");
    let err = load("/nonexistent/destinations.toml", &env).unwrap_err();
    assert!(
        err.starts_with("\"/nonexistent/destinations.toml\": "),
        "{err}"
    );
    std::fs::write(&p, "[webhook.x]\n").unwrap();
    let err = load(p.to_str().unwrap(), &env).unwrap_err();
    assert!(err.contains("destinations.toml\": [webhook.x]"), "{err}");
}

#[test]
fn names_and_origins() {
    for ok in ["ops", "db-oncall", "a.b_c", &"x".repeat(64)] {
        assert!(valid_name(ok), "{ok}");
    }
    for bad in ["", "o ps", "#ops", "a:b", "é", &"x".repeat(65)] {
        assert!(!valid_name(bad), "{bad}");
    }
    for (url, want) in [
        (
            "https://u:p@hooks.example.com:8443/a/b?t=1",
            "https://hooks.example.com:8443",
        ),
        ("http://h", "http://h"),
        ("https://h?x", "https://h"),
        ("host/path", "host"),
    ] {
        assert_eq!(url_origin(url), want, "{url}");
    }
}
