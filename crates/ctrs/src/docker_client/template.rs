//! Go's `text/template` for `--format`, with the Docker CLI's functions
//! (`templates/templates.go`). Supported: text and trim markers, comments,
//! pipelines, fields and chains, the methods of Docker's Go types
//! ([`super::gomethod`]), variables (`:=`, `=`), parenthesized
//! pipelines, `if`/`else if`/`else`, `range` (lists, maps, integers, with
//! `break`/`continue`), `with`/`else with`, the built-in functions except
//! `call`, and Docker's `json`, `split`, `join`, `title`, `lower`, `upper`,
//! `pad` and `truncate`. Not supported, and refused when parsed: `define`,
//! `template`, `block` and `call`. `docs/client-compatibility.md` lists the
//! remaining expression-level differences.

use std::fmt::Write;
use std::rc::Rc;

use super::gotype::Go;
use super::gotype::Kind;
use super::gotype::Method;
use super::gotypes::RESULT_METHODS;
use super::gotypes::TYPES;
use super::value::Missing;
use super::value::Value;

/// The hook functions of a plugin hook's template, by name.
pub type HookFunctions<'a> = dyn Fn(&str, &[Value]) -> Result<Value, String> + 'a;

/// Which function set an execution uses.
#[derive(Clone, Copy)]
pub enum Funcs<'a> {
    /// Docker's `basicFunctions`.
    Docker,
    /// Docker's `HeaderFunctions`: the table header pass, where most
    /// functions return their first argument.
    Header,
    /// A plugin hook's template: `text/template`'s own functions and the
    /// hook functions (`command`, `flagValue`, `argValue`, `flag`, `arg`),
    /// which this closure answers.
    Hooks(&'a HookFunctions<'a>),
}

impl std::fmt::Debug for Funcs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Funcs::Docker => "Docker",
            Funcs::Header => "Header",
            Funcs::Hooks(_) => "Hooks",
        })
    }
}

/// Execution options.
#[derive(Clone, Copy, Debug)]
pub struct Options<'a> {
    /// `missingkey=error`: a missing map key fails instead of printing
    /// `<no value>`.
    pub missing_key_error: bool,
    pub funcs: Funcs<'a>,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Options { missing_key_error: false, funcs: Funcs::Docker }
    }
}

/// A parsed template.
pub struct Template {
    name: String,
    text: String,
    root: Vec<Node>,
}

/// A failed execution: the output written before the error, and the error.
#[derive(Debug)]
pub struct ExecError {
    pub partial: String,
    pub message: String,
}

const FUNCTIONS: &[&str] = &[
    "and", "or", "not", "len", "index", "slice", "print", "printf", "println", "eq", "ne", "lt", "le", "gt", "ge", "html", "js", "urlquery", "call",
    "json", "split", "join", "title", "lower", "upper", "pad", "truncate",
];

/// The functions a plugin hook's template has: `text/template`'s own and
/// `cli-plugins/hooks`' `ParseTemplate` adds.
const HOOK_FUNCTIONS: &[&str] = &[
    "and", "or", "not", "len", "index", "slice", "print", "printf", "println", "eq", "ne", "lt", "le", "gt", "ge", "html", "js", "urlquery", "call",
    "command", "flagValue", "argValue", "flag", "arg",
];

#[derive(Clone, Debug)]
enum Tok {
    Text(String),
    Left,
    Right,
    /// The names and where the first one starts; the token's position is
    /// Go's `FieldNode` position, the second name's when there are two.
    Field(Vec<String>, usize),
    Dot,
    Var(String),
    Ident(String),
    /// The value and the quoted source, as Go's `StringNode` keeps it.
    Str(String, String),
    Number(String),
    Char(char),
    Bool(bool),
    Nil,
    Pipe,
    LParen,
    RParen,
    Declare,
    Assign,
    Comma,
    Space,
    Comment,
    Eof,
}

#[derive(Clone, Debug)]
struct Item {
    tok: Tok,
    pos: usize,
}

fn lex(text: &str) -> Result<Vec<Item>, (usize, String)> {
    let b = text.as_bytes();
    let mut items = Vec::new();
    let mut i = 0;
    while i < b.len() {
        let Some(open) = text[i..].find("{{").map(|o| o + i) else {
            items.push(Item { tok: Tok::Text(text[i..].to_owned()), pos: i });
            break;
        };
        let mut text_end = open;
        let trim_left = b.get(open + 2) == Some(&b'-') && b.get(open + 3).is_some_and(|c| c.is_ascii_whitespace());
        if trim_left {
            text_end = text[..open].trim_end_matches([' ', '\t', '\r', '\n']).len().max(i);
        }
        if text_end > i {
            items.push(Item { tok: Tok::Text(text[i..text_end].to_owned()), pos: i });
        }
        items.push(Item { tok: Tok::Left, pos: open });
        i = open + if trim_left { 4 } else { 2 };
        if text[i..].starts_with("/*") {
            let Some(end) = text[i..].find("*/") else { return Err((i, "unclosed comment".to_owned())) };
            i += end + 2;
            let (closed, trim) = right_delim(text, i);
            if !closed {
                return Err((i, "comment ends before closing delimiter".to_owned()));
            }
            items.push(Item { tok: Tok::Comment, pos: i });
            i = after_right(i, trim);
            if trim {
                i = skip_space(text, i);
            }
            continue;
        }
        loop {
            let (closed, trim) = right_delim(text, i);
            if closed {
                items.push(Item { tok: Tok::Right, pos: i });
                i = after_right(i, trim);
                if trim {
                    i = skip_space(text, i);
                }
                break;
            }
            let Some(c) = text[i..].chars().next() else { return Err((i, "unclosed action".to_owned())) };
            let start = i;
            match c {
                ' ' | '\t' | '\r' | '\n' => {
                    while i < b.len() && matches!(b[i], b' ' | b'\t' | b'\r' | b'\n') && !right_delim(text, i).0 {
                        i += 1;
                    }
                    items.push(Item { tok: Tok::Space, pos: start });
                }
                '|' => {
                    i += 1;
                    items.push(Item { tok: Tok::Pipe, pos: start });
                }
                '(' => {
                    i += 1;
                    items.push(Item { tok: Tok::LParen, pos: start });
                }
                ')' => {
                    i += 1;
                    items.push(Item { tok: Tok::RParen, pos: start });
                }
                ',' => {
                    i += 1;
                    items.push(Item { tok: Tok::Comma, pos: start });
                }
                ':' => {
                    if b.get(i + 1) != Some(&b'=') {
                        return Err((i, "expected :=".to_owned()));
                    }
                    i += 2;
                    items.push(Item { tok: Tok::Declare, pos: start });
                }
                '=' => {
                    i += 1;
                    items.push(Item { tok: Tok::Assign, pos: start });
                }
                '"' => {
                    i += 1;
                    let mut out = String::new();
                    loop {
                        let Some(ch) = text[i..].chars().next() else { return Err((start, "unterminated quoted string".to_owned())) };
                        i += ch.len_utf8();
                        match ch {
                            '"' => break,
                            '\n' => return Err((start, "unterminated quoted string".to_owned())),
                            '\\' => {
                                let (ch, used) = unescape(&text[i..]).ok_or((start, "unterminated quoted string".to_owned()))?;
                                out.push(ch);
                                i += used;
                            }
                            ch => out.push(ch),
                        }
                    }
                    items.push(Item { tok: Tok::Str(out, text[start..i].to_owned()), pos: start });
                }
                '`' => {
                    i += 1;
                    let Some(end) = text[i..].find('`') else { return Err((start, "unterminated raw quoted string".to_owned())) };
                    items.push(Item { tok: Tok::Str(text[i..i + end].replace('\r', ""), text[start..i + end + 1].to_owned()), pos: start });
                    i += end + 1;
                }
                '\'' => {
                    i += 1;
                    let Some(ch) = text[i..].chars().next() else { return Err((start, "unterminated character constant".to_owned())) };
                    let ch = if ch == '\\' {
                        let (ch, used) = unescape(&text[i + 1..]).ok_or((start, "unterminated character constant".to_owned()))?;
                        i += 1 + used;
                        ch
                    } else {
                        i += ch.len_utf8();
                        ch
                    };
                    if b.get(i) != Some(&b'\'') {
                        return Err((start, "unterminated character constant".to_owned()));
                    }
                    i += 1;
                    items.push(Item { tok: Tok::Char(ch), pos: start });
                }
                '$' => {
                    i += 1;
                    while let Some(ch) = text[i..].chars().next().filter(|c| c.is_alphanumeric() || *c == '_') {
                        i += ch.len_utf8();
                    }
                    items.push(Item { tok: Tok::Var(text[start..i].to_owned()), pos: start });
                }
                '.' if b.get(i + 1).is_some_and(|c| c.is_ascii_digit()) => {
                    i = lex_number(text, i);
                    items.push(Item { tok: Tok::Number(text[start..i].to_owned()), pos: start });
                }
                '.' => {
                    let mut names = Vec::new();
                    let mut second = start;
                    while b.get(i) == Some(&b'.') {
                        if names.len() == 1 {
                            second = i;
                        }
                        let from = i + 1;
                        let mut j = from;
                        while let Some(ch) = text[j..].chars().next().filter(|c| c.is_alphanumeric() || *c == '_') {
                            j += ch.len_utf8();
                        }
                        if j == from {
                            break;
                        }
                        names.push(text[from..j].to_owned());
                        i = j;
                    }
                    if names.is_empty() {
                        i += 1;
                        items.push(Item { tok: Tok::Dot, pos: start });
                    } else {
                        items.push(Item { tok: Tok::Field(names, start), pos: second });
                    }
                }
                '+' | '-' | '0'..='9' => {
                    i = lex_number(text, i);
                    if i == start + 1 && !c.is_ascii_digit() {
                        return Err((start, format!("bad number syntax: {:?}", &text[start..i])));
                    }
                    items.push(Item { tok: Tok::Number(text[start..i].to_owned()), pos: start });
                }
                c if c.is_alphabetic() || c == '_' => {
                    while let Some(ch) = text[i..].chars().next().filter(|c| c.is_alphanumeric() || *c == '_') {
                        i += ch.len_utf8();
                    }
                    let word = &text[start..i];
                    let tok = match word {
                        "true" => Tok::Bool(true),
                        "false" => Tok::Bool(false),
                        "nil" => Tok::Nil,
                        _ => Tok::Ident(word.to_owned()),
                    };
                    items.push(Item { tok, pos: start });
                }
                c => return Err((start, format!("bad character U+{:04X} '{c}'", c as u32))),
            }
        }
    }
    items.push(Item { tok: Tok::Eof, pos: text.len() });
    Ok(items)
}

fn right_delim(text: &str, i: usize) -> (bool, bool) {
    let rest = &text[i..];
    if rest.len() >= 4 && rest.as_bytes()[0].is_ascii_whitespace() && rest[1..].starts_with("-}}") {
        return (true, true);
    }
    (rest.starts_with("}}"), false)
}

fn after_right(i: usize, trim: bool) -> usize {
    if trim { i + 4 } else { i + 2 }
}

fn skip_space(text: &str, i: usize) -> usize {
    i + (text.len() - i - text[i..].trim_start_matches([' ', '\t', '\r', '\n']).len())
}

fn lex_number(text: &str, start: usize) -> usize {
    let b = text.as_bytes();
    let mut i = start;
    if matches!(b.get(i), Some(b'+' | b'-')) {
        i += 1;
    }
    while i < b.len() && (b[i].is_ascii_alphanumeric() || b[i] == b'.' || b[i] == b'_' || ((b[i] == b'+' || b[i] == b'-') && matches!(b[i - 1], b'e' | b'E' | b'p' | b'P'))) {
        i += 1;
    }
    i
}

