//! Values the container commands parse as Go and the Docker CLI parse them:
//! `time.ParseDuration`, `go-units` sizes, `strconv` integers, the CLI's
//! `NanoCPUs`, and moby's `timestamp.GetTimestamp`.

/// Go's `time.ParseDuration`, in nanoseconds.
pub fn parse_duration(text: &str) -> Result<i64, String> {
    let invalid = || format!("time: invalid duration \"{text}\"");
    let mut s = text;
    let negative = s.starts_with('-');
    if let Some(rest) = s.strip_prefix('-').or_else(|| s.strip_prefix('+')) {
        s = rest;
    }
    if s == "0" {
        return Ok(0);
    }
    if s.is_empty() {
        return Err(invalid());
    }
    let mut total: u128 = 0;
    while !s.is_empty() {
        let digits = s.bytes().take_while(u8::is_ascii_digit).count();
        let whole: u128 = if digits == 0 { 0 } else { s[..digits].parse().map_err(|_| invalid())? };
        s = &s[digits..];
        let mut frac = 0u128;
        let mut scale = 1u128;
        let mut frac_digits = 0;
        if let Some(rest) = s.strip_prefix('.') {
            frac_digits = rest.bytes().take_while(u8::is_ascii_digit).count();
            for b in rest[..frac_digits].bytes().take(18) {
                frac = frac * 10 + u128::from(b - b'0');
                scale *= 10;
            }
            s = &rest[frac_digits..];
        }
        if digits == 0 && frac_digits == 0 {
            return Err(invalid());
        }
        let unit_len = s.bytes().take_while(|b| *b != b'.' && !b.is_ascii_digit()).count();
        if unit_len == 0 {
            return Err(format!("time: missing unit in duration \"{text}\""));
        }
        let unit = &s[..unit_len];
        s = &s[unit_len..];
        let per: u128 = match unit {
            "ns" => 1,
            "us" | "\u{b5}s" | "\u{3bc}s" => 1_000,
            "ms" => 1_000_000,
            "s" => 1_000_000_000,
            "m" => 60_000_000_000,
            "h" => 3_600_000_000_000,
            _ => return Err(format!("time: unknown unit \"{unit}\" in duration \"{text}\"")),
        };
        total += whole * per + frac * per / scale;
        if total > i64::MAX as u128 + u128::from(negative) {
            return Err(invalid());
        }
    }
    let value = total as i128;
    Ok(if negative { -value } else { value } as i64)
}

/// `pflag`'s duration flag check.
pub fn check_duration(text: &str) -> Result<(), String> {
    parse_duration(text).map(|_| ())
}

/// Go's `time.Duration.String`.
pub fn duration_string(nanos: i64) -> String {
    if nanos == 0 {
        return "0s".to_owned();
    }
    let negative = nanos < 0;
    let mut u = nanos.unsigned_abs();
    let sign = if negative { "-" } else { "" };
    if u < 1_000_000_000 {
        let (unit, div) = if u < 1_000 {
            return format!("{sign}{u}ns");
        } else if u < 1_000_000 {
            ("\u{b5}s", 1_000)
        } else {
            ("ms", 1_000_000)
        };
        return format!("{sign}{}{unit}", trim_fraction(u, div));
    }
    let mut out = String::new();
    let hours = u / 3_600_000_000_000;
    u -= hours * 3_600_000_000_000;
    let minutes = u / 60_000_000_000;
    u -= minutes * 60_000_000_000;
    if hours > 0 {
        out.push_str(&format!("{hours}h"));
    }
    if hours > 0 || minutes > 0 {
        out.push_str(&format!("{minutes}m"));
    }
    out.push_str(&format!("{}s", trim_fraction(u, 1_000_000_000)));
    format!("{sign}{out}")
}

fn trim_fraction(value: u64, div: u64) -> String {
    let whole = value / div;
    let frac = value % div;
    if frac == 0 {
        return whole.to_string();
    }
    let width = div.ilog10() as usize;
    let digits = format!("{frac:0width$}");
    format!("{whole}.{}", digits.trim_end_matches('0'))
}

