pub mod credentials;
pub mod error;
pub mod registration;
pub mod rewriter;
pub mod upstream;

mod tests;

use std::sync::{Arc, PoisonError, RwLock};

use async_trait::async_trait;
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_models::source::CatalogStore;
use betterlite_router::deployment_identity::spec::DeploymentSpec;
use betterlite_vertex::endpoint_target::region::{DEFAULT_LOCATION, select_region};
use betterlite_vertex::model_policy::capabilities::VertexCapabilityProvider;
use betterlite_vertex::token_refresh::{CredentialRefresh, ensure_access_token};
use http::HeaderMap;
use secrecy::SecretString;

use self::credentials::resolve_live_credentials;
use self::error::VertexLiveError;
use self::rewriter::build_setup_rewriter;
use self::upstream::{live_target, upstream_headers};
use crate::pass_through_credentials::{PassthroughEndpointRouter, VertexPassThroughCredentials};
use crate::passthrough::websocket::WebSocketState;
use crate::passthrough_openai_routes::socket::{ClientSocket, WebSocketArgs, WebSocketRelayPort};
use crate::passthrough_openai_routes::websocket::close_socket;
use crate::vertex_passthrough_auth::auth::{VertexAuthError, configured_credentials};

// B3612 turns the Live setup handling on when the endpoint text holds this path, so it is never the request path
pub const LIVE_ENDPOINT: &str = "/vertex_ai/live";
pub const UNCONFIGURED_CLOSE_REASON: &str = "Vertex AI auth failed: set a use_in_pass_through vertex model, default_vertex_config, or DEFAULT_VERTEXAI_* env";

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct VertexLiveArgs {
    pub model: Option<String>,
    pub vertex_project: Option<String>,
    pub vertex_location: Option<String>,
}

// Router.get_model_list() with no arguments, read again on every setup frame
pub trait LiveModelPort: Send + Sync {
    fn model_list(&self) -> Vec<DeploymentSpec>;
}

// ProxyLogging.post_call_failure_hook with an empty request data object
#[async_trait]
pub trait LiveFailurePort: Send + Sync {
    async fn post_call_failure(&self, auth: &UserAPIKeyAuth, error_text: &str);
}

// LiteLLM keeps one module-level VertexBase for this route, so the token state is built once and shared
pub struct VertexLiveDeps {
    pub credentials: Arc<RwLock<PassthroughEndpointRouter>>,
    pub tokens: Arc<CredentialRefresh>,
    // litellm.model_cost is read on each call, so a cost map reload reaches the region lookup
    pub model_cost: Arc<CatalogStore>,
    pub relay: Arc<dyn WebSocketRelayPort>,
    pub models: Option<Arc<dyn LiveModelPort>>,
    pub failures: Arc<dyn LiveFailurePort>,
}

struct LiveAccess {
    location: String,
    token: SecretString,
    project: String,
}

pub async fn vertex_live_route(
    deps: &VertexLiveDeps,
    args: &VertexLiveArgs,
    socket: &dyn ClientSocket,
    auth: &UserAPIKeyAuth,
) -> Result<(), VertexLiveError> {
    if let Err(error) = socket.accept().await {
        tracing::warn!(%error.message, "the Vertex Live websocket could not be accepted");
        return Ok(());
    }
    let client_headers = socket.headers();
    let record = resolve_live_credentials(&deps.credentials, args).await?;
    let access = match live_access(deps, args, record.as_ref()).await {
        Ok(access) => access,
        Err(error) => {
            report_auth_failure(deps, socket, auth, &error).await;
            return Ok(());
        }
    };
    let relay_args = live_relay_args(deps, access, &client_headers)?;
    deps.relay.relay(&relay_args, socket, auth).await;
    Ok(())
}

fn live_relay_args(
    deps: &VertexLiveDeps,
    access: LiveAccess,
    client_headers: &HeaderMap,
) -> Result<WebSocketArgs, VertexLiveError> {
    let target = live_target(&access.location)?;
    let custom_headers = upstream_headers(&access.token, &access.project, client_headers);
    let providers = Arc::clone(
        &deps
            .credentials
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .resolve_provider,
    );
    let models = deps.models.as_ref().map(Arc::clone);
    let rewriter = build_setup_rewriter(access.project, access.location, models, providers);
    Ok(WebSocketArgs {
        target,
        custom_headers,
        forward_headers: false,
        endpoint: Some(LIVE_ENDPOINT.to_owned()),
        cost_per_request: None,
        accept_websocket: false,
        setup_model_rewriter: Some(rewriter),
    })
}

// LiteLLM's `or` merge: an empty query value falls through to the record, and only the region and token sit in its try block
async fn live_access(
    deps: &VertexLiveDeps,
    args: &VertexLiveArgs,
    record: Option<&VertexPassThroughCredentials>,
) -> Result<LiveAccess, VertexAuthError> {
    let project = args
        .vertex_project
        .as_deref()
        .filter(|named| !named.is_empty())
        .or_else(|| record?.vertex_project.as_deref());
    let configured = args
        .vertex_location
        .as_deref()
        .filter(|named| !named.is_empty())
        .or_else(|| record?.vertex_location.as_deref());
    let base = configured
        .filter(|named| !named.is_empty())
        .unwrap_or(DEFAULT_LOCATION);
    let location = args
        .model
        .as_deref()
        .filter(|named| !named.is_empty())
        .map_or_else(
            || base.to_owned(),
            |model| select_region(&deps.model_cost.load().catalog, model, Some(base)).region,
        );
    let credentials =
        configured_credentials(record.and_then(|found| found.vertex_credentials.as_ref()))?;
    let access = ensure_access_token(
        VertexCapabilityProvider::VertexAiBeta,
        deps.tokens
            .get_access_token_async(credentials.as_ref(), project),
    )
    .await?;
    Ok(LiveAccess {
        location,
        token: access.token,
        project: access.project,
    })
}

async fn report_auth_failure(
    deps: &VertexLiveDeps,
    socket: &dyn ClientSocket,
    auth: &UserAPIKeyAuth,
    error: &VertexAuthError,
) {
    let error_text = error.to_string();
    tracing::error!(
        error = %error_text,
        "Failed to prepare Vertex AI credentials for live passthrough"
    );
    deps.failures.post_call_failure(auth, &error_text).await;
    if socket.client_state() != WebSocketState::Disconnected {
        close_socket(socket, 1011, UNCONFIGURED_CLOSE_REASON).await;
    }
}
