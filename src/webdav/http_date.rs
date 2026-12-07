//! Dependency-free parser for `DAV:getlastmodified` values.
//!
//! WebDAV servers are inconsistent about the date format they emit. This
//! module accepts the three HTTP-date variants from RFC 9110 (IMF-fixdate,
//! RFC 850 and asctime) plus ISO 8601 / RFC 3339, which together cover IIS,
//! Apache, nginx, SharePoint and common NAS implementations.

use windows::Win32::Foundation::{FILETIME, SYSTEMTIME};
use windows::Win32::Storage::FileSystem::FileTimeToLocalFileTime;
use windows::Win32::System::Time::FileTimeToSystemTime;

/// Seconds between the Windows FILETIME epoch (1601-01-01) and Unix epoch.
const FILETIME_EPOCH_OFFSET: i64 = 11_644_473_600;
const TICKS_PER_SECOND: i64 = 10_000_000;

/// Parse a WebDAV timestamp into a Windows FILETIME value: the number of
/// 100-nanosecond intervals since 1601-01-01 UTC. Returns `None` for unknown
/// or malformed input so callers can leave the field untouched.
pub(crate) fn parse_filetime(value: &str) -> Option<u64> {
    let (unix_secs, nanos) = parse_unix(value.trim())?;
    let ticks = (unix_secs + FILETIME_EPOCH_OFFSET)
        .checked_mul(TICKS_PER_SECOND)?
        .checked_add((nanos / 100) as i64)?;
    u64::try_from(ticks).ok()
}

/// Format a WebDAV timestamp as `YYYY-MM-DD HH:MM:SS` in the local time zone
/// for the Chinese UI. Other languages keep the server's original string.
/// `None` for malformed input so the caller can fall back to the raw value.
pub(crate) fn format_chinese_datetime(value: &str) -> Option<String> {
    let utc = parse_filetime(value)?;
    let utc_time = FILETIME {
        dwLowDateTime: utc as u32,
        dwHighDateTime: (utc >> 32) as u32,
    };
    let mut local_time = FILETIME::default();
    if unsafe { FileTimeToLocalFileTime(&utc_time, &mut local_time) }.is_err() {
        return None;
    }
    let mut system_time = SYSTEMTIME::default();
    if unsafe { FileTimeToSystemTime(&local_time, &mut system_time) }.is_err() {
        return None;
    }
    Some(format_system_time(&system_time))
}

/// Format a `SYSTEMTIME` as `YYYY-MM-DD HH:MM:SS`. Kept separate from the
/// Windows conversion so the layout is testable without depending on the
/// machine's time zone.
fn format_system_time(st: &SYSTEMTIME) -> String {
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}:{:02}",
        st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond
    )
}

fn parse_unix(value: &str) -> Option<(i64, u32)> {
    if value.is_empty() {
        return None;
    }
    let bytes = value.as_bytes();
    // ISO 8601 starts with a four-digit year followed by a hyphen.
    if bytes.len() >= 5 && bytes[..4].iter().all(u8::is_ascii_digit) && bytes[4] == b'-' {
        parse_iso8601(value)
    } else {
        parse_http_date(value)
    }
}

