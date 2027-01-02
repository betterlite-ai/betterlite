use std::error::Error;
use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use betterlite_core::api::file_http_content::service::ClientSource;
use betterlite_core::api::rerank_provider_plan::dispatch::{
    SendRequest, provider_failure, value_failure,
};
use betterlite_core::api::vector_store_http_write::error::ClientError;
use betterlite_error::dispatch::RawException;
use betterlite_http::proxy::{ProxiedClient, UpstreamResponse};
use betterlite_logging::logging_pre_post::context::LogContext;
use betterlite_logging::logging_pre_post::env::{LogRecord, LogSink};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_contracts::{BaseRerankConfig, RerankLogging};
use betterlite_provider::api::rerank_http::client::{
    RerankHttpRequest, RerankSendError, RerankTransport,
};
use betterlite_provider::api::rerank_http::error::RerankHttpError;
use betterlite_provider::api::rerank_http::{RerankCall, RerankDeps, rerank};
use betterlite_sdk::call_wrapper::ports::WrapperClock;

use super::{ProxyOperations, timed};
use crate::api::audio_routes::production::support::pre_post_env;

impl ProxyOperations<'_> {
    pub(super) async fn send_selected<Config>(
        &self,
        config: &Config,
        request: SendRequest<'_>,
        logging: &mut LoggingState,
    ) -> Result<RerankResponse, Box<RawException>>
    where
        Config: BaseRerankConfig,
    {
        let elapsed = Mutex::new(None);
        let source = Post {
            client: &self.client,
            clock: self.context.clock,
            elapsed: &elapsed,
        };
        let deps = RerankDeps {
            config,
            source: &source,
            supplied: None,
        };
        let mut env = pre_post_env(self.context.server);
        env.log = &Silent;
        let mut log = LogContext {
            state: logging,
            env: &env,
        };
        let mut trace = RerankLogging::default();
        let call = http_call(&request, &mut trace);
        let result = rerank(call, deps, &mut log).await;
        if let Some(duration) = elapsed.into_inner().unwrap_or_else(PoisonError::into_inner) {
            timed(logging, duration);
        }
        result.map_err(|error| http_failure(&request, &error))
    }
}

#[derive(Clone, Copy)]
struct Post<'call> {
    client: &'call ProxiedClient,
    clock: &'call dyn WrapperClock,
    elapsed: &'call Mutex<Option<Duration>>,
}

impl ClientSource for Post<'_> {
    type Client = Self;

    fn client(&self) -> Result<Self, ClientError> {
        Ok(*self)
    }
}

impl RerankTransport for Post<'_> {
    async fn send(
        &self,
        request: RerankHttpRequest,
        logging: Option<&RerankLogging>,
    ) -> Result<UpstreamResponse, RerankSendError> {
        let start = self.clock.monotonic();
        let reply = RerankTransport::send(self.client, request, logging).await;
        let took = self.clock.monotonic().saturating_sub(start);
        *self.elapsed.lock().unwrap_or_else(PoisonError::into_inner) = Some(took);
        reply
    }
}

struct Silent;

impl LogSink for Silent {
    fn emit(&self, _record: LogRecord) {}
}

fn http_call<'call>(
    request: &SendRequest<'call>,
    logging: &'call mut RerankLogging,
) -> RerankCall<'call> {
    let timeout = request
        .timeout_seconds
        .and_then(|seconds| Duration::try_from_secs_f64(seconds).ok());
    RerankCall {
        model: request.model,
        api_base: request.api_base,
        api_key: request.api_key,
        is_async: Json::Bool(request.is_async),
        timeout,
        optional_params: request.optional_params,
        headers: Some(request.headers),
        litellm_params: Some(request.litellm_params),
        logging,
        model_response: RerankResponse::default(),
    }
}

fn http_failure<Failure: Error + Send + Sync + 'static>(
    request: &SendRequest<'_>,
    error: &RerankHttpError<Failure>,
) -> Box<RawException> {
    let (model, provider) = (request.model, request.provider);
    let failure = if let RerankHttpError::Provider(raised) = error {
        provider_failure(
            raised.status_code,
            &raised.message,
            model,
            provider,
            "BaseLLMException",
        )
    } else {
        value_failure(&error.to_string(), model, provider)
    };
    Box::new(failure)
}
