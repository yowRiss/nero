//! TLS certificate loading and rustls configuration.
//!
//! All certificate handling happens at startup (or reload): PEM files are
//! read and parsed, the leaf certificate's public key is checked against the
//! private key, and one [`rustls::ServerConfig`] is built per TLS server
//! block. Request processing only reads the resulting [`ListenerTlsConfig`].

use std::collections::HashMap;
use std::io;
use std::path::Path;
use std::sync::Arc;

use rustls::crypto::CryptoProvider;
use rustls::version::{TLS12, TLS13};
use rustls::SupportedProtocolVersion;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};

use crate::model::{Config, TlsConfig, TlsMinVersion, UnknownHost};

/// A startup TLS failure, phrased as a problem plus a suggested fix.
#[derive(Debug, Clone)]
pub struct TlsError {
    pub problem: String,
    pub fix: String,
}

impl TlsError {
    fn new(problem: impl Into<String>, fix: impl Into<String>) -> Self {
        Self {
            problem: problem.into(),
            fix: fix.into(),
        }
    }
}

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.problem)
    }
}

impl std::error::Error for TlsError {}

/// The protocol versions enabled for each `tls.min_version` setting.
const PROTOCOLS_TLS12_AND_13: &[&SupportedProtocolVersion] = &[&TLS12, &TLS13];
const PROTOCOLS_TLS13_ONLY: &[&SupportedProtocolVersion] = &[&TLS13];

/// Return the *ring* crypto provider used for every TLS operation.
///
/// rustls 0.23.48 deprecated `ring::default_provider` (the *ring* provider has
/// no post-quantum algorithms); NERO's feature set enables only *ring*, so the
/// deprecation notice is silenced here.
#[allow(deprecated)]
fn crypto_provider() -> CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// Install *ring* as the process-default provider. Ignore the error when the
/// provider was already installed by another caller.
fn install_crypto_provider() {
    let _ = crypto_provider().install_default();
}

/// Which PEM file an error came from, for problem/fix wording.
#[derive(Clone, Copy)]
enum PemKind {
    Certificate,
    PrivateKey,
}

impl PemKind {
    fn label(self) -> &'static str {
        match self {
            PemKind::Certificate => "certificate",
            PemKind::PrivateKey => "private key",
        }
    }

    fn config_key(self) -> &'static str {
        match self {
            PemKind::Certificate => "tls.cert",
            PemKind::PrivateKey => "tls.key",
        }
    }

    fn format_fix(self) -> &'static str {
        match self {
            PemKind::Certificate => {
                "Set tls.cert to a PEM file whose first block is the server certificate (BEGIN CERTIFICATE), followed by any intermediate certificates."
            }
            PemKind::PrivateKey => {
                "Set tls.key to a PEM file containing one unencrypted private key: PKCS#8 (BEGIN PRIVATE KEY), PKCS#1 (BEGIN RSA PRIVATE KEY), or SEC1 (BEGIN EC PRIVATE KEY)."
            }
        }
    }

    fn empty_problem(self, path: &Path) -> String {
        match self {
            PemKind::Certificate => format!(
                "certificate file '{}' contains no PEM CERTIFICATE block",
                path.display()
            ),
            PemKind::PrivateKey => format!(
                "private key file '{}' contains no supported PEM private key block",
                path.display()
            ),
        }
    }
}

/// Turn a PEM read/parse error into a [`TlsError`] with a targeted message.
fn pem_error(kind: PemKind, path: &Path, err: rustls_pki_types::pem::Error) -> TlsError {
    use rustls_pki_types::pem::Error;

    let label = kind.label();
    match err {
        Error::Io(io_err) => {
            let reason = match io_err.kind() {
                io::ErrorKind::NotFound => "does not exist".to_string(),
                io::ErrorKind::PermissionDenied => "is not readable by the server user".to_string(),
                _ => format!("could not be read: {io_err}"),
            };
            TlsError::new(
                format!("{label} file '{}' {reason}", path.display()),
                format!(
                    "Check that {} points to an existing {label} file that the server user can read.",
                    kind.config_key()
                ),
            )
        }
        Error::NoItemsFound => TlsError::new(kind.empty_problem(path), kind.format_fix()),
        other => TlsError::new(
            format!(
                "{label} file '{}' is not valid PEM: {other}",
                path.display()
            ),
            kind.format_fix(),
        ),
    }
}

/// Load the full certificate chain, leaf first. Requires at least one cert.
fn load_cert_chain(path: &Path) -> Result<Vec<CertificateDer<'static>>, TlsError> {
    let iter = CertificateDer::pem_file_iter(path)
        .map_err(|err| pem_error(PemKind::Certificate, path, err))?;
    let mut chain: Vec<CertificateDer<'static>> = Vec::new();
    for item in iter {
        chain.push(item.map_err(|err| pem_error(PemKind::Certificate, path, err))?);
    }
    if chain.is_empty() {
        return Err(TlsError::new(
            PemKind::Certificate.empty_problem(path),
            PemKind::Certificate.format_fix(),
        ));
    }
    Ok(chain)
}

