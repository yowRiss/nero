//! TLS/HTTPS integration tests through the real server (PRD §5.8, TLS-01..06):
//! static files over TLS, SNI certificate selection on a shared listener,
//! Host/SNI mismatch, unknown-SNI policy, no-SNI Host selection, ALPN, TLS
//! minimum versions, HTTP-to-HTTPS redirects, and startup cert/key checks.
//!
//! The TLS client here is local to this file because the fixture certificates
//! are self-signed with `Basic Constraints: CA:TRUE`, which rustls-webpki
//! rejects when checked as an end-entity leaf. The verifier below skips only
//! chain/hostname trust (the tests inspect `peer_certificates()` themselves to
//! prove which certificate was served) and still verifies the handshake
//! signatures with the presented certificate's public key.

mod common;

use std::io;
use std::net::SocketAddr;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use nero::config::parse_config_str_with_base;
use tokio::io::AsyncReadExt;
use tokio::net::TcpStream;
use tokio_rustls::rustls;
use tokio_rustls::rustls::client::danger::{
    HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
};
use tokio_rustls::rustls::crypto::WebPkiSupportedAlgorithms;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use tokio_rustls::rustls::{
    DigitallySignedStruct, Error as RustlsError, SignatureScheme, SupportedProtocolVersion,
};

type TlsConn = HttpConn<tokio_rustls::client::TlsStream<TcpStream>>;

const TLS12_ONLY: &[&SupportedProtocolVersion] = &[&rustls::version::TLS12];
const TLS13_ONLY: &[&SupportedProtocolVersion] = &[&rustls::version::TLS13];
const ALL_VERSIONS: &[&SupportedProtocolVersion] =
    &[&rustls::version::TLS12, &rustls::version::TLS13];

// ---------------------------------------------------------------------------
// Local TLS client (see the module comment for why common::connect_tls is
// not used for the fixture certificates).
// ---------------------------------------------------------------------------

/// Verifies handshake signatures but accepts any certificate chain/hostname.
/// The tests assert certificate selection through `peer_certificates()`.
#[derive(Debug)]
struct FixtureCertVerifier {
    supported: WebPkiSupportedAlgorithms,
}

impl ServerCertVerifier for FixtureCertVerifier {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls12_signature(message, cert, dss, &self.supported)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        rustls::crypto::verify_tls13_signature(message, cert, dss, &self.supported)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.supported.supported_schemes()
    }
}

/// The *ring* provider is the one enabled by this crate's rustls features.
#[allow(deprecated)] // ring::default_provider is deprecated in rustls 0.23.48+.
fn ring_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

