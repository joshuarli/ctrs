//! Engine answers as Docker CLI 29.10.0 holds them: `json.Unmarshal` into
//! the Go types of [`gotypes`](super::gotypes), so that a template prints
//! them as Go's `fmt` and `text/template` print those types, and `json`
//! encodes them as `encoding/json` encodes them: fields in declaration
//! order with their JSON names, `omitempty` and `omitzero` applied,
//! embedded structs inlined, map keys sorted, and fields the type lacks
//! dropped.

use std::rc::Rc;

use super::gotime::Time;
use super::gotypes::TYPES;
use super::value::{Marshal, Missing, Object, Value};

/// What Go's `fmt` prints for a pointer below the top level: an address,
/// which differs from run to run in Docker too.
pub const ADDRESS: &str = "0xc000010000";

pub struct Type {
    pub name: &'static str,
    pub kind: Kind,
    /// The exported methods `text/template` finds on an addressable value
    /// of the type.
    pub methods: &'static [Method],
}

impl Type {
    pub const fn new(name: &'static str, kind: Kind) -> Type {
        Type { name, kind, methods: &[] }
    }

    pub const fn methods(self, methods: &'static [Method]) -> Type {
        Type { methods, ..self }
    }
}

/// A method's Go signature, by type names.
#[derive(Clone, Copy, Debug)]
pub struct Method {
    pub name: &'static str,
    pub params: &'static [&'static str],
    pub results: &'static [&'static str],
    /// Only the pointer type has the method.
    pub pointer: bool,
}

impl Method {
    pub const fn new(name: &'static str, params: &'static [&'static str], results: &'static [&'static str]) -> Method {
        Method { name, params, results, pointer: false }
    }

    pub const fn pointer(self) -> Method {
        Method { pointer: true, ..self }
    }
}

#[derive(Clone, Copy)]
pub enum Kind {
    Bool,
    Int,
    Uint,
    Str,
    /// `interface{}`: what `json.Unmarshal` makes of any JSON.
    Any,
    Struct(&'static [Field]),
    Ptr(u16),
    Slice(u16),
    Array(u16, usize),
    /// `map[KEY]ELEM`.
    Map(u16, u16),
    Special(Special),
}

/// The types that print through `String` and encode through
/// `MarshalText` or `MarshalJSON`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Special {
    Time,
    Duration,
    Addr,
    Prefix,
    Port,
    HardwareAddr,
    FileMode,
}

#[derive(Clone, Copy)]
pub struct Field {
    pub name: &'static str,
    pub json: &'static str,
    pub ty: u16,
    pub omit: Omit,
    pub embedded: bool,
}

/// A field's `omitempty` or `omitzero` tag option, or its `json:"-"`.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Omit {
    Never,
    Empty,
    Zero,
    /// Never encoded nor decoded.
    Always,
}

impl Field {
    pub const fn new(name: &'static str, json: &'static str, ty: u16) -> Field {
        Field { name, json, ty, omit: Omit::Never, embedded: false }
    }

    /// An embedded struct, whose fields are promoted and inlined.
    pub const fn embedded(name: &'static str, ty: u16) -> Field {
        Field { name, json: "", ty, omit: Omit::Never, embedded: true }
    }

    pub const fn omitempty(self) -> Field {
        Field { omit: Omit::Empty, ..self }
    }

    pub const fn omitzero(self) -> Field {
        Field { omit: Omit::Zero, ..self }
    }

