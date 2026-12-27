//! Docker's `filters` query parameter: `{"label":["a=b"],"status":["running"]}`
//! (or the old `{"label":{"a=b":true}}` form). Values of one key are ORed,
//! keys are ANDed, as in Docker.

use serde_json::Value;

#[derive(Debug, Default)]
pub struct Filters(Vec<(String, Vec<String>)>);

impl Filters {
    pub fn parse(raw: Option<&str>) -> Result<Filters, String> {
        let Some(raw) = raw.filter(|r| !r.is_empty()) else { return Ok(Filters::default()) };
        let v: Value = serde_json::from_str(raw).map_err(|e| format!("invalid filters: {e}"))?;
        let Value::Object(map) = v else { return Err("invalid filters: not an object".into()) };
        let mut out = Vec::with_capacity(map.len());
        for (k, v) in map {
            // A value that is passed over would make a prune take more than
            // was asked for.
            let values = match v {
                Value::Array(a) => a.into_iter().map(|s| if let Value::String(s) = s { Some(s) } else { None }).collect(),
                Value::Object(o) => o.into_iter().map(|(s, on)| (on == Value::Bool(true)).then_some(s)).collect(),
                Value::String(s) => Some(vec![s]),
                _ => None,
            };
            out.push((k, values.ok_or("invalid filter")?));
        }
        Ok(Filters(out))
    }

    /// Rejects keys this list does not understand, as Docker does.
    pub fn only(&self, known: &[&str]) -> Result<(), String> {
        match self.0.iter().find(|(k, _)| !known.contains(&k.as_str())) {
            Some((k, _)) => Err(format!("invalid filter '{k}'")),
            None => Ok(()),
        }
    }

    pub fn values(&self, key: &str) -> Option<&[String]> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_slice()).filter(|v| !v.is_empty())
    }

    /// True when `key` is absent or any of its values satisfies `f`.
    pub fn any(&self, key: &str, f: impl Fn(&str) -> bool) -> bool {
        self.values(key).is_none_or(|v| v.iter().any(|s| f(s)))
    }

    /// `label=key` or `label=key=value` against a labels object; every label
    /// filter must match (Docker ANDs labels). `label!=` must not match.
    pub fn labels(&self, labels: &Value) -> bool {
        let has = |want: &str| match want.split_once('=') {
            Some((k, v)) => labels.get(k).and_then(Value::as_str) == Some(v),
            None => labels.get(want).is_some(),
        };
        self.values("label").is_none_or(|v| v.iter().all(|w| has(w))) && self.values("label!").is_none_or(|v| !v.iter().any(|w| has(w)))
    }

    /// The `name` filter, which Docker matches as a regular expression:
    /// clients send `^kind$` to mean exactly "kind" (kind, Compose and
    /// Testcontainers all do). One that Go can't read matches only a name
    /// that is written the same.
    pub fn name(&self, name: &str) -> bool {
        self.any("name", |p| p == name || super::goregex::matches(p, name) == Some(true))
    }

    /// The `name` filter for a container, whose name Docker looks at with
    /// and without its slash.
    pub fn container_name(&self, name: &str) -> bool {
        let name = name.trim_start_matches('/');
        self.name(name) || self.name(&format!("/{name}"))
    }

    /// The numbers of a filter that takes some, refused as Docker refuses
    /// what is none.
    pub fn numbers(&self, key: &str) -> Result<Option<Vec<i64>>, String> {
        let number = |v: &String| v.parse().map_err(|_| format!("invalid filter '{key}={v}': strconv.Atoi: parsing \"{v}\": invalid syntax"));
        self.values(key).map(|v| v.iter().map(number).collect()).transpose()
    }

    /// The ports of a `publish` or `expose` filter: `80`, `80/udp` or
    /// `8000-8010/tcp`, as protocol, first and last.
    pub fn ports(&self, key: &str) -> Result<Vec<(String, u16, u16)>, String> {
        let mut out = Vec::new();
        for value in self.values(key).unwrap_or_default() {
            if value.contains(':') {
                return Err(format!("filter for '{key}' should not contain ':': {value}"));
            }
            let (range, proto) = value.split_once('/').unwrap_or((value, "tcp"));
            let (first, last) = range.split_once('-').unwrap_or((range, range));
            let (Ok(first), Ok(last)) = (first.parse(), last.parse()) else {
                return Err(format!("error while looking up for {key} {value}: invalid port"));
            };
            if last < first {
                return Err(format!("error while looking up for {key} {value}: invalid range specified for port: {range}"));
            }
            out.push((if proto.is_empty() { "tcp" } else { proto }.to_owned(), first, last));
        }
        Ok(out)
    }

    /// The `until` filter of a prune, read as Docker reads it: one time at
    /// most. What was created after it is kept.
    pub fn until(&self, now: std::time::SystemTime) -> Result<Option<super::time::Timestamp>, String> {
        match self.0.iter().find(|(k, _)| k == "until").map(|(_, v)| v.as_slice()) {
            None => Ok(None),
            Some([]) => Err("invalid filter 'until=[]'".into()),
            Some([v]) => super::time::docker_time(v, now).map(Some),
            Some(_) => Err("more than one until filter specified".into()),
        }
    }

    /// `true`/`1` or `false`/`0` for a boolean filter, if given. Anything
    /// else is refused, and so are both at once, as Docker refuses them: a
    /// prune would take one for the other and remove all images.
    pub fn bool(&self, key: &str) -> Result<Option<bool>, String> {
        let Some((_, values)) = self.0.iter().find(|(k, _)| k == key) else { return Ok(None) };
        let has = |words: [&str; 2]| values.iter().any(|v| words.contains(&v.as_str()));
        match (has(["1", "true"]), has(["0", "false"])) {
            (yes, no) if yes != no => Ok(Some(yes)),
            _ => Err(format!("invalid filter '{key}=[{}]'", values.join(" "))),
        }
    }
}

