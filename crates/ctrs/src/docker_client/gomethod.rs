//! The methods a template calls on Docker's Go types (`{{.Created.Unix}}`,
//! `{{.HostConfig.NetworkMode.IsHost}}`): those of the moby API v1.57.0,
//! go-digest v1.0.0 and go-units v0.5.0 types and of Go 1.27's `time`,
//! `net/netip` and `io/fs` types that [`super::gotypes`] lists, ported from
//! their Go sources.

use std::cmp::Ordering;
use std::net::IpAddr;
use std::net::Ipv4Addr;
use std::net::Ipv6Addr;
use std::rc::Rc;

use super::gotime::Loc;
use super::gotime::Time;
use super::gotype::Addr;
use super::gotype::Data;
use super::gotype::Go;
use super::gotype::Text;
use super::value::Marshal;
use super::value::Missing;
use super::value::Object;
use super::value::Value;

/// How a call did not give a value.
#[derive(Debug, PartialEq, Eq)]
pub enum Refused {
    /// The method failed or panicked, with Go's message.
    Failed(String),
    /// The method hashes, encodes in a binary format or changes its
    /// receiver, which this client does not do in a template.
    Unsupported,
}

/// Calls the method `name` of the Go type `type_name` on `receiver`, with
/// `args` already of the parameter types. A value of a type with its own
/// methods is its [`Text`].
pub fn call(type_name: &str, name: &str, receiver: &Value, args: &[Value]) -> Result<Value, Refused> {
    match type_name {
        "time.Time" => time_method(name, time(receiver), args),
        "time.Duration" => duration_method(name, duration(receiver), args),
        "time.Month" => Ok(Value::str(super::gotime::month_name(int(receiver) as u32))),
        "time.Weekday" => Ok(Value::str(super::gotime::weekday_name(int(receiver) as u32))),
        "*time.Location" => Ok(Value::str(display(receiver))),
        "netip.Addr" => addr_method(name, addr(receiver), args),
        "netip.Prefix" => prefix_method(name, prefix(receiver), args),
        "network.Port" => port_method(name, port(receiver)),
        "network.PortRange" => port_range_method(name, port_range(receiver)),
        "network.HardwareAddr" => match name {
            "String" => Ok(Value::str(display(receiver))),
            "MarshalText" => Ok(bytes(display(receiver).into_bytes())),
            _ => Err(Refused::Unsupported),
        },
        "fs.FileMode" => mode_method(name, mode(receiver)),
        "digest.Digest" => digest_method(name, receiver.text()),
        "digest.Algorithm" => algorithm_method(name, receiver.text(), args),
        "container.RestartPolicy" => restart_policy_method(name, receiver, args),
        "network.EndpointSettings" => Ok(Value::Go(Rc::new(Go::Ptr(type_id("*network.EndpointSettings"), Some(receiver.clone()))))),
        "network.EndpointIPAMConfig" => Ok(Value::Go(Rc::new(Go::Ptr(type_id("*network.EndpointIPAMConfig"), Some(receiver.clone()))))),
        "blkiodev.WeightDevice" | "blkiodev.ThrottleDevice" | "swarm.Version" => Ok(Value::str(display(receiver))),
        "units.Ulimit" => ulimit_method(name, receiver),
        mode => mode_string_method(mode, name, receiver.text()),
    }
}

fn type_id(name: &str) -> u16 {
    super::gotypes::TYPES.iter().position(|t| t.name == name).expect("the moby types hold this pointer type") as u16
}

fn data(v: &Value) -> Option<&Data> {
    match v {
        Value::Go(g) => match &**g {
            Go::Text(t) => Some(&t.data),
            Go::Ptr(_, Some(target)) => data(target),
            _ => None,
        },
        _ => None,
    }
}

fn display(v: &Value) -> String {
    match v {
        Value::Go(g) => match &**g {
            Go::Text(t) => t.display.clone(),
            Go::Ptr(_, Some(target)) => display(target),
            _ => v.sprint(),
        },
        Value::Object(o) => o.display.clone().unwrap_or_else(|| v.sprint()),
        _ => v.sprint(),
    }
}

fn time(v: &Value) -> Time {
    match data(v) {
        Some(Data::Time(t)) => *t,
        _ => Time::default(),
    }
}

fn duration(v: &Value) -> i64 {
    match data(v) {
        Some(Data::Duration(ns)) => *ns,
        _ => v.as_i64().unwrap_or(0),
    }
}

fn int(v: &Value) -> i64 {
    match data(v) {
        Some(Data::Month(m) | Data::Weekday(m)) => i64::from(*m),
        _ => v.as_i64().unwrap_or(0),
    }
}

fn addr(v: &Value) -> Option<Addr> {
    match data(v) {
        Some(Data::Addr(a)) => a.clone(),
        _ => None,
    }
}

fn prefix(v: &Value) -> Option<(Addr, u8)> {
    match data(v) {
        Some(Data::Prefix(p)) => p.clone(),
        _ => None,
    }
}

