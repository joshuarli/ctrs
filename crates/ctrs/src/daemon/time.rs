//! RFC 3339 timestamps, the way the Docker API writes them, without a date library.

use std::time::{SystemTime, UNIX_EPOCH};

/// `2026-10-24T09:41:07.123456789Z`
pub fn rfc3339(t: SystemTime) -> String {
    let d = t.duration_since(UNIX_EPOCH).unwrap_or_default();
    let secs = d.as_secs() as i64;
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let (y, m, day) = civil_from_days(days);
    format!(
        "{y:04}-{m:02}-{day:02}T{:02}:{:02}:{:02}.{:09}Z",
        rem / 3600,
        rem % 3600 / 60,
        rem % 60,
        d.subsec_nanos()
    )
}

/// Docker's zero time, for containers that have not started or finished.
pub const ZERO: &str = "0001-01-01T00:00:00Z";

pub fn unix(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// Parses the date and time of an RFC 3339 string to Unix seconds, ignoring
/// fractions; offsets other than `Z` are applied. Returns 0 if unparseable.
pub fn parse_unix(s: &str) -> i64 {
    let n = |r: std::ops::Range<usize>| s.get(r).and_then(|v| v.parse::<i64>().ok());
    let (Some(y), Some(mo), Some(d), Some(h), Some(mi), Some(se)) = (n(0..4), n(5..7), n(8..10), n(11..13), n(14..16), n(17..19))
    else {
        return 0;
    };
    let mut t = days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + se;
    if let Some(i) = s[19..].find(['+', '-']).map(|i| i + 19)
        && let (Some(oh), Some(om)) = (n(i + 1..i + 3), n(i + 4..i + 6)) {
            let off = oh * 3600 + om * 60;
            t -= if &s[i..i + 1] == "+" { off } else { -off };
        }
    t
}

/// A point in time as Docker's filters and log options carry it: Unix
/// seconds, and nanoseconds within the second.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Timestamp {
    pub secs: i64,
    pub nanos: u32,
}

impl Timestamp {
    pub fn of(t: SystemTime) -> Timestamp {
        match t.duration_since(UNIX_EPOCH) {
            Ok(d) => Timestamp { secs: d.as_secs() as i64, nanos: d.subsec_nanos() },
            Err(e) => {
                let d = e.duration();
                let carry = i64::from(d.subsec_nanos() > 0);
                Timestamp { secs: -(d.as_secs() as i64) - carry, nanos: (1_000_000_000 - d.subsec_nanos()) % 1_000_000_000 }
            }
        }
    }

    pub fn from_unix_nanos(ns: u64) -> Timestamp {
        Timestamp { secs: (ns / 1_000_000_000) as i64, nanos: (ns % 1_000_000_000) as u32 }
    }

    /// How long after `earlier` this is, nothing when it is not after it.
    pub fn saturating_since(self, earlier: Timestamp) -> std::time::Duration {
        let nanos = (i128::from(self.secs) - i128::from(earlier.secs)) * 1_000_000_000 + i128::from(self.nanos) - i128::from(earlier.nanos);
        std::time::Duration::from_nanos(u64::try_from(nanos.max(0)).unwrap_or(u64::MAX))
    }

    /// Nanoseconds since the epoch; None before it.
    pub fn unix_nanos(self) -> Option<u64> {
        u64::try_from(self.secs).ok()?.checked_mul(1_000_000_000)?.checked_add(u64::from(self.nanos))
    }
}

/// `seconds[.fraction]`, as Docker's `timetypes.ParseTimestamps` reads a
/// `since` or `until` value, with its error.
pub fn unix_timestamp(value: &str) -> Result<Timestamp, String> {
    let (s, frac) = value.split_once('.').map_or((value, None), |(s, f)| (s, Some(f)));
    let secs = go_int(s).map_err(|why| format!("invalid seconds {s:?}: {why}"))?;
    let Some(frac) = frac else { return Ok(Timestamp { secs, nanos: 0 }) };
    if let Some((i, c)) = frac.char_indices().find(|(_, c)| !c.is_ascii_digit()) {
        return Err(format!("invalid nanoseconds: invalid character '{c}' at position {i}"));
    }
    let digits: String = frac.chars().take(9).collect();
    let nanos = if digits.is_empty() { 0 } else { digits.parse::<u32>().map_err(|_| "invalid nanoseconds: value out of range".to_owned())? * 10u32.pow(9 - digits.len() as u32) };
    Ok(Timestamp { secs, nanos })
}

