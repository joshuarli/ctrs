//! Go 1.27's `time.Time` and `time.Duration`, as Docker CLI 29.10.0 holds
//! the times an engine sends: `time.Parse(time.RFC3339Nano, …)` results,
//! their `String`, `Format` and `MarshalJSON`, and the arithmetic their
//! template methods do.

/// Days from 0001-01-01 to 1970-01-01.
const DAYS_TO_1970: i64 = 719_162;
const SECONDS_TO_1970: i64 = DAYS_TO_1970 * 86_400;
const NANOS: i128 = 1_000_000_000;

/// `time.RFC3339Nano`.
pub const RFC3339_NANO: &str = "2006-01-02T15:04:05.999999999Z07:00";
/// The layout of `Time.String`.
const STRING_LAYOUT: &str = "2006-01-02 15:04:05.999999999 -0700 MST";

const MONTHS: [&str; 12] = ["January", "February", "March", "April", "May", "June", "July", "August", "September", "October", "November", "December"];
const WEEKDAYS: [&str; 7] = ["Sunday", "Monday", "Tuesday", "Wednesday", "Thursday", "Friday", "Saturday"];

/// A time's `*time.Location`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Loc {
    Utc,
    /// `time.Local`: the offset and name the local zone has at the instant.
    Local,
    /// An unnamed `time.FixedZone`, seconds east of UTC.
    Fixed(i32),
}

/// An instant and the location it is shown in.
#[derive(Clone, Copy, Debug)]
pub struct Time {
    /// Seconds since 0001-01-01 00:00:00 UTC.
    seconds: i64,
    nanos: u32,
    loc: Loc,
}

impl Default for Time {
    /// Go's zero `time.Time`: 0001-01-01 00:00:00 UTC.
    fn default() -> Time {
        Time { seconds: 0, nanos: 0, loc: Loc::Utc }
    }
}

/// `time.Month.String`.
pub fn month_name(month: u32) -> String {
    match month.checked_sub(1).and_then(|m| MONTHS.get(m as usize)) {
        Some(name) => (*name).to_owned(),
        None => format!("%!Month({month})"),
    }
}

/// `time.Weekday.String`.
pub fn weekday_name(day: u32) -> String {
    match WEEKDAYS.get(day as usize) {
        Some(name) => (*name).to_owned(),
        None => format!("%!Weekday({day})"),
    }
}

/// `time.Location.String`: `UTC`, the local zone's name, or an unnamed
/// zone's empty name.
pub fn location_name(loc: Loc) -> String {
    match loc {
        Loc::Utc => "UTC".to_owned(),
        Loc::Fixed(_) => String::new(),
        Loc::Local => match std::env::var("TZ") {
            Err(_) => "Local".to_owned(),
            Ok(tz) => {
                let tz = tz.strip_prefix(':').unwrap_or(&tz);
                match tz {
                    "" | "UTC" => "UTC".to_owned(),
                    "/etc/localtime" => "Local".to_owned(),
                    other => other.to_owned(),
                }
            }
        },
    }
}

impl Time {
    /// `time.Unix(secs, 0).In(loc)`.
    pub fn from_unix(secs: i64, loc: Loc) -> Time {
        Time { seconds: secs + SECONDS_TO_1970, nanos: 0, loc }
    }

    /// `time.Parse(time.RFC3339Nano, text)`: `Z` is UTC; an offset the local
    /// zone has at that instant is the local zone; any other is an unnamed
    /// fixed zone.
    pub fn parse_rfc3339(text: &str) -> Option<Time> {
        let b = text.as_bytes();
        let num = |from: usize, len: usize| -> Option<i64> { std::str::from_utf8(b.get(from..from + len)?).ok()?.parse().ok() };
        if b.len() < 20 || b[4] != b'-' || b[7] != b'-' || !matches!(b[10], b'T' | b't') || b[13] != b':' || b[16] != b':' {
            return None;
        }
        let (y, mo, d, h, mi, s) = (num(0, 4)?, num(5, 2)?, num(8, 2)?, num(11, 2)?, num(14, 2)?, num(17, 2)?);
        if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || s > 59 {
            return None;
        }
        let mut at = 19;
        let mut nanos = 0u32;
        if b[at] == b'.' {
            let start = at + 1;
            at = start;
            while at < b.len() && b[at].is_ascii_digit() {
                at += 1;
            }
            let digits = &text[start..at];
            if digits.is_empty() {
                return None;
            }
            let padded = format!("{:0<9}", &digits[..digits.len().min(9)]);
            nanos = padded.parse().ok()?;
        }
        let offset = match b.get(at)? {
            b'Z' | b'z' if at + 1 == b.len() => None,
            sign @ (b'+' | b'-') if at + 6 == b.len() && b[at + 3] == b':' => {
                let off = (num(at + 1, 2)? * 3600 + num(at + 4, 2)? * 60) as i32;
                Some(if *sign == b'-' { -off } else { off })
            }
            _ => return None,
        };
        let days = super::units::days_from_civil(y, mo, d) + DAYS_TO_1970;
        let wall = days * 86_400 + h * 3600 + mi * 60 + s;
        let Some(offset) = offset else { return Some(Time { seconds: wall, nanos, loc: Loc::Utc }) };
        let seconds = wall - i64::from(offset);
        let loc = if local_offset(seconds) == Some(offset) { Loc::Local } else { Loc::Fixed(offset) };
        Some(Time { seconds, nanos, loc })
    }