/// Load one PKCS#8, PKCS#1, or SEC1 private key from a PEM file.
fn load_private_key(path: &Path) -> Result<PrivateKeyDer<'static>, TlsError> {
    PrivateKeyDer::from_pem_file(path).map_err(|err| pem_error(PemKind::PrivateKey, path, err))
}

/// Read one DER TLV element.
///
/// Returns `(tag, value, full_tlv, rest)`. Only single-byte tags are accepted:
/// X.509 only uses universal and context-specific tags below 31 in the fields
/// this parser walks, and rejecting high-tag-number forms keeps skipping
/// predictable. Indefinite lengths (BER only) are rejected.
type DerTlv<'a> = (u8, &'a [u8], &'a [u8], &'a [u8]);

fn read_der_tlv(input: &[u8]) -> Result<DerTlv<'_>, &'static str> {
    let Some(&tag) = input.first() else {
        return Err("unexpected end of DER data");
    };
    if tag & 0x1f == 0x1f {
        return Err("unsupported high-tag-number DER element");
    }
    let Some(&first_len) = input.get(1) else {
        return Err("truncated DER header");
    };

    let (len, header_len) = if first_len & 0x80 == 0 {
        (first_len as usize, 2usize)
    } else {
        let count = (first_len & 0x7f) as usize;
        if count == 0 {
            return Err("indefinite DER length is not allowed");
        }
        if count > std::mem::size_of::<usize>() {
            return Err("DER length is too large");
        }
        let Some(len_bytes) = input.get(2..2 + count) else {
            return Err("truncated DER length");
        };
        let mut len = 0usize;
        for &byte in len_bytes {
            len = len
                .checked_mul(256)
                .and_then(|value| value.checked_add(byte as usize))
                .ok_or("DER length overflows")?;
        }
        (len, 2 + count)
    };

    let end = header_len.checked_add(len).ok_or("DER length overflows")?;
    if end > input.len() {
        return Err("DER element extends past the end of the certificate");
    }
    Ok((tag, &input[header_len..end], &input[..end], &input[end..]))
}

/// Skip one DER element, requiring `expected_tag`; `what` describes it.
fn skip_der<'a>(
    input: &'a [u8],
    expected_tag: u8,
    what: &'static str,
) -> Result<&'a [u8], &'static str> {
    let (tag, _value, _full, rest) = read_der_tlv(input)?;
    if tag != expected_tag {
        return Err(what);
    }
    Ok(rest)
}

/// Extract the full DER SubjectPublicKeyInfo TLV from a leaf certificate.
///
/// `Certificate ::= SEQUENCE { tbsCertificate SEQUENCE { [0] version OPTIONAL,
/// serialNumber, signature, issuer, validity, subject, subjectPublicKeyInfo,
/// ... }, ... }`. No `unsafe` and no ASN.1 dependency: only lengths and
/// tags are inspected, and the SPKI bytes are compared verbatim with the
/// public key derived from the private key.
fn certificate_spki(cert_der: &[u8]) -> Result<&[u8], &'static str> {
    // Certificate ::= SEQUENCE { tbsCertificate, signatureAlgorithm, signatureValue }
    let (tag, cert_body, _full, _rest) = read_der_tlv(cert_der)?;
    if tag != 0x30 {
        return Err("certificate is not a DER SEQUENCE");
    }

    // tbsCertificate ::= SEQUENCE { ... }
    let (tag, tbs_body, _full, _rest) = read_der_tlv(cert_body)?;
    if tag != 0x30 {
        return Err("tbsCertificate is not a DER SEQUENCE");
    }

    let mut rest = tbs_body;

    // version [0] EXPLICIT Version DEFAULT v1: present in v2/v3 certificates.
    let Some(&first_tag) = rest.first() else {
        return Err("tbsCertificate is empty");
    };
    if first_tag == 0xa0 {
        rest = skip_der(
            rest,
            0xa0,
            "tbsCertificate version is not a DER [0] element",
        )?;
    }

    rest = skip_der(
        rest,
        0x02,
        "tbsCertificate serialNumber is not a DER INTEGER",
    )?;
    rest = skip_der(rest, 0x30, "tbsCertificate signature is not a DER SEQUENCE")?;
    rest = skip_der(rest, 0x30, "tbsCertificate issuer is not a DER SEQUENCE")?;
    rest = skip_der(rest, 0x30, "tbsCertificate validity is not a DER SEQUENCE")?;
    rest = skip_der(rest, 0x30, "tbsCertificate subject is not a DER SEQUENCE")?;

    // subjectPublicKeyInfo SEQUENCE
    let (tag, _value, spki_tlv, _rest) = read_der_tlv(rest)?;
    if tag != 0x30 {
        return Err("tbsCertificate subjectPublicKeyInfo is not a DER SEQUENCE");
    }
    Ok(spki_tlv)
}

