//! Plugin hooks, as Docker CLI 29.10.0 runs them (`cmd/docker`'s
//! `runDocker`, `cli-plugins/manager/hooks.go`, `cli-plugins/hooks`): when
//! hooks are enabled and stdout is a terminal, after a command the client
//! prints the command's error, then asks each plugin whose `config.json`
//! `plugins.NAME.hooks` (or, after an error, `error-hooks`) names the
//! command for a message, and prints the messages on stderr.

use std::process::{Command, Stdio};
use std::rc::Rc;

use serde_json::Value as Json;

use super::flags::{Kind, Parsed, Spec};
use super::log;
use super::plugins;
use super::streams;
use super::template::{Funcs, Options, Template};
use super::value::{Marshal, Missing, Object, Value};
use super::{Cli, Exit, Failure};

/// The plugin subcommand that answers a hook (`metadata.HookSubcommandName`).
const HOOK_SUBCOMMAND: &str = "docker-cli-plugin-hooks";
/// `hooks.maxMessages`.
const MAX_MESSAGES: usize = 10;
const WHATS_NEXT: &str = "\n\x1b[1mWhat's next:\x1b[0m\n";

/// The command a run invoked, which the hooks are matched against.
#[derive(Clone, Debug)]
pub enum Invoked {
    /// A command of this client: its path without the program (`ps`,
    /// `image ls`), its flags and Docker's help for them, what its flags
    /// parsed to once they did, and the values it gave flags as it began
    /// to run.
    Command { path: String, specs: &'static [Spec], help: &'static str, parsed: Option<Parsed>, set: Vec<(&'static str, String)> },
    /// A plugin, with the arguments after the global options, its name
    /// first.
    Plugin { args: Vec<String> },
}

/// `HooksEnabled`: `DOCKER_CLI_HOOKS`, else `DOCKER_CLI_HINTS`, else
/// `config.json`'s `features.hooks`, each read as `strconv.ParseBool`
/// reads it; off otherwise.
fn enabled(cli: &Cli) -> bool {
    for name in ["DOCKER_CLI_HOOKS", "DOCKER_CLI_HINTS"] {
        if let Some(value) = cli.env.get(name) {
            return plugins::parse_bool(value).unwrap_or(false);
        }
    }
    match cli.config.document.get("features").and_then(|f| f.get("hooks")).and_then(Json::as_str) {
        Some(value) => plugins::parse_bool(value).unwrap_or(false),
        None => false,
    }
}

/// What `runDocker` does after the command: with hooks enabled and stdout a
/// terminal, the command's error printed first, then the hooks' messages.
/// The error then leaves nothing more to print.
pub fn after(cli: &mut Cli, result: Result<(), Failure>) -> Result<(), Failure> {
    let Some(invoked) = cli.invoked.take() else { return result };
    if !streams::STDOUT.is_terminal() || !enabled(cli) || matches!(&result, Err(Failure { exit: Exit::Abort(_), .. })) {
        return result;
    }
    let (error, result) = match result {
        Ok(()) => (String::new(), Ok(())),
        Err(failure) if failure.message.is_empty() => {
            let code = match failure.exit {
                Exit::Code(code) | Exit::Abort(code) => i32::from(code),
                Exit::Signal(signal) => 128 + signal,
            };
            (format!("exited with code {code}"), Err(failure))
        }
        Err(failure) => {
            if !matches!(failure.exit, Exit::Signal(_)) {
                let _ = cli.err(&format!("{}\n", failure.message));
            }
            let error = failure.message.clone();
            (error, Err(Failure { message: String::new(), ..failure }))
        }
    };
    let messages = collect(cli, &invoked, &error);
    print(cli, &invoked, &messages);
    result
}

/// `invokeAndCollectHooks`: each configured plugin whose hooks match, in
/// the order of `config.json`'s `plugins` (Go ranges over its map).
fn collect(cli: &Cli, invoked: &Invoked, error: &str) -> Vec<(i64, String)> {
    let Some(Json::Object(configured)) = cli.config.document.get("plugins") else { return Vec::new() };
    let command = match invoked {
        Invoked::Command { path, .. } => path.clone(),
        Invoked::Plugin { args } => args.join(" "),
    };
    let broken = if cli.debug_enabled() { plugins::BrokenLinks::Keep } else { plugins::BrokenLinks::Skip };
    let mut collected = Vec::new();
    for (name, settings) in configured {
        let setting = |key: &str| settings.get(key).and_then(Json::as_str).unwrap_or("");
        let Some(matched) = matching(setting("hooks"), &command).or_else(|| (!error.is_empty()).then(|| matching(setting("error-hooks"), &command)).flatten()) else { continue };
        let Some(plugin) = plugins::get(&cli.config.plugins, name, broken) else {
            log::debug("Plugin hook invocation failed", &[("error", &format!("Error: No such CLI plugin: {name}")), ("plugin", name)]);
            continue;
        };
        match ask(&plugin, &matched, &flags(invoked), error) {
            Ok(Some(message)) => collected.push(message),
            Ok(None) => {}
            Err(e) => log::debug("Plugin hook invocation failed", &[("error", &e), ("plugin", name)]),
        }
    }
    collected
}

/// `matchHookConfig`: the first configured command whose words begin the
/// invoked command's.
fn matching(configured: &str, command: &str) -> Option<String> {
    if configured.is_empty() {
        return None;
    }
    let words: Vec<&str> = command.split(' ').collect();
    configured.split(',').find(|hook| {
        let hook_words: Vec<&str> = hook.split(' ').collect();
        hook_words.len() <= words.len() && hook_words.iter().zip(&words).all(|(a, b)| a == b)
    }).map(str::to_owned)
}

/// The request's `Flags`: `getCommandFlags`, the flags given, a boolean's
/// value and an empty string for any other; or `getNaiveFlags` for a
/// plugin, every argument that begins with a dash.
fn flags(invoked: &Invoked) -> serde_json::Map<String, Json> {
    let mut out = serde_json::Map::new();
    match invoked {
        Invoked::Command { specs, parsed, .. } => {
            for (name, value) in parsed.as_ref().map_or(&[][..], |p| p.flags.as_slice()) {
                let boolean = specs.iter().any(|s| s.long == *name && matches!(s.kind, Kind::Bool));
                out.insert((*name).to_owned(), Json::String(if boolean { value.clone() } else { String::new() }));
            }
        }
        Invoked::Plugin { args } => {
            for arg in args {
                if let Some(name) = arg.strip_prefix("--").or_else(|| arg.strip_prefix('-')) {
                    out.insert(name.to_owned(), Json::String(String::new()));
                }
            }
        }
    }
    out
}

/// `Plugin.RunHook` and the checks of its answer: the message's type and
/// template, `None` for an empty template. The request is `json.Marshal`'s
/// of `hooks.Request`: fields in order, empty ones left out, keys sorted,
/// `<`, `>` and `&` escaped.
fn ask(plugin: &plugins::Plugin, matched: &str, flags: &serde_json::Map<String, Json>, error: &str) -> Result<Option<(i64, String)>, String> {
    let text = |t: &str| Value::Str(t.to_owned()).marshal_any();
    let mut members = Vec::new();
    if !matched.is_empty() {
        members.push(format!("\"RootCmd\":{}", text(matched)));
    }
    let map = Value::Map(flags.iter().map(|(k, v)| (k.clone(), Value::Str(v.as_str().unwrap_or("").to_owned()))).collect());
    members.push(format!("\"Flags\":{}", map.marshal_any()));
    if !error.is_empty() {
        members.push(format!("\"CommandError\":{}", text(error)));
    }
    let body = format!("{{{}}}", members.join(","));
    let client = plugins::reentry_executable().map_err(|e| e.to_string())?;
    let out = Command::new(&plugin.path).arg(&plugin.name).arg(HOOK_SUBCOMMAND).arg(body).env(plugins::REEXEC_ENV, client).stdin(Stdio::null()).stderr(Stdio::piped()).output().map_err(|e| format!("fork/exec {}: {}", plugin.path.display(), super::errno_text(&e)))?;
    if !out.status.success() {
        return Err(format!("plugin hook subcommand exited unsuccessfully: {}", plugins::exit_text(out.status)));
    }
    let answer: Json = serde_json::from_slice(&out.stdout).map_err(|e| format!("failed to unmarshal hook response ({:?}): {e}", String::from_utf8_lossy(&out.stdout)))?;
    let field = |name: &str| answer.as_object().and_then(|o| o.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.clone()));
    let kind = match field("Type") {
        None | Some(Json::Null) => 0,
        Some(Json::Number(n)) => n.as_i64().ok_or_else(|| format!("failed to unmarshal hook response ({:?}): json: cannot unmarshal number {n} into Go struct field Response.Type of type hooks.ResponseType", String::from_utf8_lossy(&out.stdout)))?,
        Some(other) => return Err(format!("failed to unmarshal hook response ({:?}): json: cannot unmarshal {} into Go struct field Response.Type of type hooks.ResponseType", String::from_utf8_lossy(&out.stdout), json_kind(&other))),
    };
    let template = match field("Template") {
        None | Some(Json::Null) => String::new(),
        Some(Json::String(t)) => t,
        Some(other) => return Err(format!("failed to unmarshal hook response ({:?}): json: cannot unmarshal {} into Go struct field Response.Template of type string", String::from_utf8_lossy(&out.stdout), json_kind(&other))),
    };
    if kind != 0 && kind != 1 {
        return Err(format!("unexpected hook response type: {kind}"));
    }
    Ok((!template.is_empty()).then_some((kind, template)))
}

fn json_kind(v: &Json) -> &'static str {
    match v {
        Json::Null => "null",
        Json::Bool(_) => "bool",
        Json::Number(_) => "number",
        Json::String(_) => "string",
        Json::Array(_) => "array",
        Json::Object(_) => "object",
    }
}

