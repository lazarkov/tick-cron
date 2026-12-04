//! Port of FuzzParse (internal/crontab) as property tests: no panics, diagnostics and
//! entries are well formed, and every accepted schedule parses.

use jiff::tz::TimeZone;
use proptest::prelude::*;
use tick_crontab::{Kind, parse, parse_str};

fn check(input: &[u8], system: bool) {
    let kind = if system { Kind::System } else { Kind::User };
    let file = parse(input, "fuzz", kind);
    assert!(file.read_error.is_none());
    for d in &file.diagnostics {
        assert!(d.line >= 1 && !d.message.is_empty(), "bad diagnostic {d:?}");
    }
    for e in &file.entries {
        assert!(
            e.line >= 1 && !e.schedule.is_empty() && !e.command.is_empty(),
            "bad entry {e:?}"
        );
        assert!(
            !system || !e.user.is_empty(),
            "system entry without user: {e:?}"
        );
        if let Err(err) = e.expr(&TimeZone::UTC) {
            assert!(
                e.reboot || !e.timezone.is_empty(),
                "accepted schedule {:?} does not parse: {err}",
                e.schedule
            );
        }
    }
}

fn fixtures() -> Vec<Vec<u8>> {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../testdata/crontab");
    [
        "user.crontab",
        "system.crontab",
        "invalid.crontab",
        "no-newline.crontab",
        "seconds.crontab",
    ]
    .iter()
    .filter_map(|n| std::fs::read(dir.join(n)).ok())
    .collect()
}

#[test]
fn seeds() {
    for f in fixtures() {
        check(&f, false);
        check(&f, true);
    }
    check(b"# tick: a=\"\\\n-\n\"\n%\\", false);
    // The Go fuzz corpus entry (testdata/fuzz/FuzzParse/8b4359e18a2efee5).
    check(b"0 0 1 1 1 %00000000000000000000000000000000000000", false);
    let f = parse_str(
        "0 0 1 1 1 %00000000000000000000000000000000000000",
        "x",
        Kind::User,
    );
    assert!(f.entries.is_empty() && f.has_errors());
}

fn line() -> impl Strategy<Value = String> {
    let piece = prop::sample::select(vec![
        "*",
        "*/5",
        "0",
        "59",
        "1-5",
        "mon",
        "jan",
        "?",
        "@daily",
        "@reboot",
        "@Daily",
        "-",
        "%",
        "\\%",
        "\\",
        "root",
        "/bin/x",
        "#",
        "# tick:",
        "name=a",
        "x=\"y z\"",
        "'q'",
        "\"",
        "=",
        "CRON_TZ",
        "TZ",
        "Europe/Berlin",
        "Nope/Zone",
        "$PATH",
        "\t",
        " ",
        "\r",
        "é",
        "脚本",
        "60",
        "18-06",
        "1,,2",
    ]);
    prop::collection::vec(piece, 0..10).prop_map(|v| v.join(" "))
}

fn cases() -> u32 {
    std::env::var("PROPTEST_CASES")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(512)
}

proptest! {
    // PROPTEST_CASES overrides the case count (make fuzz-short).
    #![proptest_config(ProptestConfig { cases: cases(), ..ProptestConfig::default() })]

    #[test]
    fn structured(lines in prop::collection::vec(line(), 0..8), system: bool, newline: bool) {
        let mut s = lines.join("\n");
        if newline {
            s.push('\n');
        }
        check(s.as_bytes(), system);
    }

    #[test]
    fn arbitrary_bytes(input in prop::collection::vec(any::<u8>(), 0..200), system: bool) {
        check(&input, system);
    }

    #[test]
    fn arbitrary_text(input in "(\\PC|\n|\t|%|#|=){0,120}", system: bool) {
        check(input.as_bytes(), system);
    }
}
