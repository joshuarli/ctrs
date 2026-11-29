//! The data `--format` templates see, and the JSON the engine sends, with
//! Go's printing and encoding rules: `fmt.Sprint` for printing,
//! `encoding/json` for the `json` function, `json.Indent`/`json.Compact` for
//! raw inspect output. Objects keep the engine's key order; numbers keep the
//! text the engine wrote (Go's `UseNumber`).

use std::fmt::Write;
use std::rc::Rc;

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
}

impl Object {
    pub fn field(&self, name: &str) -> Option<&Value> {
        self.fields.iter().find(|(k, _)| k == name).map(|(_, v)| v)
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
    /// A zero value Docker's Go type gives a field the engine left out: it
    /// evaluates as the value inside, and `json` leaves it out, as Go's
    /// `omitempty` does.
    Zeroed(Box<Value>),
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

    /// The value itself, without a [`Value::Zeroed`] wrapper.
    pub fn plain(&self) -> &Value {
        match self {
            Value::Zeroed(inner) => inner.plain(),
            other => other,
        }
    }

    /// A map lookup.
    pub fn get(&self, key: &str) -> Option<&Value> {
        match self.plain() {
            Value::Map(entries) => entries.iter().find(|(k, _)| k == key).map(|(_, v)| v.plain()),
            Value::Object(o) => o.field(key),
            _ => None,
        }
    }

    /// An integer, from an int or an integral JSON number.
    pub fn as_i64(&self) -> Option<i64> {
        match self.plain() {
            Value::Int(i) => Some(*i),
            Value::Number(n) => n.parse().ok(),
            Value::Float(f) if f.fract() == 0.0 => Some(*f as i64),
            _ => None,
        }
    }

    pub fn as_list(&self) -> &[Value] {
        match self.plain() {
            Value::List(items) => items,
            _ => &[],
        }
    }

    /// Text for a string-like value; empty otherwise.
    pub fn text(&self) -> &str {
        match self.plain() {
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

    fn print_into(&self, out: &mut String, top: bool) {
        match self {
            Value::Zeroed(inner) => inner.print_into(out, top),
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
                if top && o.type_name.starts_with('*') {
                    out.push('&');
                }
                out.push('{');
                for (i, (_, v)) in o.fields.iter().enumerate() {
                    if i > 0 {
                        out.push(' ');
                    }
                    v.print_into(out, false);
                }
                out.push('}');
            }
        }
    }

    /// The Go type name, as template errors print it.
    pub fn type_name(&self) -> String {
        match self {
            Value::Zeroed(inner) => inner.type_name(),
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
        }
    }

    /// Go's template truth.
    pub fn truthy(&self) -> bool {
        match self {
            Value::Zeroed(inner) => inner.truthy(),
            Value::Unset | Value::Nil | Value::NilSlice | Value::NilMap => false,
            Value::Bool(b) => *b,
            Value::Int(i) => *i != 0,
            Value::Float(f) => *f != 0.0,
            Value::Number(n) => n.parse::<f64>().map_or(!n.is_empty(), |f| f != 0.0),
            Value::Str(s) => !s.is_empty(),
            Value::List(items) => !items.is_empty(),
            Value::Map(entries) => !entries.is_empty(),
            Value::Object(_) => true,
        }
    }

    /// `encoding/json`, as the `json` template function encodes: no HTML
    /// escaping, no trailing newline.
    pub fn to_json(&self) -> String {
        let mut out = String::new();
        self.json_into(&mut out, false);
        out
    }

    fn json_into(&self, out: &mut String, escape_html: bool) {
        match self {
            Value::Zeroed(inner) => inner.json_into(out, escape_html),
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
                let present = entries.iter().filter(|(_, v)| !matches!(v, Value::Zeroed(_)));
                for (i, (k, v)) in present.enumerate() {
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
                    view.json_into(out, escape_html);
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

/// A JSON parse error with `encoding/json`'s wording.
#[derive(Debug, PartialEq, Eq)]
pub struct JsonError(pub String);

/// Parses JSON into a [`Value`], keeping object order and number text.
pub fn parse_json(input: &[u8]) -> Result<Value, JsonError> {
    let mut p = Parser { s: input, i: 0, depth: 0 };
    p.ws();
    let v = p.value()?;
    p.ws();
    if p.i < p.s.len() {
        return Err(p.invalid("after top-level value"));
    }
    Ok(v)
}

struct Parser<'a> {
    s: &'a [u8],
    i: usize,
    depth: usize,
}

impl Parser<'_> {
    fn ws(&mut self) {
        while self.i < self.s.len() && matches!(self.s[self.i], b' ' | b'\t' | b'\n' | b'\r') {
            self.i += 1;
        }
    }

    fn eof() -> JsonError {
        JsonError("unexpected end of JSON input".to_owned())
    }

    fn invalid(&self, context: &str) -> JsonError {
        let c = self.s[self.i];
        let shown = if c == b'\'' { "'\\''".to_owned() } else if c.is_ascii_graphic() || c == b' ' { format!("'{}'", c as char) } else { format!("'\\x{c:02x}'") };
        JsonError(format!("invalid character {shown} {context}"))
    }

    fn value(&mut self) -> Result<Value, JsonError> {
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

    fn literal(&mut self, word: &str, v: Value) -> Result<Value, JsonError> {
        for (k, expected) in word.bytes().enumerate() {
            match self.s.get(self.i) {
                None => return Err(Self::eof()),
                Some(&b) if b == expected => self.i += 1,
                Some(_) => return Err(self.invalid(&format!("in literal {word} (expecting '{}')", word.as_bytes()[k] as char))),
            }
        }
        Ok(v)
    }

    fn number(&mut self) -> Result<Value, JsonError> {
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
                return Err(self.invalid("after decimal point in numeric literal"));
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
                return Err(self.invalid("in exponent of numeric literal"));
            }
        }
        Ok(Value::Number(String::from_utf8_lossy(&self.s[start..self.i]).into_owned()))
    }

    fn string(&mut self) -> Result<String, JsonError> {
        self.i += 1;
        let mut out = Vec::new();
        loop {
            let Some(&c) = self.s.get(self.i) else { return Err(Self::eof()) };
            self.i += 1;
            match c {
                b'"' => return Ok(String::from_utf8_lossy(&out).into_owned()),
                b'\\' => {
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
                            let mut code = self.hex4()?;
                            if (0xd800..0xdc00).contains(&code) && self.s.get(self.i) == Some(&b'\\') && self.s.get(self.i + 1) == Some(&b'u') {
                                let save = self.i;
                                self.i += 2;
                                let low = self.hex4()?;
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
                        _ => {
                            self.i -= 1;
                            return Err(self.invalid("in string escape code"));
                        }
                    }
                }
                c if c < 0x20 => {
                    self.i -= 1;
                    return Err(self.invalid("in string literal"));
                }
                c => out.push(c),
            }
        }
    }

    fn hex4(&mut self) -> Result<u32, JsonError> {
        let mut code = 0;
        for _ in 0..4 {
            let Some(&h) = self.s.get(self.i) else { return Err(Self::eof()) };
            let Some(d) = (h as char).to_digit(16) else { return Err(self.invalid("in \\u hexadecimal character escape")) };
            code = code * 16 + d;
            self.i += 1;
        }
        Ok(code)
    }

    fn nest(&mut self) -> Result<(), JsonError> {
        self.depth += 1;
        if self.depth > 10_000 {
            return Err(JsonError("exceeded max depth".to_owned()));
        }
        Ok(())
    }

    fn object(&mut self) -> Result<Value, JsonError> {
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
            match entries.iter_mut().find(|(k, _): &&mut (String, Value)| *k == key) {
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

    fn array(&mut self) -> Result<Value, JsonError> {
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
