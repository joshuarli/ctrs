//! The engine's HTTP(S) stack for callers that speak a registry protocol of
//! their own: one request per call on a new connection, with no redirects,
//! retries, authentication or cancellation registry. The backend and trust
//! store are the pull transport's (h12tiny-client-sync over Graviola, with
//! the platform's roots). A request Go's `http.ProxyFromEnvironment` would
//! send through a proxy goes through it: an https URL through a `CONNECT`
//! tunnel, an http one in absolute form, both as Go's `net/http` sends them.

use std::io::{self, Read, Write};
use std::net::{IpAddr, TcpStream, ToSocketAddrs};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rustls::client::ResolvesClientCert;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs1KeyDer, PrivatePkcs8KeyDer, PrivateSec1KeyDer, ServerName, UnixTime};
use rustls::sign::CertifiedKey;
use rustls::{DigitallySignedStruct, SignatureScheme};

/// How a client checks a server's certificate.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TlsVerification {
    /// Against the platform's trust store, as pulls are checked.
    #[default]
    System,
    /// Not at all: any chain and any name are accepted. The handshake
    /// signature is still checked against the certificate's key.
    Skip,
    /// Against the roots added alone, as a Go `tls.Config` whose `RootCAs`
    /// is a pool of its own: the platform's are not consulted.
    OwnRoots,
}

/// What a client trusts and presents in a handshake, as Go's `tls.Config`
/// holds it once a registry's certificate directory has been read.
#[derive(Clone, Debug, Default)]
pub struct TlsSettings {
    pub verification: TlsVerification,
    roots: Vec<CertificateDer<'static>>,
    identities: Vec<ClientIdentity>,
}

impl TlsSettings {
    /// `x509.CertPool.AppendCertsFromPEM`: trusts every `CERTIFICATE` block
    /// of `pem` that parses, skipping the rest, and says whether any did.
    pub fn append_roots_pem(&mut self, pem: &[u8]) -> bool {
        let before = self.roots.len();
        for cert in CertificateDer::pem_slice_iter(pem).filter_map(Result::ok) {
            if rustls::RootCertStore::empty().add(cert.clone()).is_ok() {
                self.roots.push(cert);
            }
        }
        self.roots.len() > before
    }

    /// Whether a handshake is the same without these settings.
    pub fn adds_nothing(&self) -> bool {
        self.verification == TlsVerification::System && self.roots.is_empty() && self.identities.is_empty()
    }

    /// The same identities, for a server whose certificate is not checked.
    pub(crate) fn unchecked(&self) -> TlsSettings {
        TlsSettings { verification: TlsVerification::Skip, roots: Vec::new(), identities: self.identities.clone() }
    }

    /// Offers `identity` to servers that ask for a client certificate,
    /// after those added before it.
    pub fn add_identity(&mut self, identity: ClientIdentity) {
        self.identities.push(identity);
    }

    pub(crate) fn client_config(&self) -> Result<rustls::ClientConfig, String> {
        let mut builder = h12tiny_client_sync::ClientTlsConfigBuilder::new();
        let system_alone = self.verification == TlsVerification::System && self.roots.is_empty();
        if !system_alone {
            // Replaced below.
            builder = builder.root_certificates(rustls::RootCertStore::empty());
        }
        let mut config = builder.build().map_err(|e| e.to_string())?;
        let provider = config.crypto_provider().clone();
        if self.verification == TlsVerification::Skip {
            config.dangerous().set_certificate_verifier(Arc::new(AnyCertificate(provider)));
        } else if !system_alone {
            let mut store = match self.verification {
                TlsVerification::System => h12tiny_tls_system::system_roots_snapshot(&provider).map_err(|e| e.to_string())?,
                _ => rustls::RootCertStore::empty(),
            };
            for root in &self.roots {
                store.add(root.clone()).map_err(|e| e.to_string())?;
            }
            let chains = match store.is_empty() {
                true => None,
                false => Some(rustls::client::WebPkiServerVerifier::builder_with_provider(Arc::new(store), provider.clone()).build().map_err(|e| e.to_string())?),
            };
            config.dangerous().set_certificate_verifier(Arc::new(OwnRoots { given: self.roots.clone(), chains, provider }));
        }
        if !self.identities.is_empty() {
            config.client_auth_cert_resolver = Arc::new(Identities(self.identities.iter().map(|i| i.0.clone()).collect()));
        }
        Ok(config)
    }
}

/// A certificate chain and its private key, offered for client
/// authentication.
#[derive(Clone, Debug)]
pub struct ClientIdentity(Arc<CertifiedKey>);

/// Why `tls.X509KeyPair` refuses a certificate and key, by its checks in
/// order.
#[derive(Debug, PartialEq, Eq)]
pub enum KeyPairError {
    /// The certificate input holds no PEM block.
    NoCertificatePem,
    /// The certificate input holds only a private key.
    KeyInCertificateInput,
    /// The certificate input holds no `CERTIFICATE` block, only these.
    NoCertificateBlock(Vec<String>),
    /// The key input holds no PEM block.
    NoKeyPem,
    /// The key input holds only a certificate.
    CertificateInKeyInput,
    /// The key input holds no block whose type ends in `PRIVATE KEY`, only these.
    NoKeyBlock(Vec<String>),
    /// The first certificate does not parse.
    MalformedCertificate,
    /// The key is neither PKCS #1, PKCS #8 nor SEC 1, or of no supported kind.
    UnparsableKey,
    /// The key is of another algorithm than the certificate's public key.
    KeyTypeMismatch,
    /// The key is not the certificate's public key's.
    KeyMismatch,
}

impl std::fmt::Display for KeyPairError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            KeyPairError::NoCertificatePem => f.write_str("the certificate input holds no PEM block"),
            KeyPairError::KeyInCertificateInput => f.write_str("the certificate input holds only a private key"),
            KeyPairError::NoCertificateBlock(kinds) => write!(f, "the certificate input holds no CERTIFICATE block, only {}", kinds.join(", ")),
            KeyPairError::NoKeyPem => f.write_str("the key input holds no PEM block"),
            KeyPairError::CertificateInKeyInput => f.write_str("the key input holds only a certificate"),
            KeyPairError::NoKeyBlock(kinds) => write!(f, "the key input holds no PRIVATE KEY block, only {}", kinds.join(", ")),
            KeyPairError::MalformedCertificate => f.write_str("the certificate does not parse"),
            KeyPairError::UnparsableKey => f.write_str("the private key does not parse"),
            KeyPairError::KeyTypeMismatch => f.write_str("the private key is of another algorithm than the certificate"),
            KeyPairError::KeyMismatch => f.write_str("the private key is not the certificate's"),
        }
    }
}

impl std::error::Error for KeyPairError {}

impl ClientIdentity {
    /// `tls.X509KeyPair`: every `CERTIFICATE` block of `cert_pem` as the
    /// chain, and the first block of `key_pem` whose type ends in
    /// `PRIVATE KEY`, which must belong to the chain's first certificate.
    ///
    /// # Errors
    ///
    /// [`KeyPairError`] names the check that failed.
    pub fn from_pem(cert_pem: &[u8], key_pem: &[u8]) -> Result<ClientIdentity, KeyPairError> {
        let mut chain = Vec::new();
        let mut skipped = Vec::new();
        for (kind, der) in pem_blocks(cert_pem) {
            if kind == "CERTIFICATE" {
                chain.push(CertificateDer::from(der));
            } else {
                skipped.push(kind);
            }
        }
        if chain.is_empty() {
            return Err(match skipped.as_slice() {
                [] => KeyPairError::NoCertificatePem,
                [only] if only.ends_with("PRIVATE KEY") => KeyPairError::KeyInCertificateInput,
                _ => KeyPairError::NoCertificateBlock(skipped),
            });
        }
        skipped.clear();
        let mut key = None;
        for (kind, der) in pem_blocks(key_pem) {
            if kind == "PRIVATE KEY" || kind.ends_with(" PRIVATE KEY") {
                key = Some(der);
                break;
            }
            skipped.push(kind);
        }
        let Some(key) = key else {
            return Err(match skipped.as_slice() {
                [] => KeyPairError::NoKeyPem,
                [only] if only == "CERTIFICATE" => KeyPairError::CertificateInKeyInput,
                _ => KeyPairError::NoKeyBlock(skipped),
            });
        };
        // Not through rustls, which reads no X.509 version 1.
        let leaf = public_key(&chain[0]).ok_or(KeyPairError::MalformedCertificate)?.to_vec();
        let provider = default_provider();
        let candidates = [PrivateKeyDer::Pkcs1(PrivatePkcs1KeyDer::from(key.clone())), PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.clone())), PrivateKeyDer::Sec1(PrivateSec1KeyDer::from(key))];
        let signing = candidates.into_iter().find_map(|k| provider.key_provider.load_private_key(k).ok()).ok_or(KeyPairError::UnparsableKey)?;
        let certified = CertifiedKey::new(chain, signing);
        let key = certified.key.public_key();
        match key.as_deref() {
            Some(key) if *key == leaf => {}
            key if key.and_then(spki_algorithm) != spki_algorithm(&leaf) => return Err(KeyPairError::KeyTypeMismatch),
            _ => return Err(KeyPairError::KeyMismatch),
        }
        Ok(ClientIdentity(Arc::new(certified)))
    }
}

/// `pem.Decode` repeated: each block's type and decoded bytes, skipping
/// blocks whose body does not decode.
fn pem_blocks(data: &[u8]) -> Vec<(String, Vec<u8>)> {
    let text = String::from_utf8_lossy(data);
    let mut blocks = Vec::new();
    let mut rest = text.as_ref();
    while let Some(start) = rest.find("-----BEGIN ") {
        let after = &rest[start + 11..];
        let Some(type_end) = after.find("-----") else { break };
        let kind = &after[..type_end];
        let body_start = &after[type_end + 5..];
        let end_marker = format!("-----END {kind}-----");
        let Some(end) = body_start.find(&end_marker) else {
            rest = body_start;
            continue;
        };
        let body = &body_start[..end];
        let encoded: String = if body.contains(':') { body.split_once("\n\n").or_else(|| body.split_once("\r\n\r\n")).map_or(body, |(_, b)| b) } else { body }.chars().filter(|c| !c.is_whitespace()).collect();
        if let Some(der) = crate::b64::decode(&encoded) {
            blocks.push((kind.to_owned(), der));
        }
        rest = &body_start[end + end_marker.len()..];
    }
    blocks
}

/// The algorithm OID of a DER `SubjectPublicKeyInfo`.
fn spki_algorithm(spki: &[u8]) -> Option<Vec<u8>> {
    let (_, inner) = der_element(spki, 0x30)?;
    let (_, algorithm) = der_element(inner, 0x30)?;
    let (oid, _) = der_element(algorithm, 0x06)?;
    Some(oid.to_vec())
}

/// The first DER element of `data`, which must have tag `tag`: the whole
/// element and its contents.
fn der_element(data: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    if *data.first()? != tag {
        return None;
    }
    let first = *data.get(1)?;
    let (length, header) = if first < 0x80 {
        (usize::from(first), 2)
    } else {
        let count = usize::from(first & 0x7f);
        if count == 0 || count > 4 {
            return None;
        }
        let length = data.get(2..2 + count)?.iter().fold(0usize, |n, b| (n << 8) | usize::from(*b));
        (length, 2 + count)
    };
    let end = header.checked_add(length)?;
    Some((data.get(..end)?, data.get(header..end)?))
}

/// The DER `Name` a certificate names as its issuer.
fn issuer_name(cert: &[u8]) -> Option<&[u8]> {
    let (_, certificate) = der_element(cert, 0x30)?;
    let (_, mut tbs) = der_element(certificate, 0x30)?;
    if let Some((version, _)) = der_element(tbs, 0xa0) {
        tbs = &tbs[version.len()..];
    }
    let (serial, _) = der_element(tbs, 0x02)?;
    tbs = &tbs[serial.len()..];
    let (signature, _) = der_element(tbs, 0x30)?;
    tbs = &tbs[signature.len()..];
    der_element(tbs, 0x30).map(|(name, _)| name)
}

