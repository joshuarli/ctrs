//! Go's `fmt` for values of Docker's Go types (`printValue`, `fmtPointer`,
//! `handleMethods`): structs, pointers, slices and maps under any verb,
//! the field names `%+v` prints, the Go syntax `%#v` prints, and `%p`, by
//! the types `gotypes.rs` describes. Scalars are formatted by the caller's
//! `fmt` port, which this module calls back for each one.
//!
//! An address Go would print is [`ADDRESS`]. `%#v` of a `netip` or port
//! value prints its unexported fields as Go 1.27 lays them out.

use std::fmt::Write;

use super::gotype::{Data, Go, Kind, Special, ADDRESS};
use super::gotypes::TYPES;
use super::template::go_quote;
use super::value::Value;

/// Formats one scalar: a verb, the value, its Go type name, the flags, the
/// width and the precision.
pub type Scalar<'a> = &'a dyn Fn(char, &Value, &str, &str, Option<usize>, Option<usize>) -> String;

/// `arg` printed with `verb` when it needs its Go type to be printed: a
/// struct, pointer, slice, array, map or interface under any verb but a
/// plain `%v`, any value under `%#v`, and a pointer, slice or map under
/// `%p`. `None` leaves the argument to the scalar formatter.
pub fn print(arg: &Value, ty: &str, verb: char, flags: &str, width: Option<usize>, precision: Option<usize>, scalar: Scalar<'_>) -> Option<String> {
    let index = type_index(ty)?;
    let sharp_v = verb == 'v' && flags.contains('#');
    let plus_v = verb == 'v' && flags.contains('+');
    let composite = matches!(TYPES[index as usize].kind, Kind::Struct(_) | Kind::Ptr(_) | Kind::Array(..) | Kind::Map(..) | Kind::Any) || matches!(TYPES[index as usize].kind, Kind::Slice(elem) if TYPES[elem as usize].name != "uint8");
    if verb == 'p' {
        return pointer_kind(index).then(|| address(arg, index).map_or_else(|| "0x0".to_owned(), str::to_owned));
    }
    if !sharp_v && !(composite && (verb != 'v' || plus_v || width.is_some())) {
        return None;
    }
    let flags: String = if verb == 'v' { flags.chars().filter(|c| !matches!(c, '+' | '#')).collect() } else { flags.to_owned() };
    let mut printer = Printer { verb, plus_v, sharp_v, erroring: false, flags: &flags, width, precision, scalar, out: String::new() };
    printer.value(arg, Some(index), 0);
    Some(printer.out)
}

/// The index in `TYPES` of the type named `name`.
fn type_index(name: &str) -> Option<u16> {
    TYPES.iter().position(|t| t.name == name).and_then(|i| u16::try_from(i).ok())
}

fn pointer_kind(index: u16) -> bool {
    matches!(TYPES[index as usize].kind, Kind::Ptr(_) | Kind::Slice(_) | Kind::Map(..))
}

/// The address a pointer, slice or map value has; `None` when it is nil.
fn address(value: &Value, index: u16) -> Option<&'static str> {
    let nil = match (&TYPES[index as usize].kind, value) {
        (_, Value::Nil | Value::Unset | Value::NilSlice | Value::NilMap) => true,
        (_, Value::Go(g)) => matches!(**g, Go::Ptr(_, None)) || matches!(&**g, Go::Text(t) if matches!(t.data, Data::Bytes(None) | Data::Mac(None))),
        _ => false,
    };
    (!nil).then_some(ADDRESS)
}

struct Printer<'a> {
    verb: char,
    plus_v: bool,
    sharp_v: bool,
    /// Printing a bad verb's argument, when Go calls no `String` method.
    erroring: bool,
    flags: &'a str,
    /// Go's width, which pads each value of a composite, not the composite.
    width: Option<usize>,
    precision: Option<usize>,
    scalar: Scalar<'a>,
    out: String,
}

