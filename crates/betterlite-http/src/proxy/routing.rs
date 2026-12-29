use std::sync::Arc;
use std::{io, ptr};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use betterlite_config::proxy::bypass::{httpx_settings, uses_tls};
use betterlite_config::proxy::{ProxyPolicy, ProxyRoute, ProxyServer};
use betterlite_config::tls::Verification;
use bytes::Bytes;
use futures_util::{TryFutureExt as _, stream};
use http::header::{ACCEPT, HOST, PROXY_AUTHORIZATION};
use http::uri::Authority;
use http::{HeaderMap, HeaderValue, Request, StatusCode, Uri};
use http_body_util::BodyExt as _;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use reqwest::{Body, ClientBuilder, Proxy, Response, Url};
use rustls::pki_types::{InvalidDnsNameError, ServerName};
use secrecy::ExposeSecret as _;
use tokio::net::TcpStream;
use tokio::task::JoinError;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_tungstenite::MaybeTlsStream;
use tower::{ServiceExt as _, service_fn};
use tower_http::decompression::Decompression;

use super::limits::check_headers;
use super::outbound::OutboundRequest;
use super::transport_error::TransportError;
use super::{ProxiedClient, StreamResponse, UpstreamResponse};
use crate::error::HttpError;
use crate::tls::{TlsError, websocket_client_config};

#[derive(Clone, Copy)]
pub(super) enum Follow {
    Redirects,
    Never,
}

fn forward_proxy(
    policy: &Arc<ProxyPolicy>,
    server: &Arc<ProxyServer>,
    mount: &str,
    scheme: &'static str,
) -> Proxy {
    let secure = uses_tls(policy, mount);
    let protocol = if secure { "https" } else { "http" };
    let target = format!("{protocol}://{}:{}", server.host, server.port);
    let routing = Arc::clone(policy);
    let chosen = Arc::clone(server);
    let mut proxy = Proxy::custom(move |url| match routing.route(url) {
        Some(ProxyRoute::Forward(found)) if Arc::ptr_eq(found, &chosen) => {
            (url.scheme() == scheme).then(|| target.clone())
        }
        Some(
            ProxyRoute::Forward(_) | ProxyRoute::Unsupported { .. } | ProxyRoute::Invalid { .. },
        )
        | None => None,
    });
    if scheme == "https" && httpx_settings(policy).is_some() {
        let accept = HeaderValue::from_static("*/*");
        proxy = proxy.headers(HeaderMap::from_iter([(ACCEPT, accept)]));
    }
    match &server.credentials {
        Some(credentials) => {
            proxy.basic_auth(&credentials.username, credentials.password.expose_secret())
        }
        None => proxy,
    }
}

// the policy's forward routes become reqwest proxies, and its warnings are logged once per client
pub(crate) fn with_forward_routes(
    builder: ClientBuilder,
    policy: &Arc<ProxyPolicy>,
) -> ClientBuilder {
    for warning in &policy.warnings {
        tracing::warn!(?warning, "proxy setting ignored");
    }
    let mut configured = builder;
    for (mount, route) in policy.primary.iter().chain(&policy.fallback) {
        if let ProxyRoute::Forward(server) = route {
            // Reqwest also sends proxy headers on forwarded HTTP requests, so split ALL_PROXY by destination.
            for scheme in ["http", "https"] {
                configured = configured.proxy(forward_proxy(policy, server, mount, scheme));
            }
        }
    }
    configured
}