fn port(v: &Value) -> Option<(u16, String)> {
    match data(v) {
        Some(Data::Port(p)) => p.clone(),
        _ => None,
    }
}

fn port_range(v: &Value) -> Option<(u16, u16, String)> {
    match data(v) {
        Some(Data::PortRange(r)) => r.clone(),
        _ => None,
    }
}

fn mode(v: &Value) -> u32 {
    match data(v) {
        Some(Data::Mode(m)) => *m,
        _ => 0,
    }
}

fn text(type_name: &'static str, data: Data) -> Value {
    Value::Go(Rc::new(Go::Text(Text::new(type_name, data))))
}

/// A `[]byte` result.
fn bytes(b: Vec<u8>) -> Value {
    text("[]uint8", Data::Bytes(Some(b)))
}

fn bytes_arg(v: &Value) -> Vec<u8> {
    match data(v) {
        Some(Data::Bytes(Some(b))) => b.clone(),
        _ => Vec::new(),
    }
}

fn byte_array(b: &[u8]) -> Value {
    Value::List(b.iter().map(|x| Value::Int(i64::from(*x))).collect())
}

fn time_method(name: &str, t: Time, args: &[Value]) -> Result<Value, Refused> {
    let int_arg = |i: usize| args.get(i).map_or(0, int);
    let time_arg = || args.first().map(time).unwrap_or_default();
    let year_in_range = || {
        let (y, _, _) = t.date();
        (0..=9999).contains(&y)
    };
    Ok(match name {
        "Add" => text("time.Time", Data::Time(t.add(duration(&args[0])))),
        "AddDate" => text("time.Time", Data::Time(t.add_date(int_arg(0), int_arg(1), int_arg(2)))),
        "After" => Value::Bool(t.compare(&time_arg()) == Ordering::Greater),
        "Before" => Value::Bool(t.compare(&time_arg()) == Ordering::Less),
        "Equal" => Value::Bool(t.compare(&time_arg()) == Ordering::Equal),
        "Compare" => Value::Int(t.compare(&time_arg()) as i64),
        "Sub" => text("time.Duration", Data::Duration(t.sub(&time_arg()))),
        "Day" => Value::Int(i64::from(t.date().2)),
        "Month" => text("time.Month", Data::Month(t.date().1)),
        "Year" => Value::Int(t.date().0),
        "YearDay" => Value::Int(i64::from(t.year_day())),
        "Weekday" => text("time.Weekday", Data::Weekday(t.weekday())),
        "Hour" => Value::Int(i64::from(t.clock().0)),
        "Minute" => Value::Int(i64::from(t.clock().1)),
        "Second" => Value::Int(i64::from(t.clock().2)),
        "Nanosecond" => Value::Int(i64::from(t.nanosecond())),
        "Unix" => Value::Int(t.unix()),
        "UnixMilli" => Value::Int(t.unix_in(1_000)),
        "UnixMicro" => Value::Int(t.unix_in(1_000_000)),
        "UnixNano" => Value::Int(t.unix_in(1_000_000_000)),
        "IsZero" => Value::Bool(t.is_zero()),
        "IsDST" => Value::Bool(t.is_dst()),
        "UTC" => text("time.Time", Data::Time(t.in_loc(Loc::Utc))),
        "Local" => text("time.Time", Data::Time(t.in_loc(Loc::Local))),
        "Location" => text("*time.Location", Data::Location(t.loc())),
        "In" => match args.first().and_then(data) {
            Some(Data::Location(loc)) => text("time.Time", Data::Time(t.in_loc(*loc))),
            _ => return Err(Refused::Failed("time: missing Location in call to Time.In".to_owned())),
        },
        "Round" => text("time.Time", Data::Time(t.round_to(duration(&args[0]), true))),
        "Truncate" => text("time.Time", Data::Time(t.round_to(duration(&args[0]), false))),
        "Format" => Value::str(t.format(args[0].text())),
        "String" => Value::str(t.display()),
        "GoString" => Value::str(t.go_string()),
        "AppendFormat" => {
            let mut b = bytes_arg(&args[0]);
            b.extend_from_slice(t.format(args[1].text()).as_bytes());
            bytes(b)
        }
        "MarshalJSON" | "MarshalText" | "AppendText" => {
            if !year_in_range() {
                let why = if name == "MarshalJSON" { "Time.MarshalJSON: year outside of range [0,9999]" } else { "Time.MarshalText: year outside of range [0,9999]" };
                return Err(Refused::Failed(why.to_owned()));
            }
            let mut b = if name == "AppendText" { bytes_arg(&args[0]) } else { Vec::new() };
            let stamp = t.rfc3339_nano();
            if name == "MarshalJSON" {
                b.extend_from_slice(format!("\"{stamp}\"").as_bytes());
            } else {
                b.extend_from_slice(stamp.as_bytes());
            }
            bytes(b)
        }
        _ => return Err(Refused::Unsupported),
    })
}

