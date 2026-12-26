use std::io::{self, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdListener};
use std::pin::pin;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use futures_util::future::{Either, select};
use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tempfile::NamedTempFile;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime;
use tokio::sync::oneshot;
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

use crate::http_scenarios::error::{OriginCertificateError, ScenarioError};

#[path = "tls_front/tests.rs"]
mod tests;

const ORIGIN_NAME: &str = "127.0.0.1";
// the two gateway children of one scenario open a handful of connections, so more than this is a runaway client
const CONNECTION_LIMIT: usize = 16;
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);

// the leaf is its own trust anchor, so Python 3.13's strict check needs no authority key id
pub(crate) fn origin_certificate(
    name: &str,
) -> Result<(ServerConfig, String), OriginCertificateError> {
    let key_pair = KeyPair::generate().map_err(OriginCertificateError::Certificate)?;
    let mut params = CertificateParams::new(vec![name.to_owned()])
        .map_err(OriginCertificateError::Certificate)?;
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    let certificate = params
        .self_signed(&key_pair)
        .map_err(OriginCertificateError::Certificate)?;
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(OriginCertificateError::Tls)?
        .with_no_client_auth()
        .with_single_cert(vec![certificate.der().clone()], key)
        .map_err(OriginCertificateError::Tls)?;
    Ok((config, certificate.pem()))
}

// the scenario's mock provider behind TLS, for a client that refuses a plain http URL (LiteLLM's ROI GitHub settings)
pub(crate) struct TlsFront {
    pub(crate) base_url: String,
    pub(crate) ca_file: NamedTempFile,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl TlsFront {
    pub(crate) fn start(origin: SocketAddr) -> Result<Self, ScenarioError> {
        let (config, ca_pem) = origin_certificate(ORIGIN_NAME).map_err(ScenarioError::TlsOrigin)?;
        let mut ca_file = NamedTempFile::new().map_err(ScenarioError::Io)?;
        ca_file
            .write_all(ca_pem.as_bytes())
            .map_err(ScenarioError::Io)?;
        let listener = StdListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(ScenarioError::Io)?;
        listener.set_nonblocking(true).map_err(ScenarioError::Io)?;
        let address = listener.local_addr().map_err(ScenarioError::Io)?;
        let runtime = runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(ScenarioError::Io)?;
        let acceptor = TlsAcceptor::from(Arc::new(config));
        let (stop, stopped) = oneshot::channel();
        let thread = thread::Builder::new()
            .spawn(move || runtime.block_on(relay(listener, acceptor, origin, stopped)))
            .map_err(ScenarioError::Io)?;
        Ok(Self {
            base_url: format!("https://{address}"),
            ca_file,
            stop: Some(stop),
            thread: Some(thread),
        })
    }

    // the file a gateway child trusts through SSL_CERT_FILE
    pub(crate) fn ca_path(&self) -> Result<&str, ScenarioError> {
        self.ca_file.path().to_str().ok_or(ScenarioError::CaPath)
    }
}

impl Drop for TlsFront {
    fn drop(&mut self) {
        if let Some(stop) = self.stop.take() {
            let _sent = stop.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _joined = thread.join();
        }
    }
}

async fn relay(
    listener: StdListener,
    acceptor: TlsAcceptor,
    origin: SocketAddr,
    mut stopped: oneshot::Receiver<()>,
) -> io::Result<()> {
    let socket = TcpListener::from_std(listener)?;
    let mut connections = JoinSet::new();
    while let Either::Left((accepted, _)) = select(pin!(socket.accept()), &mut stopped).await {
        let (stream, _) = accepted?;
        // a connection that broke failed only its own request, and the scenario compares that answer
        while connections.try_join_next().is_some() {}
        // past the limit the socket closes at once instead of waiting for a free slot
        if connections.len() < CONNECTION_LIMIT {
            connections.spawn(forward(stream, acceptor.clone(), origin));
        }
    }
    connections.shutdown().await;
    Ok(())
}

// the TLS bytes end here and the plain request goes to the mock unchanged, so the mock records it as usual
async fn forward(stream: TcpStream, acceptor: TlsAcceptor, origin: SocketAddr) -> io::Result<()> {
    let mut tls = timeout(HANDSHAKE_DEADLINE, acceptor.accept(stream))
        .await
        .map_err(io::Error::from)??;
    let mut plain = TcpStream::connect(origin).await?;
    copy_bidirectional(&mut tls, &mut plain).await?;
    Ok(())
}
