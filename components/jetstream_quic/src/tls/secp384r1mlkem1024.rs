//! The SecP384r1MLKEM1024 PQ/T hybrid key exchange.
//!
//! Defined in [draft-ietf-tls-ecdhe-mlkem] (codepoint 0x11ED), and the hybrid
//! group in the CNSA 2.0 TLS 1.3 profile. rustls 0.23.48 does not ship it, so
//! it is composed here from rustls' own P-384 ECDHE and ML-KEM-1024 groups,
//! with the same layout rustls uses for SecP256r1MLKEM768:
//!
//! - client share: P-384 uncompressed point (97 bytes) ‖ ML-KEM-1024
//!   encapsulation key (1568 bytes)
//! - server share: P-384 uncompressed point (97 bytes) ‖ ML-KEM-1024
//!   ciphertext (1568 bytes)
//! - shared secret: ECDH secret (48 bytes) ‖ ML-KEM shared secret (32 bytes)
//!
//! Unlike X25519MLKEM768, the classical part comes first.
//!
//! [draft-ietf-tls-ecdhe-mlkem]: https://datatracker.ietf.org/doc/draft-ietf-tls-ecdhe-mlkem/

use rustls::{
    crypto::{
        aws_lc_rs::kx_group, ActiveKeyExchange, CompletedKeyExchange,
        SharedSecret, SupportedKxGroup,
    },
    Error, NamedGroup, PeerMisbehaved, ProtocolVersion,
};

/// The IANA codepoint for SecP384r1MLKEM1024.
pub const SECP384R1MLKEM1024_CODEPOINT: u16 = 0x11ed;

/// The [`NamedGroup`] for SecP384r1MLKEM1024. rustls has no named variant
/// for it, so it is `NamedGroup::Unknown(0x11ed)`.
pub const SECP384R1MLKEM1024_GROUP: NamedGroup =
    NamedGroup::Unknown(SECP384R1MLKEM1024_CODEPOINT);

const SECP384R1_SHARE_LEN: usize = 97;
const MLKEM1024_ENCAP_KEY_LEN: usize = 1568;
const MLKEM1024_CIPHERTEXT_LEN: usize = 1568;

const INVALID_KEY_SHARE: Error =
    Error::PeerMisbehaved(PeerMisbehaved::InvalidKeyShare);

/// The SecP384r1MLKEM1024 key exchange group.
#[derive(Debug)]
pub struct SecP384r1MlKem1024;

/// The SecP384r1MLKEM1024 key exchange group, ready for a
/// [`CryptoProvider`](rustls::crypto::CryptoProvider)'s `kx_groups`.
pub static SECP384R1MLKEM1024: &dyn SupportedKxGroup = &SecP384r1MlKem1024;

/// Split `share` into its P-384 part and the ML-KEM part, which must be
/// exactly `mlkem_len` bytes.
fn split(share: &[u8], mlkem_len: usize) -> Result<(&[u8], &[u8]), Error> {
    if share.len() != SECP384R1_SHARE_LEN + mlkem_len {
        return Err(INVALID_KEY_SHARE);
    }
    Ok(share.split_at(SECP384R1_SHARE_LEN))
}

fn concat(a: &[u8], b: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(a.len() + b.len());
    out.extend_from_slice(a);
    out.extend_from_slice(b);
    out
}

impl SupportedKxGroup for SecP384r1MlKem1024 {
    fn start(&self) -> Result<Box<dyn ActiveKeyExchange>, Error> {
        let classical = kx_group::SECP384R1.start()?;
        let post_quantum = kx_group::MLKEM1024.start()?;
        let pub_key = concat(classical.pub_key(), post_quantum.pub_key());
        Ok(Box::new(Active {
            classical,
            post_quantum,
            pub_key,
        }))
    }

    fn start_and_complete(
        &self,
        client_share: &[u8],
    ) -> Result<CompletedKeyExchange, Error> {
        let (classical_share, post_quantum_share) =
            split(client_share, MLKEM1024_ENCAP_KEY_LEN)?;
        let classical =
            kx_group::SECP384R1.start_and_complete(classical_share)?;
        let post_quantum =
            kx_group::MLKEM1024.start_and_complete(post_quantum_share)?;
        Ok(CompletedKeyExchange {
            group: SECP384R1MLKEM1024_GROUP,
            pub_key: concat(&classical.pub_key, &post_quantum.pub_key),
            secret: SharedSecret::from(concat(
                classical.secret.secret_bytes(),
                post_quantum.secret.secret_bytes(),
            )),
        })
    }

