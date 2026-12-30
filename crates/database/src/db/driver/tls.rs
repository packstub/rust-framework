//! `rustls` client TLS configuration for PostgreSQL connections.

use std::path::Path;
use std::sync::Arc;

use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, Error as TlsError, RootCertStore, SignatureScheme};

use crate::config::database::SslMode;

use super::DatabaseError;

pub(crate) fn client_config(
    mode: SslMode,
    root_cert: Option<&Path>,
    client_cert: Option<&Path>,
    client_key: Option<&Path>,
) -> Result<ClientConfig, DatabaseError> {
    crate::tls::install_crypto_provider();

    let builder = ClientConfig::builder();

    let wants_auth = match mode {
        SslMode::Disable => {
            return Err(DatabaseError::Tls("TLS requested when SSL mode is disabled".into()));
        }
        SslMode::Prefer | SslMode::Require => builder
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(NoCertificateVerification)),
        SslMode::VerifyCa => {
            let roots = load_roots(root_cert)?;
            let inner = rustls::client::WebPkiServerVerifier::builder(Arc::new(roots))
                .build()
                .map_err(|error| DatabaseError::Tls(format!("failed to build TLS verifier: {error}")))?;
            builder
                .dangerous()
                .with_custom_certificate_verifier(Arc::new(VerifyCaOnly(inner)))
        }
        SslMode::VerifyFull => {
            let roots = load_roots(root_cert)?;
            builder.with_root_certificates(roots)
        }
    };

    match (client_cert, client_key) {
        (Some(cert_path), Some(key_path)) => {
            let certs = CertificateDer::pem_file_iter(cert_path)
                .and_then(Iterator::collect::<Result<Vec<_>, _>>)
                .map_err(|error| {
                    DatabaseError::Tls(format!(
                        "failed to read TLS client certificate `{}`: {error}",
                        cert_path.display()
                    ))
                })?;
            let key = PrivateKeyDer::from_pem_file(key_path).map_err(|error| {
                DatabaseError::Tls(format!(
                    "failed to read TLS client private key `{}`: {error}",
                    key_path.display()
                ))
            })?;
            wants_auth
                .with_client_auth_cert(certs, key)
                .map_err(|error| DatabaseError::Tls(format!("invalid TLS client identity: {error}")))
        }
        (None, None) => Ok(wants_auth.with_no_client_auth()),
        _ => Err(DatabaseError::Tls(
            "TLS client authentication requires both `ssl_client_cert` and `ssl_client_key`".into(),
        )),
    }
}

fn load_roots(custom_ca: Option<&Path>) -> Result<RootCertStore, DatabaseError> {
    let mut store = RootCertStore::empty();

    if let Some(path) = custom_ca {
        let certs = CertificateDer::pem_file_iter(path)
            .and_then(Iterator::collect::<Result<Vec<_>, _>>)
            .map_err(|error| {
                DatabaseError::Tls(format!(
                    "failed to read TLS root certificate `{}`: {error}",
                    path.display()
                ))
            })?;
        for cert in certs {
            store
                .add(cert)
                .map_err(|error| DatabaseError::Tls(format!("invalid TLS root certificate: {error}")))?;
        }
        return Ok(store);
    }

    store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        let _ = store.add(cert);
    }

    Ok(store)
}

#[derive(Debug)]
struct NoCertificateVerification;

impl ServerCertVerifier for NoCertificateVerification {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        rustls::crypto::CryptoProvider::get_default()
            .expect("crypto provider installed")
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[derive(Debug)]
struct VerifyCaOnly(Arc<rustls::client::WebPkiServerVerifier>);

impl ServerCertVerifier for VerifyCaOnly {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        match self
            .0
            .verify_server_cert(end_entity, intermediates, server_name, ocsp_response, now)
        {
            Ok(verified) => Ok(verified),
            Err(TlsError::InvalidCertificate(
                rustls::CertificateError::NotValidForName | rustls::CertificateError::NotValidForNameContext { .. },
            )) => Ok(ServerCertVerified::assertion()),
            Err(error) => Err(error),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.0.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        self.0.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.supported_verify_schemes()
    }
}