/// Go's `getClientCertificate`: the first identity whose key can sign with
/// a scheme the server accepts and, when the server names the authorities
/// it accepts, one of whose certificates such an authority issued; none
/// otherwise.
#[derive(Debug)]
struct Identities(Vec<Arc<CertifiedKey>>);

impl ResolvesClientCert for Identities {
    fn resolve(&self, root_hint_subjects: &[&[u8]], sigschemes: &[SignatureScheme]) -> Option<Arc<CertifiedKey>> {
        self.0
            .iter()
            .find(|identity| {
                identity.key.choose_scheme(sigschemes).is_some()
                    && (root_hint_subjects.is_empty() || identity.cert.iter().any(|c| issuer_name(c).is_some_and(|issuer| root_hint_subjects.contains(&issuer))))
            })
            .cloned()
    }

    fn has_certs(&self) -> bool {
        !self.0.is_empty()
    }
}

fn default_provider() -> Arc<CryptoProvider> {
    let config = h12tiny_client_sync::ClientTlsConfigBuilder::new().root_certificates(rustls::RootCertStore::empty()).build().expect("a configuration with explicit empty roots builds");
    config.crypto_provider().clone()
}

/// A proxy URL as Go's `url.Parse` reads it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ProxyUrl {
    scheme: String,
    /// `URL.Host`: the name or bracketed address, and `:port` if given.
    host: String,
    user: Option<(String, String)>,
}

impl ProxyUrl {
    /// `URL.Hostname`.
    fn hostname(&self) -> &str {
        let host = match self.host.rfind(':') {
            Some(colon) if valid_optional_port(&self.host[colon..]) => &self.host[..colon],
            _ => self.host.as_str(),
        };
        host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host)
    }

    /// `URL.Port`.
    fn port(&self) -> &str {
        match self.host.rfind(':') {
            Some(colon) if valid_optional_port(&self.host[colon..]) && !self.host[colon..].contains(']') => &self.host[colon + 1..],
            _ => "",
        }
    }

    /// `net/http`'s `canonicalAddr`: where the proxy is dialed.
    fn address(&self) -> (String, u16) {
        let port = match self.port() {
            "" => match self.scheme.as_str() {
                "http" => 80,
                "https" => 443,
                "socks5" | "socks5h" => 1080,
                _ => 0,
            },
            given => given.parse().unwrap_or(0),
        };
        (self.hostname().to_owned(), port)
    }

    /// `connectMethod.proxyAuth`: Basic credentials from the userinfo.
    fn authorization(&self) -> Option<String> {
        self.user.as_ref().map(|(user, password)| format!("Basic {}", crate::b64::encode(format!("{user}:{password}").as_bytes())))
    }
}

fn valid_optional_port(port: &str) -> bool {
    port.is_empty() || port.strip_prefix(':').is_some_and(|p| p.bytes().all(|b| b.is_ascii_digit()))
}

/// The subset of Go's `url.Parse` a proxy URL needs: scheme, userinfo and
/// host, with Go's refusals of a control character, a bad scheme, a colon
/// in a schemeless first segment, a bad userinfo, a bad escape in the
/// userinfo, host, path or fragment, and a bad port.
fn parse_url(text: &str) -> Result<ProxyUrl, ()> {
    if text.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err(());
    }
    let (text, fragment) = text.split_once('#').unwrap_or((text, ""));
    unescape(fragment)?;
    let mut scheme = "";
    let mut rest = text;
    for (i, b) in text.bytes().enumerate() {
        match b {
            b'a'..=b'z' | b'A'..=b'Z' => {}
            b'0'..=b'9' | b'+' | b'-' | b'.' if i > 0 => {}
            b':' if i == 0 => return Err(()),
            b':' => {
                scheme = &text[..i];
                rest = &text[i + 1..];
                break;
            }
            _ => break,
        }
    }
    let rest = rest.split('?').next().unwrap_or("");
    if scheme.is_empty() && rest.split('/').next().unwrap_or("").contains(':') {
        return Err(());
    }
    let mut url = ProxyUrl { scheme: scheme.to_ascii_lowercase(), host: String::new(), user: None };
    if !scheme.is_empty() && !rest.starts_with('/') {
        return Ok(url);
    }
    let Some(after) = rest.strip_prefix("//") else {
        unescape(rest)?;
        return Ok(url);
    };
    let (authority, path) = after.split_at(after.find('/').unwrap_or(after.len()));
    unescape(path)?;
    let host = match authority.rfind('@') {
        Some(at) => {
            let userinfo = &authority[..at];
            if !userinfo.bytes().all(|b| b.is_ascii_alphanumeric() || b"-._:~!$&'()*+,;=%@".contains(&b)) {
                return Err(());
            }
            let (user, password) = userinfo.split_once(':').unwrap_or((userinfo, ""));
            url.user = Some((unescape(user)?, unescape(password)?));
            &authority[at + 1..]
        }
        None => authority,
    };
    if host.starts_with('[') {
        let close = host.rfind(']').ok_or(())?;
        if !valid_optional_port(&host[close + 1..]) {
            return Err(());
        }
    } else if let Some(colon) = host.rfind(':')
        && !valid_optional_port(&host[colon..])
    {
        return Err(());
    }
    url.host = unescape(host)?;
    Ok(url)
}

fn unescape(text: &str) -> Result<String, ()> {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = text.get(i + 1..i + 3).ok_or(())?;
            out.push(u8::from_str_radix(hex, 16).map_err(|_| ())?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| ())
}

/// `httpproxy.parseProxy`: the URL, else the URL with `http://` before it,
/// else none.
fn parse_proxy(value: &str) -> Option<ProxyUrl> {
    if value.is_empty() {
        return None;
    }
    let first = parse_url(value);
    if let Ok(url) = &first
        && !url.scheme.is_empty()
        && !url.host.is_empty()
    {
        return first.ok();
    }
    parse_url(&format!("http://{value}")).ok().or(first.ok())
}

#[derive(Clone, Debug)]
enum IpMatcher {
    Network(IpAddr, u32),
    Address(IpAddr, String),
}

#[derive(Clone, Debug)]
struct DomainMatcher {
    suffix: String,
    port: String,
    match_host: bool,
}

/// Go's `httpproxy.Config` after `ProxyFunc`: the proxies `HTTP_PROXY` and
/// `HTTPS_PROXY` name and the hosts `NO_PROXY` exempts.
#[derive(Clone, Debug, Default)]
pub struct Proxies {
    http: Option<ProxyUrl>,
    https: Option<ProxyUrl>,
    cgi: bool,
    ips: Vec<IpMatcher>,
    domains: Vec<DomainMatcher>,
    all: bool,
}

impl Proxies {
    /// No proxy for anything.
    pub fn none() -> Proxies {
        Proxies::default()
    }

    /// The configuration `httpproxy.FromEnvironment` reads: the values of
    /// `HTTP_PROXY`, `HTTPS_PROXY` and `NO_PROXY` (each else its lowercase
    /// name, an empty value counting as unset), and whether
    /// `REQUEST_METHOD` is set. A proxy value that does not parse is no
    /// proxy, as in Go.
    pub fn new(http_proxy: &str, https_proxy: &str, no_proxy: &str, cgi: bool) -> Proxies {
        let mut proxies = Proxies { http: parse_proxy(http_proxy), https: parse_proxy(https_proxy), cgi, ..Proxies::default() };
        for entry in no_proxy.split(',') {
            let entry = entry.trim().to_ascii_lowercase();
            if entry.is_empty() {
                continue;
            }
            if entry == "*" {
                proxies.all = true;
                return proxies;
            }
            if let Some((net, bits)) = parse_cidr(&entry) {
                proxies.ips.push(IpMatcher::Network(net, bits));
                continue;
            }
            let (mut host, port) = match split_host_port(&entry) {
                Some((host, _)) if host.is_empty() => continue,
                Some((host, port)) if host.starts_with('[') && host.ends_with(']') => (host[1..host.len() - 1].to_owned(), port),
                Some((host, port)) => (host, port),
                None => (entry.clone(), String::new()),
            };
            if let Ok(ip) = host.parse::<IpAddr>() {
                proxies.ips.push(IpMatcher::Address(ip, port));
                continue;
            }
            if let Some(stripped) = host.strip_prefix("*.") {
                host = format!(".{stripped}");
            }
            let match_host = !host.starts_with('.');
            let suffix = if match_host { format!(".{host}") } else { host };
            proxies.domains.push(DomainMatcher { suffix, port, match_host });
        }
        proxies
    }

    /// `proxyForURL`: the proxy a request to `scheme://host:port` goes
    /// through, if any.
    pub(crate) fn proxy_for(&self, scheme: &str, host: &str, port: u16) -> Result<Option<&ProxyUrl>, SendError> {
        let proxy = match scheme {
            "https" => self.https.as_ref(),
            "http" => {
                if self.http.is_some() && self.cgi {
                    return Err(SendError::ProxyInCgi);
                }
                self.http.as_ref()
            }
            _ => None,
        };
        let Some(proxy) = proxy else { return Ok(None) };
        Ok(self.use_proxy(host, &port.to_string()).then_some(proxy))
    }

    /// `useProxy`.
    fn use_proxy(&self, host: &str, port: &str) -> bool {
        if host == "localhost" {
            return false;
        }
        let ip = host.parse::<IpAddr>().ok();
        if ip.is_some_and(|ip| ip.is_loopback()) {
            return false;
        }
        if self.all {
            return false;
        }
        let host = host.trim().to_ascii_lowercase();
        if let Some(ip) = ip {
            let exempt = self.ips.iter().any(|m| match m {
                IpMatcher::Network(net, bits) => in_network(ip, *net, *bits),
                IpMatcher::Address(address, want) => *address == ip && (want.is_empty() || want == port),
            });
            if exempt {
                return false;
            }
            return true;
        }
        !self.domains.iter().any(|m| (host.ends_with(&m.suffix) || (m.match_host && host == m.suffix[1..])) && (m.port.is_empty() || m.port == port))
    }
}

/// `net.ParseCIDR`.
pub(crate) fn parse_cidr(text: &str) -> Option<(IpAddr, u32)> {
    let (net, bits) = text.split_once('/')?;
    let net = net.parse::<IpAddr>().ok()?;
    let width = if net.is_ipv4() { 32 } else { 128 };
    let bits = bits.parse::<u32>().ok().filter(|b| *b <= width && !bits.starts_with('+'))?;
    Some((net, bits))
}

/// `net.SplitHostPort`.
pub(crate) fn split_host_port(text: &str) -> Option<(String, String)> {
    if let Some(inner) = text.strip_prefix('[') {
        let close = inner.find(']')?;
        let port = inner[close + 1..].strip_prefix(':')?;
        if port.contains([':', '[', ']']) || inner[..close].contains(['[', ']']) {
            return None;
        }
        return Some((inner[..close].to_owned(), port.to_owned()));
    }
    let colon = text.rfind(':')?;
    let host = &text[..colon];
    if host.contains([':', '[', ']']) || text[colon + 1..].contains(['[', ']']) {
        return None;
    }
    Some((host.to_owned(), text[colon + 1..].to_owned()))
}

pub(crate) fn in_network(ip: IpAddr, net: IpAddr, bits: u32) -> bool {
    let (ip, net, width) = match (ip, net) {
        (IpAddr::V4(a), IpAddr::V4(b)) => (u128::from(u32::from(a)), u128::from(u32::from(b)), 32),
        (IpAddr::V6(a), IpAddr::V6(b)) => (u128::from(a), u128::from(b), 128),
        _ => return false,
    };
    let mask = if bits == 0 { 0 } else { (u128::MAX << (width - bits)) & (u128::MAX >> (128 - width)) };
    ip & mask == net & mask
}

/// One request: a method, an absolute `http` or `https` URL, headers in
/// order, and a body sent with its `Content-Length`.
#[derive(Debug)]
pub struct HttpRequest<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub headers: &'a [(String, String)],
    pub body: &'a [u8],
}

