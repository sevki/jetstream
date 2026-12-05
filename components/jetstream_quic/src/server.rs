use std::net::SocketAddr;
use std::sync::Arc;

use h3_quinn::quinn::{self};

use quinn::crypto::rustls::QuicServerConfig;

use rustls::pki_types::{CertificateDer, PrivateKeyDer};

use rustls::server::danger::ClientCertVerifier;

use tracing::trace_span;

use crate::{router::Router, tls::CryptoProfile};

pub struct Server {
    pub(crate) endpoint: quinn::Endpoint,
    pub(crate) router: Router,
}

impl Server {
    /// Create a new server without client authentication
    ///
    /// Uses [`CryptoProfile::HybridPreferred`]: post-quantum hybrid key
    /// exchange with a classical fallback.
    ///
    /// # Arguments
    /// * `cert` - Server certificate
    /// * `key` - Server private key
    /// * `addr` - Socket address to bind to
    /// * `router` - Router for handling connections
    pub fn new_with_addr(
        certs: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
        addr: SocketAddr,
        router: Router,
    ) -> Self {
        let tls_config = CryptoProfile::default()
            .server_config_no_client_auth()
            .with_single_cert(certs, key)
            .unwrap();
        Self::new_with_tls_config(tls_config, addr, router)
    }

    /// Create a new server with mTLS (client certificate authentication)
    ///
    /// Uses [`CryptoProfile::HybridPreferred`]. Build `client_verifier` with
    /// [`CryptoProfile::client_cert_verifier`] so client certificates are
    /// checked with the same algorithms.
    ///
    /// # Arguments
    /// * `cert` - Server certificate
    /// * `key` - Server private key
    /// * `client_verifier` - Client certificate verifier (e.g. `WebPkiClientVerifier` or a custom implementation)
    /// * `addr` - Socket address to bind to
    /// * `router` - Router for handling connections
    pub fn new_with_mtls(
        certs: Vec<CertificateDer<'static>>,
        key: PrivateKeyDer<'static>,
        client_verifier: Arc<dyn ClientCertVerifier>,
        addr: SocketAddr,
        router: Router,
    ) -> Self {
        let tls_config = CryptoProfile::default()
            .server_config_builder()
            .with_client_cert_verifier(client_verifier)
            .with_single_cert(certs, key)
            .unwrap();
        Self::new_with_tls_config(tls_config, addr, router)
    }

    /// Create a new server from a rustls config you built yourself.
    ///
    /// Use this to pick a [`CryptoProfile`] other than the default, e.g.
    /// [`CryptoProfile::Cnsa2`]. The ALPN protocols are set from `router`,
    /// 0-RTT is enabled, and [`crate::tls::harden_server_config`] is applied
    /// (server cipher order; AES-256-GCM enforced for `Cnsa2`), overriding
    /// those fields of `tls_config`.
    ///
    /// # Arguments
    /// * `tls_config` - TLS 1.3 server config, e.g. from [`CryptoProfile::server_config_builder`]
    /// * `addr` - Socket address to bind to
    /// * `router` - Router for handling connections
    pub fn new_with_tls_config(
        mut tls_config: rustls::ServerConfig,
        addr: SocketAddr,
        router: Router,
    ) -> Self {
        tls_config.max_early_data_size = u32::MAX;
        tls_config.alpn_protocols = router.alpns();
        crate::tls::harden_server_config(&mut tls_config);

        let server_config = quinn::ServerConfig::with_crypto(Arc::new(
            QuicServerConfig::try_from(tls_config)
                .expect("TLS config must support QUIC"),
        ));
        let endpoint = quinn::Endpoint::server(server_config, addr)
            .expect("Failed to create endpoint");

        Self { endpoint, router }
    }
    /// The local address the server is bound to, e.g. to learn the port
    /// after binding to port 0.
    pub fn local_addr(&self) -> std::io::Result<SocketAddr> {
        self.endpoint.local_addr()
    }

    pub async fn run(&self) {
        // handle incoming connections and requests

        while let Some(new_conn) = self.endpoint.accept().await {
            trace_span!("New connection being attempted");
            let router = self.router.clone();
            tokio::spawn(async move { router.handle_incoming(new_conn).await });
        }

        // shut down gracefully
        // wait for connections to be closed before exiting
        self.endpoint.wait_idle().await;
    }
}
