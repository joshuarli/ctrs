//! Values the client parses as Go and the Docker CLI parse them, with
//! their error text: `time.ParseDuration` and `time.Parse`, `strconv`
//! integers, `go-units` sizes, the CLI's `ParseCPUs`, and moby's
//! `timestamp.GetTimestamp`.

use super::template::go_quote;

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
    let fail = |what: &str| format!("strconv.ParseInt: parsing {}: {what}", go_quote(text));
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
    let fail = |what: &str| format!("strconv.ParseUint: parsing {}: {what}", go_quote(text));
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
    let size = parse_float(num)?;
    if size < 0.0 {
        return Err(format!("invalid size: '{text}'"));
    }
    if suffix.is_empty() {
        return Ok(size as i64);
    }
    if suffix.len() > 3 {
        return Err(format!("invalid suffix: '{suffix}'"));
    }
    let sfx = suffix.to_lowercase();
    let bad = || Err(format!("invalid suffix: '{sfx}'"));
    let multiplier: f64 = match sfx.as_bytes()[0] {
        b'b' if sfx.len() == 1 => return Ok(size as i64),
        b'k' => 1024.0,
        b'm' => 1024f64.powi(2),
        b'g' => 1024f64.powi(3),
        b't' => 1024f64.powi(4),
        b'p' => 1024f64.powi(5),
        _ => return bad(),
    };
    if (sfx.len() == 2 && &sfx[1..] != "b") || (sfx.len() == 3 && &sfx[1..] != "ib") {
        return bad();
    }
    Ok((size * multiplier) as i64)
}

/// Go's `strconv.ParseFloat(text, 64)` for the decimal and exponent forms,
/// with its error text.
fn parse_float(text: &str) -> Result<f64, String> {
    let fail = |what: &str| format!("strconv.ParseFloat: parsing {}: {what}", go_quote(text));
    let value: f64 = if text.is_empty() || text.contains(char::is_whitespace) { None } else { text.parse().ok() }.ok_or_else(|| fail("invalid syntax"))?;
    if value.is_infinite() && !text.to_ascii_lowercase().contains("inf") {
        return Err(fail("value out of range"));
    }
    Ok(value)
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

/// `opts.ParseCPUs`: a rational number of CPUs as `big.Rat` reads one (a
/// fraction, or a decimal with an optional exponent), in billionths.
pub fn nano_cpus(text: &str) -> Result<i64, String> {
    let fail = || format!("failed to parse {text} as a rational number");
    let too_precise = || "value is too precise".to_owned();
    if let Some((n, d)) = text.split_once('/') {
        let (num, den): (i128, i128) = (n.parse().map_err(|_| fail())?, d.parse().map_err(|_| fail())?);
        if den == 0 {
            return Err(fail());
        }
        let scaled = num.checked_mul(1_000_000_000).ok_or_else(fail)?;
        return if scaled % den == 0 { Ok((scaled / den) as i64) } else { Err(too_precise()) };
    }
    let (negative, body) = match text.strip_prefix('-') {
        Some(b) => (true, b),
        None => (false, text.strip_prefix('+').unwrap_or(text)),
    };
    let (mantissa, exponent) = match body.split_once(['e', 'E']) {
        Some((m, e)) => (m, e.parse::<i32>().map_err(|_| fail())?),
        None => (body, 0),
    };
    let (int, frac) = mantissa.split_once('.').unwrap_or((mantissa, ""));
    if (int.is_empty() && frac.is_empty()) || !int.bytes().all(|b| b.is_ascii_digit()) || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return Err(fail());
    }
    let frac = frac.trim_end_matches('0');
    let digits: i128 = format!("0{}{frac}", int.trim_start_matches('0')).parse().map_err(|_| fail())?;
    let shift = 9 + i64::from(exponent) - frac.len() as i64;
    let nanos = if shift >= 0 {
        u32::try_from(shift).ok().and_then(|s| 10i128.checked_pow(s)).and_then(|p| digits.checked_mul(p)).ok_or_else(fail)?
    } else {
        let p = u32::try_from(-shift).ok().and_then(|s| 10i128.checked_pow(s));
        match p {
            Some(p) if digits % p == 0 => digits / p,
            _ if digits == 0 => 0,
            _ => return Err(too_precise()),
        }
    };
    Ok((if negative { -nanos } else { nanos }) as i64)
}