/// Go's `strconv.ParseInt(text, 0, bits)`, with its error text.
pub fn parse_int(text: &str, bits: u32) -> Result<i64, String> {
    let fail = |what: &str| format!("strconv.ParseInt: parsing \"{text}\": {what}");
    let (negative, digits) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (radix, digits) = radix_of(digits);
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    if cleaned.is_empty() || !cleaned.chars().all(|c| c.is_digit(radix)) {
        return Err(fail("invalid syntax"));
    }
    let magnitude = u128::from_str_radix(&cleaned, radix).map_err(|_| fail("value out of range"))?;
    let value = if negative { -(magnitude as i128) } else { magnitude as i128 };
    let (min, max) = (-(1i128 << (bits - 1)), (1i128 << (bits - 1)) - 1);
    if value < min || value > max {
        return Err(fail("value out of range"));
    }
    Ok(value as i64)
}

/// Go's `strconv.ParseUint(text, 0, bits)`, with its error text.
pub fn parse_uint(text: &str, bits: u32) -> Result<u64, String> {
    let fail = |what: &str| format!("strconv.ParseUint: parsing \"{text}\": {what}");
    let (radix, digits) = radix_of(text);
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    if cleaned.is_empty() || !cleaned.chars().all(|c| c.is_digit(radix)) {
        return Err(fail("invalid syntax"));
    }
    let value = u128::from_str_radix(&cleaned, radix).map_err(|_| fail("value out of range"))?;
    if value >= 1u128 << bits {
        return Err(fail("value out of range"));
    }
    Ok(value as u64)
}

fn radix_of(digits: &str) -> (u32, &str) {
    if let Some(d) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
        (16, d)
    } else if let Some(d) = digits.strip_prefix("0b").or_else(|| digits.strip_prefix("0B")) {
        (2, d)
    } else if let Some(d) = digits.strip_prefix("0o").or_else(|| digits.strip_prefix("0O")) {
        (8, d)
    } else if digits.len() > 1 && digits.starts_with('0') {
        (8, &digits[1..])
    } else {
        (10, digits)
    }
}

pub fn check_int(text: &str) -> Result<(), String> {
    parse_int(text, 64).map(|_| ())
}

pub fn check_uint16(text: &str) -> Result<(), String> {
    parse_uint(text, 16).map(|_| ())
}

pub fn check_uint64(text: &str) -> Result<(), String> {
    parse_uint(text, 64).map(|_| ())
}

/// `go-units` `RAMInBytes`: binary multiples, an optional `b`/`ib` suffix.
pub fn ram_in_bytes(text: &str) -> Result<i64, String> {
    let Some(sep) = text.rfind(|c: char| c.is_ascii_digit() || c == '.' || c == ' ') else {
        return Err(format!("invalid size: '{text}'"));
    };
    let (num, suffix) = if text.as_bytes()[sep] == b' ' { (&text[..sep], &text[sep + 1..]) } else { (&text[..=sep], &text[sep + 1..]) };
    let size: f64 = parse_go_float(num).ok_or_else(|| format!("strconv.ParseFloat: parsing \"{num}\": invalid syntax"))?;
    if size < 0.0 {
        return Err(format!("invalid size: '{text}'"));
    }
    if suffix.is_empty() {
        return Ok(size as i64);
    }
    if suffix.len() > 3 {
        return Err(format!("invalid suffix: '{suffix}'"));
    }
    let lower = suffix.to_ascii_lowercase();
    let mut chars = lower.chars();
    let unit = chars.next().unwrap_or(' ');
    let multiplier: f64 = match unit {
        'k' => 1024.0,
        'm' => 1024.0 * 1024.0,
        'g' => 1024.0 * 1024.0 * 1024.0,
        't' => 1024f64.powi(4),
        'p' => 1024f64.powi(5),
        'b' if lower.len() == 1 => 1.0,
        _ => return Err(format!("invalid suffix: '{suffix}'")),
    };
    let rest: String = chars.collect();
    if unit != 'b' && !(rest.is_empty() || rest == "b" || rest == "ib") {
        return Err(format!("invalid suffix: '{suffix}'"));
    }
    Ok((size * multiplier) as i64)
}

fn parse_go_float(text: &str) -> Option<f64> {
    if text.is_empty() || text.contains(char::is_whitespace) {
        return None;
    }
    text.parse().ok()
}

/// The `MemBytes` flag check.
pub fn check_bytes(text: &str) -> Result<(), String> {
    ram_in_bytes(text).map(|_| ())
}

/// `opts.MemSwapBytes`: `-1` is unlimited, otherwise a size.
pub fn memory_swap(text: &str) -> Result<i64, String> {
    if text == "-1" {
        return Ok(-1);
    }
    ram_in_bytes(text)
}

