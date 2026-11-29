//! Engine answers as Docker CLI 29.10.0 holds them: `json.Unmarshal` into
//! the Go types of [`gotypes`](super::gotypes), so that a template prints
//! them as Go's `fmt` and `text/template` print those types, and `json`
//! encodes them as `encoding/json` encodes them: fields in declaration
//! order with their JSON names, `omitempty` and `omitzero` applied,
//! embedded structs inlined, map keys sorted, and fields the type lacks
//! dropped.

use std::rc::Rc;

use super::gotypes::TYPES;
use super::value::{Marshal, Missing, Object, Value};

/// What Go's `fmt` prints for a pointer below the top level: an address,
/// which differs from run to run in Docker too.
pub const ADDRESS: &str = "0xc000010000";

pub struct Type {
    pub name: &'static str,
    pub kind: Kind,
}

impl Type {
    pub const fn new(name: &'static str, kind: Kind) -> Type {
        Type { name, kind }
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

/// A field's `omitempty` or `omitzero` tag option.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Omit {
    Never,
    Empty,
    Zero,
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
    pub ty: u16,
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

impl Go {
    pub fn type_name(&self) -> &'static str {
        let ty = match self {
            Go::Ptr(ty, _) | Go::Keyed(ty, _) => *ty,
            Go::Text(t) => t.ty,
        };
        TYPES[ty as usize].name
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

    /// Whether the type a nil pointer points to has the field `name`, so
    /// that `text/template` reports the nil pointer rather than the field.
    pub fn points_to_field(&self, name: &str) -> bool {
        let Go::Ptr(ty, _) = self else { return false };
        let Kind::Ptr(elem) = TYPES[*ty as usize].kind else { return false };
        has_field(elem, name)
    }
}

fn has_field(ty: u16, name: &str) -> bool {
    let Kind::Struct(fields) = TYPES[ty as usize].kind else { return false };
    fields.iter().any(|f| f.name == name || (f.embedded && has_field(f.ty, name)))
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
    Box::new(fields.iter().flat_map(|f| -> Box<dyn Iterator<Item = &'static str>> { if f.embedded { json_names(f.ty) } else { Box::new(std::iter::once(f.json)) } }))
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
    let data = raw.and_then(|v| super::base64::decode(v.text()).ok()).unwrap_or_default();
    let display = format!("[{}]", data.iter().map(u8::to_string).collect::<Vec<_>>().join(" "));
    let json = if raw.is_none() { Value::Nil } else { Value::Str(super::base64::encode(&data, super::base64::Alphabet::Standard)) };
    go(Go::Text(Text { ty, display, json, empty: data.is_empty(), zero: raw.is_none(), truth: !data.is_empty() }))
}

fn special(ty: u16, kind: Special, raw: Option<&Value>) -> Value {
    let text = raw.map(|v| v.text().to_owned()).unwrap_or_default();
    let t = match kind {
        Special::Time => {
            let time = parse_rfc3339(&text).unwrap_or_default();
            let zero = time.is_zero();
            Text { ty, display: time.display(), json: Value::Str(time.rfc3339_nano()), empty: false, zero, truth: true }
        }
        Special::Duration => {
            let ns: i64 = raw.and_then(|v| v.as_i64()).unwrap_or(0);
            Text { ty, display: super::units::duration_string(ns), json: Value::Number(ns.to_string()), empty: ns == 0, zero: ns == 0, truth: ns != 0 }
        }
        Special::FileMode => {
            let mode = raw.and_then(|v| v.as_i64()).unwrap_or(0) as u32;
            Text { ty, display: file_mode(mode), json: Value::Number(mode.to_string()), empty: mode == 0, zero: mode == 0, truth: mode != 0 }
        }
        Special::Addr => {
            let addr = parse_addr(&text);
            let (display, json) = match &addr {
                Some(a) => (a.clone(), a.clone()),
                None => ("invalid IP".to_owned(), String::new()),
            };
            Text { ty, display, json: Value::Str(json), empty: false, zero: addr.is_none(), truth: true }
        }
        Special::Prefix => {
            let prefix = text.split_once('/').and_then(|(a, bits)| Some(format!("{}/{}", parse_addr(a).filter(|a| !a.contains('%'))?, bits.parse::<u8>().ok()?)));
            let (display, json) = match &prefix {
                Some(p) => (p.clone(), p.clone()),
                None => ("invalid Prefix".to_owned(), String::new()),
            };
            Text { ty, display, json: Value::Str(json), empty: false, zero: prefix.is_none(), truth: true }
        }
        Special::Port => {
            let port = (!text.is_empty()).then(|| {
                let (num, proto) = text.split_once('/').unwrap_or((&text, ""));
                let proto = if proto.is_empty() { "tcp".to_owned() } else { proto.to_ascii_lowercase() };
                format!("{}/{proto}", num.parse::<u16>().map_or_else(|_| num.to_owned(), |n| n.to_string()))
            });
            let (display, json) = match &port {
                Some(p) => (p.clone(), p.clone()),
                None => ("invalid port".to_owned(), String::new()),
            };
            Text { ty, display, json: Value::Str(json), empty: false, zero: port.is_none(), truth: true }
        }
        Special::HardwareAddr => {
            let mac = parse_mac(&text);
            let display = mac.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(":");
            Text { ty, json: Value::Str(display.clone()), display, empty: mac.is_empty(), zero: raw.is_none(), truth: !mac.is_empty() }
        }
    };
    go(Go::Text(t))
}

/// `netip.ParseAddr`, as `Addr.String` prints it: dotted IPv4, RFC 5952
/// IPv6 (`::ffff:1.2.3.4` for a mapped IPv4), and any zone.
fn parse_addr(text: &str) -> Option<String> {
    if let Ok(v4) = text.parse::<std::net::Ipv4Addr>() {
        return Some(v4.to_string());
    }
    let (addr, zone) = match text.split_once('%') {
        Some((a, z)) if !z.is_empty() => (a, Some(z)),
        Some(_) => return None,
        None => (text, None),
    };
    let v6 = addr.parse::<std::net::Ipv6Addr>().ok()?;
    Some(match zone {
        Some(z) => format!("{v6}%{z}"),
        None => v6.to_string(),
    })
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

/// A `time.Time` as `time.Parse(time.RFC3339, …)` leaves it.
#[derive(Clone)]
struct Time {
    /// Seconds since 0001-01-01 00:00:00 UTC.
    seconds: i64,
    nanos: u32,
    /// The offset east of UTC, and whether the text said `Z`.
    offset: i32,
    utc: bool,
}

impl Default for Time {
    /// Go's zero `time.Time`: 0001-01-01 00:00:00 UTC.
    fn default() -> Time {
        Time { seconds: 0, nanos: 0, offset: 0, utc: true }
    }
}

impl Time {
    fn is_zero(&self) -> bool {
        self.seconds == 0 && self.nanos == 0
    }

    /// `Time.String`: `2006-01-02 15:04:05.999999999 -0700 MST`.
    fn display(&self) -> String {
        let (date, clock) = self.civil();
        let zone = self.zone_name();
        let sign = if self.offset < 0 { '-' } else { '+' };
        let off = self.offset.abs();
        format!("{date} {clock}{} {sign}{:02}{:02} {zone}", self.fraction(), off / 3600, (off / 60) % 60)
    }

    /// `time.RFC3339Nano`, as `MarshalJSON` writes it.
    fn rfc3339_nano(&self) -> String {
        let (date, clock) = self.civil();
        let zone = if self.offset == 0 {
            "Z".to_owned()
        } else {
            let off = self.offset.abs();
            format!("{}{:02}:{:02}", if self.offset < 0 { '-' } else { '+' }, off / 3600, (off / 60) % 60)
        };
        format!("{date}T{clock}{}{zone}", self.fraction())
    }

    fn fraction(&self) -> String {
        if self.nanos == 0 {
            return String::new();
        }
        let text = format!("{:09}", self.nanos);
        format!(".{}", text.trim_end_matches('0'))
    }

    /// The date and clock in the time's own offset.
    fn civil(&self) -> (String, String) {
        let local = self.seconds + i64::from(self.offset);
        let days = local.div_euclid(86_400);
        let secs = local.rem_euclid(86_400);
        let (y, m, d) = civil_from_days(days - DAYS_TO_1970);
        (format!("{y:04}-{m:02}-{d:02}"), format!("{:02}:{:02}:{:02}", secs / 3600, (secs / 60) % 60, secs % 60))
    }

    /// `Z` is UTC; an offset the local zone has at that instant takes the
    /// local zone's name, as `time.Parse` does; any other is named by the
    /// offset itself.
    fn zone_name(&self) -> String {
        if self.utc {
            return "UTC".to_owned();
        }
        if let Some(local) = super::format::localtime(self.seconds - SECONDS_TO_1970)
            && local.offset == i64::from(self.offset)
            && !local.zone.is_empty()
        {
            return local.zone;
        }
        let off = self.offset.abs();
        let sign = if self.offset < 0 { '-' } else { '+' };
        if off % 3600 == 0 { format!("{sign}{:02}", off / 3600) } else { format!("{sign}{:02}{:02}", off / 3600, (off / 60) % 60) }
    }
}

/// Days from 0001-01-01 to 1970-01-01.
const DAYS_TO_1970: i64 = 719_162;
const SECONDS_TO_1970: i64 = DAYS_TO_1970 * 86_400;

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

/// `YYYY-MM-DDTHH:MM:SS[.fraction](Z|±HH:MM)`.
fn parse_rfc3339(text: &str) -> Option<Time> {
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
    let (offset, utc) = match b.get(at)? {
        b'Z' | b'z' if at + 1 == b.len() => (0, true),
        sign @ (b'+' | b'-') if at + 6 == b.len() && b[at + 3] == b':' => {
            let off = (num(at + 1, 2)? * 3600 + num(at + 4, 2)? * 60) as i32;
            (if *sign == b'-' { -off } else { off }, false)
        }
        _ => return None,
    };
    let days = super::units::days_from_civil(y, mo, d) + DAYS_TO_1970;
    let seconds = days * 86_400 + h * 3600 + mi * 60 + s - i64::from(offset);
    Some(Time { seconds, nanos, offset, utc })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn go_types_print_and_encode_through_their_methods() {
        assert_eq!(file_mode(0o1777), "-rwxrwxrwx");
        assert_eq!(file_mode(0o755 | (1 << 31)), "drwxr-xr-x");
        let t = parse_rfc3339("2023-11-14T22:13:20.120Z").unwrap();
        assert_eq!((t.display(), t.rfc3339_nano()), ("2023-11-14 22:13:20.12 +0000 UTC".to_owned(), "2023-11-14T22:13:20.12Z".to_owned()));
        assert_eq!(Time::default().display(), "0001-01-01 00:00:00 +0000 UTC");
        assert_eq!(Time::default().rfc3339_nano(), "0001-01-01T00:00:00Z");
        assert_eq!(parse_addr("::ffff:10.0.0.1").as_deref(), Some("::ffff:10.0.0.1"));
        assert_eq!(parse_addr("fe80:0:0::1%eth0").as_deref(), Some("fe80::1%eth0"));
        assert_eq!(parse_mac("02-42-AC-11-00-02"), vec![2, 0x42, 0xac, 0x11, 0, 2]);
        assert!(key_order(Special::Port, "80/tcp") < key_order(Special::Port, "443/tcp"));
    }
}
