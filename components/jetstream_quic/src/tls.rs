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
//! | [`CryptoProfile::HybridPreferred`]   | X25519MLKEM768, SecP256r1MLKEM768, ML-KEM-1024, then X25519, P-384 | AES-256-GCM, AES-128-GCM, ChaCha20 | all aws-lc-rs algorithms     |
//! | [`CryptoProfile::PostQuantumOnly`]   | X25519MLKEM768, SecP256r1MLKEM768, ML-KEM-1024       | AES-256-GCM, AES-128-GCM, ChaCha20 | all aws-lc-rs algorithms     |
//! | [`CryptoProfile::Cnsa2`]             | ML-KEM-1024                                          | AES-256-GCM-SHA384               | ML-DSA-87, ECDSA P-384/SHA-384 |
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
//! and are not negotiated, so the suite is always used for Initial packets,
//! even under [`CryptoProfile::Cnsa2`], where it is never offered for
//! traffic protection.

use std::sync::Arc;

use quinn::crypto::rustls::{
    NoInitialCipherSuite, QuicClientConfig, QuicServerConfig,
};
use rustls::{
    client::WantsClientCert,
    crypto::{
        aws_lc_rs::{self, cipher_suite, kx_group},
        CryptoProvider, SupportedKxGroup, WebPkiSupportedAlgorithms,
    },
    quic::Suite,
    server::{ClientCertVerifierBuilder, WantsServerCert},
    version::TLS13,
    ClientConfig, ConfigBuilder, NamedGroup, RootCertStore, ServerConfig,
    SignatureScheme, SupportedCipherSuite, WantsVerifier,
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
    /// CNSA 2.0: ML-KEM-1024 key establishment, AES-256-GCM with SHA-384,
    /// and ML-DSA-87 or ECDSA P-384 signatures.
    Cnsa2,
}

static HYBRID_PREFERRED_KX: &[&dyn SupportedKxGroup] = &[
    kx_group::X25519MLKEM768,
    kx_group::SECP256R1MLKEM768,
    kx_group::MLKEM1024,
    kx_group::X25519,
    kx_group::SECP384R1,
];

static POST_QUANTUM_ONLY_KX: &[&dyn SupportedKxGroup] = &[
    kx_group::X25519MLKEM768,
    kx_group::SECP256R1MLKEM768,
    kx_group::MLKEM1024,
];

static CNSA2_KX: &[&dyn SupportedKxGroup] = &[kx_group::MLKEM1024];

static TLS13_SUITES: &[SupportedCipherSuite] = &[
    cipher_suite::TLS13_AES_256_GCM_SHA384,
    cipher_suite::TLS13_AES_128_GCM_SHA256,
    cipher_suite::TLS13_CHACHA20_POLY1305_SHA256,
];

static CNSA2_SUITES: &[SupportedCipherSuite] =
    &[cipher_suite::TLS13_AES_256_GCM_SHA384];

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
    pub fn provider(self) -> CryptoProvider {
        let base = aws_lc_rs::default_provider();
        CryptoProvider {
            cipher_suites: self.cipher_suites().to_vec(),
            kx_groups: self.kx_groups().to_vec(),
            signature_verification_algorithms: match self {
                CryptoProfile::Cnsa2 => CNSA2_SIGNATURE_ALGORITHMS,
                _ => base.signature_verification_algorithms,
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
    pub fn client_config_with_roots(
        self,
        roots: impl Into<Arc<RootCertStore>>,
    ) -> ConfigBuilder<ClientConfig, WantsClientCert> {
        self.client_config_builder().with_root_certificates(roots)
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

/// Whether `group` uses ML-KEM, alone or in a PQ/T hybrid.
pub fn is_post_quantum(group: NamedGroup) -> bool {
    matches!(
        group,
        NamedGroup::X25519MLKEM768
            | NamedGroup::secp256r1MLKEM768
            | NamedGroup::MLKEM512
            | NamedGroup::MLKEM768
            | NamedGroup::MLKEM1024
    )
}

/// The suite QUIC uses for Initial packet protection (RFC 9001 §5.2).
fn initial_suite() -> Suite {
    cipher_suite::TLS13_AES_128_GCM_SHA256
        .tls13()
        .and_then(|suite| suite.quic_suite())
        .expect("aws-lc-rs supports TLS_AES_128_GCM_SHA256 for QUIC")
}

/// Wrap a rustls server config for QUIC.
///
/// Unlike `QuicServerConfig::try_from`, this does not require the config to
/// offer `TLS_AES_128_GCM_SHA256`, so it accepts [`CryptoProfile::Cnsa2`]
/// configs.
pub fn quic_server_config(
    config: ServerConfig,
) -> Result<QuicServerConfig, NoInitialCipherSuite> {
    QuicServerConfig::with_initial(Arc::new(config), initial_suite())
}

/// Wrap a rustls client config for QUIC.
///
/// Unlike `QuicClientConfig::try_from`, this does not require the config to
/// offer `TLS_AES_128_GCM_SHA256`, so it accepts [`CryptoProfile::Cnsa2`]
/// configs.
pub fn quic_client_config(
    config: ClientConfig,
) -> Result<QuicClientConfig, NoInitialCipherSuite> {
    QuicClientConfig::with_initial(Arc::new(config), initial_suite())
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
    fn cnsa2_rejects_p256_chain() {
        let pki = pki(&rcgen::PKCS_ECDSA_P256_SHA256);
        assert!(handshake(CryptoProfile::Cnsa2, CryptoProfile::Cnsa2, &pki)
            .is_err());
    }

    #[test]
    fn cnsa2_server_and_default_client_agree_on_ml_kem_1024() {
        // The default client sends an X25519MLKEM768 key share but also lists
        // ML-KEM-1024, so a CNSA 2.0 server gets it through a
        // HelloRetryRequest.
        let pki = pki(&rcgen::PKCS_ML_DSA_87);
        let (group, _) =
            handshake(CryptoProfile::Cnsa2, CryptoProfile::default(), &pki)
                .unwrap();
        assert_eq!(group, NamedGroup::MLKEM1024);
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
    fn quic_wrappers_accept_cnsa2() {
        let pki = pki(&rcgen::PKCS_ML_DSA_87);
        let server = CryptoProfile::Cnsa2
            .server_config_no_client_auth()
            .with_single_cert(vec![pki.leaf.clone()], pki.key.clone_key())
            .unwrap();
        assert!(QuicServerConfig::try_from(server.clone()).is_err());
        quic_server_config(server).unwrap();

        let client = CryptoProfile::Cnsa2
            .client_config_with_roots(pki.roots.clone())
            .with_no_client_auth();
        quic_client_config(client).unwrap();
    }
}