/// A response head; the body is read from the response itself.
pub struct HttpResponse {
    pub status: u16,
    /// The status line's reason phrase as `http` knows it ("" if none).
    pub reason: &'static str,
    pub headers: Vec<(String, String)>,
    body: Body,
}

enum Body {
    Direct(h12tiny_client_sync::ResponseBody),
    Proxied(ProxiedBody),
}

/// Ends a response's connection from another thread, whose read then fails.
pub(crate) enum Shutdown {
    Direct(h12tiny_client_sync::ResponseBodyShutdown),
    Proxied(TcpStream),
}

impl std::fmt::Debug for Shutdown {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Shutdown")
    }
}

impl Shutdown {
    pub(crate) fn shutdown(&self) -> io::Result<()> {
        match self {
            Shutdown::Direct(body) => body.shutdown(),
            Shutdown::Proxied(socket) => socket.shutdown(std::net::Shutdown::Both),
        }
    }
}

/// What a request sends after its head.
pub(crate) enum Outgoing<'a> {
    Bytes(&'a [u8]),
    /// So many bytes of a reader.
    Reader(&'a mut dyn Read, u64),
}

impl HttpResponse {
    /// The first value of a header, by case-insensitive name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub(crate) fn direct(response: http::Response<h12tiny_client_sync::ResponseBody>) -> HttpResponse {
        let status = response.status();
        let headers = response.headers().iter().map(|(k, v)| (k.as_str().to_owned(), String::from_utf8_lossy(v.as_bytes()).into_owned())).collect();
        HttpResponse { status: status.as_u16(), reason: status.canonical_reason().unwrap_or(""), headers, body: Body::Direct(response.into_body()) }
    }

    /// Whether the body has been read to its end, or there is none.
    pub(crate) fn is_complete(&self) -> bool {
        match &self.body {
            Body::Direct(body) => body.is_complete(),
            Body::Proxied(body) => matches!(body.mode, BodyMode::Empty | BodyMode::Length(0) | BodyMode::Chunked { done: true, .. }),
        }
    }

    /// Bounds each blocking read of the body.
    pub(crate) fn set_read_timeout(&mut self, timeout: Duration) -> io::Result<()> {
        match &mut self.body {
            Body::Direct(body) => body.set_read_timeout(Some(timeout)),
            Body::Proxied(body) => body.stream.socket().set_read_timeout(Some(timeout)),
        }
    }

    pub(crate) fn shutdown_handle(&self) -> io::Result<Shutdown> {
        Ok(match &self.body {
            Body::Direct(body) => Shutdown::Direct(body.shutdown_handle()?),
            Body::Proxied(body) => Shutdown::Proxied(body.stream.socket().try_clone()?),
        })
    }

    /// Every value of a header, in order.
    pub fn header_values<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a str> + 'a {
        self.headers.iter().filter(move |(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }
}

impl std::fmt::Debug for HttpResponse {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HttpResponse").field("status", &self.status).field("headers", &self.headers).finish_non_exhaustive()
    }
}

impl Read for HttpResponse {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        match &mut self.body {
            Body::Direct(body) => body.read(output),
            Body::Proxied(body) => body.read(output),
        }
    }
}

/// Why a request got no response.
#[derive(Debug)]
pub enum SendError {
    /// No address of the host accepted a connection; the last one's error.
    Connect(io::Error),
    /// The server answered the TLS handshake with something that is not
    /// TLS, as a plain HTTP server does.
    NotTls,
    /// The server answered the TLS handshake with something that is
    /// neither TLS nor an HTTP response beginning with `HTTP/`.
    NotTlsRecord,
    /// The certificate chain leads to no trusted root.
    UnknownAuthority,
    /// The system verifier could not construct a chain to the issuer.
    PlatformChainFailure(String),
    /// The server ended the TLS session with this alert.
    RemoteAlert(u8),
    /// The certificate is not for `host`: the DNS names and IP addresses
    /// it is for.
    NameMismatch { host: String, dns: Vec<String>, ips: Vec<String> },
    /// The certificate has no subject alternative names, and its common
    /// name is the host, which Go no longer reads.
    LegacyCommonName,
    /// The certificate is not valid at `now`, seconds since the Unix epoch:
    /// it ended at `bound` (`expired`), or begins at it.
    Validity { now: u64, bound: u64, expired: bool },
    /// The server closed the connection inside the TLS handshake.
    Eof,
    /// Another TLS failure, in rustls's words.
    Tls(String),
    /// Writing the request or reading the response head took longer than
    /// the request's timeout.
    Timeout,
    /// The proxy at `host:port` could not be reached: `cause` is why the
    /// connection to it, or the TLS handshake with it, failed.
    ProxyConnect { host: String, port: u16, cause: Box<SendError> },
    /// The proxy refused the tunnel; the reason phrase of its status line,
    /// none if it gave none.
    ProxyRefused(Option<String>),
    /// The proxy's answer to the tunnel request is not an HTTP response.
    ProxyAnswer(AnswerError),
    /// `REQUEST_METHOD` is set, so `HTTP_PROXY` may not be used.
    ProxyInCgi,
    /// The SOCKS5 handshake with the proxy at `proxy` (an address) for
    /// `target` (`host:port`) failed.
    Socks { proxy: String, target: String, failure: SocksFailure },
    /// Anything else, in h12tiny's words.
    Other(String),
}

/// How a response head read over a proxy connection is broken, as Go's
/// `http.ReadResponse` sees it.
#[derive(Debug, PartialEq, Eq)]
pub enum AnswerError {
    /// The connection ended before the head did.
    Truncated,
    /// The status line has no space.
    MalformedResponse(String),
    /// The status code is not three digits.
    MalformedStatusCode(String),
    /// A header line has no colon.
    MalformedHeader(String),
}

impl std::error::Error for AnswerError {}

impl std::fmt::Display for AnswerError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AnswerError::Truncated => f.write_str("the connection ended inside the response head"),
            AnswerError::MalformedResponse(line) => write!(f, "malformed HTTP response {line:?}"),
            AnswerError::MalformedStatusCode(code) => write!(f, "malformed HTTP status code {code:?}"),
            AnswerError::MalformedHeader(line) => write!(f, "malformed MIME header line: {line}"),
        }
    }
}

/// Why a SOCKS5 handshake failed, in the words of Go's SOCKS client.
#[derive(Debug, PartialEq, Eq)]
pub enum SocksFailure {
    /// The proxy closed the connection before answering at all.
    Eof,
    /// The proxy closed the connection inside an answer.
    UnexpectedEof,
    Version(u8),
    NoAcceptableMethods,
    /// The user or password is empty or longer than 255 bytes.
    InvalidCredentials,
    AuthVersion,
    AuthFailed,
    UnsupportedAuth(u8),
    FqdnTooLong,
    /// The proxy's reply code to the connect request.
    Reply(u8),
    NonZeroReserved,
    AddressType(u8),
    /// Reading or writing the connection failed.
    Io(String),
}

impl std::error::Error for SocksFailure {}

impl std::fmt::Display for SocksFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SocksFailure::Eof => f.write_str("EOF"),
            SocksFailure::UnexpectedEof => f.write_str("unexpected EOF"),
            SocksFailure::Version(v) => write!(f, "unexpected protocol version {v}"),
            SocksFailure::NoAcceptableMethods => f.write_str("no acceptable authentication methods"),
            SocksFailure::InvalidCredentials => f.write_str("invalid username/password"),
            SocksFailure::AuthVersion => f.write_str("invalid username/password version"),
            SocksFailure::AuthFailed => f.write_str("username/password authentication failed"),
            SocksFailure::UnsupportedAuth(m) => write!(f, "unsupported authentication method {m}"),
            SocksFailure::FqdnTooLong => f.write_str("FQDN too long"),
            SocksFailure::Reply(code) => {
                let text = match code {
                    1 => "general SOCKS server failure".to_owned(),
                    2 => "connection not allowed by ruleset".to_owned(),
                    3 => "network unreachable".to_owned(),
                    4 => "host unreachable".to_owned(),
                    5 => "connection refused".to_owned(),
                    6 => "TTL expired".to_owned(),
                    7 => "command not supported".to_owned(),
                    8 => "address type not supported".to_owned(),
                    other => format!("unknown code: {other}"),
                };
                write!(f, "unknown error {text}")
            }
            SocksFailure::NonZeroReserved => f.write_str("non-zero reserved field"),
            SocksFailure::AddressType(t) => write!(f, "unknown address type {t}"),
            SocksFailure::Io(text) => f.write_str(text),
        }
    }
}

/// Go's `socksDialer.connect` with the `CONNECT` command: offers no
/// authentication, or username and password authentication too when
/// `user` is given, then asks for `host:port`.
fn socks_connect(stream: &mut Stream, user: Option<&(String, String)>, host: &str, port: u16) -> Result<(), SocksFailure> {
    let io = |e: io::Error| match e.kind() {
        io::ErrorKind::UnexpectedEof => SocksFailure::UnexpectedEof,
        _ => SocksFailure::Io(e.to_string()),
    };
    let read_full = |stream: &mut Stream, buf: &mut [u8]| -> Result<(), SocksFailure> {
        let mut filled = 0;
        while filled < buf.len() {
            match stream.read(&mut buf[filled..]).map_err(io)? {
                0 if filled == 0 => return Err(SocksFailure::Eof),
                0 => return Err(SocksFailure::UnexpectedEof),
                n => filled += n,
            }
        }
        Ok(())
    };
    let greeting: &[u8] = if user.is_some() { &[5, 2, 0, 2] } else { &[5, 1, 0] };
    stream.write_all(greeting).map_err(io)?;
    let mut reply = [0u8; 2];
    read_full(stream, &mut reply)?;
    if reply[0] != 5 {
        return Err(SocksFailure::Version(reply[0]));
    }
    if reply[1] == 0xff {
        return Err(SocksFailure::NoAcceptableMethods);
    }
    if let Some((name, password)) = user {
        match reply[1] {
            0 => {}
            2 => {
                if name.is_empty() || name.len() > 255 || password.len() > 255 {
                    return Err(SocksFailure::InvalidCredentials);
                }
                let mut auth = vec![1, name.len() as u8];
                auth.extend_from_slice(name.as_bytes());
                auth.push(password.len() as u8);
                auth.extend_from_slice(password.as_bytes());
                stream.write_all(&auth).map_err(io)?;
                read_full(stream, &mut reply)?;
                if reply[0] != 1 {
                    return Err(SocksFailure::AuthVersion);
                }
                if reply[1] != 0 {
                    return Err(SocksFailure::AuthFailed);
                }
            }
            other => return Err(SocksFailure::UnsupportedAuth(other)),
        }
    }
    let mut request = vec![5, 1, 0];
    match host.parse::<IpAddr>() {
        Ok(IpAddr::V4(v4)) => {
            request.push(1);
            request.extend_from_slice(&v4.octets());
        }
        Ok(IpAddr::V6(v6)) => match v6.to_ipv4_mapped() {
            Some(v4) => {
                request.push(1);
                request.extend_from_slice(&v4.octets());
            }
            None => {
                request.push(4);
                request.extend_from_slice(&v6.octets());
            }
        },
        Err(_) => {
            if host.len() > 255 {
                return Err(SocksFailure::FqdnTooLong);
            }
            request.push(3);
            request.push(host.len() as u8);
            request.extend_from_slice(host.as_bytes());
        }
    }
    request.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&request).map_err(io)?;
    let mut head = [0u8; 4];
    read_full(stream, &mut head)?;
    if head[0] != 5 {
        return Err(SocksFailure::Version(head[0]));
    }
    if head[1] != 0 {
        return Err(SocksFailure::Reply(head[1]));
    }
    if head[2] != 0 {
        return Err(SocksFailure::NonZeroReserved);
    }
    let length = match head[3] {
        1 => 4 + 2,
        4 => 16 + 2,
        3 => {
            let mut n = [0u8; 1];
            read_full(stream, &mut n)?;
            usize::from(n[0]) + 2
        }
        other => return Err(SocksFailure::AddressType(other)),
    };
    let mut bound = vec![0u8; length];
    read_full(stream, &mut bound)
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::Connect(e) => write!(f, "connection failed: {e}"),
            SendError::NotTls => f.write_str("the server answered TLS with something else"),
            SendError::NotTlsRecord => f.write_str("the server answered TLS with something that is not HTTP either"),
            SendError::UnknownAuthority => f.write_str("the server's certificate chain leads to no trusted root"),
            SendError::PlatformChainFailure(message) => f.write_str(message),
            SendError::RemoteAlert(code) => write!(f, "the server sent TLS alert {code}"),
            SendError::NameMismatch { host, dns, ips } => write!(f, "the certificate is for {:?} {:?}, not {host}", dns, ips),
            SendError::LegacyCommonName => f.write_str("the certificate names the host only in its legacy common name"),
            SendError::Validity { now, bound, expired: true } => write!(f, "the certificate expired at {bound}, before {now}"),
            SendError::Validity { now, bound, expired: false } => write!(f, "the certificate is valid from {bound}, after {now}"),
            SendError::Eof => f.write_str("the server closed the connection inside the TLS handshake"),
            SendError::Tls(text) => write!(f, "TLS failed: {text}"),
            SendError::Timeout => f.write_str("the request timed out"),
            SendError::ProxyConnect { host, port, cause } => write!(f, "the proxy {host}:{port} could not be reached: {cause}"),
            SendError::ProxyRefused(Some(reason)) => write!(f, "the proxy refused the tunnel: {reason}"),
            SendError::ProxyRefused(None) => f.write_str("the proxy refused the tunnel with no reason"),
            SendError::ProxyAnswer(e) => write!(f, "the proxy's answer is not HTTP: {e}"),
            SendError::ProxyInCgi => f.write_str("HTTP_PROXY is not used while REQUEST_METHOD is set"),
            SendError::Socks { proxy, target, failure } => write!(f, "socks connect tcp {proxy}->{target}: {failure}"),
            SendError::Other(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for SendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SendError::Connect(e) => Some(e),
            SendError::ProxyConnect { cause, .. } => Some(cause.as_ref()),
            _ => None,
        }
    }
}

