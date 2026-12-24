//! Drift test: the keys the parser accepts silently (KNOWN_ANNOTATION_KEYS) must be exactly
//! the keys something actually consumes: the agent (`tick_scheduler::parse_options`), the
//! assertions (`tick_assert`, expect.*) or the control plane (alert=, late=, ping=,
//! timeout=). Each consumer is exercised, not just listed. Port of Go's
//! internal/crontab/annotations_test.go.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use jiff::Timestamp;
use tick_api::{JobSpec, Run};
use tick_controlplane::{CronNextFire, Engine, EngineConfig, MemStore, Router, Store};
use tick_crontab::{
    ASSERT_KEY_ALIASES, ASSERT_KEYS, KNOWN_ANNOTATION_KEYS, Severity, is_known_annotation_key,
    parse_str,
};

/// A valid value for every known key. Adding a key to KNOWN_ANNOTATION_KEYS without a sample
/// (and a consumer) fails `annotation_keys_have_consumers`.
const SAMPLES: &[(&str, &str)] = &[
    ("name", "nightly-db"),
    ("retries", "3"),
    ("backoff", "30s"),
    ("timeout", "2h"),
    ("lock", "false"),
    ("mail", "failure"),
    ("catchup", "true"),
    ("alert", "slack:#ops"),
    ("late", "15m"),
    ("ping", "p-123"),
    ("expect.exit", "0,1"),
    ("expect.file", "/backups/db-*.sql.gz"),
    ("expect.newer", "25h"),
    ("expect.minsize", "1MB"),
    ("expect.stdout~", "OK"),
    ("expect.stdout", "OK"),
    ("expect.stdout~=", "OK"),
];

fn sample(k: &str) -> Option<&'static str> {
    SAMPLES.iter().find(|(s, _)| *s == k).map(|(_, v)| *v)
}

fn ann(k: &str, v: &str) -> BTreeMap<String, String> {
    BTreeMap::from([(k.to_string(), v.to_string())])
}

/// The agent consumes the key: parse_options accepts it without a warning and it changes the
/// options.
fn agent_consumes(k: &str, v: &str) -> bool {
    let (def, _) = tick_scheduler::parse_options(&BTreeMap::new());
    let (o, warns) = tick_scheduler::parse_options(&ann(k, v));
    if !k.starts_with(tick_assert::PREFIX) {
        assert!(warns.is_empty(), "parse_options({k}={v}) warns {warns:?}");
    }
    o != def
}

fn canonical(k: &str) -> String {
    tick_assert::extract(&ann(k, "x"))
        .into_keys()
        .next()
        .unwrap_or_else(|| k.to_string())
}

