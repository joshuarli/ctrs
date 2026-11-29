//! Image references as `distribution/reference` parses them
//! (`ParseNormalizedNamed`, `ParseAnyReference`), with its error text.

const DEFAULT_DOMAIN: &str = "docker.io";
const LEGACY_DOMAIN: &str = "index.docker.io";
const OFFICIAL_PREFIX: &str = "library/";

/// A normalized, named reference: `docker.io/library/alpine:3.22`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Named {
    pub domain: String,
    pub path: String,
    pub tag: Option<String>,
    pub digest: Option<String>,
}

impl Named {
    /// `ParseNormalizedNamed`.
    pub fn parse(text: &str) -> Result<Named, String> {
        if is_identifier(text) {
            return Err(format!("invalid repository name ({text}), cannot specify 64-byte hexadecimal strings"));
        }
        let (domain, remainder) = split_docker_domain(text);
        let remote = remainder.split_once(':').map_or(remainder.as_str(), |(r, _)| r);
        if remote.to_lowercase() != remote {
            return Err(format!("invalid reference format: repository name ({remote}) must be lowercase"));
        }
        parse_full(&format!("{domain}/{remainder}"))
    }

    /// `Named.Name()`: domain and path.
    pub fn name(&self) -> String {
        format!("{}/{}", self.domain, self.path)
    }

    /// `reference.IsNameOnly`.
    pub fn is_name_only(&self) -> bool {
        self.tag.is_none() && self.digest.is_none()
    }

    /// `reference.TagNameOnly`: `latest` for a bare name.
    pub fn tag_name_only(mut self) -> Named {
        if self.is_name_only() {
            self.tag = Some("latest".to_owned());
        }
        self
    }

    /// `String()`: the full form.
    pub fn full(&self) -> String {
        let mut out = self.name();
        if let Some(tag) = &self.tag {
            out.push(':');
            out.push_str(tag);
        }
        if let Some(digest) = &self.digest {
            out.push('@');
            out.push_str(digest);
        }
        out
    }

    /// `FamiliarString`: the familiar name with the tag and digest.
    pub fn familiar_string(&self) -> String {
        let mut out = self.familiar_name();
        if let Some(tag) = &self.tag {
            out.push(':');
            out.push_str(tag);
        }
        if let Some(digest) = &self.digest {
            out.push('@');
            out.push_str(digest);
        }
        out
    }

    /// `FamiliarName`.
    pub fn familiar_name(&self) -> String {
        if self.domain != DEFAULT_DOMAIN {
            return self.name();
        }
        match self.path.strip_prefix(OFFICIAL_PREFIX) {
            Some(rest) if !rest.contains('/') => rest.to_owned(),
            _ => self.path.clone(),
        }
    }

    /// The tag the API takes for a pull: the digest, the tag, or `latest`.
    pub fn api_tag(&self) -> String {
        match (&self.digest, &self.tag) {
            (Some(d), _) => d.clone(),
            (None, Some(t)) => t.clone(),
            (None, None) => "latest".to_owned(),
        }
    }
}

/// `ParseAnyReference`: the name, or `None` for an image ID or a valid
/// digest. Anything `digest.Parse` refuses is read as a name, as in
/// distribution, so `sha256:` with a short hex string is a tag.
pub fn parse_any(text: &str) -> Result<Option<Named>, String> {
    if is_identifier(text) || check_digest(text).is_ok() {
        return Ok(None);
    }
    Named::parse(text).map(Some)
}