    pub const fn ignored(self) -> Field {
        Field { omit: Omit::Always, ..self }
    }
}

/// A typed value the plain [`Value`] kinds do not hold.
pub enum Go {
    /// A pointer of type `ty`, nil or not.
    Ptr(u16, Option<Value>),
    /// A map whose keys are not strings (`map[network.Port]…`), in the
    /// order `fmt` prints them.
    Keyed(u16, Vec<(String, Value)>),
    /// A value of a type with its own `String` and JSON encoding.
    Text(Text),
}

pub struct Text {
    /// The Go type, as errors name it.
    pub type_name: &'static str,
    /// The value itself, which the type's methods read.
    pub data: Data,
    /// What `String` returns.
    pub display: String,
    /// What `MarshalJSON` or `MarshalText` gives, as a value.
    pub json: Value,
    /// `omitempty`'s test, for the types that are not structs.
    pub empty: bool,
    /// `IsZero`, for `omitzero`.
    pub zero: bool,
    /// `text/template`'s truth.
    pub truth: bool,
}

/// The value a [`Text`] holds.
#[derive(Clone, Debug)]
pub enum Data {
    Time(Time),
    /// `time.Duration`, nanoseconds.
    Duration(i64),
    /// `fs.FileMode`.
    Mode(u32),
    /// `netip.Addr`; `None` is the zero, invalid address.
    Addr(Option<Addr>),
    /// `netip.Prefix`: an address and a prefix length.
    Prefix(Option<(Addr, u8)>),
    /// `network.Port`: the number and protocol.
    Port(Option<(u16, String)>),
    /// `network.PortRange`: the first and last numbers and the protocol.
    PortRange(Option<(u16, u16, String)>),
    /// `*time.Location`.
    Location(super::gotime::Loc),
    /// `network.HardwareAddr`; `None` is nil.
    Mac(Option<Vec<u8>>),
    /// `[]byte`; `None` is nil.
    Bytes(Option<Vec<u8>>),
    /// `time.Month`, from 1.
    Month(u32),
    /// `time.Weekday`, Sunday being 0.
    Weekday(u32),
}

/// A `netip.Addr`: IPv4, or IPv6 with a zone.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Addr {
    pub ip: std::net::IpAddr,
    pub zone: String,
}

impl Addr {
    /// `Addr.String`: dotted IPv4, RFC 5952 IPv6 (`::ffff:1.2.3.4` for a
    /// mapped IPv4), and any zone.
    pub fn display(&self) -> String {
        if self.zone.is_empty() { self.ip.to_string() } else { format!("{}%{}", self.ip, self.zone) }
    }
}

impl Text {
    /// The value of a type that prints and encodes through its methods.
    pub fn new(type_name: &'static str, data: Data) -> Text {
        let (display, json, empty, zero, truth) = match &data {
            Data::Time(t) => (t.display(), Value::Str(t.rfc3339_nano()), false, t.is_zero(), true),
            Data::Duration(ns) => (super::units::duration_string(*ns), Value::Number(ns.to_string()), *ns == 0, *ns == 0, *ns != 0),
            Data::Mode(mode) => (file_mode(*mode), Value::Number(mode.to_string()), *mode == 0, *mode == 0, *mode != 0),
            Data::Addr(addr) => match addr {
                Some(a) => (a.display(), Value::Str(a.display()), false, false, true),
                None => ("invalid IP".to_owned(), Value::str(""), false, true, true),
            },
            Data::Prefix(prefix) => match prefix {
                Some((a, bits)) => (format!("{}/{bits}", a.display()), Value::Str(format!("{}/{bits}", a.display())), false, false, true),
                None => ("invalid Prefix".to_owned(), Value::str(""), false, true, true),
            },
            Data::Port(port) => match port {
                Some((num, proto)) => (format!("{num}/{proto}"), Value::Str(format!("{num}/{proto}")), false, false, true),
                None => ("invalid port".to_owned(), Value::str(""), false, true, true),
            },
            Data::PortRange(range) => match range {
                Some((start, end, proto)) => {
                    let text = if start == end { format!("{start}/{proto}") } else { format!("{start}-{end}/{proto}") };
                    (text.clone(), Value::Str(text), false, false, true)
                }
                None => ("invalid port range".to_owned(), Value::str(""), false, true, true),
            },
            Data::Location(loc) => (super::gotime::location_name(*loc), Value::Map(Vec::new()), false, false, true),
            Data::Mac(mac) => {
                let bytes = mac.as_deref().unwrap_or_default();
                let text = bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":");
                (text.clone(), Value::Str(text), bytes.is_empty(), mac.is_none(), !bytes.is_empty())
            }
            Data::Bytes(data) => {
                let bytes = data.as_deref().unwrap_or_default();
                let display = format!("[{}]", bytes.iter().map(u8::to_string).collect::<Vec<_>>().join(" "));
                let json = if data.is_none() { Value::Nil } else { Value::Str(super::base64::encode(bytes, super::base64::Alphabet::Standard)) };
                (display, json, bytes.is_empty(), data.is_none(), !bytes.is_empty())
            }
            Data::Month(m) => (super::gotime::month_name(*m), Value::Int(i64::from(*m)), *m == 0, *m == 0, *m != 0),
            Data::Weekday(d) => (super::gotime::weekday_name(*d), Value::Int(i64::from(*d)), *d == 0, *d == 0, *d != 0),
        };
        Text { type_name, data, display, json, empty, zero, truth }
    }
}

