//! The one TLS configuration for Sandhi's outbound connections.
//!
//! Every outbound HTTPS client is built from [`client_config`] or [`platform_client_config`]
//! and handed to reqwest with `use_preconfigured_tls`. Two reasons:
//!
//! - **Post-quantum key exchange.** The configuration names the `aws-lc-rs` provider, whose
//!   first key-exchange group is `X25519MLKEM768`: a classical X25519 exchange combined with
//!   ML-KEM (FIPS 203). A server that offers it gets a hybrid post-quantum handshake. A server
//!   that does not picks one of the classical groups offered after it (P-384, X25519 or
//!   P-256). `ring`, the provider reqwest 0.12 falls back to on its own, has no post-quantum
//!   group.
//! - **No process-global state.** reqwest 0.12 takes whichever provider the application
//!   installed process-wide and otherwise falls back to `ring`. Building the configuration
//!   here selects the provider for these connections only, so an application embedding Sandhi
//!   keeps its own choice for its own. The proxy's TLS listener follows the same rule.
//!
//! Trust is what it was when reqwest applied it: the platform store plus Mozilla's bundled
//! roots by default, or exactly the certificates a `ca_file` names. ADR-0051 records the
//! decision and what it does not cover: certificate and token signatures stay classical.

use std::sync::Arc;

use rustls::pki_types::{
    pem::{from_buf, SectionKind},
    CertificateDer, PrivateKeyDer,
};

/// The trust anchors an outbound client accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Trust {
    /// Exactly the certificates passed with it, and nothing else.
    ///
    /// Explicit trust is replacement trust: the peer must chain to one of those certificates,
    /// even where the platform store would have accepted it.
    Certificates,
    /// The platform trust store plus Mozilla's bundled roots.
    Platform,
    /// [`Trust::Platform`] plus the certificates passed with it.
    PlatformAndCertificates,
}

impl Trust {
    /// [`Trust::Platform`] when `certificates` is empty, otherwise
    /// [`Trust::PlatformAndCertificates`].
    pub fn platform_and(certificates: &[CertificateDer<'static>]) -> Self {
        if certificates.is_empty() {
            Self::Platform
        } else {
            Self::PlatformAndCertificates
        }
    }
}

/// A client certificate and its private key, for a peer that requires mutual TLS.
#[derive(Debug)]
pub struct Identity {
    certificates: Vec<CertificateDer<'static>>,
    key: PrivateKeyDer<'static>,
}

impl Clone for Identity {
    fn clone(&self) -> Self {
        Self {
            certificates: self.certificates.clone(),
            key: self.key.clone_key(),
        }
    }
}

impl Identity {
    /// Parse a PEM file that holds a certificate chain and one private key.
    ///
    /// This accepts what reqwest's `Identity::from_pem` accepted on Sandhi's behalf:
    /// CERTIFICATE sections in order, and the last private key of any of the three kinds. A
    /// section of any other recognised kind, a file without a certificate or one without a key
    /// is refused. A section whose label is not recognised is skipped.
    pub fn from_pem(pem: &[u8]) -> Result<Self, String> {
        let mut certificates = Vec::new();
        let mut keys = Vec::new();
        let mut cursor = std::io::Cursor::new(pem);
        while let Some((kind, data)) =
            from_buf(&mut cursor).map_err(|_| "invalid identity PEM file".to_string())?
        {
            match kind {
                SectionKind::Certificate => certificates.push(data.into()),
                SectionKind::PrivateKey => keys.push(PrivateKeyDer::Pkcs8(data.into())),
                SectionKind::RsaPrivateKey => keys.push(PrivateKeyDer::Pkcs1(data.into())),
                SectionKind::EcPrivateKey => keys.push(PrivateKeyDer::Sec1(data.into())),
                _ => {
                    return Err(
                        "identity PEM file holds a section that is neither a certificate nor a private key"
                            .to_string(),
                    )
                }
            }
        }
        match (keys.pop(), certificates.is_empty()) {
            (Some(key), false) => Ok(Self { certificates, key }),
            _ => Err("identity PEM file needs a certificate and a private key".to_string()),
        }
    }
}

/// The crypto provider for every Sandhi TLS connection, inbound and outbound.
///
/// Its key-exchange groups, in preference order, are `X25519MLKEM768`, P-384, X25519 and
/// P-256. [`client_config`] and the proxy's TLS listener both name it explicitly.
pub fn crypto_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::aws_lc_rs::default_provider())
}