impl Printer<'_> {
    fn scalar(&mut self, value: &Value, type_name: &str) {
        let text = (self.scalar)(self.verb, value, type_name, self.flags, self.width, self.precision);
        self.out.push_str(&super::template::pad(&text, self.width, self.flags));
    }

    /// A leaf this printer formats itself, padded as Go pads one.
    fn leaf(&mut self, text: &str) {
        self.out.push_str(&super::template::pad(text, self.width, self.flags));
    }

    /// `badVerb` for a value printed at depth 0 with `%v`.
    fn bad_verb(&mut self, value: &Value, index: u16) {
        let mut shown = Printer { verb: 'v', plus_v: false, sharp_v: false, erroring: true, flags: "", width: self.width, precision: None, scalar: self.scalar, out: String::new() };
        shown.value(value, Some(index), 0);
        let _ = write!(self.out, "%!{}({}={})", self.verb, TYPES[index as usize].name, shown.out);
    }

    /// `printValue` of `value`, whose Go type is `index` (`None` for the
    /// dynamic value of an `interface{}`).
    fn value(&mut self, value: &Value, index: Option<u16>, depth: usize) {
        let Some(index) = index else { return self.dynamic(value) };
        let t = &TYPES[index as usize];
        if !self.sharp_v
            && !self.erroring
            && matches!(self.verb, 'v' | 's' | 'x' | 'X' | 'q')
            && let Some(text) = stringer(value)
        {
            return self.scalar(&Value::Str(text), "string");
        }
        match t.kind {
            Kind::Bool => self.scalar(value, t.name),
            Kind::Int if self.sharp_v => self.leaf(&integer(value).to_string()),
            Kind::Uint if self.sharp_v => self.leaf(&format!("{:#x}", integer(value))),
            Kind::Int | Kind::Uint => self.scalar(value, t.name),
            Kind::Str if self.sharp_v => self.leaf(&go_quote(value.text())),
            Kind::Str => self.scalar(value, t.name),
            Kind::Any => match value {
                Value::Nil | Value::Unset => self.leaf(if self.sharp_v { "interface {}(nil)" } else { "<nil>" }),
                other => self.dynamic(other),
            },
            Kind::Struct(fields) => {
                let built;
                let value = match value {
                    Value::Go(g) => match &**g {
                        Go::Text(text) if let Data::Location(loc) = &text.data => {
                            built = location(loc);
                            &built
                        }
                        _ => value,
                    },
                    _ => value,
                };
                let Value::Object(object) = value else { return self.scalar(value, t.name) };
                if self.sharp_v {
                    self.out.push_str(t.name);
                }
                self.out.push('{');
                for (i, (field, (name, field_value))) in fields.iter().zip(&object.fields).enumerate() {
                    if i > 0 {
                        self.out.push_str(if self.sharp_v { ", " } else { " " });
                    }
                    if self.plus_v || self.sharp_v {
                        let _ = write!(self.out, "{name}:");
                    }
                    self.value(field_value, Some(field.ty), depth + 1);
                }
                self.out.push('}');
            }
            Kind::Ptr(elem) => {
                let target = match value {
                    Value::Go(g) => match &**g {
                        Go::Ptr(_, target) => target.as_ref(),
                        _ => Some(value),
                    },
                    Value::Nil | Value::Unset => None,
                    other => Some(other),
                };
                match target {
                    Some(target) if depth == 0 && matches!(TYPES[elem as usize].kind, Kind::Struct(_) | Kind::Slice(_) | Kind::Array(..) | Kind::Map(..)) => {
                        self.out.push('&');
                        self.value(target, Some(elem), depth + 1);
                    }
                    _ => self.pointer(value, index, target.is_some()),
                }
            }
            Kind::Slice(elem) | Kind::Array(elem, _) if TYPES[elem as usize].name == "uint8" => {
                if self.sharp_v {
                    self.bytes_syntax(value, t.name);
                } else {
                    self.scalar(value, t.name);
                }
            }
            Kind::Slice(elem) | Kind::Array(elem, _) => {
                if self.sharp_v {
                    self.out.push_str(t.name);
                    if matches!(value, Value::NilSlice | Value::Nil) {
                        self.out.push_str("(nil)");
                        return;
                    }
                }
                self.out.push(if self.sharp_v { '{' } else { '[' });
                for (i, item) in value.as_list().iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(if self.sharp_v { ", " } else { " " });
                    }
                    self.value(item, Some(elem), depth + 1);
                }
                self.out.push(if self.sharp_v { '}' } else { ']' });
            }
            Kind::Map(key, elem) => self.map(value, index, key, elem, depth),
            Kind::Special(special) if self.sharp_v => {
                let mut shown = String::new();
                std::mem::swap(&mut self.out, &mut shown);
                self.special_syntax(value, special, t.name);
                std::mem::swap(&mut self.out, &mut shown);
                self.leaf(&shown);
            }
            Kind::Special(_) if self.erroring || !matches!(self.verb, 'v' | 's' | 'x' | 'X' | 'q') => self.internals(value, t.name),
            Kind::Special(_) => self.scalar(value, t.name),
        }
    }

    /// An `interface{}`'s value, by the type `json.Unmarshal` gave it,
    /// which holds no pointer.
    fn dynamic(&mut self, value: &Value) {
        match value {
            Value::Nil | Value::Unset => self.leaf(if self.sharp_v { "interface {}(nil)" } else { "<nil>" }),
            Value::Bool(_) => self.scalar(value, "bool"),
            Value::Float(_) | Value::Number(_) | Value::Int(_) if self.sharp_v => self.scalar_v(value, "float64"),
            Value::Float(_) | Value::Number(_) | Value::Int(_) => self.scalar(value, "float64"),
            Value::Str(s) if self.sharp_v => self.leaf(&go_quote(s)),
            Value::Str(_) => self.scalar(value, "string"),
            Value::List(items) => {
                if self.sharp_v {
                    self.out.push_str("[]interface {}");
                }
                self.out.push(if self.sharp_v { '{' } else { '[' });
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(if self.sharp_v { ", " } else { " " });
                    }
                    self.dynamic(item);
                }
                self.out.push(if self.sharp_v { '}' } else { ']' });
            }
            Value::Map(entries) => {
                self.out.push_str(if self.sharp_v { "map[string]interface {}{" } else { "map[" });
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        self.out.push_str(if self.sharp_v { ", " } else { " " });
                    }
                    if self.sharp_v {
                        self.out.push_str(&go_quote(k));
                    } else {
                        self.scalar(&Value::Str(k.clone()), "string");
                    }
                    self.out.push(':');
                    self.dynamic(v);
                }
                self.out.push(if self.sharp_v { '}' } else { ']' });
            }
            other => self.scalar(other, "interface {}"),
        }
    }

    /// A float64 under `%#v`, which Go prints as `%g` does.
    fn scalar_v(&mut self, value: &Value, type_name: &str) {
        let text = (self.scalar)('v', value, type_name, "", None, None);
        self.out.push_str(&text);
    }

    /// `fmtPointer`, for a pointer not followed at this depth.
    fn pointer(&mut self, value: &Value, index: u16, set: bool) {
        let name = TYPES[index as usize].name;
        match self.verb {
            'v' if self.sharp_v => self.leaf(&format!("({name})({})", if set { ADDRESS } else { "nil" })),
            'v' => self.leaf(if set { ADDRESS } else { "<nil>" }),
            'b' | 'o' | 'd' | 'x' | 'X' => {
                let at = if set { i64::from_str_radix(ADDRESS.trim_start_matches("0x"), 16).unwrap_or(0) } else { 0 };
                self.scalar(&Value::Int(at), "uintptr");
            }
            _ => self.bad_verb(value, index),
        }
    }

    fn map(&mut self, value: &Value, index: u16, key: u16, elem: u16, depth: usize) {
        let name = TYPES[index as usize].name;
        let entries: Vec<(Value, &Value)> = match value {
            Value::Map(entries) => entries.iter().map(|(k, v)| (Value::Str(k.clone()), v)).collect(),
            Value::Go(g) => match &**g {
                Go::Keyed(_, entries) => entries.iter().map(|(k, v)| (super::gotype::typed(Some(&Value::Str(k.clone())), key), v)).collect(),
                _ => Vec::new(),
            },
            _ => Vec::new(),
        };
        if self.sharp_v {
            self.out.push_str(name);
            if matches!(value, Value::NilMap | Value::Nil) {
                self.out.push_str("(nil)");
                return;
            }
            self.out.push('{');
        } else {
            self.out.push_str("map[");
        }
        for (i, (k, v)) in entries.iter().enumerate() {
            if i > 0 {
                self.out.push_str(if self.sharp_v { ", " } else { " " });
            }
            self.value(k, Some(key), depth + 1);
            self.out.push(':');
            self.value(v, Some(elem), depth + 1);
        }
        self.out.push(if self.sharp_v { '}' } else { ']' });
    }

    /// `%#v` of a `[]byte`-kind value: `TYPE{0x1, 0x2}`, or `TYPE(nil)`,
    /// which an empty hardware address is, as moby's `UnmarshalText`
    /// leaves it.
    fn bytes_syntax(&mut self, value: &Value, name: &str) {
        let bytes = match value {
            Value::Go(g) => match &**g {
                Go::Text(t) => match &t.data {
                    Data::Mac(Some(b)) if b.is_empty() => None,
                    Data::Bytes(b) | Data::Mac(b) => b.clone(),
                    _ => None,
                },
                _ => None,
            },
            _ => None,
        };
        match bytes {
            None => {
                let _ = write!(self.out, "{name}(nil)");
            }
            Some(bytes) => {
                let shown: Vec<String> = bytes.iter().map(|b| format!("{b:#x}")).collect();
                let _ = write!(self.out, "{name}{{{}}}", shown.join(", "));
            }
        }
    }

    /// The unexported fields of a type with its own methods, as Go prints
    /// them when it calls no method: `time.Time`'s wall, ext and location,
    /// a `netip` address's halves and handle, a port's number and handle,
    /// the numbers a duration or file mode holds, a hardware address's
    /// bytes.
    fn internals(&mut self, value: &Value, name: &str) {
        let Value::Go(g) = value else { return self.scalar(value, name) };
        let Go::Text(t) = &**g else { return self.scalar(value, name) };
        match &t.data {
            Data::Time(time) => {
                self.out.push('{');
                self.scalar(&Value::Int(i64::from(time.nanosecond())), "uint64");
                self.out.push(' ');
                self.scalar(&Value::Int(time.seconds_since_year_one()), "int64");
                self.out.push(' ');
                self.handle(!matches!(time.loc(), super::gotime::Loc::Utc), "*time.Location");
                self.out.push('}');
            }
            Data::Addr(addr) => self.addr_internals(addr.as_ref()),
            Data::Prefix(prefix) => {
                self.out.push('{');
                self.addr_internals(prefix.as_ref().map(|(addr, _)| addr));
                self.out.push(' ');
                self.scalar(&Value::Int(prefix.as_ref().map_or(0, |(_, bits)| i64::from(*bits) + 1)), "uint8");
                self.out.push('}');
            }
            Data::Port(port) => {
                self.out.push('{');
                self.scalar(&Value::Int(port.as_ref().map_or(0, |(n, _)| i64::from(*n))), "uint16");
                self.out.push_str(" {");
                self.handle(port.is_some(), "*network.IPProtocol");
                self.out.push_str("}}");
            }
            Data::Duration(ns) => self.scalar(&Value::Int(*ns), "int64"),
            Data::Mode(mode) | Data::Month(mode) | Data::Weekday(mode) => self.scalar(&Value::Int(i64::from(*mode)), "uint32"),
            Data::Mac(Some(bytes)) | Data::Bytes(Some(bytes)) => {
                self.out.push('[');
                for (i, b) in bytes.iter().enumerate() {
                    if i > 0 {
                        self.out.push(' ');
                    }
                    self.scalar(&Value::Int(i64::from(*b)), "uint8");
                }
                self.out.push(']');
            }
            Data::Mac(None) | Data::Bytes(None) => self.out.push_str("[]"),
            _ => self.scalar(value, name),
        }
    }

    fn addr_internals(&mut self, addr: Option<&super::gotype::Addr>) {
        let bits: u128 = match addr.map(|a| a.ip) {
            None => 0,
            Some(std::net::IpAddr::V4(v4)) => 0xffff_0000_0000 | u128::from(u32::from(v4)),
            Some(std::net::IpAddr::V6(v6)) => u128::from(v6),
        };
        self.out.push_str("{{");
        self.unsigned((bits >> 64) as u64);
        self.out.push(' ');
        self.unsigned(bits as u64);
        self.out.push_str("} {");
        self.handle(addr.is_some(), "*netip.addrDetail");
        self.out.push_str("}}");
    }

    /// A `uint64` field, which may not fit the scalar formatter's `int`.
    fn unsigned(&mut self, n: u64) {
        match (self.verb, i64::try_from(n)) {
            (_, Ok(small)) => self.scalar(&Value::Int(small), "uint64"),
            ('d' | 'v', Err(_)) => self.out.push_str(&n.to_string()),
            ('x', Err(_)) => self.out.push_str(&format!("{n:x}")),
            ('X', Err(_)) => self.out.push_str(&format!("{n:X}")),
            ('o', Err(_)) => self.out.push_str(&format!("{n:o}")),
            ('b', Err(_)) => self.out.push_str(&format!("{n:b}")),
            (verb, Err(_)) => self.out.push_str(&format!("%!{verb}(uint64={n})")),
        }
    }

    /// A pointer field of an unexported layout: set or nil.
    fn handle(&mut self, set: bool, name: &str) {
        match self.verb {
            'v' if !set => self.out.push_str("<nil>"),
            'v' => self.out.push_str(ADDRESS),
            _ => {
                let at = if set { i64::from_str_radix(ADDRESS.trim_start_matches("0x"), 16).unwrap_or(0) } else { 0 };
                self.scalar(&Value::Int(at), name);
            }
        }
    }

    /// `%#v` of a type with its own methods: `time.Time`'s `GoString`, the
    /// numbers a duration or file mode holds, and the fields of the
    /// `netip` and port types.
    fn special_syntax(&mut self, value: &Value, special: Special, name: &str) {
        let Value::Go(g) = value else { return self.scalar(value, name) };
        let Go::Text(t) = &**g else { return self.scalar(value, name) };
        let syntax = match (&t.data, special) {
            (Data::Time(time), _) => time_syntax(time),
            (Data::Duration(ns), _) => ns.to_string(),
            (Data::Mode(mode), _) => format!("{mode:#x}"),
            (Data::Mac(_), _) => return self.bytes_syntax(value, name),
            (Data::Addr(addr), _) => addr_syntax(addr.as_ref()),
            (Data::Prefix(prefix), _) => prefix_syntax(prefix.as_ref()),
            (Data::Port(port), _) => port_syntax(name, port.as_ref()),
            _ => return self.scalar(value, name),
        };
        self.out.push_str(&syntax);
    }
}

