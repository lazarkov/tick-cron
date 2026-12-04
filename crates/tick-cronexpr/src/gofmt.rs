//! Small helpers that reproduce Go standard-library formatting, so messages match the Go
//! implementation byte for byte.

/// Quotes `s` like Go's `strconv.Quote` (what `fmt`'s `%q` does for strings): printable
/// characters are kept, `"` and `\` are escaped, control characters become `\a`, `\n`,
/// `\x00` and so on, and other non-printable characters become `\uXXXX` or `\UXXXXXXXX`.
pub fn quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            ' '..='~' => out.push(c),
            '\x07' => out.push_str("\\a"),
            '\x08' => out.push_str("\\b"),
            '\x0c' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\x0b' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c == '\x7f' => out.push_str(&format!("\\x{:02x}", c as u32)),
            c if is_print(c) => out.push(c),
            c if (c as u32) < 0x10000 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push_str(&format!("\\U{:08x}", c as u32)),
        }
    }
    out.push('"');
    out
}

/// Reports whether a non-ASCII character is printable in Go's sense (`strconv.IsPrint`):
/// letters, marks, numbers, punctuation and symbols, but no spaces other than U+0020.
/// Rust's `escape_debug` uses the same definition, except that it also escapes grapheme
/// extenders (combining marks); the common combining-mark blocks are accepted here.
fn is_print(c: char) -> bool {
    let combining = matches!(c as u32, 0x300..=0x36f | 0x1ab0..=0x1aff | 0x1dc0..=0x1dff | 0x20d0..=0x20ff | 0xfe20..=0xfe2f);
    combining || c.escape_debug().eq(std::iter::once(c))
}

/// Lowercases like Go's `strings.ToLower`: one character maps to one character
/// (Rust maps U+0130 to two characters, Go to a plain 'i').
pub fn to_lower(s: &str) -> String {
    if s.is_ascii() {
        return s.to_ascii_lowercase();
    }
    s.chars()
        .map(|c| {
            let mut l = c.to_lowercase();
            match (l.next(), l.next()) {
                (Some(one), None) => one,
                _ if c == '\u{130}' => 'i',
                _ => c,
            }
        })
        .collect()
}

/// Reports whether `c` is whitespace for Go's `unicode.IsSpace` (and so for
/// `strings.Fields` and `strings.TrimSpace`). This is Unicode `White_Space`, which is
/// what Rust's `char::is_whitespace` implements.
pub fn is_space(c: char) -> bool {
    c.is_whitespace()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn quote_matches_go() {
        let cases = [
            ("abc", r#""abc""#),
            ("a\"b\\c", r#""a\"b\\c""#),
            (
                "\x07\x08\x0c\n\r\t\x0b\x00\x7f",
                r#""\a\b\f\n\r\t\v\x00\x7f""#,
            ),
            ("脚本", "\"脚本\""),
            ("\u{a0}", r#""\u00a0""#),
            ("e\u{301}", "\"e\u{301}\""),
            ("\u{301}", "\"\u{301}\""),
            ("\u{feff}", r#""\ufeff""#),
            ("\u{e0001}", r#""\U000e0001""#),
            ("\u{1f600}", "\"\u{1f600}\""),
        ];
        for (input, want) in cases {
            assert_eq!(quote(input), want, "quote({input:?})");
        }
    }

    #[test]
    fn to_lower_is_one_to_one() {
        assert_eq!(to_lower("MON"), "mon");
        assert_eq!(to_lower("FR\u{130}"), "fri");
        assert_eq!(to_lower("ÄB"), "äb");
        assert!(is_space('\u{85}') && is_space('\u{3000}') && !is_space('x'));
    }
}