fn unescape(rest: &str) -> Option<(char, usize)> {
    let c = rest.chars().next()?;
    let simple = match c {
        'n' => Some('\n'),
        't' => Some('\t'),
        'r' => Some('\r'),
        '\\' => Some('\\'),
        '"' => Some('"'),
        '\'' => Some('\''),
        'a' => Some('\u{7}'),
        'b' => Some('\u{8}'),
        'f' => Some('\u{c}'),
        'v' => Some('\u{b}'),
        _ => None,
    };
    if let Some(ch) = simple {
        return Some((ch, 1));
    }
    let digits = match c {
        'x' => 2,
        'u' => 4,
        'U' => 8,
        _ => return None,
    };
    let hex = rest.get(1..1 + digits)?;
    let code = u32::from_str_radix(hex, 16).ok()?;
    Some((char::from_u32(code)?, 1 + digits))
}

#[derive(Clone, Debug)]
enum Node {
    Text(String),
    Action(Pipe),
    If { branches: Vec<(Pipe, Vec<Node>)>, otherwise: Vec<Node> },
    Range { pipe: Pipe, body: Vec<Node>, otherwise: Vec<Node> },
    With { branches: Vec<(Pipe, Vec<Node>)>, otherwise: Vec<Node> },
    Break,
    Continue,
}

#[derive(Clone, Debug)]
struct Pipe {
    pos: usize,
    decl: Vec<String>,
    assign: bool,
    cmds: Vec<Cmd>,
}

#[derive(Clone, Debug)]
struct Cmd {
    args: Vec<Arg>,
}

#[derive(Clone, Debug)]
struct Arg {
    pos: usize,
    /// Where the fields chained after a variable, function or
    /// parenthesized pipeline start: Go's `ChainNode` and `VariableNode`
    /// position. `pos` when there are none.
    chain: usize,
    kind: ArgKind,
}

#[derive(Clone, Debug)]
enum ArgKind {
    Field(Vec<String>),
    Dot,
    Var(String, Vec<String>),
    Ident(String, Vec<String>),
    /// The value and its quoted source.
    Str(String, String),
    Number(String),
    Char(char),
    Bool(bool),
    Nil,
    Pipe(Pipe, Vec<String>),
}

impl Arg {
    fn text(&self) -> String {
        match &self.kind {
            ArgKind::Field(names) => names.iter().map(|n| format!(".{n}")).collect(),
            ArgKind::Dot => ".".to_owned(),
            ArgKind::Var(v, names) => format!("{v}{}", names.iter().map(|n| format!(".{n}")).collect::<String>()),
            ArgKind::Ident(name, names) => format!("{name}{}", names.iter().map(|n| format!(".{n}")).collect::<String>()),
            ArgKind::Str(_, quoted) => quoted.clone(),
            ArgKind::Number(n) => n.clone(),
            ArgKind::Char(c) => format!("{c:?}"),
            ArgKind::Bool(b) => b.to_string(),
            ArgKind::Nil => "nil".to_owned(),
            ArgKind::Pipe(p, names) => format!("({}){}", p.text(), names.iter().map(|n| format!(".{n}")).collect::<String>()),
        }
    }
}

impl Cmd {
    fn text(&self) -> String {
        self.args.iter().map(Arg::text).collect::<Vec<_>>().join(" ")
    }
}

impl Pipe {
    fn text(&self) -> String {
        let cmds = self.cmds.iter().map(Cmd::text).collect::<Vec<_>>().join(" | ");
        if self.decl.is_empty() { cmds } else { format!("{} {} {cmds}", self.decl.join(", "), if self.assign { "=" } else { ":=" }) }
    }
}

struct ParseState<'a> {
    name: &'a str,
    text: &'a str,
    items: Vec<Item>,
    at: usize,
    range_depth: usize,
    functions: &'static [&'static str],
}

enum Stop {
    End,
    Else(usize),
    Eof,
}

impl ParseState<'_> {
    fn line(&self, pos: usize) -> usize {
        1 + self.text[..pos.min(self.text.len())].matches('\n').count()
    }

    fn error(&self, pos: usize, message: &str) -> String {
        format!("template: {}:{}: {message}", self.name, self.line(pos))
    }

    fn peek(&self) -> &Item {
        &self.items[self.at]
    }

    fn next(&mut self) -> Item {
        let item = self.items[self.at].clone();
        if self.at + 1 < self.items.len() {
            self.at += 1;
        }
        item
    }

    fn skip_space(&mut self) {
        while matches!(self.peek().tok, Tok::Space) {
            self.next();
        }
    }

    fn list(&mut self, top: bool) -> Result<(Vec<Node>, Stop), String> {
        let mut nodes = Vec::new();
        loop {
            let item = self.next();
            match item.tok {
                Tok::Eof => {
                    if top {
                        return Ok((nodes, Stop::Eof));
                    }
                    return Err(self.error(item.pos, "unexpected EOF"));
                }
                Tok::Text(t) => nodes.push(Node::Text(t)),
                Tok::Left => {
                    self.skip_space();
                    let word = self.peek().clone();
                    if matches!(word.tok, Tok::Comment) {
                        self.next();
                        continue;
                    }
                    if let Tok::Ident(w) = &word.tok {
                        match w.as_str() {
                            "end" => {
                                self.next();
                                self.expect_right("end")?;
                                if top {
                                    return Err(self.error(word.pos, "unexpected {{end}}"));
                                }
                                return Ok((nodes, Stop::End));
                            }
                            "else" => {
                                self.next();
                                if top {
                                    return Err(self.error(word.pos, "unexpected {{else}}"));
                                }
                                return Ok((nodes, Stop::Else(word.pos)));
                            }
                            "if" | "with" => {
                                self.next();
                                nodes.push(self.conditional(w == "if")?);
                                continue;
                            }
                            "range" => {
                                self.next();
                                nodes.push(self.range()?);
                                continue;
                            }
                            "break" | "continue" => {
                                self.next();
                                if self.range_depth == 0 {
                                    return Err(self.error(word.pos, &format!("{{{{{w}}}}} outside {{{{range}}}}")));
                                }
                                self.expect_right(w)?;
                                nodes.push(if w == "break" { Node::Break } else { Node::Continue });
                                continue;
                            }
                            "define" | "template" | "block" => {
                                return Err(format!("template: {}:{}: ctrs client does not support {{{{{w}}}}}", self.name, self.line(word.pos)));
                            }
                            _ => {}
                        }
                    }
                    let pipe = self.pipeline("command")?;
                    nodes.push(Node::Action(pipe));
                }
                Tok::Comment => {}
                _ => return Err(self.error(item.pos, "unexpected token")),
            }
        }
    }

    fn expect_right(&mut self, context: &str) -> Result<(), String> {
        self.skip_space();
        let item = self.next();
        match item.tok {
            Tok::Right => Ok(()),
            Tok::Eof => Err(self.error(item.pos, "unclosed action")),
            _ => Err(self.error(item.pos, &format!("unexpected {} in {context}", describe(&item.tok)))),
        }
    }

    fn conditional(&mut self, is_if: bool) -> Result<Node, String> {
        let keyword = if is_if { "if" } else { "with" };
        let mut branches = Vec::new();
        let mut pipe = self.pipeline(keyword)?;
        loop {
            let (body, stop) = self.list(false)?;
            match stop {
                Stop::End | Stop::Eof => {
                    branches.push((pipe, body));
                    let node = if is_if { Node::If { branches, otherwise: Vec::new() } } else { Node::With { branches, otherwise: Vec::new() } };
                    return Ok(node);
                }
                Stop::Else(_) => {
                    branches.push((pipe, body));
                    self.skip_space();
                    let chained = matches!(&self.peek().tok, Tok::Ident(w) if w == keyword);
                    if chained {
                        self.next();
                        pipe = self.pipeline(keyword)?;
                        continue;
                    }
                    self.expect_right("else")?;
                    let (otherwise, stop) = self.list(false)?;
                    if let Stop::Else(p) = stop {
                        return Err(self.error(p, "expected end; found {{else}}"));
                    }
                    let node = if is_if { Node::If { branches, otherwise } } else { Node::With { branches, otherwise } };
                    return Ok(node);
                }
            }
        }
    }

    fn range(&mut self) -> Result<Node, String> {
        let pipe = self.pipeline("range")?;
        if pipe.decl.len() > 2 {
            return Err(self.error(pipe.pos, "too many declarations in range"));
        }
        self.range_depth += 1;
        let (body, stop) = self.list(false)?;
        let otherwise = match stop {
            Stop::Else(_) => {
                self.expect_right("else")?;
                let (otherwise, stop) = self.list(false)?;
                if let Stop::Else(p) = stop {
                    return Err(self.error(p, "expected end; found {{else}}"));
                }
                otherwise
            }
            Stop::End | Stop::Eof => Vec::new(),
        };
        self.range_depth -= 1;
        Ok(Node::Range { pipe, body, otherwise })
    }

    fn pipeline(&mut self, context: &str) -> Result<Pipe, String> {
        self.skip_space();
        let pos = self.peek().pos;
        let mut decl = Vec::new();
        let mut assign = false;
        let save = self.at;
        if let Tok::Var(_) = self.peek().tok {
            let mut vars = Vec::new();
            while let Tok::Var(v) = self.peek().tok.clone() {
                self.next();
                vars.push(v);
                self.skip_space();
                match self.peek().tok {
                    Tok::Comma => {
                        self.next();
                        self.skip_space();
                    }
                    Tok::Declare => {
                        self.next();
                        decl = vars;
                        break;
                    }
                    Tok::Assign => {
                        self.next();
                        decl = vars;
                        assign = true;
                        break;
                    }
                    _ => {
                        self.at = save;
                        break;
                    }
                }
            }
        }
        let mut cmds = Vec::new();
        loop {
            self.skip_space();
            match self.peek().tok {
                Tok::Right => {
                    if cmds.is_empty() {
                        let pos = self.peek().pos;
                        return Err(self.error(pos, &format!("missing value for {context}")));
                    }
                    self.next();
                    return Ok(Pipe { pos, decl, assign, cmds });
                }
                Tok::RParen if context == "parenthesized pipeline" => {
                    if cmds.is_empty() {
                        let pos = self.peek().pos;
                        return Err(self.error(pos, "missing value for parenthesized pipeline"));
                    }
                    self.next();
                    return Ok(Pipe { pos, decl, assign, cmds });
                }
                Tok::Eof => {
                    let pos = self.peek().pos;
                    return Err(self.error(pos, "unclosed action"));
                }
                _ => {}
            }
            let cmd = self.command()?;
            cmds.push(cmd);
            self.skip_space();
            if let Tok::Pipe = self.peek().tok {
                self.next();
                self.skip_space();
                if matches!(self.peek().tok, Tok::Right | Tok::RParen) {
                    let pos = self.peek().pos;
                    return Err(self.error(pos, "missing command"));
                }
            }
        }
    }

    fn command(&mut self) -> Result<Cmd, String> {
        let pos = self.peek().pos;
        let mut args = Vec::new();
        loop {
            self.skip_space();
            match self.peek().tok {
                Tok::Right | Tok::Pipe | Tok::RParen | Tok::Eof => break,
                _ => {}
            }
            args.push(self.operand()?);
            match self.peek().tok {
                Tok::Space | Tok::Right | Tok::Pipe | Tok::RParen | Tok::Eof => {}
                _ => {
                    let item = self.peek().clone();
                    return Err(self.error(item.pos, &format!("unexpected {} in operand", describe(&item.tok))));
                }
            }
        }
        if args.is_empty() {
            return Err(self.error(pos, "empty command"));
        }
        Ok(Cmd { args })
    }

    fn operand(&mut self) -> Result<Arg, String> {
        let item = self.next();
        let mut chain_start = item.pos;
        let mut chained = |state: &mut Self| {
            let (fields, start) = state.chain();
            chain_start = start;
            fields
        };
        let kind = match item.tok {
            Tok::Field(names, _) => ArgKind::Field(names),
            Tok::Dot => ArgKind::Dot,
            Tok::Var(v) => ArgKind::Var(v, chained(self)),
            Tok::Ident(name) => {
                if !self.functions.contains(&name.as_str()) {
                    return Err(self.error(item.pos, &format!("function {name:?} not defined")));
                }
                if name == "call" {
                    return Err(format!("template: {}:{}: ctrs client does not support the call function", self.name, self.line(item.pos)));
                }
                ArgKind::Ident(name, chained(self))
            }
            Tok::Str(s, quoted) => ArgKind::Str(s, quoted),
            Tok::Number(n) => {
                if parse_number(&n).is_none() {
                    return Err(self.error(item.pos, &format!("bad number syntax: {n:?}")));
                }
                ArgKind::Number(n)
            }
            Tok::Char(c) => ArgKind::Char(c),
            Tok::Bool(b) => ArgKind::Bool(b),
            Tok::Nil => ArgKind::Nil,
            Tok::LParen => {
                let pipe = self.pipeline("parenthesized pipeline")?;
                ArgKind::Pipe(pipe, chained(self))
            }
            other => return Err(self.error(item.pos, &format!("unexpected {} in operand", describe(&other)))),
        };
        let chain = match &kind {
            ArgKind::Var(_, names) | ArgKind::Ident(_, names) | ArgKind::Pipe(_, names) if !names.is_empty() => chain_start,
            _ => item.pos,
        };
        Ok(Arg { pos: item.pos, chain, kind })
    }

    /// The fields chained after a term, and where they start.
    fn chain(&mut self) -> (Vec<String>, usize) {
        let mut fields = Vec::new();
        let mut start = self.peek().pos;
        while let Tok::Field(names, at) = self.peek().tok.clone() {
            if fields.is_empty() {
                start = at;
            }
            self.next();
            fields.extend(names);
        }
        (fields, start)
    }
}

