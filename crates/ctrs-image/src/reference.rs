//! Image references like `alpine`, `nginx:1.27`, `ghcr.io/o/r@sha256:…`.

use std::fmt;

/// Docker Hub's name for itself in references, and the host its API lives on.
const DOCKER_HUB: &str = "docker.io";
const DOCKER_HUB_API: &str = "registry-1.docker.io";
/// The name Docker Hub had in references before `docker.io`.
const LEGACY_DOCKER_HUB: &str = "index.docker.io";
/// The longest repository path distribution/reference accepts.
const MAX_PATH: usize = 255;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Reference {
    /// Registry as written in the reference (`docker.io`, `ghcr.io`, `localhost:5000`).
    pub registry: String,
    /// Repository path (`library/alpine`, `owner/app`).
    pub repository: String,
    /// Tag or digest (`latest`, `sha256:…`).
    pub reference: String,
}

/// Why a reference does not parse, in distribution/reference's words, which
/// the engine answers with.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(String);

impl ParseError {
    fn invalid() -> ParseError {
        ParseError("invalid reference format".to_owned())
    }
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ParseError {}

impl Reference {
    /// Parses `input` as distribution/reference's `ParseNormalizedNamed`
    /// does, Docker Hub and its `library/` filled in. A name whose first
    /// component is a host that is not a valid domain is refused, where
    /// that package keeps it as a domainless path.
    pub fn parse(input: &str) -> Result<Reference, ParseError> {
        if is_identifier(input) {
            return Err(ParseError(format!("invalid repository name ({input}), cannot specify 64-byte hexadecimal strings")));
        }
        let (registry, remainder) = split_docker_domain(input);
        let remote = remainder.split(':').next().unwrap_or_default();
        if remote.to_lowercase() != remote {
            return Err(ParseError(format!("invalid reference format: repository name ({remote}) must be lowercase")));
        }
        let full = format!("{registry}/{remainder}");
        let Some(parts) = Parts::of(&full) else {
            return Err(if Parts::of(&full.to_lowercase()).is_some() { ParseError("repository name must be lowercase".to_owned()) } else { ParseError::invalid() });
        };
        if parts.path.len() > MAX_PATH {
            return Err(ParseError(format!("repository name must not be more than {MAX_PATH} characters")));
        }
        if let Some(digest) = parts.digest {
            check_digest(digest)?;
        }
        if parts.domain != Some(registry.as_str()) {
            return Err(ParseError::invalid());
        }
        let reference = parts.digest.or(parts.tag).unwrap_or("latest").to_owned();
        Ok(Reference { registry, repository: parts.path.to_owned(), reference })
    }

    /// Checks `input` as distribution/reference's `ParseAnyReference` does
    /// before Docker looks an image up: an image ID or a digest, or else a
    /// name [`Reference::parse`] takes.
    pub fn check_any(input: &str) -> Result<(), ParseError> {
        if is_identifier(input) || parses_as_digest(input) {
            return Ok(());
        }
        Reference::parse(input).map(drop)
    }

    /// Host that serves the registry API.
    pub fn api_host(&self) -> &str {
        if self.registry == DOCKER_HUB { DOCKER_HUB_API } else { &self.registry }
    }

    /// `https://host`, or `http://host` for a registry on this machine,
    /// which Docker also treats as insecure by default.
    pub fn api_base(&self) -> String {
        format!("{}://{}", if is_local(self.api_host()) { "http" } else { "https" }, self.api_host())
    }

    pub fn is_digest(&self) -> bool {
        self.reference.contains(':')
    }

    /// The short form people type and `docker images` shows: `alpine:latest`,
    /// `owner/app:1`, `ghcr.io/o/r:tag`.
    pub fn short(&self) -> String {
        let repo = if self.registry == DOCKER_HUB {
            self.repository.strip_prefix("library/").unwrap_or(&self.repository).to_owned()
        } else {
            format!("{}/{}", self.registry, self.repository)
        };
        let sep = if self.is_digest() { '@' } else { ':' };
        format!("{repo}{sep}{}", self.reference)
    }