/// `hooks.PrintMessages`: the generic messages, then the next steps under
/// `What's next:`, each line of the latter indented.
fn print(cli: &mut Cli, invoked: &Invoked, messages: &[(i64, String)]) {
    let mut generic = Vec::new();
    let mut next = Vec::new();
    for (kind, template) in messages {
        match evaluate(template, invoked) {
            Ok(lines) => if *kind == 1 { generic.extend(lines) } else { next.extend(lines) },
            Err(e) => log::debug("Failed to evaluate hook template", &[("error", &e)]),
        }
    }
    let mut out = String::new();
    for (lines, header, prefix) in [(&generic, "\n", ""), (&next, WHATS_NEXT, "    ")] {
        if lines.is_empty() {
            continue;
        }
        out.push_str(header);
        for line in lines {
            out.push_str(prefix);
            out.push_str(line);
            out.push('\n');
        }
    }
    if !out.is_empty() {
        let _ = cli.err(&out);
    }
}

/// `hooks.ParseTemplate`: the template run when it holds an action, at
/// most ten lines, none when every line is blank.
fn evaluate(template: &str, invoked: &Invoked) -> Result<Vec<String>, String> {
    let out = if template.contains("{{") {
        let parsed = Template::parse_hook(template)?;
        let name = command_name(invoked);
        let info = Value::Object(Rc::new(Object {
            type_name: "hooks.commandInfo".to_owned(),
            fields: Vec::new(),
            methods: vec![("Name".to_owned(), Rc::new(move |_: &[Value]| Ok(Value::Str(name.clone()))))],
            missing: Missing::Error,
            marshal: Marshal::Fields,
            json: None,
            display: None,
            embedded: Vec::new(),
        }));
        let funcs = |function: &str, args: &[Value]| hook_function(invoked, function, args);
        parsed.execute(&info, Options { missing_key_error: false, funcs: Funcs::Hooks(&funcs) }).map_err(|e| e.message)?
    } else {
        template.to_owned()
    };
    let newlines = out.matches('\n').count();
    if newlines > MAX_MESSAGES {
        return Err(format!("hook template contains too many messages ({newlines}): maximum is {MAX_MESSAGES}"));
    }
    let lines: Vec<String> = out.splitn(MAX_MESSAGES, '\n').map(str::to_owned).collect();
    if lines.iter().all(|line| line.trim().is_empty()) {
        return Ok(Vec::new());
    }
    Ok(lines)
}

