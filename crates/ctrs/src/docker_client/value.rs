//! The data `--format` templates see, and the JSON the engine sends, with
//! Go's printing and encoding rules: `fmt.Sprint` for printing,
//! `encoding/json` for the `json` function, `json.Indent`/`json.Compact` for
//! raw inspect output. Objects keep the engine's key order; numbers keep the
//! text the engine wrote (Go's `UseNumber`).

use std::fmt::Write;
use std::rc::Rc;

use super::gotype::Go;

/// A method that takes arguments, such as `.Label "key"`.
pub type Method = Rc<dyn Fn(&[Value]) -> Result<Value, String>>;

/// How a missing field of an [`Object`] evaluates.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Missing {
    /// A Go struct: `can't evaluate field X in type T`.
    Error,
    /// A Go map: no value.
    NoValue,
}

/// How the `json` template function encodes an [`Object`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Marshal {
    /// Fields in declaration order (a Go struct).
    Fields,
    /// The Docker formatter's `MarshalJSON`: fields sorted by name, through
    /// `json.Marshal`, so `<`, `>` and `&` are escaped.
    SortedEscaped,
}

/// A Go struct, or a formatter context with methods.
pub struct Object {
    /// The Go type name errors print, such as `*formatter.ContainerContext`.
    pub type_name: String,
    pub fields: Vec<(String, Value)>,
    pub methods: Vec<(String, Method)>,
    pub missing: Missing,
    pub marshal: Marshal,
    /// What `json` encodes instead of the fields, when the Go type's JSON
    /// names or `omitempty` rules differ from its field names.
    pub json: Option<Value>,
    /// What printing shows, for a Go type with a `String` method.
    pub display: Option<String>,
    /// The indices of embedded structs in `fields`, whose own fields a
    /// lookup finds when the struct has no field of that name.
    pub embedded: Vec<usize>,
}

impl Object {
    /// The struct's fields as `fmt` prints them: `{a b …}`.
    pub fn print_fields(&self, out: &mut String) {
        out.push('{');
        for (i, (_, v)) in self.fields.iter().enumerate() {
            if i > 0 {
                out.push(' ');
            }
            v.print_into(out, false);
        }
        out.push('}');
    }

    pub fn field(&self, name: &str) -> Option<&Value> {
        if let Some((_, v)) = self.fields.iter().find(|(k, _)| k == name) {
            return Some(v);
        }
        self.embedded.iter().find_map(|i| match self.fields.get(*i).map(|(_, v)| v) {
            Some(Value::Object(inner)) => inner.field(name),
            Some(Value::Go(g)) => match g.target() {
                Some(Value::Object(inner)) => inner.field(name),
                _ => None,
            },
            _ => None,
        })
    }
}

#[derive(Clone)]
pub enum Value {
    /// The result of a missing map key or field chain: prints `<no value>`.
    Unset,
    /// Go's nil: prints `<nil>`, encodes as `null`.
    Nil,
    /// A nil Go slice: prints `[]`, encodes as `null`.
    NilSlice,
    /// A nil Go map: prints `map[]`, encodes as `null`.
    NilMap,
    Bool(bool),
    Int(i64),
    Float(f64),
    /// A JSON number as the engine wrote it.
    Number(String),
    Str(String),
    List(Vec<Value>),
    /// A JSON object or Go map, in the engine's order. It prints and ranges
    /// in key order, as Go does for maps, and encodes in its own order, as
    /// Go encodes the struct the engine marshalled it from.
    Map(Vec<(String, Value)>),
    Object(Rc<Object>),
    /// A value of one of Docker's Go types that the kinds above do not
    /// hold: a pointer, a map with keys that are not strings, or a type
    /// printed and encoded by its own methods.
    Go(Rc<Go>),
}

impl std::fmt::Debug for Value {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.sprint())
    }
}

impl Value {
    pub fn str(text: impl Into<String>) -> Value {
        Value::Str(text.into())
    }