    fn name(&self) -> NamedGroup {
        SECP384R1MLKEM1024_GROUP
    }

    fn fips(&self) -> bool {
        kx_group::SECP384R1.fips() && kx_group::MLKEM1024.fips()
    }

    fn usable_for_version(&self, version: ProtocolVersion) -> bool {
        version == ProtocolVersion::TLSv1_3
    }
}

struct Active {
    classical: Box<dyn ActiveKeyExchange>,
    post_quantum: Box<dyn ActiveKeyExchange>,
    pub_key: Vec<u8>,
}

impl ActiveKeyExchange for Active {
    fn complete(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, Error> {
        let (classical_share, post_quantum_share) =
            split(peer_pub_key, MLKEM1024_CIPHERTEXT_LEN)?;
        let classical = self.classical.complete(classical_share)?;
        let post_quantum = self.post_quantum.complete(post_quantum_share)?;
        Ok(SharedSecret::from(concat(
            classical.secret_bytes(),
            post_quantum.secret_bytes(),
        )))
    }

    /// The P-384 half, which rustls may also send as a separate key share
    /// when the client offers plain secp384r1 too.
    fn hybrid_component(&self) -> Option<(NamedGroup, &[u8])> {
        Some((NamedGroup::secp384r1, self.classical.pub_key()))
    }

    fn complete_hybrid_component(
        self: Box<Self>,
        peer_pub_key: &[u8],
    ) -> Result<SharedSecret, Error> {
        self.classical.complete(peer_pub_key)
    }

    fn pub_key(&self) -> &[u8] {
        &self.pub_key
    }

    fn group(&self) -> NamedGroup {
        SECP384R1MLKEM1024_GROUP
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shares_have_the_draft_layout() {
        let client = SECP384R1MLKEM1024.start().unwrap();
        assert_eq!(
            client.pub_key().len(),
            SECP384R1_SHARE_LEN + MLKEM1024_ENCAP_KEY_LEN
        );
        // An uncompressed SEC1 point starts with 0x04.
        assert_eq!(client.pub_key()[0], 0x04);

        let server = SECP384R1MLKEM1024
            .start_and_complete(client.pub_key())
            .unwrap();
        assert_eq!(
            server.pub_key.len(),
            SECP384R1_SHARE_LEN + MLKEM1024_CIPHERTEXT_LEN
        );
        assert_eq!(server.pub_key[0], 0x04);
        assert_eq!(server.secret.secret_bytes().len(), 48 + 32);

        let client_secret = client.complete(&server.pub_key).unwrap();
        assert_eq!(client_secret.secret_bytes(), server.secret.secret_bytes());
    }

    #[test]
    fn secret_is_ecdh_then_mlkem() {
        // Run the halves separately and check the hybrid concatenates them
        // in the draft's order.
        let client = SECP384R1MLKEM1024.start().unwrap();
        let (ec_share, kem_share) =
            client.pub_key().split_at(SECP384R1_SHARE_LEN);
        let ec = kx_group::SECP384R1.start_and_complete(ec_share).unwrap();
        let kem = kx_group::MLKEM1024.start_and_complete(kem_share).unwrap();
        let server_share = concat(&ec.pub_key, &kem.pub_key);
        let secret = client.complete(&server_share).unwrap();
        assert_eq!(
            secret.secret_bytes(),
            concat(ec.secret.secret_bytes(), kem.secret.secret_bytes())
        );
    }

    #[test]
    fn rejects_wrong_lengths() {
        let client = SECP384R1MLKEM1024.start().unwrap();
        let share = client.pub_key();
        assert!(SECP384R1MLKEM1024
            .start_and_complete(&share[..share.len() - 1])
            .is_err());
        assert!(SECP384R1MLKEM1024.start_and_complete(&[]).is_err());
        assert!(client.complete(&[0x04; 10]).is_err());
    }

    #[test]
    fn codepoint() {
        assert_eq!(u16::from(SECP384R1MLKEM1024_GROUP), 0x11ed);
        assert_eq!(NamedGroup::from(0x11ed), SECP384R1MLKEM1024_GROUP);
    }
}
