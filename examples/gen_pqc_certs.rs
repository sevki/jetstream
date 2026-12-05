//! Generate the ML-DSA-87 test PKI in `certs/pqc/`.
//!
//! ```sh
//! cargo run --example gen_pqc_certs
//! ```
//!
//! OpenSSL only learned ML-DSA in 3.5, so this uses rcgen (backed by
//! aws-lc-rs) rather than `certs/generate_certs.sh`. The certificates are
//! valid until December 2036 and are committed, so CI does not regenerate them.
//!
//! Outputs: `ca.pem`, `server.pem` + `server.key` (SAN `localhost`),
//! `client.pem` + `client.key` (CN `client`). The CA key is not written:
//! rerun this to issue new certificates.

use std::{fs, path::Path};

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DistinguishedName,
    DnType, ExtendedKeyUsagePurpose, IsCa, KeyPair, KeyUsagePurpose,
    PKCS_ML_DSA_87,
};

fn params(
    common_name: &str,
    sans: Vec<String>,
) -> Result<CertificateParams, rcgen::Error> {
    let mut params = CertificateParams::new(sans)?;
    let mut dn = DistinguishedName::new();
    dn.push(DnType::OrganizationName, "JetStream Test PQC");
    dn.push(DnType::CommonName, common_name);
    params.distinguished_name = dn;
    params.not_before = rcgen::date_time_ymd(2026, 12, 1);
    params.not_after = rcgen::date_time_ymd(2036, 12, 1);
    Ok(params)
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let out = Path::new(env!("CARGO_MANIFEST_DIR")).join("certs/pqc");
    fs::create_dir_all(&out)?;

    let mut ca_params = params("JetStream Test PQC CA", vec![])?;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages =
        vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    let ca = CertifiedIssuer::self_signed(
        ca_params,
        KeyPair::generate_for(&PKCS_ML_DSA_87)?,
    )?;
    fs::write(out.join("ca.pem"), ca.pem())?;

    for (name, cn, sans, eku) in [
        (
            "server",
            "localhost",
            vec!["localhost".to_string()],
            ExtendedKeyUsagePurpose::ServerAuth,
        ),
        (
            "client",
            "client",
            vec![],
            ExtendedKeyUsagePurpose::ClientAuth,
        ),
    ] {
        let key = KeyPair::generate_for(&PKCS_ML_DSA_87)?;
        let mut leaf = params(cn, sans)?;
        leaf.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        leaf.extended_key_usages = vec![eku];
        let cert = leaf.signed_by(&key, &ca)?;
        fs::write(out.join(format!("{name}.pem")), cert.pem())?;
        fs::write(out.join(format!("{name}.key")), key.serialize_pem())?;
    }

    println!("wrote ML-DSA-87 test PKI to {}", out.display());
    Ok(())
}
