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
| `HybridPreferred` (default) | X25519MLKEM768, SecP256r1MLKEM768, SecP384r1MLKEM1024, ML-KEM-1024, then X25519, P-384 | AES-256-GCM, AES-128-GCM, ChaCha20-Poly1305 | everything aws-lc-rs verifies, ML-DSA included |
| `PostQuantumOnly` | X25519MLKEM768, SecP256r1MLKEM768, SecP384r1MLKEM1024, ML-KEM-1024 | same | same |
| `Cnsa2` | ML-KEM-1024, SecP384r1MLKEM1024 | AES-256-GCM-SHA384, enforced on both sides (AES-128-GCM listed only for QUIC Initial packets) | ML-DSA-87; ECDSA P-384/SHA-384 while roots move over |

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

QUIC protects its Initial packets with `TLS_AES_128_GCM_SHA256`, using keys
derived from the public connection ID. rustls 0.23.48 refuses QUIC configs
that don't offer that suite, so `Cnsa2` lists it after AES-256-GCM, and then
enforces AES-256-GCM during the handshake. quinn doesn't expose the
negotiated suite, so the check can't run after the handshake.

- **Server:** `tls::harden_server_config` makes the server's order win and
  refuses any ClientHello that doesn't offer `TLS_AES_256_GCM_SHA384`.
  `Server::new_with_tls_config` calls it; call it yourself if you build quinn
  configs directly.
- **Client:** the verifier from `CryptoProfile::client_config_with_roots`
  checks the transcript hash the server signs in CertificateVerify. Only
  `TLS_AES_256_GCM_SHA384` uses SHA-384 (48 bytes), so any other length
  aborts the handshake.

Refusals log a `warn` on the `jetstream_quic::tls::cnsa2` target.

`Cnsa2` applies the same rule to its own keys: loading anything but an
ML-DSA-87 or ECDSA P-384 key (e.g. with `with_single_cert`) fails, so a
`Cnsa2` endpoint never authenticates with P-256 even to a peer that would
accept it. ML-DSA private keys (PKCS#8) load through the same
`PrivateKeyDer` path as ECDSA keys. The `tls` module tests issue an ML-DSA-87 chain with `rcgen` and
complete a `Cnsa2` handshake with it.

## Cryptography inventory

| Where | Use | Algorithms today | Status |
|---|---|---|---|
| `jetstream_quic` `Server` / `Client` | QUIC transport, mTLS | TLS 1.3, `HybridPreferred` by default; `Cnsa2` available | ✅ PQ key exchange |
| `jetstream_http` (HTTP/3, WebTransport) | Runs on `jetstream_quic` | Same as above | ✅ PQ key exchange |
| `examples/http.rs` HTTP/2 over TCP | Browser fallback | TLS 1.3, `HybridPreferred` | ✅ PQ key exchange |
| `jetstream_rpc::context` (`x509` feature) | Peer identity | SHA-256 certificate fingerprint | OK: hashes are not broken by Shor's algorithm. CNSA 2.0 asks for SHA-384+ |
| WebTransport `serverCertificateHashes` | Browser cert pinning | SHA-256 (required by the WebTransport spec) | Fixed by the spec |
| `certs/generate_certs.sh` | Test PKI | P-384 CA (was RSA-2048), P-384 leaves, SHA-384 signatures; committed with 10-year validity, regenerated for 14 days for WebTransport in CI | ⚠️ CNSA 1.0: browsers can't use ML-DSA certificates yet ([#864](https://github.com/sevki/jetstream/issues/864)) |
| `certs/pqc/` (`cargo run --example gen_pqc_certs`) | Test PKI for `Cnsa2` | ML-DSA-87 CA, server and client, valid until 2036 | ✅ CNSA 2.0 |
| `jetstream_iroh` | Peer-to-peer transport | iroh's own QUIC/TLS stack, Ed25519 node identities | ❌ Not under JetStream's control; follow upstream iroh ([#867](https://github.com/sevki/jetstream/issues/867)) |
| TypeScript / React clients | Browser WebTransport | Whatever the browser negotiates (X25519MLKEM768 in current Chrome, Firefox, Safari) | ⚠️ Browser dependent |

## SecP384r1MLKEM1024

The P-384 + ML-KEM-1024 hybrid (codepoint 0x11ED, from
draft-ietf-tls-ecdhe-mlkem) isn't in rustls 0.23.48, so
`jetstream_quic::tls::SECP384R1MLKEM1024` composes it from rustls's own P-384
and ML-KEM-1024 groups. The client share is the P-384 point (97 bytes)
followed by the ML-KEM-1024 encapsulation key. The server share is the P-384
point followed by the ciphertext. The shared secret is the ECDH secret
followed by the ML-KEM secret.

`Cnsa2` offers pure ML-KEM-1024 first, then the hybrid for peers that
require one. Replacing this with rustls's own implementation is tracked in
[#865](https://github.com/sevki/jetstream/issues/865).

## OpenSSL interop

`components/jetstream_quic/tests/openssl_interop.rs` runs jetstream against
OpenSSL 3.5+ as both client and server. It covers SecP384r1MLKEM1024
(directly and through a HelloRetryRequest), X25519MLKEM768, and full CNSA 2.0
with ML-KEM-1024 and ML-DSA-87 certificates. The tests are ignored by
default. CI's `openssl-interop` job runs them with OpenSSL from the nixpkgs
revision pinned in `flake.lock`. To run them locally:

```sh
JETSTREAM_OPENSSL=/path/to/openssl-3.5+ \
    cargo test -p jetstream_quic --test openssl_interop -- --ignored
```

## Detecting classical key exchange

quinn does not expose the negotiated key exchange group, so the profiles wrap
each group and report it when the handshake completes (advisory action 6):

- `jetstream_quic::tls::kx_stats()` returns counts of post-quantum and
  classical key exchanges since the process started.
- Each classical exchange logs a `warn` event on the
  `jetstream_quic::tls::classical_kx` tracing target, naming the group.
  Post-quantum exchanges log at `debug`.

## Not done yet

Tracked as GitHub issues:

- **ML-DSA certificates for browsers**
  ([#864](https://github.com/sevki/jetstream/issues/864)). The
  browser-facing test PKI stays P-384 until browsers can verify ML-DSA
  certificates.
- **Drop our SecP384r1MLKEM1024**
  ([#865](https://github.com/sevki/jetstream/issues/865)) once rustls ships
  its own. The OpenSSL interop tests will confirm the swap.
- **QUIC handshake alignment checks**
  ([#866](https://github.com/sevki/jetstream/issues/866)). rustls 0.23.47
  added `read_hs_in_space`, which checks that handshake messages line up
  with QUIC packet number spaces. quinn-proto 0.11.19 still calls the
  deprecated `read_hs`, so that check only takes effect once quinn adopts it.
- **iroh** ([#867](https://github.com/sevki/jetstream/issues/867)). Track
  iroh's move to PQC key exchange and node identities.
- **`Cnsa2` as the default**
  ([#868](https://github.com/sevki/jetstream/issues/868)). Find a way to opt
  the convenience constructors into `Cnsa2` when every peer is JetStream.