fn is_identifier(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn split_docker_domain(name: &str) -> (String, String) {
    let Some((maybe_domain, rest)) = name.split_once('/') else {
        return (DEFAULT_DOMAIN.to_owned(), format!("{OFFICIAL_PREFIX}{name}"));
    };
    let (domain, remote) = if maybe_domain == LEGACY_DOMAIN {
        (DEFAULT_DOMAIN.to_owned(), rest.to_owned())
    } else if maybe_domain == "localhost" || maybe_domain.contains(['.', ':']) || maybe_domain.to_lowercase() != maybe_domain {
        (maybe_domain.to_owned(), rest.to_owned())
    } else {
        (DEFAULT_DOMAIN.to_owned(), name.to_owned())
    };
    if domain == DEFAULT_DOMAIN && !remote.contains('/') {
        return (domain, format!("{OFFICIAL_PREFIX}{remote}"));
    }
    (domain, remote)
}

/// `reference.Parse` of a name that has a domain, as
/// `ParseNormalizedNamed` always passes one.
fn parse_full(text: &str) -> Result<Named, String> {
    let Some(named) = match_reference(text) else {
        if text.is_empty() {
            return Err("repository name must have at least one component".to_owned());
        }
        if match_reference(&text.to_lowercase()).is_some() {
            return Err("repository name must be lowercase".to_owned());
        }
        return Err("invalid reference format".to_owned());
    };
    if named.path.len() > 255 {
        return Err("repository name must not be more than 255 characters".to_owned());
    }
    if let Some(digest) = &named.digest {
        check_digest(digest)?;
    }
    Ok(named)
}

fn match_reference(text: &str) -> Option<Named> {
    let (rest, digest) = match text.split_once('@') {
        Some((rest, digest)) => (rest, Some(digest)),
        None => (text, None),
    };
    if let Some(d) = digest
        && !matches_digest(d)
    {
        return None;
    }
    let (domain, path_and_tag) = rest.split_once('/')?;
    if !matches_domain(domain) {
        return None;
    }
    let (path, tag) = match path_and_tag.rsplit_once(':') {
        Some((path, tag)) if !tag.contains('/') => (path, Some(tag)),
        _ => (path_and_tag, None),
    };
    if !path.split('/').all(matches_path_component) {
        return None;
    }
    if let Some(t) = tag
        && !matches_tag(t)
    {
        return None;
    }
    Some(Named { domain: domain.to_owned(), path: path.to_owned(), tag: tag.map(str::to_owned), digest: digest.map(str::to_owned) })
}

fn matches_domain(domain: &str) -> bool {
    let (host, port) = match domain.rsplit_once(':') {
        Some((host, port)) if !host.ends_with(':') && (!host.starts_with('[') || host.ends_with(']')) => (host, Some(port)),
        _ => (domain, None),
    };
    if let Some(p) = port
        && (p.is_empty() || !p.bytes().all(|b| b.is_ascii_digit()))
    {
        return false;
    }
    if let Some(inner) = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')) {
        return !inner.is_empty() && inner.bytes().all(|b| b.is_ascii_hexdigit() || b == b':');
    }
    !host.is_empty()
        && host.split('.').all(|c| {
            let b = c.as_bytes();
            !b.is_empty() && b[0].is_ascii_alphanumeric() && b[b.len() - 1].is_ascii_alphanumeric() && b.iter().all(|x| x.is_ascii_alphanumeric() || *x == b'-')
        })
}

/// `[a-z0-9]+(?:(?:[._]|__|[-]+)[a-z0-9]+)*`.
fn matches_path_component(component: &str) -> bool {
    let b = component.as_bytes();
    if b.is_empty() || !is_alnum(b[0]) || !is_alnum(b[b.len() - 1]) {
        return false;
    }
    let mut i = 0;
    while i < b.len() {
        if is_alnum(b[i]) {
            i += 1;
            continue;
        }
        let start = i;
        while i < b.len() && !is_alnum(b[i]) {
            i += 1;
        }
        let sep = &component[start..i];
        if !(sep == "." || sep == "_" || sep == "__" || sep.bytes().all(|x| x == b'-')) {
            return false;
        }
    }
    true
}

fn is_alnum(b: u8) -> bool {
    b.is_ascii_lowercase() || b.is_ascii_digit()
}