fn duration_method(name: &str, d: i64, args: &[Value]) -> Result<Value, Refused> {
    let per = |unit: i64| d / unit;
    let float = |unit: i64| (d / unit) as f64 + (d % unit) as f64 / unit as f64;
    let m = args.first().map_or(0, duration);
    Ok(match name {
        "Hours" => Value::Float(float(3_600_000_000_000)),
        "Minutes" => Value::Float(float(60_000_000_000)),
        "Seconds" => Value::Float(float(1_000_000_000)),
        "Milliseconds" => Value::Int(per(1_000_000)),
        "Microseconds" => Value::Int(per(1_000)),
        "Nanoseconds" => Value::Int(d),
        "String" => Value::str(super::units::duration_string(d)),
        "Abs" => text("time.Duration", Data::Duration(if d >= 0 { d } else if d == i64::MIN { i64::MAX } else { -d })),
        "Truncate" => text("time.Duration", Data::Duration(if m <= 0 { d } else { d - d % m })),
        "Round" => text("time.Duration", Data::Duration(round_duration(d, m))),
        _ => return Err(Refused::Unsupported),
    })
}

/// `Duration.Round`, saturating as Go's does.
fn round_duration(d: i64, m: i64) -> i64 {
    if m <= 0 {
        return d;
    }
    let less_than_half = |x: i64, y: i64| (x as u64).wrapping_add(x as u64) < y as u64;
    let mut r = d % m;
    if d < 0 {
        r = -r;
        if less_than_half(r, m) {
            return d + r;
        }
        return d.checked_sub(m - r).unwrap_or(i64::MIN);
    }
    if less_than_half(r, m) {
        return d - r;
    }
    d.checked_add(m - r).unwrap_or(i64::MAX)
}

/// An address as 128 bits, IPv4 in its IPv4-mapped form, as netip keeps it.
fn bits128(a: &Addr) -> u128 {
    match a.ip {
        IpAddr::V4(v4) => u128::from(v4.to_ipv6_mapped()),
        IpAddr::V6(v6) => u128::from(v6),
    }
}

fn bit_len(a: Option<&Addr>) -> u32 {
    match a.map(|a| a.ip) {
        None => 0,
        Some(IpAddr::V4(_)) => 32,
        Some(IpAddr::V6(_)) => 128,
    }
}

fn with_bits(a: &Addr, bits: u128) -> Addr {
    match a.ip {
        IpAddr::V4(_) => Addr { ip: IpAddr::V4(Ipv4Addr::from(bits as u32)), zone: String::new() },
        IpAddr::V6(_) => Addr { ip: IpAddr::V6(Ipv6Addr::from(bits)), zone: a.zone.clone() },
    }
}

/// `Addr.Unmap`.
fn unmap(a: &Addr) -> Addr {
    match a.ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => Addr { ip: IpAddr::V4(v4), zone: String::new() },
            None => a.clone(),
        },
        IpAddr::V4(_) => a.clone(),
    }
}

fn compare_addr(a: Option<&Addr>, b: Option<&Addr>) -> Ordering {
    bit_len(a).cmp(&bit_len(b)).then_with(|| a.map(bits128).cmp(&b.map(bits128))).then_with(|| a.map(|x| x.zone.as_str()).cmp(&b.map(|x| x.zone.as_str())))
}

/// `Addr.Prefix(b)`: the address masked to `b` bits, without its zone.
fn addr_prefix(a: Option<&Addr>, b: i64) -> Result<Option<(Addr, u8)>, String> {
    if b < 0 {
        return Err("negative Prefix bits".to_owned());
    }
    let Some(a) = a else { return Ok(None) };
    let width = bit_len(Some(a)) as i64;
    if b > width {
        return Err(format!("prefix length {b} too large for IPv{}", if width == 32 { 4 } else { 6 }));
    }
    let value = if width == 32 { bits128(a) & u128::from(u32::MAX) } else { bits128(a) };
    let host_bits = (width - b) as u32;
    let mask = if host_bits >= 128 { 0 } else { u128::MAX << host_bits };
    let masked = with_bits(a, value & mask);
    Ok(Some((Addr { zone: String::new(), ..masked }, b as u8)))
}

fn first16(ip: Ipv6Addr) -> u16 {
    ip.segments()[0]
}

fn addr_value(a: Option<Addr>) -> Value {
    text("netip.Addr", Data::Addr(a))
}