    /// A map lookup.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self {
            Value::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v),
            Value::Object(o) => o.field(key),
            Value::Go(g) => g.target()?.get(key),
            _ => None,
        }
    }

    /// An integer, from an int or an integral JSON number.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int(i) => Some(*i),
            Value::Number(n) => n.parse().ok(),
            Value::Float(f) if f.fract() == 0.0 => Some(*f as i64),
            _ => None,
        }
    }

    pub fn as_list(&self) -> &[Value] {
        match self {
            Value::List(items) => items,
            _ => &[],
        }
    }

    /// Text for a string-like value; empty otherwise.
    pub fn text(&self) -> &str {
        match self {
            Value::Str(s) | Value::Number(s) => s,
            _ => "",
        }
    }

    /// `fmt.Sprint(v)`.
    pub fn sprint(&self) -> String {
        let mut out = String::new();
        self.print_into(&mut out, true);
        out
    }

    /// What a template action prints: `text/template`'s `printableValue`,
    /// which follows a pointer before `fmt` prints the value.
    pub fn template_print(&self) -> String {
        match self {
            Value::Go(g) => g.template_print(),
            Value::Object(o) if o.display.is_none() && o.type_name.starts_with('*') => {
                let mut out = String::new();
                o.print_fields(&mut out);
                out
            }
            other => other.sprint(),
        }
    }

    /// `fmt.Sprint` into `out`: `top` is depth 0, where a pointer to a
    /// struct prints as `&{…}`; below it, a pointer prints as an address.
    pub fn print_into(&self, out: &mut String, top: bool) {
        match self {
            Value::Go(g) => g.print_into(out, top),
            Value::Unset => out.push_str(if top { "<no value>" } else { "<nil>" }),
            Value::Nil => out.push_str("<nil>"),
            Value::NilSlice => out.push_str("[]"),
            Value::NilMap => out.push_str("map[]"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Int(i) => {
                let _ = write!(out, "{i}");
            }
            Value::Float(f) => out.push_str(&format_float_g(*f)),
            Value::Number(n) | Value::Str(n) => out.push_str(n),
            Value::List(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(' ');
                    }
                    item.print_into(out, false);
                }
                out.push(']');
            }
            Value::Map(entries) => {
                out.push_str("map[");
                for (i, (k, v)) in sorted(entries).into_iter().enumerate() {
                    if i > 0 {
                        out.push(' ');
                    }
                    out.push_str(k);
                    out.push(':');
                    v.print_into(out, false);
                }
                out.push(']');
            }
            Value::Object(o) => {
                if let Some(text) = &o.display {
                    out.push_str(text);
                    return;
                }
                if o.type_name.starts_with('*') {
                    if !top {
                        out.push_str(super::gotype::ADDRESS);
                        return;
                    }
                    out.push('&');
                }
                o.print_fields(out);
            }
        }
    }

    /// The Go type name, as template errors print it.
    pub fn type_name(&self) -> String {
        match self {
            Value::Unset | Value::Nil => "<nil>".to_owned(),
            Value::NilSlice => "[]interface {}".to_owned(),
            Value::NilMap => "map[string]interface {}".to_owned(),
            Value::Bool(_) => "bool".to_owned(),
            Value::Int(_) => "int".to_owned(),
            Value::Float(_) => "float64".to_owned(),
            Value::Number(_) => "json.Number".to_owned(),
            Value::Str(_) => "string".to_owned(),
            Value::List(_) => "[]interface {}".to_owned(),
            Value::Map(_) => "map[string]interface {}".to_owned(),
            Value::Object(o) => o.type_name.clone(),
            Value::Go(g) => g.type_name().to_owned(),
        }
    }

    /// Go's template truth.
    pub fn truthy(&self) -> bool {
        match self {
            Value::Unset | Value::Nil | Value::NilSlice | Value::NilMap => false,
            Value::Bool(b) => *b,
            Value::Int(i) => *i != 0,
            Value::Float(f) => *f != 0.0,
            Value::Number(n) => n.parse::<f64>().map_or(!n.is_empty(), |f| f != 0.0),
            Value::Str(s) => !s.is_empty(),
            Value::List(items) => !items.is_empty(),
            Value::Map(entries) => !entries.is_empty(),
            Value::Object(_) => true,
            Value::Go(g) => g.truthy(),
        }
    }

    /// `encoding/json`, as the `json` template function encodes: no HTML
    /// escaping, no trailing newline.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.json_into(&mut out, false);
        out
    }

    /// `json.Marshal` of the value decoded into `any`: objects become Go
    /// maps, so keys sort; numbers become float64; `<`, `>` and `&` are
    /// escaped.
    pub fn marshal_any(&self) -> String {
        let mut out = String::new();
        self.marshal_any_into(&mut out);
        out
    }

    fn marshal_any_into(&self, out: &mut String) {
        match self {
            Value::Number(n) => out.push_str(&format_float_json(n.parse().unwrap_or(0.0))),
            Value::Map(entries) => {
                out.push('{');
                for (i, (k, v)) in sorted(entries).into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    json_string(out, k, true);
                    out.push(':');
                    v.marshal_any_into(out);
                }
                out.push('}');
            }
            Value::List(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.marshal_any_into(out);
                }
                out.push(']');
            }
            other => other.json_into(out, true),
        }
    }

    fn json_into(&self, out: &mut String, escape_html: bool) {
        match self {
            Value::Go(g) => g.json_value().json_into(out, escape_html),
            Value::Unset | Value::Nil | Value::NilSlice | Value::NilMap => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Int(i) => {
                let _ = write!(out, "{i}");
            }
            Value::Float(f) => out.push_str(&format_float_json(*f)),
            Value::Number(n) => out.push_str(n),
            Value::Str(s) => json_string(out, s, escape_html),
            Value::List(items) => {
                out.push('[');
                for (i, item) in items.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    item.json_into(out, escape_html);
                }
                out.push(']');
            }
            Value::Map(entries) => {
                out.push('{');
                for (i, (k, v)) in entries.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    json_string(out, k, escape_html);
                    out.push(':');
                    v.json_into(out, escape_html);
                }
                out.push('}');
            }
            Value::Object(o) => {
                if let Some(view) = &o.json {
                    view.json_into(out, escape_html || o.marshal == Marshal::SortedEscaped);
                    return;
                }
                let (fields, escape): (Vec<&(String, Value)>, bool) = match o.marshal {
                    Marshal::Fields => (o.fields.iter().collect(), escape_html),
                    Marshal::SortedEscaped => {
                        let mut f: Vec<&(String, Value)> = o.fields.iter().collect();
                        f.sort_by(|a, b| a.0.cmp(&b.0));
                        (f, true)
                    }
                };
                out.push('{');
                for (i, (k, v)) in fields.into_iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    json_string(out, k, escape);
                    out.push(':');
                    v.json_into(out, escape);
                }
                out.push('}');
            }
        }
    }
}

