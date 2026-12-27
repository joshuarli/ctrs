//! Go's `regexp.MatchString`, for the `name` filters of the lists: what a
//! client writes there is a regular expression to Docker. It reads the part
//! of Go's syntax that fits a name: characters, `.`, classes with ranges,
//! `\d \w \s` and `[[:alpha:]]`, `^ $ \A \z \b \B`, groups, `|`, `* + ?
//! {n,m}` and a leading `(?i)`. Every state is followed at once, as in Go,
//! so no pattern takes longer than its length times the name's.

/// Go's own limit for `{n,m}`.
const MAX_REPEAT: usize = 1000;
/// How many parts are written out at most. No name needs more; a nest of
/// repeats could ask for any number.
const MAX_PARTS: usize = 20_000;
/// How deep groups may nest: each level takes a stack frame.
const MAX_DEPTH: usize = 100;

#[derive(Debug, Clone)]
enum Node {
    Set { ranges: Vec<(char, char)>, negated: bool },
    Start,
    End,
    WordEdge(bool),
    Sequence(Vec<Node>),
    Either(Vec<Node>),
    Repeat { node: Box<Node>, min: usize, max: Option<usize> },
}

#[derive(Debug)]
enum Step {
    Set { ranges: Vec<(char, char)>, negated: bool },
    Start,
    End,
    WordEdge(bool),
    Split(usize, usize),
    Jump(usize),
    Match,
}

/// Whether `pattern` matches anywhere in `text`; None for a pattern that Go
/// refuses, or that this doesn't read.
pub fn matches(pattern: &str, text: &str) -> Option<bool> {
    let (pattern, fold) = pattern.strip_prefix("(?i)").map_or((pattern, false), |p| (p, true));
    let mut parser = Parser { rest: pattern, depth: 0 };
    let node = parser.either()?;
    if !parser.rest.is_empty() {
        return None;
    }
    let mut program = Vec::new();
    let mut left = MAX_PARTS;
    compile(&node, &mut program, &mut left)?;
    program.push(Step::Match);
    Some(run(&program, text, fold))
}