fn addr_method(name: &str, a: Option<Addr>, args: &[Value]) -> Result<Value, Refused> {
    let un = a.as_ref().map(unmap);
    let v4 = |f: fn(Ipv4Addr) -> bool| matches!(un.as_ref().map(|x| x.ip), Some(IpAddr::V4(ip)) if f(ip));
    let v6 = |f: fn(Ipv6Addr) -> bool| matches!(un.as_ref().map(|x| x.ip), Some(IpAddr::V6(ip)) if f(ip));
    let is6 = matches!(a.as_ref().map(|x| x.ip), Some(IpAddr::V6(_)));
    let mapped = matches!(a.as_ref().map(|x| x.ip), Some(IpAddr::V6(ip)) if ip.to_ipv4_mapped().is_some());
    let other = || args.first().and_then(addr);
    Ok(match name {
        "BitLen" => Value::Int(i64::from(bit_len(a.as_ref()))),
        "Is4" => Value::Bool(matches!(a.as_ref().map(|x| x.ip), Some(IpAddr::V4(_)))),
        "Is6" => Value::Bool(is6),
        "Is4In6" => Value::Bool(mapped),
        "IsValid" => Value::Bool(a.is_some()),
        "IsLoopback" => Value::Bool(v4(|ip| ip.octets()[0] == 127) || v6(|ip| ip == Ipv6Addr::LOCALHOST)),
        "IsMulticast" => Value::Bool(v4(|ip| ip.octets()[0] >> 4 == 14) || v6(|ip| first16(ip) >> 8 == 0xff)),
        "IsPrivate" => Value::Bool(v4(|ip| ip.is_private()) || v6(|ip| first16(ip) & 0xfe00 == 0xfc00)),
        "IsLinkLocalUnicast" => Value::Bool(v4(|ip| ip.octets()[..2] == [169, 254]) || v6(|ip| first16(ip) & 0xffc0 == 0xfe80)),
        "IsLinkLocalMulticast" => Value::Bool(v4(|ip| ip.octets()[..3] == [224, 0, 0]) || v6(|ip| first16(ip) & 0xff0f == 0xff02)),
        "IsInterfaceLocalMulticast" => Value::Bool(is6 && !mapped && v6(|ip| first16(ip) & 0xff0f == 0xff01)),
        "IsUnspecified" => Value::Bool(matches!(&a, Some(x) if x.zone.is_empty() && (x.ip == IpAddr::V4(Ipv4Addr::UNSPECIFIED) || x.ip == IpAddr::V6(Ipv6Addr::UNSPECIFIED)))),
        "IsGlobalUnicast" => {
            let excluded = v4(|ip| ip == Ipv4Addr::UNSPECIFIED || ip == Ipv4Addr::BROADCAST) || v6(|ip| ip == Ipv6Addr::UNSPECIFIED);
            let loopback = v4(|ip| ip.octets()[0] == 127) || v6(|ip| ip == Ipv6Addr::LOCALHOST);
            let multicast = v4(|ip| ip.octets()[0] >> 4 == 14) || v6(|ip| first16(ip) >> 8 == 0xff);
            let link_local = v4(|ip| ip.octets()[..2] == [169, 254]) || v6(|ip| first16(ip) & 0xffc0 == 0xfe80);
            Value::Bool(a.is_some() && !excluded && !loopback && !multicast && !link_local)
        }
        "Zone" => Value::str(a.as_ref().map(|x| x.zone.clone()).unwrap_or_default()),
        "String" => Value::str(a.as_ref().map_or_else(|| "invalid IP".to_owned(), Addr::display)),
        "StringExpanded" => Value::str(match &a {
            Some(Addr { ip: IpAddr::V6(ip), zone }) => {
                let groups = ip.segments().iter().map(|s| format!("{s:04x}")).collect::<Vec<_>>().join(":");
                if zone.is_empty() { groups } else { format!("{groups}%{zone}") }
            }
            Some(x) => x.display(),
            None => "invalid IP".to_owned(),
        }),
        "Unmap" => addr_value(un),
        "Next" | "Prev" => addr_value(a.as_ref().and_then(|x| {
            let width = bit_len(Some(x));
            let value = if width == 32 { bits128(x) as u32 as u128 } else { bits128(x) };
            let limit = if width == 32 { u128::from(u32::MAX) } else { u128::MAX };
            let next = if name == "Next" { value.checked_add(1).filter(|n| *n <= limit) } else { value.checked_sub(1) };
            next.map(|n| with_bits(x, n))
        })),
        "WithZone" => addr_value(a.map(|x| if is6 { Addr { zone: args[0].text().to_owned(), ..x } } else { x })),
        "Compare" => Value::Int(compare_addr(a.as_ref(), other().as_ref()) as i64),
        "Less" => Value::Bool(compare_addr(a.as_ref(), other().as_ref()) == Ordering::Less),
        "Prefix" => match addr_prefix(a.as_ref(), int(&args[0])) {
            Ok(p) => text("netip.Prefix", Data::Prefix(p)),
            Err(e) => return Err(Refused::Failed(e)),
        },
        "As4" => match &a {
            Some(x) if !is6 || mapped => byte_array(&(bits128(x) as u32).to_be_bytes()),
            Some(_) => return Err(Refused::Failed("As4 called on IPv6 address".to_owned())),
            None => return Err(Refused::Failed("As4 called on IP zero value".to_owned())),
        },
        "As16" => byte_array(&a.as_ref().map_or(0, bits128).to_be_bytes()),
        "AsSlice" => match &a {
            Some(Addr { ip: IpAddr::V4(ip), .. }) => bytes(ip.octets().to_vec()),
            Some(Addr { ip: IpAddr::V6(ip), .. }) => bytes(ip.octets().to_vec()),
            None => text("[]uint8", Data::Bytes(None)),
        },
        "MarshalText" | "AppendText" | "AppendTo" => {
            let mut b = if name == "MarshalText" { Vec::new() } else { bytes_arg(&args[0]) };
            if let Some(x) = &a {
                b.extend_from_slice(x.display().as_bytes());
            }
            bytes(b)
        }
        "MarshalBinary" | "AppendBinary" => {
            let mut b = if name == "MarshalBinary" { Vec::new() } else { bytes_arg(&args[0]) };
            match &a {
                Some(Addr { ip: IpAddr::V4(ip), .. }) => b.extend_from_slice(&ip.octets()),
                Some(Addr { ip: IpAddr::V6(ip), zone }) => {
                    b.extend_from_slice(&ip.octets());
                    b.extend_from_slice(zone.as_bytes());
                }
                None => {}
            }
            bytes(b)
        }
        _ => return Err(Refused::Unsupported),
    })
}