fn sorted(entries: &[(String, Value)]) -> Vec<(&String, &Value)> {
    let mut list: Vec<(&String, &Value)> = entries.iter().map(|(k, v)| (k, v)).collect();
    list.sort_by(|a, b| a.0.cmp(b.0));
    list
}

/// A string as `encoding/json` writes it.
pub fn json_string(out: &mut String, s: &str, escape_html: bool) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '<' | '>' | '&' if escape_html => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            '\u{2028}' | '\u{2029}' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

/// `strconv.FormatFloat(f, 'g', -1, 64)`, as `%v` prints a float64.
pub fn format_float_g(f: f64) -> String {
    if f.is_nan() {
        return "NaN".to_owned();
    }
    if f.is_infinite() {
        return if f > 0.0 { "+Inf" } else { "-Inf" }.to_owned();
    }
    if f == 0.0 {
        return if f.is_sign_negative() { "-0" } else { "0" }.to_owned();
    }
    let (digits, exp) = shortest_digits(f);
    if !(-4..6).contains(&exp) {
        exponential(f.is_sign_negative(), &digits, exp, 2)
    } else {
        fixed(f.is_sign_negative(), &digits, exp)
    }
}

/// The float encoding of `encoding/json`.
fn format_float_json(f: f64) -> String {
    if f == 0.0 {
        return "0".to_owned();
    }
    let (digits, exp) = shortest_digits(f);
    let abs = f.abs();
    if abs < 1e-6 || abs >= 1e21 {
        let text = exponential(f.is_sign_negative(), &digits, exp, 1);
        text.replace("e-0", "e-").replace("e+0", "e+")
    } else {
        fixed(f.is_sign_negative(), &digits, exp)
    }
}

/// The shortest round-trip digits of `f` and the decimal exponent of the
/// first digit.
fn shortest_digits(f: f64) -> (Vec<u8>, i32) {
    let text = format!("{:e}", f.abs());
    let (mantissa, exp) = text.split_once('e').unwrap_or((&text, "0"));
    let digits: Vec<u8> = mantissa.bytes().filter(u8::is_ascii_digit).collect();
    (digits, exp.parse().unwrap_or(0))
}

fn exponential(negative: bool, digits: &[u8], exp: i32, min_exp_digits: usize) -> String {
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    out.push(digits[0] as char);
    if digits.len() > 1 {
        out.push('.');
        out.extend(digits[1..].iter().map(|d| *d as char));
    }
    let _ = write!(out, "e{}{:0width$}", if exp < 0 { '-' } else { '+' }, exp.abs(), width = min_exp_digits);
    out
}

fn fixed(negative: bool, digits: &[u8], exp: i32) -> String {
    let mut out = String::new();
    if negative {
        out.push('-');
    }
    if exp < 0 {
        out.push_str("0.");
        out.extend(std::iter::repeat_n('0', (-exp - 1) as usize));
        out.extend(digits.iter().map(|d| *d as char));
        return out;
    }
    let int_len = exp as usize + 1;
    for i in 0..int_len {
        out.push(digits.get(i).map_or('0', |d| *d as char));
    }
    if digits.len() > int_len {
        out.push('.');
        out.extend(digits[int_len..].iter().map(|d| *d as char));
    }
    out
}

/// Go's `%.<precision>g` for a non-negative value, as `go-units` sizes use
/// it.
pub fn format_g_precision(f: f64, precision: usize) -> String {
    let precision = precision.max(1);
    if f == 0.0 {
        return "0".to_owned();
    }
    let text = format!("{:.*e}", precision - 1, f);
    let (mantissa, exp) = text.split_once('e').unwrap_or((&text, "0"));
    let exp: i32 = exp.parse().unwrap_or(0);
    if exp < -4 || exp >= precision as i32 {
        let mantissa = trim_fraction(mantissa);
        format!("{mantissa}e{}{:02}", if exp < 0 { '-' } else { '+' }, exp.abs())
    } else {
        let decimals = (precision as i32 - 1 - exp).max(0) as usize;
        trim_fraction(&format!("{f:.decimals$}")).to_owned()
    }
}

fn trim_fraction(text: &str) -> &str {
    if text.contains('.') { text.trim_end_matches('0').trim_end_matches('.') } else { text }
}

impl Value {
    /// The JSON kind Go's `UnmarshalTypeError` names for a decoded value.
    pub fn json_kind(&self) -> &'static str {
        match self {
            Value::Map(_) | Value::Object(_) => "object",
            Value::List(_) => "array",
            Value::Str(_) => "string",
            Value::Number(_) | Value::Int(_) | Value::Float(_) => "number",
            Value::Bool(_) => "bool",
            Value::Go(_) => "object",
            Value::Unset | Value::Nil | Value::NilSlice | Value::NilMap => "null",
        }
    }
}