/// cobra's `Name` of the command the hooks see: a command's last word, the
/// root command's for a plugin, which no command of the client matches.
fn command_name(invoked: &Invoked) -> String {
    match invoked {
        Invoked::Command { path, .. } => path.rsplit(' ').next().unwrap_or("").to_owned(),
        Invoked::Plugin { .. } => "docker".to_owned(),
    }
}

/// What pflag's `Value.String` gives for a flag of `type_name` left at a
/// default Docker's help does not print, which pflag reads as a zero value.
fn zero_value(type_name: &str) -> &'static str {
    match type_name {
        "strings" | "stringSlice" | "stringArray" | "stringToString" | "ipSlice" | "ipNetSlice" | "ulimit" | "weight-device" | "throttled-device" => "[]",
        "int" | "uint" | "int64" | "uint16" | "uint64" | "bytes" => "0",
        "duration" => "0s",
        "map" => "map[]",
        "ip" | "umask" => "<nil>",
        _ => "",
    }
}

/// The default Docker's help prints for `--long`: pflag's `(default X)`
/// at the end of the flag's description, which a string flag quotes and a
/// boolean flag prints only as `true`.
fn help_default(help: &str, long: &str, string_flag: bool) -> Option<String> {
    let mut lines = help.lines().skip_while(|line| flag_name(line) != Some(long));
    let first = lines.next()?;
    let mut text = first.trim().to_owned();
    for line in lines.take_while(|line| flag_name(line).is_none() && line.starts_with("       ")) {
        text.push(' ');
        text.push_str(line.trim());
    }
    let value = text.strip_suffix(')')?.rsplit_once("(default ")?.1;
    if !string_flag {
        return Some(value.to_owned());
    }
    let quoted = value.strip_prefix('"')?.strip_suffix('"')?;
    Some(quoted.replace("\\\"", "\"").replace("\\\\", "\\"))
}

