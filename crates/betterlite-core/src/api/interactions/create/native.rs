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
use std::time::Duration;
mod sync;
pub(crate) use self::sync::call_sync;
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
        record_call(&mut state.logging, prepared)?;
    }
    send_async::<Config, Call>(
        config,
        NativeSend {
            clients,
            http,
            request,
            prepared,
            kind,
        },
    )
    .await
}
struct NativeSend<'call, 'request> {
    clients: &'call mut HttpClients,
    http: &'call mut Logging,
    request: &'call InteractionCreateRequest<'request>,
    prepared: &'call Prepared,
    kind: InteractionsProvider,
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
    } = send;
    let native = PreparedNative::new::<Config, Call>(request, prepared)?;
    let sent = native.sent(request, prepared, kind);
    async_create_interaction(config, clients, http, None, &sent)
        .await
        .map_err(|error| InteractionCreateError::Native(Box::new(error)))
}
struct PreparedNative {
    request_timeout: Duration,
    litellm_params: Params,
}
impl PreparedNative {
    fn new<Config, Call>(
        request: &InteractionCreateRequest<'_>,
        prepared: &Prepared,
    ) -> Result<Self, InteractionCreateError<Config::Error, Call>>
    where
        Config: CreateInteractionConfig,
        Config::Error: ProviderFailure,
        Call: StdError + Send + Sync + 'static,
    {
        let request_timeout = if request.timeout.is_some() {
            Duration::ZERO
        } else {
            let seconds = request.request_timeout.seconds;
            Duration::try_from_secs_f64(seconds)
                .map_err(|source| InteractionCreateError::Timeout { seconds, source })?
        };
        let litellm_params: Params = kwargs_pairs(&prepared.stripped_kwargs).collect();
        Ok(Self {
            request_timeout,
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
            input: request.input,
            optional_params: &prepared.optional_params,
            litellm_params: &self.litellm_params,
            provider: provider_id(kind, &prepared.routed.provider),
            stream: request.stream.unwrap_or(false),
            extra_headers,
            extra_body: request.extra_body.cloned(),
            timeout: request.timeout,
            request_timeout: self.request_timeout,
        }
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
    let call_id = prepared
        .stripped_kwargs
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