fn prefix_method(name: &str, p: Option<(Addr, u8)>, args: &[Value]) -> Result<Value, Refused> {
    let bits = |p: &Option<(Addr, u8)>| p.as_ref().map_or(-1, |(_, b)| i64::from(*b));
    let masked = |p: &Option<(Addr, u8)>| p.as_ref().and_then(|(a, b)| addr_prefix(Some(a), i64::from(*b)).ok().flatten());
    let show = |p: &Option<(Addr, u8)>| p.as_ref().map(|(a, b)| format!("{}/{b}", a.display()));
    let other = || args.first().and_then(prefix);
    Ok(match name {
        "Addr" => addr_value(p.as_ref().map(|(a, _)| a.clone())),
        "Bits" => Value::Int(bits(&p)),
        "IsValid" => Value::Bool(p.is_some()),
        "IsSingleIP" => Value::Bool(p.as_ref().is_some_and(|(a, b)| u32::from(*b) == bit_len(Some(a)))),
        "Masked" => text("netip.Prefix", Data::Prefix(masked(&p))),
        "String" => Value::str(show(&p).unwrap_or_else(|| "invalid Prefix".to_owned())),
        "MarshalText" | "AppendText" | "AppendTo" => {
            let mut b = if name == "MarshalText" { Vec::new() } else { bytes_arg(&args[0]) };
            b.extend_from_slice(show(&p).unwrap_or_default().as_bytes());
            bytes(b)
        }
        "Compare" => {
            let o = other();
            let ord = compare_addr(masked(&p).as_ref().map(|(a, _)| a), masked(&o).as_ref().map(|(a, _)| a)).then_with(|| bits(&p).cmp(&bits(&o))).then_with(|| compare_addr(p.as_ref().map(|(a, _)| a), o.as_ref().map(|(a, _)| a)));
            Value::Int(ord as i64)
        }
        "Contains" => {
            let ip = args.first().and_then(addr);
            Value::Bool(match (&p, &ip) {
                (Some((pa, pb)), Some(ia)) if ia.zone.is_empty() && bit_len(Some(pa)) == bit_len(Some(ia)) => addr_prefix(Some(ia), i64::from(*pb)).ok().flatten().map(|(m, _)| m) == addr_prefix(Some(pa), i64::from(*pb)).ok().flatten().map(|(m, _)| m),
                _ => false,
            })
        }
        "Overlaps" => {
            let o = other();
            Value::Bool(match (&p, &o) {
                (Some((pa, pb)), Some((oa, ob))) if bit_len(Some(pa)) == bit_len(Some(oa)) => {
                    let min = i64::from(*pb.min(ob));
                    addr_prefix(Some(pa), min).ok().flatten() == addr_prefix(Some(oa), min).ok().flatten()
                }
                _ => false,
            })
        }
        "MarshalBinary" | "AppendBinary" => {
            let mut b = if name == "MarshalBinary" { Vec::new() } else { bytes_arg(&args[0]) };
            if let Some((a, bits)) = &p {
                match a.ip {
                    IpAddr::V4(ip) => b.extend_from_slice(&ip.octets()),
                    IpAddr::V6(ip) => b.extend_from_slice(&ip.octets()),
                }
                b.push(*bits);
            } else {
                b.push(0xff);
            }
            bytes(b)
        }
        _ => return Err(Refused::Unsupported),
    })
}

fn port_method(name: &str, p: Option<(u16, String)>) -> Result<Value, Refused> {
    let show = p.as_ref().map(|(n, proto)| format!("{n}/{proto}"));
    Ok(match name {
        "Num" => Value::Int(i64::from(p.as_ref().map_or(0, |(n, _)| *n))),
        "Port" => Value::str(p.as_ref().map(|(n, _)| n.to_string()).unwrap_or_default()),
        "Proto" => Value::str(p.as_ref().map(|(_, proto)| proto.clone()).unwrap_or_default()),
        "IsZero" => Value::Bool(p.is_none()),
        "IsValid" => Value::Bool(p.is_some()),
        "String" => Value::str(show.unwrap_or_else(|| "invalid port".to_owned())),
        "Range" => text("network.PortRange", Data::PortRange(p.map(|(n, proto)| (n, n, proto)))),
        "MarshalText" => bytes(show.unwrap_or_default().into_bytes()),
        _ => return Err(Refused::Unsupported),
    })
}