/// Whether `encoding/json` decodes the object member `key` into a struct
/// field whose JSON name is `name`, when no field's name is `key` itself:
/// the names are equal under Unicode simple case folding. Docker's field
/// names are ASCII, and the only other runes that fold to ASCII letters
/// are U+017F (to `s`) and the Kelvin sign U+212A (to `k`).
pub fn json_name_folds(key: &str, name: &str) -> bool {
    let mut key = key.chars();
    for n in name.chars() {
        let matched = match key.next() {
            Some(k) => k.eq_ignore_ascii_case(&n) || (k == '\u{17f}' && n.eq_ignore_ascii_case(&'s')) || (k == '\u{212a}' && n.eq_ignore_ascii_case(&'k')),
            None => false,
        };
        if !matched {
            return false;
        }
    }
    key.next().is_none()
}

/// A JSON parse error with `encoding/json`'s wording.
#[derive(Debug, PartialEq, Eq)]
pub struct JsonError(pub String);

/// Parses JSON into a [`Value`], keeping object order and number text, as
/// `json.Unmarshal` reads a whole document: nothing but space may follow
/// the value, and input that ends inside it is `unexpected end of JSON
/// input`.
pub fn parse_json(input: &[u8]) -> Result<Value, JsonError> {
    let mut p = Parser { s: input, i: 0, depth: 0, members: Members::Merged };
    p.ws();
    let v = p.value().map_err(|e| e.unmarshal())?;
    p.ws();
    if p.i < p.s.len() {
        return Err(p.invalid("after top-level value").unmarshal());
    }
    Ok(v)
}

/// How a [`decode`] ended without a value.
#[derive(Debug, PartialEq, Eq)]
pub enum DecodeError {
    /// Only space before the end: Go's `io.EOF`, which some callers ignore.
    Eof,
    /// A syntax error, or `unexpected EOF` for a value cut short.
    Invalid(JsonError),
}

impl DecodeError {
    pub fn text(&self) -> String {
        match self {
            DecodeError::Eof => "EOF".to_owned(),
            DecodeError::Invalid(e) => e.0.clone(),
        }
    }
}

/// `json.NewDecoder(r).Decode(&v)` over all of `input`: the first value
/// and where it ends. Whatever follows it is not read, so it cannot fail
/// the decode.
pub fn decode(input: &[u8]) -> Result<(Value, usize), DecodeError> {
    decode_with(input, Members::Merged)
}

/// [`decode`], keeping every member of every object in document order, a
/// repeated name included, for decoding into a Go struct as
/// `encoding/json` does: it sets a field once for each member that
/// names it.
pub fn decode_members(input: &[u8]) -> Result<(Value, usize), DecodeError> {
    decode_with(input, Members::All)
}

fn decode_with(input: &[u8], members: Members) -> Result<(Value, usize), DecodeError> {
    match prefix(input, members) {
        Prefix::Value(v, end) => Ok((v, end)),
        Prefix::Space => Err(DecodeError::Eof),
        Prefix::Cut => Err(DecodeError::Invalid(JsonError("unexpected EOF".to_owned()))),
        Prefix::Invalid(e) => Err(DecodeError::Invalid(e)),
    }
}

/// How a read ended, for [`decode_stream`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadEnd {
    /// Go's `io.EOF`.
    Eof,
    /// Any other error, as Go prints it.
    Failed(String),
}

/// `json.NewDecoder(r).Decode(&v)` over a reader, for the first value:
/// `read(room)` hands out up to `room` bytes and, with them or after, how
/// the reader ended. The buffer grows as Go 1.27's `jsontext` decoder's
/// does while a value is unfinished (64 bytes, doubled once three
/// quarters are used), and a whole value is looked for after every read,
/// before the read's error.
pub fn decode_stream(mut read: impl FnMut(usize) -> (Vec<u8>, Option<ReadEnd>)) -> Result<Value, DecodeError> {
    let mut buf = Vec::new();
    let mut capacity = 0usize;
    loop {
        if capacity == 0 {
            capacity = 64;
        } else if buf.len() >= 3 * capacity / 4 {
            capacity *= 2;
        }
        let (data, end) = read(capacity - buf.len());
        buf.extend_from_slice(&data);
        let at_eof = end == Some(ReadEnd::Eof);
        match prefix(&buf, Members::Merged) {
            Prefix::Value(Value::Number(_), n) if n == buf.len() && !at_eof => {}
            Prefix::Value(v, _) => return Ok(v),
            Prefix::Invalid(e) => return Err(DecodeError::Invalid(e)),
            Prefix::Space | Prefix::Cut => {}
        }
        match end {
            None => {}
            Some(ReadEnd::Eof) if buf.iter().all(|b| b" \t\r\n".contains(b)) => return Err(DecodeError::Eof),
            Some(ReadEnd::Eof) => return Err(DecodeError::Invalid(JsonError("unexpected EOF".to_owned()))),
            Some(ReadEnd::Failed(e)) => return Err(DecodeError::Invalid(JsonError(e))),
        }
    }
}

/// What the start of `input` holds.
enum Prefix {
    Value(Value, usize),
    /// Nothing but space.
    Space,
    /// A value that the input ends inside.
    Cut,
    Invalid(JsonError),
}

fn prefix(input: &[u8], members: Members) -> Prefix {
    let mut p = Parser { s: input, i: 0, depth: 0, members };
    p.ws();
    if p.i == input.len() {
        return Prefix::Space;
    }
    match p.value() {
        Ok(v) => Prefix::Value(v, p.i),
        Err(Fail::Eof) => Prefix::Cut,
        Err(e) => Prefix::Invalid(e.unmarshal()),
    }
}

