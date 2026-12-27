//! TLS setup for the PostgreSQL driver, built on `rustls` with the `ring`
//! crypto provider.
//!
//! The crypto provider is always passed explicitly to the `ClientConfig`
//! builders; nothing relies on rustls' process-global default provider.
//!
//! | [`SslMode`]    | tokio-postgres mode | certificate check                    |
//! |----------------|---------------------|--------------------------------------|
//! | `Disable`      | `Disable`           | plaintext (`NoTls`)                  |
//! | `Prefer`       | `Prefer`            | encryption only, no verification     |
//! | `Require`      | `Require`           | encryption only, no verification     |
//! | `VerifyCa`     | `Require`           | chain verified, hostname **ignored** |
//! | `VerifyFull`   | `Require`           | chain and hostname verified          |
//!
//! Trust anchors: either the PEM certificates in `SslConfig::root_cert_path`
//! or, when unset, the operating system trust store via
//! `rustls-platform-verifier`.

use std::fs::File;
use std::io::BufReader;
use std::path::Path;
use std::sync::Arc;

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, ServerName, UnixTime};
use rustls::{
    CertificateError, DigitallySignedStruct, Error as RustlsError, RootCertStore, SignatureScheme,
};
use rustls_platform_verifier::Verifier as PlatformVerifier;
use tokio_postgres::config::SslMode as PgSslMode;
use tokio_postgres_rustls::MakeRustlsConnect;

use crate::config::{SslConfig, SslMode};
use crate::error::DbError;

/// Certificate verification policy derived from the profile's [`SslMode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Verification {
    /// No TLS at all.
    None,
    /// Encrypt the connection but accept any certificate (libpq `prefer`/`require`).
    EncryptOnly,
    /// Verify the certificate chain, ignore a hostname mismatch (libpq `verify-ca`).
    VerifyCa,
    /// Verify certificate chain and hostname (libpq `verify-full`).
    VerifyFull,
}

/// Result of mapping an [`SslMode`] onto tokio-postgres and rustls settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct TlsPlan {
    /// `ssl_mode` to configure on the `tokio_postgres::Config`.
    pub pg_mode: PgSslMode,
    /// Which connector / verifier to build.
    pub verification: Verification,
}

/// Map a profile [`SslMode`] to the wire negotiation mode and verification policy.
pub(crate) fn plan_for(mode: SslMode) -> TlsPlan {
    match mode {
        SslMode::Disable => TlsPlan {
            pg_mode: PgSslMode::Disable,
            verification: Verification::None,
        },
        SslMode::Prefer => TlsPlan {
            pg_mode: PgSslMode::Prefer,
            verification: Verification::EncryptOnly,
        },
        SslMode::Require => TlsPlan {
            pg_mode: PgSslMode::Require,
            verification: Verification::EncryptOnly,
        },
        SslMode::VerifyCa => TlsPlan {
            pg_mode: PgSslMode::Require,
            verification: Verification::VerifyCa,
        },
        SslMode::VerifyFull => TlsPlan {
            pg_mode: PgSslMode::Require,
            verification: Verification::VerifyFull,
        },
    }
}

/// The `ring`-backed crypto provider.
///
/// `rustls` 0.23.48+ marks `ring::default_provider` as deprecated only because
/// `ring` has no post-quantum key exchange. Nullpunkt deliberately selects
/// `ring` (no aws-lc / cmake / NASM build requirements on Windows) and passes
/// the provider explicitly to every builder — it never installs or reads the
/// process-global default provider.
#[allow(deprecated)]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

/// A verifier that accepts every certificate and every handshake signature.
/// Only used for `prefer` / `require` (libpq semantics: encrypt, do not verify).
#[derive(Debug)]
struct AcceptAnyServerCert;