    pub fn is_zero(&self) -> bool {
        self.seconds == 0 && self.nanos == 0
    }

    /// The offset east of UTC and the zone name at this instant.
    fn zone(&self) -> (i32, String) {
        match self.loc {
            Loc::Utc => (0, "UTC".to_owned()),
            Loc::Fixed(offset) => (offset, String::new()),
            Loc::Local => match super::format::localtime(self.unix()) {
                Some(local) => (local.offset as i32, local.zone),
                None => (0, "UTC".to_owned()),
            },
        }
    }

    /// `Time.String`.
    pub fn display(&self) -> String {
        self.format(STRING_LAYOUT)
    }

    /// `time.RFC3339Nano`, as `MarshalJSON` and `MarshalText` write it.
    pub fn rfc3339_nano(&self) -> String {
        self.format(RFC3339_NANO)
    }

    /// Seconds since 0001-01-01 in the time's own zone, and the zone.
    fn wall(&self) -> (i64, i32, String) {
        let (offset, name) = self.zone();
        (self.seconds + i64::from(offset), offset, name)
    }

    /// The year, month and day in the time's zone.
    pub fn date(&self) -> (i64, u32, u32) {
        civil_from_days(self.wall().0.div_euclid(86_400) - DAYS_TO_1970)
    }

    /// The hour, minute and second in the time's zone.
    pub fn clock(&self) -> (u32, u32, u32) {
        let secs = self.wall().0.rem_euclid(86_400) as u32;
        (secs / 3600, secs / 60 % 60, secs % 60)
    }

    /// `Weekday`, Sunday being 0.
    pub fn weekday(&self) -> u32 {
        (self.wall().0.div_euclid(86_400) + 1).rem_euclid(7) as u32
    }

    /// `YearDay`, from 1.
    pub fn year_day(&self) -> u32 {
        let (y, _, _) = self.date();
        (self.wall().0.div_euclid(86_400) - (super::units::days_from_civil(y, 1, 1) + DAYS_TO_1970) + 1) as u32
    }

    /// Seconds since 0001-01-01 00:00:00 UTC, which Go's `Time` keeps in
    /// `ext` when it has no monotonic reading.
    pub fn seconds_since_year_one(&self) -> i64 {
        self.seconds
    }

    pub fn nanosecond(&self) -> u32 {
        self.nanos
    }

    /// Seconds since 1970-01-01 UTC.
    pub fn unix(&self) -> i64 {
        self.seconds - SECONDS_TO_1970
    }

    /// `UnixNano`, `UnixMicro`, `UnixMilli`: the instant in units of
    /// `per_second`, wrapping as Go's `int64` arithmetic does.
    pub fn unix_in(&self, per_second: i64) -> i64 {
        self.unix().wrapping_mul(per_second).wrapping_add(i64::from(self.nanos) / (1_000_000_000 / per_second))
    }

    fn total(&self) -> i128 {
        i128::from(self.seconds) * NANOS + i128::from(self.nanos)
    }

    fn from_total(total: i128, loc: Loc) -> Time {
        Time { seconds: total.div_euclid(NANOS) as i64, nanos: total.rem_euclid(NANOS) as u32, loc }
    }

    /// `Add`.
    pub fn add(&self, nanos: i64) -> Time {
        Time::from_total(self.total() + i128::from(nanos), self.loc)
    }