struct Parser<'a> {
    rest: &'a str,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn next(&mut self) -> Option<char> {
        let c = self.rest.chars().next()?;
        self.rest = &self.rest[c.len_utf8()..];
        Some(c)
    }

    fn take(&mut self, want: &str) -> bool {
        let rest = self.rest.strip_prefix(want);
        self.rest = rest.unwrap_or(self.rest);
        rest.is_some()
    }

    fn either(&mut self) -> Option<Node> {
        let mut arms = vec![self.sequence()?];
        while self.take("|") {
            arms.push(self.sequence()?);
        }
        Some(if arms.len() == 1 { arms.remove(0) } else { Node::Either(arms) })
    }

    fn sequence(&mut self) -> Option<Node> {
        let mut out = Vec::new();
        while !self.rest.is_empty() && !self.rest.starts_with(['|', ')']) {
            let atom = self.atom()?;
            out.push(self.repeated(atom)?);
        }
        Some(Node::Sequence(out))
    }

    fn atom(&mut self) -> Option<Node> {
        if self.counts().is_some() {
            return None;
        }
        Some(match self.next()? {
            '.' => Node::Set { ranges: vec![('\n', '\n')], negated: true },
            '^' => Node::Start,
            '$' => Node::End,
            '[' => self.class()?,
            '(' => {
                if !self.take("?:") && self.rest.starts_with('?') {
                    return None;
                }
                self.depth += 1;
                if self.depth > MAX_DEPTH {
                    return None;
                }
                let inner = self.either()?;
                self.depth -= 1;
                if !self.take(")") {
                    return None;
                }
                inner
            }
            '*' | '+' | '?' => return None,
            '\\' => match self.next()? {
                'A' => Node::Start,
                'z' => Node::End,
                'b' => Node::WordEdge(true),
                'B' => Node::WordEdge(false),
                c => {
                    let (ranges, negated) = escaped(c)?;
                    Node::Set { ranges, negated }
                }
            },
            c => Node::Set { ranges: vec![(c, c)], negated: false },
        })
    }

    /// The `{n}`, `{n,}` or `{n,m}` that stands here, and what follows it.
    fn counts(&self) -> Option<(usize, Option<usize>, &'a str)> {
        let (counts, rest) = self.rest.strip_prefix('{')?.split_once('}')?;
        let number = |s: &str| if s.bytes().all(|b| b.is_ascii_digit()) { s.parse().ok() } else { None };
        let (min, max) = match counts.split_once(',') {
            None => (number(counts)?, Some(number(counts)?)),
            Some((min, "")) => (number(min)?, None),
            Some((min, max)) => (number(min)?, Some(number(max)?)),
        };
        Some((min, max, rest))
    }

    /// The repeat after an atom, if one is there. As in Go, one repeat
    /// can't be repeated, and a `{` that starts none is a character.
    fn repeated(&mut self, atom: Node) -> Option<Node> {
        let (min, max) = if self.take("*") {
            (0, None)
        } else if self.take("+") {
            (1, None)
        } else if self.take("?") {
            (0, Some(1))
        } else if let Some((min, max, rest)) = self.counts() {
            self.rest = rest;
            if min > MAX_REPEAT || max.is_some_and(|m| m > MAX_REPEAT || m < min) {
                return None;
            }
            (min, max)
        } else {
            return Some(atom);
        };
        // Which match is found first makes no difference here.
        self.take("?");
        if self.rest.starts_with(['*', '+', '?']) || self.counts().is_some() {
            return None;
        }
        Some(Node::Repeat { node: Box::new(atom), min, max })
    }

    fn class(&mut self) -> Option<Node> {
        let negated = self.take("^");
        let mut ranges = Vec::new();
        let mut first = true;
        loop {
            if !first && self.take("]") {
                return Some(Node::Set { ranges, negated });
            }
            first = false;
            if let Some((name, rest)) = self.rest.strip_prefix("[:").and_then(|r| r.split_once(":]")) {
                let (name, not) = name.strip_prefix('^').map_or((name, false), |n| (n, true));
                let named = named_class(name)?;
                ranges.extend(if not { inverse(named) } else { named });
                self.rest = rest;
                continue;
            }
            let mut c = self.next()?;
            if c == '\\' {
                let (set, not) = escaped(self.next()?)?;
                match set.as_slice() {
                    [(lo, hi)] if lo == hi => c = *lo,
                    _ => {
                        ranges.extend(if not { inverse(set) } else { set });
                        continue;
                    }
                }
            }
            let mut end = c;
            if self.rest.starts_with('-') && !self.rest.starts_with("-]") {
                self.next();
                end = self.next()?;
                if end == '\\' {
                    match escaped(self.next()?)?.0.as_slice() {
                        [(lo, hi)] if lo == hi => end = *lo,
                        _ => return None,
                    }
                }
                if end < c {
                    return None;
                }
            }
            ranges.push((c, end));
        }
    }
}

/// What `\c` stands for, and whether it is everything but that.
fn escaped(c: char) -> Option<(Vec<(char, char)>, bool)> {
    let one = |c: char| Some((vec![(c, c)], false));
    match c {
        'd' | 'D' => Some((named_class("digit")?, c == 'D')),
        'w' | 'W' => Some((named_class("word")?, c == 'W')),
        's' | 'S' => Some((vec![('\t', '\n'), ('\x0c', '\r'), (' ', ' ')], c == 'S')),
        't' => one('\t'),
        'n' => one('\n'),
        'r' => one('\r'),
        'f' => one('\x0c'),
        'v' => one('\x0b'),
        'a' => one('\x07'),
        c if c.is_ascii_punctuation() => one(c),
        _ => None,
    }
}