/// [`decode`] into serde's value, for the paths that use it.
pub fn decode_serde(input: &[u8]) -> Result<serde_json::Value, String> {
    let (_, end) = decode(input).map_err(|e| e.text())?;
    serde_json::from_slice(&input[..end]).map_err(|e| e.to_string())
}

/// [`parse_json`] into serde's value, for the paths that use it.
pub fn unmarshal_serde(input: &[u8]) -> Result<serde_json::Value, String> {
    parse_json(input).map_err(|e| e.0)?;
    serde_json::from_slice(input).map_err(|e| e.to_string())
}

/// How Docker CLI 29.10.0's `encoding/json` (on `json/v2`) shows the
/// character a syntax error stopped at: the UTF-8 rune there, quoted as
/// `strconv.QuoteRune` would inside single quotes, or `'\xNN'` for a byte
/// that starts no rune.
fn quote_char(rest: &[u8]) -> String {
    let len = utf8_len(rest);
    let ch = std::str::from_utf8(&rest[..len]).ok().and_then(|t| t.chars().next());
    match ch {
        Some('\'') => "'\\''".to_owned(),
        Some('"') => "'\"'".to_owned(),
        Some(c) => format!("'{}'", go_escape(c).unwrap_or_else(|| c.to_string())),
        None => format!("'\\x{:02x}'", rest[0]),
    }
}

/// The length of the UTF-8 sequence `rest` starts with, 1 for a byte
/// that starts none.
fn utf8_len(rest: &[u8]) -> usize {
    let want = match rest[0] {
        0xc2..=0xdf => 2,
        0xe0..=0xef => 3,
        0xf0..=0xf4 => 4,
        _ => 1,
    };
    if want > 1 && rest.len() >= want && std::str::from_utf8(&rest[..want]).is_ok() { want } else { 1 }
}

/// `strconv`'s escape for a rune `unicode.IsPrint` refuses; `None` for one
/// it prints as is. The non-ASCII runes refused are the controls, the
/// separators and format characters of Latin-1 and General Punctuation,
/// the byte-order mark and private use.
fn go_escape(c: char) -> Option<String> {
    let code = c as u32;
    let named = match c {
        '\u{7}' => Some("\\a"),
        '\u{8}' => Some("\\b"),
        '\u{c}' => Some("\\f"),
        '\n' => Some("\\n"),
        '\r' => Some("\\r"),
        '\t' => Some("\\t"),
        '\u{b}' => Some("\\v"),
        '\\' => Some("\\\\"),
        _ => None,
    };
    if let Some(text) = named {
        return Some(text.to_owned());
    }
    if code < 0x20 || code == 0x7f {
        return Some(format!("\\x{code:02x}"));
    }
    let refused = matches!(code, 0x80..=0xa0 | 0xad | 0x1680 | 0x2000..=0x200f | 0x2028..=0x202f | 0x205f..=0x206f | 0x3000 | 0xfeff | 0xfff9..=0xfffb | 0xfffe | 0xffff | 0xe000..=0xf8ff | 0xf0000..);
    if !refused {
        return None;
    }
    Some(if code < 0x10000 { format!("\\u{code:04x}") } else { format!("\\U{code:08x}") })
}

/// Go's `%#q` of bytes: backquoted when `strconv.CanBackquote` allows it,
/// else `strconv.Quote`.
fn go_backquote(bytes: &[u8]) -> String {
    let text = std::str::from_utf8(bytes).ok();
    let can = text.is_some_and(|t| t.chars().all(|c| (c >= ' ' || c == '\t') && c != '`' && c != '\u{7f}' && c != '\u{feff}'));
    if let (true, Some(t)) = (can, text) {
        return format!("`{t}`");
    }
    let mut out = String::from("\"");
    let mut i = 0;
    while i < bytes.len() {
        let len = utf8_len(&bytes[i..]);
        match std::str::from_utf8(&bytes[i..i + len]).ok().and_then(|t| t.chars().next()) {
            Some('"') => out.push_str("\\\""),
            Some(c) => out.push_str(&go_escape(c).unwrap_or_else(|| c.to_string())),
            None => out.push_str(&format!("\\x{:02x}", bytes[i])),
        }
        i += len;
    }
    out.push('"');
    out
}

/// Where the parser stopped: the input ran out, or a syntax error.
enum Fail {
    Eof,
    Syntax(String),
}

impl Fail {
    fn unmarshal(self) -> JsonError {
        match self {
            Fail::Eof => JsonError("unexpected end of JSON input".to_owned()),
            Fail::Syntax(text) => JsonError(text),
        }
    }
}

