use super::error::InteractionCreateError;
use super::params::kwargs_pairs;
use super::prepare::Prepared;
use super::request::InteractionCreateRequest;
use crate::api::agents::item::error::ProviderFailure;
use crate::api::interactions::utils::selection::InteractionsProvider;
use crate::api::transcription_call::decisions_json;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_http::interactions::base::{Logging, Params, RequestHeaders};
use betterlite_http::interactions::create::asynchronous::async_create_interaction;
use betterlite_http::interactions::create::synchronous::create_interaction;
use betterlite_http::interactions::create::{
    CreateInteractionConfig, CreateInteractionRequest as HttpCreateRequest, CreateOutcome,
};
use betterlite_logging::logging_interactions::completion::InteractionLoggingState;
use betterlite_logging::logging_state::updates::{CallUpdate, update_from_kwargs};
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use indexmap::IndexMap;
use secrecy::SecretString;
use std::error::Error as StdError;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, TryFromFloatSecsError};
pub(crate) struct NativeSyncDeps<'deps> {
    pub(crate) clients: &'deps mut HttpClients,
    pub(crate) http: &'deps mut Logging,
    pub(crate) logging: &'deps mut LoggingState,
}
pub(crate) struct NativeAsyncDeps<'deps> {
    pub(crate) clients: &'deps mut HttpClients,
    pub(crate) http: &'deps mut Logging,
    pub(crate) logging: &'deps Arc<Mutex<Option<InteractionLoggingState>>>,
}
pub(crate) fn call_sync<Config, Call>(
    config: &Config,
    deps: NativeSyncDeps<'_>,
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
    kind: InteractionsProvider,
) -> Result<
    CreateOutcome<Config::Output, Config::SyncStream>,
    InteractionCreateError<Config::Error, Call>,
>
where
    Config: CreateInteractionConfig,
    Config::Error: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    let NativeSyncDeps {
        clients,
        http,
        logging,
    } = deps;
    record_call(logging, prepared).map_err(InteractionCreateError::Logging)?;
    let (request_timeout, litellm_params) = request_fields::<Config, Call>(request, prepared)?;
    let sent = http_request(request, prepared, kind, &litellm_params, request_timeout);
    create_interaction(config, clients, http, None, &sent)
        .map_err(|error| InteractionCreateError::Native(Box::new(error)))
}
pub(crate) async fn call_async<Config, Call>(
    config: &Config,
    deps: NativeAsyncDeps<'_>,
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
    kind: InteractionsProvider,
) -> Result<
    CreateOutcome<Config::Output, Config::AsyncStream>,
    InteractionCreateError<Config::Error, Call>,
>
where
    Config: CreateInteractionConfig,
    Config::Error: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    let NativeAsyncDeps {
        clients,
        http,
        logging,
    } = deps;
    {
        let mut held = logging.lock().unwrap_or_else(PoisonError::into_inner);
        let Some(state) = held.as_mut() else {
            return Err(InteractionCreateError::LoggingMissing);
        };
        record_call(&mut state.logging, prepared).map_err(InteractionCreateError::Logging)?;
    }
    let (request_timeout, litellm_params) = request_fields::<Config, Call>(request, prepared)?;
    let sent = http_request(request, prepared, kind, &litellm_params, request_timeout);
    async_create_interaction(config, clients, http, None, &sent)
        .await
        .map_err(|error| InteractionCreateError::Native(Box::new(error)))
}
fn request_fields<Config, Call>(
    request: &InteractionCreateRequest<'_>,
    prepared: &Prepared,
) -> Result<(Duration, Params), InteractionCreateError<Config::Error, Call>>
where
    Config: CreateInteractionConfig,
    Config::Error: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    let timeout = request_timeout::<Config, Call>(request)?;
    let params = kwargs_pairs(&prepared.stripped_kwargs).collect();
    Ok((timeout, params))
}
fn request_timeout<Config, Call>(
    request: &InteractionCreateRequest<'_>,
) -> Result<Duration, InteractionCreateError<Config::Error, Call>>
where
    Config: CreateInteractionConfig,
    Config::Error: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    if request.timeout.is_some() {
        return Ok(Duration::ZERO);
    }
    let seconds = request.request_timeout.seconds;
    Duration::try_from_secs_f64(seconds)
        .map_err(|source| InteractionCreateError::Timeout { seconds, source })
}
fn http_request<'call>(
    request: &'call InteractionCreateRequest<'_>,
    prepared: &'call Prepared,
    kind: InteractionsProvider,
    litellm_params: &'call Params,
    request_timeout: Duration,
) -> HttpCreateRequest<'call> {
    let extra_headers = request
        .extra_headers
        .iter()
        .map(|(name, value)| (name.clone(), SecretString::from(value.clone())))
        .collect::<RequestHeaders>();
    HttpCreateRequest {
        model: prepared.routed.model.as_deref(),
        agent: request.agent,
        input: request.input,
        optional_params: &prepared.optional_params,
        litellm_params,
        provider: provider_id(kind, &prepared.routed.provider),
        stream: request.stream.unwrap_or(false),
        extra_headers,
        extra_body: request.extra_body.cloned(),
        timeout: request.timeout,
        request_timeout,
    }
}
pub(crate) fn provider_id(kind: InteractionsProvider, provider: &str) -> ProviderId {
    match (kind, provider) {
        (InteractionsProvider::GoogleAiStudio, _) => ProviderId::Gemini,
        (InteractionsProvider::VertexAi, "vertex_ai_beta") => ProviderId::VertexAiBeta,
        (InteractionsProvider::VertexAi, _) => ProviderId::VertexAi,
    }
}
fn record_call(state: &mut LoggingState, prepared: &Prepared) -> Result<(), LoggingStateError> {
    let call_id = prepared
        .stripped_kwargs
        .get("litellm_call_id")
        .cloned()
        .unwrap_or(Json::Null);
    let litellm_params = IndexMap::from([("litellm_call_id".to_owned(), call_id)]);
    let optional_params = prepared
        .optional_params
        .iter()
        .map(|(name, value)| (name.clone(), decisions_json(value)))
        .collect();
    let additional_params = IndexMap::from([(
        "custom_llm_provider".to_owned(),
        Json::Text(prepared.routed.provider.clone()),
    )]);
    update_from_kwargs(
        state,
        &prepared.stripped_kwargs,
        Some(&litellm_params),
        CallUpdate {
            model: prepared.routed.model.clone(),
            user: None,
            optional_params,
            additional_params,
        },
    )
}