    /// The whole name, as containerd keeps and orders image names:
    /// `docker.io/library/alpine:latest`, `localhost:5000/app@sha256:…`.
    pub fn full(&self) -> String {
        let sep = if self.is_digest() { '@' } else { ':' };
        format!("{}/{}{sep}{}", self.registry, self.repository, self.reference)
    }
}

/// True if `input` names a repository with neither a tag nor a digest:
/// `alpine`, `localhost:5000/app`. Docker pulls every tag of such a name.
pub fn is_repository(input: &str) -> bool {
    !input.contains('@') && tag_colon(input).is_none()
}

/// True if `tag` is a tag as Docker's reference grammar has it: a word
/// character, then up to 127 word characters, dots and dashes.
pub fn is_tag(tag: &str) -> bool {
    let word = |b: u8| b.is_ascii_alphanumeric() || b == b'_';
    tag.len() <= 128 && tag.bytes().next().is_some_and(word) && tag.bytes().all(|b| word(b) || b == b'.' || b == b'-')
}

/// Where the tag of `name` starts: a colon after the last slash is a tag,
/// and one before it is a port.
fn tag_colon(name: &str) -> Option<usize> {
    name.rfind(':').filter(|&i| !name[i..].contains('/'))
}

/// True if `input` is a digest as go-digest's `Parse` takes one:
/// `sha256:` and 64 lowercase hex digits, or another SHA-2 of its length.
pub fn parses_as_digest(input: &str) -> bool {
    input.split_once(':').is_some_and(|(algorithm, encoded)| check_encoded(algorithm, encoded).is_ok())
}

/// A 64-hex image ID, which no repository may be named.
fn is_identifier(input: &str) -> bool {
    input.len() == 64 && input.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// distribution/reference's `splitDockerDomain`: the first component is a
/// registry if it has a dot or a colon, is `localhost`, or has an
/// uppercase letter; Docker Hub's repositories without one get `library/`.
fn split_docker_domain(name: &str) -> (String, String) {
    let (domain, remainder) = match name.split_once('/') {
        Some((first, rest)) if first.contains(['.', ':']) || first == "localhost" || first.to_lowercase() != first => (first, rest),
        _ => (DOCKER_HUB, name),
    };
    let domain = if domain == LEGACY_DOCKER_HUB { DOCKER_HUB } else { domain };
    let remainder = if domain == DOCKER_HUB && !remainder.contains('/') { format!("library/{remainder}") } else { remainder.to_owned() };
    (domain.to_owned(), remainder)
}

/// A reference split as distribution/reference's `ReferenceRegexp`
/// matches it: `[domain/]path[:tag][@digest]`.
struct Parts<'a> {
    domain: Option<&'a str>,
    path: &'a str,
    tag: Option<&'a str>,
    digest: Option<&'a str>,
}

impl<'a> Parts<'a> {
    fn of(input: &'a str) -> Option<Parts<'a>> {
        let (named, digest) = match input.split_once('@') {
            Some((named, digest)) if is_digest_pattern(digest) => (named, Some(digest)),
            Some(_) => return None,
            None => (input, None),
        };
        let (name, tag) = match tag_colon(named) {
            Some(i) if is_tag(&named[i + 1..]) => (&named[..i], Some(&named[i + 1..])),
            Some(_) => return None,
            None => (named, None),
        };
        let (domain, path) = match name.split_once('/') {
            Some((domain, path)) if is_domain_and_port(domain) && is_path(path) => (Some(domain), path),
            _ if is_path(name) => (None, name),
            _ => return None,
        };
        Some(Parts { domain, path, tag, digest })
    }
}

/// `pathComponent(/pathComponent)*`, each component lowercase letters and
/// digits joined by one `.` or `_`, two `_`, or any run of `-`.
fn is_path(path: &str) -> bool {
    path.split('/').all(is_path_component)
}

fn is_path_component(component: &str) -> bool {
    let b = component.as_bytes();
    let alphanumeric = |c: u8| c.is_ascii_lowercase() || c.is_ascii_digit();
    let mut i = 0;
    loop {
        let start = i;
        while i < b.len() && alphanumeric(b[i]) {
            i += 1;
        }
        if i == start {
            return false;
        }
        if i == b.len() {
            return true;
        }
        i += match (b[i], b.get(i + 1)) {
            (b'_', Some(b'_')) => 2,
            (b'.' | b'_', _) => 1,
            (b'-', _) => b[i..].iter().take_while(|&&c| c == b'-').count(),
            _ => return false,
        };
    }
}

/// `host[:port]`, the host a domain name of letters, digits and inner
/// dashes in dotted labels, or a bracketed IPv6 address.
fn is_domain_and_port(domain: &str) -> bool {
    let (host, port) = match domain.rfind(':').filter(|&i| !domain[i..].contains(']')) {
        Some(i) => (&domain[..i], Some(&domain[i + 1..])),
        None => (domain, None),
    };
    if port.is_some_and(|p| p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit())) {
        return false;
    }
    let label = |l: &str| !l.is_empty() && l.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') && !l.starts_with('-') && !l.ends_with('-');
    match host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        Some(ipv6) => !ipv6.is_empty() && ipv6.bytes().all(|b| b.is_ascii_hexdigit() || b == b':'),
        None => host.split('.').all(label),
    }
}