/// Go's `strconv.ParseInt(s, 10, 64)`, with its error words.
fn go_int(s: &str) -> Result<i64, &'static str> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err("invalid syntax");
    }
    s.strip_prefix('+').unwrap_or(s).parse::<i64>().map_err(|_| "value out of range")
}

/// Docker's reading of a filter time (`timetypes.GetTimestamp`): a Go
/// duration back from `now`, an RFC 3339 date or time, or Unix seconds. A
/// date or time that names no zone is in the daemon's zone at `now`.
pub fn docker_time(value: &str, now: SystemTime) -> Result<Timestamp, String> {
    if value != "0"
        && let Ok(d) = go_parse_duration(value)
    {
        let at = Timestamp::of(now);
        let nanos = i128::from(at.secs) * 1_000_000_000 + i128::from(at.nanos) - i128::from(d);
        return Ok(Timestamp { secs: nanos.div_euclid(1_000_000_000) as i64, nanos: 0 });
    }
    let zoned = value.contains(['z', 'Z', '+']) || value.matches('-').count() == 3;
    match calendar_time(value, zoned) {
        Some((local, offset)) => {
            let offset = match offset {
                Some(o) => o,
                None => local_offset(now),
            };
            Ok(Timestamp { secs: local.secs - offset, nanos: local.nanos })
        }
        None if value.contains('-') => Err(format!("parsing time {value:?}: not an RFC 3339 date or time")),
        None => unix_timestamp(value).map_err(|e| format!("failed to parse value as time or duration: {e}")),
    }
}

/// `2006-01-02`, then optionally `T15`, `:04`, `:05`, `.999999999`, and,
/// when `zoned`, `Z` or `±07:00`: the date and time as if it were UTC, and
/// the offset it names. None when it does not read as one.
fn calendar_time(s: &str, zoned: bool) -> Option<(Timestamp, Option<i64>)> {
    let num = |t: &str, len: usize| (t.len() == len && t.bytes().all(|b| b.is_ascii_digit())).then(|| t.parse::<i64>().ok()).flatten();
    let date = s.get(..10)?;
    let rest = &s[10..];
    let (y, m, d) = (num(date.get(0..4)?, 4)?, num(date.get(5..7)?, 2)?, num(date.get(8..10)?, 2)?);
    if date.as_bytes()[4] != b'-' || date.as_bytes()[7] != b'-' || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let (clock, offset) = if zoned {
        if let Some(c) = rest.strip_suffix(['Z', 'z']) {
            (c, Some(0))
        } else {
            let i = rest.rfind(['+', '-'])?;
            let (c, z) = rest.split_at(i);
            let (oh, om) = z[1..].split_once(':')?;
            let off = num(oh, 2)? * 3600 + num(om, 2)? * 60;
            (c, Some(if z.starts_with('-') { -off } else { off }))
        }
    } else {
        (rest, None)
    };
    let (mut h, mut mi, mut se, mut nanos) = (0, 0, 0, 0);
    if let Some(t) = clock.strip_prefix('T') {
        let (hms, frac) = t.split_once('.').map_or((t, None), |(a, b)| (a, Some(b)));
        let mut parts = hms.split(':');
        h = num(parts.next()?, 2)?;
        if let Some(p) = parts.next() {
            mi = num(p, 2)?;
        }
        if let Some(p) = parts.next() {
            se = num(p, 2)?;
        }
        if parts.next().is_some() || h > 23 || mi > 59 || se > 59 {
            return None;
        }
        if let Some(f) = frac {
            if f.is_empty() || f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()) || hms.matches(':').count() != 2 {
                return None;
            }
            nanos = f.parse::<u32>().ok()? * 10u32.pow(9 - f.len() as u32);
        }
    } else if !clock.is_empty() {
        return None;
    }
    Some((Timestamp { secs: days_from_civil(y, m, d) * 86_400 + h * 3600 + mi * 60 + se, nanos }, offset))
}

/// The daemon's offset from UTC, in seconds, at `t`.
fn local_offset(t: SystemTime) -> i64 {
    let secs = unix(t) as _;
    // SAFETY: localtime_r writes only the `tm` it is given.
    unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        if libc::localtime_r(&secs, &mut tm).is_null() { 0 } else { tm.tm_gmtoff as i64 }
    }
}

