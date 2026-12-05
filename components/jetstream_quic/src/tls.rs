//! TLS 1.3 crypto profiles with post-quantum key establishment.
//!
//! Every jetstream QUIC endpoint negotiates TLS 1.3 (QUIC requires it). This
//! module chooses *which* algorithms that handshake may use, instead of
//! leaving the choice to whatever process-wide [`CryptoProvider`] happens to
//! be installed.
//!
//! The profiles follow the NSA advisory *Immediate Actions to Push Toward
//! Post-Quantum* (PP-26-4956): turn on PQC key establishment where it is
//! available, remove weak elliptic curves from the preferences, and offer a
//! strict CNSA 2.0 profile for deployments that must comply with it.
//!
//! | Profile                              | Key exchange                                         | Cipher suites                    | Peer signatures              |
//! |--------------------------------------|------------------------------------------------------|----------------------------------|------------------------------|
//! | [`CryptoProfile::HybridPreferred`]   | X25519MLKEM768, SecP256r1MLKEM768, SecP384r1MLKEM1024, ML-KEM-1024, then X25519, P-384 | AES-256-GCM, AES-128-GCM, ChaCha20 | all aws-lc-rs algorithms     |
//! | [`CryptoProfile::PostQuantumOnly`]   | X25519MLKEM768, SecP256r1MLKEM768, SecP384r1MLKEM1024, ML-KEM-1024 | AES-256-GCM, AES-128-GCM, ChaCha20 | all aws-lc-rs algorithms     |
//! | [`CryptoProfile::Cnsa2`]             | ML-KEM-1024, SecP384r1MLKEM1024                      | AES-256-GCM-SHA384, enforced (AES-128-GCM only for QUIC Initial packets; see below) | ML-DSA-87, ECDSA P-384/SHA-384 |
//!
//! [`CryptoProfile::HybridPreferred`] is the default and is what
//! [`Server::new_with_addr`](crate::Server::new_with_addr),
//! [`Server::new_with_mtls`](crate::Server::new_with_mtls),
//! [`Client::new`](crate::Client::new) and
//! [`Client::new_with_mtls`](crate::Client::new_with_mtls) use. To pick
//! another profile, build the rustls config with
//! [`CryptoProfile::server_config_builder`] or
//! [`CryptoProfile::client_config_builder`] and pass it to
//! [`Server::new_with_tls_config`](crate::Server::new_with_tls_config) or
//! [`Client::new_with_tls_config`](crate::Client::new_with_tls_config).
//!
//! ```no_run
//! # use std::sync::Arc;
//! # use jetstream_quic::{tls::CryptoProfile, QuicRouter, Server};
//! # fn certs() -> Vec<rustls::pki_types::CertificateDer<'static>> { unimplemented!() }
//! # fn key() -> rustls::pki_types::PrivateKeyDer<'static> { unimplemented!() }
//! # fn roots() -> Arc<rustls::RootCertStore> { unimplemented!() }
//! let profile = CryptoProfile::Cnsa2;
//! let verifier = profile.client_cert_verifier(roots()).build().unwrap();
//! let tls = profile
//!     .server_config_builder()
//!     .with_client_cert_verifier(verifier)
//!     .with_single_cert(certs(), key())
//!     .unwrap();
//! let server = Server::new_with_tls_config(
//!     tls,
//!     "[::]:4433".parse().unwrap(),
//!     QuicRouter::new(),
//! );
//! ```
//!
//! # Certificates
//!
//! Key exchange is only half of the move to PQC. The certificate chain
//! decides which signature algorithm authenticates the handshake.
//! [`CryptoProfile::Cnsa2`] only accepts ML-DSA-87 and, while PQC roots are
//! being stood up, ECDSA P-384 with SHA-384 (CNSA 1.0). ML-DSA keys load
//! through the same `PrivateKeyDer` path as ECDSA keys.
//!
//! # QUIC Initial packets
//!
//! QUIC protects Initial packets with `TLS_AES_128_GCM_SHA256` keys derived
//! from the public connection ID (RFC 9001 §5.2). Those keys are not secret
//! and are not negotiated. rustls 0.23.48 and later refuse a QUIC config that
//! does not offer the suite, so [`CryptoProfile::Cnsa2`] lists it after
//! AES-256-GCM.
//!
//! # Enforcing AES-256-GCM
//!
//! quinn does not expose the negotiated cipher suite, so `Cnsa2` enforces
//! AES-256-GCM during the handshake instead of after it; a connection that
//! would use another suite never completes:
//!
//! - **Server:** [`harden_server_config`], which
//!   [`Server::new_with_tls_config`](crate::Server::new_with_tls_config)
//!   calls, makes the server's suite order win and refuses any ClientHello
//!   that does not offer `TLS_AES_256_GCM_SHA384`.
//! - **Client:** the verifier from
//!   [`CryptoProfile::client_config_with_roots`] checks the length of the
//!   transcript hash the server signs in CertificateVerify. Only
//!   `TLS_AES_256_GCM_SHA384` hashes with SHA-384 (48 bytes), so any other
//!   length aborts the handshake.
//!
//! Refusals log a `warn` event on the `jetstream_quic::tls::cnsa2` target.

use std::sync::{
    atomic::{AtomicU64, Ordering},
    Arc,
};

