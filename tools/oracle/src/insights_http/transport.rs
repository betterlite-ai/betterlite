#![cfg(test)]

use std::collections::BTreeMap;
use std::future::{Ready, ready};
use std::io::Write as _;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use futures_util::future::{Either, select};
use http::uri::Authority;
use http::{Method, Request, Response, StatusCode};
use http_body_util::Empty;
use hyper::body::Incoming;
use hyper::server::conn::http1::Builder;
use hyper::service::service_fn;
use hyper::upgrade::{self, OnUpgrade, Upgraded};
use hyper_util::rt::TokioIo;
use rcgen::{CertificateParams, ExtendedKeyUsagePurpose, KeyPair};
use rustls::ServerConfig;
use rustls::crypto::aws_lc_rs;
use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
use tempfile::NamedTempFile;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, mpsc, oneshot};
use tokio::task::JoinSet;
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::server::TlsStream;

use super::error::InsightsHttpError;
use super::origin::{Exchanges, answer_origin};

pub(crate) const HOST: &str = "api.anthropic.com";
pub(crate) const ORIGIN: &str = "api.anthropic.com:443";
pub(crate) const HEADER_LIMIT: usize = 0x8000;
pub(crate) const CONNECTION_LIMIT: usize = 16;
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(5);

pub(crate) struct AnthropicFixture {
    pub(crate) address: SocketAddr,
    pub(crate) ca_file: NamedTempFile,
    pub(crate) exchanges: Arc<Mutex<Exchanges>>,
    pub(crate) shutdown: oneshot::Sender<()>,
    pub(crate) tasks: JoinSet<Result<(), InsightsHttpError>>,
}

impl AnthropicFixture {
    pub(crate) async fn start() -> Result<Self, InsightsHttpError> {
        let (config, ca_pem) = origin_certificate()?;
        let mut ca_file = NamedTempFile::new().map_err(InsightsHttpError::Io)?;
        ca_file
            .write_all(ca_pem.as_bytes())
            .map_err(InsightsHttpError::Io)?;
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .map_err(InsightsHttpError::Io)?;
        let address = listener.local_addr().map_err(InsightsHttpError::Io)?;
        let exchanges = Arc::new(Mutex::new(Exchanges::default()));
        let (shutdown, stopped) = oneshot::channel();
        let mut tasks = JoinSet::new();
        tasks.spawn(accept_tunnels(
            listener,
            TlsAcceptor::from(Arc::new(config)),
            Arc::clone(&exchanges),
            stopped,
        ));
        Ok(Self {
            address,
            ca_file,
            exchanges,
            shutdown,
            tasks,
        })
    }

    // a gateway child reaches Anthropic through the fixture and trusts its certificate with these
    pub(crate) fn environment(&self) -> Result<BTreeMap<String, String>, InsightsHttpError> {
        let ca_file = self
            .ca_file
            .path()
            .to_str()
            .ok_or(InsightsHttpError::CaPath)?;
        Ok(BTreeMap::from([
            ("HTTPS_PROXY".to_owned(), format!("http://{}", self.address)),
            ("NO_PROXY".to_owned(), "127.0.0.1,localhost".to_owned()),
            ("SSL_CERT_FILE".to_owned(), ca_file.to_owned()),
        ]))
    }

    pub(crate) async fn stop(self) -> Result<(), InsightsHttpError> {
        let Self {
            shutdown,
            mut tasks,
            ..
        } = self;
        // a dropped sender wakes the accept loop, which then drains every open tunnel
        drop(shutdown);
        while let Some(joined) = tasks.join_next().await {
            joined.map_err(InsightsHttpError::Join)??;
        }
        Ok(())
    }
}