/// A pattern Go's `path.Match` refuses with `ErrBadPattern`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BadPattern;

/// Go's `path.Match`: `*` is any run of characters but `/`, `?` one
/// character but `/`, `[...]` a class of characters and ranges (`^`
/// negates it), and `\\` makes the next character literal. As in Go, a
/// malformed pattern is an error even where the name has already failed
/// to match before the malformed part.
pub fn path_match(pattern: &str, name: &str) -> Result<bool, BadPattern> {
    let (mut pattern, mut name) = (pattern, name);
    'chunks: while !pattern.is_empty() {
        let (star, chunk, rest) = scan_chunk(pattern);
        pattern = rest;
        if star && chunk.is_empty() {
            return Ok(!name.contains('/'));
        }
        let at_once = match_chunk(chunk, name);
        if let Ok(Some(t)) = at_once
            && (t.is_empty() || !pattern.is_empty())
        {
            name = t;
            continue;
        }
        at_once?;
        if star {
            for (i, c) in name.char_indices() {
                if c == '/' {
                    break;
                }
                let skipped = &name[i + c.len_utf8()..];
                match match_chunk(chunk, skipped)? {
                    Some(t) if pattern.is_empty() && !t.is_empty() => continue,
                    Some(t) => {
                        name = t;
                        continue 'chunks;
                    }
                    None => {}
                }
            }
        }
        while !pattern.is_empty() {
            let (_, chunk, rest) = scan_chunk(pattern);
            pattern = rest;
            match_chunk(chunk, "")?;
        }
        return Ok(false);
    }
    Ok(name.is_empty())
}

/// The leading stars of `pattern`, the chunk up to the next star outside a
/// class, and the rest.
fn scan_chunk(pattern: &str) -> (bool, &str, &str) {
    let trimmed = pattern.trim_start_matches('*');
    let star = trimmed.len() != pattern.len();
    let bytes = trimmed.as_bytes();
    let (mut i, mut in_class) = (0, false);
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 1,
            b'[' => in_class = true,
            b']' => in_class = false,
            b'*' if !in_class => break,
            _ => {}
        }
        i += 1;
    }
    (star, &trimmed[..i], &trimmed[i..])
}

/// `chunk` against the start of `s`: the rest of `s` if it matches, None
/// if not, and the error for a malformed chunk, which is read to its end
/// either way.
fn match_chunk<'a>(mut chunk: &str, mut s: &'a str) -> Result<Option<&'a str>, BadPattern> {
    let mut failed = false;
    while let Some(c) = chunk.chars().next() {
        if !failed && s.is_empty() {
            failed = true;
        }
        match c {
            '[' => {
                let mut r = None;
                if !failed {
                    let next = s.chars().next().expect("s is not empty");
                    s = &s[next.len_utf8()..];
                    r = Some(next);
                }
                chunk = &chunk[1..];
                let negated = chunk.starts_with('^');
                if negated {
                    chunk = &chunk[1..];
                }
                let (mut matched, mut ranges) = (false, 0);
                loop {
                    if ranges > 0 && chunk.starts_with(']') {
                        chunk = &chunk[1..];
                        break;
                    }
                    let (lo, rest) = class_char(chunk)?;
                    chunk = rest;
                    let mut hi = lo;
                    if let Some(rest) = chunk.strip_prefix('-') {
                        (hi, chunk) = class_char(rest)?;
                    }
                    if r.is_some_and(|r| lo <= r && r <= hi) {
                        matched = true;
                    }
                    ranges += 1;
                }
                if matched == negated {
                    failed = true;
                }
            }
            '?' => {
                if !failed {
                    let next = s.chars().next().expect("s is not empty");
                    failed = next == '/';
                    s = &s[next.len_utf8()..];
                }
                chunk = &chunk[1..];
            }
            _ => {
                let literal = if c == '\\' {
                    chunk = &chunk[1..];
                    chunk.chars().next().ok_or(BadPattern)?
                } else {
                    c
                };
                if !failed {
                    let next = s.chars().next().expect("s is not empty");
                    failed = next != literal;
                    s = &s[next.len_utf8()..];
                }
                chunk = &chunk[literal.len_utf8()..];
            }
        }
    }
    Ok((!failed).then_some(s))
}