impl ServerCertVerifier for AcceptAnyServerCert {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        crypto_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Wraps a full verifier for `verify-ca`: the chain is still verified, but a
/// hostname mismatch (`NotValidForName*`) is accepted.
#[derive(Debug)]
struct IgnoreHostnameVerifier {
    inner: Arc<dyn ServerCertVerifier>,
}

impl ServerCertVerifier for IgnoreHostnameVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        server_name: &ServerName<'_>,
        ocsp_response: &[u8],
        now: UnixTime,
    ) -> Result<ServerCertVerified, RustlsError> {
        match self.inner.verify_server_cert(
            end_entity,
            intermediates,
            server_name,
            ocsp_response,
            now,
        ) {
            Ok(verified) => Ok(verified),
            Err(RustlsError::InvalidCertificate(CertificateError::NotValidForName))
            | Err(RustlsError::InvalidCertificate(CertificateError::NotValidForNameContext {
                ..
            })) => Ok(ServerCertVerified::assertion()),
            Err(other) => Err(other),
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls12_signature(message, cert, dss)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, RustlsError> {
        self.inner.verify_tls13_signature(message, cert, dss)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.inner.supported_verify_schemes()
    }
}

fn load_pem_roots(path: &Path) -> Result<RootCertStore, DbError> {
    let display = path.display();
    let file = File::open(path).map_err(|e| {
        DbError::Tls(format!(
            "cannot open root certificate file `{display}`: {e}"
        ))
    })?;
    let mut reader = BufReader::new(file);
    let mut roots = RootCertStore::empty();
    let mut count = 0usize;
    for cert in rustls_pemfile::certs(&mut reader) {
        let cert = cert.map_err(|e| {
            DbError::Tls(format!(
                "cannot parse root certificate file `{display}`: {e}"
            ))
        })?;
        roots
            .add(cert)
            .map_err(|e| DbError::Tls(format!("invalid root certificate in `{display}`: {e}")))?;
        count += 1;
    }
    if count == 0 {
        return Err(DbError::Tls(format!(
            "no PEM certificates found in `{display}`"
        )));
    }
    Ok(roots)
}

fn platform_verifier(
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> Result<Arc<dyn ServerCertVerifier>, DbError> {
    let verifier = PlatformVerifier::new(provider).map_err(|e| {
        DbError::Tls(format!(
            "failed to initialise the platform certificate verifier: {e}"
        ))
    })?;
    Ok(Arc::new(verifier))
}

fn pem_roots_verifier(
    path: &Path,
    provider: Arc<rustls::crypto::CryptoProvider>,
) -> Result<Arc<dyn ServerCertVerifier>, DbError> {
    let roots = Arc::new(load_pem_roots(path)?);
    let verifier = WebPkiServerVerifier::builder_with_provider(roots, provider)
        .build()
        .map_err(|e| DbError::Tls(format!("failed to build certificate verifier: {e}")))?;
    Ok(verifier)
}

/// Build the rustls connector for `verification`, using `ring` explicitly.
pub(crate) fn build_connector(
    ssl: &SslConfig,
    verification: Verification,
) -> Result<MakeRustlsConnect, DbError> {
    let provider = Arc::new(crypto_provider());

    let verifier: Arc<dyn ServerCertVerifier> = match verification {
        Verification::None => {
            return Err(DbError::Internal(
                "TLS connector requested for plaintext mode".into(),
            ));
        }
        Verification::EncryptOnly => Arc::new(AcceptAnyServerCert),
        Verification::VerifyFull | Verification::VerifyCa => {
            let base = match &ssl.root_cert_path {
                Some(path) => pem_roots_verifier(path, Arc::clone(&provider))?,
                None => platform_verifier(Arc::clone(&provider))?,
            };
            if verification == Verification::VerifyCa {
                Arc::new(IgnoreHostnameVerifier { inner: base })
            } else {
                base
            }
        }
    };

    let config = rustls::ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .map_err(|e| DbError::Tls(format!("failed to configure TLS protocol versions: {e}")))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_no_client_auth();

    Ok(MakeRustlsConnect::new(config))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plan_maps_each_mode() {
        assert_eq!(
            plan_for(SslMode::Disable),
            TlsPlan {
                pg_mode: PgSslMode::Disable,
                verification: Verification::None
            }
        );
        assert_eq!(
            plan_for(SslMode::Prefer),
            TlsPlan {
                pg_mode: PgSslMode::Prefer,
                verification: Verification::EncryptOnly
            }
        );
        assert_eq!(
            plan_for(SslMode::Require),
            TlsPlan {
                pg_mode: PgSslMode::Require,
                verification: Verification::EncryptOnly
            }
        );
        assert_eq!(
            plan_for(SslMode::VerifyCa),
            TlsPlan {
                pg_mode: PgSslMode::Require,
                verification: Verification::VerifyCa
            }
        );
        assert_eq!(
            plan_for(SslMode::VerifyFull),
            TlsPlan {
                pg_mode: PgSslMode::Require,
                verification: Verification::VerifyFull
            }
        );
    }

    #[test]
    fn verify_modes_never_use_ssl_mode_disable() {
        for mode in [
            SslMode::Prefer,
            SslMode::Require,
            SslMode::VerifyCa,
            SslMode::VerifyFull,
        ] {
            assert_ne!(plan_for(mode).pg_mode, PgSslMode::Disable);
            assert_ne!(plan_for(mode).verification, Verification::None);
        }
        assert_eq!(plan_for(SslMode::Disable).verification, Verification::None);
    }

    #[test]
    fn connectors_build_for_all_tls_modes_with_explicit_ring_provider() {
        let ssl = SslConfig::default();
        for verification in [
            Verification::EncryptOnly,
            Verification::VerifyCa,
            Verification::VerifyFull,
        ] {
            let connector = build_connector(&ssl, verification);
            assert!(connector.is_ok(), "connector for {verification:?} failed");
        }
    }

    #[test]
    fn plaintext_plan_has_no_connector() {
        let ssl = SslConfig::default();
        assert!(matches!(
            build_connector(&ssl, Verification::None),
            Err(DbError::Internal(_))
        ));
    }

    #[test]
    fn missing_pem_root_file_is_a_tls_error() {
        let ssl = SslConfig {
            mode: SslMode::VerifyFull,
            root_cert_path: Some("C:/definitely/not/here/roots.pem".into()),
        };
        assert!(matches!(
            build_connector(&ssl, Verification::VerifyFull),
            Err(DbError::Tls(_))
        ));
    }

    #[test]
    fn empty_pem_root_file_is_a_tls_error() {
        let path = std::env::temp_dir().join(format!(
            "np_empty_roots_{}.pem",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(&path, b"not a certificate\n").unwrap();
        let ssl = SslConfig {
            mode: SslMode::VerifyCa,
            root_cert_path: Some(path.clone()),
        };
        let result = build_connector(&ssl, Verification::VerifyCa);
        let _ = std::fs::remove_file(&path);
        assert!(matches!(result, Err(DbError::Tls(_))));
    }

    #[test]
    fn garbage_pem_cert_is_a_tls_error() {
        let path = std::env::temp_dir().join(format!(
            "np_bad_roots_{}.pem",
            uuid::Uuid::new_v4().simple()
        ));
        std::fs::write(
            &path,
            b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        let ssl = SslConfig {
            mode: SslMode::VerifyFull,
            root_cert_path: Some(path.clone()),
        };
        let result = build_connector(&ssl, Verification::VerifyFull);
        let _ = std::fs::remove_file(&path);
        assert!(matches!(result, Err(DbError::Tls(_))));
    }

    #[test]
    fn accept_any_verifier_offers_ring_schemes() {
        let schemes = AcceptAnyServerCert.supported_verify_schemes();
        assert!(!schemes.is_empty());
        assert!(schemes.contains(&SignatureScheme::ECDSA_NISTP256_SHA256));
        assert!(schemes.contains(&SignatureScheme::RSA_PSS_SHA256));
    }
}