/// A blocking HTTP/1.1 client.
pub struct HttpClient {
    client: h12tiny_client_sync::Client,
    tls: Arc<rustls::ClientConfig>,
    connect_timeout: Duration,
    proxies: Proxies,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HttpClient(h12tiny)")
    }
}

impl HttpClient {
    /// A client whose connections, TLS handshakes included, must be made
    /// within `connect_timeout`, and which sends a request through the
    /// proxy `proxies` chooses for its URL.
    ///
    /// # Errors
    ///
    /// With [`TlsVerification::System`] the platform's trust store is read
    /// now, and a store that cannot be read is an error; a zero
    /// `connect_timeout` is one too.
    pub fn new(tls: &TlsSettings, connect_timeout: Duration, proxies: Proxies) -> Result<HttpClient, String> {
        let config = tls.client_config()?;
        let client = h12tiny_client_sync::Client::builder().connect_timeout(connect_timeout).map_err(|e| e.to_string())?.tls_config(config.clone()).build();
        Ok(HttpClient { client, tls: Arc::new(config), connect_timeout, proxies })
    }

    /// Sends one request. `timeout` bounds writing it and reading the
    /// response head, not the body.
    ///
    /// # Errors
    ///
    /// [`SendError`] says why no response arrived.
    pub fn send(&self, request: HttpRequest<'_>, timeout: Option<Duration>) -> Result<HttpResponse, SendError> {
        let built = build(&request)?;
        let uri = built.uri().clone();
        let scheme = uri.scheme_str().unwrap_or_default().to_ascii_lowercase();
        let host = uri.host().unwrap_or_default();
        let host = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
        let port = uri.port_u16().unwrap_or(if scheme == "https" { 443 } else { 80 });
        match self.proxies.proxy_for(&scheme, host, port)? {
            None => {
                let response = match self.client.request_with_timeout(built, timeout).map_err(classify) {
                    Ok(response) => response,
                    Err(error) if names_nothing(&error) => {
                        let legacy = connect_tcp(host, port, self.connect_timeout).is_ok_and(|tcp| relies_on_common_name(&self.tls, tcp, host, self.connect_timeout));
                        return Err(if legacy { SendError::LegacyCommonName } else { error });
                    }
                    Err(error) => return Err(error),
                };
                Ok(HttpResponse::direct(response))
            }
            Some(proxy) => {
                let (head, body) = built.into_parts();
                let tunnel = Tunnel { tls: &self.tls, connect_timeout: self.connect_timeout };
                tunnel.send(proxy, head, Outgoing::Bytes(&body), &scheme, host, port, timeout)
            }
        }
    }
}

/// What a connection through a proxy is made with.
pub(crate) struct Tunnel<'a> {
    pub(crate) tls: &'a Arc<rustls::ClientConfig>,
    pub(crate) connect_timeout: Duration,
}

impl Tunnel<'_> {
    /// `Transport.dialConn` with a proxy, then the request on the
    /// connection it made.
    #[expect(clippy::too_many_arguments, reason = "the URL's parts, which the caller has at hand")]
    pub(crate) fn send(&self, proxy: &ProxyUrl, request: http::request::Parts, body: Outgoing<'_>, scheme: &str, host: &str, port: u16, timeout: Option<Duration>) -> Result<HttpResponse, SendError> {
        let (proxy_host, proxy_port) = proxy.address();
        let unreachable = |cause: SendError| SendError::ProxyConnect { host: proxy_host.clone(), port: proxy_port, cause: Box::new(cause) };
        let tcp = connect_tcp(&proxy_host, proxy_port, self.connect_timeout).map_err(|e| unreachable(SendError::Connect(e)))?;
        let mut stream = Stream::Tcp(tcp);
        if proxy.scheme == "https" {
            stream = self.handshake(stream, &proxy_host).map_err(unreachable)?;
        }
        if matches!(proxy.scheme.as_str(), "socks5" | "socks5h") {
            let address = stream.socket().peer_addr().map(|a| a.to_string()).unwrap_or_else(|_| join_host_port(&proxy_host, proxy_port));
            stream.arm(Instant::now() + self.connect_timeout)?;
            socks_connect(&mut stream, proxy.user.as_ref(), host, port).map_err(|failure| SendError::Socks { proxy: address, target: join_host_port(host, port), failure })?;
            stream.disarm()?;
            if scheme == "https" {
                stream = self.handshake(stream, host)?;
            }
            return exchange(stream, request, body, Target::Origin, None, timeout);
        }
        let authorization = proxy.authorization();
        if scheme == "https" {
            let authority = join_host_port(host, port);
            let mut connect = format!("CONNECT {authority} HTTP/1.1\r\nHost: {authority}\r\nUser-Agent: Go-http-client/1.1\r\n");
            if let Some(value) = &authorization {
                connect.push_str(&format!("Proxy-Authorization: {value}\r\n"));
            }
            connect.push_str("\r\n");
            let deadline = Instant::now() + self.connect_timeout;
            stream.write_all_by(connect.as_bytes(), deadline)?;
            let head = read_head(&mut stream, &mut Vec::new(), deadline)?;
            let (code, reason, _) = parse_head(&head).map_err(SendError::ProxyAnswer)?;
            if code != 200 {
                return Err(SendError::ProxyRefused(reason));
            }
            stream = self.handshake(stream, host)?;
            exchange(stream, request, body, Target::Origin, None, timeout)
        } else {
            exchange(stream, request, body, Target::Absolute, authorization, timeout)
        }
    }

    /// A TLS handshake over `stream` for `server`, within the connect
    /// timeout.
    fn handshake(&self, mut stream: Stream, server: &str) -> Result<Stream, SendError> {
        let session = handshake(self.tls, &mut stream, server, Some(Instant::now() + self.connect_timeout))?;
        Ok(Stream::Tls(Box::new(rustls::StreamOwned::new(session, stream))))
    }
}

/// A client handshake with `server` over `stream`, bounded by `deadline`
/// when one is given. An answer that is not TLS is told apart by its first
/// five bytes, as Go's `net/http` tells `HTTP/` from other bytes.
fn handshake(config: &Arc<rustls::ClientConfig>, stream: &mut Stream, server: &str, deadline: Option<Instant>) -> Result<rustls::ClientConnection, SendError> {
    let name = ServerName::try_from(server.to_owned()).map_err(|e| SendError::Tls(e.to_string()))?;
    let mut session = rustls::ClientConnection::new(config.clone(), name).map_err(|e| classify_tls(&e))?;
    let mut first = Vec::new();
    while session.is_handshaking() {
        match deadline {
            Some(deadline) => stream.arm(deadline)?,
            None => stream.disarm()?,
        }
        let mut recording = FirstBytes { stream, first: &mut first };
        session.complete_io(&mut recording).map_err(|e| match e.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()) {
            Some(tls) => match classify_tls(tls) {
                SendError::NotTls if !first.starts_with(b"HTTP/") => SendError::NotTlsRecord,
                other => other,
            },
            None if matches!(e.kind(), io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock) => SendError::Timeout,
            None if e.kind() == io::ErrorKind::UnexpectedEof => SendError::Eof,
            None => SendError::Tls(e.to_string()),
        })?;
    }
    stream.disarm()?;
    Ok(session)
}

/// A TLS client for raw connections, such as an engine's API over TCP: Go's
/// `tls.Client` with the `tls.Config` [`TlsSettings`] describe, offering no
/// ALPN protocol, as Go's `net/http` offers none on a transport with its own
/// `TLSClientConfig`.
#[derive(Clone)]
pub struct TlsConnector(Arc<rustls::ClientConfig>);

impl std::fmt::Debug for TlsConnector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TlsConnector(rustls)")
    }
}

impl TlsConnector {
    /// # Errors
    ///
    /// With [`TlsVerification::System`] the platform's trust store is read
    /// now, and a store that cannot be read is an error.
    pub fn new(settings: &TlsSettings) -> Result<TlsConnector, String> {
        let mut config = settings.client_config()?;
        config.alpn_protocols.clear();
        Ok(TlsConnector(Arc::new(config)))
    }

    /// The handshake with `server`, a name or an IP address, over `tcp`;
    /// `timeout` bounds it when given.
    ///
    /// # Errors
    ///
    /// [`SendError`] says why the handshake failed.
    pub fn connect(&self, tcp: TcpStream, server: &str, timeout: Option<Duration>) -> Result<TlsStream, SendError> {
        let peer = tcp.peer_addr();
        let mut stream = Stream::Tcp(tcp);
        let session = match handshake(&self.0, &mut stream, server, timeout.map(|t| Instant::now() + t)) {
            Ok(session) => session,
            Err(error) if names_nothing(&error) => {
                let limit = timeout.unwrap_or(LEGACY_PROBE_TIMEOUT);
                let legacy = peer.and_then(|addr| TcpStream::connect_timeout(&addr, limit)).is_ok_and(|tcp| relies_on_common_name(&self.0, tcp, server, limit));
                return Err(if legacy { SendError::LegacyCommonName } else { error });
            }
            Err(error) => return Err(error),
        };
        let Stream::Tcp(socket) = stream else { unreachable!("the handshake keeps the stream it was given") };
        Ok(TlsStream(Arc::new(TlsShared { socket, session: Mutex::new(session), reading: Mutex::new(Vec::new()), writing: Mutex::new(()) })))
    }
}

/// A TLS session over a TCP connection that, as Go's `tls.Conn`, one thread
/// may read while another writes. A clone is another handle to the same
/// session.
///
/// Reading returns the end of the stream at a close_notify and also when
/// the server closes the connection between records, as Go accepts. A TLS
/// failure is an [`io::Error`] whose inner error is the [`SendError`].
#[derive(Clone)]
pub struct TlsStream(Arc<TlsShared>);

struct TlsShared {
    socket: TcpStream,
    session: Mutex<rustls::ClientConnection>,
    /// Held by the one reader, with the bytes it read from the socket and
    /// has not yet given the session: it takes more only once the
    /// plaintext it holds has been read.
    reading: Mutex<Vec<u8>>,
    /// Held while records are written, so they reach the socket in order.
    writing: Mutex<()>,
}