/// How an object's repeated member names parse.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Members {
    /// One entry per name, at its first place, holding its last value.
    Merged,
    /// Every member, in order.
    All,
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    depth: usize,
    members: Members,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn eof() -> Fail {
        Fail::Eof
    }

    fn invalid(&self, context: &str) -> Fail {
        Fail::Syntax(format!("invalid character {} {context}", quote_char(&self.s[self.i..])))
    }

    fn value(&mut self) -> Result<Value, Fail> {
        let Some(&c) = self.s.get(self.i) else { return Err(Self::eof()) };
        match c {
            b'{' => self.object(),
            b'[' => self.array(),
            b'"' => self.string().map(Value::Str),
            b't' => self.literal("true", Value::Bool(true)),
            b'f' => self.literal("false", Value::Bool(false)),
            b'n' => self.literal("null", Value::Nil),
            b'-' | b'0'..=b'9' => self.number(),
            _ => Err(self.invalid("looking for beginning of value")),
        }
    }

    fn literal(&mut self, word: &str, v: Value) -> Result<Value, Fail> {
        for (k, expected) in word.bytes().enumerate() {
            match self.s.get(self.i) {
                None => return Err(Self::eof()),
                Some(&b) if b == expected => self.i += 1,
                Some(_) => return Err(self.invalid(&format!("in literal {word} (expecting '{}')", word.as_bytes()[k] as char))),
            }
        }
        Ok(v)
    }

    fn number(&mut self) -> Result<Value, Fail> {
        let start = self.i;
        if self.s[self.i] == b'-' {
            self.i += 1;
        }
        let digits = |p: &mut Self| {
            let from = p.i;
            while p.i < p.s.len() && p.s[p.i].is_ascii_digit() {
                p.i += 1;
            }
            p.i - from
        };
        match self.s.get(self.i) {
            None => return Err(Self::eof()),
            Some(b'0') => self.i += 1,
            Some(b'1'..=b'9') => {
                digits(self);
            }
            Some(_) => return Err(self.invalid("in numeric literal")),
        }
        if self.s.get(self.i) == Some(&b'.') {
            self.i += 1;
            if self.i >= self.s.len() {
                return Err(Self::eof());
            }
            if digits(self) == 0 {
                return Err(self.invalid("in numeric literal"));
            }
        }
        if matches!(self.s.get(self.i), Some(b'e' | b'E')) {
            self.i += 1;
            if matches!(self.s.get(self.i), Some(b'+' | b'-')) {
                self.i += 1;
            }
            if self.i >= self.s.len() {
                return Err(Self::eof());
            }
            if digits(self) == 0 {
                return Err(self.invalid("in numeric literal"));
            }
        }
        Ok(Value::Number(String::from_utf8_lossy(&self.s[start..self.i]).into_owned()))
    }

    fn string(&mut self) -> Result<String, Fail> {
        self.i += 1;
        let mut out = Vec::new();
        loop {
            let Some(&c) = self.s.get(self.i) else { return Err(Self::eof()) };
            self.i += 1;
            match c {
                b'"' => return Ok(String::from_utf8_lossy(&out).into_owned()),
                b'\\' => {
                    let escape = self.i - 1;
                    let Some(&e) = self.s.get(self.i) else { return Err(Self::eof()) };
                    self.i += 1;
                    match e {
                        b'"' => out.push(b'"'),
                        b'\\' => out.push(b'\\'),
                        b'/' => out.push(b'/'),
                        b'b' => out.push(8),
                        b'f' => out.push(12),
                        b'n' => out.push(b'\n'),
                        b'r' => out.push(b'\r'),
                        b't' => out.push(b'\t'),
                        b'u' => {
                            let mut code = self.hex4(escape)?;
                            if (0xd800..0xdc00).contains(&code) && self.s.get(self.i) == Some(&b'\\') && self.s.get(self.i + 1) == Some(&b'u') {
                                let save = self.i;
                                self.i += 2;
                                let low = self.hex4(save)?;
                                if (0xdc00..0xe000).contains(&low) {
                                    code = 0x10000 + ((code - 0xd800) << 10) + (low - 0xdc00);
                                } else {
                                    self.i = save;
                                }
                            }
                            let ch = char::from_u32(code).unwrap_or('\u{fffd}');
                            let mut buf = [0; 4];
                            out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                        }
                        _ => return Err(Self::bad_escape(&self.s[escape..self.i])),
                    }
                }
                c if c < 0x20 => {
                    self.i -= 1;
                    return Err(self.invalid("in string"));
                }
                c => out.push(c),
            }
        }
    }

    fn bad_escape(sequence: &[u8]) -> Fail {
        Fail::Syntax(format!("invalid escape sequence {} in string", go_backquote(sequence)))
    }

    /// Four hex digits after `\u`; a bad one fails with the escape that
    /// begins at `escape` and the four bytes after its `\u`.
    fn hex4(&mut self, escape: usize) -> Result<u32, Fail> {
        let digits = &self.s[self.i..self.s.len().min(self.i + 4)];
        if !digits.iter().all(u8::is_ascii_hexdigit) {
            return Err(Self::bad_escape(&self.s[escape..self.i + digits.len()]));
        }
        if digits.len() < 4 {
            return Err(Self::eof());
        }
        let code = digits.iter().fold(0, |code, h| code * 16 + (*h as char).to_digit(16).unwrap_or(0));
        self.i += 4;
        Ok(code)
    }

    fn nest(&mut self) -> Result<(), Fail> {
        self.depth += 1;
        if self.depth > 10_000 {
            return Err(Fail::Syntax("exceeded max depth".to_owned()));
        }
        Ok(())
    }

    fn object(&mut self) -> Result<Value, Fail> {
        self.nest()?;
        self.i += 1;
        let mut entries = Vec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b'}') {
            self.i += 1;
            self.depth -= 1;
            return Ok(Value::Map(entries));
        }
        loop {
            self.ws();
            match self.s.get(self.i) {
                None => return Err(Self::eof()),
                Some(b'"') => {}
                Some(_) => return Err(self.invalid("looking for beginning of object key string")),
            }
            let key = self.string()?;
            self.ws();
            match self.s.get(self.i) {
                None => return Err(Self::eof()),
                Some(b':') => self.i += 1,
                Some(_) => return Err(self.invalid("after object key")),
            }
            self.ws();
            let v = self.value()?;
            match entries.iter_mut().find(|(k, _): &&mut (String, Value)| *k == key).filter(|_| self.members == Members::Merged) {
                Some(entry) => entry.1 = v,
                None => entries.push((key, v)),
            }
            self.ws();
            match self.s.get(self.i) {
                None => return Err(Self::eof()),
                Some(b',') => self.i += 1,
                Some(b'}') => {
                    self.i += 1;
                    self.depth -= 1;
                    return Ok(Value::Map(entries));
                }
                Some(_) => return Err(self.invalid("after object key:value pair")),
            }
        }
    }

    fn array(&mut self) -> Result<Value, Fail> {
        self.nest()?;
        self.i += 1;
        let mut items = Vec::new();
        self.ws();
        if self.s.get(self.i) == Some(&b']') {
            self.i += 1;
            self.depth -= 1;
            return Ok(Value::List(items));
        }
        loop {
            self.ws();
            items.push(self.value()?);
            self.ws();
            match self.s.get(self.i) {
                None => return Err(Self::eof()),
                Some(b',') => self.i += 1,
                Some(b']') => {
                    self.i += 1;
                    self.depth -= 1;
                    return Ok(Value::List(items));
                }
                Some(_) => return Err(self.invalid("after array element")),
            }
        }
    }
}