impl Go {
    pub fn type_name(&self) -> &'static str {
        match self {
            Go::Ptr(ty, _) | Go::Keyed(ty, _) => TYPES[*ty as usize].name,
            Go::Text(t) => t.type_name,
        }
    }

    pub fn truthy(&self) -> bool {
        match self {
            Go::Ptr(_, target) => target.is_some(),
            Go::Keyed(_, entries) => !entries.is_empty(),
            Go::Text(t) => t.truth,
        }
    }

    /// What `fmt.Sprint` prints; `top` is depth 0.
    pub fn print_into(&self, out: &mut String, top: bool) {
        match self {
            Go::Ptr(_, None) => out.push_str("<nil>"),
            Go::Ptr(_, Some(target)) => {
                if let Value::Object(o) = target
                    && let Some(display) = &o.display
                {
                    out.push_str(display);
                    return;
                }
                let composite = matches!(target, Value::Object(_) | Value::List(_) | Value::Map(_) | Value::NilSlice | Value::NilMap) || matches!(target, Value::Go(g) if matches!(**g, Go::Keyed(..)));
                if top && composite {
                    out.push('&');
                    target.print_into(out, false);
                } else {
                    out.push_str(ADDRESS);
                }
            }
            Go::Keyed(_, entries) => {
                out.push_str("map[");
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(' ');
                    }
                    out.push_str(k);
                    out.push(':');
                    v.print_into(out, false);
                }
                out.push(']');
            }
            Go::Text(t) => out.push_str(&t.display),
        }
    }

    /// What a template action prints: `text/template`'s `printableValue`
    /// follows a pointer first.
    pub fn template_print(&self) -> String {
        match self {
            Go::Ptr(_, Some(target)) => target.template_print(),
            other => {
                let mut out = String::new();
                other.print_into(&mut out, true);
                out
            }
        }
    }

    /// The value `encoding/json` encodes.
    pub fn json_value(&self) -> Value {
        match self {
            Go::Ptr(_, None) => Value::Nil,
            Go::Ptr(_, Some(target)) => target.clone(),
            Go::Keyed(_, entries) => {
                let mut sorted = entries.clone();
                sorted.sort_by(|a, b| a.0.cmp(&b.0));
                Value::Map(sorted)
            }
            Go::Text(t) => t.json.clone(),
        }
    }

    /// The element of a pointer, for field lookups through it.
    pub fn target(&self) -> Option<&Value> {
        match self {
            Go::Ptr(_, target) => target.as_ref(),
            Go::Keyed(..) | Go::Text(_) => None,
        }
    }
}

fn go(value: Go) -> Value {
    Value::Go(Rc::new(value))
}

/// The value of Go type `ty` that `json.Unmarshal` leaves for `raw`, a
/// value the engine sent (`None` when it sent none). A JSON value of the
/// wrong kind gives the type's zero value.
pub fn typed(raw: Option<&Value>, ty: u16) -> Value {
    let t = &TYPES[ty as usize];
    let raw = raw.filter(|v| !matches!(v, Value::Nil | Value::Unset));
    match t.kind {
        Kind::Bool => Value::Bool(matches!(raw, Some(Value::Bool(true)))),
        Kind::Int | Kind::Uint => match raw {
            Some(Value::Number(n)) => Value::Number(n.clone()),
            Some(Value::Int(i)) => Value::Int(*i),
            _ => Value::Int(0),
        },
        Kind::Str => Value::Str(raw.map(|v| v.text().to_owned()).unwrap_or_default()),
        Kind::Any => raw.map_or(Value::Nil, any),
        Kind::Struct(fields) => structure(ty, fields, raw),
        Kind::Ptr(elem) => go(Go::Ptr(ty, raw.map(|r| typed(Some(r), elem)))),
        Kind::Slice(elem) if TYPES[elem as usize].name == "uint8" => bytes(ty, raw),
        Kind::Slice(elem) => match raw {
            Some(Value::List(items)) => Value::List(items.iter().map(|i| typed(Some(i), elem)).collect()),
            _ => Value::NilSlice,
        },
        Kind::Array(elem, n) => {
            let items = raw.map(Value::as_list).unwrap_or_default();
            Value::List((0..n).map(|i| typed(items.get(i), elem)).collect())
        }
        Kind::Map(key, elem) => map(ty, key, elem, raw),
        Kind::Special(s) => special(ty, s, raw),
    }
}

