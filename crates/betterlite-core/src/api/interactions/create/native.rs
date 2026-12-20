use super::error::InteractionCreateError;
use super::prepare::Prepared;
use super::request::{InteractionCreateRequest, InteractionEndpoint};
use crate::api::agents::item::error::ProviderFailure;
use crate::api::interactions::utils::selection::InteractionsProvider;
use crate::api::transcription_call::decisions_json;
use betterlite_http::interactions::base::clients::HttpClients;
use betterlite_http::interactions::base::{Logging, Params, RequestHeaders};
use betterlite_http::interactions::create::asynchronous::async_create_interaction;
use betterlite_http::interactions::create::{
    CreateInteractionConfig, CreateInteractionRequest as HttpCreateRequest, CreateOutcome,
};
use betterlite_logging::logging_interactions::completion::InteractionLoggingState;
use betterlite_logging::logging_state::updates::{CallUpdate, update_from_kwargs};
use betterlite_logging::logging_state::{LoggingState, LoggingStateError};
use betterlite_models::controls::json_value::JsonValue;
use betterlite_models::decisions::Json;
use betterlite_models::identity::provider_id::ProviderId;
use indexmap::IndexMap;
use secrecy::{ExposeSecret as _, SecretString};
use std::error::Error as StdError;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime};
mod sync;
pub(crate) use self::sync::call_sync;
pub(crate) struct NativeSyncDeps<'deps> {
    pub(crate) clients: &'deps mut HttpClients,
    pub(crate) http: &'deps mut Logging,
    pub(crate) logging: &'deps mut LoggingState,
    pub(crate) endpoint: &'deps InteractionEndpoint,
    pub(crate) now: &'deps (dyn Fn() -> SystemTime + Send + Sync),
}
pub(crate) struct NativeAsyncDeps<'deps> {
    pub(crate) clients: &'deps mut HttpClients,
    pub(crate) http: &'deps mut Logging,
    pub(crate) logging: &'deps Arc<Mutex<Option<InteractionLoggingState>>>,
    pub(crate) endpoint: &'deps InteractionEndpoint,
    pub(crate) now: &'deps (dyn Fn() -> SystemTime + Send + Sync),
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
    record_async_logging::<Config::Error, Call>(deps.logging, prepared)?;
    send_async::<Config, Call>(
        config,
        NativeSend {
            clients: deps.clients,
            http: deps.http,
            request,
            prepared,
            kind,
            endpoint: deps.endpoint,
            now: deps.now,
        },
    )
    .await
}
fn record_async_logging<Provider, Call>(
    logging: &Arc<Mutex<Option<InteractionLoggingState>>>,
    prepared: &Prepared,
) -> Result<(), InteractionCreateError<Provider, Call>>
where
    Provider: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    let mut held = logging.lock().unwrap_or_else(PoisonError::into_inner);
    let Some(state) = held.as_mut() else {
        return Err(InteractionCreateError::LoggingMissing);
    };
    record_call(&mut state.logging, prepared)?;
    Ok(())
}
struct NativeSend<'call, 'request> {
    clients: &'call mut HttpClients,
    http: &'call mut Logging,
    request: &'call InteractionCreateRequest<'request>,
    prepared: &'call Prepared,
    kind: InteractionsProvider,
    endpoint: &'call InteractionEndpoint,
    now: &'call (dyn Fn() -> SystemTime + Send + Sync),
}
async fn send_async<Config, Call>(
    config: &Config,
    send: NativeSend<'_, '_>,
) -> Result<
    CreateOutcome<Config::Output, Config::AsyncStream>,
    InteractionCreateError<Config::Error, Call>,
