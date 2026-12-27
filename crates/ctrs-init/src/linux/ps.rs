//! procps-ng 4.0.5's `ps` over this host's /proc, and what dockerd makes of
//! it for `docker top` ([`docker_top`]): dockerd runs the engine host's `ps`
//! with the request's `ps_args` split on spaces and `-q` with the
//! container's PIDs, again without `-q` when that fails, and keeps the rows
//! whose PID is one of the container's. Options and format specifiers that
//! procps has and this does not are refused by name.

use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};

/// Why `ps` printed no table.
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    /// The first line of what it wrote to stderr before exiting 1.
    Said(String),
    /// It listed no process, which it exits 1 for without a word.
    NothingListed,
}

impl Failure {
    fn moby(self) -> String {
        match self {
            Failure::Said(line) if !line.is_empty() => format!("ps: {line}"),
            _ => "ps: exit status 1".to_owned(),
        }
    }
}

/// `docker top` for the container whose processes are `pids`: the titles,
/// then one row per process moby keeps, each as tab-joined fields, or the
/// error moby answers with.
pub fn docker_top(pids: &[i32], ps_args: &[&str]) -> Result<Vec<String>, String> {
    let quick = format!("-q{}", pids.iter().map(i32::to_string).collect::<Vec<_>>().join(","));
    let mut with_quick = ps_args.to_vec();
    with_quick.push(&quick);
    let output = match run(&with_quick) {
        Ok(text) => text,
        Err(_) => run(ps_args).map_err(Failure::moby)?,
    };
    moby_rows(&output, pids)
}

/// The answer to a `TopQuery` for the container `id`, whose cgroup it has if
/// it runs.
pub fn answer(out: &mut Vec<u8>, id: &str, cgroup: Option<&std::path::Path>, ps_args: Option<ctrs_proto::StrList<'_>>) {
    let Some(cgroup) = cgroup else { return ctrs_proto::Msg::Error(&format!("container {id} is not running")).encode(out) };
    let args: Vec<&str> = ps_args.map_or_else(|| vec!["-ef"], |a| a.iter().collect());
    match docker_top(&super::cgroup::processes(cgroup), &args) {
        Ok(lines) => ctrs_proto::encode_top(out, &lines[usize::from(ps_args.is_none())..]),
        Err(e) => ctrs_proto::Msg::Error(&e).encode(out),
    }
}

/// moby's `parsePSOutput`: the first line's fields are the titles, a row is
/// kept when its PID is the container's, a thread row (`-` for its PID)
/// when the row before it was kept, and fields past the titles join the
/// last one.
fn moby_rows(output: &str, pids: &[i32]) -> Result<Vec<String>, String> {
    let ascii_fields = |line: &str| line.split(['\t', '\n', '\x0b', '\x0c', '\r', ' ']).filter(|f| !f.is_empty()).map(str::to_owned).collect::<Vec<_>>();
    let mut lines = output.split('\n');
    let titles = ascii_fields(lines.next().unwrap_or_default());
    let pid_index = titles.iter().position(|t| t == "PID").ok_or("Couldn't find PID field in ps output")?;
    let mut rows = vec![titles.join("\t")];
    let mut kept = false;
    for line in lines.filter(|l| !l.is_empty()) {
        let fields = ascii_fields(line);
        if fields.len() <= pid_index || fields.len() + 1 < titles.len() {
            return Err(format!("ps printed a row with fewer fields than titles: {line}"));
        }
        let keep = if fields[pid_index] == "-" {
            kept
        } else {
            let pid = go_atoi(&fields[pid_index]).map_err(|e| format!("Unexpected pid '{}': {e}", fields[pid_index]))?;
            kept = pids.iter().any(|p| i64::from(*p) == pid);
            kept
        };
        if keep {
            let last = titles.len() - 1;
            let mut row = fields[..last].to_vec();
            row.push(fields[last..].join(" "));
            rows.push(row.join("\t"));
        }
    }
    Ok(rows)
}

fn go_atoi(s: &str) -> Result<i64, String> {
    let digits = s.strip_prefix(['+', '-']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err(format!("strconv.Atoi: parsing {s:?}: invalid syntax"));
    }
    s.parse::<i64>().map_err(|_| format!("strconv.Atoi: parsing {s:?}: value out of range"))
}

/// What `ps ARGV` prints on stdout, or why it exits 1.
pub fn run(argv: &[&str]) -> Result<String, Failure> {
    let opts = match Opts::parse(argv, false) {
        Ok(opts) => opts,
        Err(first) => Opts::parse(argv, true).map_err(|_| Failure::Said(format!("error: {first}")))?,
    };
    if let Some(text) = &opts.only {
        return Ok(text.clone());
    }
    opts.check_quick()?;
    let ctx = Ctx::read(&opts);
    let tasks = snapshot(&opts);
    render(&opts, &ctx, tasks)
}

// ---------------------------------------------------------------- options

const SS_U_A: u32 = 1;
const SS_U_D: u32 = 2;
const SS_B_X: u32 = 4;
const SS_B_A: u32 = 8;
const SS_B_G: u32 = 16;

const FF_UF: u32 = 1;
const FF_UL: u32 = 2;
const FF_BJ: u32 = 4;
const FF_BL: u32 = 8;
const FF_BS: u32 = 16;
const FF_BU: u32 = 32;
const FF_BV: u32 = 64;
const FF_LX: u32 = 128;
const FF_LM: u32 = 256;

const FM_F: u32 = 1;
const FM_Y: u32 = 2;
const FM_C: u32 = 4;
const FM_J: u32 = 8;
const FM_M: u32 = 16;
const FM_P: u32 = 32;

const TF_U_L: u32 = 1;
const TF_U_T: u32 = 2;
const TF_U_M: u32 = 4;
const TF_B_H: u32 = 8;
const TF_B_M: u32 = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SelKind {
    Ruid,
    Euid,
    Rgid,
    Egid,
    Pgrp,
    Pid,
    PidQuick,
    PidTryQuick,
    Ppid,
    Tty,
    Sess,
    Comm,
}