use rustls::{
    client::{
        danger::{
            HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier,
        },
        WantsClientCert, WebPkiServerVerifier,
    },
    crypto::{
        aws_lc_rs::{self, cipher_suite, kx_group},
        ActiveKeyExchange, CompletedKeyExchange, CryptoProvider, KeyProvider,
        SharedSecret, SupportedKxGroup, WebPkiSupportedAlgorithms,
    },
    pki_types::{
        CertificateDer, PrivateKeyDer, ServerName, SubjectPublicKeyInfoDer,
        UnixTime,
    },
    server::{
        ClientCertVerifierBuilder, ClientHello, ResolvesServerCert,
        WantsServerCert,
    },
    sign::{Signer, SigningKey},
    version::TLS13,
    CipherSuite, ClientConfig, ConfigBuilder, DigitallySignedStruct,
    NamedGroup, ProtocolVersion, RootCertStore, ServerConfig, SignatureScheme,
    SupportedCipherSuite, WantsVerifier,
};

mod secp384r1mlkem1024;

pub use secp384r1mlkem1024::{
    SecP384r1MlKem1024, SECP384R1MLKEM1024, SECP384R1MLKEM1024_GROUP,
};

/// Which algorithms a jetstream TLS 1.3 handshake may negotiate.
///
/// See the [module documentation](self) for the algorithms in each profile.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum CryptoProfile {
    /// Post-quantum hybrid key exchange first, classical X25519 or P-384 for
    /// peers that do not support ML-KEM yet.
    ///
    /// Every handshake between two jetstream endpoints negotiates
    /// X25519MLKEM768. P-256 and the other weaker curves are not offered.
    #[default]
    HybridPreferred,
    /// Only post-quantum or PQ/T hybrid key exchange. A peer that cannot do
    /// ML-KEM fails the handshake.
    PostQuantumOnly,
    /// CNSA 2.0: ML-KEM-1024 (or the SecP384r1MLKEM1024 hybrid) key
    /// establishment, AES-256-GCM with SHA-384,
    /// and ML-DSA-87 or ECDSA P-384 signatures.
    Cnsa2,
}

static OBSERVED_X25519MLKEM768: Observed = Observed(kx_group::X25519MLKEM768);
static OBSERVED_SECP256R1MLKEM768: Observed =
    Observed(kx_group::SECP256R1MLKEM768);
static OBSERVED_SECP384R1MLKEM1024: Observed = Observed(SECP384R1MLKEM1024);
static OBSERVED_MLKEM1024: Observed = Observed(kx_group::MLKEM1024);
static OBSERVED_X25519: Observed = Observed(kx_group::X25519);
static OBSERVED_SECP384R1: Observed = Observed(kx_group::SECP384R1);

static HYBRID_PREFERRED_KX: &[&dyn SupportedKxGroup] = &[
    &OBSERVED_X25519MLKEM768,
    &OBSERVED_SECP256R1MLKEM768,
    &OBSERVED_SECP384R1MLKEM1024,
    &OBSERVED_MLKEM1024,
    &OBSERVED_X25519,
    &OBSERVED_SECP384R1,
];

static POST_QUANTUM_ONLY_KX: &[&dyn SupportedKxGroup] = &[
    &OBSERVED_X25519MLKEM768,
    &OBSERVED_SECP256R1MLKEM768,
    &OBSERVED_SECP384R1MLKEM1024,
    &OBSERVED_MLKEM1024,
];

// Pure ML-KEM-1024 first, as CNSA 2.0 prefers; SecP384r1MLKEM1024 for peers
// that require a hybrid. No classical-only group, so the hybrid's P-384
// half is never sent as a separate key share.
static CNSA2_KX: &[&dyn SupportedKxGroup] =
    &[&OBSERVED_MLKEM1024, &OBSERVED_SECP384R1MLKEM1024];

static TLS13_SUITES: &[SupportedCipherSuite] = &[
    cipher_suite::TLS13_AES_256_GCM_SHA384,
    cipher_suite::TLS13_AES_128_GCM_SHA256,
    cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
];

// AES-128-GCM is listed only because QUIC Initial packets require it, and
// rustls (0.23.48+) refuses QUIC configs that do not offer it. See "QUIC
// Initial packets" in the module docs.
static CNSA2_SUITES: &[SupportedCipherSuite] = &[
    cipher_suite::TLS13_AES_256_GCM_SHA384,
    cipher_suite::TLS13_AES_128_GCM_SHA256,
];

static CNSA2_SIGNATURE_ALGORITHMS: WebPkiSupportedAlgorithms =
    WebPkiSupportedAlgorithms {
        all: &[
            webpki::aws_lc_rs::ML_DSA_87,
            webpki::aws_lc_rs::ECDSA_P384_SHA384,
        ],
        mapping: &[
            (SignatureScheme::ML_DSA_87, &[webpki::aws_lc_rs::ML_DSA_87]),
            (
                SignatureScheme::ECDSA_NISTP384_SHA384,
                &[webpki::aws_lc_rs::ECDSA_P384_SHA384],
            ),
        ],
    };