fn named_class(name: &str) -> Option<Vec<(char, char)>> {
    Some(match name {
        "digit" => vec![('0', '9')],
        "lower" => vec![('a', 'z')],
        "upper" => vec![('A', 'Z')],
        "alpha" => vec![('A', 'Z'), ('a', 'z')],
        "alnum" => vec![('0', '9'), ('A', 'Z'), ('a', 'z')],
        "word" => vec![('0', '9'), ('A', 'Z'), ('_', '_'), ('a', 'z')],
        "xdigit" => vec![('0', '9'), ('A', 'F'), ('a', 'f')],
        "space" => vec![('\t', '\r'), (' ', ' ')],
        "blank" => vec![('\t', '\t'), (' ', ' ')],
        "punct" => vec![('!', '/'), (':', '@'), ('[', '`'), ('{', '~')],
        "graph" => vec![('!', '~')],
        "print" => vec![(' ', '~')],
        "cntrl" => vec![('\0', '\x1f'), ('\x7f', '\x7f')],
        "ascii" => vec![('\0', '\x7f')],
        _ => return None,
    })
}

/// Everything outside `ranges`, which are sorted and don't touch.
fn inverse(ranges: Vec<(char, char)>) -> Vec<(char, char)> {
    let mut out = Vec::with_capacity(ranges.len() + 1);
    let mut from = '\0';
    for (lo, hi) in ranges {
        if let Some(before) = char::from_u32((lo as u32).wrapping_sub(1)).filter(|_| lo > from) {
            out.push((from, before));
        }
        from = char::from_u32(hi as u32 + 1).unwrap_or(char::MAX);
    }
    out.push((from, char::MAX));
    out
}

fn compile(node: &Node, out: &mut Vec<Step>, left: &mut usize) -> Option<()> {
    *left = left.checked_sub(1)?;
    match node {
        Node::Set { ranges, negated } => out.push(Step::Set { ranges: ranges.clone(), negated: *negated }),
        Node::Start => out.push(Step::Start),
        Node::End => out.push(Step::End),
        Node::WordEdge(at) => out.push(Step::WordEdge(*at)),
        Node::Sequence(nodes) => {
            for n in nodes {
                compile(n, out, left)?;
            }
        }
        Node::Either(arms) => {
            let mut ends = Vec::with_capacity(arms.len());
            for arm in arms {
                let split = out.len();
                out.push(Step::Split(split + 1, 0));
                compile(arm, out, left)?;
                ends.push(out.len());
                out.push(Step::Jump(0));
                out[split] = Step::Split(split + 1, out.len());
            }
            // The last arm's other way leads nowhere: a set that nothing is in.
            out.push(Step::Set { ranges: Vec::new(), negated: false });
            let end = out.len();
            for at in ends {
                out[at] = Step::Jump(end);
            }
        }
        Node::Repeat { node, min, max } => {
            for _ in 0..*min {
                compile(node, out, left)?;
            }
            match max {
                None => {
                    let split = out.len();
                    out.push(Step::Split(split + 1, 0));
                    compile(node, out, left)?;
                    out.push(Step::Jump(split));
                    out[split] = Step::Split(split + 1, out.len());
                }
                Some(max) => {
                    let mut splits = Vec::new();
                    for _ in *min..*max {
                        splits.push(out.len());
                        out.push(Step::Jump(0));
                        compile(node, out, left)?;
                    }
                    let end = out.len();
                    for at in splits {
                        out[at] = Step::Split(at + 1, end);
                    }
                }
            }
        }
    }
    Some(())
}

