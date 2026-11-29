//! Flag parsing with the grammar of `spf13/pflag`, which the Docker CLI uses:
//! `--name=value`, `--name value`, `-n value`, `-nvalue`, `-n=value`,
//! grouped short booleans (`-aq`), `--` ending the flags, and a lone `-` as
//! an argument. A value flag takes the next argument even when it starts
//! with `-`, as pflag does.

/// What a flag takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    /// No value; `--name=false` is accepted.
    Bool,
    /// A value, shown in help and errors as the given type name
    /// (`string`, `int`, `filter`, `list`).
    Value(&'static str),
}

/// Checks a flag's value as pflag's `Value.Set` does while it parses; the
/// error is the text after `invalid argument "V" for "FLAG" flag: `.
pub type Check = fn(&str) -> Result<(), String>;

/// One flag of a command.
#[derive(Clone, Copy, Debug)]
pub struct Spec {
    pub long: &'static str,
    pub short: Option<char>,
    pub kind: Kind,
    pub check: Option<Check>,
}

impl Spec {
    pub const fn bool(long: &'static str, short: Option<char>) -> Self {
        Spec { long, short, kind: Kind::Bool, check: None }
    }

    pub const fn value(long: &'static str, short: Option<char>, type_name: &'static str) -> Self {
        Spec { long, short, kind: Kind::Value(type_name), check: None }
    }

    /// A value flag whose value is checked as it is parsed, so a bad one is
    /// a usage error before any argument count is.
    pub const fn checked(long: &'static str, short: Option<char>, type_name: &'static str, check: Check) -> Self {
        Spec { long, short, kind: Kind::Value(type_name), check: Some(check) }
    }

    fn accept(&self, value: String) -> Result<String, String> {
        match self.check.map(|check| check(&value)) {
            Some(Err(e)) => Err(format!("invalid argument \"{value}\" for \"{}\" flag: {e}", self.display())),
            _ => Ok(value),
        }
    }

    /// `-a, --all` or `--all`, as pflag names a flag in errors.
    pub fn display(&self) -> String {
        match self.short {
            Some(c) => format!("-{c}, --{}", self.long),
            None => format!("--{}", self.long),
        }
    }
}

/// The flags given, in order, and the remaining arguments.
#[derive(Debug, Default)]
pub struct Parsed {
    /// `(long name, value)`; a boolean's value is `"true"` or `"false"`.
    pub flags: Vec<(&'static str, String)>,
    pub args: Vec<String>,
    /// `--help` or `-h` was given.
    pub help: bool,
    /// `-h` (not `--help`) was given.
    pub short_help: bool,
}

impl Parsed {
    /// The last value of a flag.
    pub fn last(&self, long: &str) -> Option<&str> {
        self.flags.iter().rev().find(|(name, _)| *name == long).map(|(_, v)| v.as_str())
    }

    /// Every value of a repeatable flag, in order.
    pub fn all(&self, long: &str) -> Vec<&str> {
        self.flags.iter().filter(|(name, _)| *name == long).map(|(_, v)| v.as_str()).collect()
    }

    pub fn is_set(&self, long: &str) -> bool {
        self.flags.iter().any(|(name, _)| *name == long)
    }