/// The signature schemes CNSA 2.0 allows, for signing and verifying.
static CNSA2_SCHEMES: &[SignatureScheme] = &[
    SignatureScheme::ML_DSA_87,
    SignatureScheme::ECDSA_NISTP384_SHA384,
];

/// Loads only keys that can sign with a [`CNSA2_SCHEMES`] scheme, and
/// never signs with any other, so a `Cnsa2` endpoint cannot authenticate
/// with e.g. P-256 even to a peer that would accept it.
#[derive(Debug)]
struct Cnsa2KeyProvider;

static CNSA2_KEY_PROVIDER: Cnsa2KeyProvider = Cnsa2KeyProvider;

impl KeyProvider for Cnsa2KeyProvider {
    fn load_private_key(
        &self,
        key_der: PrivateKeyDer<'static>,
    ) -> Result<Arc<dyn SigningKey>, rustls::Error> {
        let key = aws_lc_rs::default_provider()
            .key_provider
            .load_private_key(key_der)?;
        if key.choose_scheme(CNSA2_SCHEMES).is_none() {
            return Err(rustls::Error::General(
                "CNSA 2.0 allows only ML-DSA-87 or ECDSA P-384 signing keys"
                    .into(),
            ));
        }
        Ok(Arc::new(Cnsa2SigningKey(key)))
    }

    fn fips(&self) -> bool {
        aws_lc_rs::default_provider().key_provider.fips()
    }
}

#[derive(Debug)]
struct Cnsa2SigningKey(Arc<dyn SigningKey>);

impl SigningKey for Cnsa2SigningKey {
    fn choose_scheme(
        &self,
        offered: &[SignatureScheme],
    ) -> Option<Box<dyn Signer>> {
        let allowed: Vec<_> = offered
            .iter()
            .copied()
            .filter(|scheme| CNSA2_SCHEMES.contains(scheme))
            .collect();
        self.0.choose_scheme(&allowed)
    }

    fn public_key(&self) -> Option<SubjectPublicKeyInfoDer<'_>> {
        self.0.public_key()
    }

    fn algorithm(&self) -> rustls::SignatureAlgorithm {
        self.0.algorithm()
    }
}

impl CryptoProfile {
    /// The key exchange groups this profile offers, most preferred first.
    pub fn kx_groups(self) -> &'static [&'static dyn SupportedKxGroup] {
        match self {
            CryptoProfile::HybridPreferred => HYBRID_PREFERRED_KX,
            CryptoProfile::PostQuantumOnly => POST_QUANTUM_ONLY_KX,
            CryptoProfile::Cnsa2 => CNSA2_KX,
        }
    }

    /// The TLS 1.3 cipher suites this profile offers, most preferred first.
    pub fn cipher_suites(self) -> &'static [SupportedCipherSuite] {
        match self {
            CryptoProfile::HybridPreferred | CryptoProfile::PostQuantumOnly => {
                TLS13_SUITES
            }
            CryptoProfile::Cnsa2 => CNSA2_SUITES,
        }
    }

    /// A rustls [`CryptoProvider`], backed by aws-lc-rs, restricted to this
    /// profile's algorithms.
    ///
    /// For [`CryptoProfile::Cnsa2`] that covers signing as well as
    /// verifying: loading a key other than ML-DSA-87 or ECDSA P-384 (e.g.
    /// with `with_single_cert`) fails. A custom certificate resolver bypasses
    /// the key provider, so it must enforce this itself.
    pub fn provider(self) -> CryptoProvider {
        let base = aws_lc_rs::default_provider();
        CryptoProvider {
            cipher_suites: self.cipher_suites().to_vec(),
            kx_groups: self.kx_groups().to_vec(),
            signature_verification_algorithms: match self {
                CryptoProfile::Cnsa2 => CNSA2_SIGNATURE_ALGORITHMS,
                _ => base.signature_verification_algorithms,
            },
            key_provider: match self {
                CryptoProfile::Cnsa2 => &CNSA2_KEY_PROVIDER,
                _ => base.key_provider,
            },
            ..base
        }
    }

    /// Start a TLS 1.3-only [`ServerConfig`] using this profile.
    pub fn server_config_builder(
        self,
    ) -> ConfigBuilder<ServerConfig, WantsVerifier> {
        ServerConfig::builder_with_provider(Arc::new(self.provider()))
            .with_protocol_versions(&[&TLS13])
            .expect("every profile has TLS 1.3 cipher suites")
    }

    /// Start a TLS 1.3-only [`ClientConfig`] using this profile.
    pub fn client_config_builder(
        self,
    ) -> ConfigBuilder<ClientConfig, WantsVerifier> {
        ClientConfig::builder_with_provider(Arc::new(self.provider()))
            .with_protocol_versions(&[&TLS13])
            .expect("every profile has TLS 1.3 cipher suites")
    }

    /// A server config that sends no client certificate request.
    pub fn server_config_no_client_auth(
        self,
    ) -> ConfigBuilder<ServerConfig, WantsServerCert> {
        self.server_config_builder().with_no_client_auth()
    }

    /// A client config that trusts `roots` to authenticate the server.
    ///
    /// For [`CryptoProfile::Cnsa2`] the server verifier also aborts the
    /// handshake unless `TLS_AES_256_GCM_SHA384` was negotiated (see
    /// "Enforcing AES-256-GCM" in the module docs). A config built from
    /// [`client_config_builder`](Self::client_config_builder) with your own
    /// verifier does not get this check.
    pub fn client_config_with_roots(
        self,
        roots: impl Into<Arc<RootCertStore>>,
    ) -> ConfigBuilder<ClientConfig, WantsClientCert> {
        match self {
            CryptoProfile::Cnsa2 => {
                let inner = WebPkiServerVerifier::builder_with_provider(
                    roots.into(),
                    Arc::new(self.provider()),
                )
                .build()
                .ok();
                self.client_config_builder()
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(
                        Cnsa2ServerVerifier { inner },
                    ))
            }
            _ => self.client_config_builder().with_root_certificates(roots),
        }
    }

    /// A client-certificate verifier that checks signatures with this
    /// profile's algorithms.
    ///
    /// Use this instead of `WebPkiClientVerifier::builder`, which uses the
    /// process-wide default provider.
    pub fn client_cert_verifier(
        self,
        roots: Arc<RootCertStore>,
    ) -> ClientCertVerifierBuilder {
        rustls::server::WebPkiClientVerifier::builder_with_provider(
            roots,
            Arc::new(self.provider()),
        )
    }
}