/// Parse `YYYY-MM-DD[T| ]HH:MM:SS[.fraction][Z|±HH:MM|GMT]`.
fn parse_iso8601(value: &str) -> Option<(i64, u32)> {
    let b = value.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    if b[10] != b'T' && b[10] != b't' && b[10] != b' ' {
        return None;
    }
    if b[13] != b':' || b[16] != b':' {
        return None;
    }

    let year = parse_digits(&b[0..4])? as i32;
    let month = parse_digits(&b[5..7])?;
    let day = parse_digits(&b[8..10])?;
    let hour = parse_digits(&b[11..13])?;
    let minute = parse_digits(&b[14..16])?;
    let second = parse_digits(&b[17..19])?;

    let mut pos = 19;
    let nanos = if pos < b.len() && b[pos] == b'.' {
        pos += 1;
        let start = pos;
        while pos < b.len() && b[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == start {
            return None;
        }
        fraction_nanos(&value[start..pos])?
    } else {
        0
    };

    let offset_secs = parse_zone(&value[pos..])?;
    DateParts::new(year, month, day, (hour, minute, second, nanos), offset_secs).into_unix()
}

/// Parse the HTTP-date spellings: IMF-fixdate, RFC 850 and asctime.
fn parse_http_date(value: &str) -> Option<(i64, u32)> {
    let tokens: Vec<&str> = value.split_whitespace().collect();
    match tokens.len() {
        // Sun, 06 Nov 1994 08:49:37 GMT
        6 => {
            let day = parse_digits(tokens[1].as_bytes())?;
            let month = parse_month(tokens[2])?;
            let year = parse_digits(tokens[3].as_bytes())? as i32;
            let time = parse_time(tokens[4])?;
            let offset_secs = parse_zone(tokens[5])?;
            DateParts::new(year, month, day, time, offset_secs).into_unix()
        }
        // Sun Nov  6 08:49:37 1994 (no explicit zone; treated as UTC)
        5 if !tokens[0].ends_with(',') => {
            let month = parse_month(tokens[1])?;
            let day = parse_digits(tokens[2].as_bytes())?;
            let time = parse_time(tokens[3])?;
            let year = parse_digits(tokens[4].as_bytes())? as i32;
            DateParts::new(year, month, day, time, 0).into_unix()
        }
        // Sunday, 06-Nov-94 08:49:37 GMT
        4 => {
            let parts: Vec<&str> = tokens[1].split('-').collect();
            if parts.len() != 3 {
                return None;
            }
            let day = parse_digits(parts[0].as_bytes())?;
            let month = parse_month(parts[1])?;
            let mut year = parse_digits(parts[2].as_bytes())? as i32;
            if parts[2].len() == 2 {
                year = if year >= 50 { 1900 + year } else { 2000 + year };
            }
            let time = parse_time(tokens[2])?;
            let offset_secs = parse_zone(tokens[3])?;
            DateParts::new(year, month, day, time, offset_secs).into_unix()
        }
        _ => None,
    }
}

/// Calendar fields assembled by the individual parsers.
struct DateParts {
    year: i32,
    month: u32,
    day: u32,
    hour: u32,
    minute: u32,
    second: u32,
    nanos: u32,
    offset_secs: i32,
}

impl DateParts {
    fn new(year: i32, month: u32, day: u32, time: (u32, u32, u32, u32), offset_secs: i32) -> Self {
        Self {
            year,
            month,
            day,
            hour: time.0,
            minute: time.1,
            second: time.2,
            nanos: time.3,
            offset_secs,
        }
    }

    fn into_unix(self) -> Option<(i64, u32)> {
        validate(
            self.year,
            self.month,
            self.day,
            self.hour,
            self.minute,
            self.second,
        )?;
        let days = days_from_civil(self.year, self.month, self.day);
        let secs = days
            .checked_mul(86_400)?
            .checked_add(self.hour as i64 * 3_600)?
            .checked_add(self.minute as i64 * 60)?
            .checked_add(self.second as i64)?
            .checked_sub(self.offset_secs as i64)?;
        Some((secs, self.nanos))
    }
}

/// Howard Hinnant's civil-date to days-since-1970 algorithm.
fn days_from_civil(year: i32, month: u32, day: u32) -> i64 {
    let y = if month <= 2 { year - 1 } else { year } as i64;
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if month > 2 { month - 3 } else { month + 9 } as i64;
    let doy = (153 * mp + 2) / 5 + day as i64 - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn validate(year: i32, month: u32, day: u32, hour: u32, minute: u32, second: u32) -> Option<()> {
    if !(1..=12).contains(&month) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    if day == 0 || day > days_in_month(year, month) {
        return None;
    }
    Some(())
}

fn days_in_month(year: i32, month: u32) -> u32 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if is_leap(year) => 29,
        2 => 28,
        _ => 0,
    }
}

fn is_leap(year: i32) -> bool {
    year % 4 == 0 && (year % 100 != 0 || year % 400 == 0)
}

fn parse_time(value: &str) -> Option<(u32, u32, u32, u32)> {
    let (core, fraction) = match value.find('.') {
        Some(index) => (&value[..index], Some(&value[index + 1..])),
        None => (value, None),
    };
    let b = core.as_bytes();
    if b.len() != 8 || b[2] != b':' || b[5] != b':' {
        return None;
    }
    let hour = parse_digits(&b[0..2])?;
    let minute = parse_digits(&b[3..5])?;
    let second = parse_digits(&b[6..8])?;
    let nanos = match fraction {
        Some(frac) if !frac.is_empty() && frac.bytes().all(|c| c.is_ascii_digit()) => {
            fraction_nanos(frac)?
        }
        Some(_) => return None,
        None => 0,
    };
    Some((hour, minute, second, nanos))
}

fn fraction_nanos(fraction: &str) -> Option<u32> {
    if fraction.is_empty() || !fraction.bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let digits = &fraction[..fraction.len().min(9)];
    let mut nanos = parse_digits(digits.as_bytes())?;
    for _ in digits.len()..9 {
        nanos *= 10;
    }
    Some(nanos)
}

/// Accept `Z`, `GMT`, `UTC`, `±HH:MM`, or a missing zone (treated as UTC).
fn parse_zone(value: &str) -> Option<i32> {
    let v = value.trim();
    if v.is_empty()
        || v.eq_ignore_ascii_case("Z")
        || v.eq_ignore_ascii_case("GMT")
        || v.eq_ignore_ascii_case("UTC")
    {
        return Some(0);
    }
    let b = v.as_bytes();
    if b.len() == 6 && (b[0] == b'+' || b[0] == b'-') && b[3] == b':' {
        let hours = parse_digits(&b[1..3])? as i32;
        let minutes = parse_digits(&b[4..6])? as i32;
        if hours > 23 || minutes > 59 {
            return None;
        }
        let offset = hours * 3_600 + minutes * 60;
        return Some(if b[0] == b'-' { -offset } else { offset });
    }
    None
}