    /// `Sub`, saturated to a `time.Duration` as Go saturates it.
    pub fn sub(&self, other: &Time) -> i64 {
        (self.total() - other.total()).clamp(i128::from(i64::MIN), i128::from(i64::MAX)) as i64
    }

    pub fn compare(&self, other: &Time) -> std::cmp::Ordering {
        self.total().cmp(&other.total())
    }

    /// `Truncate` and `Round`: the remainder of the time since 0001-01-01
    /// by `d`, taken off, or taken off and `d` added from half way.
    pub fn round_to(&self, d: i64, round: bool) -> Time {
        if d <= 0 {
            return *self;
        }
        let r = self.total().rem_euclid(i128::from(d));
        if round && r + r >= i128::from(d) { Time::from_total(self.total() - r + i128::from(d), self.loc) } else { Time::from_total(self.total() - r, self.loc) }
    }

    /// `AddDate`: the date moved and normalized as `time.Date` does, at the
    /// same clock in the same zone.
    pub fn add_date(&self, years: i64, months: i64, days: i64) -> Time {
        let (y, m, d) = self.date();
        let (hh, mm, ss) = self.clock();
        let month0 = i64::from(m) - 1 + months;
        let year = y + years + month0.div_euclid(12);
        let month = month0.rem_euclid(12) + 1;
        let day_count = super::units::days_from_civil(year, month, 1) + i64::from(d) - 1 + days + DAYS_TO_1970;
        let wall = day_count * 86_400 + i64::from(hh) * 3600 + i64::from(mm) * 60 + i64::from(ss);
        let offset = match self.loc {
            Loc::Utc => 0,
            Loc::Fixed(offset) => offset,
            Loc::Local => {
                let guess = local_offset(wall - SECONDS_TO_1970).unwrap_or(0);
                local_offset(wall - SECONDS_TO_1970 - i64::from(guess)).unwrap_or(guess)
            }
        };
        Time { seconds: wall - i64::from(offset), nanos: self.nanos, loc: self.loc }
    }

    pub fn in_loc(&self, loc: Loc) -> Time {
        Time { loc, ..*self }
    }

    pub fn loc(&self) -> Loc {
        self.loc
    }

    /// `IsDST`.
    pub fn is_dst(&self) -> bool {
        self.loc == Loc::Local && super::format::localtime(self.unix()).is_some_and(|l| l.dst)
    }

    /// `GoString`.
    pub fn go_string(&self) -> String {
        let (y, m, d) = self.date();
        let (hh, mm, ss) = self.clock();
        let loc = match self.loc {
            Loc::Utc => "time.UTC".to_owned(),
            Loc::Local => "time.Local".to_owned(),
            Loc::Fixed(_) => "time.Location(\"\")".to_owned(),
        };
        format!("time.Date({y}, time.{}, {d}, {hh}, {mm}, {ss}, {}, {loc})", month_name(m), self.nanos)
    }

