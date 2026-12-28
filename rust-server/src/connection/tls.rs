//! TLS from the PEM strings of a connection.

use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error, RootCertStore, SignatureScheme};
use tokio_rustls::rustls;

use super::Config;

pub fn wanted(cfg: &Config) -> bool {
    cfg.tls
        || [&cfg.tls_ca, &cfg.tls_cert, &cfg.tls_key]
            .iter()
            .any(|s| !s.is_empty())
}

pub fn client_config(cfg: &Config) -> Result<ClientConfig, String> {
    let provider = Arc::new(crate::crypto_provider());
    let builder = ClientConfig::builder_with_provider(provider.clone())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?;

    let builder = if cfg.tls_insecure {
        // Opt-in by the user, per connection.
        builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(AcceptAny(provider)))
    } else {
        let mut roots = RootCertStore::empty();
        if cfg.tls_ca.trim().is_empty() {
            roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        } else {
            let certs = certificates(&cfg.tls_ca).map_err(|e| format!("CA certificate: {e}"))?;
            if roots.add_parsable_certificates(certs).0 == 0 {
                return Err("CA certificate: no PEM certificate found".into());
            }
        }
        builder.with_root_certificates(roots)
    };

    let (cert, key) = (cfg.tls_cert.trim(), cfg.tls_key.trim());
    match (cert.is_empty(), key.is_empty()) {
        (true, true) => Ok(builder.with_no_client_auth()),
        (false, false) => {
            let fail = |e: String| format!("client certificate: {e}");
            let certs = certificates(cert).map_err(fail)?;
            let key = rustls_pemfile::private_key(&mut key.as_bytes())
                .map_err(|e| fail(e.to_string()))?
                .ok_or_else(|| fail("no PEM private key found".into()))?;
            builder
                .with_client_auth_cert(certs, key)
                .map_err(|e| fail(e.to_string()))
        }
        _ => Err("client certificate and key must both be provided".into()),
    }
}

fn certificates(pem: &str) -> Result<Vec<CertificateDer<'static>>, String> {
    rustls_pemfile::certs(&mut pem.as_bytes())
        .collect::<Result<_, _>>()
        .map_err(|e| e.to_string())
}

/// Skips the check of the server's certificate, not of its signatures.
#[derive(Debug)]
struct AcceptAny(Arc<CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _: &CertificateDer<'_>,
        _: &[CertificateDer<'_>],
        _: &ServerName<'_>,
        _: &[u8],
        _: UnixTime,
    ) -> Result<ServerCertVerified, Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, Error> {
        verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}