pub fn check_memory_swap(text: &str) -> Result<(), String> {
    memory_swap(text).map(|_| ())
}

/// `opts.NanoCPUs`: a rational number of CPUs, in billionths.
pub fn nano_cpus(text: &str) -> Result<i64, String> {
    let fail = || format!("failed to parse {text} as a rational number");
    let (num, den): (i128, i128) = if let Some((n, d)) = text.split_once('/') {
        (n.parse().map_err(|_| fail())?, d.parse().map_err(|_| fail())?)
    } else {
        let (neg, body) = match text.strip_prefix('-') {
            Some(b) => (true, b),
            None => (false, text.strip_prefix('+').unwrap_or(text)),
        };
        let (int, frac) = body.split_once('.').unwrap_or((body, ""));
        if (int.is_empty() && frac.is_empty()) || !int.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) || frac.len() > 30 {
            return Err(fail());
        }
        let digits = format!("{int}{frac}");
        let n: i128 = digits.parse().map_err(|_| fail())?;
        (if neg { -n } else { n }, 10i128.pow(frac.len() as u32))
    };
    if den == 0 {
        return Err(fail());
    }
    let scaled = num * 1_000_000_000;
    if scaled % den != 0 {
        return Err("value is too precise".to_owned());
    }
    Ok((scaled / den) as i64)
}

pub fn check_nano_cpus(text: &str) -> Result<(), String> {
    nano_cpus(text).map(|_| ())
}

/// moby's `timestamp.GetTimestamp`: a Go duration before `now`, an RFC 3339
/// date or time (in the local zone when it names none), or Unix seconds
/// with an optional fraction, as the `seconds.nanoseconds` the API takes.
pub fn get_timestamp(value: &str, now_nanos: i128, local_offset: i32) -> Result<String, String> {
    if value != "0"
        && let Ok(d) = parse_duration(value)
    {
        return Ok((now_nanos - i128::from(d)).div_euclid(1_000_000_000).to_string());
    }
    let in_location = !value.contains(['z', 'Z', '+']) && value.matches('-').count() != 3;
    match parse_rfc3339ish(value, in_location, local_offset) {
        Some((secs, nanos)) => Ok(format!("{secs}.{nanos:09}")),
        None => {
            if value.contains('-') {
                return Err(format!("parsing time \"{value}\": cannot parse as a date or time"));
            }
            let (s, n) = value.split_once('.').map_or((value, None), |(s, n)| (s, Some(n)));
            if s.parse::<i64>().is_err() || n.is_some_and(|n| n.parse::<i64>().is_err()) {
                return Err(format!("failed to parse value as time or duration: \"{value}\""));
            }
            Ok(value.to_owned())
        }
    }
}

/// The layouts `GetTimestamp` tries: a date, then `T` with hours, minutes
/// and seconds, an optional fraction, and a zone unless `in_location`.
fn parse_rfc3339ish(value: &str, in_location: bool, local_offset: i32) -> Option<(i64, u32)> {
    let num = |s: &str, len: usize| -> Option<i64> { (s.len() == len && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten() };
    let date = value.get(..10)?;
    let year = num(date.get(..4)?, 4)?;
    if date.as_bytes()[4] != b'-' || date.as_bytes()[7] != b'-' {
        return None;
    }
    let month = num(&date[5..7], 2)?;
    let day = num(&date[8..10], 2)?;
    let mut rest = &value[10..];
    let (mut hour, mut minute, mut second, mut nanos) = (0, 0, 0, 0u32);
    if let Some(time) = rest.strip_prefix('T') {
        let end = time.find(['Z', 'z', '+', '-']).unwrap_or(time.len());
        let (clock, zone) = time.split_at(end);
        let (clock, frac) = clock.split_once('.').map_or((clock, None), |(c, f)| (c, Some(f)));
        let parts: Vec<&str> = clock.split(':').collect();
        hour = num(parts.first()?, 2)?;
        if let Some(m) = parts.get(1) {
            minute = num(m, 2)?;
        }
        if let Some(s) = parts.get(2) {
            second = num(s, 2)?;
        }
        if parts.len() > 3 || (frac.is_some() && parts.len() != 3) {
            return None;
        }
        if let Some(f) = frac {
            if f.is_empty() || f.len() > 9 || !f.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            nanos = format!("{f:0<9}").parse().ok()?;
        }
        rest = zone;
    }
    let offset = if in_location {
        if !rest.is_empty() {
            return None;
        }
        i64::from(local_offset)
    } else if rest == "Z" || rest == "z" {
        0
    } else {
        let sign = match rest.as_bytes().first()? {
            b'+' => 1,
            b'-' => -1,
            _ => return None,
        };
        let (h, m) = rest[1..].split_once(':')?;
        sign * (num(h, 2)? * 3600 + num(m, 2)? * 60)
    };
    if !(1..=12).contains(&month) || day < 1 || day > days_in_month(year, month) || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    let days = days_from_civil(year, month, day);
    Some((days * 86_400 + hour * 3600 + minute * 60 + second - offset, nanos))
}

fn days_in_month(year: i64, month: i64) -> i64 {
    match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ if (year % 4 == 0 && year % 100 != 0) || year % 400 == 0 => 29,
        _ => 28,
    }
}