    /// `Format`: Go's reference-time layout.
    pub fn format(&self, layout: &str) -> String {
        let (wall, offset, name) = self.wall();
        let days = wall.div_euclid(86_400);
        let (year, month, day) = civil_from_days(days - DAYS_TO_1970);
        let (hour, min, sec) = self.clock();
        let mut out = String::new();
        let mut rest = layout;
        while !rest.is_empty() {
            let (prefix, std, suffix) = next_std_chunk(rest);
            out.push_str(prefix);
            let Some(std) = std else { break };
            rest = suffix;
            match std {
                Std::Year => out.push_str(&pad(year.abs() % 100, 2)),
                Std::LongYear => out.push_str(&pad(year, 4)),
                Std::Month => out.push_str(&month_name(month)[..3]),
                Std::LongMonth => out.push_str(&month_name(month)),
                Std::NumMonth => out.push_str(&month.to_string()),
                Std::ZeroMonth => out.push_str(&pad(i64::from(month), 2)),
                Std::WeekDay => out.push_str(&weekday_name(self.weekday())[..3]),
                Std::LongWeekDay => out.push_str(&weekday_name(self.weekday())),
                Std::Day => out.push_str(&day.to_string()),
                Std::UnderDay => out.push_str(&format!("{day:>2}")),
                Std::ZeroDay => out.push_str(&pad(i64::from(day), 2)),
                Std::UnderYearDay => out.push_str(&format!("{:>3}", self.year_day())),
                Std::ZeroYearDay => out.push_str(&pad(i64::from(self.year_day()), 3)),
                Std::Hour => out.push_str(&pad(i64::from(hour), 2)),
                Std::Hour12 => out.push_str(&(if hour % 12 == 0 { 12 } else { hour % 12 }).to_string()),
                Std::ZeroHour12 => out.push_str(&pad(i64::from(if hour % 12 == 0 { 12 } else { hour % 12 }), 2)),
                Std::Minute => out.push_str(&min.to_string()),
                Std::ZeroMinute => out.push_str(&pad(i64::from(min), 2)),
                Std::Second => out.push_str(&sec.to_string()),
                Std::ZeroSecond => out.push_str(&pad(i64::from(sec), 2)),
                Std::PM => out.push_str(if hour >= 12 { "PM" } else { "AM" }),
                Std::Pm => out.push_str(if hour >= 12 { "pm" } else { "am" }),
                Std::Zone(zone) => {
                    if offset == 0 && zone.iso {
                        out.push('Z');
                        continue;
                    }
                    let abs = offset.abs();
                    out.push(if offset < 0 { '-' } else { '+' });
                    out.push_str(&pad(i64::from(abs / 3600), 2));
                    if zone.parts >= 2 {
                        if zone.colon {
                            out.push(':');
                        }
                        out.push_str(&pad(i64::from(abs / 60 % 60), 2));
                    }
                    if zone.parts == 3 {
                        if zone.colon {
                            out.push(':');
                        }
                        out.push_str(&pad(i64::from(abs % 60), 2));
                    }
                }
                Std::TZ => {
                    if name.is_empty() {
                        let abs = offset.abs() / 60;
                        out.push_str(&format!("{}{}{}", if offset < 0 { '-' } else { '+' }, pad(i64::from(abs / 60), 2), pad(i64::from(abs % 60), 2)));
                    } else {
                        out.push_str(&name);
                    }
                }
                Std::Frac { digits, trim, separator } => {
                    if trim && (digits == 0 || self.nanos == 0) {
                        continue;
                    }
                    let mut frac = format!("{separator}{:09}", self.nanos);
                    frac.truncate(1 + digits.min(9));
                    if trim {
                        let kept = frac.trim_end_matches('0').len();
                        frac.truncate(kept);
                        if frac.len() == 1 {
                            frac.clear();
                        }
                    }
                    out.push_str(&frac);
                }
            }
        }
        out
    }
}

/// The local zone's offset at `unix`, when the C library knows it.
fn local_offset(unix: i64) -> Option<i32> {
    super::format::localtime(unix).map(|l| l.offset as i32)
}

