//! `--change` for `docker commit` and `docker import`: Dockerfile
//! instructions applied to an image config, as Docker's `BuildFromConfig`
//! applies them. Only the instructions that change metadata are allowed.

use serde_json::{Value, json};

use super::engine::Error;

fn bad(m: impl Into<String>) -> Error {
    Error::BadRequest(m.into())
}

/// Applies every line of every change, in order, to `cfg` (an image
/// config: the instructions change its `config`).
pub(super) fn apply<'a>(cfg: &mut Value, changes: impl IntoIterator<Item = &'a str>) -> Result<(), Error> {
    if !cfg["config"].is_object() {
        cfg["config"] = json!({});
    }
    let c = &mut cfg["config"];
    let mut cmd_set = false;
    for line in changes.into_iter().flat_map(str::lines).map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#')) {
        let (instr, rest) = line.split_once(char::is_whitespace).map_or((line, ""), |(i, r)| (i, r.trim()));
        let instr = instr.to_ascii_uppercase();
        let env = env_of(c);
        match instr.as_str() {
            "CMD" => {
                c["Cmd"] = command(rest, c);
                cmd_set = true;
            }
            "ENTRYPOINT" => {
                c["Entrypoint"] = command(rest, c);
                if !cmd_set {
                    c["Cmd"] = Value::Null;
                }
            }
            "ENV" => {
                for (k, v) in name_values(rest, "ENV")? {
                    let (k, v) = (expand(&k, &env_of(c))?, expand(&v, &env_of(c))?);
                    let mut list: Vec<Value> = c["Env"].as_array().cloned().unwrap_or_default();
                    let entry = Value::from(format!("{k}={v}"));
                    match list.iter().position(|e| e.as_str().and_then(|e| e.split_once('=')).is_some_and(|(n, _)| n == k)) {
                        Some(i) => list[i] = entry,
                        None => list.push(entry),
                    }
                    c["Env"] = list.into();
                }
            }
            "LABEL" => {
                for (k, v) in name_values(rest, "LABEL")? {
                    let (k, v) = (expand(&k, &env)?, expand(&v, &env)?);
                    if !c["Labels"].is_object() {
                        c["Labels"] = json!({});
                    }
                    c["Labels"][k] = v.into();
                }
            }
            "WORKDIR" => {
                let dir = expand(rest, &env)?;
                if dir.is_empty() {
                    return Err(bad("WORKDIR requires exactly one argument"));
                }
                let base = c["WorkingDir"].as_str().filter(|w| !w.is_empty()).unwrap_or("/").to_owned();
                c["WorkingDir"] = clean_path(&if dir.starts_with('/') { dir } else { format!("{base}/{dir}") }).into();
            }
            "USER" => c["User"] = expand(rest, &env)?.into(),
            "EXPOSE" => {
                if !c["ExposedPorts"].is_object() {
                    c["ExposedPorts"] = json!({});
                }
                for word in words(rest) {
                    for port in port_specs(&expand(&word, &env)?)? {
                        c["ExposedPorts"][port] = json!({});
                    }
                }
            }
            "VOLUME" => {
                let list = match serde_json::from_str::<Vec<String>>(rest) {
                    Ok(v) => v,
                    Err(_) => words(rest),
                };
                if !c["Volumes"].is_object() {
                    c["Volumes"] = json!({});
                }
                for v in list {
                    let v = expand(&v, &env)?;
                    if v.trim().is_empty() {
                        return Err(bad("VOLUME specified can not be an empty string"));
                    }
                    c["Volumes"][v] = json!({});
                }
            }
            "STOPSIGNAL" => {
                let sig = expand(rest, &env)?;
                super::api::parse_signal(&sig).map_err(bad)?;
                c["StopSignal"] = sig.into();
            }
            "HEALTHCHECK" => c["Healthcheck"] = healthcheck(rest)?,
            "ONBUILD" => {
                let trigger = rest.split_whitespace().next().unwrap_or("").to_ascii_uppercase();
                match trigger.as_str() {
                    "" => return Err(bad("ONBUILD requires at least one argument")),
                    "ONBUILD" => return Err(bad("Chaining ONBUILD via `ONBUILD ONBUILD` isn't allowed")),
                    "FROM" | "MAINTAINER" => return Err(bad(format!("{trigger} isn't allowed as an ONBUILD trigger"))),
                    _ => {}
                }
                let mut list: Vec<Value> = c["OnBuild"].as_array().cloned().unwrap_or_default();
                list.push(rest.into());
                c["OnBuild"] = list.into();
            }
            other => return Err(bad(format!("{other} is not a valid change command"))),
        }
    }
    Ok(())
}