impl std::fmt::Debug for TlsStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("TlsStream").field(&self.0.socket).finish()
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().expect("a thread panicked while it held a TLS session's lock")
}

fn tls_io_error(error: &rustls::Error) -> io::Error {
    io::Error::other(classify_tls(error))
}

impl TlsStream {
    /// The TCP connection the session runs over.
    pub fn socket(&self) -> &TcpStream {
        &self.0.socket
    }

    /// Writes what the session has queued, in order.
    fn send_queued(&self) -> io::Result<()> {
        let _writing = lock(&self.0.writing);
        let mut queued = Vec::new();
        {
            let mut session = lock(&self.0.session);
            while session.wants_write() {
                session.write_tls(&mut queued)?;
            }
        }
        (&self.0.socket).write_all(&queued)
    }

    /// Go's `CloseWrite` for [`Shutdown::Write`](std::net::Shutdown):
    /// a close_notify, with the TCP connection left open. Otherwise the
    /// TCP connection's own shutdown, which ends a read another thread waits
    /// in.
    ///
    /// # Errors
    ///
    /// Writing the close_notify or shutting the socket down failed.
    pub fn shutdown(&self, how: std::net::Shutdown) -> io::Result<()> {
        if how != std::net::Shutdown::Write {
            return self.0.socket.shutdown(how);
        }
        lock(&self.0.session).send_close_notify();
        self.send_queued()
    }
}

impl Read for &TlsStream {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        let mut pending = lock(&self.0.reading);
        loop {
            match lock(&self.0.session).reader().read(output) {
                Ok(n) => return Ok(n),
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(0),
                Err(e) => return Err(e),
            }
            let ended = if pending.is_empty() {
                let mut raw = vec![0u8; 16 * 1024];
                let n = (&self.0.socket).read(&mut raw)?;
                pending.extend_from_slice(&raw[..n]);
                n == 0
            } else {
                false
            };
            let queued = {
                let mut session = lock(&self.0.session);
                let mut input = &pending[..];
                session.read_tls(&mut input)?;
                let used = pending.len() - input.len();
                pending.drain(..used);
                if ended || used > 0 {
                    session.process_new_packets().map_err(|e| tls_io_error(&e))?;
                }
                session.wants_write()
            };
            if queued {
                self.send_queued()?;
            }
        }
    }
}

impl Write for &TlsStream {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        let _writing = lock(&self.0.writing);
        let mut queued = Vec::new();
        let n = {
            let mut session = lock(&self.0.session);
            let n = session.writer().write(input)?;
            while session.wants_write() {
                session.write_tls(&mut queued)?;
            }
            n
        };
        (&self.0.socket).write_all(&queued)?;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl Read for TlsStream {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        (&*self).read(output)
    }
}

impl Write for TlsStream {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        (&*self).write(input)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// How long the second handshake that reads a refused certificate may
/// take when the first had no limit.
const LEGACY_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

/// A name mismatch where webpki found no name at all in the certificate,
/// which Go reads further: a certificate without subject alternative names
/// whose common name is the host fails with its own words.
fn names_nothing(error: &SendError) -> bool {
    matches!(error, SendError::NameMismatch { dns, ips, .. } if dns.is_empty() && ips.is_empty())
}

/// Go's `HostnameError` legacy case, for a server whose certificate
/// webpki found no name in: a second handshake over `tcp` reads the
/// certificate, which then has no subject alternative names extension and
/// a common name `matchHostnames` matches with `server`.
fn relies_on_common_name(config: &Arc<rustls::ClientConfig>, tcp: TcpStream, server: &str, timeout: Duration) -> bool {
    let capture = Arc::new(Capture { provider: default_provider(), leaf: Mutex::new(None) });
    let mut probe = (**config).clone();
    probe.dangerous().set_certificate_verifier(capture.clone());
    let mut stream = Stream::Tcp(tcp);
    let _refused = handshake(&Arc::new(probe), &mut stream, server, Some(Instant::now() + timeout));
    let Some(leaf) = lock(&capture.leaf).take() else { return false };
    let Some((common_name, alternative_names)) = names_of(&leaf) else { return false };
    !alternative_names && match_hostnames(&common_name, server)
}

/// A verifier that keeps the server's certificate and refuses it, so a
/// handshake ends once the certificate has been read.
#[derive(Debug)]
struct Capture {
    provider: Arc<CryptoProvider>,
    leaf: Mutex<Option<Vec<u8>>>,
}

impl ServerCertVerifier for Capture {
    fn verify_server_cert(&self, end_entity: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        *lock(&self.leaf) = Some(end_entity.as_ref().to_vec());
        Err(rustls::Error::General("the certificate was read".to_owned()))
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// A DER certificate's subject common name, the last as Go's `pkix.Name`
/// keeps it, and whether it has a subject alternative names extension.
fn names_of(cert: &[u8]) -> Option<(String, bool)> {
    const COMMON_NAME: &[u8] = &[0x55, 0x04, 0x03];
    const ALTERNATIVE_NAMES: &[u8] = &[0x55, 0x1d, 0x11];
    let (_, certificate) = der_element(cert, 0x30)?;
    let (_, mut tbs) = der_element(certificate, 0x30)?;
    if let Some((version, _)) = der_element(tbs, 0xa0) {
        tbs = &tbs[version.len()..];
    }
    for tag in [0x02, 0x30, 0x30, 0x30] {
        let (skipped, _) = der_element(tbs, tag)?;
        tbs = &tbs[skipped.len()..];
    }
    let (subject, mut names) = der_element(tbs, 0x30)?;
    tbs = &tbs[subject.len()..];
    let mut common_name = String::new();
    while let Some((set, mut attributes)) = der_element(names, 0x31) {
        names = &names[set.len()..];
        while let Some((attribute, contents)) = der_element(attributes, 0x30) {
            attributes = &attributes[attribute.len()..];
            let Some((oid, oid_value)) = der_element(contents, 0x06) else { continue };
            if oid_value == COMMON_NAME {
                common_name = der_any(&contents[oid.len()..]).map(|value| String::from_utf8_lossy(value).into_owned()).unwrap_or_default();
            }
        }
    }
    let (spki, _) = der_element(tbs, 0x30)?;
    tbs = &tbs[spki.len()..];
    let mut alternative_names = false;
    while let Some(first) = tbs.first() {
        let (element, contents) = der_element(tbs, *first)?;
        tbs = &tbs[element.len()..];
        if *first != 0xa3 {
            continue;
        }
        let (_, mut extensions) = der_element(contents, 0x30)?;
        while let Some((extension, fields)) = der_element(extensions, 0x30) {
            extensions = &extensions[extension.len()..];
            alternative_names |= der_element(fields, 0x06).is_some_and(|(_, oid)| oid == ALTERNATIVE_NAMES);
        }
    }
    Some((common_name, alternative_names))
}

/// The contents of the DER element `data` begins with, whatever its tag.
fn der_any(data: &[u8]) -> Option<&[u8]> {
    der_element(data, *data.first()?).map(|(_, contents)| contents)
}

/// Go's `matchHostnames`: equal labels, ASCII case aside, with a leading
/// `*` label matching any one label; the host's trailing dot ignored.
fn match_hostnames(pattern: &str, host: &str) -> bool {
    let pattern = pattern.to_ascii_lowercase();
    let host = host.strip_suffix('.').unwrap_or(host).to_ascii_lowercase();
    if pattern.is_empty() || host.is_empty() {
        return false;
    }
    let (patterns, hosts): (Vec<&str>, Vec<&str>) = (pattern.split('.').collect(), host.split('.').collect());
    patterns.len() == hosts.len() && patterns.iter().zip(&hosts).enumerate().all(|(i, (p, h))| (i == 0 && *p == "*") || p == h)
}

fn build(request: &HttpRequest<'_>) -> Result<http::Request<Vec<u8>>, SendError> {
    let method = http::Method::from_bytes(request.method.as_bytes()).map_err(|_| SendError::Other(format!("unsupported method {}", request.method)))?;
    let mut builder = http::Request::builder().method(method).uri(request.url);
    for (name, value) in request.headers {
        let name = http::HeaderName::from_bytes(name.as_bytes()).map_err(|e| SendError::Other(format!("header name {name}: {e}")))?;
        let value = http::HeaderValue::from_str(value).map_err(|e| SendError::Other(format!("header {name}: {e}")))?;
        builder = builder.header(name, value);
    }
    builder.body(request.body.to_vec()).map_err(|e| SendError::Other(e.to_string()))
}

fn join_host_port(host: &str, port: u16) -> String {
    if host.contains(':') { format!("[{host}]:{port}") } else { format!("{host}:{port}") }
}

fn connect_tcp(host: &str, port: u16, timeout: Duration) -> io::Result<TcpStream> {
    let mut last = None;
    for address in (host, port).to_socket_addrs()? {
        match TcpStream::connect_timeout(&address, timeout) {
            Ok(stream) => return Ok(stream),
            Err(e) => last = Some(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "could not resolve the proxy host to a socket address")))
}

/// A stream that keeps the first five bytes read from it: a TLS record
/// header, which Go's `net/http` compares with `HTTP/`.
struct FirstBytes<'a> {
    stream: &'a mut Stream,
    first: &'a mut Vec<u8>,
}

impl Read for FirstBytes<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        let n = self.stream.read(output)?;
        let room = 5usize.saturating_sub(self.first.len()).min(n);
        self.first.extend_from_slice(&output[..room]);
        Ok(n)
    }
}

impl Write for FirstBytes<'_> {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        self.stream.write(input)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stream.flush()
    }
}

/// A connection to a proxy, or a TLS session over one.
enum Stream {
    Tcp(TcpStream),
    Tls(Box<rustls::StreamOwned<rustls::ClientConnection, Stream>>),
}

impl Stream {
    fn socket(&self) -> &TcpStream {
        match self {
            Stream::Tcp(tcp) => tcp,
            Stream::Tls(tls) => tls.sock.socket(),
        }
    }

    /// Bounds the next reads and writes by `deadline`.
    fn arm(&self, deadline: Instant) -> Result<(), SendError> {
        let left = deadline.checked_duration_since(Instant::now()).filter(|d| !d.is_zero()).ok_or(SendError::Timeout)?;
        let socket = self.socket();
        socket.set_read_timeout(Some(left)).and_then(|()| socket.set_write_timeout(Some(left))).map_err(|e| SendError::Other(e.to_string()))
    }

    fn disarm(&self) -> Result<(), SendError> {
        let socket = self.socket();
        socket.set_read_timeout(None).and_then(|()| socket.set_write_timeout(None)).map_err(|e| SendError::Other(e.to_string()))
    }

    fn write_all_by(&mut self, data: &[u8], deadline: Instant) -> Result<(), SendError> {
        self.arm(deadline)?;
        self.write_all(data).and_then(|()| self.flush()).map_err(io_send_error)
    }
}

impl Read for Stream {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(tcp) => tcp.read(output),
            Stream::Tls(tls) => tls.read(output),
        }
    }
}

impl Write for Stream {
    fn write(&mut self, input: &[u8]) -> io::Result<usize> {
        match self {
            Stream::Tcp(tcp) => tcp.write(input),
            Stream::Tls(tls) => tls.write(input),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Stream::Tcp(tcp) => tcp.flush(),
            Stream::Tls(tls) => tls.flush(),
        }
    }
}

fn io_send_error(error: io::Error) -> SendError {
    if let Some(tls) = error.get_ref().and_then(|inner| inner.downcast_ref::<rustls::Error>()) {
        return classify_tls(tls);
    }
    match error.kind() {
        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock => SendError::Timeout,
        _ => SendError::Other(error.to_string()),
    }
}

/// How the request target is written: in origin form inside a tunnel, in
/// absolute form to a proxy that forwards it.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Target {
    Origin,
    Absolute,
}

const MAX_HEAD: usize = 64 * 1024;