fn run(program: &[Step], text: &str, fold: bool) -> bool {
    let chars: Vec<char> = text.chars().collect();
    let word = |i: Option<usize>| i.and_then(|i| chars.get(i)).is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_');
    let mut states: Vec<usize> = Vec::new();
    for at in 0..=chars.len() {
        // A match may start at any character.
        states.push(0);
        let mut seen = vec![false; program.len()];
        let mut next = Vec::new();
        while let Some(s) = states.pop() {
            if std::mem::replace(&mut seen[s], true) {
                continue;
            }
            match &program[s] {
                Step::Match => return true,
                Step::Jump(to) => states.push(*to),
                Step::Split(a, b) => states.extend([*a, *b]),
                Step::Start if at == 0 => states.push(s + 1),
                Step::End if at == chars.len() => states.push(s + 1),
                Step::WordEdge(edge) if (word(at.checked_sub(1)) != word(Some(at))) == *edge => states.push(s + 1),
                Step::Set { ranges, negated } => {
                    let Some(&c) = chars.get(at) else { continue };
                    let has = |c: char| ranges.iter().any(|(lo, hi)| (*lo..=*hi).contains(&c));
                    if (has(c) || fold && (has(c.to_ascii_lowercase()) || has(c.to_ascii_uppercase()))) != *negated {
                        next.push(s + 1);
                    }
                }
                Step::Start | Step::End | Step::WordEdge(_) => {}
            }
        }
        states = next;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::matches;

    #[test]
    fn a_pattern_matches_as_in_go() {
        // Each checked with Go's regexp.MatchString.
        let cases: &[(&str, &str, Option<bool>)] = &[
            ("", "web", Some(true)),
            ("web", "my-web-1", Some(true)),
            ("^web$", "web", Some(true)),
            ("^web$", "web2", Some(false)),
            ("^/web$", "web", Some(false)),
            ("web.*", "web", Some(true)),
            ("we.$", "web", Some(true)),
            ("^web-[0-9]+$", "web-12", Some(true)),
            ("^web-[0-9]+$", "web-", Some(false)),
            ("^(web|db)-\\d$", "db-3", Some(true)),
            ("^(web|db)-\\d$", "cache-3", Some(false)),
            ("^web|db$", "webx", Some(true)),
            ("^(?:a|b|)c$", "c", Some(true)),
            ("^[^a-c]+$", "xyz", Some(true)),
            ("^[^a-c]+$", "xbz", Some(false)),
            ("^[]a]$", "]", Some(true)),
            ("^[a-]$", "-", Some(true)),
            ("^[\\w.-]+$", "a_b.c-d", Some(true)),
            ("^[[:alpha:]]+$", "abc", Some(true)),
            ("^[[:^alpha:]]+$", "a1", Some(false)),
            ("^[\\D]$", "7", Some(false)),
            ("^[\\D]$", "x", Some(true)),
            ("^\\W$", "-", Some(true)),
            ("^a{2}$", "aa", Some(true)),
            ("^a{2}$", "aaa", Some(false)),
            ("^a{2,}$", "aaaa", Some(true)),
            ("^a{1,3}$", "aaaa", Some(false)),
            ("^a{0,1}b$", "b", Some(true)),
            ("a{,2}", "a{,2}", Some(true)),
            ("x{", "x{", Some(true)),
            ("^(ab)*?$", "abab", Some(true)),
            ("^(a*)*$", "aaab", Some(false)),
            ("\\bweb\\b", "my-web-1", Some(true)),
            ("\\bweb\\b", "myweb", Some(false)),
            ("\\Bweb", "myweb", Some(true)),
            ("(?i)^WEB$", "web", Some(true)),
            ("^WEB$", "web", Some(false)),
            ("\\Aweb\\z", "web", Some(true)),
            ("a\\.b", "axb", Some(false)),
            ("é.$", "caféx", Some(true)),
            ("(", "(", None),
            (")", ")", None),
            ("[a", "[a", None),
            ("[b-a]", "a", None),
            ("*a", "a", None),
            ("a**", "a", None),
            ("a{2}{3}", "a", None),
            ("{1}a", "a", None),
            ("a{1001}", "a", None),
            ("a{3,2}", "a", None),
            ("\\", "a", None),
            ("\\q", "q", None),
        ];
        for (pattern, text, want) in cases {
            assert_eq!(matches(pattern, text), *want, "{pattern:?} on {text:?}");
        }
    }

    #[test]
    fn no_pattern_takes_long_or_much() {
        let began = std::time::Instant::now();
        assert_eq!(matches("^(a|a|a)*(a*)*(a+)+$", &format!("{}b", "a".repeat(250))), Some(false));
        assert_eq!(matches(&format!("{}a{}", "(".repeat(5000), ")".repeat(5000)), "a"), None);
        assert_eq!(matches("((a{1000}){1000}){1000}", "a"), None);
        assert_eq!(matches("((((((){1000}){1000}){1000}){1000}){1000}){1000}", "a"), None);
        assert!(began.elapsed() < std::time::Duration::from_secs(5), "{:?}", began.elapsed());
    }
}