/// Check that the leaf certificate's SubjectPublicKeyInfo matches the private
/// key's public key. This is TLS-06: a mismatch must fail startup.
fn check_key_matches_leaf(
    tls: &TlsConfig,
    chain: &[CertificateDer<'static>],
    key: &PrivateKeyDer<'static>,
) -> Result<(), TlsError> {
    let provider = crypto_provider();
    let signing_key = provider
        .key_provider
        .load_private_key(key.clone_key())
        .map_err(|err| {
            TlsError::new(
                format!(
                    "private key file '{}' is not a usable TLS private key: {err}",
                    tls.key.display()
                ),
                "Use an unencrypted RSA, ECDSA (P-256 or P-384), or Ed25519 private key in PKCS#8, PKCS#1, or SEC1 PEM format.",
            )
        })?;

    let key_spki = signing_key.public_key().ok_or_else(|| {
        TlsError::new(
            format!(
                "private key file '{}' does not expose a public key for TLS",
                tls.key.display()
            ),
            "Use an RSA, ECDSA (P-256 or P-384), or Ed25519 private key.",
        )
    })?;

    let leaf = chain.first().ok_or_else(|| {
        TlsError::new(
            "the TLS certificate chain is empty",
            "Set tls.cert to a PEM file containing at least the leaf certificate.",
        )
    })?;
    let leaf_spki = certificate_spki(leaf.as_ref()).map_err(|reason| {
        TlsError::new(
            format!(
                "certificate file '{}' is not a valid X.509 certificate: {reason}",
                tls.cert.display()
            ),
            "Replace tls.cert with a valid PEM-encoded X.509 certificate chain, leaf certificate first.",
        )
    })?;

    if leaf_spki != key_spki.as_ref() {
        return Err(TlsError::new(
            format!(
                "TLS certificate and private key mismatch: the leaf certificate in '{}' does not match the key in '{}'",
                tls.cert.display(),
                tls.key.display()
            ),
            "Use a certificate and private key from the same pair: re-issue the certificate for this key, or point tls.key at the matching private key.",
        ));
    }

    Ok(())
}

/// Validate a certificate chain and key pair without opening a socket.
///
/// Checks that both files are readable, that the PEM parses (at least one
/// certificate and one private key), that the key type is supported, and that
/// the leaf certificate's SubjectPublicKeyInfo matches the key's public key.
/// Certificate expiry is deliberately not checked here (it is a P1 warning).
pub fn validate_tls(tls: &TlsConfig) -> Result<(), TlsError> {
    install_crypto_provider();
    let chain = load_cert_chain(&tls.cert)?;
    let key = load_private_key(&tls.key)?;
    check_key_matches_leaf(tls, &chain, &key)
}

/// Build one rustls server configuration from an already-validated block.
fn build_server_config(tls: &TlsConfig) -> Result<Arc<rustls::ServerConfig>, TlsError> {
    let chain = load_cert_chain(&tls.cert)?;
    let key = load_private_key(&tls.key)?;
    check_key_matches_leaf(tls, &chain, &key)?;

    let versions: &[&'static SupportedProtocolVersion] = match tls.min_version {
        TlsMinVersion::Tls12 => PROTOCOLS_TLS12_AND_13,
        TlsMinVersion::Tls13 => PROTOCOLS_TLS13_ONLY,
    };

    // Secure rustls defaults: no client authentication, no cipher overrides,
    // no resumption tweaks. Only the protocol-version floor and ALPN are set.
    let provider = crypto_provider();
    let mut rustls_config = rustls::ServerConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(versions)
        .map_err(|err| {
            TlsError::new(
                format!(
                    "TLS protocol settings for certificate '{}' could not be applied: {err}",
                    tls.cert.display()
                ),
                "Set tls.min_version to \"1.2\" or \"1.3\"; the server supports TLS 1.2 and TLS 1.3.",
            )
        })?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(|err| {
            TlsError::new(
                format!(
                    "TLS certificate chain '{}' could not be used: {err}",
                    tls.cert.display()
                ),
                "Provide a valid certificate chain whose leaf certificate matches tls.key; include any intermediate certificates after the leaf.",
            )
        })?;

    // 0.1.0 speaks HTTP/1.1 only. HTTP/2 is P1 and must not be advertised.
    rustls_config.alpn_protocols = vec![b"http/1.1".to_vec()];

    Ok(Arc::new(rustls_config))
}

/// Resolved TLS configuration for one listener (one or more HTTPS ports).
#[derive(Debug)]
pub struct ListenerTlsConfig {
    /// Global server index -> rustls configuration for that server block.
    pub configs: HashMap<usize, Arc<rustls::ServerConfig>>,
    /// Lowercase server name -> global server index.
    pub names: HashMap<String, usize>,
    /// Global index of the first server block on this listener.
    pub default_server: usize,
    /// True when `config.http.unknown_host == Reject`.
    pub reject_unknown_sni: bool,
}

impl ListenerTlsConfig {
    /// Resolve an SNI name to the global server index that should handle the
    /// connection.
    ///
    /// Matching names always resolve to their server block. An unknown name
    /// resolves to the listener's default server unless unknown hosts are
    /// rejected; a missing SNI always uses the default server.
    pub fn select_server(&self, sni: Option<&str>) -> Option<usize> {
        match sni {
            None => Some(self.default_server),
            Some(name) => {
                if let Some(&index) = self.names.get(name) {
                    return Some(index);
                }
                // Server names are stored lowercase; normalize defensively so a
                // caller that skipped lowercasing still gets a match.
                let lowered = name.to_ascii_lowercase();
                if let Some(&index) = self.names.get(lowered.as_str()) {
                    return Some(index);
                }
                if self.reject_unknown_sni {
                    None
                } else {
                    Some(self.default_server)
                }
            }
        }
    }

    /// The rustls configuration for one global server index, if it is on this
    /// listener.
    pub fn config_for(&self, server_index: usize) -> Option<&Arc<rustls::ServerConfig>> {
        self.configs.get(&server_index)
    }
}

/// Build one rustls `ServerConfig` per TLS server block on a listener.
///
/// `server_indices` are global indices into `config.servers`, in config order;
/// the first one is that listener's default server. Any missing TLS block,
/// unreadable file, invalid PEM, or certificate/key mismatch fails the whole
/// build so startup does not proceed with a partial TLS setup.
pub fn build_listener_tls(
    config: &Config,
    server_indices: &[usize],
) -> Result<ListenerTlsConfig, TlsError> {
    install_crypto_provider();

    let Some(&default_server) = server_indices.first() else {
        return Err(TlsError::new(
            "TLS listener has no server blocks",
            "Add at least one [[servers]] block with a [servers.tls] section to the listener's HTTPS addresses.",
        ));
    };

    let mut configs = HashMap::with_capacity(server_indices.len());
    let mut names = HashMap::new();

    for &server_index in server_indices {
        let Some(server) = config.servers.get(server_index) else {
            return Err(TlsError::new(
                format!("server index {server_index} does not exist"),
                "This is an internal configuration error; report the configuration that triggered it.",
            ));
        };

        let Some(tls) = server.tls.as_deref() else {
            let label = if server.server_names.is_empty() {
                format!("server block #{server_index}")
            } else {
                format!(
                    "server block #{server_index} ({})",
                    server.server_names.join(", ")
                )
            };
            return Err(TlsError::new(
                format!("{label} is assigned to a TLS listener but has no [servers.tls] section"),
                "Add a [servers.tls] section with cert and key to this server block, or remove it from the listener's HTTPS addresses.",
            ));
        };

        let rustls_config = build_server_config(tls)?;
        configs.insert(server_index, rustls_config);

        for name in &server.server_names {
            names.insert(name.to_ascii_lowercase(), server_index);
        }
    }

    Ok(ListenerTlsConfig {
        configs,
        names,
        default_server,
        reject_unknown_sni: matches!(config.http.unknown_host, UnknownHost::Reject),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::net::SocketAddr;
    use std::path::PathBuf;
    use std::time::Duration;

    use rustls_pki_types::ServerName;

    use crate::model::{
        AdminConfig, HeaderOps, HttpConfig, Limits, LogFormat, LogLevel, LoggingConfig,
        RuntimeConfig, ServerConfig, Timeouts, WorkerThreads,
    };

    fn fixture(name: &str) -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("tls")
            .join(name)
    }

    fn tls_pair(cert: &str, key: &str, min_version: TlsMinVersion) -> TlsConfig {
        TlsConfig {
            cert: fixture(cert),
            key: fixture(key),
            min_version,
        }
    }

    fn server_block(names: &[&str], tls: Option<TlsConfig>) -> ServerConfig {
        ServerConfig {
            listen: vec!["127.0.0.1:8443".parse::<SocketAddr>().unwrap()],
            server_names: names.iter().map(|name| (*name).to_string()).collect(),
            redirect_to_https: false,
            https_port: 443,
            tls: tls.map(Arc::new),
            headers: HeaderOps::default(),
            routes: Vec::new(),
        }
    }

    fn config_with(servers: Vec<ServerConfig>, unknown_host: UnknownHost) -> Config {
        Config {
            compression: None,
            runtime: RuntimeConfig {
                worker_threads: WorkerThreads::Fixed(1),
                shutdown_timeout: Duration::from_secs(10),
            },
            http: HttpConfig {
                unknown_host,
                trusted_proxies: Vec::new(),
                server_header: true,
                mime_types: HashMap::new(),
            },
            limits: Limits {
                max_connections: 100,
                max_header_bytes: 16 * 1024,
                max_headers: 100,
                max_body_size: 1024 * 1024,
            },
            timeouts: Timeouts {
                header_read: Duration::from_secs(10),
                body_read: Duration::from_secs(30),
                write: Duration::from_secs(30),
                keep_alive_idle: Duration::from_secs(60),
                tls_handshake: Duration::from_secs(10),
            },
            logging: LoggingConfig {
                level: LogLevel::Info,
                format: LogFormat::Text,
                access_log: true,
            },
            admin: AdminConfig {
                enabled: false,
                listen: "127.0.0.1:0".parse().unwrap(),
            },
            upstreams: HashMap::new(),
            servers: servers.into_iter().map(Arc::new).collect(),
        }
    }

    fn two_tls_servers(unknown_host: UnknownHost) -> Config {
        config_with(
            vec![
                server_block(
                    &["localhost"],
                    Some(tls_pair(
                        "localhost.pem",
                        "localhost.key",
                        TlsMinVersion::Tls12,
                    )),
                ),
                server_block(
                    &["other.test"],
                    Some(tls_pair(
                        "other.test.pem",
                        "other.test.key",
                        TlsMinVersion::Tls13,
                    )),
                ),
            ],
            unknown_host,
        )
    }

    // --- validate_tls -----------------------------------------------------

    #[test]
    fn validate_accepts_matching_localhost_pair() {
        validate_tls(&tls_pair(
            "localhost.pem",
            "localhost.key",
            TlsMinVersion::Tls12,
        ))
        .unwrap();
    }

    #[test]
    fn validate_accepts_matching_other_test_pair() {
        validate_tls(&tls_pair(
            "other.test.pem",
            "other.test.key",
            TlsMinVersion::Tls13,
        ))
        .unwrap();
    }

    #[test]
    fn validate_parses_soon_expiring_certificate_pair() {
        // Expiry is a P1 warning, not a startup failure; the pair still loads.
        validate_tls(&tls_pair(
            "expired.pem",
            "expired.key",
            TlsMinVersion::Tls12,
        ))
        .unwrap();
    }

    #[test]
    fn validate_rejects_mismatched_key() {
        let err = validate_tls(&tls_pair(
            "localhost.pem",
            "mismatched.key",
            TlsMinVersion::Tls12,
        ))
        .unwrap_err();
        assert!(
            err.problem.to_ascii_lowercase().contains("mismatch"),
            "problem was: {}",
            err.problem
        );
        assert!(!err.fix.is_empty(), "mismatch error needs a fix");
        assert_eq!(err.to_string(), err.problem);
    }

    #[test]
    fn validate_reports_missing_certificate_file() {
        let tls = TlsConfig {
            cert: fixture("does-not-exist.pem"),
            key: fixture("localhost.key"),
            min_version: TlsMinVersion::Tls12,
        };
        let err = validate_tls(&tls).unwrap_err();
        assert!(
            err.problem.contains("certificate file"),
            "problem was: {}",
            err.problem
        );
        assert!(
            err.problem.contains("does not exist"),
            "problem was: {}",
            err.problem
        );
        assert!(err.fix.contains("tls.cert"), "fix was: {}", err.fix);
    }

    #[test]
    fn validate_reports_missing_key_file() {
        let tls = TlsConfig {
            cert: fixture("localhost.pem"),
            key: fixture("does-not-exist.key"),
            min_version: TlsMinVersion::Tls12,
        };
        let err = validate_tls(&tls).unwrap_err();
        assert!(
            err.problem.contains("private key file"),
            "problem was: {}",
            err.problem
        );
        assert!(
            err.problem.contains("does not exist"),
            "problem was: {}",
            err.problem
        );
        assert!(err.fix.contains("tls.key"), "fix was: {}", err.fix);
    }

    #[test]
    fn validate_rejects_garbage_pem_files() {
        let dir = tempfile::tempdir().unwrap();
        let garbage = dir.path().join("garbage.pem");
        std::fs::write(&garbage, b"this is not a PEM file\n").unwrap();

        let cert_err = validate_tls(&TlsConfig {
            cert: garbage.clone(),
            key: fixture("localhost.key"),
            min_version: TlsMinVersion::Tls12,
        })
        .unwrap_err();
        assert!(
            cert_err.problem.contains("no PEM CERTIFICATE block"),
            "problem was: {}",
            cert_err.problem
        );
        assert!(
            cert_err.fix.contains("tls.cert"),
            "fix was: {}",
            cert_err.fix
        );

        let key_err = validate_tls(&TlsConfig {
            cert: fixture("localhost.pem"),
            key: garbage,
            min_version: TlsMinVersion::Tls12,
        })
        .unwrap_err();
        assert!(
            key_err
                .problem
                .contains("no supported PEM private key block"),
            "problem was: {}",
            key_err.problem
        );
        assert!(key_err.fix.contains("tls.key"), "fix was: {}", key_err.fix);
    }

    #[test]
    fn validate_rejects_broken_pem_encoding() {
        let dir = tempfile::tempdir().unwrap();
        let broken = dir.path().join("broken.pem");
        std::fs::write(
            &broken,
            b"-----BEGIN CERTIFICATE-----\n!!! not base64 !!!\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let err = validate_tls(&TlsConfig {
            cert: broken,
            key: fixture("localhost.key"),
            min_version: TlsMinVersion::Tls12,
        })
        .unwrap_err();
        assert!(
            err.problem.contains("not valid PEM"),
            "problem was: {}",
            err.problem
        );
    }

    #[test]
    fn validate_rejects_certificate_with_malformed_der() {
        let dir = tempfile::tempdir().unwrap();
        let bad_der = dir.path().join("bad-der.pem");
        // "MQA=" is base64 for the DER SET (0x31 0x00), not a Certificate SEQUENCE.
        std::fs::write(
            &bad_der,
            b"-----BEGIN CERTIFICATE-----\nMQA=\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let err = validate_tls(&TlsConfig {
            cert: bad_der,
            key: fixture("localhost.key"),
            min_version: TlsMinVersion::Tls12,
        })
        .unwrap_err();
        assert!(
            err.problem.contains("not a valid X.509 certificate"),
            "problem was: {}",
            err.problem
        );
        assert!(err.fix.contains("tls.cert"), "fix was: {}", err.fix);
    }

    #[test]
    fn validate_rejects_certificate_used_as_key() {
        let err = validate_tls(&TlsConfig {
            cert: fixture("localhost.pem"),
            key: fixture("localhost.pem"),
            min_version: TlsMinVersion::Tls12,
        })
        .unwrap_err();
        assert!(
            err.problem.contains("no supported PEM private key block"),
            "problem was: {}",
            err.problem
        );
        assert!(
            err.fix.contains("unencrypted private key"),
            "fix was: {}",
            err.fix
        );
    }

    // --- DER SPKI parser --------------------------------------------------

    #[test]
    fn der_parser_rejects_malformed_input() {
        assert!(certificate_spki(&[]).is_err());
        assert!(certificate_spki(&[0x30]).is_err());
        // A SEQUENCE with empty content is not a Certificate.
        assert!(certificate_spki(&[0x30, 0x00]).is_err());
        // Truncated long-form length.
        assert!(certificate_spki(&[0x30, 0x82, 0x01]).is_err());
        // Indefinite length (BER, not DER).
        assert!(certificate_spki(&[0x30, 0x80, 0x00, 0x00]).is_err());
        // Outer tag is not a SEQUENCE.
        assert!(certificate_spki(&[0x31, 0x00]).is_err());
        // Truncated element that claims to extend past the input.
        assert!(certificate_spki(&[0x30, 0x05, 0x30, 0x01]).is_err());
    }

    #[test]
    fn der_parser_accepts_versionless_v1_certificate() {
        // Minimal DER certificate without the optional [0] version:
        // tbsCertificate ::= SEQUENCE { serialNumber INTEGER, signature SEQUENCE,
        //   issuer SEQUENCE, validity SEQUENCE, subject SEQUENCE,
        //   subjectPublicKeyInfo SEQUENCE }.
        let spki = [0x30u8, 0x03, 0x02, 0x01, 0x00];
        let mut tbs_body = vec![
            0x02, 0x01, 0x01, // serialNumber
            0x30, 0x00, // signature
            0x30, 0x00, // issuer
            0x30, 0x00, // validity
            0x30, 0x00, // subject
        ];
        tbs_body.extend_from_slice(&spki);
        assert!(tbs_body.len() < 0x80);
        let mut tbs = vec![0x30, tbs_body.len() as u8];
        tbs.extend_from_slice(&tbs_body);

        let mut cert_body = tbs;
        cert_body.extend_from_slice(&[0x30, 0x00]); // signatureAlgorithm
        cert_body.extend_from_slice(&[0x03, 0x01, 0x00]); // signatureValue BIT STRING
        assert!(cert_body.len() < 0x80);
        let mut cert = vec![0x30, cert_body.len() as u8];
        cert.extend_from_slice(&cert_body);

        assert_eq!(certificate_spki(&cert).unwrap(), &spki[..]);
    }

    #[test]
    fn der_parser_extracts_leaf_spki_from_fixtures() {
        let localhost = load_cert_chain(&fixture("localhost.pem")).unwrap();
        let localhost_spki = certificate_spki(localhost[0].as_ref()).unwrap();
        assert_eq!(localhost_spki.first(), Some(&0x30));
        assert!(localhost_spki.len() < localhost[0].as_ref().len());

        let other = load_cert_chain(&fixture("other.test.pem")).unwrap();
        let other_spki = certificate_spki(other[0].as_ref()).unwrap();
        assert_eq!(other_spki.first(), Some(&0x30));
        assert_ne!(localhost_spki, other_spki);
    }

    // --- build_listener_tls -----------------------------------------------

    #[test]
    fn build_listener_tls_maps_names_and_selects_default() {
        let config = two_tls_servers(UnknownHost::Default);
        let listener = build_listener_tls(&config, &[0, 1]).unwrap();

        assert_eq!(listener.configs.len(), 2);
        assert!(listener.config_for(0).is_some());
        assert!(listener.config_for(1).is_some());
        assert!(listener.config_for(2).is_none());
        assert_eq!(listener.default_server, 0);
        assert!(!listener.reject_unknown_sni);
        assert_eq!(listener.names.get("localhost"), Some(&0));
        assert_eq!(listener.names.get("other.test"), Some(&1));

        assert_eq!(listener.select_server(Some("localhost")), Some(0));
        assert_eq!(listener.select_server(Some("other.test")), Some(1));
        // Case-insensitive lookup is defensive; config validation lowercases.
        assert_eq!(listener.select_server(Some("LocalHost")), Some(0));
        // Unknown SNI under unknown_host=default uses the default server.
        assert_eq!(listener.select_server(Some("unknown.example")), Some(0));
        // No SNI always uses the default server.
        assert_eq!(listener.select_server(None), Some(0));

        for index in [0usize, 1] {
            let rustls_config = listener.config_for(index).unwrap();
            assert_eq!(
                rustls_config.alpn_protocols,
                vec![b"http/1.1".to_vec()],
                "server {index} must advertise only http/1.1"
            );
        }
    }

    #[test]
    fn build_listener_tls_rejects_unknown_sni_when_configured() {
        let config = two_tls_servers(UnknownHost::Reject);
        let listener = build_listener_tls(&config, &[0, 1]).unwrap();

        assert!(listener.reject_unknown_sni);
        assert_eq!(listener.select_server(Some("localhost")), Some(0));
        assert_eq!(listener.select_server(Some("other.test")), Some(1));
        // Unknown SNI under unknown_host=reject is refused.
        assert_eq!(listener.select_server(Some("unknown.example")), None);
        // No SNI still uses the default server.
        assert_eq!(listener.select_server(None), Some(0));
    }

    #[test]
    fn build_listener_tls_default_is_first_indices_entry() {
        // Plain HTTP block at index 0; the TLS listener owns indices 1 and 2.
        let config = config_with(
            vec![
                server_block(&["plain.test"], None),
                server_block(
                    &["localhost"],
                    Some(tls_pair(
                        "localhost.pem",
                        "localhost.key",
                        TlsMinVersion::Tls12,
                    )),
                ),
                server_block(
                    &["other.test"],
                    Some(tls_pair(
                        "other.test.pem",
                        "other.test.key",
                        TlsMinVersion::Tls12,
                    )),
                ),
            ],
            UnknownHost::Default,
        );
        let listener = build_listener_tls(&config, &[1, 2]).unwrap();

        assert_eq!(listener.default_server, 1);
        assert!(listener.config_for(0).is_none());
        assert!(listener.config_for(1).is_some());
        assert!(listener.config_for(2).is_some());
        assert_eq!(listener.names.get("localhost"), Some(&1));
        assert_eq!(listener.names.get("other.test"), Some(&2));
        assert_eq!(listener.select_server(None), Some(1));
        assert_eq!(listener.select_server(Some("unknown.example")), Some(1));
        assert_eq!(listener.select_server(Some("other.test")), Some(2));
    }

    #[test]
    fn build_listener_tls_rejects_empty_indices() {
        let config = two_tls_servers(UnknownHost::Default);
        let err = build_listener_tls(&config, &[]).unwrap_err();
        assert!(
            err.problem.contains("no server blocks"),
            "problem was: {}",
            err.problem
        );
        assert!(!err.fix.is_empty());
    }

    #[test]
    fn build_listener_tls_requires_tls_on_every_indexed_server() {
        let config = config_with(
            vec![
                server_block(
                    &["localhost"],
                    Some(tls_pair(
                        "localhost.pem",
                        "localhost.key",
                        TlsMinVersion::Tls12,
                    )),
                ),
                server_block(&["plain.test"], None),
            ],
            UnknownHost::Default,
        );

        let err = build_listener_tls(&config, &[0, 1]).unwrap_err();
        assert!(
            err.problem.contains("server block #1"),
            "problem was: {}",
            err.problem
        );
        assert!(
            err.problem.contains("[servers.tls]"),
            "problem was: {}",
            err.problem
        );
        assert!(err.fix.contains("[servers.tls]"), "fix was: {}", err.fix);

        let err = build_listener_tls(&config, &[7]).unwrap_err();
        assert!(
            err.problem.contains("does not exist"),
            "problem was: {}",
            err.problem
        );
    }

    #[test]
    fn build_listener_tls_propagates_certificate_errors() {
        let config = config_with(
            vec![server_block(
                &["localhost"],
                Some(tls_pair(
                    "localhost.pem",
                    "mismatched.key",
                    TlsMinVersion::Tls12,
                )),
            )],
            UnknownHost::Default,
        );
        let err = build_listener_tls(&config, &[0]).unwrap_err();
        assert!(
            err.problem.to_ascii_lowercase().contains("mismatch"),
            "problem was: {}",
            err.problem
        );
    }

    // --- In-memory handshake checks (TLS-01/04/05, ALPN) -------------------

    /// Test-only verifier that skips chain/hostname trust checks (the fixture
    /// certificates are self-signed CAs) but still checks handshake signatures
    /// against the certificate's public key.
    #[derive(Debug)]
    struct AcceptAnyServerCert {
        supported: rustls::crypto::WebPkiSupportedAlgorithms,
    }

    impl rustls::client::danger::ServerCertVerifier for AcceptAnyServerCert {
        fn verify_server_cert(
            &self,
            _end_entity: &CertificateDer<'_>,
            _intermediates: &[CertificateDer<'_>],
            _server_name: &ServerName<'_>,
            _ocsp_response: &[u8],
            _now: rustls_pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            Ok(rustls::client::danger::ServerCertVerified::assertion())
        }

        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(message, cert, dss, &self.supported)
        }

        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(message, cert, dss, &self.supported)
        }

        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.supported.supported_schemes()
        }
    }

    fn client_config(
        versions: &[&'static SupportedProtocolVersion],
        alpn: &[&[u8]],
    ) -> rustls::ClientConfig {
        let provider = crypto_provider();
        let verifier = Arc::new(AcceptAnyServerCert {
            supported: provider.signature_verification_algorithms,
        });
        let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(versions)
            .unwrap()
            .dangerous()
            .with_custom_certificate_verifier(verifier)
            .with_no_client_auth();
        config.alpn_protocols = alpn.iter().map(|protocol| protocol.to_vec()).collect();
        config
    }

    /// Drive a full TLS handshake in memory between a fresh client and server
    /// connection. Returns the negotiated version and ALPN protocol.
    fn drive_handshake(
        server_config: &Arc<rustls::ServerConfig>,
        client_config: &rustls::ClientConfig,
    ) -> Result<(rustls::ProtocolVersion, Option<Vec<u8>>), rustls::Error> {
        let server_name = ServerName::try_from("localhost").unwrap().to_owned();
        let mut client =
            rustls::ClientConnection::new(Arc::new(client_config.clone()), server_name)
                .expect("client connection");
        let mut server =
            rustls::ServerConnection::new(server_config.clone()).expect("server connection");
        let mut c2s = Vec::new();
        let mut s2c = Vec::new();

        for _ in 0..8 {
            c2s.clear();
            let written = client.write_tls(&mut c2s).expect("client write_tls");
            if written > 0 {
                server.read_tls(&mut &c2s[..]).expect("server read_tls");
                server.process_new_packets()?;
            }

            s2c.clear();
            let written = server.write_tls(&mut s2c).expect("server write_tls");
            if written > 0 {
                client.read_tls(&mut &s2c[..]).expect("client read_tls");
                client.process_new_packets()?;
            }

            if !client.is_handshaking() && !server.is_handshaking() {
                let version = client.protocol_version().ok_or_else(|| {
                    rustls::Error::General("handshake finished without a version".to_string())
                })?;
                let alpn = client.alpn_protocol().map(|protocol| protocol.to_vec());
                return Ok((version, alpn));
            }
        }

        Err(rustls::Error::General(
            "handshake did not finish".to_string(),
        ))
    }

    #[test]
    fn min_version_tls12_accepts_tls12_and_negotiates_tls13() {
        let config = two_tls_servers(UnknownHost::Default);
        let listener = build_listener_tls(&config, &[0, 1]).unwrap();
        let server = listener.config_for(0).unwrap().clone();

        // A client offering only TLS 1.2 succeeds when min_version is 1.2.
        let client = client_config(&[&TLS12], &[&b"http/1.1"[..], &b"h2"[..]]);
        let (version, alpn) = drive_handshake(&server, &client).unwrap();
        assert_eq!(version, rustls::ProtocolVersion::TLSv1_2);
        // h2 is offered by the client but the server answers http/1.1 only.
        assert_eq!(alpn.as_deref(), Some(&b"http/1.1"[..]));

        // A client offering both versions negotiates TLS 1.3.
        let client = client_config(&[&TLS12, &TLS13], &[&b"http/1.1"[..]]);
        let (version, _) = drive_handshake(&server, &client).unwrap();
        assert_eq!(version, rustls::ProtocolVersion::TLSv1_3);
    }

    #[test]
    fn min_version_tls13_rejects_tls12_only_client() {
        let config = two_tls_servers(UnknownHost::Default);
        let listener = build_listener_tls(&config, &[0, 1]).unwrap();
        // Server index 1 is configured with min_version = 1.3.
        let server = listener.config_for(1).unwrap().clone();

        let tls12_only = client_config(&[&TLS12], &[&b"http/1.1"[..]]);
        assert!(
            drive_handshake(&server, &tls12_only).is_err(),
            "TLS 1.2 client must be rejected when min_version is 1.3"
        );

        let both = client_config(&[&TLS12, &TLS13], &[&b"http/1.1"[..], &b"h2"[..]]);
        let (version, alpn) = drive_handshake(&server, &both).unwrap();
        assert_eq!(version, rustls::ProtocolVersion::TLSv1_3);
        assert_eq!(alpn.as_deref(), Some(&b"http/1.1"[..]));
    }
}