/// Final server-side settings for a QUIC server config.
///
/// Sets `ignore_client_order`, so the server's cipher suite order wins:
/// AES-256-GCM comes first in every profile. For a
/// [`CryptoProfile::Cnsa2`] config it also refuses any ClientHello that
/// does not offer `TLS_AES_256_GCM_SHA384`, so AES-128-GCM, which the
/// profile lists only for QUIC Initial packets, can never be negotiated.
///
/// [`Server::new_with_tls_config`](crate::Server::new_with_tls_config) calls
/// this. Call it yourself if you build a quinn server config directly.
pub fn harden_server_config(config: &mut ServerConfig) {
    config.ignore_client_order = true;
    let is_cnsa2 = std::ptr::addr_eq(
        config.crypto_provider().key_provider as *const dyn KeyProvider,
        &CNSA2_KEY_PROVIDER as *const Cnsa2KeyProvider,
    );
    if is_cnsa2 {
        config.cert_resolver = Arc::new(Cnsa2CertResolver {
            inner: config.cert_resolver.clone(),
        });
    }
}

/// Refuses ClientHellos that do not offer AES-256-GCM.
///
/// Returning no certificate makes rustls abort the handshake before a
/// cipher suite is used.
#[derive(Debug)]
struct Cnsa2CertResolver {
    inner: Arc<dyn ResolvesServerCert>,
}

impl ResolvesServerCert for Cnsa2CertResolver {
    fn resolve(
        &self,
        client_hello: ClientHello<'_>,
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        if !client_hello
            .cipher_suites()
            .contains(&CipherSuite::TLS13_AES_256_GCM_SHA384)
        {
            tracing::warn!(
                target: "jetstream_quic::tls::cnsa2",
                offered = ?client_hello.cipher_suites(),
                "refusing CNSA 2.0 handshake: client does not offer \
                 TLS_AES_256_GCM_SHA384"
            );
            return None;
        }
        self.inner.resolve(client_hello)
    }

    fn only_raw_public_keys(&self) -> bool {
        self.inner.only_raw_public_keys()
    }
}

/// The bytes before the transcript hash in a TLS 1.3 server
/// CertificateVerify message: 64 spaces, then the context string and a NUL
/// (RFC 8446 §4.4.3).
const SERVER_VERIFY_PREFIX_LEN: usize =
    64 + b"TLS 1.3, server CertificateVerify\x00".len();

/// SHA-384's output length. `TLS_AES_256_GCM_SHA384` is the only TLS 1.3
/// cipher suite that hashes the transcript with SHA-384.
const SHA384_LEN: usize = 48;

/// Verifies the server like `WebPkiServerVerifier`, and aborts the
/// handshake unless the negotiated suite is `TLS_AES_256_GCM_SHA384`.
///
/// quinn does not expose the negotiated cipher suite, but the server's
/// CertificateVerify signs the transcript hash, whose length is the suite's
/// hash length. A resumed session skips CertificateVerify, but TLS 1.3 only
/// resumes with a suite of the same hash, so it is still AES-256-GCM.
#[derive(Debug)]
struct Cnsa2ServerVerifier {
    /// `None` if the root store was empty: every certificate is rejected.
    inner: Option<Arc<WebPkiServerVerifier>>,
}

impl ServerCertVerifier for Cnsa2ServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        match &self.inner {
            Some(inner) => inner.verify_server_cert(
                end_entity,
                intermediates,
                server_name,
                ocsp_response,
                now,
            ),
            None => Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            )),
        }
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::General("CNSA 2.0 requires TLS 1.3".into()))
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let hash_len = message.len().checked_sub(SERVER_VERIFY_PREFIX_LEN);
        if hash_len != Some(SHA384_LEN) {
            tracing::warn!(
                target: "jetstream_quic::tls::cnsa2",
                ?hash_len,
                "aborting CNSA 2.0 handshake: server did not negotiate \
                 TLS_AES_256_GCM_SHA384"
            );
            return Err(rustls::Error::General(
                "CNSA 2.0 requires TLS_AES_256_GCM_SHA384; the server \
                 negotiated another cipher suite"
                    .into(),
            ));
        }
        match &self.inner {
            Some(inner) => inner.verify_tls13_signature(message, cert, dss),
            None => Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            )),
        }
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        CNSA2_SCHEMES.to_vec()
    }
}