/// Build the TLS configuration for one outbound client.
///
/// `certificates` are the anchors for [`Trust::Certificates`] and
/// [`Trust::PlatformAndCertificates`]; [`Trust::Platform`] ignores them. `identity` is the
/// client certificate to present when the peer asks for one.
pub fn client_config(
    trust: Trust,
    certificates: &[CertificateDer<'static>],
    identity: Option<&Identity>,
) -> Result<rustls::ClientConfig, String> {
    config_from(anchors(trust, certificates, platform_roots)?, identity)
}

/// The configuration for a client that trusts the platform store and Mozilla's bundled roots.
pub fn platform_client_config() -> Result<rustls::ClientConfig, String> {
    client_config(Trust::Platform, &[], None)
}

/// A reqwest client that trusts the platform store and Mozilla's bundled roots, with
/// reqwest's other defaults.
///
/// `reqwest::Client::new()` cannot be used in this dependency graph: with no `ring` provider
/// compiled, reqwest has no provider to fall back to and panics. A client that needs other
/// settings starts from [`client_config`] and `use_preconfigured_tls`.
pub fn platform_client() -> reqwest::Client {
    reqwest::Client::builder()
        .use_preconfigured_tls(
            platform_client_config().expect("the platform trust store must load"),
        )
        .build()
        .expect("a client with the platform trust store must be constructible")
}

/// The anchors for one client. `platform` supplies the platform store.
///
/// A certificate named for one client is trusted by that client alone: [`Trust::Certificates`]
/// replaces the platform store with the named certificates, [`Trust::Platform`] takes the
/// platform store as it is, and [`Trust::PlatformAndCertificates`] adds them to it.
fn anchors(
    trust: Trust,
    certificates: &[CertificateDer<'static>],
    platform: impl FnOnce() -> Result<rustls::RootCertStore, String>,
) -> Result<rustls::RootCertStore, String> {
    let mut roots = match trust {
        Trust::Certificates => rustls::RootCertStore::empty(),
        Trust::Platform => return platform(),
        Trust::PlatformAndCertificates => platform()?,
    };
    for certificate in certificates {
        roots
            .add(certificate.clone())
            .map_err(|error| format!("certificate is not a valid trust anchor: {error}"))?;
    }
    Ok(roots)
}

fn config_from(
    roots: rustls::RootCertStore,
    identity: Option<&Identity>,
) -> Result<rustls::ClientConfig, String> {
    let builder = rustls::ClientConfig::builder_with_provider(crypto_provider())
        .with_safe_default_protocol_versions()
        .map_err(|error| format!("selecting safe TLS protocol versions: {error}"))?
        .with_root_certificates(roots);
    let mut config = match identity {
        None => builder.with_no_client_auth(),
        Some(identity) => builder
            .with_client_auth_cert(identity.certificates.clone(), identity.key.clone_key())
            .map_err(|error| format!("client certificate and private key do not match: {error}"))?,
    };
    // HTTP/1.1 only, which is what Sandhi's own builds advertised before: no Sandhi feature
    // enables reqwest's `http2`. A downstream binary that enables it no longer has Sandhi's
    // clients offer `h2`.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(config)
}

/// The platform trust store on top of Mozilla's bundled roots.
///
/// Native stores often hold certificates rustls cannot parse, such as roots without X509
/// extensions; those are skipped. Loading fails only when the store yielded certificates and
/// not one of them was usable, as it did when reqwest loaded them.
fn platform_roots() -> Result<rustls::RootCertStore, String> {
    roots_over(rustls_native_certs::load_native_certs)
}

/// [`platform_roots`], with the native store supplied by `native`.
fn roots_over(
    native: impl FnOnce() -> rustls_native_certs::CertificateResult,
) -> Result<rustls::RootCertStore, String> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = native();
    let (mut usable, mut rejected) = (0usize, 0usize);
    for certificate in native.certs {
        match roots.add(certificate) {
            Ok(()) => usable += 1,
            Err(_) => rejected += 1,
        }
    }
    if usable == 0 && rejected > 0 {
        let reason = if native.errors.is_empty() {
            "zero valid certificates found in native root store".to_string()
        } else {
            native
                .errors
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .join("\n")
        };
        return Err(reason);
    }
    Ok(roots)
}

#[cfg(test)]
mod tests {
    use super::{
        anchors, client_config, config_from, crypto_provider, platform_roots, roots_over, Identity,
        Trust,
    };
    use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    const HYBRID: &str = "X25519MLKEM768";

    struct Authority {
        certificate: rcgen::Certificate,
        key: rcgen::KeyPair,
    }

    impl Authority {
        fn new() -> Self {
            let key = rcgen::KeyPair::generate().expect("key");
            let mut params = rcgen::CertificateParams::new(Vec::<String>::new()).expect("params");
            params.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
            params
                .distinguished_name
                .push(rcgen::DnType::CommonName, "Sandhi test authority");
            let certificate = params.self_signed(&key).expect("authority");
            Self { certificate, key }
        }

        fn der(&self) -> CertificateDer<'static> {
            self.certificate.der().clone()
        }

        /// A certificate for `localhost`, signed by this authority.
        fn mint(&self, name: &str) -> Leaf {
            let key = rcgen::KeyPair::generate().expect("key");
            let params = rcgen::CertificateParams::new(vec![name.to_string()]).expect("params");
            let certificate = params
                .signed_by(&key, &self.certificate, &self.key)
                .expect("leaf");
            Leaf { certificate, key }
        }
    }

    struct Leaf {
        certificate: rcgen::Certificate,
        key: rcgen::KeyPair,
    }

    impl Leaf {
        /// The certificate followed by its private key, as an identity file holds them.
        fn identity_pem(&self) -> Vec<u8> {
            let mut pem = self.certificate.pem().into_bytes();
            pem.extend_from_slice(self.key.serialize_pem().as_bytes());
            pem
        }
    }

    /// A server for exactly one connection. It reports the key-exchange group it negotiated,
    /// or the error that ended the handshake.
    async fn serve(
        leaf: &Leaf,
        require_client_certificate: Option<&Authority>,
    ) -> (
        std::net::SocketAddr,
        impl std::future::Future<Output = Result<String, String>>,
    ) {
        let builder = rustls::ServerConfig::builder_with_provider(crypto_provider())
            .with_safe_default_protocol_versions()
            .expect("versions");
        let with_verifier = match require_client_certificate {
            None => builder.with_no_client_auth(),
            Some(authority) => {
                let roots = store(&[authority.der()]);
                let verifier = rustls::server::WebPkiClientVerifier::builder_with_provider(
                    Arc::new(roots),
                    crypto_provider(),
                )
                .build()
                .expect("verifier");
                builder.with_client_cert_verifier(verifier)
            }
        };
        let mut config = with_verifier
            .with_single_cert(
                vec![leaf.certificate.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf.key.serialize_der())),
            )
            .expect("identity");
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let address = listener.local_addr().expect("address");
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(config));
        let served = async move {
            let (stream, _) = listener.accept().await.expect("accept");
            let mut tls = acceptor
                .accept(stream)
                .await
                .map_err(|error| error.to_string())?;
            let group = tls
                .get_ref()
                .1
                .negotiated_key_exchange_group()
                .map(|group| format!("{:?}", group.name()))
                .unwrap_or_default();
            let mut request = Vec::new();
            let mut byte = [0u8; 1];
            while !request.ends_with(b"\r\n\r\n") {
                if tls.read(&mut byte).await.expect("read") == 0 {
                    break;
                }
                request.push(byte[0]);
            }
            tls.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\nok")
                .await
                .expect("write");
            let _ = tls.shutdown().await;
            Ok(group)
        };
        (address, served)
    }

    async fn get(client: &reqwest::Client, address: std::net::SocketAddr) -> Result<u16, String> {
        // By name: the server certificate is issued for `localhost`.
        client
            .get(format!("https://localhost:{}/", address.port()))
            .send()
            .await
            .and_then(|response| response.error_for_status())
            .map(|response| response.status().as_u16())
            .map_err(|error| {
                let mut causes = Vec::new();
                let mut source: Option<&(dyn std::error::Error + 'static)> = Some(&error);
                while let Some(current) = source {
                    causes.push(current.to_string());
                    source = current.source();
                }
                causes.join(" | ")
            })
    }

    fn client_with(config: rustls::ClientConfig) -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .use_preconfigured_tls(config)
            .build()
            .expect("client")
    }

    fn scoped(certificates: &[CertificateDer<'static>]) -> reqwest::Client {
        client_with(client_config(Trust::Certificates, certificates, None).expect("configuration"))
    }

    /// A root store holding exactly `certificates`.
    fn store(certificates: &[CertificateDer<'static>]) -> rustls::RootCertStore {
        let mut roots = rustls::RootCertStore::empty();
        for certificate in certificates {
            roots.add(certificate.clone()).expect("a valid anchor");
        }
        roots
    }

    /// A client whose "platform store" is a stand-in, so the real one is never consulted.
    fn standing_on(
        trust: Trust,
        certificates: &[CertificateDer<'static>],
        platform: &rustls::RootCertStore,
    ) -> reqwest::Client {
        let stand_in = platform.clone();
        client_with(
            config_from(
                anchors(trust, certificates, || Ok(stand_in)).expect("anchors"),
                None,
            )
            .expect("configuration"),
        )
    }

    /// A refused handshake fails on both ends: the client reports a certificate error and the
    /// server never completes the handshake.
    async fn assert_refused<S>(client: &reqwest::Client, address: std::net::SocketAddr, served: S)
    where
        S: std::future::Future<Output = Result<String, String>>,
    {
        let bound = std::time::Duration::from_secs(10);
        let (outcome, server) =
            tokio::time::timeout(bound, async { tokio::join!(get(client, address), served) })
                .await
                .expect("the refused connection must settle, not hang");
        let cause = outcome.expect_err("the handshake must be refused");
        assert!(cause.to_lowercase().contains("certificate"), "{cause}");
        assert!(
            server.is_err(),
            "the server must not complete a handshake: {server:?}"
        );
    }

    #[test]
    fn the_provider_offers_the_hybrid_post_quantum_group_first() {
        let groups: Vec<String> = crypto_provider()
            .kx_groups
            .iter()
            .map(|group| format!("{:?}", group.name()))
            .collect();
        // The ladder every Sandhi connection offers. A change here is a change to the
        // post-quantum posture and belongs in ADR-0051 with it.
        assert_eq!(groups, [HYBRID, "secp384r1", "X25519", "secp256r1"]);
    }

    /// A native-store result holding `certificates` and no load errors.
    fn native(certificates: &[CertificateDer<'static>]) -> rustls_native_certs::CertificateResult {
        let mut native = rustls_native_certs::CertificateResult::default();
        native.certs = certificates.to_vec();
        native
    }

    /// The subjects a store names, in the encoding the store reports them.
    fn subjects(roots: &rustls::RootCertStore) -> Vec<Vec<u8>> {
        roots
            .subjects()
            .iter()
            .map(|name| name.as_ref().to_vec())
            .collect()
    }

    #[test]
    fn the_platform_store_loads_and_holds_at_least_mozillas_roots() {
        // The real platform store. This only shows that it loads with at least as many
        // certificates as Mozilla's set: a host's own store can be that large by itself.
        let roots = platform_roots().expect("platform roots");
        assert!(roots.len() >= webpki_roots::TLS_SERVER_ROOTS.len());
    }

    #[test]
    fn mozillas_roots_are_added_whatever_the_native_store_holds() {
        // Checked without the host's own store, which can cover every Mozilla root by name.
        let mut mozilla = rustls::RootCertStore::empty();
        mozilla.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let loaded = subjects(&roots_over(|| native(&[])).expect("an empty native store loads"));
        assert_eq!(loaded.len(), mozilla.len());
        for subject in subjects(&mozilla) {
            assert!(
                loaded.contains(&subject),
                "Mozilla's roots are missing from the platform store"
            );
        }
    }

    #[test]
    fn the_native_store_joins_mozillas_roots_and_skips_what_it_cannot_parse() {
        let authority = Authority::new();
        let roots = roots_over(|| native(&[authority.der(), CertificateDer::from(vec![1, 2, 3])]))
            .expect("a usable native certificate loads");
        assert_eq!(
            roots.len(),
            webpki_roots::TLS_SERVER_ROOTS.len() + 1,
            "Mozilla's roots, the usable native certificate and nothing unusable"
        );
    }

    #[test]
    fn a_native_store_whose_certificates_are_all_unusable_fails_to_load() {
        let error = roots_over(|| native(&[CertificateDer::from(vec![1, 2, 3])]))
            .expect_err("no usable native certificate");
        assert_eq!(error, "zero valid certificates found in native root store");
    }

    #[test]
    fn load_errors_are_reported_when_no_native_certificate_is_usable() {
        let mut unusable = native(&[CertificateDer::from(vec![1, 2, 3])]);
        unusable.errors.push(rustls_native_certs::Error {
            context: "reading the native store",
            kind: rustls_native_certs::ErrorKind::Os(Box::new(std::io::Error::other(
                "store unavailable",
            ))),
        });
        let error = roots_over(|| unusable).expect_err("no usable native certificate");
        assert_eq!(error, "reading the native store: store unavailable");
    }

    #[tokio::test]
    async fn a_scoped_ca_client_negotiates_the_hybrid_post_quantum_group() {
        let authority = Authority::new();
        let leaf = authority.mint("localhost");
        let (address, served) = serve(&leaf, None).await;
        let client = scoped(&[authority.der()]);
        let (status, group) = tokio::join!(get(&client, address), served);
        assert_eq!(status.expect("the scoped authority is trusted"), 200);
        assert_eq!(group.expect("handshake completes"), HYBRID);
    }

    #[tokio::test]
    async fn a_scoped_ca_client_refuses_a_server_signed_by_another_authority() {
        let trusted = Authority::new();
        let leaf = Authority::new().mint("localhost");
        let (address, served) = serve(&leaf, None).await;
        let client = scoped(&[trusted.der()]);
        assert_refused(&client, address, served).await;
    }

    #[tokio::test]
    async fn explicit_trust_is_replacement_trust_even_when_the_platform_store_would_accept() {
        let authority = Authority::new();
        let leaf = authority.mint("localhost");
        let (address, served) = serve(&leaf, None).await;
        // Trust::Certificates with nothing named: the platform store is not consulted.
        let client = standing_on(Trust::Certificates, &[], &store(&[authority.der()]));
        assert_refused(&client, address, served).await;
    }

    #[tokio::test]
    async fn platform_trust_plus_a_named_certificate_accepts_either() {
        let authority = Authority::new();
        let named = Authority::new();
        let platform = store(&[authority.der()]);

        let leaf = named.mint("localhost");
        let (address, served) = serve(&leaf, None).await;
        let client = standing_on(Trust::PlatformAndCertificates, &[named.der()], &platform);
        let (status, group) = tokio::join!(get(&client, address), served);
        assert_eq!(
            status.expect("the named certificate joins the platform store"),
            200
        );
        assert_eq!(group.expect("handshake completes"), HYBRID);

        let leaf = authority.mint("localhost");
        let (address, served) = serve(&leaf, None).await;
        let client = standing_on(Trust::PlatformAndCertificates, &[named.der()], &platform);
        let (status, group) = tokio::join!(get(&client, address), served);
        assert_eq!(status.expect("the platform store still applies"), 200);
        assert_eq!(group.expect("handshake completes"), HYBRID);
    }

    #[tokio::test]
    async fn platform_trust_ignores_certificates_passed_with_it() {
        // A stand-in with no roots, so only the passed certificate could vouch for the server.
        let authority = Authority::new();
        let leaf = authority.mint("localhost");
        let (address, served) = serve(&leaf, None).await;
        let client = standing_on(
            Trust::Platform,
            &[authority.der()],
            &rustls::RootCertStore::empty(),
        );
        assert_refused(&client, address, served).await;
    }

    #[tokio::test]
    async fn the_same_certificate_is_trusted_under_platform_and_certificates() {
        let authority = Authority::new();
        let leaf = authority.mint("localhost");
        let (address, served) = serve(&leaf, None).await;
        let client = standing_on(
            Trust::PlatformAndCertificates,
            &[authority.der()],
            &rustls::RootCertStore::empty(),
        );
        let (status, group) = tokio::join!(get(&client, address), served);
        assert_eq!(status.expect("the passed certificate is trusted"), 200);
        assert_eq!(group.expect("handshake completes"), HYBRID);
    }

    #[test]
    fn a_named_anchor_that_is_not_a_certificate_is_refused() {
        let error = client_config(
            Trust::Certificates,
            &[CertificateDer::from(vec![1, 2, 3])],
            None,
        )
        .expect_err("bytes that are not a certificate must be refused");
        assert!(error.contains("not a valid trust anchor"), "{error}");
    }

    #[test]
    fn trust_platform_and_names_the_composition() {
        assert_eq!(Trust::platform_and(&[]), Trust::Platform);
        let authority = Authority::new();
        assert_eq!(
            Trust::platform_and(&[authority.der()]),
            Trust::PlatformAndCertificates
        );
    }

    #[test]
    fn identity_pem_needs_a_certificate_and_a_private_key() {
        let authority = Authority::new();
        let leaf = authority.mint("client");
        let identity = Identity::from_pem(&leaf.identity_pem()).expect("certificate then key");
        assert_eq!(identity.certificates, [leaf.certificate.der().clone()]);
        assert_eq!(identity.key.secret_der(), leaf.key.serialize_der());

        let certificate_only = leaf.certificate.pem();
        assert!(
            Identity::from_pem(certificate_only.as_bytes()).is_err(),
            "no key"
        );
        let key_only = leaf.key.serialize_pem();
        assert!(
            Identity::from_pem(key_only.as_bytes()).is_err(),
            "no certificate"
        );
        let other_section = Identity::from_pem(
            b"-----BEGIN CERTIFICATE REQUEST-----\nMA==\n-----END CERTIFICATE REQUEST-----\n",
        )
        .expect_err("another section kind");
        assert_eq!(
            other_section,
            "identity PEM file holds a section that is neither a certificate nor a private key"
        );
        assert!(Identity::from_pem(b"not pem").is_err(), "not PEM");
    }

    #[test]
    fn a_pem_section_whose_label_is_not_recognised_is_skipped() {
        let authority = Authority::new();
        let leaf = authority.mint("client");
        let mut pem = b"-----BEGIN NOT A RECOGNISED SECTION-----\nMA==\n-----END NOT A RECOGNISED SECTION-----\n".to_vec();
        pem.extend_from_slice(&leaf.identity_pem());
        let identity = Identity::from_pem(&pem).expect("the section is skipped");
        assert_eq!(identity.certificates, [leaf.certificate.der().clone()]);
    }

    #[test]
    fn identity_pem_reads_every_private_key_section_reqwest_read() {
        let authority = Authority::new();
        let leaf = authority.mint("client");
        let certificate = leaf.certificate.pem();
        let key = leaf.key.serialize_pem();
        // rcgen writes PKCS#8 ("PRIVATE KEY"). The other two headers carry the same bytes
        // here: this is about which section kind maps to which encoding. Whether the bytes
        // are a usable key of that kind is the next test's concern.
        let with_header =
            |header: &str| format!("{certificate}{}", key.replace("PRIVATE KEY", header));

        let pkcs8 = Identity::from_pem(&leaf.identity_pem()).expect("PRIVATE KEY");
        assert!(matches!(pkcs8.key, PrivateKeyDer::Pkcs8(_)));

        let sec1 =
            Identity::from_pem(with_header("EC PRIVATE KEY").as_bytes()).expect("EC PRIVATE KEY");
        assert!(matches!(sec1.key, PrivateKeyDer::Sec1(_)));
        assert_eq!(sec1.key.secret_der(), leaf.key.serialize_der());

        let pkcs1 =
            Identity::from_pem(with_header("RSA PRIVATE KEY").as_bytes()).expect("RSA PRIVATE KEY");
        assert!(matches!(pkcs1.key, PrivateKeyDer::Pkcs1(_)));
        assert_eq!(pkcs1.key.secret_der(), leaf.key.serialize_der());
    }

    #[test]
    fn bytes_that_are_not_a_key_are_refused_when_the_key_is_loaded() {
        let authority = Authority::new();
        let leaf = authority.mint("client");
        // The certificate is real. The private-key section starts eight base64 characters
        // into the key, so what it holds is not a key of any kind.
        let body: String = leaf
            .key
            .serialize_pem()
            .lines()
            .filter(|line| !line.starts_with("-----"))
            .collect();
        let pem = format!(
            "{}-----BEGIN PRIVATE KEY-----\n{}\n-----END PRIVATE KEY-----\n",
            leaf.certificate.pem(),
            &body[8..]
        );
        let identity = Identity::from_pem(pem.as_bytes()).expect("the PEM is well formed");
        client_config(Trust::Certificates, &[authority.der()], Some(&identity))
            .expect_err("bytes that are not a key must be refused when the key is loaded");
    }

    #[test]
    fn an_ec_key_behind_an_rsa_header_is_refused_and_behind_an_ec_header_loads() {
        let authority = Authority::new();
        let leaf = authority.mint("client");
        let with_header = |header: &str| {
            format!(
                "{}{}",
                leaf.certificate.pem(),
                leaf.key.serialize_pem().replace("PRIVATE KEY", header)
            )
            .into_bytes()
        };
        // PKCS#8 bytes behind the SEC1 header: the same EC key. It loads.
        let tolerated = Identity::from_pem(&with_header("EC PRIVATE KEY")).expect("well formed");
        client_config(Trust::Certificates, &[authority.der()], Some(&tolerated))
            .expect("an EC key behind an EC header loads");
        // PKCS#8 bytes behind the PKCS#1 header: not an RSA key.
        let refused = Identity::from_pem(&with_header("RSA PRIVATE KEY")).expect("well formed");
        client_config(Trust::Certificates, &[authority.der()], Some(&refused))
            .expect_err("an EC key behind an RSA header must be refused");
    }

    #[test]
    fn identity_pem_keeps_the_last_private_key() {
        let authority = Authority::new();
        let first = authority.mint("client");
        let second = authority.mint("client");
        let mut pem = first.identity_pem();
        pem.extend_from_slice(second.key.serialize_pem().as_bytes());
        let identity = Identity::from_pem(&pem).expect("a certificate and two keys");
        assert_eq!(identity.certificates, [first.certificate.der().clone()]);
        assert_eq!(identity.key.secret_der(), second.key.serialize_der());
    }

    #[tokio::test]
    async fn a_client_certificate_is_presented_when_the_peer_requires_it() {
        let authority = Authority::new();
        let server_leaf = authority.mint("localhost");
        let (address, served) = serve(&server_leaf, Some(&authority)).await;
        let client_leaf = authority.mint("client");
        let identity = Identity::from_pem(&client_leaf.identity_pem()).expect("identity");
        let client = client_with(
            client_config(Trust::Certificates, &[authority.der()], Some(&identity))
                .expect("configuration"),
        );
        let (status, group) = tokio::join!(get(&client, address), served);
        assert_eq!(status.expect("the client certificate is accepted"), 200);
        assert_eq!(group.expect("handshake completes"), HYBRID);
    }

    #[tokio::test]
    async fn a_client_without_the_certificate_is_refused_by_a_peer_that_requires_it() {
        let authority = Authority::new();
        let server_leaf = authority.mint("localhost");
        let (address, served) = serve(&server_leaf, Some(&authority)).await;
        let client = scoped(&[authority.der()]);
        assert_refused(&client, address, served).await;
    }

    #[test]
    fn a_client_certificate_must_match_its_private_key() {
        let authority = Authority::new();
        let first = authority.mint("client");
        let second = authority.mint("client");
        // The first client's certificate with the second client's key.
        let mut mismatched = first.certificate.pem().into_bytes();
        mismatched.extend_from_slice(second.key.serialize_pem().as_bytes());
        let identity = Identity::from_pem(&mismatched).expect("the PEM is well formed");
        let error = client_config(Trust::Certificates, &[authority.der()], Some(&identity))
            .expect_err("a certificate that does not match its key must be refused");
        assert!(error.contains("do not match"), "{error}");
    }

    /// Drive the production constructor's client to the listener and return what its
    /// ClientHello offered. The listener closes without a handshake, so the request fails;
    /// the offer is what is under test.
    async fn offered_by(
        client: reqwest::Client,
        address: std::net::SocketAddr,
        offered: impl std::future::Future<Output = Vec<String>>,
    ) -> Vec<String> {
        tokio::time::timeout(std::time::Duration::from_secs(20), async {
            tokio::join!(offered, async {
                let _ = client.get(format!("https://{address}/")).send().await;
            })
            .0
        })
        .await
        .expect("the client must send a ClientHello")
    }

    #[tokio::test]
    async fn the_default_provider_client_offers_the_hybrid_group_first() {
        // The production constructor, not a client built for the test.
        let client = crate::client_with_connect_timeout(None);
        let (address, offered) = crate::client_hello::offered_key_shares().await;
        let offered = offered_by(client, address, offered).await;
        crate::client_hello::assert_hybrid_first(&offered);
    }

    #[tokio::test]
    async fn the_scoped_ca_client_offers_the_hybrid_group_first() {
        // The production constructor the bindings use for a `ca_file`, not a client built
        // for the test.
        let authority = Authority::new();
        let path = std::env::temp_dir().join(format!(
            "sandhi-tls-{}-{}.pem",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock")
                .as_nanos()
        ));
        std::fs::write(&path, authority.certificate.pem()).expect("write the authority");
        let loaded = crate::ValidatedCaFile::load(&path);
        std::fs::remove_file(&path).ok();
        let client =
            crate::client_with_validated_ca_file(None, &loaded.expect("the authority loads"))
                .expect("the client builds");
        let (address, offered) = crate::client_hello::offered_key_shares().await;
        let offered = offered_by(client, address, offered).await;
        crate::client_hello::assert_hybrid_first(&offered);
    }

    #[test]
    fn the_client_advertises_http1_alpn_as_reqwest_did() {
        let config = client_config(Trust::Certificates, &[], None).expect("configuration");
        assert_eq!(config.alpn_protocols, [b"http/1.1".to_vec()]);
    }
}
