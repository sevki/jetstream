//! Interop with OpenSSL 3.5+, an independent TLS 1.3 implementation.
//!
//! These check the post-quantum groups jetstream implements or configures,
//! above all `SecP384r1MLKEM1024`, which is composed in this crate rather
//! than taken from rustls. They run plain TLS 1.3 over TCP: the key
//! exchange and certificate handling are the same as over QUIC, and
//! `openssl s_server`/`s_client` speak TCP.
//!
//! Ignored by default because they need an `openssl` that knows
//! ML-KEM (3.5 or newer). Run them with:
//!
//! ```sh
//! JETSTREAM_OPENSSL=/path/to/openssl \
//!     cargo test -p jetstream_quic --test openssl_interop -- --ignored
//! ```
//!
//! CI runs them with OpenSSL from a Debian trixie container (see
//! `.github/workflows/rust.yml`).

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    path::PathBuf,
    process::{Child, Command, Stdio},
    sync::{mpsc, Arc},
    thread,
    time::Duration,
};

use jetstream_quic::tls::{
    harden_server_config, CryptoProfile, SECP384R1MLKEM1024,
    SECP384R1MLKEM1024_GROUP,
};
use rustls::{
    crypto::CryptoProvider,
    pki_types::{CertificateDer, PrivateKeyDer},
    version::TLS13,
    ClientConfig, ClientConnection, HandshakeKind, NamedGroup, RootCertStore,
    ServerConnection,
};

fn openssl() -> Command {
    let path = std::env::var("JETSTREAM_OPENSSL").expect(
        "set JETSTREAM_OPENSSL to an OpenSSL 3.5+ binary to run these tests",
    );
    Command::new(path)
}

fn certs_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../certs")
}

fn path(rel: &str) -> String {
    certs_dir().join(rel).to_str().unwrap().to_string()
}

fn load_certs(rel: &str) -> Vec<CertificateDer<'static>> {
    let pem = std::fs::read(certs_dir().join(rel)).unwrap();
    rustls_pemfile::certs(&mut &pem[..])
        .map(|c| c.unwrap())
        .collect()
}

fn load_key(rel: &str) -> PrivateKeyDer<'static> {
    let pem = std::fs::read(certs_dir().join(rel)).unwrap();
    rustls_pemfile::private_key(&mut &pem[..]).unwrap().unwrap()
}

fn roots(rel: &str) -> Arc<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for cert in load_certs(rel) {
        roots.add(cert).unwrap();
    }
    Arc::new(roots)
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// `openssl s_server`, reversing each line it receives (`-rev`), for one
/// connection.
struct OpensslServer {
    child: Child,
    port: u16,
}

impl OpensslServer {
    fn start(groups: &str, cert: &str, key: &str) -> Self {
        let port = free_port();
        let mut child = openssl()
            .args(["s_server", "-tls1_3", "-rev", "-naccept", "1"])
            .args(["-accept", &port.to_string(), "-groups", groups])
            .args(["-cert", &path(cert), "-key", &path(key)])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("failed to start openssl s_server");

        // Wait until it listens; the first start may pull a container.
        let stdout = child.stdout.take().unwrap();
        let (ready_tx, ready_rx) = mpsc::channel();
        thread::spawn(move || {
            let mut ready_tx = Some(ready_tx);
            for line in BufReader::new(stdout).lines() {
                let line = line.unwrap_or_default();
                if line.contains("ACCEPT") {
                    if let Some(tx) = ready_tx.take() {
                        let _ = tx.send(());
                    }
                }
            }
        });
        ready_rx
            .recv_timeout(Duration::from_secs(120))
            .expect("openssl s_server did not start listening");
        Self { child, port }
    }
}