fn number(v: &Value) -> Option<f64> {
    match v {
        Value::Number(n) => n.parse().ok(),
        Value::Int(i) => Some(*i as f64),
        Value::Float(f) => Some(*f),
        _ => None,
    }
}

/// JSON decoded into `interface{}`: maps keyed and sorted as Go maps,
/// numbers as `float64`.
fn any(v: &Value) -> Value {
    match v {
        Value::Number(_) | Value::Int(_) | Value::Float(_) => Value::Float(number(v).unwrap_or(0.0)),
        Value::List(items) => Value::List(items.iter().map(any).collect()),
        Value::Map(entries) => Value::Map(go_map(entries.iter().map(|(k, v)| (k.clone(), any(v))))),
        other => other.clone(),
    }
}

/// A JSON object's entries as a Go map: the last of equal keys wins, and
/// keys are in sorted order.
fn go_map(entries: impl Iterator<Item = (String, Value)>) -> Vec<(String, Value)> {
    let mut map = std::collections::BTreeMap::new();
    for (k, v) in entries {
        map.insert(k, v);
    }
    map.into_iter().collect()
}

fn map(ty: u16, key: u16, elem: u16, raw: Option<&Value>) -> Value {
    let Some(Value::Map(entries)) = raw else { return Value::NilMap };
    match TYPES[key as usize].kind {
        Kind::Special(kind @ (Special::Port | Special::Prefix)) => {
            let mut keyed: Vec<(String, Value)> = Vec::new();
            for (k, v) in entries {
                let text = special(key, kind, Some(&Value::str(k.clone())));
                let Value::Go(g) = &text else { continue };
                let Go::Text(t) = &**g else { continue };
                let name = t.json.text().to_owned();
                let value = typed(Some(v), elem);
                match keyed.iter_mut().find(|(n, _)| *n == name) {
                    Some(slot) => slot.1 = value,
                    None => keyed.push((name, value)),
                }
            }
            keyed.sort_by_key(|(k, _)| key_order(kind, k));
            go(Go::Keyed(ty, keyed))
        }
        _ => Value::Map(go_map(entries.iter().map(|(k, v)| (k.clone(), typed(Some(v), elem))))),
    }
}

/// `internal/fmtsort`'s order for struct keys: their fields in turn, the
/// port number before the protocol, the address before the prefix length.
fn key_order(kind: Special, key: &str) -> (u128, u32, String) {
    match kind {
        Special::Port => {
            let (num, proto) = key.split_once('/').unwrap_or((key, ""));
            (num.parse().unwrap_or(0), 0, proto.to_owned())
        }
        _ => {
            let (addr, bits) = key.split_once('/').unwrap_or((key, ""));
            let value = match addr.parse::<std::net::IpAddr>() {
                Ok(std::net::IpAddr::V4(a)) => u128::from(u32::from(a)),
                Ok(std::net::IpAddr::V6(a)) => u128::from(a),
                Err(_) => 0,
            };
            (value, bits.parse().unwrap_or(0), String::new())
        }
    }
}

/// A Go struct of type `ty`, from a JSON object. Keys match fields as
/// `encoding/json` matches them: the field's name exactly, else ignoring
/// case; the last of several matching keys wins.
fn structure(ty: u16, fields: &'static [Field], raw: Option<&Value>) -> Value {
    let entries: &[(String, Value)] = match raw {
        Some(Value::Map(e)) => e,
        _ => &[],
    };
    let mut values = Vec::with_capacity(fields.len());
    let mut embedded = Vec::new();
    for (i, f) in fields.iter().enumerate() {
        let value = if f.embedded {
            embedded.push(i);
            typed(raw, f.ty)
        } else if f.omit == Omit::Always {
            typed(None, f.ty)
        } else {
            typed(lookup(entries, f.json, ty), f.ty)
        };
        values.push((f.name.to_owned(), value));
    }
    let json = Value::Map(json_fields(fields, &values));
    let display = stringer(TYPES[ty as usize].name, &values);
    Value::Object(Rc::new(Object { type_name: TYPES[ty as usize].name.to_owned(), fields: values, methods: Vec::new(), missing: Missing::Error, marshal: Marshal::Fields, json: Some(json), display, embedded }))
}

