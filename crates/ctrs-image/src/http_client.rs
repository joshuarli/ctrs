//! The engine's HTTP(S) stack for callers that speak a registry protocol of
//! their own: one request per call on a new connection, with no redirects,
//! retries, authentication or cancellation registry. The backend and trust
//! store are the pull transport's (h12tiny-client-sync over Graviola, with
//! the platform's roots).

use std::io::{self, Read};
use std::sync::Arc;
use std::time::Duration;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::CryptoProvider;
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{DigitallySignedStruct, SignatureScheme};

/// How a client checks a server's certificate.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TlsVerification {
    /// Against the platform's trust store, as pulls are checked.
    System,
    /// Not at all: any chain and any name are accepted. The handshake
    /// signature is still checked against the certificate's key.
    Skip,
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
    body: h12tiny_client_sync::ResponseBody,
}

impl HttpResponse {
    /// The first value of a header, by case-insensitive name.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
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
        self.body.read(output)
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
    /// The certificate chain leads to no trusted root.
    UnknownAuthority,
    /// Another TLS failure, in rustls's words.
    Tls(String),
    /// Writing the request or reading the response head took longer than
    /// the request's timeout.
    Timeout,
    /// Anything else, in h12tiny's words.
    Other(String),
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SendError::Connect(e) => write!(f, "connection failed: {e}"),
            SendError::NotTls => f.write_str("the server answered TLS with something else"),
            SendError::UnknownAuthority => f.write_str("the server's certificate chain leads to no trusted root"),
            SendError::Tls(text) => write!(f, "TLS failed: {text}"),
            SendError::Timeout => f.write_str("the request timed out"),
            SendError::Other(text) => f.write_str(text),
        }
    }
}

impl std::error::Error for SendError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            SendError::Connect(e) => Some(e),
            SendError::NotTls | SendError::UnknownAuthority | SendError::Tls(_) | SendError::Timeout | SendError::Other(_) => None,
        }
    }
}

/// A blocking HTTP/1.1 client.
pub struct HttpClient {
    client: h12tiny_client_sync::Client,
}

impl std::fmt::Debug for HttpClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("HttpClient(h12tiny)")
    }
}

impl HttpClient {
    /// A client whose connections, TLS handshakes included, must be made
    /// within `connect_timeout`.
    ///
    /// # Errors
    ///
    /// With [`TlsVerification::System`] the platform's trust store is read
    /// now, and a store that cannot be read is an error; a zero
    /// `connect_timeout` is one too.
    pub fn new(verification: TlsVerification, connect_timeout: Duration) -> Result<HttpClient, String> {
        let tls = match verification {
            TlsVerification::System => h12tiny_client_sync::ClientTlsConfigBuilder::new().build().map_err(|e| e.to_string())?,
            TlsVerification::Skip => {
                let mut config = h12tiny_client_sync::ClientTlsConfigBuilder::new().root_certificates(rustls::RootCertStore::empty()).build().map_err(|e| e.to_string())?;
                let provider = config.crypto_provider().clone();
                config.dangerous().set_certificate_verifier(Arc::new(AnyCertificate(provider)));
                config
            }
        };
        let client = h12tiny_client_sync::Client::builder().connect_timeout(connect_timeout).map_err(|e| e.to_string())?.tls_config(tls).build();
        Ok(HttpClient { client })
    }

    /// Sends one request. `timeout` bounds writing it and reading the
    /// response head, not the body.
    ///
    /// # Errors
    ///
    /// [`SendError`] says why no response arrived.
    pub fn send(&self, request: HttpRequest<'_>, timeout: Option<Duration>) -> Result<HttpResponse, SendError> {
        let method = http::Method::from_bytes(request.method.as_bytes()).map_err(|_| SendError::Other(format!("unsupported method {}", request.method)))?;
        let mut builder = http::Request::builder().method(method).uri(request.url);
        for (name, value) in request.headers {
            let name = http::HeaderName::from_bytes(name.as_bytes()).map_err(|e| SendError::Other(format!("header name {name}: {e}")))?;
            let value = http::HeaderValue::from_str(value).map_err(|e| SendError::Other(format!("header {name}: {e}")))?;
            builder = builder.header(name, value);
        }
        let built = builder.body(request.body.to_vec()).map_err(|e| SendError::Other(e.to_string()))?;
        let response = self.client.request_with_timeout(built, timeout).map_err(classify)?;
        let status = response.status();
        let headers = response.headers().iter().map(|(k, v)| (k.as_str().to_owned(), String::from_utf8_lossy(v.as_bytes()).into_owned())).collect();
        Ok(HttpResponse { status: status.as_u16(), reason: status.canonical_reason().unwrap_or(""), headers, body: response.into_body() })
    }
}

fn classify(error: h12tiny_client_sync::Error) -> SendError {
    use h12tiny_client_sync::ErrorKind;
    match error.kind() {
        ErrorKind::Timeout => SendError::Timeout,
        ErrorKind::Connect => match source_io(&error) {
            Some(io) => SendError::Connect(io::Error::new(io.kind(), io.to_string())),
            None => SendError::Other(error.to_string()),
        },
        ErrorKind::Tls => match tls_error(&error) {
            // rustls refuses any record whose first byte is not a TLS
            // content type, which is how a plain HTTP answer arrives.
            Some(rustls::Error::InvalidMessage(rustls::InvalidMessage::InvalidContentType)) => SendError::NotTls,
            Some(rustls::Error::InvalidCertificate(rustls::CertificateError::UnknownIssuer)) => SendError::UnknownAuthority,
            // rustls-platform-verifier reports Security.framework's
            // errSecNotTrusted (-67843) only as text ending in its code.
            Some(rustls::Error::InvalidCertificate(rustls::CertificateError::Other(other))) if other.to_string().ends_with(": -67843") => SendError::UnknownAuthority,
            Some(other) => SendError::Tls(other.to_string()),
            None => SendError::Tls(error.to_string()),
        },
        ErrorKind::AbsoluteUriRequired | ErrorKind::InvalidPort | ErrorKind::UnsupportedScheme | ErrorKind::TlsUnavailable | ErrorKind::Alpn | ErrorKind::UnsupportedVersion | ErrorKind::UnsupportedUpgrade | ErrorKind::SendRequest | ErrorKind::Response | ErrorKind::InvalidTimeout => SendError::Other(error.to_string()),
        _ => SendError::Other(error.to_string()),
    }
}

fn source_io(error: &h12tiny_client_sync::Error) -> Option<&io::Error> {
    std::error::Error::source(error)?.downcast_ref::<io::Error>()
}

fn tls_error(error: &h12tiny_client_sync::Error) -> Option<&rustls::Error> {
    let source = std::error::Error::source(error)?;
    if let Some(tls) = source.downcast_ref::<rustls::Error>() {
        return Some(tls);
    }
    source.downcast_ref::<io::Error>()?.get_ref()?.downcast_ref::<rustls::Error>()
}

#[derive(Debug)]
struct AnyCertificate(Arc<CryptoProvider>);

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(&self, _: &CertificateDer<'_>, _: &[CertificateDer<'_>], _: &ServerName<'_>, _: &[u8], _: UnixTime) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn verify_tls13_signature(&self, message: &[u8], cert: &CertificateDer<'_>, dss: &DigitallySignedStruct) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.0.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