/// Go's `time.ParseDuration`, in nanoseconds, with its errors: `90s`,
/// `1h30m`, `-1.5h`, `300ms`.
pub(super) fn go_parse_duration(s: &str) -> Result<i64, String> {
    const LIMIT: u64 = 1 << 63;
    let invalid = || format!("time: invalid duration {}", go_time_quote(s));
    let (negative, mut rest) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    if rest == "0" {
        return Ok(0);
    }
    if rest.is_empty() {
        return Err(invalid());
    }
    let mut total: u64 = 0;
    while !rest.is_empty() {
        if !rest.starts_with(|c: char| c == '.' || c.is_ascii_digit()) {
            return Err(invalid());
        }
        let int_end = rest.find(|c: char| !c.is_ascii_digit()).unwrap_or(rest.len());
        let mut v: u64 = 0;
        for c in rest[..int_end].bytes() {
            if v > LIMIT / 10 {
                return Err(invalid());
            }
            v = v * 10 + u64::from(c - b'0');
            if v > LIMIT {
                return Err(invalid());
            }
        }
        rest = &rest[int_end..];
        let (mut fraction, mut scale, mut fraction_digits) = (0u64, 1f64, 0);
        if let Some(after) = rest.strip_prefix('.') {
            fraction_digits = after.find(|c: char| !c.is_ascii_digit()).unwrap_or(after.len());
            let mut overflow = false;
            for c in after[..fraction_digits].bytes() {
                if overflow || fraction > (LIMIT - 1) / 10 {
                    overflow = true;
                    continue;
                }
                let next = fraction * 10 + u64::from(c - b'0');
                if next > LIMIT {
                    overflow = true;
                    continue;
                }
                fraction = next;
                scale *= 10.0;
            }
            rest = &after[fraction_digits..];
        }
        if int_end == 0 && fraction_digits == 0 {
            return Err(invalid());
        }
        let unit_end = rest.find(|c: char| c == '.' || c.is_ascii_digit()).unwrap_or(rest.len());
        if unit_end == 0 {
            return Err(format!("time: missing unit in duration {}", go_time_quote(s)));
        }
        let (unit, next) = rest.split_at(unit_end);
        rest = next;
        let unit: u64 = match unit {
            "ns" => 1,
            "us" | "\u{b5}s" | "\u{3bc}s" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => return Err(format!("time: unknown unit {} in duration {}", go_time_quote(unit), go_time_quote(s))),
        };
        if v > LIMIT / unit {
            return Err(invalid());
        }
        v *= unit;
        if fraction > 0 {
            v += (fraction as f64 * (unit as f64 / scale)) as u64;
            if v > LIMIT {
                return Err(invalid());
            }
        }
        total = total.checked_add(v).filter(|t| *t <= LIMIT).ok_or_else(invalid)?;
    }
    if negative {
        return Ok((total as i64).wrapping_neg());
    }
    i64::try_from(total).map_err(|_| invalid())
}

/// How Go's time package quotes text in its errors: bytes that are not
/// printable ASCII as `\xNN`, `"` and `\` escaped.
fn go_time_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        if !c.is_ascii() || (c as u32) < 0x20 {
            let mut buf = [0u8; 4];
            for b in c.encode_utf8(&mut buf).bytes() {
                out.push_str(&format!("\\x{b:02x}"));
            }
        } else {
            if c == '"' || c == '\\' {
                out.push('\\');
            }
            out.push(c);
        }
    }
    out.push('"');
    out
}

