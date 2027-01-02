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
use betterlite_logging::logging_pre_post::env::{LogRecord, LogSink, LoggerFn, PrePostEnv};
use betterlite_logging::logging_state::LoggingState;
use betterlite_models::decisions::Json;
use betterlite_openai::api::rerank_contracts::records::RerankResponse;
use betterlite_provider::api::rerank_contracts::{BaseRerankConfig, RerankLogging};
use betterlite_provider::api::rerank_http::client::{
    RerankHttpRequest, RerankSendError, RerankTransport,
};
use betterlite_provider::api::rerank_http::error::RerankHttpError;
use betterlite_provider::api::rerank_http::{RerankCall, RerankDeps, rerank};
use betterlite_sdk::call_wrapper::ports::{CallTimes, WrapperClock};
use chrono::{DateTime, FixedOffset};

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
        let timing = Mutex::new(Timing::default());
        let clock = self.context.clock;
        let pre_call = |_: &Json| {
            let mut held = timing.lock().unwrap_or_else(PoisonError::into_inner);
            held.prepared = Some(clock.now());
            Ok(())
        };
        let source = Post {
            client: &self.client,
            clock,
            timing: &timing,
        };
        let deps = RerankDeps {
            config,
            source: &source,
            supplied: None,
        };
        let env = self.post_env(&pre_call);
        let details = &logging.model_call_details;
        let first = matches!(details.get(FIRST_START), None | Some(Json::Null));
        let mut log = LogContext {
            state: logging,
            env: &env,
        };
        let mut trace = RerankLogging::default();
        let call = http_call(&request, &mut trace);
        let result = rerank(call, deps, &mut log).await;
        let recorded = timing.into_inner().unwrap_or_else(PoisonError::into_inner);
        recorded.record(logging, first);
        result.map_err(|error| http_failure(&request, &error))
    }

    fn post_env<'call>(&'call self, pre_call: LoggerFn<'call>) -> PrePostEnv<'call> {
        let mut env = pre_post_env(self.context.server);
        env.log = &Silent;
        // The provider invokes this hook after transformation and before serializing the POST.
        env.logger_fn = Some(pre_call);
        env
    }
}

const FIRST_START: &str = "first_api_call_start_time";

#[derive(Default)]
struct Timing {
    prepared: Option<DateTime<FixedOffset>>,
    sent: Option<CallTimes>,
}

impl Timing {
    fn record(self, logging: &mut LoggingState, first: bool) {
        if let Some(time) = self.prepared {
            let details = &mut logging.model_call_details;
            let stamp = Json::Text(time.to_rfc3339());
            if first {
                details.insert(FIRST_START.to_owned(), stamp.clone());
            }
            details.insert("api_call_start_time".to_owned(), stamp);
        }
        if let Some(times) = self.sent {
            timed(logging, times.start, times.end);
        }
    }
}

#[derive(Clone, Copy)]
struct Post<'call> {
    client: &'call ProxiedClient,
    clock: &'call dyn WrapperClock,
    timing: &'call Mutex<Timing>,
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
        let start = self.clock.now();
        let reply = RerankTransport::send(self.client, request, logging).await;
        let end = self.clock.now();
        let mut held = self.timing.lock().unwrap_or_else(PoisonError::into_inner);
        held.sent = Some(CallTimes { start, end });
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

fn http_failure<Failure>(
    request: &SendRequest<'_>,
    error: &RerankHttpError<Failure>,
) -> Box<RawException>
where
    Failure: Error + Send + Sync + 'static,
{
    let (model, provider) = (request.model, request.provider);
    let failure = match error {
        RerankHttpError::Provider(raised) => provider_failure(
            raised.status_code,
            &raised.message,
            model,
            provider,
            "BaseLLMException",
        ),
        RerankHttpError::RequestUrl { .. }
        | RerankHttpError::HeaderName { .. }
        | RerankHttpError::HeaderValue { .. }
        | RerankHttpError::Config(_)
        | RerankHttpError::Logging(_)
        | RerankHttpError::Client(_) => value_failure(&error.to_string(), model, provider),
    };
    Box::new(failure)
}