/// The digest part of `ReferenceRegexp`: an algorithm of letter-led words
/// joined by `-_+.`, a colon, and at least 32 hex digits.
fn is_digest_pattern(digest: &str) -> bool {
    let Some((algorithm, encoded)) = digest.split_once(':') else { return false };
    let word = |w: &str| w.bytes().next().is_some_and(|b| b.is_ascii_alphabetic()) && w.bytes().all(|b| b.is_ascii_alphanumeric());
    algorithm.split(['-', '_', '+', '.']).all(word) && encoded.len() >= 32 && encoded.bytes().all(|b| b.is_ascii_hexdigit())
}

/// go-digest's `Parse` of a digest the pattern took.
fn check_digest(digest: &str) -> Result<(), ParseError> {
    let (algorithm, encoded) = digest.split_once(':').ok_or_else(|| ParseError("invalid checksum digest format".to_owned()))?;
    check_encoded(algorithm, encoded)
}

/// go-digest's checks of an algorithm and its encoded hash: one of the
/// SHA-2 algorithms Docker links, as many lowercase hex digits as it has.
fn check_encoded(algorithm: &str, encoded: &str) -> Result<(), ParseError> {
    let len = match algorithm {
        "sha256" => 64,
        "sha384" => 96,
        "sha512" => 128,
        _ => return Err(ParseError("unsupported digest algorithm".to_owned())),
    };
    if encoded.len() != len {
        return Err(ParseError("invalid checksum digest length".to_owned()));
    }
    if !encoded.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(ParseError("invalid checksum digest format".to_owned()));
    }
    Ok(())
}

/// `localhost:5000`, `127.0.0.1:5000`, `[::1]:5000`, `registry.localhost`.
pub fn is_local(host: &str) -> bool {
    let name = if host.starts_with('[') { host.split(']').next().unwrap_or(host).trim_start_matches('[') } else { host.split(':').next().unwrap_or(host) };
    name == "localhost" || name.ends_with(".localhost") || name.parse::<std::net::IpAddr>().is_ok_and(|ip| ip.is_loopback())
}

