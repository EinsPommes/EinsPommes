//! TLS as AirDrop uses it between devices that do not know each other.
//!
//! Both sides present self-signed certificates and neither checks the other's. That keeps
//! passers-by from reading a transfer, but proves nothing about who is on the other end. This
//! is why the receiver always asks the user.

use crate::{Error, Result};
use std::sync::{Arc, OnceLock};
use tokio_rustls::rustls::{
    self, ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme,
    client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier},
    crypto::{CryptoProvider, ring},
    pki_types::{CertificateDer, PrivatePkcs8KeyDer, ServerName, UnixTime},
};

type KeyPair = (Vec<CertificateDer<'static>>, PrivatePkcs8KeyDer<'static>);

// The deprecation is about missing post-quantum key exchange. Apple's peers do not need it, and
// its much larger handshake would suffer on a link as lossy as AWDL.
#[expect(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    static PROVIDER: OnceLock<Arc<CryptoProvider>> = OnceLock::new();
    PROVIDER.get_or_init(|| Arc::new(ring::default_provider())).clone()
}

fn self_signed() -> Result<KeyPair> {
    let cert = rcgen::generate_simple_self_signed(["airdrop.local".to_owned()])
        .map_err(|e| Error::Tls(e.to_string()))?;
    let key = PrivatePkcs8KeyDer::from(cert.signing_key.serialize_der());
    Ok((vec![cert.cert.der().clone()], key))
}

fn tls(e: rustls::Error) -> Error {
    Error::Tls(e.to_string())
}

pub fn server_config() -> Result<Arc<ServerConfig>> {
    let (chain, key) = self_signed()?;
    let config = ServerConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(tls)?
        .with_no_client_auth()
        .with_single_cert(chain, key.into())
        .map_err(tls)?;
    Ok(Arc::new(config))
}

pub fn client_config() -> Result<Arc<ClientConfig>> {
    let (chain, key) = self_signed()?;
    let config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .map_err(tls)?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(AnyCertificate))
        .with_client_auth_cert(chain, key.into())
        .map_err(tls)?;
    Ok(Arc::new(config))
}

/// Accepts every certificate. See the module documentation.
#[derive(Debug)]
struct AnyCertificate;

impl ServerCertVerifier for AnyCertificate {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> std::result::Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _: &[u8],
        _: &CertificateDer<'_>,
        _: &DigitallySignedStruct,
    ) -> std::result::Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        provider().signature_verification_algorithms.supported_schemes()
    }
}