// Howard Hinnant's civil date algorithms.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (yoe + era * 400 + i64::from(m <= 2), m, d)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y.rem_euclid(400);
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn durations_read_and_fail_as_go_reads_them() {
        assert_eq!(go_parse_duration("1m30s"), Ok(90_000_000_000));
        assert_eq!(go_parse_duration("-1.5h"), Ok(-5_400_000_000_000));
        assert_eq!(go_parse_duration("+.5s"), Ok(500_000_000));
        assert_eq!(go_parse_duration("1\u{b5}s"), Ok(1_000));
        assert_eq!(go_parse_duration("0"), Ok(0));
        assert_eq!(go_parse_duration("-0"), Ok(0));
        assert_eq!(go_parse_duration("2562047h47m16.854775807s"), Ok(i64::MAX));
        assert_eq!(go_parse_duration("-2562047h47m16.854775808s"), Ok(i64::MIN));
        assert_eq!(go_parse_duration("2562047h47m16.854775808s"), Err("time: invalid duration \"2562047h47m16.854775808s\"".into()));
        assert_eq!(go_parse_duration("500"), Err("time: missing unit in duration \"500\"".into()));
        assert_eq!(go_parse_duration("5x"), Err("time: unknown unit \"x\" in duration \"5x\"".into()));
        assert_eq!(go_parse_duration("bogus"), Err("time: invalid duration \"bogus\"".into()));
        assert_eq!(go_parse_duration(""), Err("time: invalid duration \"\"".into()));
        assert_eq!(go_parse_duration(".s"), Err("time: invalid duration \".s\"".into()));
        assert_eq!(go_parse_duration("1\u{e9}"), Err("time: unknown unit \"\\xc3\\xa9\" in duration \"1\\xc3\\xa9\"".into()));
    }

    #[test]
    fn round_trips() {
        let t = UNIX_EPOCH + Duration::from_secs(1_792_800_000);
        let s = rfc3339(t);
        assert_eq!(parse_unix(&s), 1_792_800_000);
        assert_eq!(parse_unix("1970-01-01T00:00:00Z"), 0);
        assert_eq!(parse_unix("2024-02-29T12:00:00+01:00"), 1_709_204_400);
    }

    #[test]
    fn unix_timestamps_read_as_docker_reads_them() {
        let t = |s, n| Ok(Timestamp { secs: s, nanos: n });
        assert_eq!(unix_timestamp("1764383204.590299627"), t(1_764_383_204, 590_299_627));
        assert_eq!(unix_timestamp("12.5"), t(12, 500_000_000));
        assert_eq!(unix_timestamp("12."), t(12, 0));
        assert_eq!(unix_timestamp("-5"), t(-5, 0));
        assert_eq!(unix_timestamp("1.1234567890"), t(1, 123_456_789));
        assert_eq!(unix_timestamp("1e5").unwrap_err(), "invalid seconds \"1e5\": invalid syntax");
        assert_eq!(unix_timestamp(" 5").unwrap_err(), "invalid seconds \" 5\": invalid syntax");
        assert_eq!(unix_timestamp("99999999999999999999").unwrap_err(), "invalid seconds \"99999999999999999999\": value out of range");
        assert_eq!(unix_timestamp("1.5x").unwrap_err(), "invalid nanoseconds: invalid character 'x' at position 1");
        assert_eq!(unix_timestamp("1.-5").unwrap_err(), "invalid nanoseconds: invalid character '-' at position 0");
    }

    #[test]
    fn filter_times_read_as_docker_reads_them() {
        let now = UNIX_EPOCH + Duration::new(1_000_000, 700_000_000);
        let at = |v: &str| docker_time(v, now).map(|t| (t.secs, t.nanos));
        assert_eq!(at("1h"), Ok((1_000_000 - 3600, 0)));
        assert_eq!(at("1h30m"), Ok((1_000_000 - 5400, 0)));
        assert_eq!(at("1.5s"), Ok((999_999, 0)));
        assert_eq!(at("-10s"), Ok((1_000_010, 0)));
        assert_eq!(at("300ms"), Ok((1_000_000, 0)));
        assert_eq!(at("0"), Ok((0, 0)));
        assert_eq!(at("1700000000.25"), Ok((1_700_000_000, 250_000_000)));
        assert_eq!(at("2024-02-29T12:00:00Z"), Ok((1_709_208_000, 0)));
        assert_eq!(at("2024-02-29T12:00:00.5+01:00"), Ok((1_709_204_400, 500_000_000)));
        assert_eq!(at("2024-02-29T12Z"), Ok((1_709_208_000, 0)));
        assert_eq!(at("2024-02-29Z"), Ok((1_709_164_800, 0)));
        assert_eq!(at("2099-01-01T00:00:00Z"), Ok((4_070_908_800, 0)));
        assert_eq!(at("abc").unwrap_err(), "failed to parse value as time or duration: invalid seconds \"abc\": invalid syntax");
        assert!(at("2024-13-01").is_err());
        assert!(at("-5").is_err());
    }

    #[test]
    fn times_before_the_epoch() {
        assert_eq!(Timestamp::of(UNIX_EPOCH - Duration::from_millis(1500)), Timestamp { secs: -2, nanos: 500_000_000 });
        assert_eq!(Timestamp::of(UNIX_EPOCH - Duration::from_secs(2)), Timestamp { secs: -2, nanos: 0 });
        assert_eq!(Timestamp { secs: -1, nanos: 0 }.unix_nanos(), None);
    }
}
