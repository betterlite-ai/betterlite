use std::sync::Arc;

use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::pem::PemObject as _;
use rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::TlsAcceptor;

use super::{ListenerError, TlsFiles};

// uvicorn's create_ssl_context: the PEM chain and key, no client auth and no ALPN, since the builder speaks HTTP/1 only
pub(super) fn acceptor(files: &TlsFiles) -> Result<TlsAcceptor, ListenerError> {
    let unreadable = |source| ListenerError::Certificate {
        path: files.certfile.clone(),
        source,
    };
    let chain = CertificateDer::pem_file_iter(&files.certfile)
        .map_err(unreadable)?
        .collect::<Result<Vec<_>, _>>()
        .map_err(unreadable)?;
    if chain.is_empty() {
        return Err(ListenerError::NoCertificate {
            path: files.certfile.clone(),
        });
    }
    // PKCS#8, PKCS#1 or SEC1; an ENCRYPTED PRIVATE KEY section is none of them, so it reads as no key
    let key =
        PrivateKeyDer::from_pem_file(&files.keyfile).map_err(|source| ListenerError::Key {
            path: files.keyfile.clone(),
            source,
        })?;
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .and_then(|versions| versions.with_no_client_auth().with_single_cert(chain, key))
        .map_err(|source| ListenerError::Config {
            certfile: files.certfile.clone(),
            keyfile: files.keyfile.clone(),
            source: Box::new(source),
        })?;
    Ok(TlsAcceptor::from(Arc::new(config)))
}