/// Days since 1970-01-01 of a proleptic Gregorian date.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The local zone's offset from UTC now, in seconds east.
pub fn local_offset(now_unix: i64) -> i32 {
    let t: libc::time_t = now_unix as libc::time_t;
    // SAFETY: tm is a plain C struct; all zeroes is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r reads one time_t and writes one tm, both live here.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return 0;
    }
    tm.tm_gmtoff as i32
}

pub fn now_nanos() -> i128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos() as i128)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations_parse_and_print_as_go() {
        assert_eq!(parse_duration("1h30m"), Ok(5_400_000_000_000));
        assert_eq!(parse_duration("1.5s"), Ok(1_500_000_000));
        assert_eq!(parse_duration("-2ms"), Ok(-2_000_000));
        assert_eq!(parse_duration("0"), Ok(0));
        assert_eq!(parse_duration("5"), Err("time: missing unit in duration \"5\"".to_owned()));
        assert_eq!(parse_duration("3d"), Err("time: unknown unit \"d\" in duration \"3d\"".to_owned()));
        assert_eq!(parse_duration("abc"), Err("time: invalid duration \"abc\"".to_owned()));
        assert_eq!(duration_string(90_000_000_000), "1m30s");
        assert_eq!(duration_string(1_500_000), "1.5ms");
        assert_eq!(duration_string(3_600_000_000_000), "1h0m0s");
    }

    #[test]
    fn sizes_cpus_and_ints_parse_as_the_docker_cli_does() {
        assert_eq!(ram_in_bytes("512m"), Ok(512 << 20));
        assert_eq!(ram_in_bytes("1.5GiB"), Ok(1_610_612_736));
        assert_eq!(ram_in_bytes("10"), Ok(10));
        assert_eq!(ram_in_bytes("10x"), Err("invalid suffix: 'x'".to_owned()));
        assert_eq!(ram_in_bytes("m"), Err("invalid size: 'm'".to_owned()));
        assert_eq!(nano_cpus("1.5"), Ok(1_500_000_000));
        assert_eq!(nano_cpus("0.0000000001"), Err("value is too precise".to_owned()));
        assert_eq!(nano_cpus("x"), Err("failed to parse x as a rational number".to_owned()));
        assert_eq!(parse_int("0x10", 64), Ok(16));
        assert_eq!(parse_uint("70000", 16), Err("strconv.ParseUint: parsing \"70000\": value out of range".to_owned()));
    }

    #[test]
    fn timestamps_follow_get_timestamp() {
        assert_eq!(get_timestamp("10m", 1_000_000_500_000_000, 0), Ok("999400".to_owned()));
        assert_eq!(get_timestamp("2013-01-02T13:23:37Z", 0, 0), Ok("1357133017.000000000".to_owned()));
        assert_eq!(get_timestamp("2013-01-02T13:23:37.5+01:00", 0, 0), Ok("1357129417.500000000".to_owned()));
        assert_eq!(get_timestamp("2013-01-02", 0, 3600), Ok("1357081200.000000000".to_owned()));
        assert_eq!(get_timestamp("1357133017.25", 0, 0), Ok("1357133017.25".to_owned()));
        assert_eq!(get_timestamp("0", 0, 0), Ok("0".to_owned()));
        assert_eq!(get_timestamp("nope", 0, 0), Err("failed to parse value as time or duration: \"nope\"".to_owned()));
    }
}
