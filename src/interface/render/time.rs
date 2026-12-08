//! Fixed-offset timezone parsing and deterministic RFC 3339 / human timestamp
//! formatting with zero external date-time crates.

use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Result;

/// Fixed UTC offset in minutes (east-positive, e.g. `+08:00` => `+480`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TimezoneOffset {
    minutes: i32,
}

impl TimezoneOffset {
    pub(crate) const UTC: Self = Self { minutes: 0 };

    /// Parses `utc`, `local`, `Z`, or a fixed offset like `+08:00` / `-05:00` /
    /// `+0800`.
    pub(crate) fn parse(spec: &str) -> Result<Self> {
        let trimmed = spec.trim();
        if trimmed.eq_ignore_ascii_case("utc") || trimmed.eq_ignore_ascii_case("z") {
            return Ok(Self::UTC);
        }
        if trimmed.eq_ignore_ascii_case("local") {
            return Ok(detect_local_offset());
        }
        parse_fixed_offset(trimmed).ok_or_else(|| {
            anyhow::anyhow!(
                "invalid --timezone {spec:?}; expected `local`, `utc`, or a fixed offset like `+08:00` or `-05:00`"
            )
        })
    }

    pub(crate) fn label(self) -> String {
        if self.minutes == 0 {
            return "UTC".to_owned();
        }
        let sign = if self.minutes >= 0 { '+' } else { '-' };
        let abs = self.minutes.abs();
        format!("UTC{sign}{:02}:{:02}", abs / 60, abs % 60)
    }

    pub(crate) fn suffix(self) -> String {
        if self.minutes == 0 {
            return "Z".to_owned();
        }
        let sign = if self.minutes >= 0 { '+' } else { '-' };
        let abs = self.minutes.abs();
        format!("{sign}{:02}:{:02}", abs / 60, abs % 60)
    }

    /// Formats epoch milliseconds as `YYYY-MM-DD HH:MM:SS` in this offset.
    pub(crate) fn format_human(self, epoch_ms: i64) -> String {
        let shifted_secs = epoch_ms.div_euclid(1000) + i64::from(self.minutes) * 60;
        let (year, month, day, hour, minute, second) = split_epoch_seconds(shifted_secs);
        format!("{year:04}-{month:02}-{day:02} {hour:02}:{minute:02}:{second:02}")
    }

    /// Formats epoch milliseconds as an ISO-8601 / RFC 3339 UTC timestamp.
    pub(crate) fn format_utc_iso(epoch_ms: i64) -> String {
        let secs = epoch_ms.div_euclid(1000);
        let (year, month, day, hour, minute, second) = split_epoch_seconds(secs);
        format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}Z")
    }

    /// Formats epoch milliseconds as RFC 3339 with this offset.
    pub(crate) fn format_iso(self, epoch_ms: i64) -> String {
        let shifted_secs = epoch_ms.div_euclid(1000) + i64::from(self.minutes) * 60;
        let (year, month, day, hour, minute, second) = split_epoch_seconds(shifted_secs);
        format!(
            "{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}{}",
            self.suffix()
        )
    }
}

/// Returns the render timestamp in epoch milliseconds, respecting
/// `SOURCE_DATE_EPOCH` for deterministic builds.
pub(crate) fn current_render_timestamp_ms() -> i64 {
    if let Ok(raw) = std::env::var("SOURCE_DATE_EPOCH")
        && let Ok(secs) = raw.trim().parse::<i64>()
    {
        return secs.saturating_mul(1000);
    }
    let Ok(duration) = SystemTime::now().duration_since(UNIX_EPOCH) else {
        return 0;
    };
    i64::try_from(duration.as_millis()).unwrap_or(i64::MAX)
}

fn detect_local_offset() -> TimezoneOffset {
    // Invoke `date +%z` once at startup so we stay strictly `unsafe_code = "forbid"`
    // with zero extra timezone dependencies while honoring `TZ`.
    if let Ok(output) = Command::new("date").arg("+%z").output()
        && output.status.success()
        && let Ok(text) = std::str::from_utf8(&output.stdout)
        && let Some(offset) = parse_fixed_offset(text.trim())
    {
        return offset;
    }
    TimezoneOffset::UTC
}

fn parse_fixed_offset(text: &str) -> Option<TimezoneOffset> {
    let bytes = text.as_bytes();
    let sign = match *bytes.first()? {
        b'+' => 1_i32,
        b'-' => -1_i32,
        _ => return None,
    };
    let rest = &text[1..];
    let (hours_str, mins_str) = if let Some((h, m)) = rest.split_once(':') {
        (h, m)
    } else if rest.len() == 4 {
        rest.split_at(2)
    } else {
        return None;
    };
    if hours_str.len() != 2 || mins_str.len() != 2 {
        return None;
    }
    let hours: i32 = hours_str.parse().ok()?;
    let mins: i32 = mins_str.parse().ok()?;
    if hours > 23 || mins > 59 {
        return None;
    }
    let total = sign * (hours * 60 + mins);
    if !(-14 * 60..=14 * 60).contains(&total) {
        return None;
    }
    Some(TimezoneOffset { minutes: total })
}

/// Howard Hinnant's civil-from-days conversion (exact for all proleptic
/// Gregorian dates).
fn split_epoch_seconds(secs: i64) -> (i64, u32, u32, u32, u32, u32) {
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let hour = u32::try_from(rem / 3_600).unwrap_or(0);
    let minute = u32::try_from((rem % 3_600) / 60).unwrap_or(0);
    let second = u32::try_from(rem % 60).unwrap_or(0);

    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = u64::try_from(z - era * 146_097).unwrap_or(0);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = i64::try_from(yoe).unwrap_or(0) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + i64::from(m <= 2);
    let month = u32::try_from(m).unwrap_or(1);
    let day = u32::try_from(d).unwrap_or(1);
    (year, month, day, hour, minute, second)
}

#[cfg(test)]
mod tests {
    use super::TimezoneOffset;

    #[test]
    fn parses_fixed_offsets_and_formats_timestamps() {
        let tz = TimezoneOffset::parse("+08:00").unwrap();
        assert_eq!(tz.label(), "UTC+08:00");
        assert_eq!(tz.format_human(0), "1970-01-01 08:00:00");
        assert_eq!(TimezoneOffset::format_utc_iso(0), "1970-01-01T00:00:00Z");
        assert_eq!(
            tz.format_iso(1_765_152_000_000),
            "2025-12-08T08:00:00+08:00"
        );
        assert!(TimezoneOffset::parse("Asia/Shanghai").is_err());
    }
}
