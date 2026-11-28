use std::error::Error as StdError;
use std::sync::Arc;

use betterlite_bedrock::realtime_transport::prepare::RealtimeCredentials;
use betterlite_bedrock::realtime_transport::runtime::RealtimeRuntime;
use betterlite_core::api::realtime_backend_transport::session::RealtimeCall;
use betterlite_core::api::realtime_connect::{ConnectionArgs, ConnectionQuery};
use betterlite_core::api::realtime_guardrail_policy::RealtimeGuardrailCallback;
use betterlite_core::api::realtime_session_relay::RealtimeRelay;
use betterlite_core::api::vertex_chirp::target::AccessTokenResolver;
use indexmap::IndexMap;
use secrecy::{ExposeSecret, SecretString};

use super::error::RealtimeSessionError;
use super::{RealtimeConfigs, RealtimeSessionDeps, VertexConfigRequest};

// The provider config's call: its error type is the config's, its callback the caller's, and its relay B1009's
type ProviderCall<'call, Configs, CallbackError> = RealtimeCall<
    'call,
    <Configs as RealtimeConfigs>::Config,
    dyn RealtimeGuardrailCallback<Error = CallbackError>,
    RealtimeRelay<'call, <Configs as RealtimeConfigs>::Config, CallbackError>,
>;

// The Vertex branch's own arguments, which the port turns into the Chirp or Live config
pub(super) struct VertexBranch {
    pub(super) access_token: SecretString,
    pub(super) refresh: Arc<dyn AccessTokenResolver>,
    pub(super) project: String,
    pub(super) location: Option<String>,
}

// vertex_realtime_config raises before async_realtime, so a port error reaches the caller before any client write
pub(super) async fn vertex<Configs, CallbackError, Runtime, Resolver>(
    configs: &Configs,
    args: ConnectionArgs,
    branch: VertexBranch,
    deps: RealtimeSessionDeps<'_, CallbackError, Runtime, Resolver>,
) -> Result<(), RealtimeSessionError>
where
    Configs: RealtimeConfigs,
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    let config = configs.vertex_config(VertexConfigRequest {
        model: &args.model,
        access_token: &branch.access_token,
        resolve_access_token: &branch.refresh,
        project: &branch.project,
        location: branch.location.as_deref(),
    })?;
    // async_realtime then runs with no api_key, as the Vertex branch resolves its own auth
    let mut remaining = args;
    remaining.api_key = None;
    run(config, remaining, deps).await
}

// The generic B2457 path the ProviderConfig and Vertex branches share: the provider config resolves the URL and headers, dials, and hands the relay one state
// connection.args.client is the websockets client the caller injected, and the deps' dialer stands in when it is absent
pub(super) async fn run<Configs, CallbackError, Runtime, Resolver>(
    config: Arc<Configs::Config>,
    args: ConnectionArgs,
    deps: RealtimeSessionDeps<'_, CallbackError, Runtime, Resolver>,
) -> Result<(), RealtimeSessionError>
where
    Configs: RealtimeConfigs,
    CallbackError: StdError + Send + Sync + 'static,
    Runtime: RealtimeRuntime,
    Resolver: RealtimeCredentials,
{
    let headers = args.headers.clone().unwrap_or_default();
    let dialer = args
        .client
        .clone()
        .unwrap_or_else(|| Arc::clone(&deps.dialer));
    let mut relay = RealtimeRelay::<Configs::Config, CallbackError> {
        provider: Some(Arc::clone(&config)),
        guardrails: deps.guardrails,
        callbacks: deps.callbacks.clone(),
        redactor: Some(deps.redactor),
        failure_dispatch: deps.logging.failure.as_ref(),
    };
    let mut call: ProviderCall<'_, Configs, CallbackError> = RealtimeCall {
        model: &args.model,
        api_base: args.api_base.as_deref(),
        api_key: args.api_key.as_ref().map(ExposeSecret::expose_secret),
        headers: &headers,
        provider: config,
        dialer: &*dialer,
        client: deps.client,
        relay: &mut relay,
        callbacks: deps.callbacks.as_slice(),
        logging: Some(deps.logging.logging),
        logging_worker: deps.logging.worker,
        logging_session_id: deps.logging_session_id,
        user_api_key_dict: args.user_api_key_dict,
        logged_real_time_event_types: deps.logged_event_types,
        litellm_metadata: args.litellm_metadata.as_ref(),
        query_params: transport_query(&args.query_params),
        verification: deps.verification.clone(),
        max_message_size_bytes: deps.max_message_size_bytes,
        redactor: deps.redactor,
        cancellation: deps.cancellation,
    };
    call.async_realtime()
        .await
        .map_err(|error| RealtimeSessionError::Session(Box::new(error)))
}

// B2457's transport query is the plain string map; the connector query B528 and B545 use stays out of this path
pub(super) fn transport_query(query: &ConnectionQuery) -> Option<&IndexMap<String, String>> {
    match query {
        ConnectionQuery::Transport(values) => values.as_ref(),
        ConnectionQuery::Connector(_) | ConnectionQuery::Omitted => None,
    }
}
