mod tests;

use super::McpOauth;
use crate::auth::{
    body_buffering::{BufferError, max_body_bytes, read_body},
    failures::{body_too_large_response, unreadable_body_response},
};
use axum::{
    Router,
    body::{Body, Bytes},
    extract::{ConnectInfo, Request, State},
    http::{Method, StatusCode},
    middleware::{Next, from_fn_with_state},
    response::{IntoResponse as _, Response},
};
use betterlite_auth::trusted_network::request::{NetworkRequest, is_request_from_trusted_proxy};
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_mcp::oauth_resource::base_url::{RequestOrigin, get_request_base_url};
use betterlite_server_base::middleware::request_root_paths::get_request_root_path;
use betterlite_server_base::request_host::RequestHost;
use betterlite_server_mcp::mcp::{auth_flows::RequestBase, oauth_routes::ports::RequestParts};
use opentelemetry::{Context, context::FutureExt as _};
use std::net::SocketAddr;
use std::sync::{Arc, PoisonError, Weak};
use tokio::time::{Duration, timeout};

// The token authorizer needs the request layer to see the caller's team and trusted origin.
pub fn take_router(oauth: &McpOauth) -> Option<Router> {
    let server = {
        let mut slot = oauth.root.lock().unwrap_or_else(PoisonError::into_inner);
        slot.take()?
    };
    let context = from_fn_with_state(Arc::clone(&oauth.base), with_request_context);
    Some(server.router().layer(context))
}

pub struct Facts {
    pub(super) request: Request<Bytes>,
    pub(super) base_url: String,
}

pub type Current = fn() -> Option<Arc<Facts>>;

pub(super) fn current() -> Option<Arc<Facts>> {
    Context::map_current(|context| {
        let request = context.get::<Weak<Facts>>()?;
        request.upgrade()
    })
}

pub struct Base {
    pub(super) network: Arc<TrustedNetworkSettings>,
    pub(super) proxy: String,
    pub(super) scalar_root: String,
    pub(super) current: Current,
}
impl Base {
    fn resolve(&self, request: &Request) -> String {
        let headers = request.headers();
        let host = RequestHost::read(request.uri(), headers);
        let root = get_request_root_path(request.extensions(), &self.scalar_root);
        let direct = host.base_url(&root);
        let client = request.extensions().get::<ConnectInfo<SocketAddr>>();
        let peer = client.map(|info| info.0.ip().to_string());
        let header = |name: &str| headers.get(name)?.to_str().ok();
        let network = NetworkRequest {
            peer: peer.as_deref(),
            x_forwarded_for: header("x-forwarded-for"),
            x_forwarded_proto: header("x-forwarded-proto"),
            host: Some(host.authority),
            scheme: host.scheme,
        };
        let origin = RequestOrigin {
            base_url: &direct,
            x_forwarded_proto: network.x_forwarded_proto,
            x_forwarded_host: header("x-forwarded-host"),
            x_forwarded_port: header("x-forwarded-port"),
            from_trusted_proxy: is_request_from_trusted_proxy(&network, &self.network),
        };
        get_request_base_url(&self.proxy, &origin)
            .unwrap_or_else(|_error| direct.trim_end_matches('/').to_owned())
    }
}

// B7321 stores a single exchange context. Bind the current request only while its future is polled.
pub async fn with_request_context(
    State(base): State<Arc<Base>>,
    request: Request,
    next: Next,
) -> Response {
    let base_url = base.resolve(&request);
    let limit = max_body_bytes(&request);
    let (parts, stream) = request.into_parts();
    let discovery = matches!(parts.method, Method::GET | Method::HEAD)
        && parts.uri.path().starts_with("/.well-known/");
    let (bytes, body) = if discovery {
        (Bytes::new(), stream)
    } else {
        let read = timeout(Duration::from_secs(30), read_body(stream, limit));
        match read.await {
            Ok(Ok(bytes)) => (bytes.clone(), Body::from(bytes)),
            Ok(Err(BufferError::TooLarge { observed })) => {
                return body_too_large_response(observed, limit);
            }
            Ok(Err(BufferError::Unreadable(_))) => return unreadable_body_response(),
            Err(_) => return StatusCode::REQUEST_TIMEOUT.into_response(),
        }
    };
    let facts = Arc::new(Facts {
        request: Request::from_parts(parts.clone(), bytes),
        base_url,
    });
    // Context copies retained by tracing must never extend the life of credentials.
    let context = Context::current_with_value(Arc::downgrade(&facts));
    let handler = next.run(Request::from_parts(parts, body));
    handler.with_context(context).await
}
impl RequestBase for Base {
    fn request_base_url(&self, request: &RequestParts) -> String {
        if let Some(facts) = (self.current)() {
            return facts.base_url.clone();
        }
        // Direct port calls have no transport peer and cannot trust forwarding headers.
        if self.proxy.is_empty() {
            let host = RequestHost::read(&request.uri, &request.headers);
            let base = host.base_url(&self.scalar_root);
            base.trim_end_matches('/').to_owned()
        } else {
            self.proxy.clone()
        }
    }
}
