# Post-Quantum Cryptography

JetStream is moving to post-quantum cryptography (PQC) following the NSA
advisory *Immediate Actions to Push Toward Post-Quantum* (PP-26-4956,
December 2026) and CNSA 2.0. This page holds the cryptography inventory the
advisory asks for (action 1), what has changed, and what is left.

## TLS crypto profiles

Every QUIC endpoint in JetStream uses TLS 1.3, which QUIC requires.
`jetstream_quic::tls::CryptoProfile` picks the algorithms that handshake may
negotiate. It no longer depends on whichever process-wide rustls provider
happens to be installed.

| Profile | Key exchange | Cipher suites | Peer signatures |
|---|---|---|---|
| `HybridPreferred` (default) | X25519MLKEM768, SecP256r1MLKEM768, ML-KEM-1024, then X25519, P-384 | AES-256-GCM, AES-128-GCM, ChaCha20-Poly1305 | everything aws-lc-rs verifies, ML-DSA included |
| `PostQuantumOnly` | X25519MLKEM768, SecP256r1MLKEM768, ML-KEM-1024 | same | same |
| `Cnsa2` | ML-KEM-1024 | AES-256-GCM-SHA384 | ML-DSA-87; ECDSA P-384/SHA-384 while roots move over |

`Server::new_with_addr`, `Server::new_with_mtls`, `Client::new` and
`Client::new_with_mtls` use `HybridPreferred`, so two JetStream endpoints
always agree on X25519MLKEM768. Peers without ML-KEM still connect over
X25519 or P-384. P-256, P-521 and finite-field DH are no longer offered
(advisory action 2).

To use a stricter profile, build the rustls config yourself and pass it to
`Server::new_with_tls_config` or `Client::new_with_tls_config`:

```rust,ignore
use jetstream_quic::{tls::CryptoProfile, Client, Server};

let profile = CryptoProfile::Cnsa2;

// Server: ML-KEM-1024 only, client certificates checked against CNSA 2.0 algorithms.
let verifier = profile.client_cert_verifier(roots.clone()).build()?;
let tls = profile
    .server_config_builder()
    .with_client_cert_verifier(verifier)
    .with_single_cert(server_chain, server_key)?;
let server = Server::new_with_tls_config(tls, addr, router);

// Client
let mut tls = profile
    .client_config_with_roots(roots)
    .with_client_auth_cert(client_chain, client_key)?;
tls.alpn_protocols = vec![b"jetstream".to_vec()];
let client = Client::new_with_tls_config(tls, "[::]:0".parse()?)?;
```

If you build quinn configs directly, wrap them with
`jetstream_quic::tls::quic_server_config` / `quic_client_config`.
`QuicServerConfig::try_from` rejects `Cnsa2` configs because they do not
offer `TLS_AES_128_GCM_SHA256`. QUIC still uses that suite for Initial
packets, but those keys come from the public connection ID, so they are not
negotiated and not secret.

ML-DSA private keys (PKCS#8) load through the same `PrivateKeyDer` path as
ECDSA keys. The `tls` module tests issue an ML-DSA-87 chain with `rcgen` and
complete a `Cnsa2` handshake with it.

## Cryptography inventory

| Where | Use | Algorithms today | Status |
|---|---|---|---|
| `jetstream_quic` `Server` / `Client` | QUIC transport, mTLS | TLS 1.3, `HybridPreferred` by default; `Cnsa2` available | ✅ PQ key exchange |
| `jetstream_http` (HTTP/3, WebTransport) | Runs on `jetstream_quic` | Same as above | ✅ PQ key exchange |
| `examples/http.rs` HTTP/2 over TCP | Browser fallback | TLS 1.3, `HybridPreferred` | ✅ PQ key exchange |
| `jetstream_rpc::context` (`x509` feature) | Peer identity | SHA-256 certificate fingerprint | OK: hashes are not broken by Shor's algorithm. CNSA 2.0 asks for SHA-384+ |
| WebTransport `serverCertificateHashes` | Browser cert pinning | SHA-256 (required by the WebTransport spec) | Fixed by the spec |
| `certs/generate_certs.sh` | Test PKI | P-384 CA (was RSA-2048), P-384 leaves, SHA-384 signatures | ⚠️ CNSA 1.0. ML-DSA-87 needs OpenSSL ≥ 3.5 |
| `jetstream_iroh` | Peer-to-peer transport | iroh's own QUIC/TLS stack, Ed25519 node identities | ❌ Not under JetStream's control; follow upstream iroh |
| TypeScript / React clients | Browser WebTransport | Whatever the browser negotiates (X25519MLKEM768 in current Chrome, Firefox, Safari) | ⚠️ Browser dependent |

## Not done yet

- **ML-DSA test certificates.** `generate_certs.sh` makes P-384 certificates
  because CI's OpenSSL predates ML-DSA support (3.5). Add an ML-DSA-87 chain
  once CI has OpenSSL 3.5, or generate it with `rcgen`.
- **SecP384r1MLKEM1024.** The hybrid group in the CNSA 2.0 TLS profile draft
  is not in rustls 0.23 yet. `Cnsa2` uses pure ML-KEM-1024 until it is.
- **Logging the negotiated group.** quinn does not expose the negotiated key
  exchange group. Detecting classical-only peers in live traffic (advisory
  action 6) needs that, either upstream in quinn or with a rustls key log
  hook.
- **iroh.** Track iroh's move to PQC key exchange.
