//! The parts of Go's `net/url` and `net` the client's endpoints need:
//! `url.Parse` of a `scheme://authority/path` URL, and `net.SplitHostPort`
//! and `JoinHostPort`, with Go's error text.

use super::template::go_quote;

/// What `url.Parse` makes of a `scheme://authority/path` URL: the
/// userinfo, `Host`, the unescaped path, the raw query and the unescaped
/// fragment.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Url {
    pub user: String,
    /// The userinfo holds a password.
    pub password: bool,
    /// `URL.Host`: the name or bracketed address, and `:port` if given.
    pub host: String,
    pub path: String,
    pub query: String,
    pub fragment: String,
}

impl Url {
    /// Go's `url.Parse`, with its errors as `*url.Error` prints them.
    pub fn parse(raw: &str) -> Result<Url, String> {
        let (without_fragment, fragment) = raw.split_once('#').unwrap_or((raw, ""));
        let mut url = Url::parse_body(without_fragment).map_err(|e| format!("parse {}: {e}", go_quote(without_fragment)))?;
        url.fragment = unescape(fragment, Mode::Fragment).map_err(|e| format!("parse {}: {e}", go_quote(raw)))?;
        Ok(url)
    }

    /// `URL.Hostname`: the host without its port or brackets.
    pub fn hostname(&self) -> &str {
        split_host_port(&self.host).0
    }

    /// `URL.Port`.
    pub fn port(&self) -> &str {
        split_host_port(&self.host).1
    }

    fn parse_body(raw: &str) -> Result<Url, String> {
        if raw.bytes().any(|b| b < 0x20 || b == 0x7f) {
            return Err("net/url: invalid control character in URL".to_owned());
        }
        let rest = raw.split_once(':').map_or("", |(_, rest)| rest);
        let (rest, query) = if rest.ends_with('?') && rest.matches('?').count() == 1 { (&rest[..rest.len() - 1], "") } else { rest.split_once('?').unwrap_or((rest, "")) };
        let mut url = Url { query: query.to_owned(), ..Url::default() };
        let Some(after) = rest.strip_prefix("//") else {
            return Ok(url);
        };
        let (authority, path) = after.split_at(after.find('/').unwrap_or(after.len()));
        let (userinfo, host) = match authority.rfind('@') {
            Some(at) => (Some(&authority[..at]), &authority[at + 1..]),
            None => (None, authority),
        };
        url.host = parse_host(host)?;
        if let Some(userinfo) = userinfo {
            if !userinfo.chars().all(|c| c.is_ascii_alphanumeric() || "-._:~!$&'()*+,;=%@".contains(c)) {
                return Err("net/url: invalid userinfo".to_owned());
            }
            let (user, password) = match userinfo.split_once(':') {
                Some((user, password)) => (user, Some(password)),
                None => (userinfo, None),
            };
            url.user = unescape(user, Mode::UserPassword)?;
            if let Some(password) = password {
                unescape(password, Mode::UserPassword)?;
                url.password = true;
            }
        }
        url.path = unescape(path, Mode::Path)?;
        Ok(url)
    }
}

/// `url.parseHost`.
fn parse_host(host: &str) -> Result<String, String> {
    let colon_port = if host.starts_with('[') {
        let close = host.rfind(']').ok_or_else(|| "missing ']' in host".to_owned())?;
        &host[close + 1..]
    } else {
        host.rfind(':').map_or("", |colon| &host[colon..])
    };
    if !valid_optional_port(colon_port) {
        return Err(format!("invalid port {} after host", go_quote(colon_port)));
    }
    unescape(host, Mode::Host)
}

fn valid_optional_port(port: &str) -> bool {
    port.is_empty() || port.strip_prefix(':').is_some_and(|digits| digits.bytes().all(|b| b.is_ascii_digit()))
}


#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Host,
    UserPassword,
    Path,
    Fragment,
}