fn describe(tok: &Tok) -> String {
    match tok {
        Tok::Text(t) => format!("{t:?}"),
        Tok::Left => "\"{{\"".to_owned(),
        Tok::Right => "\"}}\"".to_owned(),
        Tok::Field(names, _) => format!("<{}>", names.iter().map(|n| format!(".{n}")).collect::<String>()),
        Tok::Dot => "<.>".to_owned(),
        Tok::Var(v) => format!("<{v}>"),
        Tok::Ident(i) => format!("<{i}>"),
        Tok::Str(_, quoted) => quoted.clone(),
        Tok::Number(n) => format!("{n:?}"),
        Tok::Char(c) => format!("{c:?}"),
        Tok::Bool(b) => format!("<{b}>"),
        Tok::Nil => "<nil>".to_owned(),
        Tok::Pipe => "\"|\"".to_owned(),
        Tok::LParen => "\"(\"".to_owned(),
        Tok::RParen => "\")\"".to_owned(),
        Tok::Declare => "\":=\"".to_owned(),
        Tok::Assign => "\"=\"".to_owned(),
        Tok::Comma => "\",\"".to_owned(),
        Tok::Space => "space".to_owned(),
        Tok::Comment => "comment".to_owned(),
        Tok::Eof => "EOF".to_owned(),
    }
}

/// A numeric constant: an integer when it has an integral value and no
/// fraction or exponent marker, as Go's `idealConstant` decides.
fn parse_number(text: &str) -> Option<Value> {
    let clean: String = text.chars().filter(|c| *c != '_').collect();
    let (negative, body) = match clean.strip_prefix('-') {
        Some(rest) => (true, rest.to_owned()),
        None => (false, clean.strip_prefix('+').unwrap_or(&clean).to_owned()),
    };
    let lower = body.to_ascii_lowercase();
    let int = if let Some(h) = lower.strip_prefix("0x") {
        i64::from_str_radix(h, 16).ok()
    } else if let Some(o) = lower.strip_prefix("0o") {
        i64::from_str_radix(o, 8).ok()
    } else if let Some(bits) = lower.strip_prefix("0b") {
        i64::from_str_radix(bits, 2).ok()
    } else if lower.len() > 1 && lower.starts_with('0') && lower.bytes().all(|c| c.is_ascii_digit()) {
        i64::from_str_radix(&lower[1..], 8).ok()
    } else if lower.bytes().all(|c| c.is_ascii_digit()) {
        lower.parse().ok()
    } else {
        None
    };
    if let Some(i) = int {
        return Some(Value::Int(if negative { -i } else { i }));
    }
    let f: f64 = lower.parse().ok()?;
    Some(Value::Float(if negative { -f } else { f }))
}

impl Template {
    /// Parses `text`; errors read `template: NAME:LINE: MESSAGE`.
    pub fn parse(name: &str, text: &str) -> Result<Template, String> {
        Template::parse_functions(name, text, FUNCTIONS)
    }

    /// Parses a plugin hook's template, with the hook functions in place
    /// of Docker's.
    pub fn parse_hook(text: &str) -> Result<Template, String> {
        Template::parse_functions("", text, HOOK_FUNCTIONS)
    }

    fn parse_functions(name: &str, text: &str, functions: &'static [&'static str]) -> Result<Template, String> {
        let items = lex(text).map_err(|(pos, message)| format!("template: {name}:{}: {message}", 1 + text[..pos.min(text.len())].matches('\n').count()))?;
        let mut state = ParseState { name, text, items, at: 0, range_depth: 0, functions };
        let (root, _) = state.list(true)?;
        Ok(Template { name: name.to_owned(), text: text.to_owned(), root })
    }

    /// Executes against `data`.
    pub fn execute(&self, data: &Value, options: Options) -> Result<String, ExecError> {
        self.run(data, options, None).0
    }

    /// Executes against `data` and says whether the execution read the
    /// field or method `name` of an object of type `type_name`, or encoded
    /// such an object with `json`, which reads all of them: what a Docker
    /// formatter context records in its `FieldsUsed`.
    pub fn reads_field(&self, data: &Value, options: Options, type_name: &str, name: &str) -> (Result<String, ExecError>, bool) {
        self.run(data, options, Some((type_name, name)))
    }

    fn run(&self, data: &Value, options: Options, watch: Option<(&str, &str)>) -> (Result<String, ExecError>, bool) {
        let root = Held::own(data.clone());
        let mut exec = Exec { tmpl: self, options, out: String::new(), vars: vec![("$".to_owned(), root.clone())], watch, seen: false, node: (0, String::new()) };
        let result = match exec.walk(&root, &self.root) {
            Ok(_) => Ok(exec.out),
            Err(Flow::Error(message)) => Err(ExecError { partial: exec.out, message }),
            Err(Flow::Break | Flow::Continue) => Ok(exec.out),
        };
        (result, exec.seen)
    }
}

enum Flow {
    Break,
    Continue,
    Error(String),
}

/// The Go type a `reflect.Value` has, which `text/template` names in its
/// errors, finds methods by and checks arguments against.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Static {
    /// The value's own type.
    Own,
    /// A type of [`TYPES`].
    Go(u16),
    /// A type known by its name only: what a method returns.
    Named(&'static str),
    /// `interface {}` holding the value: a member of decoded JSON.
    Interface,
}

/// A value as a template execution holds it.
#[derive(Clone)]
struct Held {
    value: Value,
    ty: Static,
    /// `reflect`'s `CanAddr`: only then does the value have its pointer
    /// type's methods.
    addressable: bool,
}

impl Held {
    fn own(value: Value) -> Held {
        Held { value, ty: Static::Own, addressable: false }
    }

    fn typed(value: Value, ty: Static, addressable: bool) -> Held {
        Held { value, ty, addressable }
    }

    /// The type name errors print.
    fn type_name(&self) -> String {
        match self.ty {
            Static::Own => self.value.type_name(),
            Static::Go(id) => TYPES[id as usize].name.to_owned(),
            Static::Named(name) => name.to_owned(),
            Static::Interface => "interface {}".to_owned(),
        }
    }

    /// What `reflect.TypeOf` names for the value handed to a function as an
    /// `interface {}`: what an interface holds, else the static type.
    fn dynamic_type(&self) -> String {
        if self.is_interface() { self.value.type_name() } else { self.type_name() }
    }

    /// The type is `interface {}`, the one interface `evalPipeline`
    /// looks inside: a nil `error` stays a nil `error`.
    fn is_interface(&self) -> bool {
        match self.ty {
            Static::Interface => true,
            Static::Go(id) => matches!(TYPES[id as usize].kind, Kind::Any) && TYPES[id as usize].name == "interface {}",
            Static::Own | Static::Named(_) => false,
        }
    }

    /// What `evalPipeline` makes of a result: the value inside an
    /// `interface {}`, which for a nil one is no value at all.
    fn unwrapped(self) -> Held {
        if !self.is_interface() {
            return self;
        }
        let value = if matches!(self.value, Value::Nil) { Value::Unset } else { self.value };
        Held::own(value)
    }

    /// The [`TYPES`] type of the value pointers lead to.
    fn concrete(&self) -> Option<u16> {
        let mut id = match self.ty {
            Static::Go(id) => id,
            Static::Own | Static::Interface | Static::Named(_) => match &self.value {
                Value::Object(o) => type_id(o.type_name.trim_start_matches('*'))?,
                Value::Go(g) => match &**g {
                    Go::Ptr(id, _) | Go::Keyed(id, _) => *id,
                    Go::Text(t) => type_id(t.type_name)?,
                },
                _ => return None,
            },
        };
        while let Kind::Ptr(elem) = TYPES[id as usize].kind {
            id = elem;
        }
        Some(id)
    }

    /// The methods `text/template` finds, with the type they are called as.
    fn methods(&self) -> Option<(&'static str, &'static [Method])> {
        if let Some(id) = self.concrete()
            && !TYPES[id as usize].methods.is_empty()
        {
            return Some((TYPES[id as usize].name, TYPES[id as usize].methods));
        }
        let name = match (self.ty, &self.value) {
            (Static::Named(name), _) => name,
            (_, Value::Go(g)) => match &**g {
                Go::Text(t) => t.type_name,
                _ => return None,
            },
            _ => return None,
        };
        RESULT_METHODS.iter().find(|(n, _)| *n == name).map(|(n, m)| (*n, *m))
    }

    /// The static type of an element or member of this list or map.
    fn element(&self, item: &Value) -> Static {
        if let Some(id) = self.concrete() {
            match TYPES[id as usize].kind {
                Kind::Slice(elem) | Kind::Array(elem, _) | Kind::Map(_, elem) => return Static::Go(elem),
                _ => {}
            }
        }
        match item {
            Value::Object(_) | Value::Go(_) => Static::Own,
            _ => Static::Interface,
        }
    }
}

fn type_id(name: &str) -> Option<u16> {
    TYPES.iter().position(|t| t.name == name).map(|i| i as u16)
}

/// The static type of a method's result, from its Go type's name.
fn result_static(name: &'static str) -> Static {
    match type_id(name) {
        Some(id) => Static::Go(id),
        None => Static::Named(name),
    }
}

/// The type of a function parameter, as `evalArg` converts to it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Param {
    Any,
    Str,
    Int,
}

/// A function's parameters and, for a variadic one, the type of the rest.
fn signature(name: &str, funcs: Funcs) -> (&'static [Param], Option<Param>) {
    use Param::{Any, Int, Str};
    match (name, funcs) {
        ("json" | "title" | "lower" | "upper", Funcs::Header) => (&[Str], None),
        ("split" | "join", Funcs::Header) => (&[Str, Str], None),
        ("truncate", _) => (&[Str, Int], None),
        ("json" | "not" | "len", _) => (&[Any], None),
        ("split", _) => (&[Str, Str], None),
        ("join", _) => (&[Any, Str], None),
        ("title" | "lower" | "upper", _) => (&[Str], None),
        ("pad", _) => (&[Str, Int, Int], None),
        ("index" | "slice" | "eq" | "and" | "or", _) => (&[Any], Some(Any)),
        ("printf", _) => (&[Str], Some(Any)),
        ("command", Funcs::Hooks(_)) => (&[], None),
        ("flagValue", Funcs::Hooks(_)) => (&[Str], None),
        ("argValue", Funcs::Hooks(_)) => (&[Int], None),
        ("flag", Funcs::Hooks(_)) => (&[Any, Str], None),
        ("arg", Funcs::Hooks(_)) => (&[Any, Int], None),
        ("ne" | "lt" | "le" | "gt" | "ge", _) => (&[Any, Any], None),
        _ => (&[], Some(Any)),
    }
}