/// Whether `group` uses ML-KEM, alone or in a PQ/T hybrid.
pub fn is_post_quantum(group: NamedGroup) -> bool {
    matches!(
        group,
        NamedGroup::X25519MLKEM768
            | NamedGroup::secp256r1MLKEM768
            | NamedGroup::MLKEM512
            | NamedGroup::MLKEM768
            | NamedGroup::MLKEM1024
    ) || group == SECP384R1MLKEM1024_GROUP
}

/// How many TLS key exchanges completed in this process, by kind.
///
/// Counts every handshake made with a [`CryptoProfile`] config, on either
/// side. Use it to find peers that still connect without ML-KEM (advisory
/// action 6: detect residual weak cryptography in live traffic).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct KxStats {
    /// Key exchanges that used ML-KEM, alone or in a hybrid.
    pub post_quantum: u64,
    /// Key exchanges that used only a classical group (X25519, P-384).
    pub classical: u64,
}

static POST_QUANTUM_KX: AtomicU64 = AtomicU64::new(0);
static CLASSICAL_KX: AtomicU64 = AtomicU64::new(0);

/// Key exchange counts since the process started. See [`KxStats`].
pub fn kx_stats() -> KxStats {
    KxStats {
        post_quantum: POST_QUANTUM_KX.load(Ordering::Relaxed),
        classical: CLASSICAL_KX.load(Ordering::Relaxed),
    }
}

/// Record a completed key exchange.
///
/// Post-quantum groups are logged at `debug`; classical ones at `warn`, on
/// the `jetstream_quic::tls::classical_kx` target, so they can be routed or
/// filtered on their own.
fn record_kx(group: NamedGroup) {
    if is_post_quantum(group) {
        POST_QUANTUM_KX.fetch_add(1, Ordering::Relaxed);
        tracing::debug!(?group, "post-quantum TLS key exchange");
    } else {
        CLASSICAL_KX.fetch_add(1, Ordering::Relaxed);
        tracing::warn!(
            target: "jetstream_quic::tls::classical_kx",
            ?group,
            "TLS key exchange without ML-KEM: peer is not post-quantum"
        );
    }
}

