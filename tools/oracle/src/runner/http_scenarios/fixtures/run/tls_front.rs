use std::future::ready;
use std::io::{self, Write as _};
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdListener};
use std::pin::pin;
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use axum::body::Body;
use futures_util::future::{Either, select};
use http::{Method, Request, Response, StatusCode};
use hyper::body::Incoming;
use hyper::server::conn::http1::Builder;
use hyper::service::service_fn;
use hyper::upgrade::{self, Upgraded};
use hyper_util::rt::TokioIo;
use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tempfile::NamedTempFile;
use tokio::io::{AsyncRead, AsyncWrite, copy_bidirectional};
use tokio::net::{TcpListener, TcpStream};
use tokio::runtime;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;

use crate::http_scenarios::error::{OriginCertificateError, ScenarioError};
use crate::http_scenarios::run::DEADLINE;

#[path = "tls_front/tests.rs"]
mod tests;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Mode {
    Direct,
    Runway,
}

const RUNWAY_HOST: &str = "api.dev.runwayml.com";
const HEADER_LIMIT: usize = 32 * 1024;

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
    pub(super) mode: Mode,
    pub(crate) base_url: String,
    pub(crate) ca_file: NamedTempFile,
    stop: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<io::Result<()>>>,
}

impl TlsFront {
    pub(super) fn start(origin: SocketAddr, mode: Mode) -> Result<Self, ScenarioError> {
        let (name, scheme) = match mode {
            Mode::Direct => ("127.0.0.1", "https"),
            Mode::Runway => (RUNWAY_HOST, "http"),
        };
        let (config, ca_pem) = origin_certificate(name).map_err(ScenarioError::TlsOrigin)?;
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
            .spawn(move || runtime.block_on(relay(listener, acceptor, origin, mode, stopped)))
            .map_err(ScenarioError::Io)?;
        Ok(Self {
            mode,
            base_url: format!("{scheme}://{address}"),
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
    mode: Mode,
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
            connections.spawn(timeout(
                DEADLINE,
                serve(stream, acceptor.clone(), origin, mode),
            ));
        }
    }
    connections.shutdown().await;
    Ok(())
}

async fn serve(
    stream: TcpStream,
    tls: TlsAcceptor,
    origin: SocketAddr,
    mode: Mode,
) -> io::Result<()> {
    match mode {
        Mode::Direct => forward(stream, tls, origin).await,
        Mode::Runway => {
            let upgraded = timeout(HANDSHAKE_DEADLINE, runway_tunnel(stream)).await??;
            forward(upgraded, tls, origin).await
        }
    }
}

// the TLS bytes end here and the plain request goes to the mock unchanged, so the mock records it as usual
async fn forward<Socket>(
    stream: Socket,
    acceptor: TlsAcceptor,
    origin: SocketAddr,
) -> io::Result<()>
where
    Socket: AsyncRead + AsyncWrite + Unpin + Send,
{
    let mut tls = timeout(HANDSHAKE_DEADLINE, acceptor.accept(stream))
        .await
        .map_err(io::Error::from)??;
    let mut plain = TcpStream::connect(origin).await?;
    copy_bidirectional(&mut tls, &mut plain).await?;
    Ok(())
}

// Only this fixed HTTPS origin may reach the local mock. The fixture never connects to the requested host.
async fn runway_tunnel(stream: TcpStream) -> io::Result<TokioIo<Upgraded>> {
    let (sender, mut receiver) = mpsc::channel(1);
    let handshake = service_fn(move |request: Request<Incoming>| {
        let target = request.uri();
        let allowed = request.method() == Method::CONNECT
            && target.host() == Some(RUNWAY_HOST)
            && target.port_u16() == Some(443);
        let mut response = Response::new(Body::empty());
        if !allowed || sender.try_send(upgrade::on(request)).is_err() {
            *response.status_mut() = StatusCode::FORBIDDEN;
        }
        ready(Ok::<_, io::Error>(response))
    });
    Builder::new()
        .max_header_size(HEADER_LIMIT)
        .serve_connection(TokioIo::new(stream), handshake)
        .with_upgrades()
        .await
        .map_err(io::Error::other)?;
    let upgrade = receiver.try_recv().map_err(io::Error::other)?;
    let socket = upgrade.await.map_err(io::Error::other)?;
    Ok(TokioIo::new(socket))
}