fn origin_certificate() -> Result<(ServerConfig, String), InsightsHttpError> {
    let key_pair = KeyPair::generate().map_err(InsightsHttpError::Certificate)?;
    let mut params =
        CertificateParams::new(vec![HOST.to_owned()]).map_err(InsightsHttpError::Certificate)?;
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    // the leaf is its own trust anchor, so Python 3.13's strict check needs no authority key id
    let certificate = params
        .self_signed(&key_pair)
        .map_err(InsightsHttpError::Certificate)?;
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pair.serialize_der()));
    let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(InsightsHttpError::Tls)?
        .with_no_client_auth()
        .with_single_cert(vec![certificate.der().clone()], key)
        .map_err(InsightsHttpError::Tls)?;
    Ok((config, certificate.pem()))
}

async fn accept_tunnels(
    listener: TcpListener,
    acceptor: TlsAcceptor,
    exchanges: Arc<Mutex<Exchanges>>,
    mut stopped: oneshot::Receiver<()>,
) -> Result<(), InsightsHttpError> {
    let permits = Arc::new(Semaphore::new(CONNECTION_LIMIT));
    let mut connections = JoinSet::new();
    loop {
        let stream = match select(pin!(listener.accept()), &mut stopped).await {
            Either::Left((accepted, _)) => accepted.map_err(InsightsHttpError::Io)?.0,
            Either::Right(_) => break,
        };
        // finished tunnels leave the set here, so it never holds more than the open ones
        while connections.try_join_next().is_some() {}
        // a socket past the limit is closed at once instead of waiting for a free slot
        let Ok(permit) = Arc::clone(&permits).try_acquire_owned() else {
            continue;
        };
        let tunnel = serve_tunnel(stream, acceptor.clone(), Arc::clone(&exchanges));
        connections.spawn(async move {
            let served = tunnel.await;
            drop(permit);
            served
        });
    }
    connections.shutdown().await;
    Ok(())
}

async fn serve_tunnel(
    stream: TcpStream,
    acceptor: TlsAcceptor,
    exchanges: Arc<Mutex<Exchanges>>,
) -> Result<(), InsightsHttpError> {
    let opened = timeout(HANDSHAKE_DEADLINE, open_tunnel(stream, &acceptor))
        .await
        .map_err(InsightsHttpError::Deadline)??;
    let Some(tls) = opened else {
        return Ok(());
    };
    let mut origin = Builder::new();
    origin.max_header_size(HEADER_LIMIT);
    origin
        .serve_connection(
            TokioIo::new(tls),
            service_fn(move |request| answer_origin(request, Arc::clone(&exchanges))),
        )
        .await
        .map_err(InsightsHttpError::Http)
}

// hyper reads the CONNECT request and hands over the socket, so no tunnel bytes are parsed here
async fn open_tunnel(
    stream: TcpStream,
    acceptor: &TlsAcceptor,
) -> Result<Option<TlsStream<TokioIo<Upgraded>>>, InsightsHttpError> {
    let (upgrades, mut granted) = mpsc::channel(1);
    let mut proxy = Builder::new();
    proxy.max_header_size(HEADER_LIMIT);
    proxy
        .serve_connection(
            TokioIo::new(stream),
            service_fn(move |request| answer_connect(request, &upgrades)),
        )
        .with_upgrades()
        .await
        .map_err(InsightsHttpError::Http)?;
    let Ok(upgrade) = granted.try_recv() else {
        return Ok(None);
    };
    let upgraded = upgrade.await.map_err(InsightsHttpError::Http)?;
    let tls = acceptor
        .accept(TokioIo::new(upgraded))
        .await
        .map_err(InsightsHttpError::Io)?;
    Ok(Some(tls))
}

fn answer_connect(
    request: Request<Incoming>,
    upgrades: &mpsc::Sender<OnUpgrade>,
) -> Ready<Result<Response<Empty<Bytes>>, http::Error>> {
    let origin = *request.method() == Method::CONNECT
        && request.uri().authority().map(Authority::as_str) == Some(ORIGIN);
    let upgrade = upgrade::on(request);
    // the channel holds one upgrade, the most one socket can carry
    let status = if origin && upgrades.try_send(upgrade).is_ok() {
        StatusCode::OK
    } else {
        StatusCode::FORBIDDEN
    };
    ready(Response::builder().status(status).body(Empty::new()))
}
