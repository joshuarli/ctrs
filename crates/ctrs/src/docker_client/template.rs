//! Go's `text/template` for `--format`, with the Docker CLI's functions
//! (`templates/templates.go`). Supported: text and trim markers, comments,
//! pipelines, fields and chains, variables (`:=`, `=`), parenthesized
//! pipelines, `if`/`else if`/`else`, `range` (lists, maps, integers, with
//! `break`/`continue`), `with`/`else with`, the built-in functions except
//! `call`, and Docker's `json`, `split`, `join`, `title`, `lower`, `upper`,
//! `pad` and `truncate`. Not supported, and refused when parsed: `define`,
//! `template`, `block` and `call`. `docs/client-compatibility.md` lists the
//! remaining expression-level differences.

use std::fmt::Write;
use std::rc::Rc;

use super::value::Missing;
use super::value::Value;

/// Which function set an execution uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Funcs {
    /// Docker's `basicFunctions`.
    Docker,
    /// Docker's `HeaderFunctions`: the table header pass, where most
    /// functions return their first argument.
    Header,
}

/// Execution options.
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// `missingkey=error`: a missing map key fails instead of printing
    /// `<no value>`.
    pub missing_key_error: bool,
    pub funcs: Funcs,
}

impl Default for Options {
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

#[derive(Clone, Debug)]
enum Tok {
    Text(String),
    Left,
    Right,
    Field(Vec<String>),
    Dot,
    Var(String),
    Ident(String),
    Str(String),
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
                    items.push(Item { tok: Tok::Str(out), pos: start });
                }
                '`' => {
                    i += 1;
                    let Some(end) = text[i..].find('`') else { return Err((start, "unterminated raw quoted string".to_owned())) };
                    items.push(Item { tok: Tok::Str(text[i..i + end].replace('\r', "")), pos: start });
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
                        items.push(Item { tok: Tok::Field(names), pos: second });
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
    kind: ArgKind,
}

#[derive(Clone, Debug)]
enum ArgKind {
    Field(Vec<String>),
    Dot,
    Var(String, Vec<String>),
    Ident(String, Vec<String>),
    Str(String),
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
            ArgKind::Str(s) => format!("{s:?}"),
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
        let kind = match item.tok {
            Tok::Field(names) => ArgKind::Field(names),
            Tok::Dot => ArgKind::Dot,
            Tok::Var(v) => {
                let fields = self.chain();
                ArgKind::Var(v, fields)
            }
            Tok::Ident(name) => {
                if !FUNCTIONS.contains(&name.as_str()) {
                    return Err(self.error(item.pos, &format!("function {name:?} not defined")));
                }
                if name == "call" {
                    return Err(format!("template: {}:{}: ctrs client does not support the call function", self.name, self.line(item.pos)));
                }
                let fields = self.chain();
                ArgKind::Ident(name, fields)
            }
            Tok::Str(s) => ArgKind::Str(s),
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
                let fields = self.chain();
                ArgKind::Pipe(pipe, fields)
            }
            other => return Err(self.error(item.pos, &format!("unexpected {} in operand", describe(&other)))),
        };
        Ok(Arg { pos: item.pos, kind })
    }

    fn chain(&mut self) -> Vec<String> {
        let mut fields = Vec::new();
        while let Tok::Field(names) = self.peek().tok.clone() {
            self.next();
            fields.extend(names);
        }
        fields
    }
}