pub fn check_nano_cpus(text: &str) -> Result<(), String> {
    nano_cpus(text).map(|_| ())
}

/// moby's `timestamp.GetTimestamp`: a Go duration before `now_nanos`, an
/// RFC 3339 date or time (at `local_offset` seconds east of UTC when it
/// names no zone, as Docker uses the zone of the reference time), or Unix
/// seconds passed through, as the `seconds.nanoseconds` the API takes.
pub fn get_timestamp(value: &str, now_nanos: i128, local_offset: i64) -> Result<String, String> {
    if value != "0"
        && let Ok(nanos) = parse_duration(value)
    {
        return Ok((now_nanos - i128::from(nanos)).div_euclid(1_000_000_000).to_string());
    }
    let in_location = !value.contains(['z', 'Z', '+']) && value.matches('-').count() != 3;
    let layout: &[&str] = if value.contains('.') {
        if in_location { &["2006", "-", "01", "-", "02", "T", "15", ":", "04", ":", "05", ".999999999"] } else { &["2006", "-", "01", "-", "02", "T", "15", ":", "04", ":", "05", ".999999999", "Z07:00"] }
    } else if value.contains('T') {
        let mut colons = value.matches(':').count();
        if !in_location && !value.contains(['z', 'Z']) && colons > 0 {
            colons -= 1;
        }
        match (in_location, colons) {
            (true, 0) => &["2006", "-", "01", "-", "02", "T", "15"],
            (true, 1) => &["2006", "-", "01", "-", "02", "T", "15", ":", "04"],
            (true, _) => &["2006", "-", "01", "-", "02", "T", "15", ":", "04", ":", "05"],
            (false, 0) => &["2006", "-", "01", "-", "02", "T", "15", "Z07:00"],
            (false, 1) => &["2006", "-", "01", "-", "02", "T", "15", ":", "04", "Z07:00"],
            (false, _) => &["2006", "-", "01", "-", "02", "T", "15", ":", "04", ":", "05", "Z07:00"],
        }
    } else if in_location {
        &["2006", "-", "01", "-", "02"]
    } else {
        &["2006", "-", "01", "-", "02", "Z07:00"]
    };
    let offset = if in_location { local_offset } else { 0 };
    match go_parse(value, layout, offset) {
        Ok((secs, nanos)) => Ok(format!("{secs}.{nanos:09}")),
        Err(e) => {
            if value.contains('-') {
                return Err(e);
            }
            let (s, n) = value.split_once('.').unwrap_or((value, "0"));
            if s.parse::<i64>().is_err() || n.parse::<i64>().is_err() {
                return Err(format!("failed to parse value as time or duration: {}", go_quote(value)));
            }
            Ok(value.to_owned())
        }
    }
}

/// RFC 3339 with nanoseconds, as `time.RFC3339Nano` parses it.
pub const RFC3339_NANO: &[&str] = &["2006", "-", "01", "-", "02", "T", "15", ":", "04", ":", "05", ".999999999", "Z07:00"];

