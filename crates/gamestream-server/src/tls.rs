//! `rustls` 0.23 mTLS configuration for GameStream HTTPS (`47984`).
//!
//! Matches Sunshine's TLS verification model: accepts self-signed client certificates during
//! the TLS handshake so that paired-client authorization is enforced cryptographically in the
//! HTTP layer by matching the peer certificate's SHA-256 fingerprint against [`PairedClientStore`].

use std::sync::Arc;

use gamestream_protocol::crypto::ServerIdentity;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
#[allow(deprecated)]
use rustls::crypto::ring::default_provider;
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    ClientConfig, DigitallySignedStruct, DistinguishedName, Error as TlsError, ServerConfig,
    SignatureScheme,
};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};

/// Custom `ClientCertVerifier` that accepts any syntactically valid client certificate and
/// verifies the TLS CertificateVerify signature, allowing application-level pairing lookup.
#[derive(Debug)]
struct GameStreamClientCertVerifier {
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ClientCertVerifier for GameStreamClientCertVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        // Pairing authorization is strictly checked by certificate SHA-256 fingerprint in nvhttp.
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }

    fn client_auth_mandatory(&self) -> bool {
        // Allow optional client cert so `/serverinfo` over HTTPS still works while protected
        // routes (`/applist`, `/launch`, `/resume`, `/cancel`, `/pair?phrase=pairchallenge`)
        // strictly require a verified paired client certificate.
        false
    }
}

/// Build the `rustls` server TLS configuration using the host's RSA-2048 identity.
pub fn build_server_tls_config(identity: &ServerIdentity) -> Result<Arc<ServerConfig>, String> {
    #[allow(deprecated)]
    let provider = Arc::new(default_provider());
    let verifier = Arc::new(GameStreamClientCertVerifier {
        provider: provider.clone(),
    });

    let cert = CertificateDer::from(identity.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(identity.key_pkcs8_der.clone()));

    let cfg = ServerConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("TLS protocol version config error: {e}"))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![cert], key)
        .map_err(|e| format!("TLS server cert/key error: {e}"))?;

    Ok(Arc::new(cfg))
}

/// Client TLS verifier that pins a specific expected server DER certificate (used in tests).
#[derive(Debug)]
struct PinnedServerCertVerifier {
    expected_der: Vec<u8>,
    provider: Arc<rustls::crypto::CryptoProvider>,
}

impl ServerCertVerifier for PinnedServerCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        if end_entity.as_ref() == self.expected_der.as_slice() {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::InvalidCertificate(
                rustls::CertificateError::UnknownIssuer,
            ))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.provider.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Build a test Moonlight client `rustls::ClientConfig` presenting `client_id` and pinning `server_cert_der`.
pub fn build_pinned_client_tls_config(
    client_id: &ServerIdentity,
    server_cert_der: Vec<u8>,
) -> Result<Arc<ClientConfig>, String> {
    #[allow(deprecated)]
    let provider = Arc::new(default_provider());
    let verifier = Arc::new(PinnedServerCertVerifier {
        expected_der: server_cert_der,
        provider: provider.clone(),
    });
    let cert = CertificateDer::from(client_id.cert_der.clone());
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(client_id.key_pkcs8_der.clone()));

    let cfg = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| format!("client TLS protocol versions: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![cert], key)
        .map_err(|e| format!("client TLS auth cert: {e}"))?;

    Ok(Arc::new(cfg))
}