/// One request and its response head on `stream`, with the headers
/// h12tiny-client-sync adds on a direct connection (`Host`,
/// `Content-Length`, `Connection: close`) and a proxy's credentials last.
fn exchange(mut stream: Stream, mut parts: http::request::Parts, body: Outgoing<'_>, target: Target, authorization: Option<String>, timeout: Option<Duration>) -> Result<HttpResponse, SendError> {
    let length = match &body {
        Outgoing::Bytes(bytes) => bytes.len() as u64,
        Outgoing::Reader(_, length) => *length,
    };
    let head_request = parts.method == http::Method::HEAD;
    if !parts.headers.contains_key(http::header::HOST) {
        let host = parts.uri.host().unwrap_or_default();
        let default = if parts.uri.scheme_str() == Some("https") { 443 } else { 80 };
        let value = match parts.uri.port_u16().filter(|p| *p != default) {
            Some(port) => format!("{host}:{port}"),
            None => host.to_owned(),
        };
        parts.headers.insert(http::header::HOST, http::HeaderValue::from_str(&value).map_err(|e| SendError::Other(e.to_string()))?);
    }
    if !parts.headers.contains_key(http::header::CONTENT_LENGTH) && !parts.headers.contains_key(http::header::TRANSFER_ENCODING) {
        parts.headers.insert(http::header::CONTENT_LENGTH, http::HeaderValue::from(length));
    }
    if !parts.headers.contains_key(http::header::CONNECTION) {
        parts.headers.insert(http::header::CONNECTION, http::HeaderValue::from_static("close"));
    }
    let request_target = match target {
        Target::Absolute => parts.uri.to_string(),
        Target::Origin => parts.uri.path_and_query().map_or("/", |p| p.as_str()).to_owned(),
    };
    let mut head = format!("{} {request_target} HTTP/1.1\r\n", parts.method).into_bytes();
    for (name, value) in &parts.headers {
        head.extend_from_slice(name.as_str().as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
    }
    if let Some(value) = authorization {
        head.extend_from_slice(format!("Proxy-Authorization: {value}\r\n").as_bytes());
    }
    head.extend_from_slice(b"\r\n");
    if let Outgoing::Bytes(bytes) = &body {
        head.extend_from_slice(bytes);
    }
    let deadline = timeout.map(|t| Instant::now() + t);
    let far = Instant::now() + Duration::from_secs(24 * 3600);
    stream.write_all_by(&head, deadline.unwrap_or(far))?;
    if let Outgoing::Reader(reader, length) = body {
        let sent = io::copy(&mut reader.take(length), &mut stream).and_then(|n| stream.flush().map(|()| n)).map_err(io_send_error)?;
        if sent != length {
            return Err(SendError::Other("the request's body ended before its length".to_owned()));
        }
    }
    let mut buffered = Vec::new();
    loop {
        let head = read_head(&mut stream, &mut buffered, deadline.unwrap_or(far))?;
        let (status, _, headers) = parse_head(&head).map_err(SendError::ProxyAnswer)?;
        if (100..200).contains(&status) && status != 101 {
            continue;
        }
        stream.disarm()?;
        let mode = body_mode(&headers, status, head_request)?;
        let reason = http::StatusCode::from_u16(status).ok().and_then(|s| s.canonical_reason()).unwrap_or("");
        return Ok(HttpResponse { status, reason, headers, body: Body::Proxied(ProxiedBody { stream, buffered, mode }) });
    }
}

/// Reads up to the blank line that ends a response head and returns the
/// head, leaving what follows it in `buffered`. A status line Go's
/// `http.ReadResponse` refuses fails as soon as it is read.
fn read_head(stream: &mut Stream, buffered: &mut Vec<u8>, deadline: Instant) -> Result<Vec<u8>, SendError> {
    loop {
        if let Some(end) = buffered.windows(4).position(|w| w == b"\r\n\r\n") {
            let mut head: Vec<u8> = buffered.drain(..end + 4).collect();
            head.truncate(end);
            return Ok(head);
        }
        if let Some(end) = buffered.windows(2).position(|w| w == b"\r\n") {
            status_line(&String::from_utf8_lossy(&buffered[..end])).map_err(SendError::ProxyAnswer)?;
        }
        if buffered.len() >= MAX_HEAD {
            return Err(SendError::Other("HTTP response headers exceed the configured limit".to_owned()));
        }
        stream.arm(deadline)?;
        let mut input = [0u8; 4096];
        match stream.read(&mut input) {
            Ok(0) => return Err(SendError::ProxyAnswer(AnswerError::Truncated)),
            Ok(n) => buffered.extend_from_slice(&input[..n]),
            Err(e) => return Err(io_send_error(e)),
        }
    }
}

type Head = (u16, Option<String>, Vec<(String, String)>);

/// A status line's code and reason phrase, as `http.ReadResponse` reads them.
fn status_line(line: &str) -> Result<(u16, Option<String>), AnswerError> {
    let (_, status) = line.split_once(' ').ok_or_else(|| AnswerError::MalformedResponse(line.to_owned()))?;
    let status = status.trim_start_matches(' ');
    let (code, reason) = match status.split_once(' ') {
        Some((code, reason)) => (code, Some(reason.to_owned())),
        None => (status, None),
    };
    if code.len() != 3 {
        return Err(AnswerError::MalformedStatusCode(code.to_owned()));
    }
    let code = code.parse::<u16>().map_err(|_| AnswerError::MalformedStatusCode(code.to_owned()))?;
    Ok((code, reason))
}

/// `http.ReadResponse`'s reading of a status line and headers.
fn parse_head(head: &[u8]) -> Result<Head, AnswerError> {
    let text = String::from_utf8_lossy(head);
    let mut lines = text.split("\r\n");
    let (code, reason) = status_line(lines.next().unwrap_or(""))?;
    let mut headers = Vec::new();
    for line in lines {
        let (name, value) = line.split_once(':').ok_or_else(|| AnswerError::MalformedHeader(line.to_owned()))?;
        headers.push((name.to_owned(), value.trim().to_owned()));
    }
    Ok((code, reason, headers))
}

enum BodyMode {
    Empty,
    Length(u64),
    Chunked { remaining: u64, separator_due: bool, done: bool },
    Close,
}

/// h12tiny-client-sync's framing rules for a response body.
fn body_mode(headers: &[(String, String)], status: u16, head_request: bool) -> Result<BodyMode, SendError> {
    if head_request || (100..200).contains(&status) || status == 204 || status == 304 {
        return Ok(BodyMode::Empty);
    }
    let codings: Vec<&str> = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("Transfer-Encoding")).flat_map(|(_, v)| v.split(',')).map(str::trim).filter(|v| !v.is_empty()).collect();
    let lengths: Vec<&str> = headers.iter().filter(|(k, _)| k.eq_ignore_ascii_case("Content-Length")).map(|(_, v)| v.trim()).collect();
    if !codings.is_empty() {
        if !lengths.is_empty() || codings.len() != 1 || !codings[0].eq_ignore_ascii_case("chunked") {
            return Err(SendError::Other("HTTP response has unsupported or ambiguous transfer framing".to_owned()));
        }
        return Ok(BodyMode::Chunked { remaining: 0, separator_due: false, done: false });
    }
    let mut length = None;
    for value in lengths {
        let value = value.parse::<u64>().map_err(|_| SendError::Other("HTTP Content-Length was invalid".to_owned()))?;
        if length.is_some_and(|l| l != value) {
            return Err(SendError::Other("HTTP response has conflicting Content-Length values".to_owned()));
        }
        length = Some(value);
    }
    Ok(length.map_or(BodyMode::Close, BodyMode::Length))
}

/// A response body read from a proxied connection.
struct ProxiedBody {
    stream: Stream,
    buffered: Vec<u8>,
    mode: BodyMode,
}

impl ProxiedBody {
    fn read_raw(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if !self.buffered.is_empty() {
            let n = output.len().min(self.buffered.len());
            output[..n].copy_from_slice(&self.buffered[..n]);
            self.buffered.drain(..n);
            return Ok(n);
        }
        self.stream.read(output)
    }

    fn read_line(&mut self) -> io::Result<Vec<u8>> {
        let mut line = Vec::new();
        let mut byte = [0u8; 1];
        loop {
            if self.read_raw(&mut byte)? == 0 {
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "HTTP response ended in a chunk line"));
            }
            if byte[0] == b'\n' {
                if line.last() == Some(&b'\r') {
                    line.pop();
                }
                return Ok(line);
            }
            if line.len() >= 8 * 1024 {
                return Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP chunk line exceeds the configured limit"));
            }
            line.push(byte[0]);
        }
    }
}

impl Read for ProxiedBody {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        loop {
            match self.mode {
                BodyMode::Empty | BodyMode::Chunked { done: true, .. } | BodyMode::Length(0) => return Ok(0),
                BodyMode::Close => return self.read_raw(output),
                BodyMode::Length(remaining) => {
                    let wanted = output.len().min(usize::try_from(remaining).unwrap_or(usize::MAX));
                    let n = self.read_raw(&mut output[..wanted])?;
                    if n == 0 {
                        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "HTTP response ended before its Content-Length"));
                    }
                    self.mode = BodyMode::Length(remaining - n as u64);
                    return Ok(n);
                }
                BodyMode::Chunked { remaining: 0, separator_due, .. } => {
                    if separator_due && !self.read_line()?.is_empty() {
                        return Err(io::Error::new(io::ErrorKind::InvalidData, "HTTP chunk data was not followed by CRLF"));
                    }
                    let line = self.read_line()?;
                    let size = String::from_utf8_lossy(&line);
                    let size = size.split(';').next().unwrap_or("").trim();
                    let size = u64::from_str_radix(size, 16).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "malformed HTTP chunk size"))?;
                    if size == 0 {
                        while !self.read_line()?.is_empty() {}
                        self.mode = BodyMode::Chunked { remaining: 0, separator_due: false, done: true };
                        return Ok(0);
                    }
                    self.mode = BodyMode::Chunked { remaining: size, separator_due: false, done: false };
                }
                BodyMode::Chunked { remaining, .. } => {
                    let wanted = output.len().min(usize::try_from(remaining).unwrap_or(usize::MAX));
                    let n = self.read_raw(&mut output[..wanted])?;
                    if n == 0 {
                        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "HTTP response ended in a chunk"));
                    }
                    let left = remaining - n as u64;
                    self.mode = BodyMode::Chunked { remaining: left, separator_due: left == 0, done: false };
                    return Ok(n);
                }
            }
        }
    }
}

pub(crate) fn classify(error: h12tiny_client_sync::Error) -> SendError {
    use h12tiny_client_sync::ErrorKind;
    if let Some(tls) = tls_error(&error) {
        return match classify_tls(tls) {
            SendError::NotTls if error.first_record_header().is_some_and(|header| header != *b"HTTP/") => SendError::NotTlsRecord,
            other => other,
        };
    }
    match error.kind() {
        ErrorKind::Timeout => SendError::Timeout,
        ErrorKind::Connect => match source_io(&error) {
            Some(io) => SendError::Connect(io::Error::new(io.kind(), io.to_string())),
            None => SendError::Other(error.to_string()),
        },
        ErrorKind::Tls => SendError::Tls(error.to_string()),
        _ => SendError::Other(error.to_string()),
    }
}