fn client_config(
    versions: &[&'static SupportedProtocolVersion],
    alpn: &[&[u8]],
) -> rustls::ClientConfig {
    let provider = ring_provider();
    let verifier = Arc::new(FixtureCertVerifier {
        supported: provider.signature_verification_algorithms,
    });
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(versions)
        .expect("supported protocol versions")
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();
    config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
    config
}

async fn connect_tls_with(
    addr: SocketAddr,
    sni: &str,
    config: rustls::ClientConfig,
) -> io::Result<TlsConn> {
    let connector = tokio_rustls::TlsConnector::from(Arc::new(config));
    let server_name = ServerName::try_from(sni.to_string())
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let tcp = TcpStream::connect(addr).await?;
    tcp.set_nodelay(true)?;
    let stream = connector.connect(server_name, tcp).await?;
    Ok(HttpConn::new(stream))
}

/// Standard client used by most tests: TLS 1.2+ and ALPN http/1.1.
async fn tls_connect(addr: SocketAddr, sni: &str) -> TlsConn {
    connect_tls_with(addr, sni, client_config(ALL_VERSIONS, &[&b"http/1.1"[..]]))
        .await
        .unwrap_or_else(|err| panic!("TLS connect with SNI {sni} failed: {err}"))
}

/// Send one keep-alive GET and read its response.
async fn get(conn: &mut TlsConn, host: &str, path: &str) -> RawResponse {
    conn.send_str(&format!("GET {path} HTTP/1.1\r\nHost: {host}\r\n\r\n"))
        .await
        .expect("send request");
    conn.read_response(false).await.expect("read response")
}

fn leaf_der(name: &str) -> Vec<u8> {
    let pem = std::fs::read(fixture(name)).expect("read fixture certificate");
    let mut certs = CertificateDer::pem_slice_iter(&pem);
    let leaf = certs
        .next()
        .expect("fixture has at least one certificate")
        .expect("fixture certificate PEM parses");
    let bytes: &[u8] = leaf.as_ref();
    bytes.to_vec()
}

fn peer_leaf(conn: &TlsConn) -> Vec<u8> {
    let certs = conn
        .stream
        .get_ref()
        .1
        .peer_certificates()
        .expect("server presented a certificate");
    let leaf: &CertificateDer<'_> = certs.first().expect("peer chain is not empty");
    let bytes: &[u8] = leaf.as_ref();
    bytes.to_vec()
}

// ---------------------------------------------------------------------------
// Configuration and fixture helpers
// ---------------------------------------------------------------------------

fn write_file(dir: &Path, rel: &str, content: &[u8]) {
    let path = dir.join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(path, content).unwrap();
}

/// Quote a filesystem path as a TOML basic string.
fn toml_path(path: &Path) -> String {
    let escaped = path
        .display()
        .to_string()
        .replace('\\', "\\\\")
        .replace('"', "\\\"");
    format!("\"{escaped}\"")
}

fn config_header(admin_enabled: bool) -> String {
    let admin = if admin_enabled {
        "[admin]\nenabled = true\nlisten = \"127.0.0.1:0\""
    } else {
        "[admin]\nenabled = false"
    };
    format!("config_version = 1\n{admin}\n[logging]\nlevel = \"debug\"\n")
}

fn tls_table(cert: &str, key: &str, min_version: &str) -> String {
    format!(
        "[servers.tls]\ncert = {}\nkey = {}\nmin_version = \"{min_version}\"\n",
        toml_path(&fixture(cert)),
        toml_path(&fixture(key)),
    )
}

/// One HTTPS server block serving `root` with the localhost certificate.
fn single_tls_config(min_version: &str, admin_enabled: bool) -> String {
    format!(
        r#"{header}
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
{tls}
[[servers.routes]]
path_prefix = "/"
root = "."
"#,
        header = config_header(admin_enabled),
        tls = tls_table("localhost.pem", "localhost.key", min_version),
    )
}

/// Two TLS server blocks sharing the one `127.0.0.1:0` listener. The first
/// block (`localhost`) is the listener's default server.
fn two_tls_servers(unknown_host: &str) -> String {
    format!(
        r#"{header}
[http]
unknown_host = "{unknown_host}"

[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
{tls_localhost}

[[servers.routes]]
path_prefix = "/"
root = "site_localhost"

[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["other.test"]
{tls_other}

[[servers.routes]]
path_prefix = "/"
root = "site_other"
"#,
        header = config_header(false),
        tls_localhost = tls_table("localhost.pem", "localhost.key", "1.2"),
        tls_other = tls_table("other.test.pem", "other.test.key", "1.2"),
    )
}

fn write_two_sites(dir: &Path) {
    write_file(dir, "site_localhost/index.html", b"localhost site");
    write_file(dir, "site_localhost/only-localhost.txt", b"localhost only");
    write_file(dir, "site_other/index.html", b"other site");
    write_file(dir, "site_other/only-other.txt", b"other only");
}

// ---------------------------------------------------------------------------
// HTTPS static serving
// ---------------------------------------------------------------------------

#[tokio::test]
async fn https_static_get_serves_files_and_reuses_tls_connection() {
    let dir = tempfile::tempdir().unwrap();
    let body: &[u8] = b"<h1>hello over tls</h1>";
    write_file(dir.path(), "index.html", body);
    write_file(dir.path(), "data.txt", b"hello world");
    let ts = start_server(&single_tls_config("1.2", false), dir.path()).await;
    let addr = ts.data_addr();

    let mut conn = tls_connect(addr, "localhost").await;
    {
        let session = conn.stream.get_ref().1;
        assert_eq!(
            session.alpn_protocol(),
            Some(&b"http/1.1"[..]),
            "HTTP/1.1 must be negotiated through ALPN"
        );
        assert!(
            matches!(
                session.protocol_version(),
                Some(rustls::ProtocolVersion::TLSv1_2 | rustls::ProtocolVersion::TLSv1_3)
            ),
            "connection must use TLS 1.2 or TLS 1.3"
        );
    }
    assert_eq!(peer_leaf(&conn), leaf_der("localhost.pem"));

    let r = get(&mut conn, "localhost", "/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body, body);
    assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
    let expected_len = body.len().to_string();
    assert_eq!(r.header("content-length"), Some(expected_len.as_str()));
    assert_eq!(r.header("accept-ranges"), Some("bytes"));
    assert!(r.header("etag").is_some(), "static response needs an ETag");
    assert!(
        r.header("last-modified").is_some(),
        "static response needs Last-Modified"
    );
    assert_eq!(r.header("server"), Some("nero/0.1.0"));
    assert!(r.header("date").is_some());

    // A second HTTP/1.1 request reuses the same TLS connection.
    let r2 = get(&mut conn, "localhost", "/data.txt").await;
    assert_eq!(r2.status, 200, "raw head: {}", r2.raw_head);
    assert_eq!(r2.body_string(), "hello world");
    assert_eq!(r2.header("content-type"), Some("text/plain; charset=utf-8"));
    assert_eq!(r2.header("content-length"), Some("11"));

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// SNI certificate selection and Host/SNI consistency
// ---------------------------------------------------------------------------

#[tokio::test]
async fn sni_selects_per_server_certificate_and_root() {
    let dir = tempfile::tempdir().unwrap();
    write_two_sites(dir.path());
    let ts = start_server(&two_tls_servers("default"), dir.path()).await;
    let addr = ts.data_addr();

    // Both blocks were bound on the single shared listener.
    assert_eq!(ts.data_addrs().len(), 1);

    let localhost_leaf = leaf_der("localhost.pem");
    let other_leaf = leaf_der("other.test.pem");
    assert_ne!(localhost_leaf, other_leaf, "fixtures must differ");

    // SNI other.test selects the other.test server block.
    let mut other = tls_connect(addr, "other.test").await;
    assert_eq!(
        peer_leaf(&other),
        other_leaf,
        "SNI other.test must receive the other.test certificate"
    );
    let r = get(&mut other, "other.test", "/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "other site");
    assert_eq!(r.header("content-type"), Some("text/html; charset=utf-8"));
    // Files come from other.test's root, not localhost's.
    let r = get(&mut other, "other.test", "/only-other.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "other only");
    let r = get(&mut other, "other.test", "/only-localhost.txt").await;
    assert_eq!(
        r.status, 404,
        "localhost's file must not be reachable via other.test: {}",
        r.raw_head
    );

    // SNI localhost selects the localhost server block.
    let mut local = tls_connect(addr, "localhost").await;
    assert_eq!(
        peer_leaf(&local),
        localhost_leaf,
        "SNI localhost must receive the localhost certificate"
    );
    let r = get(&mut local, "localhost", "/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "localhost site");
    let r = get(&mut local, "localhost", "/only-localhost.txt").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "localhost only");

    ts.stop().await;
}

#[tokio::test]
async fn host_that_does_not_match_the_sni_selected_server_returns_421() {
    let dir = tempfile::tempdir().unwrap();
    write_two_sites(dir.path());
    let ts = start_server(&two_tls_servers("default"), dir.path()).await;
    let addr = ts.data_addr();

    // TLS selected other.test's certificate, but Host asks for localhost.
    let mut conn = tls_connect(addr, "other.test").await;
    assert_eq!(peer_leaf(&conn), leaf_der("other.test.pem"));
    let r = get(&mut conn, "localhost", "/").await;
    assert_eq!(r.status, 421, "raw head: {}", r.raw_head);
    assert!(
        !r.body_string().contains("localhost site"),
        "421 must not leak the other virtual host's content"
    );

    // The reverse direction: SNI localhost with Host other.test.
    let mut conn = tls_connect(addr, "localhost").await;
    assert_eq!(peer_leaf(&conn), leaf_der("localhost.pem"));
    let r = get(&mut conn, "other.test", "/").await;
    assert_eq!(r.status, 421, "raw head: {}", r.raw_head);

    ts.stop().await;
}

#[tokio::test]
async fn unknown_sni_default_uses_default_certificate_and_host_rules() {
    let dir = tempfile::tempdir().unwrap();
    write_two_sites(dir.path());
    let ts = start_server(&two_tls_servers("default"), dir.path()).await;
    let addr = ts.data_addr();

    // Unknown SNI falls back to the listener's default (first) server block.
    let mut conn = tls_connect(addr, "unknown.example").await;
    assert_eq!(
        peer_leaf(&conn),
        leaf_der("localhost.pem"),
        "unknown SNI under unknown_host=default must get the default server certificate"
    );

    // Host selection still applies and can agree with the default server.
    let r = get(&mut conn, "localhost", "/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "localhost site");

    // An unknown Host under unknown_host=default also uses the default server.
    let r = get(&mut conn, "unknown.example", "/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "localhost site");

    // Host selection that names a different TLS server block disagrees with
    // the default server SNI selected, so the request is misdirected.
    let r = get(&mut conn, "other.test", "/").await;
    assert_eq!(r.status, 421, "raw head: {}", r.raw_head);

    ts.stop().await;
}

#[tokio::test]
async fn unknown_sni_reject_fails_handshake_and_unknown_host_returns_421() {
    let dir = tempfile::tempdir().unwrap();
    write_two_sites(dir.path());
    let ts = start_server(&two_tls_servers("reject"), dir.path()).await;
    let addr = ts.data_addr();

    // Positive control: known SNI still completes and serves its site.
    let mut known = tls_connect(addr, "other.test").await;
    let r = get(&mut known, "other.test", "/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "other site");

    // Unknown SNI is refused before a server certificate is chosen.
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        connect_tls_with(
            addr,
            "unknown.example",
            client_config(ALL_VERSIONS, &[&b"http/1.1"[..]]),
        ),
    )
    .await
    .expect("unknown-SNI rejection must not hang");
    assert!(
        result.is_err(),
        "unknown SNI must not complete a TLS handshake when unknown_host = reject"
    );

    // Host-level rejection: a request whose Host matches no server block.
    let mut conn = tls_connect(addr, "localhost").await;
    let r = get(&mut conn, "unknown.example", "/").await;
    assert_eq!(r.status, 421, "raw head: {}", r.raw_head);

    ts.stop().await;
}

#[tokio::test]
async fn no_sni_uses_host_header_for_server_selection() {
    let dir = tempfile::tempdir().unwrap();
    write_two_sites(dir.path());
    let ts = start_server(&two_tls_servers("default"), dir.path()).await;
    let addr = ts.data_addr();

    // An IP server name makes rustls omit the SNI extension.
    let mut conn = tls_connect(addr, "127.0.0.1").await;
    // Without SNI, the listener's default server certificate is presented.
    assert_eq!(
        peer_leaf(&conn),
        leaf_der("localhost.pem"),
        "no-SNI handshake must use the default server certificate"
    );

    // Host: other.test selects other.test's block (selection stays Host-based).
    let r = get(&mut conn, "other.test", "/").await;
    assert_eq!(
        r.status, 200,
        "Host must select the server block when no SNI was sent: {}",
        r.raw_head
    );
    assert_eq!(r.body_string(), "other site");

    // And Host: localhost selects the default block.
    let r = get(&mut conn, "localhost", "/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "localhost site");

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// ALPN
// ---------------------------------------------------------------------------

#[tokio::test]
async fn alpn_never_selects_h2_and_selects_http11() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"alpn site");
    let ts = start_server(&single_tls_config("1.2", false), dir.path()).await;
    let addr = ts.data_addr();

    // An h2-only client must never negotiate h2: either the handshake fails
    // or it completes without selecting any ALPN protocol.
    let h2_only = client_config(ALL_VERSIONS, &[&b"h2"[..]]);
    let outcome = tokio::time::timeout(
        Duration::from_secs(5),
        connect_tls_with(addr, "localhost", h2_only),
    )
    .await
    .expect("h2-only handshake must not hang");
    match outcome {
        Ok(conn) => {
            let alpn = conn.stream.get_ref().1.alpn_protocol().map(|p| p.to_vec());
            assert_eq!(
                alpn, None,
                "server must not negotiate an ALPN protocol with an h2-only client"
            );
        }
        Err(_) => {
            // rustls refuses an ALPN offer with no overlap using a
            // no_application_protocol alert, which fails the handshake.
        }
    }

    // Offering h2 before http/1.1 still negotiates http/1.1 (HTTP/2 is P1).
    let mut conn = connect_tls_with(
        addr,
        "localhost",
        client_config(ALL_VERSIONS, &[&b"h2"[..], &b"http/1.1"[..]]),
    )
    .await
    .expect("TLS connect with h2 + http/1.1");
    assert_eq!(
        conn.stream.get_ref().1.alpn_protocol(),
        Some(&b"http/1.1"[..]),
        "server must choose http/1.1, never h2"
    );
    let r = get(&mut conn, "localhost", "/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "alpn site");

    // Offering http/1.1 alone negotiates http/1.1.
    let conn = connect_tls_with(
        addr,
        "localhost",
        client_config(ALL_VERSIONS, &[&b"http/1.1"[..]]),
    )
    .await
    .expect("TLS connect with http/1.1");
    assert_eq!(
        conn.stream.get_ref().1.alpn_protocol(),
        Some(&b"http/1.1"[..])
    );

    ts.stop().await;
}

// ---------------------------------------------------------------------------
// TLS minimum versions
// ---------------------------------------------------------------------------

#[tokio::test]
async fn tls_min_version_13_rejects_tls12_only_clients() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"tls 1.3 only");
    let ts = start_server(&single_tls_config("1.3", false), dir.path()).await;
    let addr = ts.data_addr();

    // A TLS 1.2-only client must be refused by a min_version = "1.3" server.
    let result = tokio::time::timeout(
        Duration::from_secs(5),
        connect_tls_with(
            addr,
            "localhost",
            client_config(TLS12_ONLY, &[&b"http/1.1"[..]]),
        ),
    )
    .await
    .expect("TLS 1.2 rejection must not hang");
    assert!(
        result.is_err(),
        "TLS 1.2-only client must be rejected when tls.min_version = \"1.3\""
    );

    // TLS 1.3-only and TLS 1.2+1.3 clients succeed and negotiate TLS 1.3.
    for versions in [TLS13_ONLY, ALL_VERSIONS] {
        let mut conn = connect_tls_with(
            addr,
            "localhost",
            client_config(versions, &[&b"http/1.1"[..]]),
        )
        .await
        .expect("TLS 1.3 client");
        assert_eq!(
            conn.stream.get_ref().1.protocol_version(),
            Some(rustls::ProtocolVersion::TLSv1_3)
        );
        let r = get(&mut conn, "localhost", "/").await;
        assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
        assert_eq!(r.body_string(), "tls 1.3 only");
    }

    ts.stop().await;
}

#[tokio::test]
async fn tls_min_version_12_accepts_tls12_and_tls13_clients() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"tls 1.2 floor");
    let ts = start_server(&single_tls_config("1.2", false), dir.path()).await;
    let addr = ts.data_addr();

    // TLS 1.2-only client is accepted when min_version is "1.2".
    let mut conn = connect_tls_with(
        addr,
        "localhost",
        client_config(TLS12_ONLY, &[&b"http/1.1"[..]]),
    )
    .await
    .expect("TLS 1.2-only client");
    assert_eq!(
        conn.stream.get_ref().1.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_2)
    );
    let r = get(&mut conn, "localhost", "/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "tls 1.2 floor");

    // TLS 1.3-only client is also accepted.
    let mut conn = connect_tls_with(
        addr,
        "localhost",
        client_config(TLS13_ONLY, &[&b"http/1.1"[..]]),
    )
    .await
    .expect("TLS 1.3-only client");
    assert_eq!(
        conn.stream.get_ref().1.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );
    let r = get(&mut conn, "localhost", "/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "tls 1.2 floor");

    // A client offering both negotiates TLS 1.3.
    let conn = connect_tls_with(
        addr,
        "localhost",
        client_config(ALL_VERSIONS, &[&b"http/1.1"[..]]),
    )
    .await
    .expect("TLS 1.2+1.3 client");
    assert_eq!(
        conn.stream.get_ref().1.protocol_version(),
        Some(rustls::ProtocolVersion::TLSv1_3)
    );

    // TLS 1.1 and below cannot be offered by rustls (it only implements
    // TLS 1.2 and 1.3), and the server enables only those two versions.
    ts.stop().await;
}

// ---------------------------------------------------------------------------
// HTTP -> HTTPS redirect, admin listener, and startup certificate checks
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plain_http_redirect_to_https_returns_308_with_location() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"redirect site");
    let config = format!(
        r#"{header}
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["example.test"]
redirect_to_https = true
[[servers.routes]]
path_prefix = "/"
root = "."
"#,
        header = config_header(false),
    );
    let ts = start_server(&config, dir.path()).await;
    let addr = ts.data_addr();

    let r = request(
        addr,
        "GET /docs/guide?x=1&y=two HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 308, "raw head: {}", r.raw_head);
    assert_eq!(
        r.header("location"),
        Some("https://example.test/docs/guide?x=1&y=two")
    );
    assert_eq!(r.header("content-length"), Some("0"));
    assert!(r.body.is_empty(), "redirect responses carry no body");

    // Root path with no query keeps the slash and adds no query string.
    let r = request(
        addr,
        "GET / HTTP/1.1\r\nHost: example.test\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(r.status, 308, "raw head: {}", r.raw_head);
    assert_eq!(r.header("location"), Some("https://example.test/"));

    ts.stop().await;
}

#[tokio::test]
async fn admin_health_is_served_alongside_the_tls_data_listener() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"site with admin");
    let ts = start_server(&single_tls_config("1.2", true), dir.path()).await;
    let admin_addr = ts.admin_addr().expect("admin listener is enabled");
    let data_addr = ts.data_addr();

    // The admin listener stays plain HTTP and is unaffected by TLS setup.
    let health = request(
        admin_addr,
        "GET /__internal/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
    )
    .await;
    assert_eq!(health.status, 200, "raw head: {}", health.raw_head);
    let body = health.body_string();
    assert!(
        body.contains("\"status\":\"running\""),
        "health body: {body}"
    );

    // The data listener serves HTTPS.
    let mut conn = tls_connect(data_addr, "localhost").await;
    let r = get(&mut conn, "localhost", "/").await;
    assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
    assert_eq!(r.body_string(), "site with admin");

    ts.stop().await;
}

#[test]
fn config_validation_rejects_certificate_key_mismatch() {
    let dir = tempfile::tempdir().unwrap();
    let config = format!(
        r#"{header}
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
{tls}
[[servers.routes]]
path_prefix = "/"
root = "."
"#,
        header = config_header(false),
        tls = tls_table("localhost.pem", "mismatched.key", "1.2"),
    );

    let err = match parse_config_str_with_base(&config, dir.path()) {
        Ok(_) => panic!("a mismatched certificate and private key must fail validation"),
        Err(err) => err,
    };
    let text = err.to_string();
    assert!(
        text.to_ascii_lowercase().contains("mismatch"),
        "error should mention the certificate/key mismatch: {text}"
    );
    assert!(
        err.problem.to_ascii_lowercase().contains("mismatch"),
        "problem should mention the mismatch: {}",
        err.problem
    );
    assert!(
        !err.fix.is_empty(),
        "validation error needs a suggested fix"
    );
    assert_eq!(err.location.as_deref(), Some("servers[0].tls"));
}

#[tokio::test]
async fn tls_handshake_timeout_closes_silent_clients() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"ok");
    let cfg = format!(
        r#"{header}
[timeouts]
tls_handshake = "200ms"
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
{tls}
[[servers.routes]]
path_prefix = "/"
root = "."
"#,
        header = config_header(false),
        tls = tls_table("localhost.pem", "localhost.key", "1.2"),
    );
    let ts = start_server(&cfg, dir.path()).await;
    let addr = ts.data_addr();
    // Connect but never start a TLS ClientHello.
    let mut stream = TcpStream::connect(addr).await.unwrap();
    let started = std::time::Instant::now();
    let mut buf = [0u8; 16];
    let result = tokio::time::timeout(Duration::from_secs(3), stream.read(&mut buf))
        .await
        .expect("server should close the connection after the handshake timeout");
    let elapsed = started.elapsed();
    match result {
        Ok(0) => {}
        Ok(_) => panic!("unexpected bytes from server before handshake"),
        Err(_) => {} // reset is also acceptable
    }
    assert!(
        elapsed >= Duration::from_millis(120) && elapsed < Duration::from_secs(2),
        "handshake timeout elapsed: {elapsed:?}"
    );
    // The server is still healthy after a timed-out handshake.
    let resp = tls_request_get(addr).await;
    assert_eq!(resp, 200);
    ts.stop().await;
}

/// Small helper: one HTTPS GET through the fixture verifier.
async fn tls_request_get(addr: SocketAddr) -> u16 {
    let mut conn = connect_tls_with(
        addr,
        "localhost",
        client_config(ALL_VERSIONS, &[b"http/1.1"]),
    )
    .await
    .expect("TLS connect");
    let resp = get(&mut conn, "localhost", "/index.html").await;
    assert_eq!(resp.body_string(), "ok");
    resp.status
}

#[tokio::test]
async fn https_redirect_uses_the_https_port_and_respects_a_tls_terminating_proxy() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "index.html", b"behind a TLS proxy");
    for (port_option, expected) in [
        ("", "https://example.test/a"),
        ("https_port = 8443", "https://example.test:8443/a"),
    ] {
        let config = format!(
            r#"{header}
[http]
trusted_proxies = ["127.0.0.0/8"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["example.test"]
redirect_to_https = true
{port_option}
[[servers.routes]]
path_prefix = "/"
root = "."
"#,
            header = config_header(false),
        );
        let ts = start_server(&config, dir.path()).await;
        let addr = ts.data_addr();
        let r = request(
            addr,
            "GET /a HTTP/1.1\r\nHost: example.test:8080\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(r.status, 308);
        assert_eq!(r.header("location"), Some(expected));

        // The client already used HTTPS, so another redirect would loop.
        let r = request(
            addr,
            "GET / HTTP/1.1\r\nHost: example.test\r\nX-Forwarded-Proto: https\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(r.status, 200, "raw head: {}", r.raw_head);
        ts.stop().await;
    }
}

#[tokio::test]
async fn files_and_proxying_share_one_tls_connection() {
    let upstream = start_upstream(|_| UpstreamReply::ok("proxied")).await;
    let dir = tempfile::tempdir().unwrap();
    let big: Vec<u8> = (0..3_000_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(dir.path().join("big.bin"), &big).unwrap();
    std::fs::write(dir.path().join("small.txt"), b"small").unwrap();
    let toml = format!(
        r#"
config_version = 1
[admin]
enabled = false
[[upstreams]]
name = "app"
targets = ["{}"]
[[servers]]
listen = ["127.0.0.1:0"]
server_names = ["localhost"]
[servers.tls]
cert = "{}"
key = "{}"
[[servers.routes]]
path_prefix = "/"
root = "."
[[servers.routes]]
path_prefix = "/api"
proxy = "app"
"#,
        upstream.addr,
        fixture("localhost.pem").display(),
        fixture("localhost.key").display()
    );
    let ts = start_server(&toml, dir.path()).await;
    let mut conn = tls_connect(ts.data_addr(), "localhost").await;
    for _ in 0..2 {
        assert_eq!(
            get(&mut conn, "localhost", "/small.txt").await.body,
            b"small"
        );
        assert!(get(&mut conn, "localhost", "/big.bin").await.body == big);
        assert_eq!(get(&mut conn, "localhost", "/api").await.body, b"proxied");
        assert_eq!(
            upstream.header("x-forwarded-proto").as_deref(),
            Some("https")
        );
    }
    // The general path takes over on the same connection.
    assert_eq!(get(&mut conn, "localhost", "/missing").await.status, 404);
    assert_eq!(get(&mut conn, "localhost", "/small.txt").await.status, 200);
    ts.stop().await;
}

#[tokio::test]
async fn proxied_bodies_arrive_intact_over_tls() {
    let upstream = start_upstream(|req| UpstreamReply::ok(req.body.clone())).await;
    let dir = tempfile::tempdir().unwrap();
    let cfg = single_tls_config("1.2", false).replace("root = \".\"", "proxy = \"app\"")
        + &format!(
            "[[upstreams]]\nname = \"app\"\ntargets = [\"{}\"]\n",
            upstream.addr
        );
    let ts = start_server(&cfg, dir.path()).await;
    let mut conn = tls_connect(ts.data_addr(), "localhost").await;
    for size in [5, 5000, 300_000, 0] {
        let body: String = ('a'..='z').cycle().take(size).collect();
        // Pipelined with a GET, so the end of the body must be found exactly.
        let raw = format!(
            "POST /up HTTP/1.1\r\nHost: localhost\r\nContent-Length: {size}\r\n\r\n{body}\
             GET /next HTTP/1.1\r\nHost: localhost\r\n\r\n"
        );
        conn.send_str(&raw).await.unwrap();
        let response = conn.read_response(false).await.unwrap();
        assert!(response.status == 200 && response.body == body.as_bytes());
        assert_eq!(conn.read_response(false).await.unwrap().status, 200);
    }
    assert_eq!(upstream.requests.lock().unwrap().len(), 8);
    ts.stop().await;
}

// ---------------------------------------------------------------------------
// Reload
// ---------------------------------------------------------------------------

#[tokio::test]
async fn reload_changes_certificates_and_keeps_tls_connections() {
    let dir = tempfile::tempdir().unwrap();
    write_two_sites(dir.path());
    let text = two_tls_servers("reject");
    let mut ts = start_server(&text, dir.path()).await;
    let addr = ts.data_addr();
    let mut conn = tls_connect(addr, "localhost").await;
    let mut other = tls_connect(addr, "other.test").await;
    for host in ["localhost", "other.test"] {
        let conn = if host == "localhost" {
            &mut conn
        } else {
            &mut other
        };
        assert_eq!(get(conn, host, "/").await.status, 200);
    }

    // `localhost` moves behind another block and gets another certificate;
    // `other.test` is gone.
    let next = text
        .replace("localhost.pem", "other.test.pem")
        .replace("localhost.key", "other.test.key")
        .replace("[\"other.test\"]", "[\"new.test\"]")
        .replace("site_localhost", "site_other");
    let (config, _) = parse_config_str_with_base(&next, dir.path()).unwrap();
    ts.running.reload(config).unwrap();

    let response = get(&mut conn, "localhost", "/").await;
    assert_eq!(response.body_string(), "other site");
    assert_eq!(response.header("connection"), None);
    // A name that is no longer served gets one more answer from the old
    // configuration, and then its connection closes.
    let response = get(&mut other, "other.test", "/only-other.txt").await;
    assert_eq!(response.body_string(), "other only");
    assert_eq!(response.header("connection"), Some("close"));
    assert!(other.read_to_end().await.is_empty());

    let fresh = tls_connect(addr, "localhost").await;
    assert_eq!(peer_leaf(&fresh), leaf_der("other.test.pem"));
    ts.stop().await;
}