/// `appendInt` with a width: zero-padded, the sign before the zeros.
fn pad(n: i64, width: usize) -> String {
    if n < 0 { format!("-{:0width$}", -n) } else { format!("{n:0width$}") }
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    let y = yoe + era * 400 + i64::from(m <= 2);
    (y, m, d)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ZoneStd {
    /// `Z…`: a zero offset is `Z`.
    iso: bool,
    colon: bool,
    /// Hours; hours and minutes; or hours, minutes and seconds.
    parts: u8,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Std {
    LongMonth,
    Month,
    NumMonth,
    ZeroMonth,
    LongWeekDay,
    WeekDay,
    Day,
    UnderDay,
    ZeroDay,
    UnderYearDay,
    ZeroYearDay,
    Hour,
    Hour12,
    ZeroHour12,
    Minute,
    ZeroMinute,
    Second,
    ZeroSecond,
    LongYear,
    Year,
    PM,
    Pm,
    TZ,
    Zone(ZoneStd),
    Frac { digits: usize, trim: bool, separator: char },
}

/// Go's `nextStdChunk`: the text before the first layout element, the
/// element, and the text after it.
fn next_std_chunk(layout: &str) -> (&str, Option<Std>, &str) {
    let b = layout.as_bytes();
    let has = |i: usize, s: &str| layout.get(i..i + s.len()) == Some(s);
    let lower_after = |i: usize| b.get(i).is_some_and(u8::is_ascii_lowercase);
    for i in 0..b.len() {
        let found = match b[i] {
            b'J' if has(i, "January") => Some((Std::LongMonth, 7)),
            b'J' if has(i, "Jan") && !lower_after(i + 3) => Some((Std::Month, 3)),
            b'M' if has(i, "Monday") => Some((Std::LongWeekDay, 6)),
            b'M' if has(i, "Mon") && !lower_after(i + 3) => Some((Std::WeekDay, 3)),
            b'M' if has(i, "MST") => Some((Std::TZ, 3)),
            b'0' if b.get(i + 1).is_some_and(|c| (b'1'..=b'6').contains(c)) => Some(([Std::ZeroMonth, Std::ZeroDay, Std::ZeroHour12, Std::ZeroMinute, Std::ZeroSecond, Std::Year][(b[i + 1] - b'1') as usize], 2)),
            b'0' if has(i, "002") => Some((Std::ZeroYearDay, 3)),
            b'1' if has(i, "15") => Some((Std::Hour, 2)),
            b'1' => Some((Std::NumMonth, 1)),
            b'2' if has(i, "2006") => Some((Std::LongYear, 4)),
            b'2' => Some((Std::Day, 1)),
            b'_' if has(i, "_2006") => return (&layout[..i + 1], Some(Std::LongYear), &layout[i + 5..]),
            b'_' if has(i, "_2") => Some((Std::UnderDay, 2)),
            b'_' if has(i, "__2") => Some((Std::UnderYearDay, 3)),
            b'3' => Some((Std::Hour12, 1)),
            b'4' => Some((Std::Minute, 1)),
            b'5' => Some((Std::Second, 1)),
            b'P' if has(i, "PM") => Some((Std::PM, 2)),
            b'p' if has(i, "pm") => Some((Std::Pm, 2)),
            b'-' | b'Z' => {
                let iso = b[i] == b'Z';
                [("070000", false, 3), ("07:00:00", true, 3), ("0700", false, 2), ("07:00", true, 2), ("07", false, 1)]
                    .into_iter()
                    .find(|(tail, _, _)| has(i + 1, tail))
                    .map(|(tail, colon, parts)| (Std::Zone(ZoneStd { iso, colon, parts }), 1 + tail.len()))
            }
            c @ (b'.' | b',') if b.get(i + 1).is_some_and(|d| matches!(d, b'0' | b'9')) => {
                let digit = b[i + 1];
                let mut j = i + 1;
                while b.get(j) == Some(&digit) {
                    j += 1;
                }
                (!b.get(j).is_some_and(u8::is_ascii_digit)).then_some((Std::Frac { digits: j - i - 1, trim: digit == b'9', separator: char::from(c) }, j - i))
            }
            _ => None,
        };
        if let Some((std, len)) = found {
            return (&layout[..i], Some(std), &layout[i + len..]);
        }
    }
    (layout, None, "")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What Go 1.27 printed for the same times and layouts, under TZ=UTC.
    #[test]
    fn times_print_and_format_as_go_does() {
        let t = Time::parse_rfc3339("2023-11-14T22:13:20.120Z").unwrap();
        assert_eq!((t.display(), t.rfc3339_nano()), ("2023-11-14 22:13:20.12 +0000 UTC".to_owned(), "2023-11-14T22:13:20.12Z".to_owned()));
        assert_eq!(Time::default().display(), "0001-01-01 00:00:00 +0000 UTC");
        assert_eq!(Time::default().rfc3339_nano(), "0001-01-01T00:00:00Z");
        assert_eq!(t.in_loc(Loc::Fixed(5 * 3600 + 1800)).display(), "2023-11-15 03:43:20.12 +0530 +0530", "an unnamed zone is named by its offset");
        assert_eq!(t.format("Mon Jan _2 15:04:05.000 MST -07:00 Z0700 2006 pm PM .999 ,000 __2 002 3 03 4 5"), "Tue Nov 14 22:13:20.120 UTC +00:00 Z 2023 pm PM .12 ,120 318 318 10 10 13 20");
        assert_eq!(t.format("January Monday Janet 06 1 01 _2006"), "November Tuesday Janet 23 11 11 _2023");
        assert_eq!((t.weekday(), t.year_day(), t.unix(), t.unix_in(1_000)), (2, 318, 1_700_000_000, 1_700_000_000_120));
        assert_eq!(Time::default().unix_in(1_000_000_000), -6_795_364_578_871_345_152, "UnixNano wraps as Go's int64 does");
        assert_eq!(t.add_date(0, 3, 20).rfc3339_nano(), "2024-03-05T22:13:20.12Z");
        assert_eq!(t.round_to(3_600_000_000_000, true).rfc3339_nano(), "2023-11-14T22:00:00Z");
        assert_eq!(t.go_string(), "time.Date(2023, time.November, 14, 22, 13, 20, 120000000, time.UTC)");
    }
}