/// `url.unescape`, with its `EscapeError` and `InvalidHostError`.
fn unescape(text: &str, mode: Mode) -> Result<String, String> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let escape = bytes.get(i + 1..i + 3).filter(|h| h.iter().all(u8::is_ascii_hexdigit));
                let Some(hex) = escape else {
                    let end = (i + 3).min(text.len());
                    return Err(format!("invalid URL escape {}", go_quote(&text[i..end])));
                };
                let value = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or("0"), 16).unwrap_or(0);
                if mode == Mode::Host && value < 0x80 && &text[i..i + 3] != "%25" {
                    return Err(format!("invalid URL escape {}", go_quote(&text[i..i + 3])));
                }
                out.push(value);
                i += 3;
            }
            b if mode == Mode::Host && b < 0x80 && !host_byte(b) => {
                return Err(format!("invalid character {} in host name", go_quote(&text[i..i + 1])));
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    Ok(String::from_utf8_lossy(&out).into_owned())
}

/// The ASCII bytes `shouldEscape` lets stand in a host.
fn host_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b"!$&'()*+,;=:[]<>\"-_.~".contains(&b)
}

/// `url.splitHostPort`.
fn split_host_port(host_port: &str) -> (&str, &str) {
    let (mut host, port) = match host_port.rfind(':') {
        Some(colon) if valid_optional_port(&host_port[colon..]) => (&host_port[..colon], &host_port[colon + 1..]),
        _ => (host_port, ""),
    };
    if host.starts_with('[') && host.ends_with(']') {
        host = &host[1..host.len() - 1];
    }
    (host, port)
}

/// `net.SplitHostPort`: the host and port, or `None` where Go returns an
/// `*AddrError`.
pub fn net_split_host_port(host_port: &str) -> Option<(&str, &str)> {
    let colon = host_port.rfind(':')?;
    let (host, from, to) = if host_port.starts_with('[') {
        let end = host_port.find(']')?;
        if end + 1 != colon {
            return None;
        }
        (&host_port[1..end], 1, end + 1)
    } else {
        let host = &host_port[..colon];
        if host.contains(':') {
            return None;
        }
        (host, 0, 0)
    };
    if host_port[from..].contains('[') || host_port[to..].contains(']') {
        return None;
    }
    Some((host, &host_port[colon + 1..]))
}

/// `net.JoinHostPort`.
pub fn net_join_host_port(host: &str, port: &str) -> String {
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_parse_as_go_parses_them() {
        let url = Url::parse("ssh://u%20x:pw@[::1]:22/a%20b?q=1#f%41").unwrap();
        assert_eq!((url.user.as_str(), url.password, url.host.as_str(), url.hostname(), url.port()), ("u x", true, "[::1]:22", "::1", "22"));
        assert_eq!((url.path.as_str(), url.query.as_str(), url.fragment.as_str()), ("/a b", "q=1", "fA"));
        assert_eq!(Url::parse("tcp://h%zz").unwrap_err(), "parse \"tcp://h%zz\": invalid URL escape \"%zz\"");
        assert_eq!(Url::parse("tcp://a b").unwrap_err(), "parse \"tcp://a b\": invalid character \" \" in host name");
        assert_eq!(Url::parse("tcp://a:b:c").unwrap_err(), "parse \"tcp://a:b:c\": invalid port \":c\" after host");
        assert_eq!(Url::parse("tcp://[::1").unwrap_err(), "parse \"tcp://[::1\": missing ']' in host");
        assert_eq!(Url::parse("ssh://h\n").unwrap_err(), "parse \"ssh://h\\n\": net/url: invalid control character in URL");
    }

    #[test]
    fn host_ports_split_and_join_as_net_does() {
        assert_eq!(net_split_host_port("h:1"), Some(("h", "1")));
        assert_eq!(net_split_host_port("[::1]:2"), Some(("::1", "2")));
        assert_eq!(net_split_host_port(":2"), Some(("", "2")));
        assert_eq!(net_split_host_port("h"), None);
        assert_eq!(net_split_host_port("a:b:c"), None);
        assert_eq!(net_split_host_port("[[::1]]:2375"), None);
        assert_eq!(net_join_host_port("::1", "2375"), "[::1]:2375");
    }
}