/// What `handleMethods` prints for a value whose type has a `String`
/// method: a struct the client gives a display, or a special type.
fn stringer(value: &Value) -> Option<String> {
    match value {
        Value::Object(o) => o.display.clone(),
        Value::Go(g) => match &**g {
            Go::Text(t) if !matches!(t.data, Data::Bytes(_)) => Some(t.display.clone()),
            Go::Ptr(_, Some(Value::Object(o))) => o.display.clone(),
            _ => None,
        },
        _ => None,
    }
}

fn integer(value: &Value) -> i64 {
    match value {
        Value::Int(i) => *i,
        Value::Number(n) => n.parse().unwrap_or(0),
        Value::Float(f) => *f as i64,
        _ => 0,
    }
}

/// The fields of Go's `time.Location`, which the client holds as the zone of
/// an instant: its name, and for a fixed zone the one zone and transition
/// `time.FixedZone` makes. The local zone's tables are the host's tzdata,
/// which this client reads only for the zone's name.
fn location(loc: &super::gotime::Loc) -> Value {
    use super::value::{Marshal, Missing, Object};
    use std::rc::Rc;
    let object = |type_name: &str, fields: Vec<(&str, Value)>| {
        Value::Object(Rc::new(Object { type_name: type_name.to_owned(), fields: fields.into_iter().map(|(name, value)| (name.to_owned(), value)).collect(), methods: Vec::new(), missing: Missing::Error, marshal: Marshal::Fields, json: None, display: None, embedded: Vec::new() }))
    };
    let (name, zone, tx, start, end, cached) = match loc {
        super::gotime::Loc::Utc => ("UTC".to_owned(), Vec::new(), Vec::new(), 0, 0, false),
        super::gotime::Loc::Local => (super::gotime::location_name(*loc), Vec::new(), Vec::new(), 0, 0, false),
        super::gotime::Loc::Fixed(offset) => {
            let zone = object("time.zone", vec![("name", Value::Str(String::new())), ("offset", Value::Int(i64::from(*offset))), ("isDST", Value::Bool(false))]);
            let tx = object("time.zoneTrans", vec![("when", Value::Int(i64::MIN)), ("index", Value::Int(0)), ("isStd", Value::Bool(false)), ("isUtc", Value::Bool(false))]);
            (String::new(), vec![zone], vec![tx], i64::MIN, i64::MAX, true)
        }
    };
    let cache_zone = if cached { Value::Go(Rc::new(Go::Ptr(271, Some(Value::Nil)))) } else { Value::Nil };
    object("time.Location", vec![("name", Value::Str(name.clone())), ("zone", Value::List(zone)), ("tx", Value::List(tx)), ("extend", Value::Str(String::new())), ("cacheStart", Value::Int(start)), ("cacheEnd", Value::Int(end)), ("cacheZone", cache_zone)])
}