fn classify_tls(error: &rustls::Error) -> SendError {
    match error {
        // rustls refuses any record whose first byte is not a TLS
        // content type, which is how a plain HTTP answer arrives.
        rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType) => SendError::NotTls,
        rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer) => SendError::UnknownAuthority,
        // webpki's word for a server's own certificate that nobody gave.
        rustls::Error::InvalidCertificate(rustls::CertificateError::Other(reason)) if reason.0.to_string() == "CaUsedAsEndEntity" => SendError::UnknownAuthority,
        rustls::Error::InvalidCertificate(rustls::CertificateError::Other(reason))
            if reason.0.is::<h12tiny_client_sync::PlatformChainFailure>() => SendError::PlatformChainFailure(reason.to_string()),
        rustls::Error::AlertReceived(alert) => SendError::RemoteAlert(u8::from(*alert)),
        // webpki presents a certificate's names as its GeneralName Debug
        // text: DnsName("name"), IpAddress(address).
        rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidForNameContext { expected, presented }) => SendError::NameMismatch {
            host: expected.to_str().into_owned(),
            dns: presented.iter().filter_map(|p| p.strip_prefix("DnsName(\"")?.strip_suffix("\")")).map(str::to_owned).collect(),
            ips: presented.iter().filter_map(|p| p.strip_prefix("IpAddress(")?.strip_suffix(')')).map(|t| t.parse::<IpAddr>().map_or_else(|_| t.to_owned(), |ip| ip.to_string())).collect(),
        },
        rustls::Error::InvalidCertificate(rustls::CertificateError::ExpiredContext { time, not_after }) => SendError::Validity { now: time.as_secs(), bound: not_after.as_secs(), expired: true },
        rustls::Error::InvalidCertificate(rustls::CertificateError::NotValidYetContext { time, not_before }) => SendError::Validity { now: time.as_secs(), bound: not_before.as_secs(), expired: false },
        other => SendError::Tls(other.to_string()),
    }
}

fn source_io(error: &h12tiny_client_sync::Error) -> Option<&io::Error> {
    std::error::Error::source(error)?.downcast_ref::<io::Error>()
}

pub(crate) fn tls_error(error: &h12tiny_client_sync::Error) -> Option<&rustls::Error> {
    let source = std::error::Error::source(error)?;
    if let Some(tls) = source.downcast_ref::<rustls::Error>() {
        return Some(tls);
    }
    source.downcast_ref::<io::Error>()?.get_ref()?.downcast_ref::<rustls::Error>()
}

/// Trusts what leads to a root, and also a certificate that is itself one of
/// those given: a server's own certificate, made by `openssl req -x509` as
/// Docker's documentation shows, says that it is an authority. webpki refuses
/// such a one as a server's; Go takes it when its pool holds it.
#[derive(Debug)]
struct OwnRoots {
    given: Vec<CertificateDer<'static>>,
    chains: Option<Arc<rustls::client::WebPkiServerVerifier>>,
    provider: Arc<CryptoProvider>,
}

impl ServerCertVerifier for OwnRoots {
    fn verify_server_cert(&self, end_entity: &CertificateDer<'_>, intermediates: &[CertificateDer<'_>], server_name: &ServerName<'_>, ocsp_response: &[u8], now: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        use rustls::CertificateError;
        if self.given.iter().any(|root| root == end_entity) {
            let (from, until) = validity(end_entity).ok_or(CertificateError::BadEncoding)?;
            if now < from {
                return Err(CertificateError::NotValidYetContext { time: now, not_before: from }.into());
            }
            if now > until {
                return Err(CertificateError::ExpiredContext { time: now, not_after: until }.into());
            }
            rustls::client::verify_server_name(&rustls::server::ParsedCertificate::try_from(end_entity)?, server_name)?;
            return Ok(ServerCertVerified::assertion());
        }
        match &self.chains {
            Some(chains) => chains.verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now),
            None => Err(CertificateError::UnknownIssuer.into()),
        }
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.provider.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider.signature_verification_algorithms.supported_schemes()
    }
}

/// The time from which a DER certificate holds, and the last at which it does.
fn validity(cert: &[u8]) -> Option<(UnixTime, UnixTime)> {
    let (_, times) = der_element(from_validity(cert)?, 0x30)?;
    let (first, _) = der_element(times, *times.first()?)?;
    Some((der_time(times)?, der_time(&times[first.len()..])?))
}

/// The `SubjectPublicKeyInfo` of a DER certificate.
fn public_key(cert: &[u8]) -> Option<&[u8]> {
    let mut rest = from_validity(cert)?;
    for _ in ["validity", "subject"] {
        rest = &rest[der_element(rest, 0x30)?.0.len()..];
    }
    Some(der_element(rest, 0x30)?.0)
}

/// What a DER certificate, of X.509 version 1 as well, says from its validity on.
fn from_validity(cert: &[u8]) -> Option<&[u8]> {
    let (_, certificate) = der_element(cert, 0x30)?;
    let (_, mut tbs) = der_element(certificate, 0x30)?;
    if let Some((version, _)) = der_element(tbs, 0xa0) {
        tbs = &tbs[version.len()..];
    }
    for tag in [0x02, 0x30, 0x30] {
        let (skipped, _) = der_element(tbs, tag)?;
        tbs = &tbs[skipped.len()..];
    }
    Some(tbs)
}

/// The `UTCTime` or `GeneralizedTime` that `data` begins with, as RFC 5280
/// has certificates write them: to the second, in UTC.
fn der_time(data: &[u8]) -> Option<UnixTime> {
    let tag = *data.first()?;
    let (_, text) = der_element(data, tag)?;
    let (digits, zone) = text.split_at_checked(text.len().checked_sub(1)?)?;
    let wanted = match tag {
        0x17 => 12,
        0x18 => 14,
        _ => return None,
    };
    if zone != b"Z" || digits.len() != wanted || !digits.iter().all(u8::is_ascii_digit) {
        return None;
    }
    let number = |part: &[u8]| part.iter().fold(0u64, |n, d| n * 10 + u64::from(d - b'0'));
    let (year, rest) = digits.split_at(wanted - 10);
    let year = match number(year) {
        n if tag == 0x18 => n,
        n if n < 50 => 2000 + n,
        n => 1900 + n,
    };
    let [month, day, hour, minute, second] = [0, 2, 4, 6, 8].map(|at| number(&rest[at..at + 2]));
    if year < 1970 || !(1..=12).contains(&month) || !(1..=31).contains(&day) {
        return None;
    }
    // Days since 1970, counting years from March so that a leap day is last.
    let (y, m) = if month > 2 { (year, month - 3) } else { (year - 1, month + 9) };
    let days = y * 365 + y / 4 - y / 100 + y / 400 + (m * 153 + 2) / 5 + day - 1 - 719_468;
    Some(UnixTime::since_unix_epoch(Duration::from_secs(days * 86400 + hour * 3600 + minute * 60 + second)))
}

#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl AnyCertificate {
    /// Whether the holder of the certificate's key signed `message`. Read
    /// here, as rustls refuses a certificate of X.509 version 1, which is
    /// what `openssl x509 -req` makes.
    fn signed(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Option<HandshakeSignatureValid> {
        let (_, key) = der_element(public_key(cert)?, 0x30)?;
        let (whole, algorithm) = der_element(key, 0x30)?;
        let (_, bits) = der_element(&key[whole.len()..], 0x03)?;
        let known = self.0.signature_verification_algorithms.mapping.iter().filter(|(scheme, _)| *scheme == dss.scheme).flat_map(|(_, algorithms)| *algorithms);
        let by = known.into_iter().find(|a| a.public_key_alg_id().as_ref() == algorithm)?;
        by.verify_signature(bits.strip_prefix(&[0])?, message, dss.signature()).ok()?;
        Some(HandshakeSignatureValid::assertion())
    }
}

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        self.signed(message, cert, dss).ok_or(rustls::CertificateError::BadSignature.into())
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        let key = public_key(cert).ok_or(rustls::CertificateError::BadEncoding)?;
        rustls::crypto::verify_tls13_signature_with_raw_key(message, &key.into(), dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn via(p: &Proxies, scheme: &str, host: &str, port: u16) -> Option<String> {
        p.proxy_for(scheme, host, port).unwrap().map(|u| format!("{}://{}", u.scheme, u.host))
    }

    #[test]
    fn proxies_are_chosen_as_gos_proxy_func_chooses_them() {
        let p = Proxies::new("", "http://proxy:3128", "internal.example, 10.0.0.0/8,.corp,*.wild,192.168.1.1:5000,registry.port:443,[::2]:80,::3,[::4]", false);
        assert_eq!(via(&p, "https", "registry.example", 443).as_deref(), Some("http://proxy:3128"));
        assert_eq!(via(&p, "http", "registry.example", 80), None, "HTTP_PROXY is not set");
        for (host, port) in [("localhost", 5000), ("127.0.0.1", 5000), ("::1", 443), ("internal.example", 443), ("a.internal.example", 443), ("10.1.2.3", 5000), ("r.corp", 443), ("x.wild", 443), ("192.168.1.1", 5000), ("registry.port", 443), ("::2", 80), ("::3", 443)] {
            assert_eq!(via(&p, "https", host, port), None, "{host}:{port} is exempt");
        }
        for (host, port) in [("notinternal.example", 443), ("corp", 443), ("wild", 443), ("192.168.1.1", 443), ("registry.port", 5000), ("::2", 443), ("::4", 443), ("11.0.0.1", 443)] {
            assert!(via(&p, "https", host, port).is_some(), "{host}:{port} is proxied");
        }
        assert_eq!(via(&Proxies::new("", "http://p", "a.test,*,b.test", false), "https", "r.example", 443), None);
        assert_eq!(via(&Proxies::new("http://p", "", "", false), "http", "r.example", 80).as_deref(), Some("http://p"));
        assert!(matches!(Proxies::new("http://p", "", "r.example", true).proxy_for("http", "r.example", 80), Err(SendError::ProxyInCgi)), "the CGI refusal comes before NO_PROXY");
        assert_eq!(via(&Proxies::new("", "", "", true), "http", "r.example", 80), None);
    }

    #[test]
    fn proxy_urls_parse_as_gos_url_parse_reads_them() {
        let parsed = |v: &str| parse_proxy(v).map(|u| (u.scheme.clone(), u.address(), u.authorization()));
        assert_eq!(parsed("http://u:p%20w@proxy:3128/x"), Some(("http".to_owned(), ("proxy".to_owned(), 3128), Some(format!("Basic {}", crate::b64::encode(b"u:p w"))))));
        assert_eq!(parsed("127.0.0.1:3128"), Some(("http".to_owned(), ("127.0.0.1".to_owned(), 3128), None)));
        assert_eq!(parsed("proxy.example"), Some(("http".to_owned(), ("proxy.example".to_owned(), 80), None)));
        assert_eq!(parsed("HTTPS://[::1]"), Some(("https".to_owned(), ("::1".to_owned(), 443), None)));
        assert_eq!(parsed("socks5h://@s"), Some(("socks5h".to_owned(), ("s".to_owned(), 1080), Some(format!("Basic {}", crate::b64::encode(b":"))))));
        assert_eq!(parsed("http://[::1").map(|p| p.1), Some(("http".to_owned(), 80)), "the http:// retry reads `http:` as the host");
        assert_eq!(parsed("http://p:x").map(|p| p.1), Some(("http".to_owned(), 80)));
        assert_eq!(parsed("http://u%zz@p"), None, "the retry's path holds a bad escape");
        assert_eq!(parsed("http://p/%zz"), None);
        assert_eq!(parsed("http://p\n"), None);
        assert_eq!(parsed(""), None);
    }

    #[test]
    fn proxied_bodies_follow_their_framing() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            for answer in [&b"HTTP/1.1 100 Continue\r\n\r\nHTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n3;x=y\r\nabc\r\n2\r\nde\r\n0\r\nT: v\r\n\r\n"[..], b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nwxyzTRAILING", b"HTTP/1.1 200 OK\r\n\r\nto the end", b"HTTP/1.1 200 OK\r\nContent-Length: 9\r\n\r\nshort"] {
                let (mut conn, _) = listener.accept().unwrap();
                let mut request = [0u8; 4096];
                let _ = conn.read(&mut request).unwrap();
                conn.write_all(answer).unwrap();
            }
        });
        let body = |expect_ok: bool| {
            let stream = Stream::Tcp(TcpStream::connect(("127.0.0.1", port)).unwrap());
            let (request, ()) = http::Request::builder().uri(format!("http://127.0.0.1:{port}/")).body(()).unwrap().into_parts();
            let mut response = exchange(stream, request, Outgoing::Bytes(&[]), Target::Origin, None, Some(Duration::from_secs(5))).unwrap();
            let mut text = Vec::new();
            let read = response.read_to_end(&mut text);
            assert_eq!(read.is_ok(), expect_ok);
            String::from_utf8(text).unwrap()
        };
        assert_eq!(body(true), "abcde");
        assert_eq!(body(true), "wxyz");
        assert_eq!(body(true), "to the end");
        assert_eq!(body(false), "short");
        server.join().unwrap();
    }

    const LEAF: &str = "-----BEGIN CERTIFICATE-----