    /// A boolean flag's final value; `false` when absent.
    pub fn bool(&self, long: &str) -> bool {
        self.last(long) == Some("true")
    }
}

/// Parses `args` against `specs`. With `interspersed` false, parsing stops at
/// the first argument that is not a flag, as `docker run IMAGE ARGS...` and
/// the global options need. Errors are pflag's messages.
pub fn parse(specs: &[Spec], args: &[String], interspersed: bool) -> Result<Parsed, String> {
    let mut parsed = Parsed::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        i += 1;
        if arg.len() < 2 || !arg.starts_with('-') {
            parsed.args.push(arg.clone());
            if !interspersed {
                parsed.args.extend(args[i..].iter().cloned());
                return Ok(parsed);
            }
            continue;
        }
        if arg == "--" {
            parsed.args.extend(args[i..].iter().cloned());
            return Ok(parsed);
        }
        if let Some(body) = arg.strip_prefix("--") {
            let (name, inline) = match body.split_once('=') {
                Some((name, value)) => (name, Some(value)),
                None => (body, None),
            };
            if name.is_empty() || name.starts_with('-') || name.starts_with('=') {
                return Err(format!("bad flag syntax: {arg}"));
            }
            if name == "help" {
                match inline.map(parse_bool) {
                    None | Some(Some(true)) => parsed.help = true,
                    Some(Some(false)) => {}
                    Some(None) => return Err(format!("invalid argument \"{}\" for \"-h, --help\" flag: strconv.ParseBool: parsing \"{}\": invalid syntax", inline.unwrap_or(""), inline.unwrap_or(""))),
                }
                continue;
            }
            let Some(spec) = specs.iter().find(|s| s.long == name) else {
                return Err(format!("unknown flag: --{name}"));
            };
            let value = match (spec.kind, inline) {
                (Kind::Bool, None) => "true".to_owned(),
                (Kind::Bool, Some(v)) => bool_value(spec, v)?,
                (Kind::Value(_), Some(v)) => spec.accept(v.to_owned())?,
                (Kind::Value(_), None) => {
                    let Some(next) = args.get(i) else { return Err(format!("flag needs an argument: --{name}")) };
                    i += 1;
                    spec.accept(next.clone())?
                }
            };
            parsed.flags.push((spec.long, value));
            continue;
        }
        let shorts = &arg[1..];
        for (at, c) in shorts.char_indices() {
            let rest = &shorts[at + c.len_utf8()..];
            if c == 'h' && !specs.iter().any(|s| s.short == Some('h')) {
                parsed.help = true;
                parsed.short_help = true;
                if let Some(v) = rest.strip_prefix('=') {
                    if parse_bool(v) == Some(false) {
                        parsed.help = false;
                        parsed.short_help = false;
                    }
                    break;
                }
                continue;
            }
            let Some(spec) = specs.iter().find(|s| s.short == Some(c)) else {
                return Err(format!("unknown shorthand flag: '{c}' in {arg}"));
            };
            match spec.kind {
                Kind::Bool => {
                    if let Some(v) = rest.strip_prefix('=') {
                        let value = bool_value(spec, v)?;
                        parsed.flags.push((spec.long, value));
                        break;
                    }
                    parsed.flags.push((spec.long, "true".to_owned()));
                }
                Kind::Value(_) => {
                    let value = if let Some(v) = rest.strip_prefix('=') {
                        v.to_owned()
                    } else if !rest.is_empty() {
                        rest.to_owned()
                    } else if let Some(next) = args.get(i) {
                        i += 1;
                        next.clone()
                    } else {
                        return Err(format!("flag needs an argument: '{c}' in -{c}"));
                    };
                    let value = spec.accept(value)?;
                    parsed.flags.push((spec.long, value));
                    break;
                }
            }
        }
    }
    Ok(parsed)
}

fn bool_value(spec: &Spec, v: &str) -> Result<String, String> {
    match parse_bool(v) {
        Some(b) => Ok(b.to_string()),
        None => Err(format!("invalid argument \"{v}\" for \"{}\" flag: strconv.ParseBool: parsing \"{v}\": invalid syntax", spec.display())),
    }
}

/// Go's `strconv.ParseBool`.
pub fn parse_bool(v: &str) -> Option<bool> {
    match v {
        "1" | "t" | "T" | "TRUE" | "true" | "True" => Some(true),
        "0" | "f" | "F" | "FALSE" | "false" | "False" => Some(false),
        _ => None,
    }
}