/// `[\w][\w.-]{0,127}`.
fn matches_tag(tag: &str) -> bool {
    let b = tag.as_bytes();
    let word = |x: u8| x.is_ascii_alphanumeric() || x == b'_';
    !b.is_empty() && b.len() <= 128 && word(b[0]) && b.iter().all(|x| word(*x) || *x == b'.' || *x == b'-')
}

/// The digest part of the reference grammar.
fn matches_digest(digest: &str) -> bool {
    let Some((algorithm, hex)) = digest.split_once(':') else { return false };
    is_digest_algorithm(algorithm) && hex.len() >= 32 && hex.bytes().all(|b| b.is_ascii_hexdigit())
}

fn is_digest_algorithm(algorithm: &str) -> bool {
    algorithm.split(['-', '_', '+', '.']).all(|c| {
        let b = c.as_bytes();
        !b.is_empty() && b[0].is_ascii_alphabetic() && b.iter().all(u8::is_ascii_alphanumeric)
    })
}

/// `digest.Parse` of a digest the grammar accepted.
fn check_digest(digest: &str) -> Result<(), String> {
    let (algorithm, hex) = digest.split_once(':').unwrap_or((digest, ""));
    let size = match algorithm {
        "sha256" => 64,
        "sha384" => 96,
        "sha512" => 128,
        _ => return Err("unsupported digest algorithm".to_owned()),
    };
    if hex.len() != size {
        return Err("invalid checksum digest length".to_owned());
    }
    if !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err("invalid checksum digest format".to_owned());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_normalize_as_distribution_does() {
        let r = Named::parse("alpine").unwrap();
        assert_eq!((r.full(), r.familiar_name()), ("docker.io/library/alpine".to_owned(), "alpine".to_owned()));
        assert!(r.is_name_only());
        assert_eq!(r.tag_name_only().full(), "docker.io/library/alpine:latest");
        let r = Named::parse("localhost:5055/c4/app:1").unwrap();
        assert_eq!((r.domain.as_str(), r.path.as_str(), r.tag.as_deref()), ("localhost:5055", "c4/app", Some("1")));
        assert_eq!(r.familiar_name(), "localhost:5055/c4/app");
        assert_eq!(Named::parse("index.docker.io/foo/bar").unwrap().familiar_name(), "foo/bar");
        assert_eq!(Named::parse("docker.io/library/alpine:3.22").unwrap().familiar_string(), "alpine:3.22");
        assert_eq!(Named::parse("moby/buildkit:buildx-stable-1").unwrap().familiar_name(), "moby/buildkit");
        let digest = format!("alpine@sha256:{}", "a".repeat(64));
        assert_eq!(Named::parse(&digest).unwrap().api_tag(), format!("sha256:{}", "a".repeat(64)));
    }

    #[test]
    fn bad_names_fail_with_distributions_words() {
        assert_eq!(Named::parse("Alpine").unwrap_err(), "invalid reference format: repository name (library/Alpine) must be lowercase");
        assert_eq!(Named::parse("a b").unwrap_err(), "invalid reference format");
        assert_eq!(Named::parse(&"a".repeat(64)).unwrap_err(), format!("invalid repository name ({}), cannot specify 64-byte hexadecimal strings", "a".repeat(64)));
        assert_eq!(Named::parse("alpine:").unwrap_err(), "invalid reference format");
        assert_eq!(Named::parse(&format!("alpine@sha256:{}", "a".repeat(40))).unwrap_err(), "invalid checksum digest length");
        assert_eq!(parse_any(&"b".repeat(64)), Ok(None));
        assert_eq!(parse_any(&format!("sha256:{}", "b".repeat(64))), Ok(None));
        assert_eq!(parse_any(&format!("sha256:{}", "b".repeat(40))).unwrap().map(|n| n.familiar_string()), Some(format!("sha256:{}", "b".repeat(40))));
        assert!(parse_any("a..b").is_err());
    }
}