fn lookup<'a>(entries: &'a [(String, Value)], name: &str, ty: u16) -> Option<&'a Value> {
    let mut found = None;
    for (k, v) in entries {
        if k == name || (super::value::json_name_folds(k, name) && !json_names(ty).any(|n| n == k)) {
            found = Some(v);
        }
    }
    found
}

/// The JSON names a struct's fields answer to, its embedded structs'
/// included.
fn json_names(ty: u16) -> Box<dyn Iterator<Item = &'static str>> {
    let Kind::Struct(fields) = TYPES[ty as usize].kind else { return Box::new(std::iter::empty()) };
    Box::new(fields.iter().filter(|f| f.omit != Omit::Always).flat_map(|f| -> Box<dyn Iterator<Item = &'static str>> { if f.embedded { json_names(f.ty) } else { Box::new(std::iter::once(f.json)) } }))
}

/// The members `encoding/json` writes for a struct's fields.
fn json_fields(fields: &[Field], values: &[(String, Value)]) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    for (f, (_, value)) in fields.iter().zip(values) {
        if f.embedded {
            if let Value::Object(o) = value
                && let Some(Value::Map(inner)) = &o.json
            {
                out.extend(inner.iter().cloned());
            }
            continue;
        }
        let omitted = match f.omit {
            Omit::Never => false,
            Omit::Empty => is_empty(value),
            Omit::Zero => is_zero(value),
            Omit::Always => true,
        };
        if !omitted {
            out.push((f.json.to_owned(), value.clone()));
        }
    }
    out
}

/// `omitempty`: false, 0, "", a nil pointer or interface, and an empty
/// slice, map or string; a struct is never empty.
fn is_empty(v: &Value) -> bool {
    match v {
        Value::Bool(b) => !b,
        Value::Int(i) => *i == 0,
        Value::Float(f) => *f == 0.0,
        Value::Number(n) => n.parse::<f64>().is_ok_and(|f| f == 0.0),
        Value::Str(s) => s.is_empty(),
        Value::Nil | Value::Unset | Value::NilSlice | Value::NilMap => true,
        Value::List(l) => l.is_empty(),
        Value::Map(m) => m.is_empty(),
        Value::Go(g) => match &**g {
            Go::Ptr(_, target) => target.is_none(),
            Go::Keyed(_, entries) => entries.is_empty(),
            Go::Text(t) => t.empty,
        },
        Value::Object(_) => false,
    }
}

/// `omitzero`: the type's zero value (`IsZero` where it has one).
fn is_zero(v: &Value) -> bool {
    match v {
        Value::List(_) | Value::Map(_) => false,
        Value::Go(g) => match &**g {
            Go::Ptr(_, target) => target.is_none(),
            Go::Keyed(..) => false,
            Go::Text(t) => t.zero,
        },
        Value::Object(o) => o.fields.iter().all(|(_, v)| is_zero(v)),
        other => is_empty(other),
    }
}

/// The `String` methods of struct types Docker's types hold.
fn stringer(type_name: &str, fields: &[(String, Value)]) -> Option<String> {
    let f = |name: &str| fields.iter().find(|(n, _)| n == name).map(|(_, v)| v.sprint()).unwrap_or_default();
    match type_name {
        "blkiodev.WeightDevice" => Some(format!("{}:{}", f("Path"), f("Weight"))),
        "blkiodev.ThrottleDevice" => Some(format!("{}:{}", f("Path"), f("Rate"))),
        "units.Ulimit" => Some(format!("{}={}:{}", f("Name"), f("Soft"), f("Hard"))),
        "swarm.Version" => Some(f("Index")),
        _ => None,
    }
}

/// `[]byte`: base64 in JSON, decimal bytes when printed.
fn bytes(ty: u16, raw: Option<&Value>) -> Value {
    let data = raw.map(|v| super::base64::decode(v.text()).unwrap_or_default());
    go(Go::Text(Text::new(TYPES[ty as usize].name, Data::Bytes(data))))
}