/// What `evalCall` checks before it evaluates any argument: their count
/// and the number of results.
fn arity(name: &str, fixed: usize, variadic: bool, given: usize, given_args: usize) -> Result<(), String> {
    if variadic {
        if given < fixed {
            return Err(format!("wrong number of args for {name}: want at least {fixed} got {given_args}"));
        }
    } else if given != fixed {
        return Err(format!("wrong number of args for {name}: want {fixed} got {given}"));
    }
    Ok(())
}

/// `goodFunc` for a method's results.
fn good_results(name: &str, results: &[&str]) -> Result<(), String> {
    match results {
        [_] | [_, "error"] => Ok(()),
        [_, second] => Err(format!("invalid function signature for {name}: second return value should be error; is {second}")),
        _ => Err(format!("function {name} has {} return values; should be 1 or 2", results.len())),
    }
}

struct Exec<'t> {
    tmpl: &'t Template,
    options: Options<'t>,
    out: String,
    vars: Vec<(String, Held)>,
    /// The object type and field [`Template::reads_field`] watches for.
    watch: Option<(&'t str, &'t str)>,
    seen: bool,
    /// The node an error names: where `text/template`'s `state.at` last
    /// moved, and its text.
    node: (usize, String),
}

impl Exec<'_> {
    fn at(&mut self, pos: usize, text: String) {
        self.node = (pos, text);
    }

    fn fail(&self, message: &str) -> Flow {
        let (pos, node) = &self.node;
        let text = &self.tmpl.text[..(*pos).min(self.tmpl.text.len())];
        let line = 1 + text.matches('\n').count();
        let col = match text.rfind('\n') {
            Some(nl) => pos - nl - 1,
            None => *pos,
        };
        Flow::Error(format!("template: {name}:{line}:{col}: executing \"{name}\" at <{node}>: {message}", name = self.tmpl.name))
    }

    fn walk(&mut self, dot: &Held, nodes: &[Node]) -> Result<(), Flow> {
        for node in nodes {
            match node {
                Node::Text(t) => self.out.push_str(t),
                Node::Action(pipe) => {
                    let v = self.pipeline(dot, pipe)?;
                    if pipe.decl.is_empty() {
                        self.out.push_str(&v.value.template_print());
                    }
                }
                Node::If { branches, otherwise } | Node::With { branches, otherwise } => {
                    let with = matches!(node, Node::With { .. });
                    let mark = self.vars.len();
                    let mut done = false;
                    for (pipe, body) in branches {
                        let v = self.pipeline(dot, pipe)?;
                        if v.value.truthy() {
                            self.walk(if with { &v } else { dot }, body)?;
                            done = true;
                            break;
                        }
                    }
                    if !done {
                        self.walk(dot, otherwise)?;
                    }
                    self.vars.truncate(mark);
                }
                Node::Range { pipe, body, otherwise } => self.range(dot, pipe, body, otherwise)?,
                Node::Break => return Err(Flow::Break),
                Node::Continue => return Err(Flow::Continue),
            }
        }
        Ok(())
    }

    fn range(&mut self, dot: &Held, pipe: &Pipe, body: &[Node], otherwise: &[Node]) -> Result<(), Flow> {
        let mark = self.vars.len();
        let mut plain = pipe.clone();
        let decl = std::mem::take(&mut plain.decl);
        let mut v = self.pipeline(dot, &plain)?;
        if let Value::Go(g) = &v.value
            && let Go::Ptr(_, Some(target)) = &**g
        {
            v = Held::typed(target.clone(), v.concrete().map_or(Static::Own, Static::Go), true);
        }
        let array = v.concrete().is_some_and(|id| matches!(TYPES[id as usize].kind, Kind::Array(..)));
        let element = |item: &Value, addressable: bool| Held::typed(item.clone(), v.element(item), addressable);
        let items: Vec<(Held, Held)> = match &v.value {
            Value::List(list) => list.iter().enumerate().map(|(i, e)| (Held::own(Value::Int(i as i64)), element(e, !array || v.addressable))).collect(),
            Value::Map(entries) => {
                let mut sorted: Vec<&(String, Value)> = entries.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(&b.0));
                sorted.into_iter().map(|(k, e)| (Held::own(Value::str(k.clone())), element(e, false))).collect()
            }
            Value::Int(n) => (0..*n.max(&0)).map(|i| (Held::own(Value::Int(i)), Held::own(Value::Int(i)))).collect(),
            Value::Go(g) if let Go::Keyed(id, entries) = &**g => {
                let key_type = match TYPES[*id as usize].kind {
                    Kind::Map(key, _) => key,
                    _ => unreachable!("a keyed map has a map type"),
                };
                let key = |k: &String| Held::typed(super::gotype::typed(Some(&Value::str(k.clone())), key_type), Static::Go(key_type), false);
                entries.iter().map(|(k, e)| (key(k), element(e, false))).collect()
            }
            Value::Nil | Value::Unset | Value::NilSlice | Value::NilMap => Vec::new(),
            other => return Err(self.fail(&format!("range can't iterate over {}", other.sprint()))),
        };
        if items.is_empty() {
            self.walk(dot, otherwise)?;
            self.vars.truncate(mark);
            return Ok(());
        }
        for (key, item) in items {
            let inner = self.vars.len();
            match decl.as_slice() {
                [] => {}
                [one] => self.vars.push((one.clone(), item.clone())),
                [k, e, ..] => {
                    self.vars.push((k.clone(), key));
                    self.vars.push((e.clone(), item.clone()));
                }
            }
            let result = self.walk(&item, body);
            self.vars.truncate(inner);
            match result {
                Ok(()) | Err(Flow::Continue) => {}
                Err(Flow::Break) => break,
                Err(e) => return Err(e),
            }
        }
        self.vars.truncate(mark);
        Ok(())
    }

    fn pipeline(&mut self, dot: &Held, pipe: &Pipe) -> Result<Held, Flow> {
        self.at(pipe.pos, pipe.text());
        let mut value: Option<Held> = None;
        for cmd in &pipe.cmds {
            value = Some(self.command(dot, cmd, value)?.unwrapped());
        }
        let value = value.unwrap_or(Held::own(Value::Unset));
        if pipe.assign {
            for name in &pipe.decl {
                let Some(slot) = self.vars.iter_mut().rev().find(|(n, _)| n == name) else {
                    self.at(pipe.pos, pipe.text());
                    return Err(self.fail(&format!("undefined variable: {name}")));
                };
                slot.1 = value.clone();
            }
        } else {
            for name in &pipe.decl {
                self.vars.push((name.clone(), value.clone()));
            }
        }
        Ok(value)
    }

    fn not_a_function(&self, first: &Arg, rest: &[Arg], last: &Option<Held>) -> Result<(), Flow> {
        if !rest.is_empty() || last.is_some() {
            return Err(self.fail(&format!("can't give argument to non-function {}", first.text())));
        }
        Ok(())
    }

    fn command(&mut self, dot: &Held, cmd: &Cmd, last: Option<Held>) -> Result<Held, Flow> {
        let first = &cmd.args[0];
        let rest = &cmd.args[1..];
        match &first.kind {
            ArgKind::Field(names) => {
                self.at(first.pos, first.text());
                self.field_chain(dot, dot.clone(), names, first, rest, last)
            }
            ArgKind::Var(name, names) => {
                self.at(first.chain, first.text());
                let v = self.variable(name)?;
                if names.is_empty() {
                    self.not_a_function(first, rest, &last)?;
                    return Ok(v);
                }
                self.field_chain(dot, v, names, first, rest, last)
            }
            ArgKind::Pipe(pipe, names) if names.is_empty() => {
                self.not_a_function(first, rest, &last)?;
                self.pipeline(dot, pipe)
            }
            ArgKind::Ident(name, names) if names.is_empty() => {
                self.at(first.pos, name.clone());
                self.function(dot, name, (first.pos, cmd.text()), rest, last)
            }
            ArgKind::Pipe(..) | ArgKind::Ident(..) => {
                let receiver = self.chain_receiver(dot, first)?;
                let names = match &first.kind {
                    ArgKind::Pipe(_, names) | ArgKind::Ident(_, names) => names,
                    _ => unreachable!("matched above"),
                };
                self.field_chain(dot, receiver, names, first, rest, last)
            }
            ArgKind::Nil => {
                self.at(first.pos, first.text());
                Err(self.fail("nil is not a command"))
            }
            ArgKind::Dot => {
                self.at(first.pos, first.text());
                self.not_a_function(first, rest, &last)?;
                Ok(dot.clone())
            }
            _ => {
                self.at(first.pos, first.text());
                self.not_a_function(first, rest, &last)?;
                Ok(Held::own(literal(first)))
            }
        }
    }

    /// `evalChainNode` up to its fields: the pipeline or function the
    /// fields are taken from.
    fn chain_receiver(&mut self, dot: &Held, chain: &Arg) -> Result<Held, Flow> {
        self.at(chain.chain, chain.text());
        match &chain.kind {
            ArgKind::Pipe(pipe, _) => self.pipeline(dot, pipe),
            ArgKind::Ident(name, _) => {
                self.at(chain.pos, name.clone());
                self.function(dot, name, (chain.pos, name.clone()), &[], None)
            }
            _ => unreachable!("only a pipeline or a function has fields chained"),
        }
    }

    fn variable(&self, name: &str) -> Result<Held, Flow> {
        match self.vars.iter().rev().find(|(n, _)| n == name) {
            Some((_, v)) => Ok(v.clone()),
            None => Err(self.fail(&format!("undefined variable: {name}"))),
        }
    }

    fn field_chain(&mut self, dot: &Held, mut receiver: Held, names: &[String], node: &Arg, args: &[Arg], last: Option<Held>) -> Result<Held, Flow> {
        let n = names.len();
        for (i, name) in names.iter().enumerate() {
            let final_field = i + 1 == n;
            let (call_args, call_last) = if final_field { (args, last.clone()) } else { (&[][..], None) };
            receiver = self.field(dot, &receiver, name, node, call_args, call_last)?;
        }
        Ok(receiver)
    }

    /// `evalField`.
    fn field(&mut self, dot: &Held, receiver: &Held, name: &str, node: &Arg, args: &[Arg], last: Option<Held>) -> Result<Held, Flow> {
        if matches!(receiver.value, Value::Unset) {
            if self.options.missing_key_error {
                return Err(self.fail(&format!("nil data; no entry for key {name:?}")));
            }
            return Ok(Held::own(Value::Unset));
        }
        let typ = receiver.type_name();
        if receiver.is_interface() && matches!(receiver.value, Value::Nil) {
            return Err(self.fail(&format!("nil pointer evaluating {typ}.{name}")));
        }
        let (target, nil_pointer) = match &receiver.value {
            Value::Go(g) => match &**g {
                Go::Ptr(_, None) => (None, true),
                Go::Ptr(_, Some(t)) => (Some(t.clone()), false),
                _ => (Some(receiver.value.clone()), false),
            },
            other => (Some(other.clone()), false),
        };
        if let Some(Value::Object(o)) = &target {
            if self.watch.is_some_and(|(t, f)| t == o.type_name && f == name) {
                self.seen = true;
            }
            if let Some((_, method)) = o.methods.iter().find(|(n, _)| n == name) {
                let method = Rc::clone(method);
                let mut values = Vec::new();
                for a in args {
                    values.push(self.arg(dot, a)?.value);
                }
                values.extend(last.map(|l| l.value));
                return method(&values).map(Held::own).map_err(|e| {
                    self.at(node.chain, node.text());
                    self.fail(&format!("error calling {name}: {e}"))
                });
            }
        }
        let addressable = receiver.addressable || typ.starts_with('*') || matches!(&receiver.value, Value::Go(g) if matches!(**g, Go::Ptr(..)));
        if let Some((type_name, methods)) = receiver.methods()
            && let Some(method) = methods.iter().find(|m| m.name == name && (addressable || !m.pointer))
        {
            return self.method(dot, (type_name, method), target.as_ref(), node, args, last);
        }
        let has_args = !args.is_empty() || last.is_some();
        let concrete = receiver.concrete();
        match &target {
            Some(Value::Object(o)) => {
                if let Some(v) = o.field(name) {
                    if has_args {
                        return Err(self.fail(&format!("{name} has arguments but cannot be invoked as function")));
                    }
                    let ty = concrete.and_then(|id| field_type(id, name)).or_else(|| promoted_type(o, name)).map_or(Static::Own, Static::Go);
                    return Ok(Held::typed(v.clone(), ty, addressable));
                }
                if o.missing == Missing::NoValue {
                    if self.options.missing_key_error {
                        return Err(self.fail(&format!("map has no entry for key {name:?}")));
                    }
                    return Ok(Held::own(Value::Unset));
                }
            }
            Some(map @ (Value::Map(_) | Value::NilMap)) => {
                if has_args {
                    return Err(self.fail(&format!("{name} is not a method but has arguments")));
                }
                let found = match map {
                    Value::Map(entries) => entries.iter().find(|(k, _)| k == name).map(|(_, v)| v),
                    _ => None,
                };
                return match found {
                    Some(v) => Ok(Held::typed(v.clone(), receiver.element(v), false)),
                    None if self.options.missing_key_error => Err(self.fail(&format!("map has no entry for key {name:?}"))),
                    None => Ok(Held::own(Value::Unset)),
                };
            }
            _ => {}
        }
        if nil_pointer && concrete.is_none_or(|id| !matches!(TYPES[id as usize].kind, Kind::Struct(_)) || field_type(id, name).is_some()) {
            return Err(self.fail(&format!("nil pointer evaluating {typ}.{name}")));
        }
        Err(self.fail(&format!("can't evaluate field {name} in type {typ}")))
    }

    /// `evalCall` for a method of one of Docker's Go types.
    fn method(&mut self, dot: &Held, (type_name, method): (&'static str, &Method), receiver: Option<&Value>, node: &Arg, args: &[Arg], last: Option<Held>) -> Result<Held, Flow> {
        let given = args.len() + usize::from(last.is_some());
        arity(method.name, method.params.len(), false, given, args.len()).map_err(|e| self.fail(&e))?;
        good_results(method.name, method.results).map_err(|e| self.fail(&e))?;
        let mut values = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let param = method.params[i];
            values.push(self.method_arg(dot, a, param)?);
        }
        if let Some(l) = last {
            let param = method.params.last().copied().unwrap_or("interface {}");
            values.push(self.typed_value(l, param)?);
        }
        let result = match receiver {
            Some(r) => super::gomethod::call(type_name, method.name, r, &values),
            None if method.pointer && method.name == "Copy" => Ok(Value::Go(Rc::new(Go::Ptr(type_id(&format!("*{type_name}")).unwrap_or(0), None)))),
            None => Err(super::gomethod::Refused::Failed("runtime error: invalid memory address or nil pointer dereference".to_owned())),
        };
        match result {
            Ok(value) => Ok(Held::typed(value, result_static(method.results[0]), false)),
            Err(refused) => {
                self.at(node.chain, node.text());
                Err(self.fail(&match refused {
                    super::gomethod::Refused::Failed(e) => format!("error calling {}: {e}", method.name),
                    super::gomethod::Refused::Unsupported => format!("ctrs client does not support calling {type_name}.{} in a template", method.name),
                }))
            }
        }
    }

    /// `evalArg` for a method's parameter of Go type `param`: a constant of
    /// the parameter's kind converts; another value must already be of the
    /// type.
    fn method_arg(&mut self, dot: &Held, a: &Arg, param: &'static str) -> Result<Value, Flow> {
        self.at(a.pos, a.text());
        let kind = type_id(param).map(|id| TYPES[id as usize].kind);
        let integer = matches!(param, "int" | "int64" | "uint16" | "time.Duration") || matches!(kind, Some(Kind::Int | Kind::Uint) | Some(Kind::Special(super::gotype::Special::Duration)));
        let string = param == "string" || matches!(kind, Some(Kind::Str));
        match &a.kind {
            ArgKind::Number(n) if integer => match parse_number(n) {
                Some(Value::Int(i)) if param == "time.Duration" => Ok(Value::Go(Rc::new(Go::Text(super::gotype::Text::new("time.Duration", super::gotype::Data::Duration(i)))))),
                Some(v @ Value::Int(_)) => Ok(v),
                _ => Err(self.fail(&format!("expected integer; found {n}"))),
            },
            ArgKind::Char(c) if integer => Ok(Value::Int(i64::from(u32::from(*c)))),
            ArgKind::Str(s, _) if string => Ok(Value::str(s.clone())),
            ArgKind::Nil if param.starts_with(['*', '[']) => Ok(Value::Nil),
            ArgKind::Nil => Err(self.fail(&format!("cannot assign nil to {param}"))),
            ArgKind::Number(_) | ArgKind::Char(_) | ArgKind::Str(..) | ArgKind::Bool(_) => {
                let what = if integer {
                    "integer"
                } else if string {
                    "string"
                } else {
                    return Err(self.fail(&format!("can't handle {} for arg of type {param}", a.text())));
                };
                Err(self.fail(&format!("expected {what}; found {}", a.text())))
            }
            _ => {
                let held = self.arg(dot, a)?;
                self.typed_value(held, param)
            }
        }
    }

    /// `validateType`: the value, when it is of type `param` or of the type
    /// a pointer parameter points to.
    fn typed_value(&self, held: Held, param: &str) -> Result<Value, Flow> {
        let nilable = param.starts_with(['*', '[']);
        if matches!(held.value, Value::Unset) {
            return if nilable { Ok(Value::Nil) } else { Err(self.fail(&format!("invalid value; expected {param}"))) };
        }
        let name = if held.is_interface() && !matches!(held.value, Value::Nil) { held.value.type_name() } else { held.type_name() };
        if name == param || param.strip_prefix('*') == Some(name.as_str()) {
            return Ok(held.value);
        }
        Err(self.fail(&format!("wrong type for value; expected {param}; got {name}")))
    }

    fn arg(&mut self, dot: &Held, a: &Arg) -> Result<Held, Flow> {
        self.at(a.pos, a.text());
        match &a.kind {
            ArgKind::Field(names) => self.field_chain(dot, dot.clone(), names, a, &[], None),
            ArgKind::Dot => Ok(dot.clone()),
            ArgKind::Var(name, names) => {
                self.at(a.chain, a.text());
                let v = self.variable(name)?;
                if names.is_empty() { Ok(v) } else { self.field_chain(dot, v, names, a, &[], None) }
            }
            ArgKind::Pipe(pipe, names) if names.is_empty() => self.pipeline(dot, pipe),
            ArgKind::Ident(name, names) if names.is_empty() => self.function(dot, name, (a.pos, name.clone()), &[], None),
            ArgKind::Pipe(_, names) | ArgKind::Ident(_, names) => {
                let receiver = self.chain_receiver(dot, a)?;
                self.field_chain(dot, receiver, names, a, &[], None)
            }
            _ => Ok(Held::own(literal(a))),
        }
    }

    /// A function argument of parameter type `param`, as `evalArg` gives
    /// it: a constant of the wrong kind or a value of another type fails
    /// at the argument.
    fn function_arg(&mut self, dot: &Held, a: &Arg, param: Param) -> Result<Held, Flow> {
        let (expected, kind) = match param {
            Param::Any => return self.arg(dot, a),
            Param::Str => ("string", "string"),
            Param::Int => ("int", "integer"),
        };
        self.at(a.pos, a.text());
        let constant_fits = match &a.kind {
            ArgKind::Str(..) => Some(param == Param::Str),
            ArgKind::Number(n) => Some(param == Param::Int && matches!(parse_number(n), Some(Value::Int(_)))),
            ArgKind::Char(_) => Some(param == Param::Int),
            ArgKind::Bool(_) => Some(false),
            ArgKind::Nil => return Err(self.fail(&format!("cannot assign nil to {expected}"))),
            _ => None,
        };
        match constant_fits {
            Some(true) => Ok(Held::own(literal(a))),
            Some(false) => Err(self.fail(&format!("expected {kind}; found {}", a.text()))),
            None => {
                let held = self.arg(dot, a)?;
                if matches!(held.value, Value::Unset) {
                    return Err(self.fail(&format!("invalid value; expected {expected}")));
                }
                let got = if held.is_interface() && !matches!(held.value, Value::Nil) { held.value.type_name() } else { held.type_name() };
                let got = if got == "json.Number" && !held.is_interface() { "int".to_owned() } else { got };
                if got != expected {
                    return Err(self.fail(&format!("wrong type for value; expected {expected}; got {got}")));
                }
                Ok(held)
            }
        }
    }

    /// `evalFunction` and `evalCall` for a builtin or Docker function;
    /// `call_node` is where an error the function returns is named.
    fn function(&mut self, dot: &Held, name: &str, call_node: (usize, String), args: &[Arg], last: Option<Held>) -> Result<Held, Flow> {
        let (params, rest) = signature(name, self.options.funcs);
        let given = args.len() + usize::from(last.is_some());
        arity(name, params.len(), rest.is_some(), given, args.len()).map_err(|e| self.fail(&e))?;
        if name == "and" || name == "or" {
            let mut v = Held::own(Value::Unset);
            for a in args {
                v = self.arg(dot, a)?;
                if v.value.truthy() == (name == "or") {
                    return Ok(v);
                }
            }
            if let Some(l) = last {
                v = l;
            }
            return Ok(v);
        }
        let mut held = Vec::new();
        for (i, a) in args.iter().enumerate() {
            let param = params.get(i).copied().or(rest).unwrap_or(Param::Any);
            held.push(self.function_arg(dot, a, param)?);
        }
        held.extend(last);
        let indexed = (name == "index").then(|| held.first().cloned()).flatten();
        let keys = held.len().saturating_sub(1);
        let types: Vec<String> = held.iter().map(Held::dynamic_type).collect();
        let values: Vec<Value> = held.into_iter().map(|h| h.value).collect();
        if name == "json" && let Some((watched, _)) = self.watch && values.iter().any(|v| matches!(v, Value::Object(o) if o.type_name == watched)) {
            self.seen = true;
        }
        call(name, &values, &types, self.options.funcs).map(|value| match &indexed {
            Some(container) if keys > 0 => {
                let ty = index_static(container, keys, &value);
                let value = match (&value, ty) {
                    (Value::Nil, Static::Go(elem)) => super::gotype::typed(None, elem),
                    _ => value,
                };
                Held::typed(value, ty, false)
            }
            _ => Held::own(value),
        }).map_err(|e| {
            self.at(call_node.0, call_node.1.clone());
            let message = if e.starts_with("wrong number of args") || e.starts_with("wrong type for value") { e } else { format!("error calling {name}: {e}") };
            self.fail(&message)
        })
    }
}