/// tick-assert validates the key and evaluates it.
fn assert_consumes(k: &str, v: &str) -> bool {
    let mut a = ann(k, v);
    if tick_assert::extract(&a).is_empty() {
        return false;
    }
    if k == tick_assert::KEY_NEWER || k == tick_assert::KEY_MIN_SIZE {
        a.insert(tick_assert::KEY_FILE.into(), "/nonexistent-*".into());
    }
    if tick_assert::validate(&a)
        .iter()
        .any(|w| w.contains("unknown assertion"))
    {
        return false;
    }
    let run: Run = serde_json::from_str(r#"{"status":"succeeded"}"#).unwrap();
    let c = canonical(k);
    tick_assert::evaluate(&a, &run, Timestamp::now())
        .iter()
        .any(|r| r.key == c)
}

/// The key changes a control-plane decision: grace, the too_long threshold, alert routes or
/// the heartbeat token lookup.
fn control_plane_consumes(k: &str, v: &str) -> bool {
    let store = Arc::new(MemStore::new(None));
    let eng = Engine::new(EngineConfig::new(
        store.clone(),
        Arc::new(CronNextFire::default()),
    ));
    let plain = JobSpec {
        id: "j".into(),
        host: "h".into(),
        schedule: "0 * * * *".into(),
        ..JobSpec::default()
    };
    let mut with = plain.clone();
    with.annotations = ann(k, v);

    if eng.grace(&with) != eng.grace(&plain) {
        return true;
    }
    if eng.long_run_threshold(&plain).unwrap() != eng.long_run_threshold(&with).unwrap() {
        return true;
    }
    let r = Router {
        default: "webhook".into(),
        ..Router::default()
    };
    if r.routes(&plain) != r.routes(&with) {
        return true;
    }
    store
        .upsert_jobs_diff("h", &[with], Timestamp::now())
        .unwrap();
    store.job_by_ping_token(v).unwrap().is_some()
}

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
fn annotation_keys_have_consumers() {
    for k in KNOWN_ANNOTATION_KEYS {
        let Some(v) = sample(k) else {
            panic!(
                "known key {k:?} has no sample value in this test; add one and make sure something consumes it"
            );
        };
        let (agent, assert, cp) = (
            agent_consumes(k, v),
            assert_consumes(k, v),
            control_plane_consumes(k, v),
        );
        assert!(
            agent || assert || cp,
            "known key {k:?} is accepted silently but nothing consumes it"
        );
        assert!(
            !parser_warns_unknown(k, v),
            "parser warns about known key {k:?}"
        );
    }
    for (k, _) in SAMPLES {
        assert!(
            is_known_annotation_key(k),
            "sample key {k:?} is not in KNOWN_ANNOTATION_KEYS"
        );
    }
}

#[test]
fn consumed_keys_are_known() {
    let mut consumed: BTreeSet<&str> = BTreeSet::new();
    consumed.extend(tick_api::annotations::AGENT);
    consumed.extend(tick_api::annotations::CONTROL_PLANE);
    consumed.extend(tick_assert::keys());
    consumed.extend(tick_assert::KEY_ALIASES.iter().map(|(alias, _)| *alias));
    let known: BTreeSet<&str> = KNOWN_ANNOTATION_KEYS.iter().copied().collect();
    assert_eq!(
        known, consumed,
        "KNOWN_ANNOTATION_KEYS drifted from the consumers' key lists"
    );
    // Each agent key really is read by parse_options, each control-plane key by the control
    // plane, each assertion key by evaluate.
    for k in tick_api::annotations::AGENT {
        assert!(
            agent_consumes(k, sample(k).unwrap()),
            "annotations::AGENT has {k:?} but parse_options ignores it"
        );
    }
    for k in tick_api::annotations::CONTROL_PLANE {
        assert!(
            control_plane_consumes(k, sample(k).unwrap()),
            "annotations::CONTROL_PLANE has {k:?} but the control plane ignores it"
        );
    }
    for k in tick_assert::keys() {
        assert!(
            assert_consumes(k, sample(k).unwrap()),
            "tick_assert::keys has {k:?} but evaluate ignores it"
        );
    }
}

/// tick-crontab's copy of the assertion keys (it does not depend on tick-assert) matches
/// tick-assert's, in evaluation order.
#[test]
fn assertion_keys_match_tick_assert() {
    assert_eq!(ASSERT_KEYS, tick_assert::keys().as_slice());
    assert_eq!(ASSERT_KEY_ALIASES, tick_assert::KEY_ALIASES);
}

/// Keys nothing consumes must be warned about by both the parser and parse_options, and must
/// not change any control-plane decision. (These were once listed as known but did nothing.)
#[test]
fn unconsumed_keys_warn() {
    for k in [
        "Name",
        "disabled",
        "expect.maxsize",
        "expect.stderr~",
        "expect.stdout!~",
        "grace",
        "jitter",
        "retry",
        "tags",
    ] {
        let v = "5m";
        assert!(
            parser_warns_unknown(k, v),
            "parser accepts unconsumed key {k:?} silently"
        );
        assert!(
            !tick_scheduler::parse_options(&ann(k, v)).1.is_empty(),
            "parse_options accepts unconsumed key {k:?} silently"
        );
        assert!(
            !control_plane_consumes(k, v),
            "control plane reacts to {k:?}, which is not a known key"
        );
    }
}