fn special(ty: u16, kind: Special, raw: Option<&Value>) -> Value {
    let text = raw.map(|v| v.text().to_owned()).unwrap_or_default();
    let data = match kind {
        Special::Time => Data::Time(Time::parse_rfc3339(&text).unwrap_or_default()),
        Special::Duration => Data::Duration(raw.and_then(|v| v.as_i64()).unwrap_or(0)),
        Special::FileMode => Data::Mode(raw.and_then(|v| v.as_i64()).unwrap_or(0) as u32),
        Special::Addr => Data::Addr(parse_addr(&text)),
        Special::Prefix => Data::Prefix(parse_prefix(&text)),
        Special::Port => Data::Port((!text.is_empty()).then(|| {
            let (num, proto) = text.split_once('/').unwrap_or((&text, ""));
            let proto = if proto.is_empty() { "tcp".to_owned() } else { proto.to_ascii_lowercase() };
            (num.parse::<u16>().unwrap_or(0), proto)
        })),
        Special::HardwareAddr => Data::Mac(raw.map(|_| parse_mac(&text))),
    };
    go(Go::Text(Text::new(TYPES[ty as usize].name, data)))
}

/// `netip.ParsePrefix`: an address with no zone and a prefix length.
pub fn parse_prefix(text: &str) -> Option<(Addr, u8)> {
    let (addr, bits) = text.split_once('/')?;
    let addr = parse_addr(addr).filter(|a| a.zone.is_empty())?;
    let bits: u8 = bits.parse().ok().filter(|b| bits.bytes().all(|c| c.is_ascii_digit()) && !(bits.len() > 1 && bits.starts_with('0')) && *b <= if addr.ip.is_ipv4() { 32 } else { 128 })?;
    Some((addr, bits))
}

/// `netip.ParseAddr`: IPv4, or IPv6 with an optional zone.
pub fn parse_addr(text: &str) -> Option<Addr> {
    if let Ok(v4) = text.parse::<std::net::Ipv4Addr>() {
        return Some(Addr { ip: v4.into(), zone: String::new() });
    }
    let (addr, zone) = match text.split_once('%') {
        Some((a, z)) if !z.is_empty() => (a, z),
        Some(_) => return None,
        None => (text, ""),
    };
    let v6 = addr.parse::<std::net::Ipv6Addr>().ok()?;
    Some(Addr { ip: v6.into(), zone: zone.to_owned() })
}

/// `net.ParseMAC`: colon, hyphen or dotted forms.
fn parse_mac(text: &str) -> Vec<u8> {
    let hex: String = if text.contains('.') { text.split('.').collect() } else { text.split([':', '-']).collect() };
    if hex.len() % 2 != 0 || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Vec::new();
    }
    (0..hex.len()).step_by(2).filter_map(|i| u8::from_str_radix(&hex[i..i + 2], 16).ok()).collect()
}

/// `fs.FileMode.String`.
fn file_mode(mode: u32) -> String {
    const TYPES: &str = "dalTLDpSugct?";
    let mut out = String::new();
    for (i, c) in TYPES.chars().enumerate() {
        if mode & (1 << (31 - i)) != 0 {
            out.push(c);
        }
    }
    if out.is_empty() {
        out.push('-');
    }
    for (i, c) in "rwxrwxrwx".chars().enumerate() {
        out.push(if mode & (1 << (8 - i)) != 0 { c } else { '-' });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_types_print_and_encode_through_their_methods() {
        assert_eq!(file_mode(0o1777), "-rwxrwxrwx");
        assert_eq!(file_mode(0o755 | (1 << 31)), "drwxr-xr-x");
        assert_eq!(parse_addr("::ffff:10.0.0.1").map(|a| a.display()).as_deref(), Some("::ffff:10.0.0.1"));
        assert_eq!(parse_addr("fe80:0:0::1%eth0").map(|a| a.display()).as_deref(), Some("fe80::1%eth0"));
        assert_eq!(parse_prefix("10.0.0.0/24").map(|(a, b)| (a.display(), b)), Some(("10.0.0.0".to_owned(), 24)));
        assert_eq!(parse_prefix("10.0.0.0/33").map(|(a, b)| (a.display(), b)), None, "a length past the address");
        assert_eq!(parse_mac("02-42-AC-11-00-02"), vec![2, 0x42, 0xac, 0x11, 0, 2]);
        assert!(key_order(Special::Port, "80/tcp") < key_order(Special::Port, "443/tcp"));
    }
}
