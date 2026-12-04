use std::fmt;
use std::path::Path;
use std::sync::OnceLock;

use jiff::tz::{Offset, TimeZone};

/// Why [`load_location`] rejected a time zone name. The messages match Go's
/// `time.LoadLocation`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocationError {
    /// No such zone in the time zone database.
    Unknown(String),
    /// The name contains ".." or starts with "/" or "\".
    InvalidName,
}

impl fmt::Display for LocationError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LocationError::Unknown(name) => write!(f, "unknown time zone {name}"),
            LocationError::InvalidName => f.write_str("time: invalid location name"),
        }
    }
}

impl std::error::Error for LocationError {}

/// Loads a time zone by IANA name with the semantics of Go's `time.LoadLocation`: "" and
/// "UTC" are UTC, "Local" is [`local`], and other names are looked up in the
/// system time zone database. Unlike jiff's own lookup, names are case-sensitive (as on
/// Linux, where zone names are file names).
pub fn load_location(name: &str) -> Result<TimeZone, LocationError> {
    match name {
        "" | "UTC" => return Ok(TimeZone::UTC),
        "Local" => return Ok(local()),
        _ => {}
    }
    if name.contains("..") || name.starts_with('/') || name.starts_with('\\') {
        return Err(LocationError::InvalidName);
    }
    match TimeZone::get(name) {
        Ok(tz) if tz.iana_name() == Some(name) => Ok(tz),
        _ => Err(LocationError::Unknown(name.to_string())),
    }
}

/// The local time zone, built like Go's `time.Local`: from $TZ (a zone name, optionally
/// with a leading ":", or an absolute path) or, when TZ is unset, /etc/localtime; UTC
/// when that fails. It is named "Local", so it differs from the same zone loaded by name:
/// as in Go, only schedules in this zone are described without a zone suffix (pass
/// `local()`, not `TimeZone::system()`, for "the local zone").
pub fn local() -> TimeZone {
    static LOCAL: OnceLock<TimeZone> = OnceLock::new();
    LOCAL.get_or_init(init_local).clone()
}

const ZONE_SOURCES: [&str; 4] = [
    "/usr/share/zoneinfo/",
    "/usr/share/lib/zoneinfo/",
    "/usr/lib/locale/TZ/",
    "/etc/zoneinfo/",
];

fn init_local() -> TimeZone {
    let load = |path: &Path| {
        std::fs::read(path)
            .ok()
            .and_then(|data| TimeZone::tzif("Local", &data).ok())
    };
    let found = match std::env::var("TZ") {
        Err(_) => load(Path::new("/etc/localtime")),
        Ok(tz) => {
            let tz = tz.strip_prefix(':').unwrap_or(&tz);
            if tz.starts_with('/') {
                load(Path::new(tz))
            } else if !tz.is_empty() && tz != "UTC" && !tz.contains("..") {
                ZONE_SOURCES
                    .iter()
                    .find_map(|dir| load(&Path::new(dir).join(tz)))
            } else {
                None
            }
        }
    };
    // A fixed zero offset, so that it is not equal to TimeZone::UTC ("--tz UTC").
    found.unwrap_or_else(|| TimeZone::fixed(Offset::UTC))
}

/// Returns the name Go's `Location.String` would print for a zone: its IANA name, or
/// its offset for unnamed fixed-offset zones.
pub(crate) fn location_name(tz: &TimeZone) -> String {
    if let Some(name) = tz.iana_name() {
        return name.to_string();
    }
    let off = tz.to_offset(jiff::Timestamp::UNIX_EPOCH).seconds();
    let sign = if off < 0 { '-' } else { '+' };
    let off = off.abs();
    format!("{sign}{:02}:{:02}", off / 3600, off / 60 % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn load_location_like_go() {
        assert_eq!(load_location("").unwrap(), TimeZone::UTC);
        assert_eq!(load_location("UTC").unwrap(), TimeZone::UTC);
        assert_eq!(load_location("Local").unwrap(), local());
        assert_ne!(local(), TimeZone::UTC);
        assert_eq!(local().iana_name(), Some("Local"));
        assert_eq!(
            local().to_offset(jiff::Timestamp::UNIX_EPOCH),
            TimeZone::system().to_offset(jiff::Timestamp::UNIX_EPOCH)
        );
        assert_eq!(
            load_location("Europe/Berlin").unwrap().iana_name(),
            Some("Europe/Berlin")
        );
        assert_eq!(
            load_location("europe/berlin"),
            Err(LocationError::Unknown("europe/berlin".into()))
        );
        assert_eq!(
            load_location("Mars/Olympus").unwrap_err().to_string(),
            "unknown time zone Mars/Olympus"
        );
        for bad in ["../etc/passwd", "/etc/localtime", "\\x", "a..b"] {
            assert_eq!(
                load_location(bad).unwrap_err().to_string(),
                "time: invalid location name"
            );
        }
    }

    #[test]
    fn names() {
        assert_eq!(location_name(&TimeZone::UTC), "UTC");
        assert_eq!(
            location_name(&load_location("Asia/Tokyo").unwrap()),
            "Asia/Tokyo"
        );
        let fixed = TimeZone::fixed(jiff::tz::offset(-5));
        assert_eq!(location_name(&fixed), "-05:00");
        let fixed = TimeZone::fixed(jiff::tz::Offset::from_seconds(5 * 3600 + 1800).unwrap());
        assert_eq!(location_name(&fixed), "+05:30");
    }
}