fn env_of(c: &Value) -> Vec<(String, String)> {
    c["Env"].as_array().into_iter().flatten().filter_map(Value::as_str).filter_map(|e| e.split_once('=')).map(|(k, v)| (k.to_owned(), v.to_owned())).collect()
}

/// The exec form (a JSON array of strings) as it is; anything else is the
/// shell form, run by the config's shell (`/bin/sh -c` by default).
fn command(rest: &str, c: &Value) -> Value {
    if let Ok(v) = serde_json::from_str::<Vec<String>>(rest) {
        return json!(v);
    }
    let mut shell: Vec<Value> = c["Shell"].as_array().filter(|s| !s.is_empty()).cloned().unwrap_or_else(|| vec!["/bin/sh".into(), "-c".into()]);
    shell.push(rest.into());
    shell.into()
}

/// `KEY name=value ...`, or the old `KEY name value` (one pair, the value
/// the rest of the line): Docker's `parseNameVal`. Names and values are
/// still to be expanded.
fn name_values(rest: &str, key: &str) -> Result<Vec<(String, String)>, Error> {
    let words = words(rest);
    let Some(first) = words.first() else { return Err(bad(format!("{key} requires at least one argument"))) };
    if !first.contains('=') {
        return match rest.split_once(char::is_whitespace) {
            Some((name, value)) => Ok(vec![(name.to_owned(), value.trim_start().to_owned())]),
            None => Err(bad(format!("{key} must have two arguments"))),
        };
    }
    words
        .into_iter()
        .map(|w| match w.split_once('=') {
            Some((k, v)) => Ok((k.to_owned(), v.to_owned())),
            None => Err(bad(format!("Syntax error - can't find = in {w:?}. Must be of the form: name=value"))),
        })
        .collect()
}

/// Splits on blanks outside quotes, keeping quotes and escapes for
/// [`expand`]: Docker's `parseWords`.
fn words(rest: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut word = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let mut chars = rest.chars().peekable();
    while let Some(ch) = chars.next() {
        match quote {
            None if ch.is_whitespace() => {
                if started {
                    out.push(std::mem::take(&mut word));
                    started = false;
                }
            }
            None => {
                started = true;
                if ch == '\'' || ch == '"' {
                    quote = Some(ch);
                }
                word.push(ch);
                if ch == '\\'
                    && let Some(next) = chars.next()
                {
                    word.push(next);
                }
            }
            Some(q) => {
                word.push(ch);
                if ch == q {
                    quote = None;
                } else if ch == '\\'
                    && q != '\''
                    && let Some(next) = chars.next()
                {
                    word.push(next);
                }
            }
        }
    }
    if started {
        out.push(word);
    }
    out
}

/// One word with its quotes removed, escapes applied and variables
/// (`$NAME`, `${NAME}`, `${NAME:-word}`, `${NAME:+word}`) expanded from
/// `env`, as Docker's `ProcessWord` does. Single quotes keep everything.
fn expand(word: &str, env: &[(String, String)]) -> Result<String, Error> {
    let lookup = |name: &str| env.iter().rev().find(|(k, _)| k == name).map(|(_, v)| v.clone());
    let mut out = String::new();
    let chars: Vec<char> = word.chars().collect();
    let mut i = 0;
    let mut quote: Option<char> = None;
    while i < chars.len() {
        let ch = chars[i];
        i += 1;
        match (quote, ch) {
            (Some('\''), '\'') | (Some('"'), '"') => quote = None,
            (Some('\''), _) => out.push(ch),
            (None, '\'' | '"') => quote = Some(ch),
            (None, '\\') => {
                if let Some(&next) = chars.get(i) {
                    out.push(next);
                    i += 1;
                }
            }
            (Some('"'), '\\') => match chars.get(i) {
                Some(&next @ ('"' | '\\' | '$')) => {
                    out.push(next);
                    i += 1;
                }
                _ => out.push('\\'),
            },
            (_, '$') => {
                if chars.get(i) == Some(&'{') {
                    let end = chars[i..].iter().position(|&c| c == '}').map(|p| i + p).ok_or_else(|| bad(format!("missing '}}' in {word:?}")))?;
                    let inner: String = chars[i + 1..end].iter().collect();
                    i = end + 1;
                    let (name, op) = match inner.find([':', '-', '+']) {
                        Some(p) => (&inner[..p], &inner[p..]),
                        None => (inner.as_str(), ""),
                    };
                    let value = lookup(name);
                    let set = |empty_counts: bool| value.as_deref().is_some_and(|v| !(empty_counts && v.is_empty()));
                    let text = match op.split_at(op.len().min(if op.starts_with(':') { 2 } else { 1 })) {
                        ("", _) => value.unwrap_or_default(),
                        (":-", w) => if set(true) { value.unwrap_or_default() } else { expand(w, env)? },
                        ("-", w) => if set(false) { value.unwrap_or_default() } else { expand(w, env)? },
                        (":+", w) => if set(true) { expand(w, env)? } else { String::new() },
                        ("+", w) => if set(false) { expand(w, env)? } else { String::new() },
                        _ => return Err(bad(format!("unsupported modifier in {word:?}"))),
                    };
                    out.push_str(&text);
                } else {
                    let len = chars[i..].iter().take_while(|c| c.is_ascii_alphanumeric() || **c == '_').count();
                    if len == 0 {
                        out.push('$');
                    } else {
                        let name: String = chars[i..i + len].iter().collect();
                        i += len;
                        out.push_str(&lookup(&name).unwrap_or_default());
                    }
                }
            }
            _ => out.push(ch),
        }
    }
    Ok(out)
}