/// The type of a field an object built here promotes from one of Docker's
/// Go types it embeds (`dockerInfo`'s `*system.Info`).
fn promoted_type(o: &super::value::Object, name: &str) -> Option<u16> {
    o.embedded.iter().find_map(|i| Held::own(o.fields.get(*i)?.1.clone()).concrete().and_then(|id| field_type(id, name)))
}

/// The field of struct type `id` named `name`, an embedded struct's
/// promoted ones included, by its Go type.
fn field_type(id: u16, name: &str) -> Option<u16> {
    let Kind::Struct(fields) = TYPES[id as usize].kind else { return None };
    if let Some(f) = fields.iter().find(|f| f.name == name) {
        return Some(f.ty);
    }
    fields.iter().filter(|f| f.embedded).find_map(|f| {
        let mut inner = f.ty;
        while let Kind::Ptr(elem) = TYPES[inner as usize].kind {
            inner = elem;
        }
        field_type(inner, name)
    })
}

/// The static type of what `index` takes `keys` levels into `container`:
/// the element type of a typed list or map, else an `interface {}`
/// holding a member of decoded JSON.
fn index_static(container: &Held, keys: usize, item: &Value) -> Static {
    let Some(mut id) = container.concrete() else { return container.element(item) };
    for _ in 0..keys {
        match TYPES[id as usize].kind {
            Kind::Slice(elem) | Kind::Array(elem, _) | Kind::Map(_, elem) => id = elem,
            _ => return Static::Own,
        }
        while let Kind::Ptr(elem) = TYPES[id as usize].kind {
            if keys > 1 {
                id = elem;
            } else {
                break;
            }
        }
    }
    Static::Go(id)
}