fn parse_digits(bytes: &[u8]) -> Option<u32> {
    if bytes.is_empty() || !bytes.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let mut value = 0u32;
    for &byte in bytes {
        value = value.checked_mul(10)?.checked_add((byte - b'0') as u32)?;
    }
    Some(value)
}

fn parse_month(value: &str) -> Option<u32> {
    const MONTHS: [&str; 12] = [
        "jan", "feb", "mar", "apr", "may", "jun", "jul", "aug", "sep", "oct", "nov", "dec",
    ];
    let v = value.trim_end_matches(',');
    MONTHS
        .iter()
        .position(|month| v.eq_ignore_ascii_case(month))
        .map(|index| index as u32 + 1)
}

#[cfg(test)]
mod tests {
    use super::{format_chinese_datetime, parse_filetime};

    /// Unix timestamp of `Sun, 06 Nov 1994 08:49:37 GMT` from RFC 9110.
    const RFC_SAMPLE_UNIX: i64 = 784_111_777;
    const EPOCH_OFFSET: i64 = 11_644_473_600;

    fn expected(unix: i64) -> u64 {
        ((unix + EPOCH_OFFSET) * 10_000_000) as u64
    }

    #[test]
    fn parses_imf_fixdate() {
        assert_eq!(
            parse_filetime("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(expected(RFC_SAMPLE_UNIX))
        );
    }

    #[test]
    fn parses_asctime_and_rfc850() {
        let expected_value = Some(expected(RFC_SAMPLE_UNIX));
        assert_eq!(parse_filetime("Sun Nov  6 08:49:37 1994"), expected_value);
        assert_eq!(
            parse_filetime("Sunday, 06-Nov-94 08:49:37 GMT"),
            expected_value
        );
    }

    #[test]
    fn parses_iso8601_variants() {
        let expected_value = Some(expected(RFC_SAMPLE_UNIX));
        assert_eq!(parse_filetime("1994-11-06T08:49:37Z"), expected_value);
        assert_eq!(parse_filetime("1994-11-06t08:49:37z"), expected_value);
        assert_eq!(parse_filetime("1994-11-06 08:49:37 GMT"), expected_value);
        // Local time 16:49:37+08:00 is the same instant.
        assert_eq!(parse_filetime("1994-11-06T16:49:37+08:00"), expected_value);
        assert_eq!(
            parse_filetime("1994-11-06T08:49:37.500Z"),
            Some(expected(RFC_SAMPLE_UNIX) + 5_000_000)
        );
    }

    #[test]
    fn handles_leap_years_and_centuries() {
        assert_eq!(
            parse_filetime("Sun, 29 Feb 2000 00:00:00 GMT"),
            Some(expected(951_782_400))
        );
        assert_eq!(
            parse_filetime("Thu, 01 Jan 1970 00:00:00 GMT"),
            Some(expected(0))
        );
    }

    #[test]
    fn formats_chinese_datetime_from_webdav_date() {
        use windows::Win32::Foundation::SYSTEMTIME;

        // The layout is independent of the machine's time zone.
        let st = SYSTEMTIME {
            wYear: 2026,
            wMonth: 12,
            wDay: 7,
            wHour: 14,
            wMinute: 5,
            wSecond: 9,
            ..Default::default()
        };
        assert_eq!(super::format_system_time(&st), "2026-12-07 14:05:09");

        // Both RFC 9110 and ISO 8601 inputs convert to a well-formed local
        // timestamp. The exact hour depends on the host time zone.
        for value in ["Sun, 06 Nov 1994 08:49:37 GMT", "1994-11-06T08:49:37+08:00"] {
            let formatted = format_chinese_datetime(value).expect("valid date");
            assert_eq!(formatted.len(), 19, "input: {value:?}");
            assert_eq!(&formatted[4..5], "-");
            assert_eq!(&formatted[7..8], "-");
            assert_eq!(&formatted[10..11], " ");
            assert_eq!(&formatted[13..14], ":");
            assert_eq!(&formatted[16..17], ":");
        }
    }

    #[test]
    fn chinese_datetime_rejects_malformed_values() {
        for value in ["", "not a date", "1994-02-30T08:49:37Z"] {
            assert_eq!(format_chinese_datetime(value), None, "input: {value:?}");
        }
    }

    #[test]
    fn rejects_malformed_values() {
        for value in [
            "",
            "   ",
            "not a date",
            "1994-13-06T08:49:37Z",
            "1994-02-30T08:49:37Z",
            "Sun, 06 Nov 1994 25:49:37 GMT",
            "Sun, 06 Nov 1994 08:49:37 XYZ",
            "1994-11-06T08:49:37.+Z",
        ] {
            assert_eq!(parse_filetime(value), None, "input: {value:?}");
        }
    }
}