/// The long name of the flag a help line begins, if it begins one: pflag
/// indents `-s, --name` by two spaces and `--name` by six.
fn flag_name(line: &str) -> Option<&str> {
    let rest = match line.strip_prefix("  -") {
        Some(short) if !short.starts_with('-') => short.get(1..)?.strip_prefix(", --")?,
        _ => line.strip_prefix("      --")?,
    };
    rest.split([' ', '=']).next()
}

/// The hook functions of `ParseTemplate`: `command`, and `flagValue` and
/// `argValue` (also as `flag` and `arg` with a first argument they ignore)
/// over the command's flags and arguments.
fn hook_function(invoked: &Invoked, function: &str, args: &[Value]) -> Result<Value, String> {
    let parse_error = "failed to parse hook template";
    match function {
        "command" => Ok(Value::Str(command_name(invoked))),
        "flagValue" | "flag" => {
            let name = args.last().map(Value::sprint).unwrap_or_default();
            let Invoked::Command { specs, help, parsed, set, .. } = invoked else { return Err(format!("{parse_error}: flagValue: no flags found")) };
            if name == "help" {
                return Ok(Value::Str(parsed.as_ref().is_some_and(|p| p.help).to_string()));
            }
            let Some(spec) = specs.iter().find(|s| s.long == name) else { return Err(format!("{parse_error}: flagValue: no flags found")) };
            if let Some((_, value)) = set.iter().find(|(long, _)| *long == name) {
                return Ok(Value::Str(value.clone()));
            }
            let given = parsed.as_ref().and_then(|p| p.last(&name));
            let default = || help_default(help, &name, spec.kind == Kind::Value("string"));
            Ok(Value::Str(match (&spec.kind, given) {
                (_, Some(value)) => value.to_owned(),
                (Kind::Bool, None) => default().filter(|d| d == "true").unwrap_or_else(|| "false".to_owned()),
                (Kind::Value(type_name), None) => default().unwrap_or_else(|| zero_value(type_name).to_owned()),
            }))
        }
        _ => {
            let n = args.last().and_then(Value::as_i64).unwrap_or(0);
            let positional = match invoked {
                Invoked::Command { parsed, .. } => parsed.as_ref().map(|p| p.args.clone()).unwrap_or_default(),
                Invoked::Plugin { args } => args.clone(),
            };
            match usize::try_from(n).ok().and_then(|i| positional.get(i)) {
                Some(value) => Ok(Value::Str(value.clone())),
                None => Err(format!("{parse_error}: arg: {n}th argument not set")),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const HELP: &str = "List things

Options:
  -a, --all             Show all containers (default shows just running)
      --driver string   Driver to manage the
                        network (default \"bridge\")
  -n, --last int        Show n last created containers (includes all
                        states) (default -1)
      --human           Print sizes and dates in human readable format
                        (default true)
      --format string   Format output:
                        'table':   with column headers (default)
";

    #[test]
    fn help_defaults_are_pflags_default_suffix() {
        assert_eq!(help_default(HELP, "driver", true).as_deref(), Some("bridge"), "a string default is unquoted, across a wrapped line");
        assert_eq!(help_default(HELP, "last", false).as_deref(), Some("-1"));
        assert_eq!(help_default(HELP, "human", false).as_deref(), Some("true"));
        assert_eq!(help_default(HELP, "format", true), None, "a description's own (default) is no default");
        assert_eq!(help_default(HELP, "all", false).as_deref(), Some("shows just running"), "prose is read as text; flagValue keeps only true for a boolean");
        assert_eq!(help_default(HELP, "nosuch", false), None);
    }
}