/// A constant's value.
fn literal(a: &Arg) -> Value {
    match &a.kind {
        ArgKind::Str(s, _) => Value::str(s.clone()),
        ArgKind::Number(n) => parse_number(n).unwrap_or(Value::Int(0)),
        ArgKind::Char(c) => Value::Int(i64::from(u32::from(*c))),
        ArgKind::Bool(b) => Value::Bool(*b),
        _ => Value::Nil,
    }
}

fn want(name: &str, values: &[Value], n: usize) -> Result<(), String> {
    if values.len() == n { Ok(()) } else { Err(format!("wrong number of args for {name}: want {n} got {}", values.len())) }
}

fn string_arg(v: &Value) -> Result<String, String> {
    match v {
        Value::Str(s) => Ok(s.clone()),
        other => Err(format!("wrong type for value; expected string; got {}", other.type_name())),
    }
}

fn int_arg(v: &Value) -> Result<i64, String> {
    match v {
        Value::Int(_) | Value::Number(_) => v.as_i64().ok_or_else(|| format!("wrong type for value; expected int; got {}", v.type_name())),
        other => Err(format!("wrong type for value; expected int; got {}", other.type_name())),
    }
}

/// A builtin or Docker function on `values`, whose Go types are `types`.
fn call(name: &str, values: &[Value], types: &[String], funcs: Funcs) -> Result<Value, String> {
    if let Funcs::Hooks(hook) = funcs
        && matches!(name, "command" | "flagValue" | "argValue" | "flag" | "arg")
    {
        return hook(name, values);
    }
    if matches!(funcs, Funcs::Header) && matches!(name, "json" | "split" | "join" | "title" | "lower" | "upper" | "truncate") {
        let n = match name {
            "json" | "title" | "lower" | "upper" => 1,
            _ => 2,
        };
        want(name, values, n)?;
        return string_arg(&values[0]).map(Value::Str);
    }
    match name {
        "not" => {
            want(name, values, 1)?;
            Ok(Value::Bool(!values[0].truthy()))
        }
        "len" => {
            want(name, values, 1)?;
            let ty = types.first().map_or("", String::as_str);
            match &values[0] {
                Value::Number(s) if ty == "json.Number" => Ok(Value::Int(s.len() as i64)),
                Value::Number(_) | Value::Int(_) | Value::Float(_) | Value::Bool(_) => Err(format!("len of type {ty}")),
                Value::Go(g) if let super::gotype::Go::Text(t) = &**g && let super::gotype::Data::Mac(b) | super::gotype::Data::Bytes(b) = &t.data => Ok(Value::Int(b.as_ref().map_or(0, Vec::len) as i64)),
                Value::Go(g) if let super::gotype::Go::Ptr(_, None) = &**g => Err("len of nil pointer".to_owned()),
                Value::Str(s) => Ok(Value::Int(s.len() as i64)),
                Value::List(l) => Ok(Value::Int(l.len() as i64)),
                Value::NilSlice | Value::NilMap => Ok(Value::Int(0)),
                Value::Map(m) => Ok(Value::Int(m.len() as i64)),
                Value::Go(g) if let super::gotype::Go::Keyed(_, m) = &**g => Ok(Value::Int(m.len() as i64)),
                _ => Err(format!("len of type {}", ty.trim_start_matches('*'))),
            }
        }
        "index" => {
            let Some((first, keys)) = values.split_first() else { return Err("wrong number of args for index: want at least 1 got 0".to_owned()) };
            let mut v = first.clone();
            for key in keys {
                v = match (&v, key) {
                    (Value::List(l), k) => {
                        let i = k.as_i64().ok_or_else(|| format!("cannot index slice/array with type {}", k.type_name()))?;
                        match usize::try_from(i).ok().and_then(|at| l.get(at)) {
                            Some(item) => item.clone(),
                            None if i == l.len() as i64 => return Err("reflect: slice index out of range".to_owned()),
                            None => return Err(format!("index out of range: {i}")),
                        }
                    }
                    (Value::Map(m), Value::Str(k)) => match m.iter().find(|(name, _)| name == k) {
                        Some((_, v)) => v.clone(),
                        None if m.iter().all(|(_, v)| matches!(v, Value::Str(_))) => Value::str(""),
                        None => Value::Nil,
                    },
                    (Value::Map(_), k) => return Err(format!("value has type {}; should be string", k.type_name())),
                    (Value::NilMap, _) => Value::Nil,
                    (Value::Go(g), k) if matches!(**g, super::gotype::Go::Keyed(..)) => {
                        let key = g.type_name().strip_prefix("map[").and_then(|t| t.split_once(']')).map_or("", |(k, _)| k);
                        return Err(format!("value has type {}; should be {key}", k.type_name()));
                    }
                    (Value::NilSlice, k) => return Err(format!("index out of range: {}", k.sprint())),
                    (Value::Nil | Value::Unset, _) => return Err("index of untyped nil".to_owned()),
                    (other, _) => return Err(format!("can't index item of type {}", other.type_name())),
                };
            }
            Ok(v)
        }
        "slice" => {
            let Some((first, bounds)) = values.split_first() else { return Err("wrong number of args for slice: want at least 1 got 0".to_owned()) };
            let len = match first {
                Value::Str(s) => s.len(),
                Value::List(l) => l.len(),
                Value::NilSlice => 0,
                other => return Err(format!("can't slice item of type {}", other.type_name())),
            };
            let mut index = Vec::new();
            for b in bounds {
                let i = b.as_i64().ok_or_else(|| "cannot index slice/array with nil".to_owned())?;
                if i < 0 || i as usize > len {
                    return Err(format!("index out of range: {i}"));
                }
                index.push(i as usize);
            }
            let (lo, hi) = (index.first().copied().unwrap_or(0), index.get(1).copied().unwrap_or(len));
            if lo > hi {
                return Err(format!("invalid slice index: {lo} > {hi}"));
            }
            match first {
                Value::Str(s) => s.get(lo..hi).map(Value::str).ok_or_else(|| format!("index out of range: {hi}")),
                Value::List(l) => Ok(Value::List(l[lo..hi].to_vec())),
                _ => Ok(Value::List(Vec::new())),
            }
        }
        "print" => Ok(Value::Str(sprint(values))),
        "println" => Ok(Value::Str(format!("{}\n", values.iter().map(Value::sprint).collect::<Vec<_>>().join(" ")))),
        "printf" => {
            let Some((format, rest)) = values.split_first() else { return Err("wrong number of args for printf: want at least 1 got 0".to_owned()) };
            Ok(Value::Str(sprintf(&string_arg(format)?, rest, types.get(1..).unwrap_or_default())))
        }
        "eq" | "ne" | "lt" | "le" | "gt" | "ge" => compare(name, values),
        "html" => Ok(Value::Str(html_escape(&sprint(values)))),
        "js" => Ok(Value::Str(js_escape(&sprint(values)))),
        "urlquery" => Ok(Value::Str(super::api::query_escape(&sprint(values)))),
        "json" => {
            want(name, values, 1)?;
            Ok(Value::Str(values[0].to_json()))
        }
        "split" => {
            want(name, values, 2)?;
            let (s, sep) = (string_arg(&values[0])?, string_arg(&values[1])?);
            let parts: Vec<Value> = if sep.is_empty() { s.chars().map(|c| Value::Str(c.to_string())).collect() } else { s.split(sep.as_str()).map(Value::str).collect() };
            Ok(Value::List(parts))
        }
        "join" => {
            want(name, values, 2)?;
            let sep = string_arg(&values[1])?;
            match &values[0] {
                Value::Nil | Value::Unset => Ok(Value::str("")),
                Value::List(items) => Ok(Value::Str(items.iter().map(Value::sprint).collect::<Vec<_>>().join(&sep))),
                Value::Map(entries) => {
                    let mut out: Vec<String> = entries.iter().map(|(_, v)| v.sprint()).collect();
                    out.sort();
                    Ok(Value::Str(out.join(&sep)))
                }
                other => Err(format!("expected slice, got {}", other.type_name())),
            }
        }
        "title" => {
            want(name, values, 1)?;
            Ok(Value::Str(title(&string_arg(&values[0])?)))
        }
        "lower" => {
            want(name, values, 1)?;
            Ok(Value::Str(string_arg(&values[0])?.to_lowercase()))
        }
        "upper" => {
            want(name, values, 1)?;
            Ok(Value::Str(string_arg(&values[0])?.to_uppercase()))
        }
        "pad" => {
            want(name, values, 3)?;
            let s = string_arg(&values[0])?;
            let (prefix, suffix) = (int_arg(&values[1])?, int_arg(&values[2])?);
            if s.is_empty() {
                return Ok(Value::Str(s));
            }
            Ok(Value::Str(format!("{}{s}{}", " ".repeat(prefix.max(0) as usize), " ".repeat(suffix.max(0) as usize))))
        }
        "truncate" => {
            want(name, values, 2)?;
            let s = string_arg(&values[0])?;
            let n = int_arg(&values[1])?.max(0) as usize;
            if s.len() < n {
                return Ok(Value::Str(s));
            }
            Ok(Value::Str(String::from_utf8_lossy(&s.as_bytes()[..n]).into_owned()))
        }
        _ => Err(format!("function {name:?} not defined")),
    }
}

/// `fmt.Sprint`: spaces between operands when neither side is a string.
fn sprint(values: &[Value]) -> String {
    let mut out = String::new();
    for (i, v) in values.iter().enumerate() {
        let is_str = |v: &Value| matches!(v, Value::Str(_));
        if i > 0 && !is_str(v) && !is_str(&values[i - 1]) {
            out.push(' ');
        }
        out.push_str(&v.sprint());
    }
    out
}

/// Go's `fmt.Sprintf` over `args`, whose Go types are `types`: flags,
/// widths and precisions, `*` taking either from the next argument, and
/// values of Docker's Go types printed through them ([`super::gofmt`]).
fn sprintf(format: &str, args: &[Value], types: &[String]) -> String {
    let mut out = String::new();
    let mut next = 0;
    let mut chars = format.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '%' {
            out.push(c);
            continue;
        }
        let mut flags = String::new();
        while let Some(&f) = chars.peek().filter(|f| matches!(f, '-' | '+' | '#' | '0' | ' ')) {
            flags.push(f);
            chars.next();
        }
        let mut width = String::new();
        if chars.peek() == Some(&'*') {
            chars.next();
            match int_from_arg(args, types, &mut next) {
                Some(n) if n < 0 => {
                    flags = flags.replace('0', "");
                    flags.push('-');
                    width = n.unsigned_abs().to_string();
                }
                Some(n) => width = n.to_string(),
                None => out.push_str("%!(BADWIDTH)"),
            }
        }
        while let Some(&d) = chars.peek().filter(|d| d.is_ascii_digit()) {
            width.push(d);
            chars.next();
        }
        let mut precision: Option<usize> = None;
        if chars.peek() == Some(&'.') {
            chars.next();
            if chars.peek() == Some(&'*') {
                chars.next();
                match int_from_arg(args, types, &mut next) {
                    Some(n) if n >= 0 => precision = Some(n as usize),
                    _ => out.push_str("%!(BADPREC)"),
                }
            } else {
                let mut p = String::new();
                while let Some(&d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                    p.push(d);
                    chars.next();
                }
                precision = Some(p.parse().unwrap_or(0));
            }
        }
        let Some(verb) = chars.next() else {
            out.push_str("%!(NOVERB)");
            break;
        };
        if verb == '%' {
            out.push('%');
            continue;
        }
        let Some(arg) = args.get(next) else {
            let _ = write!(out, "%!{verb}(MISSING)");
            continue;
        };
        let ty = types.get(next).map_or("", String::as_str);
        next += 1;
        let width: Option<usize> = if width.is_empty() { None } else { width.parse().ok() };
        if verb != 'T'
            && let Some(body) = super::gofmt::print(arg, ty, verb, &flags, width, precision, &format_verb)
        {
            out.push_str(&body);
            continue;
        }
        let body = if verb == 'T' { ty.to_owned() } else { format_verb(verb, arg, ty, &flags, width, precision) };
        out.push_str(&pad(&body, width, &flags));
    }
    if next < args.len() {
        out.push_str("%!(EXTRA ");
        let extra: Vec<String> = args[next..].iter().zip(&types[next.min(types.len())..]).map(|(a, ty)| format!("{ty}={}", a.sprint())).collect();
        out.push_str(&extra.join(", "));
        out.push(')');
    }
    out
}