fn port_range_method(name: &str, r: Option<(u16, u16, String)>) -> Result<Value, Refused> {
    let show = r.as_ref().map(|(s, e, proto)| if s == e { format!("{s}/{proto}") } else { format!("{s}-{e}/{proto}") });
    Ok(match name {
        "Start" => Value::Int(i64::from(r.as_ref().map_or(0, |(s, _, _)| *s))),
        "End" => Value::Int(i64::from(r.as_ref().map_or(0, |(_, e, _)| *e))),
        "Proto" => Value::str(r.as_ref().map(|(_, _, proto)| proto.clone()).unwrap_or_default()),
        "IsZero" => Value::Bool(r.is_none()),
        "IsValid" => Value::Bool(r.is_some()),
        "Range" => text("network.PortRange", Data::PortRange(r)),
        "String" => Value::str(show.unwrap_or_else(|| "invalid port range".to_owned())),
        "MarshalText" => bytes(show.unwrap_or_default().into_bytes()),
        _ => return Err(Refused::Unsupported),
    })
}

/// `io/fs`'s type bits: directory, symlink, named pipe, socket, device,
/// character device and irregular.
const MODE_TYPE: u32 = (1 << 31) | (1 << 27) | (1 << 25) | (1 << 24) | (1 << 26) | (1 << 21) | (1 << 19);

fn mode_method(name: &str, m: u32) -> Result<Value, Refused> {
    Ok(match name {
        "IsDir" => Value::Bool(m & (1 << 31) != 0),
        "IsRegular" => Value::Bool(m & MODE_TYPE == 0),
        "Perm" => text("fs.FileMode", Data::Mode(m & 0o777)),
        "Type" => text("fs.FileMode", Data::Mode(m & MODE_TYPE)),
        "String" => Value::str(Text::new("fs.FileMode", Data::Mode(m)).display),
        _ => return Err(Refused::Unsupported),
    })
}

/// The digest algorithms the Docker CLI links and their sizes in bytes.
fn algorithm_size(a: &str) -> Option<usize> {
    match a {
        "sha256" => Some(32),
        "sha384" => Some(48),
        "sha512" => Some(64),
        _ => None,
    }
}

/// `Algorithm.Validate`; `None` is a nil error.
fn validate_encoded(a: &str, encoded: &str) -> Option<&'static str> {
    let Some(size) = algorithm_size(a) else { return Some("unsupported digest algorithm") };
    if size * 2 != encoded.len() {
        return Some("invalid checksum digest length");
    }
    if encoded.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)) { None } else { Some("invalid checksum digest format") }
}

fn error_value(e: Option<&str>) -> Value {
    e.map_or(Value::Nil, Value::str)
}

fn digest_method(name: &str, d: &str) -> Result<Value, Refused> {
    let separator = || d.find(':').ok_or_else(|| Refused::Failed(format!("no ':' separator in digest {}", super::template::go_quote(d))));
    Ok(match name {
        "String" => Value::str(d),
        "Algorithm" => Value::str(&d[..separator()?]),
        "Encoded" | "Hex" => Value::str(&d[separator()? + 1..]),
        "Validate" => error_value(match d.find(':') {
            Some(i) if i > 0 && i + 1 < d.len() => {
                let (algorithm, encoded) = (&d[..i], &d[i + 1..]);
                if algorithm_size(algorithm).is_none() {
                    let word = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
                    let algorithm_ok = algorithm.split(['.', '+', '_', '-']).all(word);
                    let encoded_ok = encoded.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'=' | b'_' | b'-'));
                    Some(if algorithm_ok && encoded_ok { "unsupported digest algorithm" } else { "invalid checksum digest format" })
                } else {
                    validate_encoded(algorithm, encoded)
                }
            }
            _ => Some("invalid checksum digest format"),
        }),
        _ => return Err(Refused::Unsupported),
    })
}

fn algorithm_method(name: &str, a: &str, args: &[Value]) -> Result<Value, Refused> {
    Ok(match name {
        "String" => Value::str(a),
        "Available" => Value::Bool(algorithm_size(a).is_some()),
        "Size" => Value::Int(algorithm_size(a).unwrap_or(0) as i64),
        "Validate" => error_value(validate_encoded(a, args[0].text())),
        _ => return Err(Refused::Unsupported),
    })
}