impl Drop for OpensslServer {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Connect to an OpenSSL server, send a line, and check it comes back
/// reversed.
fn ping_openssl(
    server: &OpensslServer,
    config: ClientConfig,
) -> ClientConnection {
    let mut conn = ClientConnection::new(
        Arc::new(config),
        "localhost".try_into().unwrap(),
    )
    .unwrap();
    let mut sock = TcpStream::connect(("127.0.0.1", server.port)).unwrap();
    sock.set_read_timeout(Some(Duration::from_secs(30)))
        .unwrap();
    let mut tls = rustls::Stream::new(&mut conn, &mut sock);
    tls.write_all(b"jetstream\n").unwrap();
    tls.flush().unwrap();
    let mut buf = [0u8; 64];
    let n = tls.read(&mut buf).unwrap();
    assert_eq!(&buf[..n], b"maertstej\n");
    conn
}

fn client_with_groups(
    profile: CryptoProfile,
    groups: Vec<&'static dyn rustls::crypto::SupportedKxGroup>,
    ca: &str,
) -> ClientConfig {
    ClientConfig::builder_with_provider(Arc::new(CryptoProvider {
        kx_groups: groups,
        ..profile.provider()
    }))
    .with_protocol_versions(&[&TLS13])
    .unwrap()
    .with_root_certificates(roots(ca))
    .with_no_client_auth()
}

#[test]
#[ignore = "needs OpenSSL >= 3.5; set JETSTREAM_OPENSSL"]
fn jetstream_client_secp384r1mlkem1024_to_openssl() {
    let server =
        OpensslServer::start("SecP384r1MLKEM1024", "server.pem", "server.key");
    let client = client_with_groups(
        CryptoProfile::HybridPreferred,
        vec![SECP384R1MLKEM1024],
        "ca.pem",
    );
    let conn = ping_openssl(&server, client);
    assert_eq!(
        conn.negotiated_key_exchange_group().unwrap().name(),
        SECP384R1MLKEM1024_GROUP
    );
    assert_eq!(conn.handshake_kind(), Some(HandshakeKind::Full));
}

#[test]
#[ignore = "needs OpenSSL >= 3.5; set JETSTREAM_OPENSSL"]
fn jetstream_cnsa2_client_reaches_hybrid_through_hello_retry() {
    // Cnsa2 sends an ML-KEM-1024 key share first; a hybrid-only OpenSSL
    // server asks for SecP384r1MLKEM1024 with a HelloRetryRequest.
    let server =
        OpensslServer::start("SecP384r1MLKEM1024", "server.pem", "server.key");
    let client = CryptoProfile::Cnsa2
        .client_config_with_roots(roots("ca.pem"))
        .with_no_client_auth();
    let conn = ping_openssl(&server, client);
    assert_eq!(
        conn.negotiated_key_exchange_group().unwrap().name(),
        SECP384R1MLKEM1024_GROUP
    );
    assert_eq!(
        conn.handshake_kind(),
        Some(HandshakeKind::FullWithHelloRetryRequest)
    );
    assert_eq!(
        conn.negotiated_cipher_suite().unwrap().suite(),
        rustls::CipherSuite::TLS13_AES_256_GCM_SHA384
    );
}

#[test]
#[ignore = "needs OpenSSL >= 3.5; set JETSTREAM_OPENSSL"]
fn jetstream_cnsa2_client_to_openssl_with_ml_dsa_87_and_ml_kem_1024() {
    // Full CNSA 2.0: ML-KEM-1024, an ML-DSA-87 chain, AES-256-GCM.
    let server =
        OpensslServer::start("MLKEM1024", "pqc/server.pem", "pqc/server.key");
    let client = CryptoProfile::Cnsa2
        .client_config_with_roots(roots("pqc/ca.pem"))
        .with_no_client_auth();
    let conn = ping_openssl(&server, client);
    assert_eq!(
        conn.negotiated_key_exchange_group().unwrap().name(),
        NamedGroup::MLKEM1024
    );
}

#[test]
#[ignore = "needs OpenSSL >= 3.5; set JETSTREAM_OPENSSL"]
fn default_client_to_openssl_negotiates_x25519mlkem768() {
    let server = OpensslServer::start(
        "X25519MLKEM768:X25519",
        "server.pem",
        "server.key",
    );
    let client = CryptoProfile::default()
        .client_config_with_roots(roots("ca.pem"))
        .with_no_client_auth();
    let conn = ping_openssl(&server, client);
    assert_eq!(
        conn.negotiated_key_exchange_group().unwrap().name(),
        NamedGroup::X25519MLKEM768
    );
}

/// Serve one connection with `config`, echoing one read; return what the
/// client sent and the negotiated group.
fn serve_once(
    config: rustls::ServerConfig,
) -> (u16, thread::JoinHandle<(Vec<u8>, NamedGroup)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let handle = thread::spawn(move || {
        let (mut sock, _) = listener.accept().unwrap();
        sock.set_read_timeout(Some(Duration::from_secs(30)))
            .unwrap();
        let mut conn = ServerConnection::new(Arc::new(config)).unwrap();
        let mut tls = rustls::Stream::new(&mut conn, &mut sock);
        let mut buf = [0u8; 64];
        let n = tls.read(&mut buf).unwrap();
        tls.write_all(&buf[..n]).unwrap();
        tls.flush().unwrap();
        conn.send_close_notify();
        let _ = conn.complete_io(&mut sock);
        let group = conn.negotiated_key_exchange_group().unwrap().name();
        (buf[..n].to_vec(), group)
    });
    (port, handle)
}

/// Run `openssl s_client` against `port`; return its stdout.
fn openssl_client(port: u16, groups: &str, ca: &str) -> String {
    let mut child = openssl()
        .args([
            "s_client",
            "-tls1_3",
            "-ign_eof",
            "-servername",
            "localhost",
        ])
        .args(["-connect", &format!("127.0.0.1:{port}")])
        .args(["-groups", groups, "-CAfile", &path(ca)])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("failed to start openssl s_client");
    child.stdin.take().unwrap().write_all(b"ping\n").unwrap();
    let out = child.wait_with_output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stdout.contains("Verify return code: 0 (ok)"),
        "s_client did not verify the server:\n{stdout}\n{stderr}"
    );
    stdout
}

