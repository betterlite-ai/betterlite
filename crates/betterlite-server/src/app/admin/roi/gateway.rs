use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, PoisonError, RwLock, Weak};

use axum::Router;
use axum::body::{Body, to_bytes};
use axum::extract::ConnectInfo;
use betterlite_http::proxy::outbound::OutboundRequest;
use betterlite_http::proxy::transport_error::TransportError;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use tower::ServiceExt as _;

use crate::roi_github::transport::Transport;

// the routes answer whole bodies, so an in-process answer fails to read only past this size
const ANSWER_LIMIT: usize = 0x0400_0000;

// the client address LiteLLM's httpx.ASGITransport gives the requests it sends into its own app
const ASGI_CLIENT: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 123);

// the application server launch serves, held weakly, since the routes inside it hold this slot
#[derive(Default)]
pub struct GatewayApp {
    served: RwLock<Weak<Router>>,
}

impl GatewayApp {
    pub fn install(&self, app: &Arc<Router>) {
        let mut served = self.served.write().unwrap_or_else(PoisonError::into_inner);
        *served = Arc::downgrade(app);
        drop(served);
    }

    fn current(&self) -> Option<Arc<Router>> {
        let served = self.served.read().unwrap_or_else(PoisonError::into_inner);
        let app = served.upgrade();
        drop(served);
        app
    }
}

// httpx.ASGITransport(app): the estimator's calls reach this proxy's own routes without a socket
#[derive(Clone)]
pub(super) struct GatewayTransport {
    pub(super) app: Arc<GatewayApp>,
}

impl Transport for GatewayTransport {
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        let Some(app) = self.app.current() else {
            return Err(TransportError::Closed);
        };
        let mut target = request.into_http()?.map(Body::from);
        target.extensions_mut().insert(ConnectInfo(ASGI_CLIENT));
        let Ok(answer) = Router::clone(&app).oneshot(target).await;
        let (parts, body) = answer.into_parts();
        let bytes = to_bytes(body, ANSWER_LIMIT).await.map_err(|_too_large| {
            TransportError::BodyTooLarge {
                limit: ANSWER_LIMIT,
            }
        })?;
        Ok(UpstreamResponse {
            status: parts.status.as_u16(),
            headers: parts.headers,
            body: bytes.to_vec(),
        })
    }
}

// LiteLLM's two clients: the estimator gateway stays in process, GitHub goes out through the proxy's client
#[derive(Clone)]
pub(super) enum RoiTransport {
    Gateway(GatewayTransport),
    // boxed so the two variants stay one pointer wide
    Outbound(Box<ProxiedClient>),
}

impl Transport for RoiTransport {
    async fn send(&self, request: OutboundRequest) -> Result<UpstreamResponse, TransportError> {
        match self {
            Self::Gateway(gateway) => <GatewayTransport as Transport>::send(gateway, request).await,
            Self::Outbound(client) => <ProxiedClient as Transport>::send(client, request).await,
        }
    }
}