/// Go's `fmt` padding of one value: to `width`, with zeros when the `0` flag
/// is given and `-` is not, else spaces; a sign and a `0x`, `0X`, `0b` or
/// `0o` prefix stay in front of the zeros.
pub fn pad(body: &str, width: Option<usize>, flags: &str) -> String {
    let Some(width) = width.filter(|w| *w > 0) else { return body.to_owned() };
    let len = body.chars().count();
    if len >= width {
        return body.to_owned();
    }
    let fill = width - len;
    if flags.contains('-') {
        return format!("{body}{}", " ".repeat(fill));
    }
    if !flags.contains('0') {
        return format!("{}{body}", " ".repeat(fill));
    }
    let (sign, rest) = match body.as_bytes().first() {
        Some(b'-' | b'+' | b' ') => body.split_at(1),
        _ => ("", body),
    };
    let (prefix, digits) = ["0x", "0X", "0b", "0o"].iter().find_map(|p| rest.strip_prefix(p).map(|digits| (&rest[..2], digits))).unwrap_or(("", rest));
    format!("{sign}{prefix}{}{digits}", "0".repeat(fill))
}

/// Go's `intFromArg`: the next argument as a `*` width or precision, when
/// it is of an integer kind; it is consumed either way.
fn int_from_arg(args: &[Value], types: &[String], next: &mut usize) -> Option<i64> {
    let arg = args.get(*next)?;
    let ty = types.get(*next).map_or("", String::as_str);
    *next += 1;
    let integer_kind = matches!(ty, "int" | "int8" | "int16" | "int32" | "int64" | "uint" | "uint8" | "uint16" | "uint32" | "uint64" | "uintptr" | "time.Month" | "time.Weekday" | "time.Duration");
    match arg {
        Value::Int(i) if integer_kind => Some(*i),
        Value::Number(n) if integer_kind => n.parse().ok(),
        _ => None,
    }
}

/// One verb of `fmt` on an argument of Go type `ty`: a `Stringer`'s text for
/// `%v %s %q %x %X` (`handleMethods`), else by the value's kind.
fn format_verb(verb: char, arg: &Value, ty: &str, flags: &str, width: Option<usize>, precision: Option<usize>) -> String {
    use super::gotype::{Data, Go};
    let shown = match arg {
        Value::Go(g) if let Go::Text(t) = &**g => match &t.data {
            Data::Month(n) | Data::Weekday(n) | Data::Mode(n) => n.to_string(),
            Data::Duration(ns) => ns.to_string(),
            _ => arg.sprint(),
        },
        _ => arg.sprint(),
    };
    let bad = || format!("%!{verb}({ty}={})", pad(&shown, width, flags));
    let typed = match arg {
        Value::Number(n) => n.parse::<i64>().map(Value::Int).or_else(|_| n.parse::<f64>().map(Value::Float)).unwrap_or_else(|_| arg.clone()),
        Value::Go(g) if let Go::Text(t) = &**g => match &t.data {
            _ if matches!(verb, 'v' | 's' | 'q' | 'x' | 'X') && !matches!(t.data, Data::Bytes(_)) => Value::Str(t.display.clone()),
            Data::Month(n) | Data::Weekday(n) | Data::Mode(n) => Value::Int(i64::from(*n)),
            Data::Duration(ns) => Value::Int(*ns),
            Data::Mac(bytes) | Data::Bytes(bytes) => {
                let bytes = bytes.as_deref().unwrap_or_default();
                return match verb {
                    's' => String::from_utf8_lossy(bytes).into_owned(),
                    'q' => go_quote(&String::from_utf8_lossy(bytes)),
                    'x' => bytes.iter().map(|b| format!("{b:02x}")).collect::<Vec<_>>().join(if flags.contains(' ') { " " } else { "" }),
                    'X' => bytes.iter().map(|b| format!("{b:02X}")).collect::<Vec<_>>().join(if flags.contains(' ') { " " } else { "" }),
                    'v' | 'd' => format!("[{}]", bytes.iter().map(u8::to_string).collect::<Vec<_>>().join(" ")),
                    _ => format!("[{}]", bytes.iter().map(|b| format_verb(verb, &Value::Int(i64::from(*b)), "uint8", flags, width, precision)).collect::<Vec<_>>().join(" ")),
                };
            }
            _ => return bad(),
        },
        other => other.clone(),
    };
    let arg = &typed;
    let number = |v: &Value| -> Option<f64> {
        match v {
            Value::Int(i) => Some(*i as f64),
            Value::Float(f) => Some(*f),
            Value::Number(n) => n.parse().ok(),
            _ => None,
        }
    };
    match verb {
        'v' | 's' => {
            if verb == 's' && matches!(arg, Value::Int(_) | Value::Float(_) | Value::Bool(_)) {
                return bad();
            }
            let text = arg.sprint();
            match precision {
                Some(p) => text.chars().take(p).collect(),
                None => text,
            }
        }
        'd' => match arg {
            Value::Int(i) => {
                if flags.contains('+') && *i >= 0 { format!("+{i}") } else { i.to_string() }
            }
            _ => bad(),
        },
        'b' | 'o' | 'O' | 'U' => match arg {
            Value::Int(i) => {
                let (sign, n) = if *i < 0 { ("-", i.unsigned_abs()) } else { ("", *i as u64) };
                match verb {
                    'b' if flags.contains('#') => format!("{sign}0b{n:b}"),
                    'b' => format!("{sign}{n:b}"),
                    'o' if flags.contains('#') => format!("{sign}0{n:o}"),
                    'o' => format!("{sign}{n:o}"),
                    'O' => format!("{sign}0o{n:o}"),
                    _ => format!("U+{:04X}", *i),
                }
            }
            _ => bad(),
        },
        'q' => match arg {
            Value::Str(s) => go_quote(s),
            Value::Int(i) => go_quote_rune(u32::try_from(*i).ok().and_then(char::from_u32).unwrap_or('\u{fffd}')),
            _ => bad(),
        },
        'x' | 'X' => {
            let sharp = flags.contains('#');
            let text = match arg {
                Value::Int(i) if sharp && *i < 0 => format!("-0x{:x}", i.unsigned_abs()),
                Value::Int(i) if sharp => format!("0x{i:x}"),
                Value::Int(i) => format!("{i:x}"),
                Value::Str(s) => {
                    let spaced = flags.contains(' ');
                    let prefix = if sharp { "0x" } else { "" };
                    let bytes: Vec<String> = s.bytes().map(|b| format!("{b:02x}")).collect();
                    if spaced { bytes.iter().map(|b| format!("{prefix}{b}")).collect::<Vec<_>>().join(" ") } else if bytes.is_empty() { String::new() } else { format!("{prefix}{}", bytes.concat()) }
                }
                _ => return bad(),
            };
            if verb == 'X' { text.replace("0x", "0X").to_uppercase() } else { text }
        }
        't' => match arg {
            Value::Bool(b) => b.to_string(),
            _ => bad(),
        },
        'c' => match arg {
            Value::Int(i) => char::from_u32(*i as u32).map_or_else(bad, |c| c.to_string()),
            _ => bad(),
        },
        'f' | 'F' => number(arg).map_or_else(bad, |f| format!("{f:.*}", precision.unwrap_or(6))),
        'e' | 'E' => number(arg).map_or_else(bad, |f| {
            let text = format!("{f:.*e}", precision.unwrap_or(6));
            let (m, e) = text.split_once('e').unwrap_or((&text, "0"));
            let e: i32 = e.parse().unwrap_or(0);
            format!("{m}{verb}{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
        }),
        'g' | 'G' => number(arg).map_or_else(bad, |f| {
            let text = match precision {
                Some(p) => super::value::format_g_precision(f, p),
                None => super::value::format_float_g(f),
            };
            if verb == 'G' { text.replace('e', "E") } else { text }
        }),
        _ => bad(),
    }
}

/// Go's `strconv.QuoteRune`: the rune in single quotes, escaped as
/// `strconv.Quote` escapes it, a quote mark itself included.
fn go_quote_rune(c: char) -> String {
    match c {
        '\'' => "'\\''".to_owned(),
        '"' => "'\"'".to_owned(),
        c => {
            let quoted = go_quote(&c.to_string());
            format!("'{}'", &quoted[1..quoted.len() - 1])
        }
    }
}

/// Go's `strconv.Quote`.
pub fn go_quote(s: &str) -> String {
    let mut out = String::from("\"");
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{7}' => out.push_str("\\a"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\u{b}' => out.push_str("\\v"),
            c if (c as u32) < 0x20 || c == '\u{7f}' => {
                let _ = write!(out, "\\x{:02x}", c as u32);
            }
            c if c.is_control() => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn html_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '"' => out.push_str("&#34;"),
            '\'' => out.push_str("&#39;"),
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '\0' => out.push('\u{fffd}'),
            c => out.push(c),
        }
    }
    out
}

fn js_escape(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\'' => out.push_str("\\'"),
            '"' => out.push_str("\\\""),
            '<' => out.push_str("\\u003C"),
            '>' => out.push_str("\\u003E"),
            '&' => out.push_str("\\u0026"),
            '=' => out.push_str("\\u003D"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04X}", c as u32);
            }
            c => out.push(c),
        }
    }
    out
}

/// `strings.Title`: the first letter of each word in upper case.
fn title(s: &str) -> String {
    let mut out = String::new();
    let mut prev_sep = true;
    for c in s.chars() {
        if prev_sep && c.is_alphabetic() {
            out.extend(c.to_uppercase());
        } else {
            out.push(c);
        }
        prev_sep = !(c.is_alphanumeric() || c == '_');
    }
    out
}

#[derive(PartialEq, PartialOrd)]
enum Basic {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
}

fn basic(v: &Value) -> Option<Basic> {
    use super::gotype::{Data, Go};
    match v {
        Value::Go(g) if let Go::Text(t) = &**g => match t.data {
            Data::Month(n) | Data::Weekday(n) | Data::Mode(n) => Some(Basic::Int(i64::from(n))),
            Data::Duration(ns) => Some(Basic::Int(ns)),
            _ => None,
        },
        Value::Bool(b) => Some(Basic::Bool(*b)),
        Value::Int(i) => Some(Basic::Int(*i)),
        Value::Float(f) => Some(Basic::Float(*f)),
        Value::Number(n) => n.parse::<i64>().map(Basic::Int).ok().or_else(|| n.parse::<f64>().ok().map(Basic::Float)),
        Value::Str(s) => Some(Basic::Str(s.clone())),
        _ => None,
    }
}