/// Go's `time.Parse` over a layout split into its elements, with Go's
/// errors: `(seconds, nanoseconds)`, `offset` seconds east of UTC unless
/// the value names a zone.
pub fn go_parse(value: &str, layout: &[&str], offset: i64) -> Result<(i64, i64), String> {
    let joined = layout.concat();
    let cannot = |rest: &str, element: &str| format!("parsing time {} as {}: cannot parse {} as {}", go_quote(value), go_quote(&joined), go_quote(rest), go_quote(element));
    let range = |what: &str| format!("parsing time {}: {what} out of range", go_quote(value));
    let digits = |rest: &str, fixed: bool| -> Option<(i64, usize)> {
        let b = rest.as_bytes();
        if b.is_empty() || !b[0].is_ascii_digit() {
            return None;
        }
        if b.len() < 2 || !b[1].is_ascii_digit() {
            return if fixed { None } else { Some((i64::from(b[0] - b'0'), 1)) };
        }
        Some((i64::from(b[0] - b'0') * 10 + i64::from(b[1] - b'0'), 2))
    };
    let (mut year, mut month, mut day, mut hour, mut minute, mut second, mut nanos) = (0i64, 1i64, 1i64, 0i64, 0i64, 0i64, 0i64);
    let mut zone = offset;
    let mut rest = value;
    for (i, element) in layout.iter().enumerate() {
        match *element {
            "2006" => {
                if rest.len() < 4 || !rest.as_bytes()[..4].iter().all(u8::is_ascii_digit) {
                    return Err(cannot(rest, element));
                }
                year = rest[..4].parse().unwrap_or(0);
                rest = &rest[4..];
            }
            "01" | "02" | "15" | "04" | "05" => {
                let Some((n, used)) = digits(rest, *element != "15") else { return Err(cannot(rest, element)) };
                rest = &rest[used..];
                match *element {
                    "01" if !(1..=12).contains(&n) => return Err(range("month")),
                    "01" => month = n,
                    "02" => day = n,
                    "15" if n > 23 => return Err(range("hour")),
                    "15" => hour = n,
                    "04" if n > 59 => return Err(range("minute")),
                    "04" => minute = n,
                    _ if n > 59 => return Err(range("second")),
                    _ => second = n,
                }
                let fraction_next = layout.get(i + 1) == Some(&".999999999");
                if *element == "05" && !fraction_next && rest.len() >= 2 && matches!(rest.as_bytes()[0], b'.' | b',') && rest.as_bytes()[1].is_ascii_digit() {
                    let end = 1 + rest[1..].bytes().take_while(u8::is_ascii_digit).count();
                    nanos = fraction(&rest[1..end]);
                    rest = &rest[end..];
                }
            }
            ".999999999" => {
                if rest.len() >= 2 && matches!(rest.as_bytes()[0], b'.' | b',') && rest.as_bytes()[1].is_ascii_digit() {
                    let end = 1 + rest[1..].bytes().take_while(u8::is_ascii_digit).count();
                    nanos = fraction(&rest[1..end]);
                    rest = &rest[end..];
                }
            }
            "Z07:00" => {
                if let Some(after) = rest.strip_prefix('Z') {
                    zone = 0;
                    rest = after;
                } else {
                    let b = rest.as_bytes();
                    let ok = b.len() >= 6 && matches!(b[0], b'+' | b'-') && b[3] == b':' && [1, 2, 4, 5].iter().all(|&j| b[j].is_ascii_digit());
                    if !ok {
                        return Err(cannot(rest, element));
                    }
                    let (h, m) = (rest[1..3].parse::<i64>().unwrap_or(0), rest[4..6].parse::<i64>().unwrap_or(0));
                    zone = if b[0] == b'-' { -(h * 3600 + m * 60) } else { h * 3600 + m * 60 };
                    rest = &rest[6..];
                }
            }
            literal => match rest.strip_prefix(literal) {
                Some(after) => rest = after,
                None => return Err(cannot(rest, literal)),
            },
        }
    }
    if !rest.is_empty() {
        return Err(format!("parsing time {}: extra text: {}", go_quote(value), go_quote(rest)));
    }
    if day < 1 || day > days_in_month(year, month) {
        return Err(range("day"));
    }
    let days = days_from_civil(year, month, day);
    Ok((days * 86400 + hour * 3600 + minute * 60 + second - zone, nanos))
}