#[derive(Debug, Clone)]
struct Selection {
    kind: SelKind,
    ids: Vec<u64>,
    names: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Forest {
    Bsd,
    Unix,
    Gnu,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Heading {
    None,
    Every,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deferred {
    BsdFormat,
    GnuFormat,
    UnixFormat,
    UnixWrapped,
    BsdWrappedOrSort,
    Sort,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Threads {
    Processes,
    Tasks,
    Both,
}

#[derive(Debug, Clone, Copy)]
struct SortKey {
    field: Field,
    descending: bool,
}

#[derive(Debug, Default)]
struct Opts {
    all: bool,
    simple: u32,
    lists: Vec<Selection>,
    negate: bool,
    running_only: bool,
    format_flags: u32,
    modifiers: u32,
    unix_f: bool,
    bsd_c: bool,
    bsd_e: bool,
    forest: Option<Forest>,
    heading: Option<Heading>,
    numeric: bool,
    cumulative: bool,
    thread_flags: u32,
    deferred: Vec<(Deferred, String)>,
    prefer_bsd: bool,
    old_m: bool,
    have_gnu_sort: bool,
    cols: Option<usize>,
    rows: Option<usize>,
    only: Option<String>,
    columns: Vec<Column>,
    sort: Vec<SortKey>,
    select_bits: u32,
    threads: Option<Threads>,
}

struct Args<'a> {
    argv: &'a [&'a str],
    at: usize,
}

impl<'a> Args<'a> {
    /// procps's `get_opt_arg`: the rest of this argument, else the next
    /// argument when there is one and it is not empty.
    fn opt_arg(&mut self, rest: &'a str) -> Option<&'a str> {
        if !rest.is_empty() {
            return Some(rest);
        }
        let next = self.argv.get(self.at + 1).filter(|a| !a.is_empty())?;
        self.at += 1;
        Some(next)
    }
}

impl Opts {
    fn parse(argv: &[&str], force_bsd: bool) -> Result<Opts, String> {
        let mut o = Opts { prefer_bsd: force_bsd, old_m: force_bsd, ..Opts::default() };
        let mut args = Args { argv, at: 0 };
        while args.at < argv.len() {
            let arg = argv[args.at];
            match arg_type(arg) {
                ArgType::Gnu => o.gnu(&mut args, &arg[2..])?,
                ArgType::Sysv if !force_bsd => o.sysv(&mut args, &arg[1..])?,
                ArgType::Sysv => {
                    o.prefer_bsd = true;
                    o.bsd(&mut args, &arg[1..])?;
                }
                ArgType::Bsd if force_bsd => return Err("way bad".into()),
                ArgType::Bsd => {
                    o.prefer_bsd = true;
                    o.bsd(&mut args, arg)?;
                }
                ArgType::Pid => {
                    o.prefer_bsd = true;
                    o.trailing_pids(&argv[args.at..])?;
                    args.at = argv.len();
                }
                ArgType::Garbage => return Err("garbage option".into()),
            }
            if o.only.is_some() {
                return Ok(o);
            }
            args.at += 1;
        }
        o.check_threads()?;
        o.build_formats()?;
        o.setup_select_bits()?;
        Ok(o)
    }

    fn exclusive(&mut self, argv: &[&str], name: &str, text: String) -> Result<(), String> {
        if argv != [name] {
            return Err(format!("the option is exclusive: {name}"));
        }
        self.only = Some(text);
        Ok(())
    }

    fn list(&mut self, kind: SelKind, arg: &str, item: fn(&str, bool) -> Result<Item, String>) -> Result<(), String> {
        let items = parse_list(arg, self.negate, item)?;
        let mut s = Selection { kind, ids: Vec::new(), names: Vec::new() };
        for i in items {
            match i {
                Item::Id(n) => s.ids.push(n),
                Item::Name(n) => s.names.push(n),
            }
        }
        self.lists.push(s);
        Ok(())
    }

    fn sysv<'a>(&mut self, args: &mut Args<'a>, flags: &'a str) -> Result<(), String> {
        for (i, c) in flags.char_indices() {
            let rest = &flags[i + c.len_utf8()..];
            match c {
                'A' | 'e' => self.all = true,
                'C' => {
                    let arg = args.opt_arg(rest).ok_or("list of command names must follow -C")?;
                    return self.list(SelKind::Comm, arg, item_cmd);
                }
                'F' => {
                    self.modifiers |= FM_F;
                    self.format_flags |= FF_UF;
                    self.unix_f = true;
                }
                'G' => {
                    let arg = args.opt_arg(rest).ok_or("list of real groups must follow -G")?;
                    return self.list(SelKind::Rgid, arg, item_gid);
                }
                'H' => self.forest = Some(Forest::Unix),
                'L' => self.thread_flags |= TF_U_L,
                'M' | 'Z' => self.modifiers |= FM_M,
                'N' => self.negate = true,
                'O' => {
                    let arg = args.opt_arg(rest).ok_or("format or sort specification must follow -O")?;
                    self.deferred.push((Deferred::UnixWrapped, arg.to_owned()));
                    return Ok(());
                }
                'P' => self.modifiers |= FM_P,
                'T' => self.thread_flags |= TF_U_T,
                'U' => {
                    let arg = args.opt_arg(rest).ok_or("list of real users must follow -U")?;
                    return self.list(SelKind::Ruid, arg, item_uid);
                }
                'V' => return self.exclusive(args.argv, "-V", VERSION.into()),
                'a' => self.simple |= SS_U_A,
                'c' => self.modifiers |= FM_C,
                'd' => self.simple |= SS_U_D,
                'f' => {
                    self.format_flags |= FF_UF;
                    self.unix_f = true;
                }
                'g' => {
                    let arg = args.opt_arg(rest).ok_or("list of session leaders OR effective group names must follow -g")?;
                    if self.list(SelKind::Sess, arg, item_pid).is_ok() || self.list(SelKind::Egid, arg, item_gid).is_ok() {
                        return Ok(());
                    }
                    return Err("list of session leaders OR effective group IDs was invalid".into());
                }
                'j' => self.modifiers |= FM_J,
                'l' => self.format_flags |= FF_UL,
                'm' => self.thread_flags |= TF_U_M,
                'o' => {
                    let arg = args.opt_arg(rest).ok_or("format specification must follow -o")?;
                    self.deferred.push((Deferred::UnixFormat, arg.to_owned()));
                    return Ok(());
                }
                'p' => {
                    let arg = args.opt_arg(rest).ok_or("list of process IDs must follow -p")?;
                    return self.list(SelKind::PidTryQuick, arg, item_pid);
                }
                'q' => {
                    let arg = args.opt_arg(rest).ok_or("List of process IDs must follow -q.")?;
                    return self.list(SelKind::PidQuick, arg, item_pid);
                }
                's' => {
                    let arg = args.opt_arg(rest).ok_or("list of session IDs must follow -s")?;
                    return self.list(SelKind::Sess, arg, item_pid);
                }
                't' => {
                    let arg = args.opt_arg(rest).ok_or("list of terminals (pty, tty...) must follow -t")?;
                    return self.list(SelKind::Tty, arg, item_tty);
                }
                'u' => {
                    let arg = args.opt_arg(rest).ok_or("list of users must follow -u")?;
                    return self.list(SelKind::Euid, arg, item_uid);
                }
                'w' => {}
                'x' => return Err("must set personality to get -x option".into()),
                'y' => self.modifiers |= FM_Y,
                '-' => return Err("embedded '-' among SysV options makes no sense".into()),
                _ => return Err("unsupported SysV option".into()),
            }
        }
        Ok(())
    }

    fn bsd<'a>(&mut self, args: &mut Args<'a>, flags: &'a str) -> Result<(), String> {
        for (i, c) in flags.char_indices() {
            let rest = &flags[i + c.len_utf8()..];
            match c {
                '0'..='9' => return self.list(SelKind::Pid, &flags[i..], item_pid),
                'A' => return Err("option A is reserved".into()),
                'C' => return Err("option C is reserved".into()),
                'H' => self.thread_flags |= TF_B_H,
                'L' => return self.exclusive(args.argv, "L", specifier_list()),
                'M' => self.thread_flags |= TF_B_M,
                'O' => {
                    let arg = args.opt_arg(rest).ok_or("format or sort specification must follow O")?;
                    self.deferred.push((Deferred::BsdWrappedOrSort, arg.to_owned()));
                    return Ok(());
                }
                'S' => self.cumulative = true,
                'T' => self.lists.push(Selection { kind: SelKind::Tty, ids: vec![OUR_TTY], names: Vec::new() }),
                'U' => {
                    let arg = args.opt_arg(rest).ok_or("list of users must follow U")?;
                    return self.list(SelKind::Euid, arg, item_uid);
                }
                'V' => return self.exclusive(args.argv, "V", VERSION.into()),
                'W' => return Err("obsolete W option not supported (you have a /dev/drum?)".into()),
                'X' => self.format_flags |= FF_LX,
                'Z' => self.modifiers |= FM_M,
                'a' => self.simple |= SS_B_A,
                'c' => self.bsd_c = true,
                'e' => self.bsd_e = true,
                'f' => self.forest = Some(Forest::Bsd),
                'g' => self.simple |= SS_B_G,
                'h' => {
                    if self.heading.is_some() {
                        return Err("only one heading option may be specified".into());
                    }
                    self.heading = Some(Heading::None);
                }
                'j' => self.format_flags |= FF_BJ,
                'k' => {
                    let arg = args.opt_arg(rest).ok_or("long sort specification must follow 'k'")?;
                    self.deferred.push((Deferred::Sort, arg.to_owned()));
                    return Ok(());
                }
                'l' => self.format_flags |= FF_BL,
                'm' if self.old_m => self.format_flags |= FF_LM,
                'm' => self.thread_flags |= TF_B_M,
                'n' => self.numeric = true,
                'o' => {
                    let arg = args.opt_arg(rest).ok_or("format specification must follow o")?;
                    self.deferred.push((Deferred::BsdFormat, arg.to_owned()));
                    return Ok(());
                }
                'p' => {
                    let arg = args.opt_arg(rest).ok_or("list of process IDs must follow p")?;
                    return self.list(SelKind::PidTryQuick, arg, item_pid);
                }
                'q' => {
                    let arg = args.opt_arg(rest).ok_or("List of process IDs must follow q.")?;
                    return self.list(SelKind::PidQuick, arg, item_pid);
                }
                'r' => self.running_only = true,
                's' => self.format_flags |= FF_BS,
                't' => match args.opt_arg(rest) {
                    None => {
                        self.lists.push(Selection { kind: SelKind::Tty, ids: vec![OUR_TTY], names: Vec::new() });
                        return Ok(());
                    }
                    Some(arg) => return self.list(SelKind::Tty, arg, item_tty),
                },
                'u' => self.format_flags |= FF_BU,
                'v' => self.format_flags |= FF_BV,
                'w' => {}
                'x' => self.simple |= SS_B_X,
                '-' => return Err("embedded '-' among BSD options makes no sense".into()),
                _ => return Err("unsupported option (BSD syntax)".into()),
            }
        }
        Ok(())
    }

    fn gnu(&mut self, args: &mut Args<'_>, s: &str) -> Result<(), String> {
        let name_len = s.find([':', '=']).unwrap_or(s.len());
        if name_len > 15 {
            return Err("unknown gnu long option".into());
        }
        let (name, after) = s.split_at(name_len);
        let mut grab = || -> Option<String> {
            match after.chars().next() {
                Some('=' | ':') => Some(after[1..].to_owned()).filter(|a| !a.is_empty()),
                Some(_) => None,
                None => {
                    let next = args.argv.get(args.at + 1).filter(|a| !a.is_empty())?;
                    args.at += 1;
                    Some((*next).to_owned())
                }
            }
        };
        let no_arg = |what: &str| if after.is_empty() { Ok(()) } else { Err(format!("option --{what} does not take an argument")) };
        match name {
            "Group" => {
                let arg = grab().ok_or("list of real groups must follow --Group")?;
                self.list(SelKind::Rgid, &arg, item_gid)
            }
            "User" => {
                let arg = grab().ok_or("list of real users must follow --User")?;
                self.list(SelKind::Ruid, &arg, item_uid)
            }
            "cols" | "columns" | "width" => {
                let n = grab().and_then(|a| c_strtol(&a)).filter(|t| *t > 0 && *t < 2_000_000_000);
                self.cols = Some(n.ok_or("number of columns must follow --cols, --width, or --columns")? as usize);
                Ok(())
            }
            "context" => Err("format specifier \"context\" (--context) is not supported by ctrs".into()),
            "cumulative" => {
                no_arg("cumulative")?;
                self.cumulative = true;
                Ok(())
            }
            "date-format" => Err("--date-format is not supported by ctrs".into()),
            "deselect" => {
                no_arg("deselect")?;
                self.negate = true;
                Ok(())
            }
            "forest" => {
                no_arg("forest")?;
                self.forest = Some(Forest::Gnu);
                Ok(())
            }
            "format" => {
                let arg = grab().ok_or("format specification must follow --format")?;
                self.deferred.push((Deferred::GnuFormat, arg));
                Ok(())
            }
            "group" => {
                let arg = grab().ok_or("list of effective groups must follow --group")?;
                self.list(SelKind::Egid, &arg, item_gid)
            }
            "header" | "headers" | "heading" | "headings" => {
                no_arg("heading")?;
                if self.heading.is_some() {
                    return Err("only one heading option may be specified".into());
                }
                self.heading = Some(Heading::Every);
                Ok(())
            }
            "no-header" | "no-headers" | "no-heading" | "no-headings" | "noheader" | "noheaders" | "noheading" | "noheadings" => {
                no_arg("no-heading")?;
                if self.heading.is_some() {
                    return Err("only one heading option may be specified".into());
                }
                self.heading = Some(Heading::None);
                Ok(())
            }
            "help" => {
                self.only = Some(HELP.into());
                Ok(())
            }
            "info" => self.exclusive(args.argv, "--info", "ps --info: ctrs prints no debugging information\n".into()),
            "pid" => {
                let arg = grab().ok_or("list of process IDs must follow --pid")?;
                self.list(SelKind::PidTryQuick, &arg, item_pid)
            }
            "quick-pid" => {
                let arg = grab().ok_or("List of process IDs must follow --quick-pid.")?;
                self.list(SelKind::PidQuick, &arg, item_pid)
            }
            "ppid" => {
                let arg = grab().ok_or("list of process IDs must follow --ppid")?;
                self.list(SelKind::Ppid, &arg, item_pid)
            }
            "rows" | "lines" => {
                let n = grab().and_then(|a| c_strtol(&a)).filter(|t| *t > 0 && *t < 2_000_000_000);
                self.rows = Some(n.ok_or("number of rows must follow --rows or --lines")? as usize);
                Ok(())
            }
            "sid" => {
                let arg = grab().ok_or("some sid thing(s) must follow --sid")?;
                self.list(SelKind::Sess, &arg, item_pid)
            }
            "signames" => Err("--signames is not supported by ctrs".into()),
            "sort" => {
                let arg = grab().ok_or("long sort specification must follow --sort")?;
                self.have_gnu_sort = true;
                self.deferred.push((Deferred::Sort, arg));
                Ok(())
            }
            "tty" => {
                let arg = grab().ok_or("list of ttys must follow --tty")?;
                self.list(SelKind::Tty, &arg, item_tty)
            }
            "user" => {
                let arg = grab().ok_or("list of effective users must follow --user")?;
                self.list(SelKind::Euid, &arg, item_uid)
            }
            "version" => self.exclusive(args.argv, "--version", VERSION.into()),
            _ => Err("unknown gnu long option".into()),
        }
    }

    /// procps's `parse_trailing_pids`: every argument from here on is a
    /// PID, `-PGRP` or `+SESSION`.
    fn trailing_pids(&mut self, rest: &[&str]) -> Result<(), String> {
        let (mut pids, mut pgrps, mut sids) = (Vec::new(), Vec::new(), Vec::new());
        for data in rest {
            let (list, text) = match data.as_bytes().first() {
                Some(b'-') => (&mut pgrps, &data[1..]),
                Some(b'+') => (&mut sids, &data[1..]),
                _ => (&mut pids, *data),
            };
            match item_pid(text, self.negate)? {
                Item::Id(n) => list.push(n),
                Item::Name(_) => unreachable!("a PID item is a number"),
            }
        }
        for (kind, ids) in [(SelKind::Pid, pids), (SelKind::Pgrp, pgrps), (SelKind::Sess, sids)] {
            if !ids.is_empty() {
                self.lists.push(Selection { kind, ids, names: Vec::new() });
            }
        }
        Ok(())
    }

    fn check_threads(&mut self) -> Result<(), String> {
        let f = self.thread_flags;
        if f == 0 {
            self.threads = Some(Threads::Processes);
            return Ok(());
        }
        if self.forest.is_some() {
            return Err("thread display conflicts with forest display".into());
        }
        if f & TF_B_H != 0 && f & (TF_B_M | TF_U_M) != 0 {
            return Err("thread flags conflict; can't use H with m or -m".into());
        }
        if f & TF_B_M != 0 && f & TF_U_M != 0 {
            return Err("thread flags conflict; can't use both m and -m".into());
        }
        if f & TF_U_L != 0 && f & TF_U_T != 0 {
            return Err("thread flags conflict; can't use both -L and -T".into());
        }
        self.threads = Some(if f & (TF_B_M | TF_U_M) != 0 { Threads::Both } else { Threads::Tasks });
        Ok(())
    }

    fn must_use_threads(&self) -> bool {
        self.thread_flags & (TF_U_T | TF_U_L) != 0 && self.thread_flags & (TF_B_M | TF_U_M | TF_B_H) != 0
    }

    /// procps's `process_sf_options`: the columns and the sort.
    fn build_formats(&mut self) -> Result<(), String> {
        let mut parsed_format = false;
        let mut parsed_sort = false;
        let mut user: Vec<Column> = Vec::new();
        for (code, text) in self.deferred.clone() {
            match code {
                Deferred::BsdFormat | Deferred::GnuFormat | Deferred::UnixFormat => {
                    user.extend(format_parse(&text)?);
                    parsed_format = true;
                }
                Deferred::UnixWrapped => {
                    if parsed_format {
                        return Err("option -O can not follow other format options".into());
                    }
                    let mut cols = spec_columns("pid", None)?;
                    cols.extend(format_parse(&text)?);
                    cols.extend(spec_columns("END_SYS5", None)?);
                    user.extend(cols);
                    parsed_format = true;
                }
                Deferred::BsdWrappedOrSort => {
                    let as_sort = if self.have_gnu_sort || parsed_sort { Err("multiple sort options".to_owned()) } else { verify_short_sort(&text, self.forest.is_some()) };
                    if as_sort.is_ok() {
                        self.sort.extend(short_sort(&text)?);
                        parsed_sort = true;
                        continue;
                    }
                    if parsed_format {
                        return Err("option O is neither first format nor sort order".into());
                    }
                    let Ok(middle) = format_parse(&text) else { return Err(as_sort.unwrap_err()) };
                    let mut cols = spec_columns("pid", None)?;
                    cols.extend(middle);
                    cols.extend(spec_columns("END_BSD", None)?);
                    user.extend(cols);
                    parsed_format = true;
                }
                Deferred::Sort => {
                    if parsed_sort {
                        return Err("multiple sort options".into());
                    }
                    self.sort.extend(long_sort(&text)?);
                    parsed_sort = true;
                }
            }
        }
        if !user.is_empty() {
            if self.format_flags != 0 {
                return Err("conflicting format options".into());
            }
            if self.modifiers != 0 {
                return Err("can not use output modifiers with user-defined output".into());
            }
            if self.must_use_threads() {
                return Err("-L/-T with H/m/-m and -o/-O/o/O is nonsense".into());
            }
            self.columns = user;
            return Ok(());
        }
        let macro_name = match self.format_flags {
            0 | FF_UF | FF_UL => None,
            f if f == FF_UF | FF_UL => None,
            FF_BJ => Some("OL_j"),
            FF_BL => Some("OL_l"),
            FF_BS => Some("OL_s"),
            FF_BU => Some("OL_u"),
            FF_BV => Some("OL_v"),
            FF_LX => Some("OL_X"),
            FF_LM => Some("OL_m"),
            _ => return Err("conflicting format options".into()),
        };
        let Some(macro_name) = macro_name else {
            self.columns = self.sysv_columns()?;
            return Ok(());
        };
        let mut cols = spec_columns(macro_name, None)?;
        if self.modifiers & FM_J != 0 {
            let pgid = spec_columns("pgid", None)?;
            if !add_after(&mut cols, "PPID", pgid.clone()) && !add_after(&mut cols, "PID", pgid) {
                return Err("internal error: no PID or PPID for -j option".into());
            }
            if !add_after(&mut cols, "PGID", spec_columns("sid", None)?) {
                return Err("lost my PGID".into());
            }
        }
        if self.modifiers & FM_Y != 0 {
            delete(&mut cols, "F");
            if add_after(&mut cols, "ADDR", spec_columns("rss", None)?) {
                delete(&mut cols, "ADDR");
            }
        }
        if self.modifiers & FM_C != 0 {
            for name in ["%CPU", "CPU", "CP", "C", "NI"] {
                delete(&mut cols, name);
            }
            if !add_after(&mut cols, "PRI", spec_columns("class", None)?) {
                return Err("internal error: no PRI for -c option".into());
            }
            delete(&mut cols, "PRI");
            if !add_after(&mut cols, "CLS", spec_columns("pri", None)?) {
                return Err("lost my CLS".into());
            }
        }
        if self.thread_flags & TF_U_T != 0 && !add_after(&mut cols, "PID", spec_columns("spid", None)?) && self.must_use_threads() {
            return Err("-T with H/-m/m but no PID for SPID to follow".into());
        }
        if self.thread_flags & TF_U_L != 0 {
            let lwp = spec_columns("lwp", None)?;
            if !["SID", "SESS", "PGID", "PGRP", "PPID", "PID"].iter().any(|name| add_after(&mut cols, name, lwp.clone())) && self.must_use_threads() {
                return Err("-L with H/-m/m but no PID/PGID/SID/SESS for NLWP to follow".into());
            }
            add_after(&mut cols, "%CPU", spec_columns("nlwp", None)?);
        }
        if self.modifiers & FM_M != 0 {
            cols.splice(0..0, spec_columns("label", None)?);
        }
        self.columns = cols;
        Ok(())
    }

    /// procps's `generate_sysv_list`, which builds the columns of `-f`,
    /// `-l`, `-j`, `-c`, `-L` and the rest from the last one back.
    fn sysv_columns(&self) -> Result<Vec<Column>, String> {
        let (f, m, t) = (self.format_flags, self.modifiers, self.thread_flags);
        if m & FM_Y != 0 && f & FF_UL == 0 {
            return Err("modifier -y without format -l makes no sense".into());
        }
        let mut back: Vec<&str> = Vec::new();
        if self.prefer_bsd {
            back.push(if f != 0 { "cmd" } else { "args" });
            back.push("bsdtime");
            if f & FF_UL == 0 {
                back.push("stat");
            }
        } else {
            back.push(if f & FF_UF != 0 { "cmd" } else { "ucmd" });
            back.push("time");
        }
        back.push("tname");
        if f & FF_UF != 0 {
            back.push("stime");
        }
        if m & FM_F != 0 {
            if m & FM_P == 0 {
                back.push("psr");
            }
            if !(f & FF_UL != 0 && m & FM_Y != 0) {
                back.push("rss");
            }
        }
        if f & FF_UL != 0 {
            back.push("wchan");
        }
        if m & FM_F != 0 || f & FF_UL != 0 {
            back.push("sz");
        }
        if f & FF_UL != 0 {
            back.push(if m & FM_Y != 0 { "rss" } else { "addr_1" });
        }
        if m & FM_C != 0 {
            back.push("pri");
            back.push("class");
        } else if f & FF_UL != 0 {
            back.push("ni");
            back.push("opri");
        }
        if t & TF_U_L != 0 && f & FF_UF != 0 {
            back.push("nlwp");
        }
        if f & (FF_UF | FF_UL) != 0 && m & FM_C == 0 {
            back.push("c");
        }
        if m & FM_P != 0 {
            back.push("psr");
        }
        if t & TF_U_L != 0 {
            back.push("lwp");
        }
        if m & FM_J != 0 {
            back.push("sid");
            back.push("pgid");
        }
        if f & (FF_UF | FF_UL) != 0 {
            back.push("ppid");
        }
        if t & TF_U_T != 0 {
            back.push("spid");
        }
        back.push("pid");
        if f & FF_UF != 0 {
            back.push("uid_hack");
        } else if f & FF_UL != 0 {
            back.push("uid");
        }
        if f & FF_UL != 0 {
            back.push("s");
            if m & FM_Y == 0 {
                back.push("f");
            }
        }
        if m & FM_M != 0 {
            back.push("label");
        }
        let mut cols = Vec::new();
        for name in back.iter().rev() {
            cols.extend(spec_columns(name, None)?);
        }
        Ok(cols)
    }

    fn setup_select_bits(&mut self) -> Result<(), String> {
        if self.simple == 0 && !self.prefer_bsd {
            self.select_bits = 0xaa00;
            return Ok(());
        }
        let switch = if self.simple & (SS_U_A | SS_U_D) == 0 { self.simple | SS_B_G } else { self.simple };
        self.select_bits = match switch {
            s if s == SS_U_A | SS_U_D => 0x3f3f,
            SS_U_A => 0x0303,
            SS_U_D => 0x3333,
            SS_B_G => 0x0a0a,
            s if s == SS_B_G | SS_B_A => 0x0f0f,
            s if s == SS_B_G | SS_B_X => 0xaaaa,
            s if s == SS_B_G | SS_B_X | SS_B_A => {
                self.all = true;
                self.simple = 0;
                0
            }
            _ => return Err("process selection options conflict".into()),
        };
        Ok(())
    }

    /// procps's `arg_check_conflicts`, after a parse that succeeded.
    fn check_quick(&self) -> Result<(), Failure> {
        let quick = self.lists.iter().filter(|s| s.kind == SelKind::PidQuick).count();
        let try_quick = self.lists.iter().filter(|s| s.kind == SelKind::PidTryQuick).count();
        let quick = if try_quick > 0 && !(try_quick > 1 || quick > 0 || self.lists.len() > try_quick + quick || self.forest.is_some() || !self.sort.is_empty() || self.negate) { quick + try_quick } else { quick };
        let said = |s: &str| Err(Failure::Said(s.to_owned()));
        if quick > 1 {
            return said("q/-q/--quick-pid can only be used once.");
        }
        if quick > 0 && self.lists.len() > quick {
            return said("q/-q/--quick-pid cannot be combined with other selection options.");
        }
        if quick > 0 && self.forest.is_some() {
            return said("q/-q/--quick-pid cannot be used together with forest type listings.");
        }
        if quick > 0 && !self.sort.is_empty() {
            return said("q/-q,--quick-pid cannot be used together with sort options.");
        }
        if quick > 0 && self.negate {
            return said("q/-q/--quick-pid cannot be used together with negation switches.");
        }
        Ok(())
    }

    /// The PIDs a quick selection lists, in its order.
    fn quick_pids(&self) -> Option<Vec<i32>> {
        let try_ok = !(self.lists.len() > 1 || self.forest.is_some() || !self.sort.is_empty() || self.negate);
        let s = self.lists.iter().find(|s| s.kind == SelKind::PidQuick || (s.kind == SelKind::PidTryQuick && try_ok))?;
        Some(s.ids.iter().map(|p| *p as i32).collect())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ArgType {
    Gnu,
    Sysv,
    Bsd,
    Pid,
    Garbage,
}

fn arg_type(arg: &str) -> ArgType {
    let b = arg.as_bytes();
    let at = |i: usize| b.get(i).copied().unwrap_or(0);
    match at(0) {
        c if c.is_ascii_alphabetic() => ArgType::Bsd,
        c if c.is_ascii_digit() || c == b'+' => ArgType::Pid,
        b'-' => match at(1) {
            c if c.is_ascii_alphabetic() => ArgType::Sysv,
            c if c.is_ascii_digit() => ArgType::Pid,
            b'-' if at(2).is_ascii_alphabetic() => ArgType::Gnu,
            _ => ArgType::Garbage,
        },
        _ => ArgType::Garbage,
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Item {
    Id(u64),
    Name(String),
}

/// procps's `parse_list`: items split on spaces, tabs and commas, none empty.
fn parse_list(arg: &str, negate: bool, item: fn(&str, bool) -> Result<Item, String>) -> Result<Vec<Item>, String> {
    let parts: Vec<&str> = arg.split([' ', ',', '\t']).collect();
    if parts.iter().any(|p| p.is_empty()) {
        return Err("improper list".into());
    }
    parts.iter().map(|p| item(p, negate)).collect()
}

/// C's `strtoul(s, &end, 0)` when it reads all of `s`: decimal, `0x` hex or
/// `0` octal, with an optional sign; a negative wraps as C's does.
fn c_strtoul(s: &str) -> Option<u64> {
    let (negative, body) = match s.as_bytes().first() {
        Some(b'-') => (true, &s[1..]),
        Some(b'+') => (false, &s[1..]),
        _ => (false, s),
    };
    let (radix, digits) = if let Some(h) = body.strip_prefix("0x").or_else(|| body.strip_prefix("0X")) {
        (16, h)
    } else if body.len() > 1 && body.starts_with('0') {
        (8, &body[1..])
    } else {
        (10, body)
    };
    if digits.is_empty() || !digits.chars().all(|c| c.is_digit(radix)) {
        return None;
    }
    let n = u64::from_str_radix(digits, radix).unwrap_or(u64::MAX);
    Some(if negative { n.wrapping_neg() } else { n })
}

fn c_strtol(s: &str) -> Option<i64> {
    c_strtoul(s).map(|n| n as i64)
}

fn item_pid(s: &str, _negate: bool) -> Result<Item, String> {
    let n = c_strtoul(s).ok_or("process ID list syntax error")?;
    if !(1..=0x7fff_ffff).contains(&n) {
        return Err("process ID out of range".into());
    }
    Ok(Item::Id(n))
}

fn item_uid(s: &str, negate: bool) -> Result<Item, String> {
    let n = match c_strtoul(s) {
        Some(n) => n,
        None => match Accounts::read().users.iter().find(|(_, name)| name == s) {
            Some((id, _)) => u64::from(*id),
            None if negate => u64::from(u32::MAX),
            None => return Err("user name does not exist".into()),
        },
    };
    if !negate && n > 0xffff_fffe {
        return Err("user ID out of range".into());
    }
    Ok(Item::Id(n))
}

fn item_gid(s: &str, negate: bool) -> Result<Item, String> {
    let n = match c_strtoul(s) {
        Some(n) => n,
        None => match Accounts::read().groups.iter().find(|(_, name)| name == s) {
            Some((id, _)) => u64::from(*id),
            None if negate => u64::from(u32::MAX),
            None => return Err("group name does not exist".into()),
        },
    };
    if !negate && n > 0xffff_fffe {
        return Err("group ID out of range".into());
    }
    Ok(Item::Id(n))
}

fn item_cmd(s: &str, _negate: bool) -> Result<Item, String> {
    Ok(Item::Name(s.chars().take(63).collect()))
}

/// procps's `parse_tty`: a device under /dev by the names a terminal goes
/// by, or `-` and `?` for none.
fn item_tty(s: &str, _negate: bool) -> Result<Item, String> {
    let found = |path: &str| fs::metadata(path).ok();
    let meta = if s.starts_with('/') {
        Some(found(s).ok_or("TTY could not be found")?)
    } else {
        [format!("/dev/pts/{s}"), format!("/dev/{s}"), format!("/dev/tty{s}"), format!("/dev/pty{s}"), format!("/dev/{s}nsole")].iter().find_map(|p| found(p))
    };
    match meta {
        Some(m) if m.file_type().is_char_device() => Ok(Item::Id(m.rdev())),
        Some(_) => Err("list member was not a TTY".into()),
        None if s == "-" || s == "?" || (s.chars().count() == 1 && found(s).is_some()) => Ok(Item::Id(NO_TTY)),
        None => Err("TTY could not be found".into()),
    }
}

/// This `ps` runs in the engine without a terminal, so `T` and a bare `t`
/// select processes that have none.
const OUR_TTY: u64 = 0;
const NO_TTY: u64 = 0;

// ---------------------------------------------------------------- columns

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Just {
    Left,
    Right,
    User,
    Wchan,
    Unlimited,
    Signal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Class {
    Process,
    Thread,
    Every,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ns {
    Cgroup,
    Ipc,
    Mnt,
    Net,
    Pid,
    Time,
    User,
    Uts,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sig {
    SharedPending,
    Pending,
    Blocked,
    Ignored,
    Caught,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Io {
    ReadBytes,
    ReadChars,
    ReadOps,
    WriteBytes,
    CancelledWriteBytes,
    WriteChars,
    WriteOps,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Tgid,
    Tid,
    Ppid,
    Pgrp,
    Sess,
    Tpgid,
    Nlwp,
    Uid(usize),
    User(usize),
    Gid(usize),
    Group(usize),
    Supgid,
    Supgrp,
    Args,
    Comm,
    Fname,
    Exe,
    Cgroup,
    Environ,
    Label,
    Pcpu,
    C,
    Cp,
    Pmem,
    Rss,
    Vsz,
    Sz,
    DataStack,
    VsizeBytes,
    Trs,
    Drs,
    Stat,
    State,
    Tty,
    Time,
    Times,
    Bsdtime,
    Etime,
    Etimes,
    Start,
    Stime,
    Bsdstart,
    Lstart,
    Nice,
    Pri,
    Opri,
    Priority,
    Rtprio,
    Policy,
    Sched,
    Psr,
    Flag,
    Wchan,
    Majflt,
    Minflt,
    Ns(Ns),
    Oom,
    OomAdj,
    Fds,
    Sig(Sig),
    Stackp,
    Esp,
    Eip,
    Lim,
    Docker,
    Pss,
    Uss,
    Io(Io),
    Nop,
}

/// Which of a task's IDs a `Uid`, `User`, `Gid` or `Group` field shows,
/// in /proc's `Uid:` and `Gid:` order.
const REAL: usize = 0;
const EFFECTIVE: usize = 1;
const SAVED: usize = 2;
const FS: usize = 3;

struct Spec {
    name: &'static str,
    head: &'static str,
    field: Field,
    width: usize,
    class: Class,
    just: Just,
    pid_width: bool,
}

const fn spec(name: &'static str, head: &'static str, field: Field, width: usize, class: Class, just: Just) -> Spec {
    Spec { name, head, field, width, class, just, pid_width: false }
}

const fn pid_spec(name: &'static str, head: &'static str, field: Field, class: Class) -> Spec {
    Spec { name, head, field, width: 5, class, just: Just::Right, pid_width: true }
}

use Class::{Every as E, Process as P, Thread as T};
use Just::{Left as L, Right as R, Signal as SIG, Unlimited as U, User as US, Wchan as W};

/// procps-ng's format specifiers: name, heading, what it shows, width,
/// whether a process row or a thread row carries it in `m` mode, and
/// alignment.
static SPECS: &[Spec] = &[
    spec("%cpu", "%CPU", Field::Pcpu, 4, E, R),
    spec("%mem", "%MEM", Field::Pmem, 4, P, R),
    spec("acflag", "ACFLG", Field::Nop, 5, E, R),
    spec("acflg", "ACFLG", Field::Nop, 5, E, R),
    spec("addr", "ADDR", Field::Nop, 4, E, R),
    spec("addr_1", "ADDR", Field::Nop, 1, E, L),
    spec("alarm", "ALARM", Field::Nop, 5, E, R),
    spec("argc", "ARGC", Field::Nop, 4, P, R),
    spec("args", "COMMAND", Field::Args, 27, P, U),
    spec("atime", "TIME", Field::Time, 8, E, R),
    spec("blocked", "BLOCKED", Field::Sig(Sig::Blocked), 9, T, SIG),
    spec("bnd", "BND", Field::Nop, 1, T, R),
    spec("bsdstart", "START", Field::Bsdstart, 6, E, R),
    spec("bsdtime", "TIME", Field::Bsdtime, 6, E, R),
    spec("c", "C", Field::C, 2, E, R),
    spec("caught", "CAUGHT", Field::Sig(Sig::Caught), 9, T, SIG),
    spec("cgroup", "CGROUP", Field::Cgroup, 27, P, U),
    spec("cgroupns", "CGROUPNS", Field::Ns(Ns::Cgroup), 10, E, R),
    spec("class", "CLS", Field::Policy, 3, T, L),
    spec("cls", "CLS", Field::Policy, 3, T, R),
    spec("cmaj_flt", "-", Field::Nop, 1, E, R),
    spec("cmd", "CMD", Field::Args, 27, P, U),
    spec("cmin_flt", "-", Field::Nop, 1, E, R),
    spec("cnswap", "-", Field::Nop, 1, E, R),
    spec("comm", "COMMAND", Field::Comm, 15, P, U),
    spec("command", "COMMAND", Field::Args, 27, P, U),
    spec("cp", "CP", Field::Cp, 3, E, R),
    spec("cpu", "CPU", Field::Nop, 3, E, R),
    spec("cpuid", "CPUID", Field::Psr, 5, T, R),
    spec("cputime", "TIME", Field::Time, 8, E, R),
    spec("cputimes", "TIME", Field::Times, 8, E, R),
    spec("ctid", "CTID", Field::Nop, 5, E, R),
    spec("cursig", "CURSIG", Field::Nop, 6, E, R),
    spec("cutime", "-", Field::Nop, 1, E, R),
    spec("cwd", "CWD", Field::Nop, 3, E, L),
    spec("docker", "DOCKER", Field::Docker, 12, E, L),
    spec("drs", "DRS", Field::Drs, 5, P, R),
    spec("egid", "EGID", Field::Gid(EFFECTIVE), 5, E, R),
    spec("egroup", "EGROUP", Field::Group(EFFECTIVE), 8, E, US),
    spec("eip", "EIP", Field::Eip, 16, T, R),
    spec("emul", "EMUL", Field::Nop, 13, P, L),
    spec("end_code", "E_CODE", Field::Nop, 16, P, R),
    spec("environ", "ENVIRONMENT", Field::Environ, 31, P, U),
    spec("esp", "ESP", Field::Esp, 16, T, R),
    spec("etime", "ELAPSED", Field::Etime, 11, E, R),
    spec("etimes", "ELAPSED", Field::Etimes, 7, E, R),
    spec("euid", "EUID", Field::Uid(EFFECTIVE), 5, E, R),
    spec("euser", "EUSER", Field::User(EFFECTIVE), 8, E, US),
    spec("exe", "EXE", Field::Exe, 27, P, U),
    spec("f", "F", Field::Flag, 1, E, R),
    spec("fds", "FDS", Field::Fds, 3, P, R),
    spec("fgid", "FGID", Field::Gid(FS), 5, E, R),
    spec("fgroup", "FGROUP", Field::Group(FS), 8, E, US),
    spec("flag", "F", Field::Flag, 1, E, R),
    spec("flags", "F", Field::Flag, 1, E, R),
    spec("fname", "COMMAND", Field::Fname, 8, P, L),
    spec("fsgid", "FSGID", Field::Gid(FS), 5, E, R),
    spec("fsgroup", "FSGROUP", Field::Group(FS), 8, E, US),
    spec("fsuid", "FSUID", Field::Uid(FS), 5, E, R),
    spec("fsuser", "FSUSER", Field::User(FS), 8, E, US),
    spec("fuid", "FUID", Field::Uid(FS), 5, E, R),
    spec("fuser", "FUSER", Field::User(FS), 8, E, US),
    spec("gid", "GID", Field::Gid(EFFECTIVE), 5, E, R),
    spec("group", "GROUP", Field::Group(EFFECTIVE), 8, E, US),
    spec("ignored", "IGNORED", Field::Sig(Sig::Ignored), 9, T, SIG),
    spec("inblk", "INBLK", Field::Nop, 5, E, R),
    spec("inblock", "INBLK", Field::Nop, 5, E, R),
    spec("intpri", "PRI", Field::Opri, 3, T, R),
    spec("ipcns", "IPCNS", Field::Ns(Ns::Ipc), 10, E, R),
    spec("jid", "JID", Field::Nop, 1, P, R),
    spec("jobc", "JOBC", Field::Nop, 4, E, R),
    spec("ktrace", "KTRACE", Field::Nop, 8, E, R),
    spec("ktracep", "KTRACEP", Field::Nop, 8, E, R),
    spec("label", "LABEL", Field::Label, 31, E, L),
    spec("lastcpu", "C", Field::Psr, 3, T, R),
    spec("lim", "LIM", Field::Lim, 5, E, R),
    spec("login", "LOGNAME", Field::Nop, 8, E, L),
    spec("logname", "LOGNAME", Field::Nop, 8, E, L),
    spec("longtname", "TTY", Field::Tty, 8, P, L),
    spec("lstart", "STARTED", Field::Lstart, 24, E, R),
    spec("luser", "LUSER", Field::Nop, 8, E, US),
    pid_spec("lwp", "LWP", Field::Tid, T),
    spec("m_drs", "DRS", Field::Drs, 5, P, R),
    spec("m_dt", "DT", Field::Nop, 4, P, R),
    spec("m_lrs", "LRS", Field::Nop, 5, P, R),
    spec("m_resident", "RES", Field::Nop, 5, P, R),
    spec("m_share", "SHRD", Field::Nop, 5, P, R),
    spec("m_size", "SIZE", Field::VsizeBytes, 5, P, R),
    spec("m_swap", "SWAP", Field::Nop, 5, P, R),
    spec("m_trs", "TRS", Field::Trs, 5, P, R),
    spec("maj_flt", "MAJFL", Field::Majflt, 6, E, R),
    spec("majflt", "MAJFLT", Field::Majflt, 6, E, R),
    spec("min_flt", "MINFL", Field::Minflt, 6, E, R),
    spec("minflt", "MINFLT", Field::Minflt, 6, E, R),
    spec("mntns", "MNTNS", Field::Ns(Ns::Mnt), 10, E, R),
    spec("msgrcv", "MSGRCV", Field::Nop, 6, E, R),
    spec("msgsnd", "MSGSND", Field::Nop, 6, E, R),
    spec("mwchan", "MWCHAN", Field::Nop, 6, T, W),
    spec("netns", "NETNS", Field::Ns(Ns::Net), 10, E, R),
    spec("ni", "NI", Field::Nice, 3, T, R),
    spec("nice", "NI", Field::Nice, 3, T, R),
    spec("nivcsw", "IVCSW", Field::Nop, 5, E, R),
    spec("nlwp", "NLWP", Field::Nlwp, 4, P, R),
    spec("nsignals", "NSIGS", Field::Nop, 5, E, R),
    spec("nsigs", "NSIGS", Field::Nop, 5, E, R),
    spec("nswap", "NSWAP", Field::Nop, 5, E, R),
    spec("nvcsw", "VCSW", Field::Nop, 5, E, R),
    spec("nwchan", "WCHAN", Field::Nop, 6, T, R),
    spec("oom", "OOM", Field::Oom, 4, T, R),
    spec("oomadj", "OOMADJ", Field::OomAdj, 5, T, R),
    spec("opri", "PRI", Field::Opri, 3, T, R),
    spec("osz", "SZ", Field::Nop, 2, P, R),
    spec("oublk", "OUBLK", Field::Nop, 5, E, R),
    spec("oublock", "OUBLK", Field::Nop, 5, E, R),
    spec("p_ru", "P_RU", Field::Nop, 6, E, R),
    spec("paddr", "PADDR", Field::Nop, 6, E, R),
    spec("pagein", "PAGEIN", Field::Majflt, 6, E, R),
    spec("pcpu", "%CPU", Field::Pcpu, 4, E, R),
    spec("pending", "PENDING", Field::Sig(Sig::SharedPending), 9, E, SIG),
    pid_spec("pgid", "PGID", Field::Pgrp, P),
    pid_spec("pgrp", "PGRP", Field::Pgrp, P),
    pid_spec("pid", "PID", Field::Tgid, P),
    spec("pidns", "PIDNS", Field::Ns(Ns::Pid), 10, E, R),
    spec("pmem", "%MEM", Field::Pmem, 4, P, R),
    spec("poip", "-", Field::Nop, 1, E, R),
    spec("policy", "POL", Field::Policy, 3, T, L),
    pid_spec("ppid", "PPID", Field::Ppid, P),
    spec("pri", "PRI", Field::Pri, 3, T, R),
    spec("priority", "PRI", Field::Priority, 3, T, R),
    spec("prmgrp", "PRMGRP", Field::Nop, 12, P, R),
    spec("prmid", "PRMID", Field::Nop, 12, P, R),
    spec("project", "PROJECT", Field::Nop, 12, P, L),
    spec("projid", "PROJID", Field::Nop, 5, P, R),
    spec("pset", "PSET", Field::Nop, 4, T, R),
    spec("psr", "PSR", Field::Psr, 3, T, R),
    spec("pss", "PSS", Field::Pss, 5, P, R),
    spec("psxpri", "PPR", Field::Nop, 3, T, R),
    spec("rbytes", "RBYTES", Field::Io(Io::ReadBytes), 5, T, R),
    spec("rchars", "RCHARS", Field::Io(Io::ReadChars), 5, T, R),
    spec("re", "RE", Field::Nop, 3, E, R),
    spec("resident", "RES", Field::Nop, 5, P, R),
    spec("rgid", "RGID", Field::Gid(REAL), 5, E, R),
    spec("rgroup", "RGROUP", Field::Group(REAL), 8, E, US),
    spec("rlink", "RLINK", Field::Nop, 8, E, R),
    spec("rops", "ROPS", Field::Io(Io::ReadOps), 5, T, R),
    spec("rss", "RSS", Field::Rss, 5, P, R),
    spec("rssize", "RSS", Field::Rss, 5, P, R),
    spec("rsz", "RSZ", Field::Rss, 5, P, R),
    spec("rtprio", "RTPRIO", Field::Rtprio, 6, T, R),
    spec("ruid", "RUID", Field::Uid(REAL), 5, E, R),
    spec("ruser", "RUSER", Field::User(REAL), 8, E, US),
    spec("s", "S", Field::State, 1, T, L),
    spec("sched", "SCH", Field::Sched, 3, T, R),
    spec("scnt", "SCNT", Field::Nop, 4, E, R),
    spec("scount", "SC", Field::Nop, 4, E, R),
    pid_spec("sess", "SESS", Field::Sess, P),
    pid_spec("session", "SESS", Field::Sess, P),
    spec("sgroup", "SGROUP", Field::Group(SAVED), 8, E, US),
    spec("share", "-", Field::Nop, 1, P, R),
    pid_spec("sid", "SID", Field::Sess, P),
    spec("sig", "PENDING", Field::Sig(Sig::SharedPending), 9, E, SIG),
    spec("sig_block", "BLOCKED", Field::Sig(Sig::Blocked), 9, T, SIG),
    spec("sig_catch", "CATCHED", Field::Sig(Sig::Caught), 9, T, SIG),
    spec("sig_ignore", "IGNORED", Field::Sig(Sig::Ignored), 9, T, SIG),
    spec("sig_pend", "SIGNAL", Field::Sig(Sig::SharedPending), 9, E, SIG),
    spec("sigcatch", "CAUGHT", Field::Sig(Sig::Caught), 9, T, SIG),
    spec("sigignore", "IGNORED", Field::Sig(Sig::Ignored), 9, T, SIG),
    spec("sigmask", "BLOCKED", Field::Sig(Sig::Blocked), 9, T, SIG),
    spec("size", "SIZE", Field::DataStack, 5, P, R),
    spec("sl", "SL", Field::Nop, 3, E, R),
    pid_spec("spid", "SPID", Field::Tid, T),
    spec("stackp", "STACKP", Field::Stackp, 16, P, R),
    spec("start", "STARTED", Field::Start, 8, E, R),
    spec("start_code", "S_CODE", Field::Nop, 16, P, R),
    spec("start_stack", "STACKP", Field::Stackp, 16, P, R),
    spec("start_time", "START", Field::Stime, 5, E, R),
    spec("stat", "STAT", Field::Stat, 4, T, L),
    spec("state", "S", Field::State, 1, T, L),
    spec("status", "STATUS", Field::Nop, 6, E, R),
    spec("stime", "STIME", Field::Stime, 5, E, R),
    spec("suid", "SUID", Field::Uid(SAVED), 5, E, R),
    spec("supgid", "SUPGID", Field::Supgid, 20, P, U),
    spec("supgrp", "SUPGRP", Field::Supgrp, 40, P, U),
    spec("suser", "SUSER", Field::User(SAVED), 8, E, US),
    spec("svgid", "SVGID", Field::Gid(SAVED), 5, E, R),
    spec("svgroup", "SVGROUP", Field::Group(SAVED), 8, E, US),
    spec("svuid", "SVUID", Field::Uid(SAVED), 5, E, R),
    spec("svuser", "SVUSER", Field::User(SAVED), 8, E, US),
    spec("systime", "SYSTEM", Field::Nop, 6, E, R),
    spec("sz", "SZ", Field::Sz, 5, P, R),
    pid_spec("taskid", "TASKID", Field::Nop, T),
    spec("tdev", "TDEV", Field::Nop, 4, E, R),
    pid_spec("tgid", "TGID", Field::Tgid, P),
    spec("thcount", "THCNT", Field::Nlwp, 5, P, R),
    pid_spec("tid", "TID", Field::Tid, T),
    spec("time", "TIME", Field::Time, 8, E, R),
    spec("timens", "TIMENS", Field::Ns(Ns::Time), 10, E, R),
    spec("timeout", "TMOUT", Field::Nop, 5, E, R),
    spec("times", "TIME", Field::Times, 8, E, R),
    spec("tmout", "TMOUT", Field::Nop, 5, E, R),
    spec("tname", "TTY", Field::Tty, 8, P, L),
    pid_spec("tpgid", "TPGID", Field::Tpgid, P),
    spec("trs", "TRS", Field::Trs, 4, P, R),
    spec("trss", "TRSS", Field::Trs, 4, P, R),
    pid_spec("tsess", "TSESS", Field::Nop, P),
    pid_spec("tsession", "TSESS", Field::Nop, P),
    pid_spec("tsid", "TSID", Field::Nop, P),
    spec("tsig", "PENDING", Field::Sig(Sig::Pending), 9, E, SIG),
    spec("tt", "TT", Field::Tty, 8, P, L),
    spec("tty", "TT", Field::Tty, 8, P, L),
    spec("tty8", "TTY", Field::Tty, 8, P, L),
    spec("u_procp", "UPROCP", Field::Nop, 6, E, R),
    spec("ucmd", "CMD", Field::Comm, 15, P, U),
    spec("ucomm", "COMMAND", Field::Comm, 15, P, U),
    spec("uid", "UID", Field::Uid(EFFECTIVE), 5, E, R),
    spec("uid_hack", "UID", Field::User(EFFECTIVE), 8, E, US),
    spec("umask", "UMASK", Field::Nop, 5, E, R),
    spec("uname", "USER", Field::User(EFFECTIVE), 8, E, US),
    spec("upr", "UPR", Field::Nop, 3, T, R),
    spec("uprocp", "UPROCP", Field::Nop, 8, E, R),
    spec("user", "USER", Field::User(EFFECTIVE), 8, E, US),
    spec("userns", "USERNS", Field::Ns(Ns::User), 10, E, R),
    spec("usertime", "USER", Field::Nop, 4, E, R),
    spec("usrpri", "UPR", Field::Nop, 3, T, R),
    spec("uss", "USS", Field::Uss, 5, P, R),
    spec("utime", "UTIME", Field::Nop, 6, E, R),
    spec("utsns", "UTSNS", Field::Ns(Ns::Uts), 10, E, R),
    spec("vm_data", "DATA", Field::Nop, 5, P, R),
    spec("vm_exe", "EXE", Field::Nop, 5, P, R),
    spec("vm_lib", "LIB", Field::Nop, 5, P, R),
    spec("vm_lock", "LCK", Field::Nop, 3, P, R),
    spec("vm_stack", "STACK", Field::Nop, 5, P, R),
    spec("vsize", "VSZ", Field::Vsz, 6, P, R),
    spec("vsz", "VSZ", Field::Vsz, 6, P, R),
    spec("wbytes", "WBYTES", Field::Io(Io::WriteBytes), 5, T, R),
    spec("wcbytes", "WCBYTES", Field::Io(Io::CancelledWriteBytes), 5, T, R),
    spec("wchan", "WCHAN", Field::Wchan, 6, T, W),
    spec("wchars", "WCHARS", Field::Io(Io::WriteChars), 5, T, R),
    spec("wname", "WCHAN", Field::Wchan, 6, T, W),
    spec("wops", "WOPS", Field::Io(Io::WriteOps), 5, T, R),
    spec("xstat", "XSTAT", Field::Nop, 5, E, R),
];

/// Specifiers procps-ng has that need what this host cannot say
/// (systemd, SELinux, NUMA, autogroups, hugetlb, capabilities by name) or
/// that are its own test columns.
const UNSUPPORTED: &[&str] = &[
    "_left", "_left2", "_right", "_right2", "_unlimited", "_unlimited2", "ag_id", "ag_nice", "cgname", "context", "cuc", "cuu", "dsiz", "htprv", "htshr", "lsession", "luid", "lxc", "machine", "numa", "ouid", "pcap", "pcaps", "pri_api", "pri_bar", "pri_baz", "pri_foo", "seat", "sgi_p", "sgi_rss", "slice", "tsiz", "tty4", "unit", "util", "uunit", "zone",
];

/// procps-ng's multi-column formats, as the options name them.
const MACROS: &[(&str, &str)] = &[
    ("END_BSD", "state,tname,cputime,comm"),
    ("END_SYS5", "state,tname,time,command"),
    ("OL_X", "pid,start_stack,esp,eip,timeout,alarm,stat,tname,bsdtime,args"),
    ("OL_j", "ppid,pid,pgid,sid,tname,tpgid,stat,uid,bsdtime,args"),
    ("OL_l", "flags,uid,pid,ppid,priority,nice,vsz,rss,wchan,stat,tname,bsdtime,args"),
    ("OL_m", "pid,tname,majflt,minflt,m_trs,m_drs,m_size,m_swap,rss,m_share,vm_lib,m_dt,args"),
    ("OL_s", "uid,pid,pending,sig_block,sig_ignore,caught,stat,tname,bsdtime,args"),
    ("OL_u", "user,pid,pcpu,pmem,vsz,rss,tname,stat,start_time,bsdtime,args"),
    ("OL_v", "pid,tname,stat,bsdtime,maj_flt,m_trs,m_drs,rss,pmem,args"),
];

#[derive(Debug, Clone)]
struct Column {
    name: String,
    field: Option<Field>,
    width: usize,
    class: Class,
    just: Just,
}

fn find_spec(name: &str) -> Option<&'static Spec> {
    SPECS.iter().find(|s| s.name == name)
}

/// procps's `do_one_spec`: a specifier's column, or a macro's columns, with
/// an optional heading in place of its own.
fn spec_columns(name: &str, heading: Option<&str>) -> Result<Vec<Column>, String> {
    if let Some(s) = find_spec(name) {
        let mut width = if s.pid_width { pid_digits().max(s.head.len()) } else { s.width };
        if let Some(h) = heading {
            width = width.max(h.len());
        }
        return Ok(vec![Column { name: heading.unwrap_or(s.head).to_owned(), field: Some(s.field), width, class: s.class, just: s.just }]);
    }
    if let Some((_, list)) = MACROS.iter().find(|(m, _)| *m == name) {
        let mut cols = Vec::new();
        for part in list.split(',') {
            cols.extend(spec_columns(part, heading)?);
        }
        return Ok(cols);
    }
    if UNSUPPORTED.contains(&name) {
        return Err(format!("format specifier \"{name}\" is not supported by ctrs"));
    }
    Err(format!("unknown user-defined format specifier \"{name}\""))
}

fn pid_digits() -> usize {
    fs::read_to_string("/proc/sys/kernel/pid_max").ok().map(|s| s.trim().len()).filter(|n| *n > 0).unwrap_or(5)
}

/// procps's `format_parse`: specifiers split on spaces, commas, tabs and
/// newlines, each with an optional `:WIDTH` and `=HEADING`, which takes the
/// rest of the list when it is the last; one trailing separator is let go.
/// A list with `%` in it is an AIX one.
fn format_parse(text: &str) -> Result<Vec<Column>, String> {
    let is_sep = |c: char| matches!(c, ' ' | ',' | '\t' | '\n');
    let aix = text.contains('%') && text != "%cpu" && !text.starts_with("%cpu ") && !text.starts_with("%cpu,") && !text.starts_with("%m");
    let parsed = (|| {
        let mut items = 0;
        let mut need = true;
        for c in text.chars() {
            if is_sep(c) {
                if need {
                    return Err("improper format list".to_owned());
                }
                need = true;
            } else {
                if need {
                    items += 1;
                }
                need = false;
            }
        }
        if items == 0 {
            return Err("empty format list".to_owned());
        }
        let mut walk: &str = if need { &text[..text.len() - 1] } else { text };
        let mut cols = Vec::new();
        for left in (0..items).rev() {
            let item = match walk.find(is_sep) {
                Some(i) if left > 0 => {
                    let (item, rest) = walk.split_at(i);
                    walk = &rest[1..];
                    item
                }
                _ => std::mem::take(&mut walk),
            };
            let (spec_part, heading) = match item.split_once('=') {
                Some((s, h)) => (s, Some(h)),
                None => (item, None),
            };
            let (name, width) = match spec_part.split_once(':') {
                Some((n, w)) => {
                    if w.is_empty() || w.starts_with('0') || !w.bytes().all(|b| b.is_ascii_digit()) {
                        return Err("column widths must be unsigned decimal numbers".to_owned());
                    }
                    (n, Some(w.parse::<usize>().map_err(|_| "column widths must be unsigned decimal numbers".to_owned())?))
                }
                None => (spec_part, None),
            };
            let mut these = spec_columns(name, heading)?;
            if let Some(w) = width {
                if these.len() > 1 {
                    return Err("can not set width for a macro (multi-column) format specifier".to_owned());
                }
                these[0].width = w;
            }
            cols.extend(these);
        }
        Ok(cols)
    })();
    match parsed {
        Err(_) if aix => aix_format_parse(text),
        other => other,
    }
}

/// AIX field descriptors (`%p %u`), with any other text as literal columns.
fn aix_format_parse(text: &str) -> Result<Vec<Column>, String> {
    const AIX: &[(char, &str, &str)] = &[
        ('C', "pcpu", "%CPU"),
        ('G', "group", "GROUP"),
        ('P', "ppid", "PPID"),
        ('U', "user", "USER"),
        ('a', "args", "COMMAND"),
        ('c', "comm", "COMMAND"),
        ('g', "rgroup", "RGROUP"),
        ('n', "nice", "NI"),
        ('p', "pid", "PID"),
        ('r', "pgid", "PGID"),
        ('t', "etime", "ELAPSED"),
        ('u', "ruser", "RUSER"),
        ('x', "time", "TIME"),
        ('y', "tty", "TTY"),
        ('z', "vsz", "VSZ"),
    ];
    let b = text.as_bytes();
    if !matches!(b.first(), Some(b'%' | b' ')) {
        return Err("improper AIX field descriptor".into());
    }
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && !matches!(b.get(i + 1), Some(c) if *c != b' ') {
            return Err("missing AIX field descriptor".into());
        }
        i += if b[i] == b'%' { 2 } else { 1 };
    }
    let mut cols = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        if let Some(after) = rest.strip_prefix('%') {
            let mut chars = after.chars();
            let d = chars.next().ok_or("missing AIX field descriptor")?;
            if d == '%' {
                return Err("missing AIX field descriptor".into());
            }
            let (_, spec, head) = AIX.iter().find(|(c, _, _)| *c == d).ok_or("unknown AIX field descriptor")?;
            cols.extend(spec_columns(spec, Some(head))?);
            rest = chars.as_str();
        } else {
            let len = rest.find('%').unwrap_or(rest.len());
            cols.push(Column { name: rest[..len].to_owned(), field: None, width: len, class: E, just: L });
            rest = &rest[len..];
        }
    }
    Ok(cols)
}

fn long_sort(text: &str) -> Result<Vec<SortKey>, String> {
    let is_sep = |c: char| matches!(c, ' ' | ',' | '\t' | '\n');
    let mut need = true;
    let mut items = 0;
    for c in text.chars() {
        if is_sep(c) {
            if need {
                return Err("improper sort list".into());
            }
            need = true;
        } else {
            if need {
                items += 1;
            }
            need = false;
        }
    }
    if items == 0 {
        return Err("empty sort list".into());
    }
    let body = if need { &text[..text.len() - 1] } else { text };
    body.split(is_sep).map(sort_key).collect::<Option<Vec<_>>>().ok_or_else(|| "unknown sort specifier".to_owned())
}

fn sort_key(spec: &str) -> Option<SortKey> {
    let (descending, name) = match spec.as_bytes().first() {
        Some(b'-') => (true, &spec[1..]),
        Some(b'+') => (false, &spec[1..]),
        _ => (false, spec),
    };
    find_spec(name).map(|s| SortKey { field: s.field, descending })
}

const SHORT_SORT: &[(char, &str)] = &[
    ('C', "pcpu"),
    ('G', "tpgid"),
    ('J', "cstime"),
    ('M', "maj_flt"),
    ('N', "cmaj_flt"),
    ('P', "ppid"),
    ('R', "resident"),
    ('S', "share"),
    ('T', "start_time"),
    ('U', "uid"),
    ('c', "cmd"),
    ('f', "flags"),
    ('g', "pgrp"),
    ('j', "cutime"),
    ('k', "utime"),
    ('m', "min_flt"),
    ('n', "cmin_flt"),
    ('o', "session"),
    ('p', "pid"),
    ('r', "rss"),
    ('s', "size"),
    ('t', "tty"),
    ('u', "user"),
    ('v', "vsize"),
    ('y', "priority"),
];

fn verify_short_sort(text: &str, forest: bool) -> Result<(), String> {
    const ALL: &str = "CGJKMNPRSTUcfgjkmnoprstuvy+-";
    let bad = || Err("bad sorting code".to_owned());
    if !text.chars().all(|c| ALL.contains(c)) {
        return bad();
    }
    let b = text.as_bytes();
    let mut seen = [false; 128];
    for (i, c) in b.iter().enumerate() {
        match c {
            b'+' | b'-' => {
                if matches!(b.get(i + 1), None | Some(b'+' | b'-')) {
                    return bad();
                }
            }
            c => {
                if *c == b'P' && forest {
                    return Err("PPID sort and forest output conflict".into());
                }
                if seen[*c as usize] {
                    return bad();
                }
                seen[*c as usize] = true;
            }
        }
    }
    Ok(())
}

fn short_sort(text: &str) -> Result<Vec<SortKey>, String> {
    let mut descending = false;
    let mut keys = Vec::new();
    for c in text.chars() {
        match c {
            '+' => descending = false,
            '-' => descending = true,
            c => {
                let (_, name) = SHORT_SORT.iter().find(|(k, _)| *k == c).ok_or("unknown sort specifier")?;
                let s = find_spec(name).ok_or("unknown sort specifier")?;
                keys.push(SortKey { field: s.field, descending });
                descending = false;
            }
        }
    }
    Ok(keys)
}

fn add_after(cols: &mut Vec<Column>, name: &str, put: Vec<Column>) -> bool {
    match cols.iter().position(|c| c.name == name) {
        Some(i) => {
            cols.splice(i + 1..i + 1, put);
            true
        }
        None => false,
    }
}

fn delete(cols: &mut Vec<Column>, name: &str) {
    if let Some(i) = cols.iter().position(|c| c.name == name) {
        cols.remove(i);
    }
}

const VERSION: &str = "ps from procps-ng 4.0.5 (as ctrs runs it)\n";
const HELP: &str = "\nUsage:\n ps [options]\n";

fn specifier_list() -> String {
    SPECS.iter().filter(|s| s.field != Field::Nop).map(|s| format!("{:<12.12} {:<8.8}\n", s.name, s.head)).collect()
}

// ------------------------------------------------------------------ /proc

/// One process or thread, as /proc shows it.
#[derive(Debug, Clone, Default)]
struct Task {
    tgid: i32,
    tid: i32,
    dir: String,
    comm: Vec<u8>,
    cmdline: Vec<u8>,
    state: u8,
    ppid: i32,
    pgrp: i32,
    session: i32,
    tty: u64,
    tpgid: i32,
    flags: u64,
    minflt: u64,
    majflt: u64,
    cminflt: u64,
    cmajflt: u64,
    utime: u64,
    stime: u64,
    cutime: u64,
    cstime: u64,
    priority: i64,
    nice: i64,
    nlwp: i64,
    start: u64,
    vsize: u64,
    rsslim: u64,
    start_code: u64,
    end_code: u64,
    start_stack: u64,
    esp: u64,
    eip: u64,
    processor: i64,
    rt_priority: i64,
    policy: i64,
    uid: [u32; 4],
    gid: [u32; 4],
    groups: Vec<u32>,
    vm_size: u64,
    vm_rss: u64,
    vm_lock: u64,
    vm_data: u64,
    vm_stack: u64,
    sigs: [String; 5],
}

impl Task {
    fn read(tgid: i32, tid: i32, dir: String) -> Option<Task> {
        // The name is what the program gave itself, not always text.
        let stat = fs::read(format!("{dir}/stat")).ok()?;
        let open = stat.iter().position(|b| *b == b'(')?;
        let close = stat.iter().rposition(|b| *b == b')')?;
        let f: Vec<&str> = std::str::from_utf8(stat.get(close + 2..)?).ok()?.split_whitespace().collect();
        let n = |i: usize| f.get(i).and_then(|v| v.parse::<i64>().ok()).unwrap_or(0);
        let u = |i: usize| f.get(i).and_then(|v| v.parse::<u64>().ok()).unwrap_or(0);
        let mut t = Task {
            tgid,
            tid,
            comm: stat.get(open + 1..close)?.to_owned(),
            state: f.first().and_then(|s| s.bytes().next()).unwrap_or(b'?'),
            ppid: n(1) as i32,
            pgrp: n(2) as i32,
            session: n(3) as i32,
            tty: u(4),
            tpgid: n(5) as i32,
            flags: u(6),
            minflt: u(7),
            cminflt: u(8),
            majflt: u(9),
            cmajflt: u(10),
            utime: u(11),
            stime: u(12),
            cutime: u(13),
            cstime: u(14),
            priority: n(15),
            nice: n(16),
            nlwp: n(17),
            start: u(19),
            vsize: u(20),
            rsslim: u(22),
            start_code: u(23),
            end_code: u(24),
            start_stack: u(25),
            esp: u(26),
            eip: u(27),
            processor: n(36),
            rt_priority: n(37),
            policy: n(38),
            ..Task::default()
        };
        t.cmdline = fs::read(format!("{dir}/cmdline")).unwrap_or_default();
        for line in super::sys::read_text(format!("{dir}/status")).unwrap_or_default().lines() {
            let Some((key, value)) = line.split_once(':') else { continue };
            let value = value.trim();
            let ids = |v: &str| -> [u32; 4] {
                let mut out = [0; 4];
                for (o, x) in out.iter_mut().zip(v.split_whitespace()) {
                    *o = x.parse().unwrap_or(0);
                }
                out
            };
            let kib = |v: &str| v.split_whitespace().next().and_then(|x| x.parse().ok()).unwrap_or(0);
            match key {
                "Uid" => t.uid = ids(value),
                "Gid" => t.gid = ids(value),
                "Groups" => t.groups = value.split_whitespace().filter_map(|g| g.parse().ok()).collect(),
                "VmSize" => t.vm_size = kib(value),
                "VmRSS" => t.vm_rss = kib(value),
                "VmLck" => t.vm_lock = kib(value),
                "VmData" => t.vm_data = kib(value),
                "VmStk" => t.vm_stack = kib(value),
                "ShdPnd" => t.sigs[0] = value.to_owned(),
                "SigPnd" => t.sigs[1] = value.to_owned(),
                "SigBlk" => t.sigs[2] = value.to_owned(),
                "SigIgn" => t.sigs[3] = value.to_owned(),
                "SigCgt" => t.sigs[4] = value.to_owned(),
                _ => {}
            }
        }
        t.dir = dir;
        Some(t)
    }

    /// The process's own directory, whose files say what a whole process has.
    fn process_dir(&self) -> String {
        format!("/proc/{}", self.tgid)
    }
}

/// A process with its threads, each read from its own task directory.
struct Proc {
    task: Task,
    threads: Vec<Task>,
}

fn numbered(dir: &str) -> Vec<i32> {
    let mut ids: Vec<i32> = fs::read_dir(dir).map(|d| d.flatten().filter_map(|e| e.file_name().to_str()?.parse().ok()).collect()).unwrap_or_default();
    ids.sort_unstable();
    ids
}

fn read_proc(tgid: i32, threads: bool) -> Option<Proc> {
    let task = Task::read(tgid, tgid, format!("/proc/{tgid}"))?;
    let threads = if threads { numbered(&format!("/proc/{tgid}/task")).into_iter().filter_map(|tid| Task::read(tgid, tid, format!("/proc/{tgid}/task/{tid}"))).collect() } else { Vec::new() };
    Some(Proc { task, threads })
}

fn snapshot(opts: &Opts) -> Vec<Proc> {
    let threads = opts.threads != Some(Threads::Processes);
    let pids = match opts.quick_pids() {
        Some(pids) if opts.forest.is_none() && opts.sort.is_empty() => pids,
        _ => numbered("/proc"),
    };
    pids.into_iter().filter_map(|p| read_proc(p, threads)).collect()
}

/// This host's accounts and groups: /etc/passwd and /etc/group where it
/// has them, and root alone where it has none, as the VM's guest has none.
struct Accounts {
    users: Vec<(u32, String)>,
    groups: Vec<(u32, String)>,
}

impl Accounts {
    fn read() -> Accounts {
        let read = |path: &str, id_at: usize| -> Vec<(u32, String)> {
            match super::sys::read_text(path) {
                Ok(text) => text
                    .lines()
                    .filter_map(|l| {
                        let parts: Vec<&str> = l.split(':').collect();
                        Some((parts.get(id_at)?.parse().ok()?, (*parts.first()?).to_owned()))
                    })
                    .collect(),
                Err(_) => vec![(0, "root".to_owned())],
            }
        };
        Accounts { users: read("/etc/passwd", 2), groups: read("/etc/group", 2) }
    }

    fn user(&self, id: u32) -> Option<&str> {
        self.users.iter().find(|(u, _)| *u == id).map(|(_, n)| n.as_str())
    }

    fn group(&self, id: u32) -> Option<&str> {
        self.groups.iter().find(|(g, _)| *g == id).map(|(_, n)| n.as_str())
    }
}

/// What every row is measured against.
struct Ctx {
    hz: f64,
    page_kib: u64,
    boot: i64,
    uptime: f64,
    now: i64,
    mem_total: u64,
    accounts: Accounts,
    numeric: bool,
    bsd_c: bool,
    bsd_e: bool,
    unix_f: bool,
    cumulative: bool,
    forest: Option<Forest>,
}

impl Ctx {
    fn read(opts: &Opts) -> Ctx {
        // SAFETY: sysconf has no preconditions.
        let hz = unsafe { libc::sysconf(libc::_SC_CLK_TCK) }.max(1) as f64;
        // SAFETY: sysconf has no preconditions.
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(1024) as u64;
        let boot = fs::read_to_string("/proc/stat").ok().and_then(|s| s.lines().find_map(|l| l.strip_prefix("btime ")?.trim().parse().ok())).unwrap_or(0);
        let uptime = fs::read_to_string("/proc/uptime").ok().and_then(|u| u.split_whitespace().next()?.parse().ok()).unwrap_or(0.0);
        let mem_total = fs::read_to_string("/proc/meminfo").ok().and_then(|m| m.lines().find_map(|l| l.strip_prefix("MemTotal:")?.split_whitespace().next()?.parse().ok())).unwrap_or(1);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0);
        Ctx {
            hz,
            page_kib: page / 1024,
            boot,
            uptime,
            now,
            mem_total: mem_total.max(1),
            accounts: Accounts::read(),
            numeric: opts.numeric,
            bsd_c: opts.bsd_c,
            bsd_e: opts.bsd_e,
            unix_f: opts.unix_f,
            cumulative: opts.cumulative,
            forest: opts.forest,
        }
    }

    fn ticks(&self, t: &Task) -> u64 {
        t.utime + t.stime
    }

    fn utilization(&self, t: &Task, children: bool) -> f64 {
        let ticks = (self.ticks(t) + if children { t.cutime + t.cstime } else { 0 }) as f64;
        let alive = self.uptime * self.hz - t.start as f64;
        if alive > 0.0 { ticks * 100.0 / alive } else { 0.0 }
    }

    fn started(&self, t: &Task) -> i64 {
        self.boot + (t.start as f64 / self.hz) as i64
    }

    fn elapsed(&self, t: &Task) -> u64 {
        (self.uptime - t.start as f64 / self.hz).max(0.0) as u64
    }
}

// ------------------------------------------------------------- selection

fn table_accept(opts: &Opts, t: &Task) -> bool {
    let index = u32::from(t.uid[EFFECTIVE] == 0) | u32::from(t.session == t.tgid) << 1 | u32::from(t.tty == 0) << 2 | u32::from(t.tty == OUR_TTY) << 3;
    opts.select_bits & (1 << index) != 0
}

fn was_listed(opts: &Opts, t: &Task) -> bool {
    opts.lists.iter().any(|s| {
        let any = |v: u64| s.ids.iter().any(|i| *i as u32 == v as u32);
        match s.kind {
            SelKind::Ruid => any(u64::from(t.uid[REAL])),
            SelKind::Euid => any(u64::from(t.uid[EFFECTIVE])),
            SelKind::Rgid => any(u64::from(t.gid[REAL])),
            SelKind::Egid => any(u64::from(t.gid[EFFECTIVE])),
            SelKind::Pgrp => any(t.pgrp as u64),
            SelKind::Pid | SelKind::PidQuick | SelKind::PidTryQuick => any(t.tgid as u64),
            SelKind::Ppid => any(t.ppid as u64),
            SelKind::Tty => any(t.tty),
            SelKind::Sess => any(t.session as u64),
            SelKind::Comm => s.names.iter().any(|n| (t.comm.len() == 15 && n.len() >= 15 && n.as_bytes()[..15] == t.comm[..15]) || n.as_bytes() == t.comm),
        }
    })
}

fn wanted(opts: &Opts, t: &Task) -> bool {
    let accepted = opts.all || ((opts.simple != 0 || opts.lists.is_empty()) && table_accept(opts, t)) || was_listed(opts, t);
    let accepted = accepted && !(opts.running_only && !matches!(t.state, b'R' | b'D'));
    accepted != opts.negate
}

// ----------------------------------------------------------------- output

/// A row to print: a task, its forest prefix, and in `m` mode the class of
/// columns it shows `-` for.
struct Row<'a> {
    task: &'a Task,
    prefix: String,
    blank: Option<Class>,
}

fn render(opts: &Opts, ctx: &Ctx, procs: Vec<Proc>) -> Result<String, Failure> {
    let mode = opts.threads.unwrap_or(Threads::Processes);
    let mut rows: Vec<Row<'_>> = Vec::new();
    match mode {
        Threads::Processes => rows.extend(procs.iter().filter(|p| wanted(opts, &p.task)).map(|p| Row { task: &p.task, prefix: String::new(), blank: None })),
        Threads::Tasks => {
            for p in &procs {
                let tasks: Vec<&Task> = if p.threads.is_empty() { vec![&p.task] } else { p.threads.iter().collect() };
                rows.extend(tasks.into_iter().filter(|t| wanted(opts, t)).map(|t| Row { task: t, prefix: String::new(), blank: None }));
            }
        }
        Threads::Both => {
            let mut ordered: Vec<&Proc> = procs.iter().collect();
            ordered.sort_by_key(|p| p.task.tgid);
            for p in ordered.into_iter().filter(|p| wanted(opts, &p.task)) {
                rows.push(Row { task: &p.task, prefix: String::new(), blank: Some(Class::Thread) });
                let mut threads: Vec<&Task> = p.threads.iter().collect();
                threads.sort_by_key(|t| (t.start, t.tid));
                rows.extend(threads.into_iter().map(|t| Row { task: t, prefix: String::new(), blank: Some(Class::Process) }));
            }
        }
    }
    if opts.forest.is_some() || !opts.sort.is_empty() {
        let mut keys = opts.sort.clone();
        if opts.forest.is_some() {
            if keys.is_empty() {
                keys.push(SortKey { field: Field::Stime, descending: false });
            }
            keys.insert(0, SortKey { field: Field::Ppid, descending: false });
        }
        sort_rows(&mut rows, &keys, ctx);
        if let Some(forest) = opts.forest {
            rows = forest_order(rows, forest);
        }
    }
    let cols = &opts.columns;
    let layout = Layout::new(cols, opts.cols);
    let headed = !matches!(opts.heading, Some(Heading::None)) && cols.iter().any(|c| c.field.is_some() && !c.name.is_empty());
    let every = match opts.heading {
        Some(Heading::Every) => Some(opts.rows.unwrap_or(24).saturating_sub(1).max(1)),
        _ => None,
    };
    let mut out = String::new();
    for (i, row) in rows.iter().enumerate() {
        if headed && (i == 0 || every.is_some_and(|n| i % n == 0)) {
            out.push_str(&layout.line(cols, None, ctx));
        }
        out.push_str(&layout.line(cols, Some(row), ctx));
    }
    if rows.is_empty() {
        return Err(Failure::NothingListed);
    }
    Ok(out)
}

fn sort_rows(rows: &mut [Row<'_>], keys: &[SortKey], ctx: &Ctx) {
    rows.sort_by(|a, b| {
        for k in keys {
            let ord = match (number(k.field, a.task, ctx), number(k.field, b.task, ctx)) {
                (Some(x), Some(y)) => x.cmp(&y),
                _ => value(k.field, a, ctx, usize::MAX).cmp(&value(k.field, b, ctx, usize::MAX)),
            };
            let ord = if k.descending { ord.reverse() } else { ord };
            if ord.is_ne() {
                return ord;
            }
        }
        std::cmp::Ordering::Equal
    });
}

/// procps's `show_forest`: the trees in reverse order of the sorted rows,
/// each process followed by its children, PID 1's at its own level but for
/// `-H`, with `+`/`L` marking a child and `|`/` ` the levels above it.
fn forest_order(rows: Vec<Row<'_>>, forest: Forest) -> Vec<Row<'_>> {
    fn show<'a>(i: usize, rows: &[Row<'a>], level: usize, sibling: bool, prefix: &mut Vec<u8>, forest: Forest, out: &mut Vec<Row<'a>>) {
        if level > 0 {
            prefix.truncate(level - 1);
            prefix.push(if sibling { b'+' } else { b'L' });
        }
        prefix.truncate(level);
        out.push(Row { task: rows[i].task, prefix: String::from_utf8_lossy(prefix).into_owned(), blank: None });
        let me = rows[i].task.tgid;
        let Some(first) = rows.iter().position(|r| r.task.ppid == me) else { return };
        if level > 0 {
            prefix[level - 1] = if sibling { b'|' } else { b' ' };
        }
        let mut j = first;
        while j < rows.len() {
            let more = rows.get(j + 1).is_some_and(|r| r.task.ppid == me);
            let next_level = if me == 1 && forest != Forest::Unix { level } else { (level + 1).min(MAX_FOREST_LEVEL) };
            show(j, rows, next_level, more, prefix, forest, out);
            prefix.truncate(level);
            if !more {
                break;
            }
            j += 1;
        }
    }
    const MAX_FOREST_LEVEL: usize = 99;
    let mut out = Vec::with_capacity(rows.len());
    for i in (0..rows.len()).rev() {
        if !rows.iter().any(|r| r.task.tgid == rows[i].task.ppid) {
            let mut prefix = Vec::new();
            show(i, &rows, 0, false, &mut prefix, forest, &mut out);
        }
    }
    out
}

const OUTBUF_SIZE: usize = 2 * 64 * 1024;
const SPACE_AMOUNT: isize = 144;

/// procps's column layout: where each column starts, what fits in the last
/// one, and whether signal masks get their full width.
struct Layout {
    active_cols: usize,
    wide_signals: bool,
}

impl Layout {
    fn new(cols: &[Column], screen: Option<usize>) -> Layout {
        let screen = screen.unwrap_or(OUTBUF_SIZE);
        let mut total = 0;
        let mut was_normal = 0;
        let mut sigs = 0;
        for (i, c) in cols.iter().enumerate() {
            let last = i + 1 == cols.len();
            match (c.field, c.just) {
                (None, _) => {
                    total += c.width;
                    was_normal = 0;
                }
                (_, Just::Unlimited) => {
                    total += if last { 3 } else { c.width } + was_normal;
                    was_normal = 1;
                }
                (_, Just::Signal) => {
                    sigs += 1;
                    total += c.width + was_normal;
                    was_normal = 1;
                }
                _ => {
                    total += c.width + was_normal;
                    was_normal = 1;
                }
            }
        }
        let mut active_cols = screen;
        let mut i = 1;
        while active_cols < total && screen * i < OUTBUF_SIZE / 2 {
            i += 1;
            active_cols = screen * i;
        }
        Layout { active_cols, wide_signals: total + sigs * 7 <= active_cols }
    }

    /// procps's `show_one_proc`: one row, or the heading when `row` is None.
    fn line(&self, cols: &[Column], row: Option<&Row<'_>>, ctx: &Ctx) -> String {
        let (mut correct, mut actual, mut dospace) = (0isize, 0isize, 0isize);
        let active = self.active_cols as isize;
        let mut out = String::new();
        for (i, c) in cols.iter().enumerate() {
            let last = i + 1 == cols.len();
            let mut legit = 0isize;
            let (max_rightward, tmpspace) = if !last {
                (c.width as isize, 0)
            } else {
                let tmp = correct - actual;
                if tmp < 1 { (active - actual - dospace, dospace) } else { (active - correct.max(actual), tmp) }
            };
            let max_rightward = max_rightward.clamp(0, OUTBUF_SIZE as isize - 1) as usize;
            let mut text = match (row, c.field) {
                (Some(r), Some(_)) if r.blank == Some(c.class) => "-".to_owned(),
                (Some(r), Some(field)) => self.cell(field, r, ctx, max_rightward),
                _ => c.name.clone(),
            };
            let amount = text.chars().count() as isize;
            let leftpad = match c.just {
                _ if c.field.is_none() => 0,
                Just::Left => 0,
                Just::Right => (c.width as isize - amount).max(0),
                Just::Signal => {
                    if self.wide_signals {
                        legit = 7;
                        (16 - amount).max(0)
                    } else {
                        (8 - amount).max(0)
                    }
                }
                Just::User => {
                    if ctx.numeric { (c.width as isize - amount).max(0) } else { 0 }
                }
                Just::Wchan | Just::Unlimited => {
                    if active - actual - tmpspace < 1 {
                        text = text.chars().take(1).collect();
                    }
                    0
                }
            };
            let mut space = correct - actual + leftpad;
            if space < 1 {
                space = dospace;
            }
            space = space.min(SPACE_AMOUNT);
            out.push_str(&" ".repeat(space.max(0) as usize));
            out.push_str(&text);
            if last {
                out.push('\n');
                break;
            }
            actual += space + text.chars().count() as isize;
            correct += c.width as isize + legit;
            if c.field.is_some() && cols[i + 1].field.is_some() {
                correct += 1;
                dospace = 1;
            } else {
                dospace = 0;
            }
        }
        out
    }

    fn cell(&self, field: Field, row: &Row<'_>, ctx: &Ctx, max_rightward: usize) -> String {
        match field {
            Field::Sig(s) => signal_mask(&row.task.sigs[sig_index(s)], self.wide_signals),
            _ => value(field, row, ctx, max_rightward),
        }
    }
}

fn sig_index(s: Sig) -> usize {
    match s {
        Sig::SharedPending => 0,
        Sig::Pending => 1,
        Sig::Blocked => 2,
        Sig::Ignored => 3,
        Sig::Caught => 4,
    }
}

fn signal_mask(sig: &str, wide: bool) -> String {
    let len = sig.len();
    if wide {
        return if len > 8 { sig.to_owned() } else { format!("00000000{sig}") };
    }
    let significant = len - sig.bytes().take_while(|b| *b == b'0').count();
    if significant > 8 {
        return format!("<{}", &sig[len - 8..]);
    }
    if len < 8 {
        return format!("{}{sig}", &"00000000"[len..]);
    }
    sig[len - 8..].to_owned()
}

/// procps's `escape_str` in the C locale: anything not printable ASCII as
/// `?`, cut to `cells`.
fn escaped(text: &[u8], cells: usize) -> String {
    text.iter().take(cells).map(|b| if (0x20..0x7f).contains(b) { *b as char } else { '?' }).collect()
}

fn forest_text(prefix: &str, forest: Option<Forest>, rightward: &mut usize) -> String {
    let mut out = String::new();
    let step = if forest == Some(Forest::Unix) { 2 } else { 4 };
    for c in prefix.chars() {
        if *rightward < step {
            break;
        }
        out.push_str(match (forest, c) {
            (Some(Forest::Unix), _) => "  ",
            (_, ' ') => "    ",
            (_, 'L' | '+') => " \\_ ",
            _ => " |  ",
        });
        *rightward -= step;
    }
    out
}

fn cmdline_text(t: &Task) -> Vec<u8> {
    let mut c = t.cmdline.clone();
    while c.last() == Some(&0) {
        c.pop();
    }
    if c.is_empty() {
        let mut v = [b"[", &t.comm[..], b"]"].concat();
        if t.state == b'Z' {
            v.extend_from_slice(b" <defunct>");
        }
        return v;
    }
    c.iter().map(|b| if *b == 0 { b' ' } else { *b }).collect()
}

fn read_trim(path: String) -> Option<String> {
    fs::read_to_string(path).ok().map(|s| s.trim().to_owned())
}

fn environ_text(t: &Task) -> Option<Vec<u8>> {
    let mut e = fs::read(format!("{}/environ", t.process_dir())).ok()?;
    while e.last() == Some(&0) {
        e.pop();
    }
    Some(e.iter().map(|b| if *b == 0 { b' ' } else { *b }).collect())
}

/// The command text: arguments or name, after the forest prefix and, with
/// `e`, the environment.
fn command(row: &Row<'_>, ctx: &Ctx, rightward: usize, use_cmdline: bool) -> String {
    let t = row.task;
    let mut rightward = rightward;
    let mut out = forest_text(&row.prefix, ctx.forest, &mut rightward);
    let body = if use_cmdline {
        cmdline_text(t)
    } else {
        let mut v = t.comm.clone();
        if t.state == b'Z' {
            v.extend_from_slice(b" <defunct>");
        }
        v
    };
    let shown = escaped(&body, rightward);
    rightward -= shown.len();
    out.push_str(&shown);
    if ctx.bsd_e && rightward > 1
        && let Some(env) = environ_text(t)
    {
        out.push(' ');
        out.push_str(&escaped(&env, rightward - 1));
    }
    out
}

fn name_or_number(name: Option<&str>, id: u32, ctx: &Ctx, max_rightward: usize) -> String {
    if !ctx.numeric
        && let Some(name) = name
    {
        let shown = escaped(name.as_bytes(), OUTBUF_SIZE);
        if shown.len() <= max_rightward {
            return shown;
        }
        if max_rightward >= 1 {
            return format!("{}+", &shown[..max_rightward - 1]);
        }
    }
    id.to_string()
}

fn clock(t: u64, days: bool) -> String {
    let (dd, hh, mm, ss) = (t / 86_400, t / 3600 % 24, t / 60 % 60, t % 60);
    let mut out = String::new();
    if dd > 0 {
        out.push_str(&format!("{dd}-"));
    }
    if days || dd > 0 || hh > 0 {
        out.push_str(&format!("{hh:02}:"));
    }
    out.push_str(&format!("{mm:02}:{ss:02}"));
    out
}

struct Local {
    year: i32,
    yday: i32,
    month: usize,
    mday: i32,
    wday: usize,
    hour: i32,
    min: i32,
    sec: i32,
}

fn local(t: i64) -> Option<Local> {
    // SAFETY: libc::tm is plain old data; all zeroes is a valid value.
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    let secs = t as _;
    // SAFETY: localtime_r reads `secs` and writes only the tm it is given.
    if unsafe { libc::localtime_r(&secs, &mut tm) }.is_null() {
        return None;
    }
    Some(Local { year: tm.tm_year + 1900, yday: tm.tm_yday, month: tm.tm_mon.clamp(0, 11) as usize, mday: tm.tm_mday, wday: tm.tm_wday.clamp(0, 6) as usize, hour: tm.tm_hour, min: tm.tm_min, sec: tm.tm_sec })
}

const MONTHS: [&str; 12] = ["Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec"];
const DAYS: [&str; 7] = ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"];

/// C's `ctime` without its newline: `Sun Nov  9 18:08:42 2026`.
fn ctime(t: i64) -> String {
    match local(t) {
        Some(l) => format!("{} {} {:>2} {:02}:{:02}:{:02} {}", DAYS[l.wday], MONTHS[l.month], l.mday, l.hour, l.min, l.sec, l.year),
        None => "?".into(),
    }
}

fn ns_inode(t: &Task, ns: Ns) -> String {
    let name = match ns {
        Ns::Cgroup => "cgroup",
        Ns::Ipc => "ipc",
        Ns::Mnt => "mnt",
        Ns::Net => "net",
        Ns::Pid => "pid",
        Ns::Time => "time",
        Ns::User => "user",
        Ns::Uts => "uts",
    };
    fs::read_link(format!("{}/ns/{name}", t.process_dir()))
        .ok()
        .and_then(|l| l.to_str().and_then(|s| s.split_once('[')).map(|(_, n)| n.trim_end_matches(']').to_owned()))
        .unwrap_or_else(|| "-".into())
}

fn io_value(t: &Task, io: Io) -> String {
    let key = match io {
        Io::ReadBytes => "read_bytes",
        Io::ReadChars => "rchar",
        Io::ReadOps => "syscr",
        Io::WriteBytes => "write_bytes",
        Io::CancelledWriteBytes => "cancelled_write_bytes",
        Io::WriteChars => "wchar",
        Io::WriteOps => "syscw",
    };
    fs::read_to_string(format!("{}/io", t.dir)).ok().and_then(|s| s.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix(':').map(|v| v.trim().to_owned()))).unwrap_or_else(|| "0".into())
}

fn smaps_kib(t: &Task, keys: &[&str]) -> u64 {
    let text = fs::read_to_string(format!("{}/smaps_rollup", t.process_dir())).unwrap_or_default();
    keys.iter().map(|k| text.lines().find_map(|l| l.strip_prefix(k)?.strip_prefix(':')?.split_whitespace().next()?.parse::<u64>().ok()).unwrap_or(0)).sum()
}

fn tty_name(dev: u64) -> String {
    let (major, minor) = (libc::major(dev as libc::dev_t), libc::minor(dev as libc::dev_t));
    match (major, minor) {
        (0, 0) => "?".into(),
        (136..=143, m) => format!("pts/{}", (major - 136) * 256 + m),
        (4, m) if m < 64 => format!("tty{m}"),
        (4, m) => format!("ttyS{}", m - 64),
        (5, 0) => "tty".into(),
        (5, 1) => "console".into(),
        (5, 2) => "ptmx".into(),
        _ => "?".into(),
    }
}

fn policy_name(policy: i64) -> &'static str {
    match policy {
        0 => "TS",
        1 => "FF",
        2 => "RR",
        3 => "B",
        4 => "ISO",
        5 => "IDL",
        6 => "DLN",
        _ => "?",
    }
}

/// A field's sort order where it is a number.
fn number(field: Field, t: &Task, ctx: &Ctx) -> Option<i128> {
    Some(match field {
        Field::Tgid => t.tgid.into(),
        Field::Tid => t.tid.into(),
        Field::Ppid => t.ppid.into(),
        Field::Pgrp => t.pgrp.into(),
        Field::Sess => t.session.into(),
        Field::Tpgid => t.tpgid.into(),
        Field::Nlwp => t.nlwp.into(),
        Field::Uid(i) => t.uid[i].into(),
        Field::Gid(i) => t.gid[i].into(),
        Field::Pcpu | Field::C | Field::Cp => (ctx.utilization(t, ctx.cumulative) * 1000.0) as i128,
        Field::Pmem | Field::Rss => t.vm_rss.into(),
        Field::Vsz | Field::Sz => t.vm_size.into(),
        Field::DataStack => (t.vm_data + t.vm_stack).into(),
        Field::VsizeBytes => t.vsize.into(),
        Field::Time | Field::Times | Field::Bsdtime => (ctx.ticks(t) + if ctx.cumulative { t.cutime + t.cstime } else { 0 }).into(),
        Field::Etime | Field::Etimes | Field::Start | Field::Stime | Field::Bsdstart | Field::Lstart => t.start.into(),
        Field::Nice => t.nice.into(),
        Field::Pri | Field::Opri | Field::Priority => t.priority.into(),
        Field::Rtprio => t.rt_priority.into(),
        Field::Sched => t.policy.into(),
        Field::Psr => t.processor.into(),
        Field::Flag => t.flags.into(),
        Field::Majflt => t.majflt.into(),
        Field::Minflt => t.minflt.into(),
        Field::Tty => t.tty.into(),
        _ => return None,
    })
}

/// What `field` prints for `row`, in at most `max_rightward` cells where
/// procps cuts it.
fn value(field: Field, row: &Row<'_>, ctx: &Ctx, max_rightward: usize) -> String {
    let t = row.task;
    let children = ctx.cumulative;
    match field {
        Field::Tgid => t.tgid.to_string(),
        Field::Tid => t.tid.to_string(),
        Field::Ppid => t.ppid.to_string(),
        Field::Pgrp => t.pgrp.to_string(),
        Field::Sess => t.session.to_string(),
        Field::Tpgid => t.tpgid.to_string(),
        Field::Nlwp => t.nlwp.to_string(),
        Field::Uid(i) => t.uid[i].to_string(),
        Field::Gid(i) => t.gid[i].to_string(),
        Field::User(i) => name_or_number(ctx.accounts.user(t.uid[i]), t.uid[i], ctx, max_rightward),
        Field::Group(i) => name_or_number(ctx.accounts.group(t.gid[i]), t.gid[i], ctx, max_rightward),
        Field::Supgid => escaped(t.groups.iter().map(u32::to_string).collect::<Vec<_>>().join(",").as_bytes(), max_rightward),
        Field::Supgrp => escaped(t.groups.iter().map(|g| ctx.accounts.group(*g).map_or_else(|| g.to_string(), str::to_owned)).collect::<Vec<_>>().join(",").as_bytes(), max_rightward),
        Field::Args => command(row, ctx, max_rightward, !ctx.bsd_c),
        Field::Comm => command(row, ctx, max_rightward, ctx.unix_f),
        Field::Fname => {
            let mut rightward = max_rightward;
            let mut out = forest_text(&row.prefix, ctx.forest, &mut rightward);
            out.push_str(&escaped(&t.comm, rightward.min(8)));
            out
        }
        Field::Exe => escaped(fs::read_link(format!("{}/exe", t.process_dir())).map(|p| p.to_string_lossy().into_owned()).unwrap_or_else(|_| "-".into()).as_bytes(), max_rightward),
        Field::Cgroup => escaped(fs::read_to_string(format!("{}/cgroup", t.process_dir())).map(|c| c.lines().collect::<Vec<_>>().join(",")).unwrap_or_else(|_| "-".into()).as_bytes(), max_rightward),
        Field::Environ => environ_text(t).map(|e| escaped(&e, max_rightward)).unwrap_or_default(),
        Field::Label => read_trim(format!("{}/attr/current", t.process_dir())).filter(|l| !l.is_empty()).unwrap_or_else(|| "-".into()),
        Field::Pcpu => {
            let pcpu = (ctx.utilization(t, children) * 10.0) as u64;
            if pcpu > 999 { (pcpu / 10).to_string() } else { format!("{}.{}", pcpu / 10, pcpu % 10) }
        }
        Field::C => (ctx.utilization(t, children) as u64).min(99).to_string(),
        Field::Cp => ((ctx.utilization(t, children) * 10.0) as u64).min(999).to_string(),
        Field::Pmem => {
            let pmem = (t.vm_rss * 1000 / ctx.mem_total).min(999);
            format!("{}.{}", pmem / 10, pmem % 10)
        }
        Field::Rss => t.vm_rss.to_string(),
        Field::Vsz => t.vm_size.to_string(),
        Field::Sz => (t.vm_size / ctx.page_kib.max(1)).to_string(),
        Field::DataStack => (t.vm_data + t.vm_stack).to_string(),
        Field::VsizeBytes => t.vsize.to_string(),
        Field::Trs => (if t.vsize != 0 { t.end_code.saturating_sub(t.start_code) >> 10 } else { 0 }).to_string(),
        Field::Drs => (if t.vsize != 0 { (t.vsize + t.start_code).saturating_sub(t.end_code) >> 10 } else { 0 }).to_string(),
        Field::Stat => {
            let mut s = String::from(t.state as char);
            if t.nice < 0 {
                s.push('<');
            }
            if t.nice > 0 {
                s.push('N');
            }
            if t.vm_lock != 0 {
                s.push('L');
            }
            if t.session == t.tgid {
                s.push('s');
            }
            if t.nlwp > 1 {
                s.push('l');
            }
            if t.pgrp == t.tpgid {
                s.push('+');
            }
            s
        }
        Field::State => (t.state as char).to_string(),
        Field::Tty => tty_name(t.tty),
        Field::Time => clock(ctx.ticks(t) / ctx.hz as u64, true),
        Field::Times => (ctx.ticks(t) / ctx.hz as u64).to_string(),
        Field::Bsdtime => {
            let secs = (ctx.ticks(t) + if children { t.cutime + t.cstime } else { 0 }) / ctx.hz as u64;
            format!("{:>3}:{:02}", secs / 60, secs % 60)
        }
        Field::Etime => clock(ctx.elapsed(t), false),
        Field::Etimes => ctx.elapsed(t).to_string(),
        Field::Start => {
            let started = ctx.started(t);
            let mut chars: Vec<char> = ctime(started).chars().collect();
            if chars.get(8) == Some(&' ') {
                chars[8] = '0';
            }
            let text: String = chars.into_iter().collect();
            if started + 86_400 > ctx.now { text.get(11..19).unwrap_or("?").to_owned() } else { format!("  {}", text.get(4..10).unwrap_or("?")) }
        }
        Field::Stime => {
            let (Some(now), Some(then)) = (local(ctx.now), local(ctx.started(t))) else { return String::new() };
            if now.year != then.year {
                then.year.to_string()
            } else if now.yday != then.yday {
                format!("{}{:02}", MONTHS[then.month], then.mday)
            } else {
                format!("{:02}:{:02}", then.hour, then.min)
            }
        }
        Field::Bsdstart => {
            let started = ctx.started(t);
            let text = ctime(started);
            let shown = if ctx.now - started > 86_400 { text.get(4..10) } else { text.get(10..16) };
            shown.unwrap_or("?").to_owned()
        }
        Field::Lstart => match local(ctx.started(t)) {
            Some(l) => format!("{} {} {:>2} {:02}:{:02}:{:02} {}", DAYS[l.wday], MONTHS[l.month], l.mday, l.hour, l.min, l.sec, l.year),
            None => String::new(),
        },
        Field::Nice => if matches!(t.policy, 0 | 3 | -1) { t.nice.to_string() } else { "-".into() },
        Field::Pri => (39 - t.priority).to_string(),
        Field::Opri => (60 + t.priority).to_string(),
        Field::Priority => t.priority.to_string(),
        Field::Rtprio => if matches!(t.policy, 0 | -1) { "-".into() } else { t.rt_priority.to_string() },
        Field::Policy => policy_name(t.policy).into(),
        Field::Sched => if t.policy == -1 { "-".into() } else { t.policy.to_string() },
        Field::Psr => t.processor.to_string(),
        Field::Flag => format!("{:o}", (t.flags >> 6) & 7),
        Field::Wchan => {
            let w = read_trim(format!("{}/wchan", t.dir)).filter(|w| !w.is_empty() && w != "0").unwrap_or_else(|| "-".into());
            w.chars().take(max_rightward).collect()
        }
        Field::Majflt => (if children { t.majflt + t.cmajflt } else { t.majflt }).to_string(),
        Field::Minflt => (if children { t.minflt + t.cminflt } else { t.minflt }).to_string(),
        Field::Ns(ns) => ns_inode(t, ns),
        Field::Oom => read_trim(format!("{}/oom_score", t.dir)).unwrap_or_else(|| "0".into()),
        Field::OomAdj => read_trim(format!("{}/oom_adj", t.dir)).unwrap_or_else(|| "0".into()),
        Field::Fds => fs::read_dir(format!("{}/fd", t.process_dir())).map(|d| d.count().to_string()).unwrap_or_else(|_| "-1".into()),
        Field::Sig(s) => signal_mask(&t.sigs[sig_index(s)], true),
        Field::Stackp => format!("{:016x}", t.start_stack),
        Field::Esp => format!("{:016x}", t.esp),
        Field::Eip => format!("{:016x}", t.eip),
        Field::Lim => if t.rsslim == u64::MAX { "xx".into() } else { format!("{:>5}", t.rsslim >> 10) },
        Field::Docker => docker_id(t).unwrap_or_else(|| "-".into()),
        Field::Pss => smaps_kib(t, &["Pss"]).to_string(),
        Field::Uss => smaps_kib(t, &["Private_Clean", "Private_Dirty"]).to_string(),
        Field::Io(io) => io_value(t, io),
        Field::Nop => "-".into(),
    }
}

/// libproc2's Docker ID: the first 12 of the 64 hex digits that follow
/// `docker-` or `/docker/` in the process's cgroup.
fn docker_id(t: &Task) -> Option<String> {
    let cgroup = fs::read_to_string(format!("{}/cgroup", t.process_dir())).ok()?;
    ["docker-", "/docker/"].iter().find_map(|mark| {
        let (_, after) = cgroup.split_once(mark)?;
        let id = after.get(..64)?;
        id.bytes().all(|b| b.is_ascii_hexdigit()).then(|| id[..12].to_owned())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn heading(argv: &[&str]) -> String {
        let opts = Opts::parse(argv, false).or_else(|_| Opts::parse(argv, true)).unwrap();
        opts.columns.iter().map(|c| c.name.as_str()).collect::<Vec<_>>().join(" ")
    }

    #[test]
    fn formats_have_procps_columns() {
        let cases = [
            (&[][..], "PID TTY TIME CMD"),
            (&["-f"], "UID PID PPID C STIME TTY TIME CMD"),
            (&["-ef"], "UID PID PPID C STIME TTY TIME CMD"),
            (&["-F"], "UID PID PPID C SZ RSS PSR STIME TTY TIME CMD"),
            (&["-l"], "F S UID PID PPID C PRI NI ADDR SZ WCHAN TTY TIME CMD"),
            (&["-j"], "PID PGID SID TTY TIME CMD"),
            (&["-lf"], "F S UID PID PPID C PRI NI ADDR SZ WCHAN STIME TTY TIME CMD"),
            (&["-ly"], "S UID PID PPID C PRI NI RSS SZ WCHAN TTY TIME CMD"),
            (&["-fj"], "UID PID PPID PGID SID C STIME TTY TIME CMD"),
            (&["-c"], "PID CLS PRI TTY TIME CMD"),
            (&["-cf"], "UID PID PPID CLS PRI STIME TTY TIME CMD"),
            (&["-L"], "PID LWP TTY TIME CMD"),
            (&["-Lf"], "UID PID PPID LWP C NLWP STIME TTY TIME CMD"),
            (&["-T"], "PID SPID TTY TIME CMD"),
            (&["-Tf"], "UID PID SPID PPID C STIME TTY TIME CMD"),
            (&["-m"], "PID TTY TIME CMD"),
            (&["-O", "tty"], "PID TT S TTY TIME COMMAND"),
            (&["u"], "USER PID %CPU %MEM VSZ RSS TTY STAT START TIME COMMAND"),
            (&["aux"], "USER PID %CPU %MEM VSZ RSS TTY STAT START TIME COMMAND"),
            (&["-aux"], "USER PID %CPU %MEM VSZ RSS TTY STAT START TIME COMMAND"),
            (&["v"], "PID TTY STAT TIME MAJFL TRS DRS RSS %MEM COMMAND"),
            (&["j"], "PPID PID PGID SID TTY TPGID STAT UID TIME COMMAND"),
            (&["l"], "F UID PID PPID PRI NI VSZ RSS WCHAN STAT TTY TIME COMMAND"),
            (&["s"], "UID PID PENDING BLOCKED IGNORED CAUGHT STAT TTY TIME COMMAND"),
            (&["X"], "PID STACKP ESP EIP TMOUT ALARM STAT TTY TIME COMMAND"),
            (&["axf"], "PID TTY STAT TIME COMMAND"),
            (&["-n"], "PID TTY STAT TIME COMMAND"),
            (&["-M"], "LABEL PID TTY TIME CMD"),
            (&["Z"], "LABEL PID TTY STAT TIME COMMAND"),
            (&["-o", "pid=X", "-o", "comm=Y"], "X Y"),
            (&["-o", "pid:3,comm:4"], "PID COMMAND"),
            (&["-o", "pid,comm="], "PID "),
        ];
        for (argv, want) in cases {
            assert_eq!(heading(argv), want, "ps {argv:?}");
        }
    }

    #[test]
    fn errors_are_procps_words() {
        let failed = |argv: &[&str]| run(argv).unwrap_err();
        let said = |s: &str| Failure::Said(s.to_owned());
        assert_eq!(failed(&["-Q"]), said("error: unsupported SysV option"));
        assert_eq!(failed(&["Q"]), said("error: unsupported option (BSD syntax)"));
        assert_eq!(failed(&["--bogus"]), said("error: unknown gnu long option"));
        assert_eq!(failed(&["-o", "bogus"]), said("error: unknown user-defined format specifier \"bogus\""));
        assert_eq!(failed(&["-p"]), said("error: list of process IDs must follow -p"));
        assert_eq!(failed(&["-p", "x"]), said("error: process ID list syntax error"));
        assert_eq!(failed(&["-p", "0"]), said("error: process ID out of range"));
        assert_eq!(failed(&["-f", "u"]), said("error: conflicting format options"));
        assert_eq!(failed(&["u", "-o", "pid"]), said("error: conflicting format options"));
        assert_eq!(failed(&["-o"]), said("error: format specification must follow -o"));
        assert_eq!(failed(&["-o", ","]), said("error: improper format list"));
        assert_eq!(failed(&["-o", "pid,,comm"]), said("error: improper format list"));
        assert_eq!(failed(&["k"]), said("error: long sort specification must follow 'k'"));
        assert_eq!(failed(&["--sort"]), said("error: long sort specification must follow --sort"));
        assert_eq!(failed(&["--sort=bogus"]), said("error: unknown sort specifier"));
        assert_eq!(failed(&["-C"]), said("error: list of command names must follow -C"));
        assert_eq!(failed(&["-y"]), said("error: modifier -y without format -l makes no sense"));
        assert_eq!(failed(&["aux", "", ""]), said("error: garbage option"));
        assert_eq!(failed(&["-o", "pid,comm=my", "title"]), said("error: TTY could not be found"));
        assert_eq!(failed(&["-q", "1", "f"]), said("q/-q/--quick-pid cannot be used together with forest type listings."));
        assert_eq!(failed(&["-q", "1", "--sort=pid"]), said("q/-q,--quick-pid cannot be used together with sort options."));
        assert_eq!(failed(&["-q", "1", "-p", "2"]), said("q/-q/--quick-pid cannot be combined with other selection options."));
        assert_eq!(failed(&["-q", "1", "-N"]), said("q/-q/--quick-pid cannot be used together with negation switches."));
        assert_eq!(failed(&["-q1", "-q2"]), said("q/-q/--quick-pid can only be used once."));
        assert_eq!(failed(&["-o", "seat"]), said("error: format specifier \"seat\" is not supported by ctrs"));
        assert_eq!(failed(&["-o", "pid,comm=my title"]), said("error: unknown user-defined format specifier \"title\""));
        assert_eq!(failed(&["-eV"]), said("error: the option is exclusive: -V"));
    }

    #[test]
    fn moby_keeps_the_containers_rows_and_their_threads() {
        let out = "    PID TTY      STAT   TIME COMMAND\n      1 ?        Ss     0:00 init\n     10 ?        -      0:00 sleep 30\n      -   -      Ss     0:00 -\n      2 ?        S      0:00 other\n      -   -      S      0:00 -\n";
        assert_eq!(moby_rows(out, &[10]).unwrap(), ["PID\tTTY\tSTAT\tTIME\tCOMMAND", "10\t?\t-\t0:00\tsleep 30", "-\t-\tSs\t0:00\t-"]);
        assert_eq!(moby_rows("  1 ?\n", &[1]).unwrap_err(), "Couldn't find PID field in ps output");
        assert_eq!(moby_rows("COMMAND PID\npython3 -c import 7\n", &[7]).unwrap_err(), "Unexpected pid '-c': strconv.Atoi: parsing \"-c\": invalid syntax");
        assert_eq!(moby_rows("PID\n", &[7]).unwrap(), ["PID"], "nothing of the container's");
    }

    #[test]
    fn selection_follows_procps_bits() {
        let task = |euid: u32, tty: u64, leader: bool| Task { tgid: 5, session: if leader { 5 } else { 1 }, tty, uid: [euid; 4], ..Task::default() };
        let picks = |argv: &[&str], t: &Task| wanted(&Opts::parse(argv, false).or_else(|_| Opts::parse(argv, true)).unwrap(), t);
        let daemon = task(0, 0, true);
        let other_on_tty = task(1000, 0x8800, false);
        assert!(picks(&[], &daemon), "root without a terminal, as this ps runs");
        assert!(!picks(&[], &other_on_tty));
        assert!(picks(&["-e"], &other_on_tty));
        assert!(picks(&["a"], &other_on_tty), "a: any user's, with a terminal");
        assert!(!picks(&["a"], &daemon));
        assert!(picks(&["x"], &daemon), "x: ours, terminal or not");
        assert!(picks(&["ax"], &other_on_tty) && picks(&["ax"], &daemon));
        assert!(!picks(&["-a"], &task(0, 0x8800, true)), "-a leaves session leaders out");
        assert!(picks(&["-u", "1000"], &other_on_tty) && !picks(&["-u", "1000"], &daemon));
        assert!(picks(&["-N", "-u", "1000"], &daemon));
    }

    #[test]
    fn values_are_procps_text() {
        assert_eq!(clock(0, true), "00:00:00");
        assert_eq!(clock(90_061, true), "1-01:01:01");
        assert_eq!(clock(162, false), "02:42");
        assert_eq!(clock(2 * 3600 + 3, false), "02:00:03");
        assert_eq!(signal_mask("0000000200000000", true), "0000000200000000");
        assert_eq!(signal_mask("0000000200000000", false), "<00000000");
        assert_eq!(signal_mask("0000000000001000", false), "00001000");
        assert_eq!(tty_name(0), "?");
        assert_eq!(tty_name(libc::makedev(136, 3) as u64), "pts/3");
        let accounts = Accounts { users: vec![(0, "root".into()), (1000, "verylongusername".into())], groups: Vec::new() };
        let ctx = Ctx { hz: 100.0, page_kib: 4, boot: 0, uptime: 0.0, now: 0, mem_total: 1, accounts, numeric: false, bsd_c: false, bsd_e: false, unix_f: false, cumulative: false, forest: None };
        assert_eq!(name_or_number(ctx.accounts.user(1000), 1000, &ctx, 8), "verylon+");
        assert_eq!(name_or_number(ctx.accounts.user(1000), 1000, &ctx, OUTBUF_SIZE), "verylongusername");
        assert_eq!(name_or_number(ctx.accounts.user(65534), 65534, &ctx, 8), "65534");
        let t = Task { comm: b"python3".to_vec(), cmdline: b"python3\0-c\0import threading\0".to_vec(), ..Task::default() };
        let row = Row { task: &t, prefix: "L".into(), blank: None };
        assert_eq!(command(&row, &Ctx { forest: Some(Forest::Bsd), ..ctx }, 27, true), " \\_ python3 -c import threa");
    }

    fn quiet_ctx() -> Ctx {
        let accounts = Accounts { users: vec![(0, "root".into())], groups: vec![(0, "root".into())] };
        Ctx { hz: 100.0, page_kib: 4, boot: 0, uptime: 0.0, now: 0, mem_total: 1, accounts, numeric: false, bsd_c: false, bsd_e: false, unix_f: false, cumulative: false, forest: None }
    }

    #[test]
    fn rows_are_laid_out_and_cut_as_procps_lays_them_out() {
        let t = Task { tgid: 1, tid: 1, session: 1, pgrp: 1, tpgid: -1, state: b'S', comm: b"tini-static".to_vec(), cmdline: b"/sbin/tini-static\0--\0/usr/local/sbin/devbox-init\0".to_vec(), sigs: Default::default(), ..Task::default() };
        let t = Task { sigs: ["0000000000000000".into(), String::new(), "0000000000000000".into(), String::new(), String::new()], ..t };
        let lines = |argv: &[&str]| {
            let o = Opts::parse(argv, false).unwrap();
            let layout = Layout::new(&o.columns, o.cols);
            let row = Row { task: &t, prefix: String::new(), blank: None };
            [layout.line(&o.columns, None, &quiet_ctx()), layout.line(&o.columns, Some(&row), &quiet_ctx())]
        };
        assert_eq!(lines(&["-o", "comm,args", "--cols", "20"]), ["COMMAND         COMMAND\n", "tini-static     /sbi\n"]);
        assert_eq!(lines(&["-o", "comm,args", "--cols", "12"]), ["COMMAND         COMMAND\n", "tini-static     /sbin/ti\n"]);
        assert_eq!(lines(&["-o", "%c%a"]), ["COMMAND         COMMAND\n", "tini-static     /sbin/tini-static -- /usr/local/sbin/devbox-init\n"]);
        assert_eq!(lines(&["-o", "user=WHO,stat,blocked,comm"]), ["WHO      STAT          BLOCKED COMMAND\n", "root     Ss   0000000000000000 tini-static\n"]);
    }

    #[test]
    fn forest_puts_children_under_parents_and_pid_1s_beside_it() {
        let t = |tgid: i32, ppid: i32| Task { tgid, ppid, ..Task::default() };
        let tasks = [t(1, 0), t(2, 0), t(7, 1), t(8, 7), t(9, 7), t(10, 2)];
        let rows: Vec<Row<'_>> = tasks.iter().map(|t| Row { task: t, prefix: String::new(), blank: None }).collect();
        let shown: Vec<(i32, String)> = forest_order(rows, Forest::Bsd).iter().map(|r| (r.task.tgid, r.prefix.clone())).collect();
        assert_eq!(shown, [(2, "".into()), (10, "L".into()), (1, "".into()), (7, "".into()), (8, "+".into()), (9, "L".into())]);
    }

    #[test]
    fn this_process_is_listed_by_quick_pid() {
        let me = std::process::id() as i32;
        let out = run(&["-o", "pid,comm", &format!("-q{me}")]).unwrap();
        let mut lines = out.lines();
        assert_eq!(lines.next().unwrap().split_whitespace().collect::<Vec<_>>(), ["PID", "COMMAND"]);
        assert_eq!(lines.next().unwrap().split_whitespace().next().unwrap(), me.to_string());
        let top = docker_top(&[me], &["-ef"]).unwrap();
        assert_eq!(top[0], "UID\tPID\tPPID\tC\tSTIME\tTTY\tTIME\tCMD");
        assert_eq!(top[1].split('\t').nth(1).unwrap(), me.to_string());
        assert_eq!(docker_top(&[me], &["-u", "99999"]).unwrap_err(), "ps: exit status 1");
    }
}