fn compare(name: &str, values: &[Value]) -> Result<Value, String> {
    let Some((first, rest)) = values.split_first() else { return Err(format!("wrong number of args for {name}: want 2 got 0")) };
    if rest.is_empty() {
        return Err("missing argument for comparison".to_owned());
    }
    let equal = |a: &Value, b: &Value| -> Result<bool, String> {
        match (basic(a), basic(b)) {
            (Some(Basic::Int(_)), Some(Basic::Float(_))) | (Some(Basic::Float(_)), Some(Basic::Int(_))) => Err("incompatible types for comparison".to_owned()),
            (Some(x), Some(y)) => {
                if std::mem::discriminant(&x) != std::mem::discriminant(&y) {
                    return Err("incompatible types for comparison".to_owned());
                }
                Ok(x == y)
            }
            (None, None) => match (a, b) {
                (Value::Nil | Value::Unset, Value::Nil | Value::Unset) => Ok(true),
                (Value::Go(x), Value::Go(y)) if let (super::gotype::Go::Text(x), super::gotype::Go::Text(y)) = (&**x, &**y) && !matches!(x.data, super::gotype::Data::Mac(_) | super::gotype::Data::Bytes(_)) => {
                    if x.type_name != y.type_name {
                        return Err(format!("non-comparable types {}: {}, {}: {}", x.display, x.type_name, y.type_name, y.display));
                    }
                    Ok(x.display == y.display)
                }
                (Value::Nil | Value::Unset, _) | (_, Value::Nil | Value::Unset) => Ok(false),
                _ => Err(format!("non-comparable type {}", a.type_name())),
            },
            (Some(_), None) | (None, Some(_)) => match (a, b) {
                (Value::Nil | Value::Unset, _) | (_, Value::Nil | Value::Unset) => Ok(false),
                _ => Err("incompatible types for comparison".to_owned()),
            },
        }
    };
    match name {
        "eq" => {
            for b in rest {
                if equal(first, b)? {
                    return Ok(Value::Bool(true));
                }
            }
            Ok(Value::Bool(false))
        }
        "ne" => {
            want(name, values, 2)?;
            Ok(Value::Bool(!equal(first, &rest[0])?))
        }
        _ => {
            want(name, values, 2)?;
            let (Some(a), Some(b)) = (basic(first), basic(&rest[0])) else { return Err("invalid type for comparison".to_owned()) };
            if std::mem::discriminant(&a) != std::mem::discriminant(&b) {
                return Err("incompatible types for comparison".to_owned());
            }
            if matches!(a, Basic::Bool(_)) {
                return Err("invalid type for comparison".to_owned());
            }
            let less = a < b;
            let eq = a == b;
            Ok(Value::Bool(match name {
                "lt" => less,
                "le" => less || eq,
                "gt" => !less && !eq,
                _ => !less,
            }))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(text: &str, data: &Value) -> Result<String, String> {
        let t = Template::parse("", text)?;
        t.execute(data, Options::default()).map_err(|e| e.message)
    }

    fn data() -> Value {
        super::super::value::parse_json(br#"{"Name":"/web","State":{"Status":"running","Pid":0,"Running":true},"Labels":{"b":"2","a":"1"},"Env":["A=1","B=2"],"Ports":null}"#).unwrap()
    }

    /// What Go 1.27 printed for the same templates over a decoded
    /// `network.Inspect`, under TZ=UTC.
    #[test]
    fn methods_of_docker_types_are_called_as_go_calls_them() {
        let raw = super::super::value::parse_json(br#"{"Name":"x","Created":"2026-03-01T10:20:30.5Z","IPAM":{"Config":[{"Subnet":"10.0.0.0/24","Gateway":"10.0.0.1"}]}}"#).unwrap();
        let n = super::super::gotype::typed(Some(&raw), super::super::gotypes::NETWORK_INSPECT);
        let fails = |t: &str| run(t, &n).unwrap_err();
        assert_eq!(fails("{{.Created.Date}}"), "template: :1:10: executing \"\" at <.Created.Date>: function Date has 3 return values; should be 1 or 2");
        assert_eq!(fails("{{.Created.ISOWeek}}"), "template: :1:10: executing \"\" at <.Created.ISOWeek>: invalid function signature for ISOWeek: second return value should be error; is int");
        assert_eq!(fails("{{.Created.In nil}}"), "template: :1:10: executing \"\" at <.Created.In>: error calling In: time: missing Location in call to Time.In");
        assert_eq!(fails("{{.Created.Format}}"), "template: :1:10: executing \"\" at <.Created.Format>: wrong number of args for Format: want 1 got 0");
        assert_eq!(fails("{{.Created.Unix.X}}"), "template: :1:10: executing \"\" at <.Created.Unix.X>: can't evaluate field X in type int64");
        assert_eq!(fails("{{.Created.Month.X}}"), "template: :1:10: executing \"\" at <.Created.Month.X>: can't evaluate field X in type time.Month");
        assert_eq!(fails("{{(.Created.Add 1).X}}"), "template: :1:16: executing \"\" at <1>: can't evaluate field X in type time.Time", "the last argument evaluated is the node");
        assert_eq!(run("{{.Created.Location.String}} {{.Created.Month.String}}", &n).unwrap(), "UTC March");
    }

    #[test]
    fn fields_control_flow_and_functions() {
        let d = data();
        assert_eq!(run("{{.Name}} {{.State.Status}}", &d).unwrap(), "/web running");
        assert_eq!(run("{{if .State.Pid}}pid{{else if .State.Running}}up{{else}}no{{end}}", &d).unwrap(), "up");
        assert_eq!(run("{{range $k, $v := .Labels}}{{$k}}={{$v}};{{end}}", &d).unwrap(), "a=1;b=2;");
        assert_eq!(run("{{range .Env}}{{if eq . \"B=2\"}}{{break}}{{end}}[{{.}}]{{end}}", &d).unwrap(), "[A=1]");
        assert_eq!(run("{{with .State}}{{.Status | upper}}{{end}}", &d).unwrap(), "RUNNING");
        assert_eq!(run("{{json .Labels}} {{index .Labels \"a\"}} {{len .Env}}", &d).unwrap(), r#"{"b":"2","a":"1"} 1 2"#, "json keeps the engine's key order");
        assert_eq!(run("{{join .Env \",\"}} {{split \"a:b\" \":\"}}", &d).unwrap(), "A=1,B=2 [a b]");
        assert_eq!(run("{{.Labels}} {{.Ports}} {{.Missing}} {{printf \"%v\" .Ports}} {{index . \"Ports\"}}", &d).unwrap(), "map[a:1 b:2] <no value> <no value> <nil> <no value>", "a JSON null is a nil interface {{}}, which a pipeline prints as no value");
        assert_eq!(run("{{printf \"%-6s|%3d|%q\" .State.Status 7 \"x\"}}", &d).unwrap(), "running|  7|\"x\"");
        assert_eq!(run("{{$x := 1}}{{$x = 2}}{{$x}} {{pad \"a\" 1 2}}. {{truncate \"abcdef\" 3}} {{title \"hello world\"}}", &d).unwrap(), "2  a  . abc Hello World");
        assert_eq!(run("  {{- .Name -}}  \n", &d).unwrap(), "/web");
        assert_eq!(run("{{/* note */}}{{eq .State.Pid 0}}", &d).unwrap(), "true");
    }

    /// Go 1.27's `fmt` pads each value of a struct, slice or map to the
    /// width, not the composite, and a bad verb pads the value inside its
    /// `%!verb(type=)`. The answers below are Go's, over the types the
    /// engine's JSON makes (`docker inspect` prints the same, `cases.txt`
    /// `c13-printf-width*`).
    #[test]
    fn a_width_pads_every_value_of_a_composite() {
        let raw = super::super::value::parse_json(
            br#"{"Name":"/web","State":{"Status":"running","Running":true,"Pid":4242},"Config":{"Env":["A=1","B=2"],"Cmd":["n","g"],"Labels":{"b":"2","a":"1"}},"HostConfig":{"RestartPolicy":{"Name":"on-failure","MaximumRetryCount":3}}}"#,
        )
        .unwrap();
        let c = super::super::gotype::typed(Some(&raw), super::super::gotypes::CONTAINER_INSPECT);
        let shown = |t: &str| run(t, &c).unwrap();
        assert_eq!(shown("{{printf \"%6v\" .State}}"), "&{running   true  false  false  false  false   4242      0                       <nil>}");
        assert_eq!(shown("{{printf \"%6v\" .HostConfig.RestartPolicy}}"), "{on-failure      3}");
        assert_eq!(shown("{{printf \"%6#v\" .HostConfig.RestartPolicy}}"), "{%!#(container.RestartPolicyMode=on-failure) %!#(int=     3)}v");
        assert_eq!(shown("{{printf \"%6v\" .Config.Env}}"), "[   A=1    B=2]");
        assert_eq!(shown("{{printf \"%6v\" .Config.Labels}}"), "map[     a:     1      b:     2]");
        assert_eq!(shown("{{printf \"%6q\" .Config.Cmd}}"), "[   \"n\"    \"g\"]");
        assert_eq!(shown("{{printf \"%-6v\" .HostConfig.RestartPolicy}}"), "{on-failure 3     }");
        assert_eq!(shown("{{printf \"%05d\" .State.Pid}}"), "04242");
    }

    /// A `*time.Location` prints its own fields under a verb that calls no
    /// `String` method: Go 1.27's `time.Location` as `%d` reads it, for the
    /// UTC and the fixed zone a parsed offset makes, as the pinned Docker
    /// CLI 29.10.0 answers `cases.txt` `c13-printf-location-utc`.
    #[test]
    fn a_location_prints_its_fields_under_a_bad_verb() {
        let location = |created: &[u8]| {
            let raw = super::super::value::parse_json(created).unwrap();
            super::super::gotype::typed(Some(&raw), super::super::gotypes::NETWORK_INSPECT)
        };
        let utc = location(br#"{"Name":"x","Created":"2026-03-01T10:20:30.5Z"}"#);
        assert_eq!(run("{{printf \"%v\" .Created.Location}}", &utc).unwrap(), "UTC");
        assert_eq!(run("{{printf \"%d\" .Created.Location}}", &utc).unwrap(), "&{%!d(string=UTC) [] [] %!d(string=) 0 0 0}");
        assert_eq!(run("{{printf \"%6d\" .Created.Location}}", &utc).unwrap(), "&{%!d(string=   UTC) [] [] %!d(string=      )      0      0      0}");
        // The fixed zone's cache holds its one zone, and the pointer Go
        // prints as a number is the address this client prints as one.
        let fixed = location(br#"{"Name":"x","Created":"2026-03-01T10:20:30.5+05:30"}"#);
        assert_eq!(run("{{printf \"%d\" .Created.Location}}", &fixed).unwrap(), "&{%!d(string=) [{%!d(string=) 19800 %!d(bool=false)}] [{-9223372036854775808 0 %!d(bool=false) %!d(bool=false)}] %!d(string=) -9223372036854775808 9223372036854775807 824633786368}");
    }

    #[test]
    fn errors_name_template_line_and_node() {
        assert_eq!(Template::parse("version", "{{.Client.Version}").err().unwrap(), "template: version:1: bad character U+007D '}'");
        assert_eq!(Template::parse("", "{{if .A}}x").err().unwrap(), "template: :1: unexpected EOF");
        assert_eq!(Template::parse("", "{{nope .A}}").err().unwrap(), "template: :1: function \"nope\" not defined");
        let strict = Template::parse("", "x{{.State.Health.Status}}").unwrap();
        let e = strict.execute(&data(), Options { missing_key_error: true, funcs: Funcs::Docker }).unwrap_err();
        assert_eq!(e.message, "template: :1:9: executing \"\" at <.State.Health.Status>: map has no entry for key \"Health\"", "Go reports a chained field at its second segment");
        assert_eq!(e.partial, "x");
        let object = super::super::format::context("*formatter.ContainerContext", vec![("ID", Value::str("abc"))], Vec::new());
        assert_eq!(run("{{.Bogus}}", &object).unwrap_err(), "template: :1:2: executing \"\" at <.Bogus>: can't evaluate field Bogus in type *formatter.ContainerContext");
        assert_eq!(run("{{json .}}", &object).unwrap(), r#"{"ID":"abc"}"#);
    }
}