/// Go's `strconv.ParseInt(v, 0, 64)` as pflag's `int` flags use it, with
/// its error text.
pub fn parse_int(spec: &Spec, v: &str) -> Result<i64, String> {
    let invalid = |what: &str| format!("invalid argument \"{v}\" for \"{}\" flag: strconv.ParseInt: parsing \"{v}\": {what}", spec.display());
    let (negative, digits) = match v.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, v.strip_prefix('+').unwrap_or(v)),
    };
    let (radix, digits) = if let Some(d) = digits.strip_prefix("0x").or_else(|| digits.strip_prefix("0X")) {
        (16, d)
    } else if let Some(d) = digits.strip_prefix("0b").or_else(|| digits.strip_prefix("0B")) {
        (2, d)
    } else if let Some(d) = digits.strip_prefix("0o").or_else(|| digits.strip_prefix("0O")) {
        (8, d)
    } else if digits.len() > 1 && digits.starts_with('0') {
        (8, &digits[1..])
    } else {
        (10, digits)
    };
    let cleaned: String = digits.chars().filter(|c| *c != '_').collect();
    if cleaned.is_empty() || !cleaned.chars().all(|c| c.is_digit(radix)) {
        return Err(invalid("invalid syntax"));
    }
    let magnitude = u128::from_str_radix(&cleaned, radix).map_err(|_| invalid("value out of range"))?;
    let value = if negative { -(magnitude as i128) } else { magnitude as i128 };
    i64::try_from(value).map_err(|_| invalid("value out of range"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SPECS: &[Spec] = &[Spec::bool("all", Some('a')), Spec::bool("quiet", Some('q')), Spec::value("format", None, "string"), Spec::value("filter", Some('f'), "filter")];

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| (*s).to_owned()).collect()
    }

    #[test]
    fn long_short_grouped_and_inline_forms() {
        let p = parse(SPECS, &args(&["-aq", "--format={{.ID}}", "-flabel=a", "-f", "name=b", "--filter", "-x", "--all=false"]), true).unwrap();
        assert!(!p.bool("all"));
        assert!(p.bool("quiet"));
        assert_eq!(p.last("format"), Some("{{.ID}}"));
        assert_eq!(p.all("filter"), vec!["label=a", "name=b", "-x"]);
        let p = parse(SPECS, &args(&["-f=x=y"]), true).unwrap();
        assert_eq!(p.all("filter"), vec!["x=y"]);
    }

    #[test]
    fn errors_use_pflag_wording() {
        assert_eq!(parse(SPECS, &args(&["--bogus"]), true).unwrap_err(), "unknown flag: --bogus");
        assert_eq!(parse(SPECS, &args(&["-ax"]), true).unwrap_err(), "unknown shorthand flag: 'x' in -ax");
        assert_eq!(parse(SPECS, &args(&["--format"]), true).unwrap_err(), "flag needs an argument: --format");
        assert_eq!(parse(SPECS, &args(&["-f"]), true).unwrap_err(), "flag needs an argument: 'f' in -f");
        assert_eq!(parse(SPECS, &args(&["--all=maybe"]), true).unwrap_err(), "invalid argument \"maybe\" for \"-a, --all\" flag: strconv.ParseBool: parsing \"maybe\": invalid syntax");
    }

    #[test]
    fn dash_dash_and_interspersed_boundaries() {
        let p = parse(SPECS, &args(&["-a", "--", "--help", "-q"]), true).unwrap();
        assert!(!p.help && !p.bool("quiet"));
        assert_eq!(p.args, args(&["--help", "-q"]));
        let p = parse(SPECS, &args(&["alpine", "--help", "-a"]), false).unwrap();
        assert!(!p.help && !p.bool("all"));
        assert_eq!(p.args, args(&["alpine", "--help", "-a"]));
        let p = parse(SPECS, &args(&["x", "--help", "-"]), true).unwrap();
        assert!(p.help);
        assert_eq!(p.args, args(&["x", "-"]));
    }

    #[test]
    fn ints_follow_strconv() {
        let spec = Spec::value("last", Some('n'), "int");
        assert_eq!(parse_int(&spec, "-1"), Ok(-1));
        assert_eq!(parse_int(&spec, "0x10"), Ok(16));
        assert_eq!(parse_int(&spec, "010"), Ok(8));
        assert_eq!(parse_int(&spec, "abc").unwrap_err(), "invalid argument \"abc\" for \"-n, --last\" flag: strconv.ParseInt: parsing \"abc\": invalid syntax");
    }
}