fn describe(tok: &Tok) -> String {
    match tok {
        Tok::Text(t) => format!("{t:?}"),
        Tok::Left => "\"{{\"".to_owned(),
        Tok::Right => "\"}}\"".to_owned(),
        Tok::Field(names) => format!("<{}>", names.iter().map(|n| format!(".{n}")).collect::<String>()),
        Tok::Dot => "<.>".to_owned(),
        Tok::Var(v) => format!("<{v}>"),
        Tok::Ident(i) => format!("<{i}>"),
        Tok::Str(s) => format!("{s:?}"),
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
        let items = lex(text).map_err(|(pos, message)| format!("template: {name}:{}: {message}", 1 + text[..pos.min(text.len())].matches('\n').count()))?;
        let mut state = ParseState { name, text, items, at: 0, range_depth: 0 };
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
        let mut exec = Exec { tmpl: self, options, out: String::new(), vars: vec![("$".to_owned(), data.clone())], watch, seen: false };
        let result = match exec.walk(data, &self.root) {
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

struct Exec<'t> {
    tmpl: &'t Template,
    options: Options,
    out: String,
    vars: Vec<(String, Value)>,
    /// The object type and field [`Template::reads_field`] watches for.
    watch: Option<(&'t str, &'t str)>,
    seen: bool,
}

impl Exec<'_> {
    fn fail(&self, pos: usize, node: &str, message: &str) -> Flow {
        let text = &self.tmpl.text[..pos.min(self.tmpl.text.len())];
        let line = 1 + text.matches('\n').count();
        let col = match text.rfind('\n') {
            Some(nl) => pos - nl - 1,
            None => pos,
        };
        Flow::Error(format!("template: {name}:{line}:{col}: executing \"{name}\" at <{node}>: {message}", name = self.tmpl.name))
    }

    fn walk(&mut self, dot: &Value, nodes: &[Node]) -> Result<(), Flow> {
        for node in nodes {
            match node {
                Node::Text(t) => self.out.push_str(t),
                Node::Action(pipe) => {
                    let v = self.pipeline(dot, pipe)?;
                    if pipe.decl.is_empty() {
                        self.out.push_str(&v.template_print());
                    }
                }
                Node::If { branches, otherwise } => {
                    let mark = self.vars.len();
                    let mut done = false;
                    for (pipe, body) in branches {
                        let v = self.pipeline(dot, pipe)?;
                        if v.truthy() {
                            self.walk(dot, body)?;
                            done = true;
                            break;
                        }
                    }
                    if !done {
                        self.walk(dot, otherwise)?;
                    }
                    self.vars.truncate(mark);
                }
                Node::With { branches, otherwise } => {
                    let mark = self.vars.len();
                    let mut done = false;
                    for (pipe, body) in branches {
                        let v = self.pipeline(dot, pipe)?;
                        if v.truthy() {
                            self.walk(&v, body)?;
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

    fn range(&mut self, dot: &Value, pipe: &Pipe, body: &[Node], otherwise: &[Node]) -> Result<(), Flow> {
        let mark = self.vars.len();
        let mut plain = pipe.clone();
        let decl = std::mem::take(&mut plain.decl);
        let v = self.pipeline(dot, &plain)?;
        let items: Vec<(Value, Value)> = match &v {
            Value::List(list) => list.iter().enumerate().map(|(i, e)| (Value::Int(i as i64), e.clone())).collect(),
            Value::Map(entries) => {
                let mut sorted: Vec<&(String, Value)> = entries.iter().collect();
                sorted.sort_by(|a, b| a.0.cmp(&b.0));
                sorted.into_iter().map(|(k, e)| (Value::str(k.clone()), e.clone())).collect()
            }
            Value::Int(n) => (0..*n.max(&0)).map(|i| (Value::Int(i), Value::Int(i))).collect(),
            Value::Go(g) if let super::gotype::Go::Keyed(_, entries) = &**g => entries.iter().map(|(k, e)| (Value::str(k.clone()), e.clone())).collect(),
            Value::Nil | Value::Unset | Value::NilSlice | Value::NilMap => Vec::new(),
            other => return Err(self.fail(pipe.pos, &plain.text(), &format!("range can't iterate over {}", other.sprint()))),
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

    fn pipeline(&mut self, dot: &Value, pipe: &Pipe) -> Result<Value, Flow> {
        let mut value: Option<Value> = None;
        for cmd in &pipe.cmds {
            value = Some(self.command(dot, cmd, value)?);
        }
        let value = value.unwrap_or(Value::Unset);
        if pipe.assign {
            for name in &pipe.decl {
                let Some(slot) = self.vars.iter_mut().rev().find(|(n, _)| n == name) else {
                    return Err(self.fail(pipe.pos, &pipe.text(), &format!("undefined variable: {name}")));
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

    fn command(&mut self, dot: &Value, cmd: &Cmd, last: Option<Value>) -> Result<Value, Flow> {
        let first = &cmd.args[0];
        let rest = &cmd.args[1..];
        match &first.kind {
            ArgKind::Field(names) => self.field_chain(dot, dot.clone(), names, first, rest, last),
            ArgKind::Var(name, names) => {
                let v = self.variable(name, first)?;
                if names.is_empty() {
                    if !rest.is_empty() || last.is_some() {
                        return Err(self.fail(first.pos, &first.text(), &format!("can't give argument to non-function {}", first.text())));
                    }
                    return Ok(v);
                }
                self.field_chain(dot, v, names, first, rest, last)
            }
            ArgKind::Pipe(pipe, names) => {
                let v = self.pipeline(dot, pipe)?;
                if names.is_empty() {
                    if !rest.is_empty() || last.is_some() {
                        return Err(self.fail(first.pos, &first.text(), &format!("can't give argument to non-function {}", first.text())));
                    }
                    return Ok(v);
                }
                self.field_chain(dot, v, names, first, rest, last)
            }
            ArgKind::Ident(name, names) if names.is_empty() => {
                let at = Arg { pos: first.pos, kind: ArgKind::Ident(cmd.text(), Vec::new()) };
                self.function(dot, name, &at, rest, last)
            }
            ArgKind::Ident(name, names) => {
                let v = self.function(dot, name, first, &[], None)?;
                self.field_chain(dot, v, names, first, rest, last)
            }
            ArgKind::Nil => Err(self.fail(first.pos, "nil", "nil is not a command")),
            _ => {
                if !rest.is_empty() || last.is_some() {
                    return Err(self.fail(first.pos, &first.text(), &format!("can't give argument to non-function {}", first.text())));
                }
                self.arg(dot, first)
            }
        }
    }

    fn variable(&self, name: &str, at: &Arg) -> Result<Value, Flow> {
        match self.vars.iter().rev().find(|(n, _)| n == name) {
            Some((_, v)) => Ok(v.clone()),
            None => Err(self.fail(at.pos, &at.text(), &format!("undefined variable: {name}"))),
        }
    }

    fn field_chain(&mut self, dot: &Value, mut receiver: Value, names: &[String], at: &Arg, args: &[Arg], last: Option<Value>) -> Result<Value, Flow> {
        let n = names.len();
        for (i, name) in names.iter().enumerate() {
            let final_field = i + 1 == n;
            let (call_args, call_last) = if final_field { (args, last.clone()) } else { (&[][..], None) };
            receiver = self.field(dot, &receiver, name, at, call_args, call_last)?;
        }
        Ok(receiver)
    }

    fn field(&mut self, dot: &Value, receiver: &Value, name: &str, at: &Arg, args: &[Arg], last: Option<Value>) -> Result<Value, Flow> {
        let has_args = !args.is_empty() || last.is_some();
        match receiver {
            Value::Object(o) => {
                if self.watch.is_some_and(|(t, f)| t == o.type_name && f == name) {
                    self.seen = true;
                }
                if let Some((_, method)) = o.methods.iter().find(|(n, _)| n == name) {
                    let method = Rc::clone(method);
                    let mut values = Vec::new();
                    for a in args {
                        values.push(self.arg(dot, a)?);
                    }
                    values.extend(last);
                    return method(&values).map_err(|e| self.fail(at.pos, &at.text(), &format!("error calling {name}: {e}")));
                }
                if let Some(v) = o.field(name) {
                    if has_args {
                        return Err(self.fail(at.pos, &at.text(), &format!("{name} has arguments but cannot be invoked as function")));
                    }
                    return Ok(v.clone());
                }
                match o.missing {
                    Missing::NoValue if !self.options.missing_key_error => Ok(Value::Unset),
                    Missing::NoValue => Err(self.fail(at.pos, &at.text(), &format!("map has no entry for key {name:?}"))),
                    Missing::Error => Err(self.fail(at.pos, &at.text(), &format!("can't evaluate field {name} in type {}", o.type_name))),
                }
            }
            Value::Map(entries) => {
                if has_args {
                    return Err(self.fail(at.pos, &at.text(), &format!("{name} is not a method but has arguments")));
                }
                match entries.iter().find(|(k, _)| k == name) {
                    Some((_, v)) => Ok(v.clone()),
                    None if self.options.missing_key_error => Err(self.fail(at.pos, &at.text(), &format!("map has no entry for key {name:?}"))),
                    None => Ok(Value::Unset),
                }
            }
            Value::Unset => {
                if self.options.missing_key_error {
                    return Err(self.fail(at.pos, &at.text(), &format!("nil data; no entry for key {name:?}")));
                }
                Ok(Value::Unset)
            }
            Value::Nil => Err(self.fail(at.pos, &at.text(), &format!("nil pointer evaluating interface {{}}.{name}"))),
            Value::Go(g) => match g.target() {
                Some(target) => {
                    let target = target.clone();
                    self.field(dot, &target, name, at, args, last).map_err(|e| match e {
                        Flow::Error(message) => Flow::Error(message.replace(&format!("in type {}", target.type_name()), &format!("in type {}", g.type_name()))),
                        other => other,
                    })
                }
                None if g.points_to_field(name) => Err(self.fail(at.pos, &at.text(), &format!("nil pointer evaluating {}.{name}", g.type_name()))),
                None => Err(self.fail(at.pos, &at.text(), &format!("can't evaluate field {name} in type {}", g.type_name()))),
            },
            other => Err(self.fail(at.pos, &at.text(), &format!("can't evaluate field {name} in type {}", other.type_name()))),
        }
    }

    fn arg(&mut self, dot: &Value, a: &Arg) -> Result<Value, Flow> {
        match &a.kind {
            ArgKind::Field(names) => self.field_chain(dot, dot.clone(), names, a, &[], None),
            ArgKind::Dot => Ok(dot.clone()),
            ArgKind::Var(name, names) => {
                let v = self.variable(name, a)?;
                if names.is_empty() { Ok(v) } else { self.field_chain(dot, v, names, a, &[], None) }
            }
            ArgKind::Pipe(pipe, names) => {
                let v = self.pipeline(dot, pipe)?;
                if names.is_empty() { Ok(v) } else { self.field_chain(dot, v, names, a, &[], None) }
            }
            ArgKind::Ident(name, names) => {
                let v = self.function(dot, name, a, &[], None)?;
                if names.is_empty() { Ok(v) } else { self.field_chain(dot, v, names, a, &[], None) }
            }
            ArgKind::Str(s) => Ok(Value::str(s.clone())),
            ArgKind::Number(n) => Ok(parse_number(n).unwrap_or(Value::Int(0))),
            ArgKind::Char(c) => Ok(Value::Int(i64::from(u32::from(*c)))),
            ArgKind::Bool(b) => Ok(Value::Bool(*b)),
            ArgKind::Nil => Ok(Value::Nil),
        }
    }

    fn function(&mut self, dot: &Value, name: &str, at: &Arg, args: &[Arg], last: Option<Value>) -> Result<Value, Flow> {
        if name == "and" || name == "or" {
            let total = args.len() + usize::from(last.is_some());
            if total == 0 {
                return Err(self.fail(at.pos, &at.text(), &format!("wrong number of args for {name}: want at least 1 got 0")));
            }
            let mut v = Value::Unset;
            for a in args {
                v = self.arg(dot, a)?;
                if v.truthy() == (name == "or") {
                    return Ok(v);
                }
            }
            if let Some(l) = last {
                v = l;
            }
            return Ok(v);
        }
        let mut values = Vec::new();
        for a in args {
            values.push(self.arg(dot, a)?);
        }
        values.extend(last);
        if name == "json" && let Some((watched, _)) = self.watch && values.iter().any(|v| matches!(v, Value::Object(o) if o.type_name == watched)) {
            self.seen = true;
        }
        call(name, &values, self.options.funcs).map_err(|e| {
            let message = if e.starts_with("wrong number of args") || e.starts_with("wrong type for value") { e } else { format!("error calling {name}: {e}") };
            self.fail(at.pos, &at.text(), &message)
        })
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
        Value::Int(i) => Ok(*i),
        other => Err(format!("wrong type for value; expected int; got {}", other.type_name())),
    }
}

fn call(name: &str, values: &[Value], funcs: Funcs) -> Result<Value, String> {
    if funcs == Funcs::Header && matches!(name, "json" | "split" | "join" | "title" | "lower" | "upper" | "truncate") {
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
            match &values[0] {
                Value::Str(s) | Value::Number(s) => Ok(Value::Int(s.len() as i64)),
                Value::List(l) => Ok(Value::Int(l.len() as i64)),
                Value::NilSlice | Value::NilMap => Ok(Value::Int(0)),
                Value::Map(m) => Ok(Value::Int(m.len() as i64)),
                Value::Go(g) if let super::gotype::Go::Keyed(_, m) = &**g => Ok(Value::Int(m.len() as i64)),
                other => Err(format!("len of type {}", other.type_name())),
            }
        }
        "index" => {
            let Some((first, keys)) = values.split_first() else { return Err("wrong number of args for index: want at least 1 got 0".to_owned()) };
            let mut v = first.clone();
            for key in keys {
                v = match (&v, key) {
                    (Value::List(l), k) => {
                        let i = k.as_i64().ok_or_else(|| format!("cannot index slice/array with type {}", k.type_name()))?;
                        l.get(usize::try_from(i).map_err(|_| format!("index out of range: {i}"))?).cloned().ok_or_else(|| format!("index out of range: {i}"))?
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
            Ok(Value::Str(sprintf(&string_arg(format)?, rest)))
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

/// Go's `fmt.Sprintf` for the verbs templates use: `%v %s %d %q %x %X %t
/// %f %e %g %c %%`, with flags, width and precision.
fn sprintf(format: &str, args: &[Value]) -> String {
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
        while let Some(&d) = chars.peek().filter(|d| d.is_ascii_digit()) {
            width.push(d);
            chars.next();
        }
        let mut precision: Option<usize> = None;
        if chars.peek() == Some(&'.') {
            chars.next();
            let mut p = String::new();
            while let Some(&d) = chars.peek().filter(|d| d.is_ascii_digit()) {
                p.push(d);
                chars.next();
            }
            precision = Some(p.parse().unwrap_or(0));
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
        next += 1;
        let body = format_verb(verb, arg, &flags, precision);
        let width: usize = width.parse().unwrap_or(0);
        let len = body.chars().count();
        if len >= width {
            out.push_str(&body);
        } else if flags.contains('-') {
            out.push_str(&body);
            out.push_str(&" ".repeat(width - len));
        } else if flags.contains('0') && matches!(verb, 'd' | 'f' | 'e' | 'g' | 'x' | 'X') {
            let (sign, digits) = if body.starts_with(['-', '+']) { body.split_at(1) } else { ("", body.as_str()) };
            let _ = write!(out, "{sign}{}{digits}", "0".repeat(width - len));
        } else {
            out.push_str(&" ".repeat(width - len));
            out.push_str(&body);
        }
    }
    if next < args.len() {
        out.push_str("%!(EXTRA ");
        let extra: Vec<String> = args[next..].iter().map(|a| format!("{}={}", a.type_name(), a.sprint())).collect();
        out.push_str(&extra.join(", "));
        out.push(')');
    }
    out
}

fn format_verb(verb: char, arg: &Value, flags: &str, precision: Option<usize>) -> String {
    let typed = match arg {
        Value::Number(n) => n.parse::<i64>().map(Value::Int).or_else(|_| n.parse::<f64>().map(Value::Float)).unwrap_or_else(|_| arg.clone()),
        other => other.clone(),
    };
    let arg = &typed;
    let bad = || format!("%!{verb}({}={})", arg.type_name(), arg.sprint());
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
        'q' => match arg {
            Value::Str(s) => go_quote(s),
            Value::Int(i) => char::from_u32(*i as u32).map_or_else(bad, |c| format!("'{c}'")),
            _ => bad(),
        },
        'x' | 'X' => {
            let text = match arg {
                Value::Int(i) => format!("{i:x}"),
                Value::Str(s) => s.bytes().map(|b| format!("{b:02x}")).collect(),
                _ => return bad(),
            };
            if verb == 'X' { text.to_uppercase() } else { text }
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
        'e' => number(arg).map_or_else(bad, |f| {
            let text = format!("{f:.*e}", precision.unwrap_or(6));
            let (m, e) = text.split_once('e').unwrap_or((&text, "0"));
            let e: i32 = e.parse().unwrap_or(0);
            format!("{m}e{}{:02}", if e < 0 { '-' } else { '+' }, e.abs())
        }),
        'g' => number(arg).map_or_else(bad, |f| match precision {
            Some(p) => super::value::format_g_precision(f, p),
            None => super::value::format_float_g(f),
        }),
        _ => bad(),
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
    match v {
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
        assert_eq!(run("{{.Labels}} {{.Ports}} {{.Missing}}", &d).unwrap(), "map[a:1 b:2] <nil> <no value>");
        assert_eq!(run("{{printf \"%-6s|%3d|%q\" .State.Status 7 \"x\"}}", &d).unwrap(), "running|  7|\"x\"");
        assert_eq!(run("{{$x := 1}}{{$x = 2}}{{$x}} {{pad \"a\" 1 2}}. {{truncate \"abcdef\" 3}} {{title \"hello world\"}}", &d).unwrap(), "2  a  . abc Hello World");
        assert_eq!(run("  {{- .Name -}}  \n", &d).unwrap(), "/web");
        assert_eq!(run("{{/* note */}}{{eq .State.Pid 0}}", &d).unwrap(), "true");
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
