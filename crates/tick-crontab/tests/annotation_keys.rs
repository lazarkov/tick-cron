//! Drift test: the keys the parser accepts silently (KNOWN_ANNOTATION_KEYS) must be exactly
//! the keys something consumes: the agent and the control plane (tick_api::annotations)
//! and the assertions (expect.* keys and aliases, as listed in Go's internal/assert while
//! the Go code is still in the tree).

mod common;

use std::collections::BTreeSet;

use regex::Regex;
use tick_crontab::{ASSERT_KEY_ALIASES, ASSERT_KEYS, KNOWN_ANNOTATION_KEYS, Severity, parse_str};

fn parser_warns_unknown(k: &str, v: &str) -> bool {
    let f = parse_str(
        &format!("# tick: {k}={v}\n* * * * * true\n"),
        "x",
        tick_crontab::Kind::User,
    );
    f.diagnostics
        .iter()
        .any(|d| d.severity == Severity::Warning && d.message.contains("unknown key"))
}

#[test]
fn known_keys_are_exactly_the_consumed_keys() {
    let mut consumed: BTreeSet<&str> = BTreeSet::new();
    consumed.extend(tick_api::annotations::AGENT);
    consumed.extend(tick_api::annotations::CONTROL_PLANE);
    consumed.extend(ASSERT_KEYS);
    consumed.extend(ASSERT_KEY_ALIASES.iter().map(|(alias, _)| *alias));
    let known: BTreeSet<&str> = KNOWN_ANNOTATION_KEYS.iter().copied().collect();
    assert_eq!(
        known, consumed,
        "KNOWN_ANNOTATION_KEYS drifted from tick_api::annotations + assertion keys"
    );
    for (_, canonical) in ASSERT_KEY_ALIASES {
        assert!(
            ASSERT_KEYS.contains(canonical),
            "alias target {canonical} is not an assertion key"
        );
    }
    for k in KNOWN_ANNOTATION_KEYS {
        assert!(
            !parser_warns_unknown(k, "x"),
            "parser warns about known key {k:?}"
        );
    }
}

/// Keys nothing consumes must be warned about (these were once listed as known but did
/// nothing).
#[test]
fn unconsumed_keys_warn() {
    for k in [
        "grace",
        "jitter",
        "disabled",
        "tags",
        "expect.maxsize",
        "expect.stderr~",
        "expect.stdout!~",
        "retry",
        "Name",
    ] {
        assert!(
            parser_warns_unknown(k, "5m"),
            "parser accepts unconsumed key {k:?} silently"
        );
    }
}

/// The assertion keys match Go's internal/assert/assert.go (skipped once the Go code is
/// removed).
#[test]
fn assertion_keys_match_go() {
    let path = common::repo_root().join("internal/assert/assert.go");
    let Ok(src) = std::fs::read_to_string(&path) else {
        eprintln!("skipped: {} not found", path.display());
        return;
    };
    let key_re = Regex::new(r#"(?m)^\s*Key\w+\s*=\s*"(expect\.[^"]*)""#).unwrap();
    let go_keys: BTreeSet<&str> = key_re
        .captures_iter(&src)
        .map(|c| c.get(1).unwrap().as_str())
        .collect();
    let ours: BTreeSet<&str> = ASSERT_KEYS.iter().copied().collect();
    assert_eq!(ours, go_keys, "ASSERT_KEYS differ from {}", path.display());
    let order_re = Regex::new(r"var order = \[\]string\{([^}]*)\}").unwrap();
    let order = order_re
        .captures(&src)
        .expect("order list")
        .get(1)
        .unwrap()
        .as_str()
        .to_string();
    let names: Vec<&str> = order.split(',').map(str::trim).collect();
    let by_name: Vec<String> = names
        .iter()
        .map(|n| {
            Regex::new(&format!(r#"{n}\s*=\s*"([^"]*)""#))
                .unwrap()
                .captures(&src)
                .unwrap()[1]
                .to_string()
        })
        .collect();
    assert_eq!(
        by_name, ASSERT_KEYS,
        "ASSERT_KEYS are not in Go's evaluation order"
    );
    let alias_line = src
        .lines()
        .find(|l| l.contains("var KeyAliases"))
        .expect("KeyAliases");
    let alias_re = Regex::new(r#""(expect\.[^"]*)":\s*(\w+)"#).unwrap();
    let go_aliases: BTreeSet<(String, String)> = alias_re
        .captures_iter(alias_line)
        .map(|c| {
            let target = Regex::new(&format!(r#"{}\s*=\s*"([^"]*)""#, &c[2]))
                .unwrap()
                .captures(&src)
                .unwrap()[1]
                .to_string();
            (c[1].to_string(), target)
        })
        .collect();
    let ours: BTreeSet<(String, String)> = ASSERT_KEY_ALIASES
        .iter()
        .map(|(a, t)| (a.to_string(), t.to_string()))
        .collect();
    assert_eq!(
        ours, go_aliases,
        "ASSERT_KEY_ALIASES differ from Go's KeyAliases"
    );
}