fn restart_policy_method(name: &str, receiver: &Value, args: &[Value]) -> Result<Value, Refused> {
    let policy = |v: &Value| v.get("Name").map(|n| n.text().to_owned()).unwrap_or_default();
    let name_is = |n: &str| policy(receiver) == n;
    Ok(Value::Bool(match name {
        "IsNone" => name_is("no") || name_is(""),
        "IsAlways" => name_is("always"),
        "IsOnFailure" => name_is("on-failure"),
        "IsUnlessStopped" => name_is("unless-stopped"),
        "IsSame" => match args.first() {
            Some(other @ (Value::Object(_) | Value::Go(_))) if other.get("Name").is_some() => policy(receiver) == policy(other) && receiver.get("MaximumRetryCount").and_then(Value::as_i64) == other.get("MaximumRetryCount").and_then(Value::as_i64),
            _ => return Err(Refused::Failed("runtime error: invalid memory address or nil pointer dereference".to_owned())),
        },
        _ => return Err(Refused::Unsupported),
    }))
}

fn ulimit_method(name: &str, receiver: &Value) -> Result<Value, Refused> {
    match name {
        "String" => Ok(Value::str(display(receiver))),
        "GetRlimit" => {
            let field = |n: &str| receiver.get(n).and_then(Value::as_i64).unwrap_or(0);
            let kind = match receiver.get("Name").map(Value::text).unwrap_or_default() {
                "core" => 4,
                "cpu" => 0,
                "data" => 2,
                "fsize" => 1,
                "locks" => 10,
                "memlock" => 8,
                "msgqueue" => 12,
                "nice" => 13,
                "nofile" => 7,
                "nproc" => 6,
                "rss" => 5,
                "rtprio" => 14,
                "rttime" => 15,
                "sigpending" => 11,
                "stack" => 3,
                other => return Err(Refused::Failed(format!("invalid ulimit name {other}"))),
            };
            let (hard, soft) = (field("Hard") as u64, field("Soft") as u64);
            let fields = vec![("Type".to_owned(), Value::Int(kind)), ("Hard".to_owned(), Value::Number(hard.to_string())), ("Soft".to_owned(), Value::Number(soft.to_string()))];
            let json: Vec<(String, Value)> = [("type", kind as u64), ("hard", hard), ("soft", soft)].into_iter().filter(|(_, v)| *v != 0).map(|(k, v)| (k.to_owned(), Value::Number(v.to_string()))).collect();
            Ok(Value::Object(Rc::new(Object { type_name: "*units.Rlimit".to_owned(), fields, methods: Vec::new(), missing: Missing::Error, marshal: Marshal::Fields, json: Some(Value::Map(json)), display: None, embedded: Vec::new() })))
        }
        _ => Err(Refused::Unsupported),
    }
}

/// `containerID`: the name after `container:`.
fn container_id(mode: &str) -> Option<&str> {
    mode.split_once(':').filter(|(k, _)| *k == "container").map(|(_, v)| v)
}

