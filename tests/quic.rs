#![cfg(feature = "quic")]
use jetstream_quic::tls::CryptoProfile;
use std::{net::SocketAddr, path::Path, sync::Arc};

use echo_protocol::EchoChannel;
use jetstream::prelude::*;
use jetstream_macros::service;
use jetstream_quic::{
    Client, QuicRouter, QuicRouterHandler, QuicTransport, Server,
};

use rustls::pki_types::{CertificateDer, PrivateKeyDer};

#[service]
pub trait Echo {
    async fn ping(&self) -> Result<String>;
}

#[derive(Clone)]
struct EchoImpl {}

impl Echo for EchoImpl {
    async fn ping(&self) -> Result<String> {
        eprintln!("Ping received");
        eprintln!("Pong sent");
        Ok("pong".to_string())
    }
}

pub static CA_CERT_PEM: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/certs/ca.pem");
pub static CLIENT_CERT_PEM: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/certs/client.pem");
pub static CLIENT_KEY_PEM: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/certs/client.key");
pub static SERVER_CERT_PEM: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/certs/server.pem");
pub static SERVER_KEY_PEM: &str =
    concat!(env!("CARGO_MANIFEST_DIR"), "/certs/server.key");

fn load_certs(path: &str) -> Vec<CertificateDer<'static>> {
    let data = std::fs::read(Path::new(path)).expect("Failed to read cert");
    rustls_pemfile::certs(&mut &*data)
        .filter_map(|r| r.ok())
        .collect()
}

fn load_key(path: &str) -> PrivateKeyDer<'static> {
    let data = std::fs::read(Path::new(path)).expect("Failed to read key");
    rustls_pemfile::private_key(&mut &*data)
        .expect("Failed to parse key")
        .expect("No key found")
}

async fn server(
    addr: SocketAddr,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
    let server_cert = load_certs(SERVER_CERT_PEM).pop().unwrap();
    let server_key = load_key(SERVER_KEY_PEM);
    let ca_cert = load_certs(CA_CERT_PEM).pop().unwrap();

    let mut root_store = rustls::RootCertStore::empty();
    root_store.add(ca_cert).expect("Failed to add CA cert");
    let client_verifier = CryptoProfile::default()
        .client_cert_verifier(Arc::new(root_store))
        .allow_unauthenticated()
        .build()
        .expect("Failed to build client verifier");

    let echo_service = echo_protocol::EchoService { inner: EchoImpl {} };

    let rpc_router = Arc::new(
        jetstream_rpc::Router::new()
            .with_handler(echo_protocol::PROTOCOL_NAME, echo_service),
    );
    let quic_handler = QuicRouterHandler::new(rpc_router);

    let mut quic_router = QuicRouter::new();
    quic_router.register(Arc::new(quic_handler));

    let server = Server::new_with_mtls(
        vec![server_cert],
        server_key,
        client_verifier,
        addr,
        quic_router,
    );

    eprintln!("Server listening on {}", addr);
    server.run().await;

    Ok(())
}

async fn client(
    addr: SocketAddr,
) -> std::result::Result<(), Box<dyn std::error::Error + Send + Sync>> {
    // Wait for server to start
    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;

    let ca_cert = load_certs(CA_CERT_PEM).pop().unwrap();
    let client_cert = load_certs(CLIENT_CERT_PEM).pop().unwrap();
    let client_key = load_key(CLIENT_KEY_PEM);

    let alpn = vec![b"jetstream".to_vec()];
    let bind_addr: SocketAddr = "0.0.0.0:0".parse().unwrap();
    let client = Client::new_with_mtls(
        ca_cert,
        client_cert,
        client_key,
        alpn,
        bind_addr,
    )?;

    let connection = client.connect(addr, "localhost").await?;

    let (send, recv) = connection.open_bi().await?;
    let transport: QuicTransport<EchoChannel> = (send, recv).into();
    let mut chan = EchoChannel::new(1, Box::new(transport));
    chan.negotiate_version(u32::MAX).await?;

    for _ in 0..100 {
        if let Err(e) = chan.ping().await {
            eprintln!("Ping error: {:?}", e);
            break;
        }
    }
    // Properly close the stream
    drop(chan);
    Ok(())
}

#[tokio::test]
async fn echo() {
    let addr: SocketAddr = "127.0.0.1:4435".parse().unwrap();
    tokio::select! {
      _ = server(addr) => {},
      _ = client(addr) => {},
    }
}

/// CNSA 2.0 end to end over QUIC: ML-KEM-1024 key establishment, an
/// ML-DSA-87 certificate chain on both sides, AES-256-GCM traffic keys.
#[tokio::test]
async fn echo_cnsa2_ml_dsa() {
    use rcgen::{
        BasicConstraints, CertificateParams, CertifiedIssuer, IsCa, KeyPair,
        PKCS_ML_DSA_87,
    };
    use rustls::pki_types::PrivatePkcs8KeyDer;

    let mut ca_params = CertificateParams::new(vec![]).unwrap();
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    let ca = CertifiedIssuer::self_signed(
        ca_params,
        KeyPair::generate_for(&PKCS_ML_DSA_87).unwrap(),
    )
    .unwrap();
    let issue = |name: &str| {
        let key = KeyPair::generate_for(&PKCS_ML_DSA_87).unwrap();
        let cert = CertificateParams::new(vec![name.to_string()])
            .unwrap()
            .signed_by(&key, &ca)
            .unwrap();
        (
            cert.der().clone(),
            PrivateKeyDer::from(PrivatePkcs8KeyDer::from(key.serialize_der())),
        )
    };
    let (server_cert, server_key) = issue("localhost");
    let (client_cert, client_key) = issue("client");
    let mut roots = rustls::RootCertStore::empty();
    roots.add(ca.der().clone()).unwrap();
    let roots = Arc::new(roots);

    let profile = CryptoProfile::Cnsa2;

    let verifier = profile.client_cert_verifier(roots.clone()).build().unwrap();
    let server_tls = profile
        .server_config_builder()
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![server_cert], server_key)
        .unwrap();
    let rpc_router = Arc::new(jetstream_rpc::Router::new().with_handler(
        echo_protocol::PROTOCOL_NAME,
        echo_protocol::EchoService { inner: EchoImpl {} },
    ));
    let mut quic_router = QuicRouter::new();
    quic_router.register(Arc::new(QuicRouterHandler::new(rpc_router)));
    let server = Server::new_with_tls_config(
        server_tls,
        "127.0.0.1:0".parse().unwrap(),
        quic_router,
    );
    let addr = server.local_addr().unwrap();
    tokio::spawn(async move { server.run().await });

    let mut client_tls = profile
        .client_config_with_roots(roots)
        .with_client_auth_cert(vec![client_cert], client_key)
        .unwrap();
    client_tls.alpn_protocols = vec![b"jetstream".to_vec()];
    let client =
        Client::new_with_tls_config(client_tls, "127.0.0.1:0".parse().unwrap())
            .unwrap();
    let connection = client.connect(addr, "localhost").await.unwrap();

    let (send, recv) = connection.open_bi().await.unwrap();
    let transport: QuicTransport<EchoChannel> = (send, recv).into();
    let mut chan = EchoChannel::new(1, Box::new(transport));
    chan.negotiate_version(u32::MAX).await.unwrap();
    assert_eq!(chan.ping().await.unwrap(), "pong");
}