/// `time.Time.GoString`.
fn time_syntax(time: &super::gotime::Time) -> String {
    let (year, month, day) = time.date();
    let (hour, minute, second) = time.clock();
    let month = if (1..=12).contains(&month) { format!("time.{}", super::gotime::month_name(month)) } else { month.to_string() };
    let location = match time.loc() {
        super::gotime::Loc::Utc => "time.UTC".to_owned(),
        super::gotime::Loc::Local => "time.Local".to_owned(),
        super::gotime::Loc::Fixed(_) => "time.Location(\"\")".to_owned(),
    };
    format!("time.Date({year}, {month}, {day}, {hour}, {minute}, {second}, {}, {location})", time.nanosecond())
}

/// `netip.Addr`'s fields: the address as two 64-bit halves, an IPv4 one
/// mapped, and the handle that names its family and zone.
fn addr_syntax(addr: Option<&super::gotype::Addr>) -> String {
    let (bits, family): (u128, &str) = match addr.map(|a| a.ip) {
        None => (0, "nil"),
        Some(std::net::IpAddr::V4(v4)) => (0xffff_0000_0000 | u128::from(u32::from(v4)), ADDRESS),
        Some(std::net::IpAddr::V6(v6)) => (u128::from(v6), ADDRESS),
    };
    format!("netip.Addr{{addr:netip.uint128{{hi:{:#x}, lo:{:#x}}}, z:unique.Handle[net/netip.addrDetail]{{value:(*netip.addrDetail)({family})}}}}", (bits >> 64) as u64, bits as u64)
}

/// `netip.Prefix`'s fields: the address and the prefix length plus one,
/// zero when the prefix is invalid.
fn prefix_syntax(prefix: Option<&(super::gotype::Addr, u8)>) -> String {
    let (addr, bits) = match prefix {
        Some((addr, bits)) => (Some(addr), u16::from(*bits) + 1),
        None => (None, 0),
    };
    format!("netip.Prefix{{ip:{}, bitsPlusOne:{bits:#x}}}", addr_syntax(addr))
}

/// `network.Port`'s fields: the number and the handle of its protocol.
fn port_syntax(name: &str, port: Option<&(u16, String)>) -> String {
    let (number, protocol) = match port {
        Some((number, _)) => (*number, ADDRESS),
        None => (0, "nil"),
    };
    let package = "github.com/docker/cli/vendor/github.com/moby/moby/api/types/network";
    format!("{name}{{num:{number:#x}, proto:unique.Handle[{package}.IPProtocol]{{value:(*network.IPProtocol)({protocol})}}}}")
}