>
where
    Config: CreateInteractionConfig,
    Config::Error: ProviderFailure,
    Call: StdError + Send + Sync + 'static,
{
    let NativeSend {
        clients,
        http,
        request,
        prepared,
        kind,
        endpoint,
        now,
    } = send;
    let native = PreparedNative::new::<Config, Call>(request, prepared, endpoint, now())?;
    let sent = native.sent(request, prepared, kind);
    async_create_interaction(config, clients, http, None, &sent)
        .await
        .map_err(|error| InteractionCreateError::Native(Box::new(error)))
}
struct PreparedNative {
    request_timeout: Duration,
    timeout: Option<Duration>,
    litellm_params: Params,
}
impl PreparedNative {
    fn new<Config, Call>(
        request: &InteractionCreateRequest<'_>,
        prepared: &Prepared,
        endpoint: &InteractionEndpoint,
        now: SystemTime,
    ) -> Result<Self, InteractionCreateError<Config::Error, Call>>
    where
        Config: CreateInteractionConfig,
        Config::Error: ProviderFailure,
        Call: StdError + Send + Sync + 'static,
    {
        let remaining = match prepared.call_state.and_then(|state| state.deadline) {
            Some(deadline) => match deadline.duration_since(now) {
                Ok(left) if !left.is_zero() => Some(left),
                Ok(_) | Err(_) => return Err(InteractionCreateError::DeadlineExceeded),
            },
            None => None,
        };
        let base = if request.timeout.is_some() {
            Duration::ZERO
        } else {
            let seconds = request.request_timeout.seconds;
            Duration::try_from_secs_f64(seconds)
                .map_err(|source| InteractionCreateError::Timeout { seconds, source })?
        };
        let request_timeout = bounded_timeout(base, remaining);
        let timeout = request
            .timeout
            .map(|explicit| bounded_timeout(explicit, remaining));
        let litellm_params = native_params(&prepared.extras, endpoint);
        Ok(Self {
            request_timeout,
            timeout,
            litellm_params,
        })
    }
    fn sent<'call>(
        &'call self,
        request: &'call InteractionCreateRequest<'_>,
        prepared: &'call Prepared,
        kind: InteractionsProvider,
    ) -> HttpCreateRequest<'call> {
        let extra_headers = request
            .extra_headers
            .iter()
            .map(|(name, value)| (name.clone(), SecretString::from(value.clone())))
            .collect::<RequestHeaders>();
        HttpCreateRequest {
            model: prepared.routed.model.as_deref(),
            agent: request.agent,
            input: prepared.native_input.as_ref(),
            optional_params: &prepared.optional_params,
            litellm_params: &self.litellm_params,
            provider: provider_id(kind, &prepared.routed.provider),
            stream: request.stream.unwrap_or(false),
            extra_headers,
            extra_body: request.extra_body.cloned(),
            timeout: self.timeout,
            request_timeout: self.request_timeout,
        }
    }
}

pub(crate) fn endpoint_params(extras: &Params, endpoint: &InteractionEndpoint) -> Params {
    let mut params = extras.clone();
    if let Some(api_base) = &endpoint.api_base {
        params.insert(String::from("api_base"), JsonValue::Text(api_base.clone()));
    }
    params
}

fn native_params(extras: &Params, endpoint: &InteractionEndpoint) -> Params {
    let mut params = endpoint_params(extras, endpoint);
    // the provider configs read the key only from litellm_params (betterlite_http::interactions::get::EnvironmentRequest)
    if let Some(api_key) = &endpoint.api_key {
        params.insert(
            String::from("api_key"),
            JsonValue::Text(api_key.expose_secret().to_owned()),
        );
    }
    params
}

fn bounded_timeout(timeout: Duration, remaining: Option<Duration>) -> Duration {
    let Some(remaining) = remaining else {
        return timeout;
    };
    if timeout.is_zero() {
        remaining
    } else {
        timeout.min(remaining)
    }
}

pub(crate) fn provider_id(kind: InteractionsProvider, provider: &str) -> ProviderId {
    match kind {
        InteractionsProvider::GoogleAiStudio => ProviderId::Gemini,
        InteractionsProvider::VertexAi if provider == "vertex_ai_beta" => ProviderId::VertexAiBeta,
        InteractionsProvider::VertexAi => ProviderId::VertexAi,
    }
}
fn record_call(state: &mut LoggingState, prepared: &Prepared) -> Result<(), LoggingStateError> {
    let converted: IndexMap<String, Json> = prepared
        .extras
        .iter()
        .map(|(name, value)| (name.clone(), decisions_json(value)))
        .collect();
    let call_id = converted
        .get("litellm_call_id")
        .cloned()
        .unwrap_or(Json::Null);
    let litellm_params: IndexMap<String, Json> =
        IndexMap::from([("litellm_call_id".to_owned(), call_id)]);
    let optional_params: IndexMap<String, Json> = prepared
        .optional_params
        .iter()
        .map(|(name, value)| (name.clone(), decisions_json(value)))
        .collect();
    let additional_params: IndexMap<String, Json> = IndexMap::from([(
        "custom_llm_provider".to_owned(),
        Json::Text(prepared.routed.provider.clone()),
    )]);
    update_from_kwargs(
        state,
        &converted,
        Some(&litellm_params),
        CallUpdate {
            model: prepared.routed.model.clone(),
            user: None,
            optional_params,
            additional_params,
        },
    )
}