#[test]
#[ignore = "needs OpenSSL >= 3.5; set JETSTREAM_OPENSSL"]
fn openssl_client_secp384r1mlkem1024_to_jetstream_cnsa2_server() {
    let mut config = CryptoProfile::Cnsa2
        .server_config_no_client_auth()
        .with_single_cert(load_certs("server.pem"), load_key("server.key"))
        .unwrap();
    harden_server_config(&mut config);
    let (port, server) = serve_once(config);
    let stdout = openssl_client(port, "SecP384r1MLKEM1024", "ca.pem");
    let (got, group) = server.join().unwrap();
    assert_eq!(got, b"ping\n");
    assert_eq!(group, SECP384R1MLKEM1024_GROUP);
    assert!(
        stdout.contains("Negotiated TLS1.3 group: SecP384r1MLKEM1024"),
        "{stdout}"
    );
    assert!(stdout.contains("TLS_AES_256_GCM_SHA384"), "{stdout}");
}

#[test]
#[ignore = "needs OpenSSL >= 3.5; set JETSTREAM_OPENSSL"]
fn openssl_client_to_jetstream_cnsa2_server_with_ml_dsa_87() {
    let mut config = CryptoProfile::Cnsa2
        .server_config_no_client_auth()
        .with_single_cert(
            load_certs("pqc/server.pem"),
            load_key("pqc/server.key"),
        )
        .unwrap();
    harden_server_config(&mut config);
    let (port, server) = serve_once(config);
    let stdout = openssl_client(port, "MLKEM1024", "pqc/ca.pem");
    let (got, group) = server.join().unwrap();
    assert_eq!(got, b"ping\n");
    assert_eq!(group, NamedGroup::MLKEM1024);
    assert!(stdout.contains("TLS_AES_256_GCM_SHA384"), "{stdout}");
}