/// One character of a class, `\\` making the next literal: Go's `getEsc`,
/// which also refuses a class that ends there.
fn class_char(chunk: &str) -> Result<(char, &str), BadPattern> {
    let chunk = match chunk.chars().next() {
        None | Some('-' | ']') => return Err(BadPattern),
        Some('\\') => &chunk[1..],
        Some(_) => chunk,
    };
    let c = chunk.chars().next().ok_or(BadPattern)?;
    let rest = &chunk[c.len_utf8()..];
    if rest.is_empty() {
        return Err(BadPattern);
    }
    Ok((c, rest))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn parses_both_forms() {
        let f = Filters::parse(Some(r#"{"label":["a=b"],"status":{"running":true}}"#)).unwrap();
        assert_eq!(f.values("label").unwrap(), ["a=b"]);
        assert_eq!(f.values("status").unwrap(), ["running"]);
        assert!(f.values("name").is_none());
    }

    #[test]
    fn labels_and_together() {
        let f = Filters::parse(Some(r#"{"label":["p=x","s"]}"#)).unwrap();
        assert!(f.labels(&json!({"p":"x","s":"web"})));
        assert!(!f.labels(&json!({"p":"x"})));
        assert!(!f.labels(&json!({"p":"y","s":"web"})));
        assert!(Filters::default().labels(&json!({})));
    }

    #[test]
    fn values_or_together() {
        let f = Filters::parse(Some(r#"{"name":["a","b"]}"#)).unwrap();
        assert!(f.any("name", |n| n == "b"));
        assert!(!f.any("name", |n| n == "c"));
    }

    #[test]
    fn name_filter_is_anchored_like_docker() {
        let matches = |pattern: &str, name: &str| Filters::parse(Some(&json!({"name": [pattern]}).to_string())).unwrap().container_name(name);
        assert!(matches("^kind$", "kind"));
        assert!(!matches("^kind$", "kind-2"));
        assert!(!matches("^kind$", "mykind"));
        assert!(matches("^kind", "kind-2"));
        assert!(matches("plane$", "dev-control-plane"));
        assert!(matches("ind", "kind"));
        assert!(matches("^/web$", "web"));
        assert!(matches("^web$", "/web"));
        assert!(matches("^kind-[0-9]+$", "kind-12"));
        assert!(matches("^(web|db)$", "db") && !matches("^(web|db)$", "dbx"));
        assert!(!matches("(", "web") && matches("(", "("));
        let f = Filters::parse(Some(r#"{"name":["^kind$"]}"#)).unwrap();
        assert!(f.name("kind") && !f.name("kind-old"));
        assert!(f.any("status", |_| false));
    }

    #[test]
    fn rejects_unknown() {
        let f = Filters::parse(Some(r#"{"bogus":["x"]}"#)).unwrap();
        assert!(f.only(&["label"]).is_err());
        assert!(Filters::parse(Some("[1]")).is_err());
    }

    /// What a filter says is never passed over: a prune would remove more
    /// than was asked for.
    #[test]
    fn a_filter_that_cannot_be_read_is_refused() {
        for raw in [r#"{"until":[24]}"#, r#"{"until":24}"#, r#"{"label":{"keep":"true"}}"#, r#"{"label":{"keep":false}}"#, r#"{"label":[null]}"#, r#"{"label":null}"#] {
            assert_eq!(Filters::parse(Some(raw)).unwrap_err(), "invalid filter", "{raw}");
        }
        let bool = |raw: &str| Filters::parse(Some(raw)).unwrap().bool("dangling");
        assert_eq!(bool(r#"{"dangling":["false"]}"#), Ok(Some(false)));
        assert_eq!(bool(r#"{"dangling":["1","true"]}"#), Ok(Some(true)));
        assert_eq!(bool("{}"), Ok(None));
        for (raw, value) in [(r#"["false","true"]"#, "false true"), (r#"["True"]"#, "True"), ("[]", "")] {
            assert_eq!(bool(&format!(r#"{{"dangling":{raw}}}"#)), Err(format!("invalid filter 'dangling=[{value}]'")));
        }
        assert!(Filters::parse(Some(r#"{"until":[]}"#)).unwrap().until(std::time::SystemTime::now()).is_err());
        let ports = |v: &str| Filters::parse(Some(&json!({"publish": [v]}).to_string())).unwrap().ports("publish");
        assert_eq!(ports("80"), Ok(vec![("tcp".into(), 80, 80)]));
        assert_eq!(ports("80-90/udp"), Ok(vec![("udp".into(), 80, 90)]));
        for bad in ["x", "", "90-80", "8080:80", "99999", "-1"] {
            assert!(ports(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn path_match_is_gos() {
        // Go's path/match_test.go table.
        let cases: &[(&str, &str, Result<bool, BadPattern>)] = &[
            ("abc", "abc", Ok(true)),
            ("*", "abc", Ok(true)),
            ("*c", "abc", Ok(true)),
            ("a*", "a", Ok(true)),
            ("a*", "abc", Ok(true)),
            ("a*", "ab/c", Ok(false)),
            ("a*/b", "abc/b", Ok(true)),
            ("a*/b", "a/c/b", Ok(false)),
            ("a*b*c*d*e*/f", "axbxcxdxe/f", Ok(true)),
            ("a*b*c*d*e*/f", "axbxcxdxexxx/f", Ok(true)),
            ("a*b*c*d*e*/f", "axbxcxdxe/xxx/f", Ok(false)),
            ("a*b*c*d*e*/f", "axbxcxdxexxx/fff", Ok(false)),
            ("a*b?c*x", "abxbbxdbxebxczzx", Ok(true)),
            ("a*b?c*x", "abxbbxdbxebxczzy", Ok(false)),
            ("ab[c]", "abc", Ok(true)),
            ("ab[b-d]", "abc", Ok(true)),
            ("ab[e-g]", "abc", Ok(false)),
            ("ab[^c]", "abc", Ok(false)),
            ("ab[^b-d]", "abc", Ok(false)),
            ("ab[^e-g]", "abc", Ok(true)),
            ("a\\*b", "a*b", Ok(true)),
            ("a\\*b", "ab", Ok(false)),
            ("a?b", "a☺b", Ok(true)),
            ("a[^a]b", "a☺b", Ok(true)),
            ("a???b", "a☺b", Ok(false)),
            ("a[^a][^a][^a]b", "a☺b", Ok(false)),
            ("[a-ζ]*", "α", Ok(true)),
            ("*[a-ζ]", "A", Ok(false)),
            ("a?b", "a/b", Ok(false)),
            ("a*b", "a/b", Ok(false)),
            ("[\\]a]", "]", Ok(true)),
            ("[\\-]", "-", Ok(true)),
            ("[x\\-]", "x", Ok(true)),
            ("[x\\-]", "-", Ok(true)),
            ("[x\\-]", "z", Ok(false)),
            ("[\\-x]", "x", Ok(true)),
            ("[\\-x]", "-", Ok(true)),
            ("[\\-x]", "a", Ok(false)),
            ("[]a]", "]", Err(BadPattern)),
            ("[-]", "-", Err(BadPattern)),
            ("[x-]", "x", Err(BadPattern)),
            ("[x-]", "-", Err(BadPattern)),
            ("[x-]", "z", Err(BadPattern)),
            ("[-x]", "x", Err(BadPattern)),
            ("[-x]", "-", Err(BadPattern)),
            ("[-x]", "a", Err(BadPattern)),
            ("\\", "a", Err(BadPattern)),
            ("[a-b-c]", "a", Err(BadPattern)),
            ("[", "a", Err(BadPattern)),
            ("[^", "a", Err(BadPattern)),
            ("[^bc", "a", Err(BadPattern)),
            ("a[", "a", Err(BadPattern)),
            ("a[", "ab", Err(BadPattern)),
            ("a[", "x", Err(BadPattern)),
            ("a/b[", "x", Err(BadPattern)),
            ("*x", "xxx", Ok(true)),
        ];
        for (pattern, name, want) in cases {
            assert_eq!(path_match(pattern, name), *want, "path.Match({pattern:?}, {name:?})");
        }
    }
}