/// `8080`, `53/udp`, `8000-8002/tcp`: the ExposedPorts keys a spec names.
fn port_specs(spec: &str) -> Result<Vec<String>, Error> {
    let (ports, proto) = spec.split_once('/').unwrap_or((spec, "tcp"));
    let proto = proto.to_ascii_lowercase();
    let invalid = || bad(format!("invalid containerPort: {ports}"));
    if !matches!(proto.as_str(), "tcp" | "udp" | "sctp") {
        return Err(bad(format!("invalid proto: {proto}")));
    }
    let (low, high) = ports.split_once('-').unwrap_or((ports, ports));
    let (low, high): (u16, u16) = (low.parse().map_err(|_| invalid())?, high.parse().map_err(|_| invalid())?);
    if high < low {
        return Err(invalid());
    }
    Ok((low..=high).map(|p| format!("{p}/{proto}")).collect())
}

/// `HEALTHCHECK [--interval=…] [--timeout=…] [--start-period=…]
/// [--start-interval=…] [--retries=…] CMD …`, or `HEALTHCHECK NONE`.
fn healthcheck(rest: &str) -> Result<Value, Error> {
    let mut hc = json!({});
    let mut rest = rest.trim();
    while let Some(flag) = rest.strip_prefix("--") {
        let (opt, tail) = flag.split_once(char::is_whitespace).unwrap_or((flag, ""));
        let (name, value) = opt.split_once('=').ok_or_else(|| bad(format!("flag --{opt} needs a value")))?;
        let field = match name {
            "interval" => "Interval",
            "timeout" => "Timeout",
            "start-period" => "StartPeriod",
            "start-interval" => "StartInterval",
            "retries" => {
                let n: i64 = value.parse().map_err(|_| bad(format!("invalid value {value:?} for flag --retries")))?;
                if n < 0 {
                    return Err(bad("--retries cannot be negative"));
                }
                if n > 0 {
                    hc["Retries"] = n.into();
                }
                rest = tail.trim_start();
                continue;
            }
            _ => return Err(bad(format!("unknown flag: --{name}"))),
        };
        let ns = super::time::go_parse_duration(value).map_err(|_| bad(format!("invalid duration {value:?} for flag --{name}")))?;
        if ns != 0 && ns < 1_000_000 {
            return Err(bad(format!("{field} {value:?} cannot be less than 1ms")));
        }
        if ns < 0 {
            return Err(bad(format!("{field} {value:?} cannot be negative")));
        }
        if ns > 0 {
            hc[field] = ns.into();
        }
        rest = tail.trim_start();
    }
    let (kind, cmd) = rest.split_once(char::is_whitespace).map_or((rest, ""), |(k, c)| (k, c.trim()));
    match kind.to_ascii_uppercase().as_str() {
        "NONE" if cmd.is_empty() && hc.as_object().is_some_and(|o| o.is_empty()) => Ok(json!({"Test": ["NONE"]})),
        "NONE" => Err(bad("HEALTHCHECK NONE takes no arguments")),
        "CMD" if cmd.is_empty() => Err(bad("Missing command after HEALTHCHECK CMD")),
        "CMD" => {
            let test = match serde_json::from_str::<Vec<String>>(cmd) {
                Ok(args) => std::iter::once("CMD".to_owned()).chain(args).collect(),
                Err(_) => vec!["CMD-SHELL".to_owned(), cmd.to_owned()],
            };
            hc["Test"] = json!(test);
            Ok(hc)
        }
        other => Err(bad(format!("Unknown type {other:?} in HEALTHCHECK (try CMD)"))),
    }
}

