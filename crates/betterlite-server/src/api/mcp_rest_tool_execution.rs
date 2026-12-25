pub mod direct;
pub mod failure;
pub mod fields;
pub mod flow;
pub mod logging;
pub mod ports;
pub mod relay;
pub mod stamp;
pub mod virtual_tool;

mod tests;

use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::extract::connect_info::ConnectInfo;
use axum::extract::{Extension, OriginalUri, Request, State};
use axum::response::Response;
use axum::routing::post;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_auth::trusted_network::settings::TrustedNetworkSettings;
use betterlite_mcp::registry::servers::SharedRegistry;

use crate::auth::auth_identity::AuthContext;
use crate::auth::body_buffering::{BufferError, max_body_bytes, read_body};
use crate::auth::failures::{body_too_large_response, unreadable_body_response};
use crate::error_body::unauthenticated;
use crate::pre_call::step_port::PreCall;
use crate::request_host::RequestHost;

use self::flow::{CallToolRequest, call_tool_rest_api};
use self::ports::{ToolCallDeps, ToolCallLogs};

pub const TOOLS_CALL_PATH: &str = "/mcp-rest/tools/call";

pub struct ToolCallState<P, L> {
    pub ports: Arc<P>,
    pub logs: Arc<L>,
    pub pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub registry: SharedRegistry,
    pub network: TrustedNetworkSettings,
}

pub fn mount<P, L>(state: ToolCallState<P, L>) -> Router
where
    P: ToolCallDeps + 'static,
    L: ToolCallLogs + 'static,
{
    Router::new()
        .route(TOOLS_CALL_PATH, post(handler::<P, L>))
        .with_state(Arc::new(state))
}

async fn handler<P, L>(
    State(state): State<Arc<ToolCallState<P, L>>>,
    context: Option<Extension<AuthContext>>,
    OriginalUri(original): OriginalUri,
    request: Request,
) -> Response
where
    P: ToolCallDeps,
    L: ToolCallLogs,
{
    let limit = max_body_bytes(&request);
    let (parts, body) = request.into_parts();
    let base_url = RequestHost::read(&parts.uri, &parts.headers).base_url("");
    let peer = parts
        .extensions
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip().to_string());
    let pairs: Vec<(&[u8], &[u8])> = parts
        .headers
        .iter()
        .map(|(name, value)| (name.as_str().as_bytes(), value.as_bytes()))
        .collect();
    let Some(key) = context.and_then(|Extension(identity)| identity.principal.source_key.0) else {
        return unauthenticated();
    };
    let bytes = match read_body(body, limit).await {
        Ok(bytes) => bytes,
        Err(BufferError::TooLarge { observed }) => return body_too_large_response(observed, limit),
        Err(BufferError::Unreadable(_error)) => return unreadable_body_response(),
    };
    let call = CallToolRequest {
        body: &bytes,
        header_pairs: &pairs,
        parts: &parts,
        peer: peer.as_deref(),
        base_url: Some(base_url.as_str()),
        request_path: parts.uri.path(),
        original_path: Some(original.path()),
    };
    call_tool_rest_api(&state, &key, call).await.into_response()
}