#[derive(Debug, thiserror::Error)]
#[error(transparent)]
enum TunnelError {
    Proxy(#[from] HttpError),
    Transport(#[from] TransportError),
    Tls(#[from] TlsError),
    Task(#[from] JoinError),
    #[error("the tunnel socket failed")]
    Io(#[from] io::Error),
    Http(#[from] hyper::Error),
    Request(#[from] http::Error),
    Host(#[from] InvalidDnsNameError),
    #[error("the proxy rejected CONNECT with HTTP {0}")]
    Rejected(StatusCode),
}

fn exchange_route<'policy>(
    policy: &'policy ProxyPolicy,
    url: &Url,
    deferred: &str,
) -> Result<Option<(bool, &'policy ProxyServer)>, HttpError> {
    let selected = policy.route(url);
    let mut tunnel = None;
    // HTTPX validates every configured mount, including those bypassed for this URL.
    for (mount, route) in &policy.primary {
        let active = selected.is_some_and(|target| ptr::addr_eq(target, route));
        if !active && deferred.split(',').any(|name| name == mount) {
            continue;
        }
        let invalid = || HttpError::InvalidProxyUrl {
            name: mount.clone(),
        };
        let server = match route {
            ProxyRoute::Forward(server) => server,
            ProxyRoute::Invalid { .. } => return Err(invalid()),
            ProxyRoute::Unsupported { scheme } => {
                let protocol = scheme.clone();
                return Err(HttpError::UnsupportedProxyScheme { scheme: protocol });
            }
        };
        if active {
            let host = server.host.as_str();
            let parsed = Url::parse(&format!("http://{host}")).ok();
            if url.scheme() == "http" && parsed.as_ref().and_then(Url::host_str) != Some(host) {
                return Err(invalid());
            }
            tunnel = Some((uses_tls(policy, mount), server.as_ref()));
        }
    }
    Ok(tunnel)
}

impl UpstreamResponse {
    pub async fn from_exchange(
        client: &ProxiedClient,
        request: OutboundRequest,
    ) -> Result<Self, TransportError> {
        let Some((ca_file, _, deferred)) = httpx_settings(&client.policy) else {
            return client.send_buffered(request).await;
        };
        let deadline = request.deadline;
        let exchange = async move {
            let route = exchange_route(&client.policy, &request.url, deferred)?;
            if client.network_mock || request.url.scheme() != "https" {
                return Ok(client.send_buffered(request).await?);
            }
            https_exchange(client, request, route, ca_file).await
        };
        let source = match timeout(deadline, Box::pin(exchange)).await {
            Ok(Ok(response)) => return Ok(response),
            Ok(Err(TunnelError::Transport(error))) => return Err(error),
            Ok(Err(error)) => error,
            Err(elapsed) => TunnelError::Io(io::Error::from(elapsed)),
        };
        // TransportError carries reqwest errors. Its public stream adapter preserves the typed source.
        let failed = Body::wrap_stream(stream::once(async { Err::<Bytes, _>(source) }));
        match failed.collect().await {
            Err(error) if error.is_timeout() => Err(TransportError::Deadline(error)),
            Err(error) => Err(TransportError::Connect(error)),
            Ok(_) => Err(TransportError::Closed),
        }
    }
}

fn exchange_http1() -> http1::Builder {
    let mut builder = http1::Builder::new();
    // Even an empty HTTP/1 field takes four wire bytes in a 64 KiB head.
    builder.max_headers(0x4000);
    builder
}

async fn https_exchange(
    client: &ProxiedClient,
    request: OutboundRequest,
    route: Option<(bool, &ProxyServer)>,
    ca_file: Option<&str>,
) -> Result<UpstreamResponse, TunnelError> {
    let host = request.url.host_str().unwrap_or_default();
    let authority = format!("{host}:{}", request.url.port().unwrap_or(443));
    let origin = ServerName::try_from(host.trim_matches(['[', ']']).to_owned())?;
    let (built, lease) = client.lease(request)?;
    let mut post = Request::<Body>::try_from(built).map_err(TransportError::Build)?;
    let trust = ca_file
        .map(str::to_owned)
        .map_or(Verification::Enabled, Verification::CaFile);
    let mut config = client
        .tracker
        .spawn_blocking(move || websocket_client_config(&trust))
        .await??;
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let tls = TlsConnector::from(Arc::new(config));
    let limit = client.limits.header_bytes;
    let connected = match route {
        Some((secure, server)) => open_tunnel(&tls, secure, &authority, server, limit).await?,
        None => MaybeTlsStream::Plain(TcpStream::connect(authority).await?),
    };
    let socket = tls.connect(origin, connected).await?;
    let (mut sender, driver) = exchange_http1().handshake(TokioIo::new(socket)).await?;
    let service = service_fn(move |outbound| sender.send_request(outbound));
    let name = post.uri().authority().map_or("", Authority::as_str);
    let header = HeaderValue::try_from(name).map_err(http::Error::from)?;
    post.headers_mut().insert(HOST, header);
    let path = post.uri().path_and_query().cloned();
    *post.uri_mut() = path.map(Uri::from).unwrap_or_default();
    let receive = async move {
        let reply = Decompression::new(service).oneshot(post).await?;
        check_headers(reply.headers(), limit).map_err(TransportError::from)?;
        let response = Response::from(reply.map(Body::wrap));
        StreamResponse { response, lease }
            .buffered(client.limits.body_bytes)
            .await
            .map_err(TunnelError::from)
    };
    let connection = driver.without_shutdown().map_err(TunnelError::from);
    let (result, _) = tokio::try_join!(receive, connection)?;
    Ok(result)
}

async fn open_tunnel(
    tls: &TlsConnector,
    secure: bool,
    authority: &str,
    server: &ProxyServer,
    limit: usize,
) -> Result<MaybeTlsStream<TcpStream>, TunnelError> {
    let host = server.host.trim_matches(['[', ']']);
    let tcp = TcpStream::connect((host, server.port)).await?;
    let socket = if secure {
        let name = ServerName::try_from(host.split('%').next().unwrap_or_default().to_owned())?;
        MaybeTlsStream::Rustls(tls.connect(name, tcp).await?)
    } else {
        MaybeTlsStream::Plain(tcp)
    };
    let mut request = Request::connect(authority)
        .header(HOST, authority)
        .header(ACCEPT, "*/*");
    if let Some(credentials) = &server.credentials {
        let password = credentials.password.expose_secret();
        let mut basic = String::from("Basic ");
        STANDARD.encode_string(format!("{}:{password}", credentials.username), &mut basic);
        let mut value = HeaderValue::try_from(basic).map_err(http::Error::from)?;
        value.set_sensitive(true);
        request = request.header(PROXY_AUTHORIZATION, value);
    }
    let connect = request.body(Body::default())?;
    let (mut sender, driver) = exchange_http1().handshake(TokioIo::new(socket)).await?;
    // Hyper treats 204 as bodyless before checking CONNECT, so take back the socket without shutdown.
    let response = async move {
        let reply = sender.send_request(connect).await?;
        check_headers(reply.headers(), limit).map_err(TransportError::from)?;
        Ok::<_, TunnelError>(reply.status())
    };
    let connection = driver.without_shutdown().map_err(TunnelError::from);
    let (status, parts) = tokio::try_join!(response, connection)?;
    if !status.is_success() {
        return Err(TunnelError::Rejected(status));
    }
    if !parts.read_buf.is_empty() {
        return Err(TunnelError::Io(io::Error::from(io::ErrorKind::InvalidData)));
    }
    Ok(parts.io.into_inner())
}
