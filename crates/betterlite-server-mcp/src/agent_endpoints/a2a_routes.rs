pub mod card;
pub mod dispatch;
pub mod error;
pub mod forward;
pub mod headers;
pub mod ports;
pub mod prepare;
pub mod request;
pub mod served;
pub mod stream_hooks;
pub mod streams;
mod tests;

use std::sync::Arc;

use axum::body::to_bytes;
use axum::extract::{Extension, Path, Request, State};
use axum::http::StatusCode;
use axum::http::request::Parts;
use axum::response::{IntoResponse as _, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use betterlite_auth::resolved_key::auth::UserAPIKeyAuth;
use betterlite_core::agents::json::AgentJson;
use betterlite_error::envelope::DetailBody;
use betterlite_http::proxy::ProxiedClient;
use betterlite_http::user_url::validate::{SystemResolver, UrlValidator};
use betterlite_openai::openai_base_config::Object as JsonMap;
use betterlite_proxy::agent_endpoints::a2a_forwarding::backend_auth::{AppAuth, HopAuth};
use betterlite_proxy::agent_endpoints::a2a_forwarding::error::BackendAuthError;
use betterlite_proxy::agent_endpoints::a2a_stream::ports::UpstreamAgentStream;
use betterlite_server_base::auth_context::AuthContext;
use betterlite_server_base::custom_url::CustomUrls;
use betterlite_server_base::error_body::unauthenticated;
use betterlite_server_management::management_effects::wrapper::default_management_auth;
use betterlite_server_management::pre_call::step_port::PreCall;
use betterlite_server_management::shared_stream::generator::SharedStreamGenerator;
use betterlite_server_management::sse_data_generator::types::StreamHooks;

use self::error::{Halt, InvokeError, failure_response};
use self::ports::{AgentFinder, AgentGate, AgentSend, FailureHook, SuccessHook};

pub const CARD_PATH: &str = "/a2a/{agent_id}/.well-known/agent-card.json";
pub const LEGACY_CARD_PATH: &str = "/a2a/{agent_id}/.well-known/agent.json";
pub const INVOKE_PATH: &str = "/a2a/{agent_id}";
pub const SEND_PATH: &str = "/a2a/{agent_id}/message/send";
pub const V1_SEND_PATH: &str = "/v1/a2a/{agent_id}/message/send";
pub const TAGS: [&str; 1] = ["[beta] A2A Agents"];

// FastAPI reads the whole body for request.json(); this bounds what one A2A call may send
const MAX_BODY_BYTES: usize = 0x0100_0000;

// The collaborators resolve_backend_auth and B4789's relays take by type, named once so the state has one parameter
pub trait A2aServices: Send + Sync + 'static {
    type Upstream: UpstreamAgentStream + Send + Sync;
    type App: AppAuth + Send;
    type Hop: HopAuth + Send;
    type Hooks: StreamHooks<UserAPIKeyAuth> + 'static;
}

pub type AuthFailure<P> = BackendAuthError<
    <<P as A2aServices>::App as AppAuth>::Failure,
    <<P as A2aServices>::Hop as HopAuth>::Failure,
>;

pub type Failure<P> = InvokeError<AuthFailure<P>>;

// LiteLLM reads these from module globals; B8648 builds them once at mount
pub struct A2aRouteState<P: A2aServices> {
    pub agents: Arc<dyn AgentFinder>,
    pub access: Arc<dyn AgentGate>,
    pub pre_call: Arc<dyn PreCall<UserAPIKeyAuth>>,
    pub send: Arc<dyn AgentSend>,
    pub client: ProxiedClient,
    pub upstream: P::Upstream,
    pub app_auth: P::App,
    pub hop_auth: P::Hop,
    pub custom_urls: CustomUrls,
    pub success: Arc<dyn SuccessHook>,
    pub failure: Arc<dyn FailureHook>,
    pub generator: Arc<SharedStreamGenerator<UserAPIKeyAuth, P::Hooks>>,
    pub push_urls: UrlValidator<SystemResolver>,
    pub version: String,
    // litellm.sse_keepalive_ping_interval_seconds; both stream relays read it
    pub keepalive_seconds: Option<f64>,
}

// One invoke request as the stages see it; data is LiteLLM's request_data, the body until the pre-call step returns
pub struct Invocation {
    pub agent_id: String,
    pub key: UserAPIKeyAuth,
    pub parts: Parts,
    pub data: JsonMap,
    pub body_id: AgentJson,
}

pub fn routes<P>(state: A2aRouteState<P>) -> Router
where
    P: A2aServices,
{
    Router::new()
        .route(CARD_PATH, get(get_agent_card::<P>))
        .route(LEGACY_CARD_PATH, get(get_agent_card::<P>))
        .route(INVOKE_PATH, post(invoke_agent_a2a::<P>))
        .route(SEND_PATH, post(invoke_agent_a2a::<P>))
        .route(V1_SEND_PATH, post(invoke_agent_a2a::<P>))
        .with_state(Arc::new(state))
}

// the key check runs in the mount's layer, so a request without its auth context answers 401
fn caller_key(caller: Option<Extension<AuthContext>>) -> Result<UserAPIKeyAuth, Box<Response>> {
    let Some(Extension(context)) = caller else {
        return Err(Box::new(unauthenticated()));
    };
    default_management_auth(context.principal.source_key.0.as_ref()).map_err(|error| {
        let detail = AgentJson::String(error.to_string());
        let response = (
            StatusCode::INTERNAL_SERVER_ERROR,
            Json(DetailBody { detail }),
        );
        Box::new(response.into_response())
    })
}

async fn get_agent_card<P>(
    State(state): State<Arc<A2aRouteState<P>>>,
    Path(agent_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Response
where
    P: A2aServices,
{
    let (parts, _body) = request.into_parts();
    match caller_key(caller) {
        Ok(key) => card::agent_card(&state, &agent_id, &key, &parts).await,
        Err(refused) => *refused,
    }
}

async fn invoke_agent_a2a<P>(
    State(state): State<Arc<A2aRouteState<P>>>,
    Path(agent_id): Path<String>,
    caller: Option<Extension<AuthContext>>,
    request: Request,
) -> Response
where
    P: A2aServices,
{
    let key = match caller_key(caller) {
        Ok(key) => key,
        Err(refused) => return *refused,
    };
    let (parts, body) = request.into_parts();
    let mut call = Invocation {
        agent_id,
        key,
        parts,
        data: JsonMap::new(),
        body_id: AgentJson::Null,
    };
    let outcome = match to_bytes(body, MAX_BODY_BYTES).await {
        Ok(bytes) => Box::pin(dispatch::invoke(&state, &mut call, &bytes)).await,
        Err(source) => Err(Halt::Failed(InvokeError::Read(source))),
    };
    match outcome {
        Ok(answer) => answer,
        Err(Halt::Answer(answer)) => *answer,
        Err(Halt::Failed(error)) => {
            let hook = state.failure.as_ref();
            failure_response(hook, &call.key, &mut call.data, &call.body_id, error).await
        }
    }
}