impl fmt::Display for Reference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.short())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn r(s: &str) -> (String, String, String) {
        let r = Reference::parse(s).unwrap();
        (r.registry, r.repository, r.reference)
    }

    #[test]
    fn parses_common_forms() {
        let s = |a: &str, b: &str, c: &str| (a.to_owned(), b.to_owned(), c.to_owned());
        assert_eq!(r("alpine"), s("docker.io", "library/alpine", "latest"));
        assert_eq!(r("nginx:1.27-alpine"), s("docker.io", "library/nginx", "1.27-alpine"));
        assert_eq!(r("bitnami/redis:7"), s("docker.io", "bitnami/redis", "7"));
        assert_eq!(r("ghcr.io/o/r:v1"), s("ghcr.io", "o/r", "v1"));
        assert_eq!(r("localhost:5000/app"), s("localhost:5000", "app", "latest"));
        let d = format!("sha256:{}", "a".repeat(64));
        assert_eq!(r(&format!("alpine@{d}")), s("docker.io", "library/alpine", &d));
    }

    #[test]
    fn a_digest_wins_over_a_tag() {
        let d = format!("sha256:{}", "a".repeat(64));
        for s in [format!("kindest/node:v1.37.0@{d}"), format!("kindest/node@{d}"), format!("docker.io/kindest/node:v1@{d}")] {
            let r = Reference::parse(&s).unwrap();
            assert_eq!((r.registry.as_str(), r.repository.as_str(), r.reference.as_str()), ("docker.io", "kindest/node", d.as_str()), "{s}");
            assert_eq!(r.short(), format!("kindest/node@{d}"));
        }
        let r = Reference::parse(&format!("localhost:5000/app:1@{d}")).unwrap();
        assert_eq!((r.registry.as_str(), r.repository.as_str()), ("localhost:5000", "app"));
        let r = Reference::parse(&format!("localhost:5000/app@{d}")).unwrap();
        assert_eq!((r.registry.as_str(), r.repository.as_str()), ("localhost:5000", "app"));
        for s in [format!("alpine:@{d}"), format!("alpine:b@d@{d}")] {
            assert!(Reference::parse(&s).is_err(), "{s}");
        }
    }

    #[test]
    fn a_name_without_a_tag_or_digest_is_a_repository() {
        for s in ["alpine", "localhost:5000/app", "ghcr.io/o/r", "[::1]:5000/app"] {
            assert!(is_repository(s), "{s}");
        }
        let d = format!("sha256:{}", "a".repeat(64));
        for s in ["alpine:3", "localhost:5000/app:v1", &format!("alpine@{d}")] {
            assert!(!is_repository(s), "{s}");
        }
        for t in ["latest", "v1.2-rc_3", "_x", &"a".repeat(128)] {
            assert!(is_tag(t), "{t}");
        }
        for t in ["", ".x", "-x", "a/b", "a?b", "a b", "../x", &"a".repeat(129)] {
            assert!(!is_tag(t), "{t}");
        }
    }

    #[test]
    fn short_form_round_trips() {
        for s in ["alpine:latest", "bitnami/redis:7", "ghcr.io/o/r:v1"] {
            assert_eq!(Reference::parse(s).unwrap().short(), s);
        }
    }

    #[test]
    fn the_full_name_names_the_registry_and_library() {
        let d = format!("sha256:{}", "a".repeat(64));
        for (s, full) in [
            ("alpine", "docker.io/library/alpine:latest".to_owned()),
            ("c1/tagged:1", "docker.io/c1/tagged:1".to_owned()),
            ("localhost:5000/q:1", "localhost:5000/q:1".to_owned()),
            (&format!("alpine@{d}"), format!("docker.io/library/alpine@{d}")),
        ] {
            assert_eq!(Reference::parse(s).unwrap().full(), full, "{s}");
        }
    }

    #[test]
    fn rejects_garbage() {
        let non_hex = format!("alpine@sha256:{}", "g".repeat(64));
        let traversal = format!("alpine@sha256:{}", "../".repeat(21) + "ab");
        for s in ["", "a b", "alpine:", "alpine@sha256:short", "/x", "Alpine", &non_hex, &traversal] {
            assert!(Reference::parse(s).is_err(), "{s}");
        }
    }

    #[test]
    fn names_parse_and_fail_as_docker_29_parses_them() {
        let hex = |c: &str, n: usize| c.repeat(n);
        let sha = format!("sha256:{}", hex("a", 64));
        for (input, full) in [
            ("Foo/bar", "Foo/bar:latest".to_owned()),
            ("Docker.io/x", "Docker.io/x:latest".to_owned()),
            ("index.docker.io/library/alpine:3.23", "docker.io/library/alpine:3.23".to_owned()),
            ("a__b", "docker.io/library/a__b:latest".to_owned()),
            ("a--b", "docker.io/library/a--b:latest".to_owned()),
            ("localhost:5000", "docker.io/library/localhost:5000".to_owned()),
            ("[::1]:5000/x", "[::1]:5000/x:latest".to_owned()),
            ("ab:12/3", "ab:12/3:latest".to_owned()),
            ("alpine:ABC", "docker.io/library/alpine:ABC".to_owned()),
            (&format!("alpine:v1@{sha}"), format!("docker.io/library/alpine@{sha}")),
            (&format!("alpine@sha512:{}", hex("a", 128)), format!("docker.io/library/alpine@sha512:{}", hex("a", 128))),
            (&format!("x/{}", hex("b", 250)), format!("docker.io/x/{}:latest", hex("b", 250))),
        ] {
            assert_eq!(Reference::parse(input).map(|r| r.full()), Ok(full), "{input}");
        }
        let invalid = "invalid reference format";
        for (input, error) in [
            ("Alpine".to_owned(), "invalid reference format: repository name (library/Alpine) must be lowercase".to_owned()),
            ("docker.io/Alpine".to_owned(), "invalid reference format: repository name (library/Alpine) must be lowercase".to_owned()),
            (format!("Alpine@{sha}"), "invalid reference format: repository name (library/Alpine@sha256) must be lowercase".to_owned()),
            ("a:b:c".to_owned(), invalid.to_owned()),
            ("bad!name".to_owned(), invalid.to_owned()),
            ("alpine+x".to_owned(), invalid.to_owned()),
            ("al pine".to_owned(), invalid.to_owned()),
            (":".to_owned(), invalid.to_owned()),
            ("a___b".to_owned(), invalid.to_owned()),
            ("a..b".to_owned(), invalid.to_owned()),
            ("a._b".to_owned(), invalid.to_owned()),
            ("a/_b".to_owned(), invalid.to_owned()),
            ("-x".to_owned(), invalid.to_owned()),
            ("x-".to_owned(), invalid.to_owned()),
            ("alpine:".to_owned(), invalid.to_owned()),
            ("alpine:b!".to_owned(), invalid.to_owned()),
            (format!("alpine:b!@{sha}"), invalid.to_owned()),
            ("alpine@sha256:abc".to_owned(), invalid.to_owned()),
            (format!("alpine@sha256:{}", hex("A", 64)), "invalid checksum digest format".to_owned()),
            (format!("alpine@sha256:{}", hex("a", 40)), "invalid checksum digest length".to_owned()),
            (format!("alpine@md5:{}", hex("a", 32)), "unsupported digest algorithm".to_owned()),
            (hex("b", 255), "repository name must not be more than 255 characters".to_owned()),
            (hex("a", 64), format!("invalid repository name ({}), cannot specify 64-byte hexadecimal strings", hex("a", 64))),
        ] {
            assert_eq!(Reference::parse(&input).map_err(|e| e.to_string()), Err(error), "{input}");
        }
        for input in [hex("a", 64), sha.clone(), "sha256:abc".to_owned(), "alpine".to_owned()] {
            assert_eq!(Reference::check_any(&input), Ok(()), "{input}");
        }
        assert_eq!(Reference::check_any("Alpine").map_err(|e| e.to_string()), Err("invalid reference format: repository name (library/Alpine) must be lowercase".to_owned()));
    }

    #[test]
    fn only_real_loopback_registries_are_local() {
        for host in ["localhost", "localhost:5000", "registry.localhost", "127.0.0.1", "127.1.2.3:5000", "[::1]:5000"] {
            assert!(is_local(host), "{host}");
        }
        for host in ["127.evil.com", "127.0.0.1.evil.com", "example.com", "[::2]:5000"] {
            assert!(!is_local(host), "{host}");
        }
        assert_eq!(Reference::parse("127.evil.com/owner/image").unwrap().api_base(), "https://127.evil.com");
    }
}