/// Go's `json.Indent(dst, src, "", indent)` over valid JSON: the bytes of
/// strings and numbers stay exactly as the engine sent them.
pub fn indent(src: &[u8], indent: &str) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len() * 2);
    let mut depth = 0usize;
    let mut in_string = false;
    let mut escaped = false;
    let mut need_indent = false;
    let newline = |out: &mut Vec<u8>, depth: usize| {
        out.push(b'\n');
        for _ in 0..depth {
            out.extend_from_slice(indent.as_bytes());
        }
    };
    for &c in src {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            continue;
        }
        if matches!(c, b' ' | b'\t' | b'\n' | b'\r') {
            continue;
        }
        if need_indent && c != b']' && c != b'}' {
            need_indent = false;
            depth += 1;
            newline(&mut out, depth);
        }
        match c {
            b'"' => {
                in_string = true;
                out.push(c);
            }
            b'{' | b'[' => {
                need_indent = true;
                out.push(c);
            }
            b',' => {
                out.push(c);
                newline(&mut out, depth);
            }
            b':' => {
                out.push(c);
                out.push(b' ');
            }
            b'}' | b']' => {
                if need_indent {
                    need_indent = false;
                } else {
                    depth = depth.saturating_sub(1);
                    newline(&mut out, depth);
                }
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

/// Go's `json.Compact` over valid JSON.
pub fn compact(src: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(src.len());
    let mut in_string = false;
    let mut escaped = false;
    for &c in src {
        if in_string {
            out.push(c);
            if escaped {
                escaped = false;
            } else if c == b'\\' {
                escaped = true;
            } else if c == b'"' {
                in_string = false;
            }
            continue;
        }
        match c {
            b' ' | b'\t' | b'\n' | b'\r' => {}
            b'"' => {
                in_string = true;
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn json_keeps_order_and_number_text() {
        let v = parse_json(br#"{"b":1.50,"a":[true,null,"x\u00e9\n"],"b":2}"#).unwrap();
        assert_eq!(v.to_json(), r#"{"b":2,"a":[true,null,"xé\n"]}"#);
        let Value::Map(entries) = &v else { panic!("an object parses to a map") };
        assert_eq!(entries[0].0, "b", "first appearance keeps its place");
        assert_eq!(v.sprint(), "map[a:[true <nil> xé\n] b:2]");
    }

    #[test]
    fn json_errors_use_go_wording() {
        assert_eq!(parse_json(br#"[{"Id":"#).unwrap_err().0, "unexpected end of JSON input");
        assert_eq!(parse_json(b"{bad").unwrap_err().0, "invalid character 'b' looking for beginning of object key string");
        assert_eq!(parse_json(b"[1 2]").unwrap_err().0, "invalid character '2' after array element");
        assert_eq!(parse_json(b"{} x").unwrap_err().0, "invalid character 'x' after top-level value");
        assert_eq!(parse_json(b"  ").unwrap_err().0, "unexpected end of JSON input");
    }

    /// What Docker CLI 29.10.0 printed for each document as `config.json`
    /// (its `json/v2`-based `encoding/json`, through a decoder).
    #[test]
    fn json_syntax_errors_match_docker_29_10() {
        let cases: &[(&[u8], &str)] = &[
            (b"{\"a\" 1}", "invalid character '1' after object key"),
            (b"{\"a\":1 \"b\"}", "invalid character '\"' after object key:value pair"),
            (b"{\"a\":\"\x01\"}", "invalid character '\\x01' in string"),
            (b"{\"a\":\"x\n\"}", "invalid character '\\n' in string"),
            (b"{\"a\":\"\\q\"}", "invalid escape sequence `\\q` in string"),
            (b"{\"a\":\"\\u12g4\"}", "invalid escape sequence `\\u12g4` in string"),
            (b"{\"a\":\"\\u12\"}", "invalid escape sequence `\\u12\"}` in string"),
            (b"{\"a\":\"\\u\"}", "invalid escape sequence `\\u\"}` in string"),
            (b"{\"a\":\"\\U0041\"}", "invalid escape sequence `\\U` in string"),
            (b"{\"a\":\"\\\xc3\xa9\"}", "invalid escape sequence \"\\\\\\xc3\" in string"),
            (b"{\"a\":-x}", "invalid character 'x' in numeric literal"),
            (b"{\"a\":1.x}", "invalid character 'x' in numeric literal"),
            (b"{\"a\":1ex}", "invalid character 'x' in numeric literal"),
            (b"{\"a\":1.5e}", "invalid character '}' in numeric literal"),
            (b"{\"a\":01}", "invalid character '1' after object key:value pair"),
            (b"{\"a\":trux}", "invalid character 'x' in literal true (expecting 'e')"),
            (b"{\"a\":tRue}", "invalid character 'R' in literal true (expecting 'r')"),
            (b"{\"a\":nul}", "invalid character '}' in literal null (expecting 'l')"),
            ("{\"a\":\u{e9}}".as_bytes(), "invalid character '\u{e9}' looking for beginning of value"),
            ("{\"a\":\u{2192}}".as_bytes(), "invalid character '\u{2192}' looking for beginning of value"),
            (b"{\"a\":\xc2\xa0}", "invalid character '\\u00a0' looking for beginning of value"),
            (b"{\"a\":\xc2\x80}", "invalid character '\\u0080' looking for beginning of value"),
            (b"\xef\xbb\xbf{}", "invalid character '\\ufeff' looking for beginning of value"),
            (b"{\"a\":\xff}", "invalid character '\\xff' looking for beginning of value"),
            (b"{\"a\":'x'}", "invalid character '\\'' looking for beginning of value"),
            (b"{\"a\":\x0b}", "invalid character '\\v' looking for beginning of value"),
            (b"{\"a\":\x7f}", "invalid character '\\x7f' looking for beginning of value"),
            (b"{\"a\":\\}", "invalid character '\\\\' looking for beginning of value"),
            (b"{,}", "invalid character ',' looking for beginning of object key string"),
            (b"{\"a\":[1,]}", "invalid character ']' looking for beginning of value"),
            (b"{\"a\":\"\\", "unexpected EOF"),
            (b"{\"a\":\"\\u12", "unexpected EOF"),
            (b"{\"a\":tr", "unexpected EOF"),
            (b"{\"a\":1e+", "unexpected EOF"),
            (b"{\"a\":1,", "unexpected EOF"),
        ];
        for (input, want) in cases {
            assert_eq!(decode(input).map(|_| ()), Err(DecodeError::Invalid(JsonError((*want).to_owned()))), "{}", String::from_utf8_lossy(input));
        }
        let deep = std::thread::Builder::new().stack_size(64 << 20).spawn(|| decode(&b"[".repeat(10_001)).map(|_| ())).unwrap().join().unwrap();
        assert_eq!(deep, Err(DecodeError::Invalid(JsonError("exceeded max depth".to_owned()))));
        assert_eq!(decode(b" \n ").map(|_| ()), Err(DecodeError::Eof), "only space is io.EOF");
        let (value, end) = decode(b"{\"a\":1}} trailing").unwrap();
        assert_eq!((value.to_json().as_str(), end), (r#"{"a":1}"#, 7), "what follows the value is not read");
        assert!(decode(b"{\"a\":\"\xff\\uD800\"}").is_ok(), "bad UTF-8 and lone surrogates are kept");
    }

    #[test]
    fn indent_and_compact_match_go() {
        let src = br#" {"a" : [ ], "b":{"c":"x, \"y\"","d":[1,2]},"e":{}} "#;
        assert_eq!(String::from_utf8(indent(src, "    ")).unwrap(), "{\n    \"a\": [],\n    \"b\": {\n        \"c\": \"x, \\\"y\\\"\",\n        \"d\": [\n            1,\n            2\n        ]\n    },\n    \"e\": {}\n}");
        assert_eq!(String::from_utf8(compact(src)).unwrap(), r#"{"a":[],"b":{"c":"x, \"y\"","d":[1,2]},"e":{}}"#);
    }

    #[test]
    fn floats_print_as_go_does() {
        assert_eq!(format_float_g(1e6), "1e+06");
        assert_eq!(format_float_g(123456.0), "123456");
        assert_eq!(format_float_g(0.0001), "0.0001");
        assert_eq!(format_float_g(0.00001), "1e-05");
        assert_eq!(format_float_g(2.5), "2.5");
        assert_eq!(format_g_precision(12.8, 3), "12.8");
        assert_eq!(format_g_precision(999.9, 3), "1e+03");
        assert_eq!(format_g_precision(4.0, 3), "4");
        assert_eq!(format_g_precision(7.7459, 4), "7.746");
    }
}