/// The methods of the named mode strings of `container`.
fn mode_string_method(type_name: &str, name: &str, n: &str) -> Result<Value, Refused> {
    let is_container = container_id(n).is_some();
    let lower = n.to_lowercase();
    let user_defined = n != "default" && n != "bridge" && n != "host" && n != "none" && !is_container;
    let value = match (type_name, name) {
        (_, "Container" | "ConnectedContainer") => return Ok(Value::str(container_id(n).unwrap_or(""))),
        (_, "IsContainer") => is_container,
        ("container.NetworkMode", "IsNone") => n == "none",
        ("container.NetworkMode", "IsDefault") => n == "default",
        ("container.NetworkMode", "IsBridge") => n == "bridge",
        ("container.NetworkMode", "IsHost") => n == "host",
        ("container.NetworkMode", "IsPrivate") => n != "host" && !is_container,
        ("container.NetworkMode", "IsUserDefined") => user_defined,
        ("container.NetworkMode", "UserDefined") => return Ok(Value::str(if user_defined { n } else { "" })),
        ("container.NetworkMode", "NetworkName") => {
            return Ok(Value::str(match n {
                "default" | "bridge" | "host" | "none" => n,
                _ if is_container => "container",
                _ => n,
            }));
        }
        ("container.CgroupnsMode", "IsPrivate") => n == "private",
        ("container.CgroupnsMode", "IsHost") => n == "host",
        ("container.CgroupnsMode", "IsEmpty") => n.is_empty(),
        ("container.CgroupnsMode", "Valid") => n.is_empty() || n == "private" || n == "host",
        ("container.Isolation", "IsDefault" | "IsValid") => lower == "default" || lower.is_empty(),
        ("container.Isolation", "IsHyperV") => lower == "hyperv",
        ("container.Isolation", "IsProcess") => lower == "process",
        ("container.IpcMode", "IsPrivate") => n == "private",
        ("container.IpcMode", "IsHost") => n == "host",
        ("container.IpcMode", "IsShareable") => n == "shareable",
        ("container.IpcMode", "IsNone") => n == "none",
        ("container.IpcMode", "IsEmpty") => n.is_empty(),
        ("container.IpcMode", "Valid") => n.is_empty() || matches!(n, "none" | "private" | "host" | "shareable") || is_container,
        ("container.UsernsMode" | "container.UTSMode", "IsHost") => n == "host",
        ("container.UsernsMode" | "container.UTSMode", "IsPrivate") => n != "host",
        ("container.UsernsMode" | "container.UTSMode", "Valid") => n.is_empty() || n == "host",
        ("container.CgroupSpec", "Valid") => n.is_empty() || is_container,
        ("container.PidMode", "IsPrivate") => n != "host" && !is_container,
        ("container.PidMode", "IsHost") => n == "host",
        ("container.PidMode", "Valid") => n.is_empty() || n == "host" || container_id(n).is_some_and(|id| !id.is_empty()),
        _ => return Err(Refused::Unsupported),
    };
    Ok(Value::Bool(value))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(text: &str) -> Value {
        addr_value(super::super::gotype::parse_addr(text))
    }

    fn call_ok(type_name: &str, name: &str, receiver: &Value, args: &[Value]) -> String {
        call(type_name, name, receiver, args).unwrap().template_print()
    }

    /// What Go 1.27 printed for the same calls.
    #[test]
    fn methods_answer_as_their_go_sources_do() {
        let d = text("time.Duration", Data::Duration(90 * 60_000_000_000 + 1_500_000_000));
        let minute = text("time.Duration", Data::Duration(60_000_000_000));
        assert_eq!(["Hours", "Minutes", "Seconds"].map(|m| call_ok("time.Duration", m, &d, &[])), ["1.5004166666666667", "90.025", "5401.5"]);
        assert_eq!(call_ok("time.Duration", "Round", &d, std::slice::from_ref(&minute)), "1h30m0s");
        assert_eq!(call_ok("time.Duration", "Truncate", &d, std::slice::from_ref(&minute)), "1h30m0s");
        let gw = addr("10.0.0.1");
        assert_eq!(["Is4", "Is6", "IsPrivate", "IsLoopback", "IsGlobalUnicast", "BitLen", "Next", "StringExpanded"].map(|m| call_ok("netip.Addr", m, &gw, &[])), ["true", "false", "true", "false", "true", "32", "10.0.0.2", "10.0.0.1"]);
        let v6 = addr("fe80::1%eth0");
        assert_eq!(["Is6", "IsLinkLocalUnicast", "Zone", "StringExpanded", "Prev"].map(|m| call_ok("netip.Addr", m, &v6, &[])), ["true", "true", "eth0", "fe80:0000:0000:0000:0000:0000:0000:0001%eth0", "fe80::%eth0"]);
        assert_eq!(call_ok("netip.Addr", "Prefix", &gw, &[Value::Int(8)]), "10.0.0.0/8");
        assert_eq!(call("netip.Addr", "Prefix", &gw, &[Value::Int(33)]).unwrap_err(), Refused::Failed("prefix length 33 too large for IPv4".to_owned()));
        assert_eq!(call_ok("netip.Addr", "As4", &addr("::ffff:10.0.0.1"), &[]), "[10 0 0 1]");
        let subnet = text("netip.Prefix", Data::Prefix(super::super::gotype::parse_prefix("10.0.0.7/24")));
        assert_eq!(["Bits", "Masked", "Addr", "IsSingleIP"].map(|m| call_ok("netip.Prefix", m, &subnet, &[])), ["24", "10.0.0.0/24", "10.0.0.7", "false"]);
        assert_eq!(call_ok("netip.Prefix", "Contains", &subnet, std::slice::from_ref(&gw)), "true");
        let port = text("network.Port", Data::Port(Some((80, "tcp".to_owned()))));
        assert_eq!(["Num", "Port", "Proto", "Range"].map(|m| call_ok("network.Port", m, &port, &[])), ["80", "80", "tcp", "80/tcp"]);
        let mode = text("fs.FileMode", Data::Mode(0o755 | (1 << 31)));
        assert_eq!(["IsDir", "IsRegular", "Perm", "Type"].map(|m| call_ok("fs.FileMode", m, &mode, &[])), ["true", "false", "-rwxr-xr-x", "d---------"]);
        let digest = Value::str(format!("sha256:{}", "a".repeat(64)));
        assert_eq!(["Algorithm", "Validate"].map(|m| call_ok("digest.Digest", m, &digest, &[])), ["sha256", "<nil>"]);
        assert_eq!(call_ok("digest.Digest", "Validate", &Value::str("sha256:ab"), &[]), "invalid checksum digest length");
        assert_eq!(call("digest.Digest", "Algorithm", &Value::str(""), &[]).unwrap_err(), Refused::Failed("no ':' separator in digest \"\"".to_owned()));
        let net = Value::str("container:web");
        assert_eq!(["IsContainer", "ConnectedContainer", "IsPrivate", "NetworkName", "IsUserDefined"].map(|m| call_ok("container.NetworkMode", m, &net, &[])), ["true", "web", "false", "container", "false"]);
        assert_eq!(call_ok("container.NetworkMode", "NetworkName", &Value::str("c4net"), &[]), "c4net");
    }
}