/// A path with `.`, `..` and repeated slashes resolved, as Go's
/// `filepath.Clean` gives it for an absolute path.
pub(super) fn clean_path(p: &str) -> String {
    let mut parts: Vec<&str> = Vec::new();
    for part in p.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            other => parts.push(other),
        }
    }
    format!("/{}", parts.join("/"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn applied(changes: &[&str]) -> Value {
        let mut cfg = json!({"config": {"Env": ["PATH=/usr/bin:/bin"], "Cmd": ["/bin/sh"]}});
        apply(&mut cfg, changes.iter().copied()).unwrap();
        cfg["config"].take()
    }

    fn refused(change: &str) -> String {
        match apply(&mut json!({}), [change]) {
            Err(Error::BadRequest(m)) => m,
            other => panic!("{change}: {other:?}"),
        }
    }

    #[test]
    fn env_and_label_take_several_pairs_quotes_and_variables() {
        let c = applied(&[r#"ENV A=1 B="two words" C='$A'"#, "ENV D three four", "ENV PATH=$PATH:/opt/bin E=${A}x F=${NOPE:-dflt} G=${A:+set}"]);
        assert_eq!(c["Env"], json!(["PATH=/usr/bin:/bin:/opt/bin", "A=1", "B=two words", "C=$A", "D=three four", "E=1x", "F=dflt", "G=set"]));
        let c = applied(&[r#"LABEL x=1 y="2 3" z=a\ b"#, "LABEL legacy some value"]);
        assert_eq!(c["Labels"], json!({"x": "1", "y": "2 3", "z": "a b", "legacy": "some value"}));
        assert_eq!(refused("ENV A=1 B"), "Syntax error - can't find = in \"B\". Must be of the form: name=value");
        assert_eq!(refused("ENV"), "ENV requires at least one argument");
        assert_eq!(refused("ENV lonely"), "ENV must have two arguments");
    }

    #[test]
    fn commands_and_the_cmd_an_entrypoint_resets() {
        let c = applied(&[r#"CMD ["/bin/echo", "hi"]"#]);
        assert_eq!(c["Cmd"], json!(["/bin/echo", "hi"]));
        let c = applied(&["CMD echo $HOME"]);
        assert_eq!(c["Cmd"], json!(["/bin/sh", "-c", "echo $HOME"]));
        let c = applied(&[r#"ENTRYPOINT ["/bin/app"]"#]);
        assert_eq!((c["Entrypoint"].clone(), c["Cmd"].clone()), (json!(["/bin/app"]), Value::Null));
        let c = applied(&["CMD run", r#"ENTRYPOINT ["/bin/app"]"#]);
        assert_eq!(c["Cmd"], json!(["/bin/sh", "-c", "run"]));
    }

    #[test]
    fn paths_ports_volumes_and_signals() {
        let c = applied(&["WORKDIR /srv", "WORKDIR sub/../app", "USER nobody", "EXPOSE 8080 53/udp 9000-9001", "VOLUME /data", r#"VOLUME ["/a", "/b"]"#, "STOPSIGNAL SIGINT"]);
        assert_eq!(c["WorkingDir"], "/srv/app");
        assert_eq!(c["User"], "nobody");
        assert_eq!(c["ExposedPorts"], json!({"8080/tcp": {}, "53/udp": {}, "9000/tcp": {}, "9001/tcp": {}}));
        assert_eq!(c["Volumes"], json!({"/data": {}, "/a": {}, "/b": {}}));
        assert_eq!(c["StopSignal"], "SIGINT");
        assert_eq!(refused("STOPSIGNAL SIGNOPE"), "invalid signal: SIGNOPE");
        assert_eq!(refused("EXPOSE http"), "invalid containerPort: http");
    }

    #[test]
    fn healthchecks_and_triggers() {
        let c = applied(&["HEALTHCHECK --interval=5s --retries=3 CMD true", "ONBUILD RUN echo hi", "ONBUILD COPY . /app"]);
        assert_eq!(c["Healthcheck"], json!({"Test": ["CMD-SHELL", "true"], "Interval": 5_000_000_000i64, "Retries": 3}));
        assert_eq!(c["OnBuild"], json!(["RUN echo hi", "COPY . /app"]));
        assert_eq!(applied(&[r#"HEALTHCHECK CMD ["curl", "-f", "x"]"#])["Healthcheck"], json!({"Test": ["CMD", "curl", "-f", "x"]}));
        assert_eq!(applied(&["HEALTHCHECK NONE"])["Healthcheck"], json!({"Test": ["NONE"]}));
        assert_eq!(refused("ONBUILD FROM x"), "FROM isn't allowed as an ONBUILD trigger");
        assert_eq!(refused("HEALTHCHECK --interval=1us CMD true"), "Interval \"1us\" cannot be less than 1ms");
    }

    #[test]
    fn build_steps_are_not_changes() {
        for (change, word) in [("RUN echo", "RUN"), ("FROM alpine", "FROM"), ("copy a b", "COPY"), ("SHELL [\"sh\"]", "SHELL")] {
            assert_eq!(refused(change), format!("{word} is not a valid change command"));
        }
    }
}