/// A key exchange group that reports the group used once the exchange
/// completes. quinn does not expose the negotiated group, so this is where
/// it becomes visible.
#[derive(Debug)]
struct Observed(&'static dyn SupportedKxGroup);

impl SupportedKxGroup for Observed {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, rustls::Error> {
        Ok(Box::new(ObservedActive(self.0.start()?)))
    }

    // The TLS 1.3 server path: called only for the group it selected.
    fn start_and_complete(
        &self,
        peer_pub_key: &[u8],
    ) -> Result<CompletedKeyExchange, rustls::Error> {
        let completed = self.0.start_and_complete(peer_pub_key)?;
        record_kx(self.0.name());
        Ok(completed)
    }

    fn name(&self) -> NamedGroup {
        self.0.name()
    }

    fn fips(&self) -> bool {
        self.0.fips()
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        self.0.usable_for_version(version)
    }
}

/// The client path: a client may start several key shares but completes
/// only the one the server picked.
struct ObservedActive(Box<dyn ActiveKeyExchange>);

impl ActiveKeyExchange for ObservedActive {
    fn complete(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, rustls::Error> {
        let group = self.0.group();
        let secret = self.0.complete(peer_pub_key)?;
        record_kx(group);
        Ok(secret)
    }

    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        self.0.hybrid_component()
    }

    // The server picked the classical half of a hybrid key share.
    fn complete_hybrid_component(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, rustls::Error> {
        let group = self.0.hybrid_component().map(|(group, _)| group);
        let secret = self.0.complete_hybrid_component(peer_pub_key)?;
        if let Some(group) = group {
            record_kx(group);
        }
        Ok(secret)
    }

    fn pub_key(&self) -> &[u8] {
        self.0.pub_key()
    }

    fn group(&self) -> NamedGroup {
        self.0.group()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{
        CertificateParams, CertifiedIssuer, IsCa, KeyPair, SignatureAlgorithm,
    };
    use rustls::{
        pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer},
        ClientConnection, ServerConnection,
    };

    struct Pki {
        roots: Arc<RootCertStore>,
        leaf: CertificateDer<'static>,
        key: PrivateKeyDer<'static>,
    }

    fn pki(alg: &'static SignatureAlgorithm) -> Pki {
        let mut ca_params = CertificateParams::new(vec![]).unwrap();
        ca_params.is_ca = IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let ca = CertifiedIssuer::self_signed(
            ca_params,
            KeyPair::generate_for(alg).unwrap(),
        )
        .unwrap();

        let leaf_key = KeyPair::generate_for(alg).unwrap();
        let leaf = CertificateParams::new(vec!["localhost".into()])
            .unwrap()
            .signed_by(&leaf_key, &ca)
            .unwrap();

        let mut roots = RootCertStore::empty();
        roots.add(ca.der().clone()).unwrap();
        Pki {
            roots: Arc::new(roots),
            leaf: leaf.der().clone(),
            key: PrivatePkcs8KeyDer::from(leaf_key.serialize_der()).into(),
        }
    }

    fn connect(
        server_config: ServerConfig,
        client_config: ClientConfig,
    ) -> Result<ClientConnection, rustls::Error> {
        let mut server = ServerConnection::new(Arc::new(server_config))?;
        let mut client = ClientConnection::new(
            Arc::new(client_config),
            "localhost".try_into().unwrap(),
        )?;
        let mut buf = Vec::new();
        while client.is_handshaking() || server.is_handshaking() {
            buf.clear();
            client.write_tls(&mut buf).unwrap();
            let mut rd = &buf[..];
            while !rd.is_empty() {
                server.read_tls(&mut rd).unwrap();
                server.process_new_packets()?;
            }

            buf.clear();
            server.write_tls(&mut buf).unwrap();
            let mut rd = &buf[..];
            while !rd.is_empty() {
                client.read_tls(&mut rd).unwrap();
                client.process_new_packets()?;
            }
        }
        Ok(client)
    }

    fn classical_provider(
        kx_groups: Vec<&'static dyn SupportedKxGroup>,
    ) -> Arc<CryptoProvider> {
        Arc::new(CryptoProvider {
            kx_groups,
            ..aws_lc_rs::default_provider()
        })
    }

    /// Run an in-memory handshake; return the negotiated group and suite.
    fn handshake(
        server: CryptoProfile,
        client: CryptoProfile,
        pki: &Pki,
    ) -> Result<(NamedGroup, rustls::CipherSuite), rustls::Error> {
        let server_config = server
            .server_config_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())?;
        let client_config = client
            .client_config_with_roots(pki.roots.clone())
            .with_no_client_auth();
        let client = connect(server_config, client_config)?;
        let group = client.negotiated_key_exchange_group().unwrap().name();
        let suite = client.negotiated_cipher_suite().unwrap().suite();
        Ok((group, suite))
    }

    #[test]
    fn default_profile_negotiates_hybrid() {
        let pki = pki(&rcgen::PKCS_ECDSA_P384_SHA384);
        let (group, suite) =
            handshake(CryptoProfile::default(), CryptoProfile::default(), &pki)
                .unwrap();
        assert_eq!(group, NamedGroup::X25519MLKEM768);
        assert!(is_post_quantum(group));
        assert_eq!(suite, rustls::CipherSuite::TLS13_AES_256_GCM_SHA384);
    }

    #[test]
    fn hybrid_preferred_falls_back_to_classical() {
        let pki = pki(&rcgen::PKCS_ECDSA_P384_SHA384);
        let classical_server =
            ServerConfig::builder_with_provider(classical_provider(vec![
                kx_group::SECP384R1,
            ]))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        let client_config = CryptoProfile::HybridPreferred
            .client_config_with_roots(pki.roots.clone())
            .with_no_client_auth();
        let client = connect(classical_server, client_config).unwrap();
        assert_eq!(
            client.negotiated_key_exchange_group().unwrap().name(),
            NamedGroup::secp384r1
        );
    }

    #[test]
    fn classical_fallback_is_counted() {
        let pki = pki(&rcgen::PKCS_ECDSA_P384_SHA384);
        let before = kx_stats();

        // Both sides use profile configs: one PQ exchange on each side.
        handshake(CryptoProfile::default(), CryptoProfile::default(), &pki)
            .unwrap();
        let after_pq = kx_stats();
        assert!(after_pq.post_quantum >= before.post_quantum + 2);

        // A classical-only server: the default client records a classical
        // exchange, via the X25519 half of its hybrid key share.
        let classical_server =
            ServerConfig::builder_with_provider(classical_provider(vec![
                kx_group::X25519,
            ]))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        let client_config = CryptoProfile::default()
            .client_config_with_roots(pki.roots.clone())
            .with_no_client_auth();
        let client = connect(classical_server, client_config).unwrap();
        assert_eq!(
            client.negotiated_key_exchange_group().unwrap().name(),
            NamedGroup::X25519
        );
        assert!(kx_stats().classical > after_pq.classical);
    }

    #[test]
    fn hybrid_preferred_does_not_offer_weak_curves() {
        let groups: Vec<_> = CryptoProfile::HybridPreferred
            .kx_groups()
            .iter()
            .map(|g| g.name())
            .collect();
        assert!(!groups.contains(&NamedGroup::secp256r1));
        assert!(!groups.contains(&NamedGroup::secp521r1));
        assert!(!groups.contains(&NamedGroup::FFDHE2048));
    }

    #[test]
    fn post_quantum_only_offers_only_ml_kem() {
        for profile in [CryptoProfile::PostQuantumOnly, CryptoProfile::Cnsa2] {
            assert!(profile
                .kx_groups()
                .iter()
                .all(|g| is_post_quantum(g.name())));
        }
    }

    #[test]
    fn cnsa2_with_ml_dsa_87() {
        let pki = pki(&rcgen::PKCS_ML_DSA_87);
        let (group, suite) =
            handshake(CryptoProfile::Cnsa2, CryptoProfile::Cnsa2, &pki)
                .unwrap();
        assert_eq!(group, NamedGroup::MLKEM1024);
        assert_eq!(suite, rustls::CipherSuite::TLS13_AES_256_GCM_SHA384);
    }

    #[test]
    fn cnsa2_with_p384_transitional_chain() {
        let pki = pki(&rcgen::PKCS_ECDSA_P384_SHA384);
        let (group, _) =
            handshake(CryptoProfile::Cnsa2, CryptoProfile::Cnsa2, &pki)
                .unwrap();
        assert_eq!(group, NamedGroup::MLKEM1024);
    }

    #[test]
    fn cnsa2_refuses_to_sign_with_p256() {
        let pki = pki(&rcgen::PKCS_ECDSA_P256_SHA256);
        // Server: a P-256 certificate cannot be loaded, so a Cnsa2 server
        // can never authenticate with P-256, even to a HybridPreferred
        // client that would accept it.
        assert!(CryptoProfile::Cnsa2
            .server_config_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .is_err());
        // Client certificates are held to the same rule.
        assert!(CryptoProfile::Cnsa2
            .client_config_with_roots(pki.roots.clone())
            .with_client_auth_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .is_err());
        // The other profiles still accept P-256 keys.
        let (_, _) = handshake(
            CryptoProfile::HybridPreferred,
            CryptoProfile::HybridPreferred,
            &pki,
        )
        .unwrap();
    }

    #[test]
    fn cnsa2_key_never_signs_outside_policy() {
        let pki = pki(&rcgen::PKCS_ECDSA_P384_SHA384);
        let key = CryptoProfile::Cnsa2
            .provider()
            .key_provider
            .load_private_key(pki.key.clone_key())
            .unwrap();
        assert!(key
            .choose_scheme(&[SignatureScheme::ECDSA_NISTP384_SHA384])
            .is_some());
        // P-384 with SHA-512 is a valid scheme for this key, but not CNSA.
        assert!(key
            .choose_scheme(&[SignatureScheme::ECDSA_NISTP521_SHA512])
            .is_none());
    }

    #[test]
    fn cnsa2_rejects_p256_chain() {
        let pki = pki(&rcgen::PKCS_ECDSA_P256_SHA256);
        assert!(handshake(CryptoProfile::Cnsa2, CryptoProfile::Cnsa2, &pki)
            .is_err());
    }

    #[test]
    fn cnsa2_server_and_default_client_agree_on_a_cnsa2_group() {
        // The default client sends an X25519MLKEM768 key share but also lists
        // SecP384r1MLKEM1024 (ahead of ML-KEM-1024), so a CNSA 2.0 server
        // gets it through a HelloRetryRequest.
        let pki = pki(&rcgen::PKCS_ML_DSA_87);
        let (group, _) =
            handshake(CryptoProfile::Cnsa2, CryptoProfile::default(), &pki)
                .unwrap();
        assert_eq!(group, SECP384R1MLKEM1024_GROUP);
    }

    #[test]
    fn cnsa2_negotiates_secp384r1mlkem1024_with_hybrid_only_peer() {
        let pki = pki(&rcgen::PKCS_ML_DSA_87);
        let client =
            ClientConfig::builder_with_provider(Arc::new(CryptoProvider {
                kx_groups: vec![SECP384R1MLKEM1024],
                ..CryptoProfile::Cnsa2.provider()
            }))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_root_certificates(pki.roots.clone())
            .with_no_client_auth();
        let server = CryptoProfile::Cnsa2
            .server_config_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        let before = kx_stats();
        let client = connect(server, client).unwrap();
        assert_eq!(
            client.negotiated_key_exchange_group().unwrap().name(),
            SECP384R1MLKEM1024_GROUP
        );
        // Counted as post-quantum (the server side goes through Observed).
        assert!(kx_stats().post_quantum > before.post_quantum);
    }

    #[test]
    fn secp384r1mlkem1024_p384_half_saves_a_round_trip() {
        // A client offering SecP384r1MLKEM1024 and plain P-384 sends the
        // P-384 half as a second key share, so a P-384-only server can
        // answer without a HelloRetryRequest.
        let pki = pki(&rcgen::PKCS_ECDSA_P384_SHA384);
        let client =
            ClientConfig::builder_with_provider(classical_provider(vec![
                SECP384R1MLKEM1024,
                kx_group::SECP384R1,
            ]))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_root_certificates(pki.roots.clone())
            .with_no_client_auth();
        let server =
            ServerConfig::builder_with_provider(classical_provider(vec![
                kx_group::SECP384R1,
            ]))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        let client = connect(server, client).unwrap();
        assert_eq!(
            client.negotiated_key_exchange_group().unwrap().name(),
            NamedGroup::secp384r1
        );
        assert_eq!(client.handshake_kind(), Some(rustls::HandshakeKind::Full));
    }

    #[test]
    fn post_quantum_only_server_rejects_classical_client() {
        let pki = pki(&rcgen::PKCS_ECDSA_P384_SHA384);
        let server_config = CryptoProfile::PostQuantumOnly
            .server_config_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        let classical_client =
            ClientConfig::builder_with_provider(classical_provider(vec![
                kx_group::X25519,
                kx_group::SECP384R1,
            ]))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_root_certificates(pki.roots.clone())
            .with_no_client_auth();
        assert!(connect(server_config, classical_client).is_err());
    }

    #[test]
    fn cnsa2_configs_work_with_quinn() {
        let pki = pki(&rcgen::PKCS_ML_DSA_87);
        let server = CryptoProfile::Cnsa2
            .server_config_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        quinn::crypto::rustls::QuicServerConfig::try_from(server).unwrap();

        let client = CryptoProfile::Cnsa2
            .client_config_with_roots(pki.roots.clone())
            .with_no_client_auth();
        quinn::crypto::rustls::QuicClientConfig::try_from(client).unwrap();
    }

    #[test]
    fn cnsa2_server_order_picks_aes_256_over_client_preference() {
        let pki = pki(&rcgen::PKCS_ML_DSA_87);
        let mut server_config = CryptoProfile::Cnsa2
            .server_config_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        harden_server_config(&mut server_config);
        // A client that prefers AES-128-GCM, as browsers do.
        let client_config =
            ClientConfig::builder_with_provider(Arc::new(CryptoProvider {
                cipher_suites: vec![
                    cipher_suite::TLS13_AES_128_GCM_SHA256,
                    cipher_suite::TLS13_AES_256_GCM_SHA384,
                ],
                ..CryptoProfile::Cnsa2.provider()
            }))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_root_certificates(pki.roots.clone())
            .with_no_client_auth();
        let client = connect(server_config, client_config).unwrap();
        assert_eq!(
            client.negotiated_cipher_suite().unwrap().suite(),
            rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
        );
    }

    /// A client with the Cnsa2 provider that offers only `suites`.
    fn cnsa2_client_offering(
        suites: Vec<SupportedCipherSuite>,
        pki: &Pki,
    ) -> ClientConfig {
        ClientConfig::builder_with_provider(Arc::new(CryptoProvider {
            cipher_suites: suites,
            ..CryptoProfile::Cnsa2.provider()
        }))
        .with_protocol_versions(&[&TLS13])
        .unwrap()
        .with_root_certificates(pki.roots.clone())
        .with_no_client_auth()
    }

    fn hardened_cnsa2_server(pki: &Pki) -> ServerConfig {
        let mut config = CryptoProfile::Cnsa2
            .server_config_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        harden_server_config(&mut config);
        config
    }

    #[test]
    fn hardened_cnsa2_server_refuses_client_without_aes_256() {
        let pki = pki(&rcgen::PKCS_ML_DSA_87);
        let client = cnsa2_client_offering(
            vec![cipher_suite::TLS13_AES_128_GCM_SHA256],
            &pki,
        );
        assert!(connect(hardened_cnsa2_server(&pki), client).is_err());
    }

    #[test]
    fn hardened_cnsa2_server_accepts_cnsa2_client() {
        let pki = pki(&rcgen::PKCS_ML_DSA_87);
        let client = CryptoProfile::Cnsa2
            .client_config_with_roots(pki.roots.clone())
            .with_no_client_auth();
        let client = connect(hardened_cnsa2_server(&pki), client).unwrap();
        assert_eq!(
            client.negotiated_cipher_suite().unwrap().suite(),
            CipherSuite::TLS13_AES_256_GCM_SHA384
        );
    }

    #[test]
    fn harden_leaves_other_profiles_resolvers_alone() {
        let pki = pki(&rcgen::PKCS_ECDSA_P384_SHA384);
        let mut server = CryptoProfile::HybridPreferred
            .server_config_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        harden_server_config(&mut server);
        assert!(server.ignore_client_order);
        // A client offering only AES-128-GCM still connects.
        let client =
            ClientConfig::builder_with_provider(Arc::new(CryptoProvider {
                cipher_suites: vec![cipher_suite::TLS13_AES_128_GCM_SHA256],
                ..CryptoProfile::HybridPreferred.provider()
            }))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_root_certificates(pki.roots.clone())
            .with_no_client_auth();
        connect(server, client).unwrap();
    }

    #[test]
    fn cnsa2_client_aborts_when_server_picks_aes_128() {
        let pki = pki(&rcgen::PKCS_ML_DSA_87);
        // A non-compliant server that only does AES-128-GCM.
        let server =
            ServerConfig::builder_with_provider(Arc::new(CryptoProvider {
                cipher_suites: vec![cipher_suite::TLS13_AES_128_GCM_SHA256],
                kx_groups: vec![kx_group::MLKEM1024],
                ..aws_lc_rs::default_provider()
            }))
            .with_protocol_versions(&[&TLS13])
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        let client = CryptoProfile::Cnsa2
            .client_config_with_roots(pki.roots.clone())
            .with_no_client_auth();
        let err = connect(server, client).expect_err("handshake must fail");
        assert!(err.to_string().contains("TLS_AES_256_GCM_SHA384"), "{err}");
    }

    #[test]
    fn cnsa2_client_with_empty_roots_rejects_everything() {
        let pki = pki(&rcgen::PKCS_ML_DSA_87);
        let client = CryptoProfile::Cnsa2
            .client_config_with_roots(RootCertStore::empty())
            .with_no_client_auth();
        let server = CryptoProfile::Cnsa2
            .server_config_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        assert!(connect(server, client).is_err());
    }
}