/// Up to nine digits of a fraction of a second, in nanoseconds.
fn fraction(digits: &str) -> i64 {
    let kept: String = digits.chars().take(9).collect();
    kept.parse::<i64>().unwrap_or(0) * 10i64.pow(9 - kept.len() as u32)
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
pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// The local zone's offset from UTC at `now_unix`, in seconds east.
pub fn local_offset(now_unix: i64) -> i64 {
    let t: libc::time_t = now_unix as libc::time_t;
    // SAFETY: tm is a plain C struct; all zeroes is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    // SAFETY: localtime_r reads one time_t and writes one tm, both live here.
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return 0;
    }
    tm.tm_gmtoff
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
        assert_eq!(ram_in_bytes("1.5g"), Ok(1_610_612_736));
        assert_eq!(ram_in_bytes("10"), Ok(10));
        assert_eq!(ram_in_bytes("10 KiB"), Ok(10240));
        assert_eq!(ram_in_bytes("10Kb"), Ok(10240));
        assert_eq!(ram_in_bytes("1e3k"), Ok(1_024_000));
        assert_eq!(ram_in_bytes("10X"), Err("invalid suffix: 'x'".to_owned()), "a short suffix is reported lowercased");
        assert_eq!(ram_in_bytes("10XXXX"), Err("invalid suffix: 'XXXX'".to_owned()), "a long one as given");
        assert_eq!(ram_in_bytes("m"), Err("invalid size: 'm'".to_owned()));
        assert_eq!(ram_in_bytes("1..2"), Err("strconv.ParseFloat: parsing \"1..2\": invalid syntax".to_owned()));
        assert_eq!(ram_in_bytes("1e400"), Err("strconv.ParseFloat: parsing \"1e400\": value out of range".to_owned()));
        assert_eq!(nano_cpus("1.5"), Ok(1_500_000_000));
        assert_eq!(nano_cpus("1/2"), Ok(500_000_000));
        assert_eq!(nano_cpus("1e-1"), Ok(100_000_000));
        assert_eq!(nano_cpus("0.5000000000000000000000000000000000"), Ok(500_000_000));
        assert_eq!(nano_cpus("-1.5"), Ok(-1_500_000_000));
        assert_eq!(nano_cpus("0.0000000001"), Err("value is too precise".to_owned()));
        assert_eq!(nano_cpus("1e-10"), Err("value is too precise".to_owned()));
        assert_eq!(nano_cpus("x"), Err("failed to parse x as a rational number".to_owned()));
        assert_eq!(parse_int("0x10", 64), Ok(16));
        assert_eq!(parse_uint("0x10", 16), Ok(16));
        assert_eq!(parse_uint("70000", 16), Err("strconv.ParseUint: parsing \"70000\": value out of range".to_owned()));
    }

    #[test]
    fn timestamps_follow_get_timestamp() {
        let now = 1_800_000_000 * 1_000_000_000;
        assert_eq!(get_timestamp("10m", 1_000_000_500_000_000, 0), Ok("999400".to_owned()));
        assert_eq!(get_timestamp("1h30m", now, 0), Ok("1799994600".to_owned()));
        assert_eq!(get_timestamp("2013-01-02T13:23:37Z", 0, 0), Ok("1357133017.000000000".to_owned()));
        assert_eq!(get_timestamp("2013-01-02T13:23:37.5+01:00", 0, 0), Ok("1357129417.500000000".to_owned()));
        assert_eq!(get_timestamp("2013-01-02", 0, 3600), Ok("1357081200.000000000".to_owned()));
        assert_eq!(get_timestamp("1357133017.25", 0, 0), Ok("1357133017.25".to_owned()));
        assert_eq!(get_timestamp("1795927317", now, 0), Ok("1795927317".to_owned()));
        assert_eq!(get_timestamp("0", 0, 0), Ok("0".to_owned()));
        assert_eq!(get_timestamp("nope", 0, 0), Err("failed to parse value as time or duration: \"nope\"".to_owned()));
        assert_eq!(get_timestamp("c4-bogus", now, 0), Err("parsing time \"c4-bogus\" as \"2006-01-02\": cannot parse \"c4-bogus\" as \"2006\"".to_owned()));
        assert_eq!(get_timestamp("2026-13-45", now, 0), Err("parsing time \"2026-13-45\": month out of range".to_owned()));
        assert_eq!(get_timestamp("2026-02-30", now, 0), Err("parsing time \"2026-02-30\": day out of range".to_owned()));
    }
}