MIIBYTCCAQigAwIBAgIUH+jxldfkmaVTwTSQp6ubSzMEuk0wCgYIKoZIzj0EAwIw
FjEUMBIGA1UEAwwLYzEyIHVuaXQgQ0EwHhcNMjYxMTI5MTgwNTM2WhcNMjYxMjAx
MTgwNTM2WjAYMRYwFAYDVQQDDA1jMTIgdW5pdCBsZWFmMFkwEwYHKoZIzj0CAQYI
KoZIzj0DAQcDQgAEUhqWRINSgMu8I68n+Wec4h8vkK5EA7AwWwiFLBdLzNGaAYJL
UTi9bL7shcA7byvHu1e4JEs+J7QOS1HFOAXLtqMyMDAwCQYDVR0TBAIwADAOBgNV
HQ8BAf8EBAMCB4AwEwYDVR0lBAwwCgYIKwYBBQUHAwIwCgYIKoZIzj0EAwIDRwAw
RAIgcdde0Z1SWyOHlm9pqGHBNbu8zPYH0pZfx1gOB1EJVX0CIAdkwC0lYqq7Bez5
d2Q7k4mXeS/igcav8W4ZE0ADLr6I
-----END CERTIFICATE-----
";
    const LEAF_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgnR+xVId5stxyIlSd
AWyk9ptKKK46REmG3wm8goXuyZGhRANCAARSGpZEg1KAy7wjryf5Z5ziHy+QrkQD
sDBbCIUsF0vM0ZoBgktROL1svuyFwDtvK8e7V7gkSz4ntA5LUcU4Bcu2
-----END PRIVATE KEY-----
";

    #[test]
    fn client_certificates_are_chosen_as_go_chooses_them() {
        let identity = ClientIdentity::from_pem(LEAF.as_bytes(), LEAF_KEY.as_bytes()).unwrap();
        let issuer = issuer_name(identity.0.cert[0].as_ref()).unwrap().to_vec();
        assert!(issuer.windows(11).any(|w| w == b"c12 unit CA"), "the issuer Name is the CA's");
        let identities = Identities(vec![identity.0.clone()]);
        let schemes = [SignatureScheme::ECDSA_NISTP256_SHA256];
        assert!(identities.resolve(&[], &schemes).is_some(), "with no hints the first usable identity goes");
        assert!(identities.resolve(&[issuer.as_slice()], &schemes).is_some());
        assert!(identities.resolve(&[b"0\x00".as_slice()], &schemes).is_none(), "no identity an accepted authority issued");
        assert!(identities.resolve(&[], &[SignatureScheme::ED25519]).is_none(), "no identity signs with an accepted scheme");
        assert_eq!(ClientIdentity::from_pem(LEAF_KEY.as_bytes(), LEAF_KEY.as_bytes()).unwrap_err(), KeyPairError::KeyInCertificateInput);
        assert_eq!(ClientIdentity::from_pem(LEAF.as_bytes(), LEAF.as_bytes()).unwrap_err(), KeyPairError::CertificateInKeyInput);
    }

    const SANLESS: &str = "-----BEGIN CERTIFICATE-----
MIIBozCCAUigAwIBAgIUTJNxGAst3dpK6U1PXaRn9o7X4EswCgYIKoZIzj0EAwIw
NzEMMAoGA1UECgwDYzEzMRMwEQYDVQQDDApvdGhlci50ZXN0MRIwEAYDVQQDDAls
b2NhbGhvc3QwHhcNMjYxMTI5MjA0NTA4WhcNMjYxMjAxMjA0NTA4WjA3MQwwCgYD
VQQKDANjMTMxEzARBgNVBAMMCm90aGVyLnRlc3QxEjAQBgNVBAMMCWxvY2FsaG9z
dDBZMBMGByqGSM49AgEGCCqGSM49AwEHA0IABJsfeiofJOPdCsBPmWypnnIYVP1J
bT6Zk+NCICb31MEwGO1jQ1s6BTSI/Slb/TMtWxgEYw13m/w9HNmRxnMzonyjMjAw
MB0GA1UdDgQWBBSCGuWogfnW09p7kJesEp0f1JhUCjAPBgNVHRMBAf8EBTADAQH/
MAoGCCqGSM49BAMCA0kAMEYCIQD2GLhp0wXVvHULJyYuktV8yDDiZHADua4zwxpq
QJ1j0gIhAKGR2vJkpkvDrvHFunsQEfRdLrtMBbWOwEGijOUL4+hi
-----END CERTIFICATE-----
";
    const EMAIL_SAN: &str = "-----BEGIN CERTIFICATE-----
MIIBcTCCARegAwIBAgIUHNtlMLmXgoJpaHJriFzvNSoJK2wwCgYIKoZIzj0EAwIw
FDESMBAGA1UEAwwJbG9jYWxob3N0MB4XDTI2MTEyOTIwNDUwOFoXDTI2MTIwMTIw
NDUwOFowFDESMBAGA1UEAwwJbG9jYWxob3N0MFkwEwYHKoZIzj0CAQYIKoZIzj0D
AQcDQgAEyRGZR7uqe8qYX7YhoqWn48bdIPyCN+gxOVekKHi7WtdE+Jy4Fn1kEpb9
o6xNdENjeCFKAv3lBt0xsgXJuYWg36NHMEUwHQYDVR0OBBYEFGYrcEtaoUCPuRDb
wBp/b7a1W/G2MA8GA1UdEwEB/wQFMAMBAf8wEwYDVR0RBAwwCoEIYUBiLnRlc3Qw
CgYIKoZIzj0EAwIDSAAwRQIgRHpNmimULLQ4xHTT6wGvKbOaFqioPqQqevboGGSm
QIwCIQC9S3eF+OXW2/KL7XGOlj7ien94EQAisQWxZnxf9XVAlg==
-----END CERTIFICATE-----
";

    const SANLESS_KEY: &str = "-----BEGIN PRIVATE KEY-----
MIGHAgEAMBMGByqGSM49AgEGCCqGSM49AwEHBG0wawIBAQQgeb4fVZ3Fxrb2NsYm
Tr0WW7bxzI+pSz52D3ks24vYRwKhRANCAASbH3oqHyTj3QrAT5lsqZ5yGFT9SW0+
mZPjQiAm99TBMBjtY0NbOgU0iP0pW/0zLVsYBGMNd5v8PRzZkcZzM6J8
-----END PRIVATE KEY-----
";

    #[test]
    fn a_tls_stream_carries_more_than_the_session_buffers() {
        let chain = vec![CertificateDer::from_pem_slice(SANLESS.as_bytes()).unwrap()];
        let key = PrivateKeyDer::from_pem_slice(SANLESS_KEY.as_bytes()).unwrap();
        let server = rustls::ServerConfig::builder_with_provider(default_provider()).with_safe_default_protocol_versions().unwrap().with_no_client_auth().with_single_cert(chain, key).unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let (written, all_written) = std::sync::mpsc::channel();
        let serving = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let mut tls = rustls::StreamOwned::new(rustls::ServerConnection::new(Arc::new(server)).unwrap(), tcp);
            tls.write_all(&[b'a'; 16 * 1024]).unwrap();
            for _ in 0..200 {
                tls.write_all(&[b'b'; 100]).unwrap();
            }
            tls.conn.send_close_notify();
            tls.flush().unwrap();
            written.send(()).unwrap();
        });
        let connector = TlsConnector::new(&TlsSettings { verification: TlsVerification::Skip, ..TlsSettings::default() }).unwrap();
        let stream = connector.connect(TcpStream::connect(("127.0.0.1", port)).unwrap(), "localhost", Some(Duration::from_secs(10))).unwrap();
        all_written.recv().unwrap();
        let mut received = Vec::new();
        (&stream).read_to_end(&mut received).unwrap();
        serving.join().unwrap();
        assert_eq!(received.len(), 16 * 1024 + 200 * 100, "a full record and the small ones after it all arrive, so no read gives the session more than it can hold");
    }

    fn direct_answer_to_a_handshake(first: &'static [u8]) -> SendError {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let peer = std::thread::spawn(move || {
            let (mut conn, _) = listener.accept().unwrap();
            drop(listener);
            let mut hello = [0u8; 4096];
            assert!(conn.read(&mut hello).unwrap() > 0);
            conn.write_all(first).unwrap();
        });
        let client = HttpClient::new(&TlsSettings::default(), Duration::from_secs(5), Proxies::default()).unwrap();
        let url = format!("https://127.0.0.1:{port}/v2/");
        let result = client.send(HttpRequest { method: "GET", url: &url, headers: &[], body: &[] }, Some(Duration::from_secs(5)));
        peer.join().unwrap();
        match result {
            Err(error) => error,
            Ok(response) => panic!("answered {}", response.status),
        }
    }

    /// Docker (Go's `crypto/tls` and `net/http`): `HTTP/` first gives "server gave
    /// HTTP response to HTTPS client", any other first bytes "first record does not
    /// look like a TLS handshake". CTRS-150.
    #[test]
    fn a_direct_non_tls_answer_is_told_from_http_by_its_first_bytes() {
        let plain = direct_answer_to_a_handshake(b"HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n");
        assert!(matches!(plain, SendError::NotTls), "{plain:?}");
        let other = direct_answer_to_a_handshake(b"<html>an HTTP/0.9 style error page</html>\r\n");
        assert!(matches!(other, SendError::NotTlsRecord), "{other:?}");
    }

    #[test]
    fn certificate_names_read_as_gos_legacy_check_reads_them() {
        let der = |pem: &str| CertificateDer::from_pem_slice(pem.as_bytes()).unwrap().as_ref().to_vec();
        assert_eq!(names_of(&der(SANLESS)), Some(("localhost".to_owned(), false)), "the last common name, and no alternative names");
        assert_eq!(names_of(&der(EMAIL_SAN)), Some(("localhost".to_owned(), true)), "an extension with no DNS or IP name is one");
        assert_eq!(names_of(&der(LEAF)), Some(("c12 unit leaf".to_owned(), false)));
        assert!(match_hostnames("LocalHost", "localhost."));
        assert!(match_hostnames("*.example.test", "a.example.test"));
        assert!(!match_hostnames("*.example.test", "example.test"));
        assert!(match_hostnames("127.0.0.1", "127.0.0.1"), "an address host is matched by labels too");
        assert!(!match_hostnames("", "localhost"));
    }

    #[test]
    fn status_lines_are_refused_as_go_refuses_them() {
        assert_eq!(status_line("HTTP/1.1 407 Proxy Authentication Required"), Ok((407, Some("Proxy Authentication Required".to_owned()))));
        assert_eq!(status_line("HTTP/1.1 407"), Ok((407, None)));
        assert_eq!(status_line("SSH-2.0-x"), Err(AnswerError::MalformedResponse("SSH-2.0-x".to_owned())));
        assert_eq!(status_line("HTTP/1.1 20 OK"), Err(AnswerError::MalformedStatusCode("20".to_owned())));
        assert_eq!(parse_head(b"HTTP/1.1 200 OK\r\nbad").map(|h| h.0), Err(AnswerError::MalformedHeader("bad".to_owned())));
    }

    /// A day of 0 in January 1970 was before the first number.
    #[test]
    fn a_certificates_dates_need_a_day() {
        let at = |text: &str| der_time(&[&[0x17, text.len() as u8], text.as_bytes()].concat()).map(|t| t.as_secs());
        assert_eq!(at("700101000000Z"), Some(0));
        assert_eq!(at("700131000000Z"), Some(30 * 86400));
        assert_eq!([at("700100000000Z"), at("700132000000Z")], [None; 2]);
    }
}
